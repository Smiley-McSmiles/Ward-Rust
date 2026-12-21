use serde_json::json;
use std::collections::BTreeMap;
use std::sync::Arc;
use ward_matrix::calls::{
    GlareResolution, SframeCipher, SignalRequest, SignalResponse, VoipAction, VoipCallState,
    VoipV1Call,
};
use ward_matrix::crypto::backup::BackupManager;
use ward_matrix::crypto::canonical_json::{to_canonical_json, verify_json_signature};
use ward_matrix::crypto::cross_signing::CrossSigningManager;
use ward_matrix::crypto::ssss::{RecoveryKey, decrypt_secret, encrypt_secret};
use ward_matrix::crypto::verification::{
    QrCodeData, QrVerificationMode, SasVerification,
};
use ward_matrix::crypto::{
    CryptoStore, InMemoryCryptoStore, MatrixCryptoMachine, StoredDevice, TrustLevel,
};
use ward_matrix::discovery::{MatrixTarget, MatrixUri};
use ward_matrix::html::{
    markdown_to_matrix_html, matrix_html_to_markdown, sanitize_html, strip_mx_reply,
};
use ward_matrix::media::{decrypt_attachment, encrypt_attachment};
use ward_matrix::messaging::{
    build_edit_content, build_poll_start_content, build_reaction_content, build_reply_content,
    build_thread_reply_content, ensure_plaintext_allowed,
};
use ward_matrix::sync::{
    SyncMode, parse_sliding_sync_v4_response, parse_sync_v3_response,
};
use ward_matrix::types::{MatrixEvent, PollAnswer, PollKind, ToDeviceEvent};
use ward_matrix::MatrixError;

#[test]
fn canonical_json_matrix_appendix_vectors() {
    // Matrix Spec Appendix 3.1.1 test vectors
    assert_eq!(to_canonical_json(&json!({})).unwrap(), "{}");
    assert_eq!(
        to_canonical_json(&json!({
            "one": 1,
            "two": "Two"
        }))
        .unwrap(),
        r#"{"one":1,"two":"Two"}"#
    );
    assert_eq!(
        to_canonical_json(&json!({
            "b": "2",
            "a": "1"
        }))
        .unwrap(),
        r#"{"a":"1","b":"2"}"#
    );
    assert_eq!(
        to_canonical_json(&json!({
            "auth": {
                "success": true,
                "mxid": "@john.doe:example.com",
                "profile": {
                    "display_name": "John Doe",
                    "three_pids": [{
                        "medium": "email",
                        "address": "john.doe@example.org"
                    }]
                }
            }
        }))
        .unwrap(),
        r#"{"auth":{"mxid":"@john.doe:example.com","profile":{"display_name":"John Doe","three_pids":[{"address":"john.doe@example.org","medium":"email"}]},"success":true}}"#
    );
}

#[test]
fn olm_and_megolm_roundtrip_and_rotation() {
    let store_a = Arc::new(InMemoryCryptoStore::new());
    let store_b = Arc::new(InMemoryCryptoStore::new());
    let pk_a = [1u8; 32];
    let pk_b = [2u8; 32];

    let alice = MatrixCryptoMachine::load_or_create("@alice:example.org", "ALICE1", pk_a, store_a.clone()).unwrap();
    let mut bob = MatrixCryptoMachine::load_or_create("@bob:example.org", "BOB1", pk_b, store_b.clone()).unwrap();

    // Sign & verify JSON with Alice's Olm Ed25519 key
    let mut dk_a = alice.olm.build_device_keys_json().unwrap();
    verify_json_signature(
        &dk_a,
        "@alice:example.org",
        "ed25519:ALICE1",
        &alice.olm.ed25519_key_b64(),
    )
    .unwrap();
    dk_a["tampered"] = json!(true);
    assert!(
        verify_json_signature(
            &dk_a,
            "@alice:example.org",
            "ed25519:ALICE1",
            &alice.olm.ed25519_key_b64(),
        )
        .is_err()
    );

    // Register Bob's device in Alice's store and Alice's device in Bob's store
    let bob_dev = StoredDevice {
        user_id: "@bob:example.org".into(),
        device_id: "BOB1".into(),
        display_name: "Bob".into(),
        curve25519_key: bob.olm.curve25519_key_b64(),
        ed25519_key: bob.olm.ed25519_key_b64(),
        trust: TrustLevel::Unverified,
        algorithms: vec!["m.olm.v1.curve25519-aes-sha2".into()],
        signatures_json: "{}".into(),
        deleted: false,
    };
    store_a.save_device(&bob_dev).unwrap();

    // Create an Olm session manually by generating an OTK on Bob's account?
    // Instead, test Megolm outbound -> share via import_room_key -> decrypt on Bob
    let room_id = "!secret:example.org";
    alice.megolm.set_room_encrypted(room_id, 604_800_000, 100).unwrap();

    // Fail-closed invariant checks
    assert!(matches!(
        ensure_plaintext_allowed(alice.megolm.is_room_encrypted(room_id), "m.room.message"),
        Err(MatrixError::EncryptedRoomFailClosed(_))
    ));
    assert!(ensure_plaintext_allowed(false, "m.room.message").is_ok());
    assert!(matches!(
        store_a.set_room_encryption(
            room_id,
            &ward_matrix::crypto::StoredRoomEncryption {
                encrypted: false,
                ..Default::default()
            }
        ),
        Err(MatrixError::EncryptedRoomFailClosed(_))
    ));

    let encrypted_payload = alice
        .megolm
        .encrypt_room_event(
            &alice.olm,
            room_id,
            "m.room.message",
            &json!({"msgtype": "m.text", "body": "hello e2ee"}),
        )
        .unwrap();

    let sid_1 = encrypted_payload["session_id"].as_str().unwrap().to_string();

    // Alice can decrypt her own outbound event via stored inbound copy
    let ev = MatrixEvent {
        event_type: "m.room.encrypted".into(),
        content: encrypted_payload,
        event_id: Some("$ev1".into()),
        sender: Some("@alice:example.org".into()),
        origin_server_ts: Some(1000),
        state_key: None,
        room_id: Some(room_id.into()),
        unsigned: None,
        redacts: None,
    };
    let dec = alice.decrypt_room_event(room_id, &ev).unwrap();
    assert_eq!(dec.event_type, "m.room.message");
    assert_eq!(dec.content["body"], "hello e2ee");

    // Rotate on member leave/kick
    alice.on_member_left_or_kicked(room_id).unwrap();
    let encrypted_payload_2 = alice
        .megolm
        .encrypt_room_event(
            &alice.olm,
            room_id,
            "m.room.message",
            &json!({"msgtype": "m.text", "body": "after kick"}),
        )
        .unwrap();
    let sid_2 = encrypted_payload_2["session_id"].as_str().unwrap().to_string();
    assert_ne!(sid_1, sid_2);

    // Unused mut warning suppression for bob
    let _ = &mut bob;
    let dummy_to_device = ToDeviceEvent {
        event_type: "m.room.encrypted".into(),
        sender: "@alice:example.org".into(),
        content: json!({}),
    };
    assert!(bob.olm.decrypt_to_device(&dummy_to_device).is_err());
}

#[test]
fn ssss_recovery_key_pbkdf2_and_aes_hmac_roundtrip() {
    let rk = RecoveryKey::generate().unwrap();
    let encoded = rk.to_base58_string();
    assert!(encoded.starts_with("Es"));
    let decoded = RecoveryKey::from_base58_string(&encoded).unwrap();
    assert_eq!(rk.0, decoded.0);

    // Tamper check
    let mut bad = encoded.clone();
    bad.pop();
    bad.push(if encoded.ends_with('1') { '2' } else { '1' });
    assert!(RecoveryKey::from_base58_string(&bad).is_err());

    // PBKDF2 passphrase derivation
    let derived = RecoveryKey::from_passphrase("correct horse battery staple", "somesalt", 1000).unwrap();
    let enc = encrypt_secret(&derived.0, "m.cross_signing.master", b"secret-msk-bytes").unwrap();
    let pt = decrypt_secret(&derived.0, "m.cross_signing.master", &enc).unwrap();
    assert_eq!(pt, b"secret-msk-bytes");

    // Wrong secret name fails HMAC
    assert!(decrypt_secret(&derived.0, "m.cross_signing.user_signing", &enc).is_err());
}

#[test]
fn backup_key_export_import_and_cross_signing() {
    let store = Arc::new(InMemoryCryptoStore::new());
    let machine = MatrixCryptoMachine::load_or_create("@alice:example.org", "DEV1", [3u8; 32], store.clone()).unwrap();
    let cs = CrossSigningManager::new("@alice:example.org", store.clone());
    let bundle = cs.generate_keys().unwrap();
    assert!(!bundle.master_public.is_empty());

    // Element encrypted key file export/import round-trip
    let room_id = "!r1:example.org";
    let _ = machine
        .megolm
        .encrypt_room_event(&machine.olm, room_id, "m.room.message", &json!({"body": "hi"}))
        .unwrap();
    let unbacked = store.list_unbacked_up_megolm().unwrap();
    assert_eq!(unbacked.len(), 1);

    let (priv_b64, pub_b64) = BackupManager::generate_backup_keypair();
    assert!(!priv_b64.is_empty() && !pub_b64.is_empty());

    let exported_text = BackupManager::export_encrypted_key_file(&[], "pass123", 100).unwrap();
    assert!(exported_text.contains("BEGIN MEGOLM SESSION DATA"));
    let count = machine
        .backup
        .import_encrypted_key_file(&machine.megolm, &exported_text, "pass123")
        .unwrap();
    assert_eq!(count, 0);
    assert!(
        machine
            .backup
            .import_encrypted_key_file(&machine.megolm, &exported_text, "wrong")
            .is_err()
    );
}

#[test]
fn sas_emoji_and_qr_verification_roundtrip() {
    let mut alice = SasVerification::new("txn1", "@alice:srv", "A1", "@bob:srv", "B1");
    let mut bob = SasVerification::new("txn1", "@bob:srv", "B1", "@alice:srv", "A1");

    let alice_pk = alice.our_public_key_b64().unwrap();
    let bob_pk = bob.our_public_key_b64().unwrap();
    let commitment = bob.compute_commitment(&json!({"method": "m.sas.v1"})).unwrap();
    assert!(!commitment.is_empty());

    alice.accept_peer_key(&bob_pk).unwrap();
    bob.accept_peer_key(&alice_pk).unwrap();

    let (emojis_a, dec_a) = alice.sas_emojis_and_decimals(true).unwrap();
    let (emojis_b, dec_b) = bob.sas_emojis_and_decimals(false).unwrap();
    assert_eq!(emojis_a.len(), 7);
    assert_eq!(emojis_a, emojis_b);
    assert_eq!(dec_a, dec_b);

    let mut alice_keys = BTreeMap::new();
    alice_keys.insert("ed25519:A1".to_string(), "keyA".to_string());
    let (macs, keys_mac) = alice.calculate_macs(&alice_keys).unwrap();
    bob.verify_peer_macs(&alice_keys, &macs, &keys_mac).unwrap();

    // QR Code payload round-trip
    let qr = QrCodeData {
        mode: QrVerificationMode::SelfVerifyWithMasterKey,
        transaction_id: "qr_txn_123".into(),
        first_key: [7u8; 32],
        second_key: [9u8; 32],
        shared_secret: vec![1, 2, 3, 4, 5, 6, 7, 8],
    };
    let encoded = qr.encode();
    let decoded = QrCodeData::decode(&encoded).unwrap();
    assert_eq!(qr, decoded);
}

#[test]
fn encrypted_media_aes_ctr_sha256() {
    let data = b"The quick brown fox jumps over the lazy dog 1234567890!";
    let (ct, mut meta) = encrypt_attachment(data).unwrap();
    meta.url = "mxc://example.org/abc".into();
    assert_ne!(ct.as_slice(), data);

    let pt = decrypt_attachment(&ct, &meta).unwrap();
    assert_eq!(pt, data);

    // Tampered ciphertext fails SHA-256 check
    let mut tampered = ct.clone();
    tampered[0] ^= 0xFF;
    assert!(decrypt_attachment(&tampered, &meta).is_err());
}

#[test]
fn html_sanitizer_and_markdown_roundtrip() {
    let dirty = r#"<mx-reply><blockquote>reply</blockquote></mx-reply><script>alert(1)</script><b onclick="evil()">Hello</b> <a href="javascript:alert(1)">bad</a> <a href="https://matrix.to/#/@alice:org">@alice:org</a> <span data-mx-spoiler>secret</span>"#;
    let stripped = strip_mx_reply(dirty);
    assert!(!stripped.contains("mx-reply"));

    let clean = sanitize_html(&stripped);
    assert!(!clean.contains("<script>"));
    assert!(!clean.contains("onclick"));
    assert!(!clean.contains("javascript:"));
    assert!(clean.contains("<b>Hello</b>"));
    assert!(clean.contains(r#"<span data-mx-spoiler>secret</span>"#));

    let md = matrix_html_to_markdown(&clean);
    assert!(md.contains("**Hello**"));
    assert!(md.contains("@alice:org"));
    assert!(md.contains("||secret||"));

    let back_to_html = markdown_to_matrix_html("**bold** and ||spoiler||").unwrap();
    assert!(back_to_html.contains("<strong>bold</strong>"));
    assert!(back_to_html.contains("<span data-mx-spoiler>spoiler</span>"));
}

#[test]
fn matrix_to_uri_parse_and_build() {
    let uri = MatrixUri::parse_matrix_to("https://matrix.to/#/!room:org/$ev1?via=a.org&via=b.org").unwrap();
    assert_eq!(
        uri.target,
        MatrixTarget::Event {
            room: "!room:org".into(),
            event_id: "$ev1".into(),
        }
    );
    assert_eq!(uri.via, vec!["a.org", "b.org"]);
    let rebuilt = uri.to_matrix_to();
    assert!(rebuilt.contains("!room:org/$ev1?via=a.org&via=b.org"));
}

#[test]
fn sync_v3_and_sliding_sync_v4_parsing() {
    let v3_json = json!({
        "next_batch": "s123_456",
        "rooms": {
            "join": {
                "!room:org": {
                    "timeline": {
                        "events": [{
                            "type": "m.room.message",
                            "event_id": "$e1",
                            "sender": "@a:org",
                            "content": {"msgtype": "m.text", "body": "hi"}
                        }],
                        "limited": false,
                        "prev_batch": "p1"
                    }
                }
            }
        },
        "device_one_time_keys_count": { "signed_curve25519": 42 }
    });
    let u3 = parse_sync_v3_response(&v3_json).unwrap();
    assert_eq!(u3.mode, Some(SyncMode::SyncV3));
    assert_eq!(u3.next_batch, "s123_456");
    assert_eq!(u3.joined_rooms["!room:org"].timeline.events.len(), 1);
    assert_eq!(u3.one_time_keys_count["signed_curve25519"], 42);

    let v4_json = json!({
        "pos": "42",
        "rooms": {
            "!room:org": {
                "initial": true,
                "timeline": [{
                    "type": "m.room.message",
                    "event_id": "$e2",
                    "sender": "@b:org",
                    "content": {"msgtype": "m.text", "body": "sliding"}
                }],
                "highlight_count": 1,
                "notification_count": 2
            }
        },
        "extensions": {
            "e2ee": {
                "device_one_time_keys_count": { "signed_curve25519": 50 }
            }
        }
    });
    let u4 = parse_sliding_sync_v4_response(&v4_json).unwrap();
    assert_eq!(u4.mode, Some(SyncMode::SlidingSyncV4));
    assert_eq!(u4.next_batch, "42");
    assert_eq!(u4.joined_rooms["!room:org"].timeline.events.len(), 1);
    assert_eq!(u4.one_time_keys_count["signed_curve25519"], 50);
}

#[test]
fn messaging_builders_cover_relations_threads_polls() {
    let reply = build_reply_content("yes", "$orig", None);
    assert_eq!(reply["m.relates_to"]["m.in_reply_to"]["event_id"], "$orig");

    let edit = build_edit_content("fixed", "$orig");
    assert_eq!(edit["m.relates_to"]["rel_type"], "m.replace");

    let react = build_reaction_content("$orig", "👍");
    assert_eq!(react["m.relates_to"]["rel_type"], "m.annotation");

    let thread = build_thread_reply_content("in thread", "$root", None, None);
    assert_eq!(thread["m.relates_to"]["rel_type"], "m.thread");
    assert_eq!(thread["m.relates_to"]["is_falling_back"], true);

    let poll = build_poll_start_content(
        "Lunch?",
        &[
            PollAnswer { id: "a".into(), text: "Pizza".into() },
            PollAnswer { id: "b".into(), text: "Sushi".into() },
        ],
        PollKind::Disclosed,
        1,
    );
    assert_eq!(poll["org.matrix.msc3381.poll.start"]["max_selections"], 1);
}

#[test]
fn voip_v1_glare_and_select_answer() {
    assert_eq!(VoipV1Call::resolve_glare("aaa", "bbb"), GlareResolution::WeWin);
    assert_eq!(VoipV1Call::resolve_glare("zzz", "bbb"), GlareResolution::PeerWins);

    let mut caller = VoipV1Call::new_outgoing("call1");
    let sig = caller.build_invite("v=0...", 60_000).unwrap();
    assert_eq!(sig.event_type, "m.call.invite");
    assert_eq!(caller.state, VoipCallState::InviteSent);

    let mut callee = VoipV1Call::new_incoming("call1", &caller.party_id);
    let _ans = callee.build_answer("v=0 answer").unwrap();

    // Another device was selected -> callee stops ringing
    let action = callee
        .handle_event(
            "m.call.select_answer",
            &json!({
                "call_id": "call1",
                "party_id": caller.party_id,
                "selected_party_id": "other_device_party",
            }),
        )
        .unwrap();
    assert!(matches!(action, VoipAction::SelectedElsewhere));
    assert_eq!(callee.state, VoipCallState::Ended);
}

#[test]
fn matrix_rtc_sframe_and_livekit_protobuf_roundtrip() {
    use prost::Message;

    let cipher = SframeCipher::from_media_key(3, b"0123456789abcdef").unwrap();
    let frame = b"encoded-opus-audio-frame";
    let enc = cipher.encrypt_frame(frame).unwrap();
    let dec = cipher.decrypt_frame(&enc).unwrap();
    assert_eq!(dec, frame);

    let mut tampered = enc.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 0x01;
    assert!(cipher.decrypt_frame(&tampered).is_err());

    let req = SignalRequest {
        message: Some(ward_matrix::calls::livekit_sfu::signal_request::Message::Offer(
            ward_matrix::calls::SessionDescription {
                r#type: "offer".into(),
                sdp: "v=0...".into(),
            },
        )),
    };
    let bytes = req.encode_to_vec();
    let decoded = SignalRequest::decode(bytes.as_slice()).unwrap();
    assert_eq!(req, decoded);
    let _ = SignalResponse { message: None };
}

#[test]
fn admin_types_and_helpers_roundtrip() {
    use ward_matrix::admin::{
        AdminCapabilities, RegistrationTokensResponse, SynapseRoomsResponse, SynapseServerVersion,
        SynapseUsersResponse, WhoisResponse, format_admin_command, server_name_from_user_id,
    };

    assert_eq!(server_name_from_user_id("@alice:example.org"), Some("example.org"));
    assert_eq!(server_name_from_user_id("invalid"), None);
    assert_eq!(format_admin_command("users list"), "!admin users list");
    assert_eq!(format_admin_command("!admin server uptime"), "!admin server uptime");
    assert_eq!(format_admin_command("   "), "!admin help");

    let sv: SynapseServerVersion =
        serde_json::from_str(r#"{"server_version":"1.116.0","python_version":"3.12.2"}"#).unwrap();
    assert_eq!(sv.server_version, "1.116.0");

    let toks: RegistrationTokensResponse = serde_json::from_str(
        r#"{"registration_tokens":[{"token":"abc123","uses_allowed":5,"pending":0,"completed":1}]}"#,
    )
    .unwrap();
    assert_eq!(toks.registration_tokens.len(), 1);
    assert_eq!(toks.registration_tokens[0].token, "abc123");

    let users: SynapseUsersResponse = serde_json::from_str(
        r#"{"users":[{"name":"@alice:example.org","admin":1,"deactivated":0}],"total":1}"#,
    )
    .unwrap();
    assert_eq!(users.users[0].admin, 1);

    let rooms: SynapseRoomsResponse = serde_json::from_str(
        r#"{"rooms":[{"room_id":"!r:example.org","joined_members":12,"public":true}],"total_rooms":1}"#,
    )
    .unwrap();
    assert_eq!(rooms.rooms[0].joined_members, 12);

    let whois: WhoisResponse = serde_json::from_str(
        r#"{"user_id":"@alice:example.org","devices":{"DEV1":{"sessions":[{"connections":[{"ip":"127.0.0.1","last_seen":1700000000}]}]}}}"#,
    )
    .unwrap();
    assert!(whois.devices.contains_key("DEV1"));

    let caps = AdminCapabilities::default();
    assert!(!caps.synapse_admin);
}

#[test]
fn join_room_encodes_alias_and_via_server_name() {
    use ward_matrix::http::encode_path_segment;
    use ward_matrix::rooms::build_join_room_path;

    assert_eq!(
        encode_path_segment("#fedora:fedoraproject.org"),
        "%23fedora%3Afedoraproject.org"
    );
    assert_eq!(
        encode_path_segment("!room:matrix.org"),
        "%21room%3Amatrix.org"
    );
    assert_eq!(
        build_join_room_path("#fedora:fedoraproject.org", &["fedoraproject.org".to_string()]),
        "/_matrix/client/v3/join/%23fedora%3Afedoraproject.org?server_name=fedoraproject.org"
    );
    assert_eq!(
        build_join_room_path("!abc:example.org", &[]),
        "/_matrix/client/v3/join/%21abc%3Aexample.org"
    );
}

async fn spawn_mock_server<F>(max_requests: usize, handler: F) -> String
where
    F: Fn(String, String, String) -> (&'static str, String) + Send + Sync + 'static,
{
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handler = Arc::new(handler);

    tokio::spawn(async move {
        for _ in 0..max_requests {
            let Ok((mut sock, _)) = listener.accept().await else {
                break;
            };
            let h = Arc::clone(&handler);
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut content_len = 0usize;
                let mut header_end = None;

                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        header_end = Some(pos + 4);
                        let headers = String::from_utf8_lossy(&buf[..pos]);
                        for line in headers.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(hend) = header_end
                        && buf.len() >= hend + content_len
                    {
                        break;
                    }
                }

                let hend = header_end.unwrap_or(buf.len());
                let head = String::from_utf8_lossy(&buf[..hend]).to_string();
                let body = String::from_utf8_lossy(&buf[hend..]).to_string();
                let first_line = head.lines().next().unwrap_or("");
                let mut parts = first_line.split_whitespace();
                let method = parts.next().unwrap_or("GET").to_string();
                let path = parts.next().unwrap_or("/").to_string();

                let (status, resp_body) = h(method, path, body);
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{resp_body}",
                    resp_body.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            });
        }
    });

    format!("http://{addr}")
}

#[test]
fn polls_tallying_disclosed_undisclosed_latest_vote_and_end() {
    use ward_matrix::messaging::{
        PollSpec, PollTally, build_poll_end_content, build_poll_response_content,
    };

    let start_content = build_poll_start_content(
        "Best language?",
        &[
            PollAnswer { id: "rust".into(), text: "Rust".into() },
            PollAnswer { id: "kt".into(), text: "Kotlin".into() },
            PollAnswer { id: "py".into(), text: "Python".into() },
        ],
        PollKind::Undisclosed,
        2,
    );
    let start_ev = MatrixEvent {
        event_type: "org.matrix.msc3381.poll.start".into(),
        content: start_content,
        event_id: Some("$poll1".into()),
        sender: Some("@alice:org".into()),
        origin_server_ts: Some(100),
        state_key: None,
        room_id: Some("!r:org".into()),
        unsigned: None,
        redacts: None,
    };
    let spec = PollSpec::from_event(&start_ev).unwrap();
    assert_eq!(spec.max_selections, 2);
    assert_eq!(spec.kind, PollKind::Undisclosed);

    let vote = |sender: &str, ts: u64, ans: &[&str]| MatrixEvent {
        event_type: "org.matrix.msc3381.poll.response".into(),
        content: build_poll_response_content(
            "$poll1",
            &ans.iter().map(|s| s.to_string()).collect::<Vec<_>>(),
        ),
        event_id: Some(format!("$v_{sender}_{ts}")),
        sender: Some(sender.into()),
        origin_server_ts: Some(ts),
        state_key: None,
        room_id: Some("!r:org".into()),
        unsigned: None,
        redacts: None,
    };

    // Bob votes twice (latest wins), exceeds max_selections=2 (truncated to 2), includes invalid id
    let events_open = vec![
        vote("@bob:org", 200, &["py"]),
        vote("@bob:org", 300, &["rust", "invalid", "kt", "py"]),
        vote("@carol:org", 250, &["rust"]),
    ];
    let tally_open = PollTally::tally(&spec, &events_open);
    assert!(!tally_open.closed);
    assert!(tally_open.visible_counts().is_none()); // undisclosed while open
    assert_eq!(tally_open.counts["rust"], 2);
    assert_eq!(tally_open.counts["kt"], 1);
    assert_eq!(tally_open.counts["py"], 0);
    assert_eq!(tally_open.total_voters, 2);

    // Close poll at ts=350; vote at ts=400 must be ignored
    let mut events_closed = events_open;
    events_closed.push(MatrixEvent {
        event_type: "m.poll.end".into(),
        content: build_poll_end_content("$poll1", "Closed"),
        event_id: Some("$end1".into()),
        sender: Some("@alice:org".into()),
        origin_server_ts: Some(350),
        state_key: None,
        room_id: Some("!r:org".into()),
        unsigned: None,
        redacts: None,
    });
    events_closed.push(vote("@dave:org", 400, &["py"]));

    let tally_closed = PollTally::tally(&spec, &events_closed);
    assert!(tally_closed.closed);
    let visible = tally_closed.visible_counts().unwrap();
    assert_eq!(visible["rust"], 2);
    assert_eq!(visible["py"], 0);
}

#[tokio::test]
async fn rmw_power_levels_preserves_existing_fields() {
    use std::sync::Mutex;
    use ward_matrix::http::MatrixHttp;
    use ward_matrix::rooms::update_power_levels;
    use ward_matrix::MatrixConfig;

    let captured_put = Arc::new(Mutex::new(None::<serde_json::Value>));
    let cap_c = Arc::clone(&captured_put);

    let base = spawn_mock_server(2, move |method, _path, body| {
        if method == "GET" {
            (
                "200 OK",
                json!({
                    "ban": 50,
                    "kick": 50,
                    "events_default": 0,
                    "users": { "@admin:org": 100 },
                    "events": { "m.room.name": 50 }
                })
                .to_string(),
            )
        } else {
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            *cap_c.lock().unwrap() = Some(v);
            ("200 OK", json!({ "event_id": "$pl_ev" }).to_string())
        }
    })
    .await;

    let http = MatrixHttp::new(&MatrixConfig {
        homeserver_url: base,
        access_token: Some("tok".into()),
        ..Default::default()
    })
    .unwrap();

    let ev_id = update_power_levels(&http, "!r:org", |pl| {
        pl["users"]["@mod:org"] = json!(50);
    })
    .await
    .unwrap();
    assert_eq!(ev_id, "$pl_ev");

    let put_body = captured_put.lock().unwrap().clone().unwrap();
    assert_eq!(put_body["ban"], 50);
    assert_eq!(put_body["events"]["m.room.name"], 50);
    assert_eq!(put_body["users"]["@admin:org"], 100);
    assert_eq!(put_body["users"]["@mod:org"], 50);
}

#[test]
fn html_mentions_pills_colors_and_lists() {
    use ward_matrix::html::extract_mentions;

    let md = "Hello @alice:example.org and @room!\n- first\n- second\n1. one\n2. two";
    let html = markdown_to_matrix_html(md).unwrap();
    assert!(html.contains(r#"<a href="https://matrix.to/#/@alice:example.org">@alice:example.org</a>"#));
    assert!(html.contains("<ul><li>first</li><li>second</li></ul>"));
    assert!(html.contains("<ol><li>one</li><li>two</li></ol>"));

    let colored = sanitize_html(
        r##"<span data-mx-color="#ff0000" data-mx-bg-color="#000000">alert</span>"##,
    );
    assert!(colored.contains(r##"data-mx-color="#ff0000""##));
    assert!(colored.contains(r##"data-mx-bg-color="#000000""##));

    let mentions = extract_mentions(
        "Ping @alice:example.org and @room",
        Some(r#"<mx-reply><a href="https://matrix.to/#/@ignored:org">@ignored:org</a></mx-reply><a href="https://matrix.to/#/@bob:example.org">Bob</a>"#),
    );
    assert!(mentions.room);
    assert_eq!(
        mentions.user_ids,
        vec![
            "@alice:example.org".to_string(),
            "@bob:example.org".to_string()
        ]
    );
}

#[tokio::test]
async fn push_rules_fetch_and_room_overrides() {
    use std::sync::Mutex;
    use ward_matrix::http::MatrixHttp;
    use ward_matrix::push_rules::{
        RoomNotificationLevel, get_push_rules, set_keyword_push_rule,
        set_room_notification_level,
    };
    use ward_matrix::MatrixConfig;

    let calls = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let calls_c = Arc::clone(&calls);

    let base = spawn_mock_server(4, move |method, path, _body| {
        calls_c.lock().unwrap().push((method.clone(), path.clone()));
        if method == "GET" && path == "/_matrix/client/v3/pushrules/" {
            (
                "200 OK",
                json!({
                    "global": {
                        "override": [{
                            "rule_id": ".m.rule.master",
                            "default": true,
                            "enabled": false,
                            "conditions": [],
                            "actions": []
                        }],
                        "content": [],
                        "room": [],
                        "sender": [],
                        "underride": []
                    }
                })
                .to_string(),
            )
        } else {
            ("200 OK", "{}".to_string())
        }
    })
    .await;

    let http = MatrixHttp::new(&MatrixConfig {
        homeserver_url: base,
        access_token: Some("tok".into()),
        ..Default::default()
    })
    .unwrap();

    let rules = get_push_rules(&http).await.unwrap();
    assert_eq!(rules.global.override_rules.len(), 1);

    set_room_notification_level(&http, "!r1:org", RoomNotificationLevel::Mute)
        .await
        .unwrap();
    set_keyword_push_rule(&http, "urgent", true, true)
        .await
        .unwrap();

    let recorded = calls.lock().unwrap();
    assert!(recorded.iter().any(|(m, p)| m == "DELETE" && p.contains("/pushrules/global/room/")));
    assert!(recorded.iter().any(|(m, p)| m == "PUT" && p.contains("/pushrules/global/override/")));
    assert!(recorded.iter().any(|(m, p)| m == "PUT" && p.contains("/pushrules/global/content/urgent")));
}

#[test]
fn emotes_blurhash_widgets_and_secret_gossiping() {
    use ward_matrix::blurhash::decode_blurhash;
    use ward_matrix::crypto::cross_signing::UserTrustLevel;
    use ward_matrix::crypto::verification::{
        SecretRequestAction, build_room_key_request, build_secret_request, build_secret_send,
        parse_secret_request, parse_secret_send,
    };
    use ward_matrix::dehydrated::is_dehydrated_device_supported;
    use ward_matrix::emotes::parse_emote_pack;
    use ward_matrix::messaging::{build_location_content, build_sticker_content};
    use ward_matrix::qr_login::{QrLoginMode, QrLoginPayload, is_qr_login_supported};
    use ward_matrix::types::MediaInfo;
    use ward_matrix::widgets::{WidgetInfo, build_widget_content, parse_widget_event};

    // Emotes (MSC2545)
    let pack = parse_emote_pack(&json!({
        "pack": { "display_name": "Ponies" },
        "images": {
            "wave": { "url": "mxc://org/wave1", "usage": ["emoticon"] }
        }
    }))
    .unwrap();
    assert_eq!(pack.images["wave"].url, "mxc://org/wave1");

    // BlurHash -> RGBA
    let rgba = decode_blurhash("LEHV6nWB2yk8pyo0adR*.7kCMdnj", 8, 6, 1.0).unwrap();
    assert_eq!(rgba.len(), 8 * 6 * 4);
    assert_eq!(rgba[3], 255);
    assert!(decode_blurhash("bad", 8, 6, 1.0).is_err());

    // Widgets
    let w = WidgetInfo {
        id: "w1".into(),
        widget_type: "jitsi".into(),
        url: "https://meet.example.org/room".into(),
        name: Some("Jitsi".into()),
        ..Default::default()
    };
    let w_content = build_widget_content(&w);
    let parsed_w = parse_widget_event(&MatrixEvent {
        event_type: "im.vector.modular.widgets".into(),
        content: w_content,
        event_id: Some("$w".into()),
        sender: Some("@a:org".into()),
        origin_server_ts: None,
        state_key: Some("w1".into()),
        room_id: Some("!r:org".into()),
        unsigned: None,
        redacts: None,
    })
    .unwrap();
    assert_eq!(parsed_w.url, "https://meet.example.org/room");

    // Secret gossiping + room key request + trust
    let req_val = build_secret_request("DEV1", "req1", "m.cross_signing.master");
    let req = parse_secret_request(&req_val).unwrap();
    assert_eq!(req.action, SecretRequestAction::Request);
    assert_eq!(req.name.as_deref(), Some("m.cross_signing.master"));

    let send_val = build_secret_send("req1", "secret_b64");
    let send = parse_secret_send(&send_val).unwrap();
    assert_eq!(send.secret, "secret_b64");

    let rk_req = build_room_key_request("DEV1", "rk1", "!r:org", "sk", "sid");
    assert_eq!(rk_req["body"]["session_id"], "sid");
    assert_ne!(UserTrustLevel::Verified, UserTrustLevel::IdentityChanged);

    // Location & Sticker
    let loc = build_location_content("Here", 37.7749, -122.4194, Some(10.0), None, Some(1234));
    assert_eq!(loc["msgtype"], "m.location");
    assert_eq!(loc["geo_uri"], "geo:37.7749,-122.4194;u=10");

    let sticker = build_sticker_content("cat", Some("mxc://org/cat"), None, &MediaInfo::default());
    assert_eq!(sticker["url"], "mxc://org/cat");

    // Dehydrated & QR login (MSC3814 / MSC4108)
    assert!(is_dehydrated_device_supported(&json!({
        "capabilities": { "m.dehydrated_device": { "enabled": true } }
    })));
    assert!(is_qr_login_supported(&json!({
        "capabilities": { "org.matrix.msc4108": { "enabled": true } }
    })));
    let qr = QrLoginPayload {
        mode: QrLoginMode::Login,
        public_key: [7u8; 32],
        rendezvous_url: "https://hs.org/rz/1".into(),
    };
    let qr_dec = QrLoginPayload::decode(&qr.encode().unwrap()).unwrap();
    assert_eq!(qr_dec, qr);
}

#[test]
fn matrix_json_formatting_all_edge_cases() {
    use ward_matrix::html::{extract_mentions, markdown_to_matrix_html};
    use ward_matrix::messaging::{
        build_edit_content_with_options, build_media_content, build_reply_content_with_options,
        build_text_content_with_html, build_thread_reply_content_with_options, validate_event_id,
    };

    // Event ID validation rejects message text accidentally passed as event_id
    assert!(validate_event_id("$plzST4ykU-0Vfem1x0uqh7Q_oulGo-bZmDUgRi5qTbc").is_ok());
    assert!(validate_event_id("other than a opensubtitles API key?").is_err());
    assert!(validate_event_id("").is_err());
    assert!(validate_event_id("$has space").is_err());

    // Plain text with false-positive chars (#hashtag, single *) must NOT emit formatted_body
    let plain_hash = build_text_content_with_html("#fedora 2 * 3 = 6", "m.text", None, None);
    assert_eq!(plain_hash["msgtype"], "m.text");
    assert_eq!(plain_hash["body"], "#fedora 2 * 3 = 6");
    assert!(plain_hash.get("format").is_none());
    assert!(plain_hash.get("formatted_body").is_none());

    // Code spans protect `*` and `**` inside backticks; link query URLs are not double-escaped
    let md_html = markdown_to_matrix_html(
        "Use `a * b **c**` and see [docs](https://example.com/?a=1&b=2)",
    )
    .expect("expected markdown HTML");
    assert!(md_html.contains("<code>a * b **c**</code>"), "got: {md_html}");
    assert!(
        md_html.contains(r#"href="https://example.com/?a=1&amp;b=2""#),
        "double-escaped URL: {md_html}"
    );

    // /me emote normalization works on plain messages, replies, edits, and threads
    let emote = build_text_content_with_html("/me waves hello", "m.text", None, None);
    assert_eq!(emote["msgtype"], "m.emote");
    assert_eq!(emote["body"], "waves hello");

    // Rich reply preserves exact body vs event_id and mentions
    let mentions = extract_mentions("Hey @alice:example.org check **this**", None);
    let reply = build_reply_content_with_options(
        "Hey @alice:example.org check **this**",
        "m.text",
        None,
        "$orig_ev_123",
        Some(&mentions),
    );
    assert_eq!(reply["msgtype"], "m.text");
    assert_eq!(reply["body"], "Hey @alice:example.org check **this**");
    assert_eq!(reply["m.relates_to"]["m.in_reply_to"]["event_id"], "$orig_ev_123");
    assert_eq!(reply["format"], "org.matrix.custom.html");
    assert_eq!(reply["m.mentions"]["user_ids"][0], "@alice:example.org");

    // Edit includes m.new_content, outer fallback `* ...`, outer formatted_body, and outer empty m.mentions
    let edit_mentions = extract_mentions("Fixed **bold** @bob:example.org", None);
    let edit = build_edit_content_with_options(
        "Fixed **bold** @bob:example.org",
        "m.text",
        None,
        "$target_ev_1",
        Some(&edit_mentions),
    );
    assert_eq!(edit["msgtype"], "m.text");
    assert_eq!(edit["body"], "* Fixed **bold** @bob:example.org");
    assert_eq!(edit["format"], "org.matrix.custom.html");
    assert!(edit["formatted_body"].as_str().unwrap().starts_with("* "));
    assert_eq!(edit["m.new_content"]["body"], "Fixed **bold** @bob:example.org");
    assert_eq!(edit["m.new_content"]["m.mentions"]["user_ids"][0], "@bob:example.org");
    assert_eq!(edit["m.mentions"], json!({}));
    assert_eq!(edit["m.relates_to"]["rel_type"], "m.replace");
    assert_eq!(edit["m.relates_to"]["event_id"], "$target_ev_1");

    // Thread reply with explicit reply_to sets is_falling_back = false; without sets true
    let thr_fb = build_thread_reply_content_with_options("hi", "m.text", None, "$root1", None, None);
    assert_eq!(thr_fb["m.relates_to"]["rel_type"], "m.thread");
    assert_eq!(thr_fb["m.relates_to"]["event_id"], "$root1");
    assert_eq!(thr_fb["m.relates_to"]["is_falling_back"], true);
    assert_eq!(thr_fb["m.relates_to"]["m.in_reply_to"]["event_id"], "$root1");

    let thr_rpl = build_thread_reply_content_with_options(
        "hi",
        "m.text",
        None,
        "$root1",
        Some("$msg2"),
        None,
    );
    assert_eq!(thr_rpl["m.relates_to"]["is_falling_back"], false);
    assert_eq!(thr_rpl["m.relates_to"]["m.in_reply_to"]["event_id"], "$msg2");

    // Media content: encrypted uses `file` (no `url`), caption sets `body` + `filename`
    let enc_media = build_media_content(
        "m.image",
        "photo.jpg",
        "Look at **this**",
        "image/jpeg",
        4096,
        Some("mxc://example.org/should-not-appear"),
        Some(&json!({"v": "v2", "url": "mxc://example.org/enc"})),
        false,
    );
    assert_eq!(enc_media["msgtype"], "m.image");
    assert_eq!(enc_media["body"], "Look at **this**");
    assert_eq!(enc_media["filename"], "photo.jpg");
    assert_eq!(enc_media["format"], "org.matrix.custom.html");
    assert!(enc_media.get("url").is_none());
    assert_eq!(enc_media["file"]["url"], "mxc://example.org/enc");
}

#[test]
fn megolm_encrypt_and_decrypt_preserve_outer_relates_to() {
    use std::sync::Arc;
    use ward_matrix::crypto::{InMemoryCryptoStore, MatrixCryptoMachine};
    use ward_matrix::messaging::build_reply_content;
    use ward_matrix::types::MatrixEvent;

    let store = Arc::new(InMemoryCryptoStore::default());
    let machine = MatrixCryptoMachine::load_or_create("@alice:example.org", "DEV1", [9u8; 32], store)
        .expect("crypto init");
    let room_id = "!enc:example.org";
    let reply_content = build_reply_content("secret reply", "$orig123", None);
    let encrypted = machine
        .megolm
        .encrypt_room_event(&machine.olm, room_id, "m.room.message", &reply_content)
        .expect("encrypt");

    // Spec §13.2.1: outer m.room.encrypted carries unencrypted m.relates_to
    assert_eq!(
        encrypted["m.relates_to"]["m.in_reply_to"]["event_id"],
        "$orig123"
    );

    // Also simulate an Element-style event where inner content omits m.relates_to and only outer has it
    let inner_no_rel = json!({
        "msgtype": "m.text",
        "body": "from element",
    });
    let mut enc_from_elem = machine
        .megolm
        .encrypt_room_event(&machine.olm, room_id, "m.room.message", &inner_no_rel)
        .expect("encrypt");
    enc_from_elem["m.relates_to"] = json!({
        "rel_type": "m.replace",
        "event_id": "$edited_target"
    });
    let ev = MatrixEvent {
        event_type: "m.room.encrypted".into(),
        content: enc_from_elem,
        event_id: Some("$ev_elem".into()),
        sender: Some("@alice:example.org".into()),
        origin_server_ts: Some(1_700_000_000_000),
        state_key: None,
        room_id: Some(room_id.into()),
        unsigned: None,
        redacts: None,
    };
    let dec = machine.decrypt_room_event(room_id, &ev).expect("decrypt");
    assert_eq!(dec.content["body"], "from element");
    assert_eq!(dec.content["m.relates_to"]["rel_type"], "m.replace");
    assert_eq!(dec.content["m.relates_to"]["event_id"], "$edited_target");
}

#[test]
fn matrix_uri_parses_rfc_matrix_scheme_and_matrix_to() {
    let u = MatrixUri::parse("matrix:u/alice:example.org").unwrap();
    assert_eq!(u.target, MatrixTarget::User("@alice:example.org".into()));
    assert!(u.via.is_empty());

    let r = MatrixUri::parse("matrix:r/general:example.org").unwrap();
    assert_eq!(
        r.target,
        MatrixTarget::RoomAlias("#general:example.org".into())
    );

    let ev = MatrixUri::parse(
        "matrix:roomid/abc123:example.org/e/ev456?via=example.org&via=matrix.org",
    )
    .unwrap();
    assert_eq!(
        ev.target,
        MatrixTarget::Event {
            room: "!abc123:example.org".into(),
            event_id: "$ev456".into(),
        }
    );
    assert_eq!(ev.via, vec!["example.org", "matrix.org"]);

    let web = MatrixUri::parse("https://matrix.to/#/@bob:example.org").unwrap();
    assert_eq!(web.target, MatrixTarget::User("@bob:example.org".into()));
}

#[test]
fn voip_v1_metadata_hold_resume_use_string_version() {
    let mut call = VoipV1Call::new_outgoing("call-1");
    let hold = call.build_hold("stream-0");
    assert_eq!(hold.event_type, "m.call.sdp_stream_metadata_changed");
    assert_eq!(hold.content["version"], json!("1"));

    let resume = call.build_resume("stream-0", false);
    assert_eq!(resume.content["version"], json!("1"));
    assert_eq!(
        resume.content["sdp_stream_metadata"]["stream-0"]["audio_muted"],
        json!(false)
    );
}

#[test]
fn poll_answer_formats_and_encrypted_media_mutual_exclusion() {
    use ward_matrix::messaging::{build_sticker_content, build_voice_note_content};
    use ward_matrix::types::{MediaInfo, VoiceAudioMetadata};

    let a1: PollAnswer = serde_json::from_value(json!({"id": "1", "m.text": "One"})).unwrap();
    let a2: PollAnswer =
        serde_json::from_value(json!({"id": "2", "org.matrix.msc1767.text": "Two"})).unwrap();
    let a3: PollAnswer = serde_json::from_value(json!({"id": "3", "text": "Three"})).unwrap();
    assert_eq!(a1.text, "One");
    assert_eq!(a2.text, "Two");
    assert_eq!(a3.text, "Three");

    let poll = build_poll_start_content("Pick", &[a1], PollKind::Disclosed, 1);
    let ans0 = &poll["org.matrix.msc3381.poll.start"]["answers"][0];
    assert_eq!(ans0["m.text"], "One");
    assert_eq!(ans0["org.matrix.msc1767.text"], "One");

    let enc = json!({"v": "v2", "url": "mxc://ex/enc"});
    let voice = build_voice_note_content(
        "voice.ogg",
        Some("mxc://ex/plaintext-must-not-leak"),
        Some(&enc),
        "audio/ogg",
        1024,
        &VoiceAudioMetadata {
            duration: 3000,
            waveform: vec![10, 20, 30],
        },
    );
    assert!(voice.get("url").is_none());
    assert_eq!(voice["file"]["url"], "mxc://ex/enc");

    let sticker = build_sticker_content(
        "wave",
        Some("mxc://ex/plaintext-must-not-leak"),
        Some(&enc),
        &MediaInfo::default(),
    );
    assert!(sticker.get("url").is_none());
    assert_eq!(sticker["file"]["url"], "mxc://ex/enc");
}

#[test]
fn html_attribute_boundaries_and_markdown_headings_code() {
    let clean = sanitize_html(r##"<font data-mx-color="#112233">hi</font>"##);
    assert!(clean.contains(r##"data-mx-color="#112233""##));
    assert!(!clean.contains(r##" color=""##));

    let md = matrix_html_to_markdown(
        "<h2>Title</h2><pre><code>let x = 1;</code></pre><p>it&apos;s &#39;ok&#39;</p>",
    );
    assert!(md.contains("## Title"));
    assert!(md.contains("```\nlet x = 1;\n```"));
    assert!(md.contains("it's 'ok'"));
}

#[test]
fn sliding_sync_v4_preserves_ephemeral_and_account_data_for_delta_rooms() {
    let raw = json!({
        "pos": "42",
        "rooms": {},
        "extensions": {
            "typing": {
                "rooms": {
                    "!r1:ex": {
                        "type": "m.typing",
                        "content": { "user_ids": ["@bob:ex"] }
                    }
                }
            },
            "receipts": {
                "rooms": {
                    "!r2:ex": {
                        "type": "m.receipt",
                        "content": {
                            "$ev1": {
                                "m.read": {
                                    "@bob:ex": { "ts": 1234 }
                                }
                            }
                        }
                    }
                }
            },
            "account_data": {
                "rooms": {
                    "!r3:ex": [
                        { "type": "m.tag", "content": { "tags": { "m.favourite": {} } } }
                    ]
                }
            }
        }
    });

    let upd = parse_sliding_sync_v4_response(&raw).unwrap();
    assert_eq!(upd.next_batch, "42");
    assert_eq!(upd.joined_rooms["!r1:ex"].ephemeral.len(), 1);
    assert_eq!(upd.joined_rooms["!r2:ex"].ephemeral.len(), 1);
    assert_eq!(upd.joined_rooms["!r3:ex"].account_data.len(), 1);
    assert_eq!(upd.joined_rooms["!r3:ex"].account_data[0].event_type, "m.tag");
}

#[test]
fn megolm_exported_key_import_backup_roundtrip_and_blacklist() {
    let store_a = Arc::new(InMemoryCryptoStore::default());
    let machine_a =
        MatrixCryptoMachine::load_or_create("@alice:ex", "ALICE1", [1u8; 32], Arc::clone(&store_a) as Arc<dyn CryptoStore>)
            .unwrap();
    let room_id = "!room:ex";

    // Blacklisted device must never receive room key shares
    store_a
        .save_device(&StoredDevice {
            user_id: "@bob:ex".into(),
            device_id: "EVIL".into(),
            display_name: "Evil".into(),
            curve25519_key: "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA".into(),
            ed25519_key: "BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB".into(),
            trust: TrustLevel::Blacklisted,
            algorithms: vec!["m.megolm.v1.aes-sha2".into()],
            signatures_json: "{}".into(),
            deleted: false,
        })
        .unwrap();
    let shares = machine_a
        .megolm
        .prepare_room_key_shares(&machine_a.olm, room_id, &["@bob:ex".to_string()])
        .unwrap();
    assert!(shares.is_empty());

    let ct0 = machine_a
        .megolm
        .encrypt_room_event(
            &machine_a.olm,
            room_id,
            "m.room.message",
            &json!({"msgtype": "m.text", "body": "index-zero"}),
        )
        .unwrap();

    // Export stored inbound session via BackupManager::export_stored_sessions
    let stored = store_a.list_unbacked_up_megolm().unwrap();
    let exported = machine_a.backup.export_stored_sessions(&stored).unwrap();
    assert_eq!(exported.len(), 1);

    // Import ExportedSessionKey via MegolmMachine::import_room_key (m.forwarded_room_key format)
    let store_b = Arc::new(InMemoryCryptoStore::default());
    let machine_b =
        MatrixCryptoMachine::load_or_create("@bob:ex", "BOB1", [2u8; 32], store_b).unwrap();
    machine_b
        .megolm
        .import_room_key(
            &exported[0].room_id,
            &exported[0].sender_key,
            &exported[0].session_id,
            &exported[0].session_key,
            vec![machine_a.olm.curve25519_key_b64()],
        )
        .unwrap();

    let ev0 = MatrixEvent {
        event_type: "m.room.encrypted".into(),
        content: ct0,
        event_id: Some("$e0".into()),
        sender: Some("@alice:ex".into()),
        origin_server_ts: Some(100),
        state_key: None,
        room_id: Some(room_id.into()),
        unsigned: None,
        redacts: None,
    };
    let dec_b = machine_b.decrypt_room_event(room_id, &ev0).unwrap();
    assert_eq!(dec_b.content["body"], "index-zero");

    // Full Element-compatible encrypted key file export -> import round-trip
    let key_file = BackupManager::export_encrypted_key_file(&exported, "secret-pass", 1000).unwrap();
    let store_c = Arc::new(InMemoryCryptoStore::default());
    let machine_c =
        MatrixCryptoMachine::load_or_create("@carol:ex", "CAROL1", [3u8; 32], store_c).unwrap();
    let count = machine_c
        .backup
        .import_encrypted_key_file(&machine_c.megolm, &key_file, "secret-pass")
        .unwrap();
    assert_eq!(count, 1);
    let dec_c = machine_c.decrypt_room_event(room_id, &ev0).unwrap();
    assert_eq!(dec_c.content["body"], "index-zero");
}

#[test]
fn sas_commitment_verification_and_rejects_empty_macs() {
    let mut alice = SasVerification::new("tx1", "@alice:ex", "A1", "@bob:ex", "B1");
    let mut bob = SasVerification::new("tx1", "@bob:ex", "B1", "@alice:ex", "A1");

    let start = json!({
        "from_device": "A1",
        "transaction_id": "tx1",
        "method": "m.sas.v1",
    });
    let bob_pk = bob.our_public_key_b64().unwrap();
    let commitment = bob.compute_commitment(&start).unwrap();
    SasVerification::verify_commitment(&bob_pk, &start, &commitment).unwrap();
    assert!(SasVerification::verify_commitment("wrong_key", &start, &commitment).is_err());

    let alice_pk = alice.our_public_key_b64().unwrap();
    alice.accept_peer_key(&bob_pk).unwrap();
    bob.accept_peer_key(&alice_pk).unwrap();

    let empty = BTreeMap::new();
    assert!(alice.verify_peer_macs(&empty, &empty, "dummy").is_err());
}

#[tokio::test]
async fn sas_session_manager_cancels_on_commitment_mismatch() {
    use std::sync::Mutex;
    use tokio::sync::Mutex as AsyncMutex;
    use ward_matrix::MatrixConfig;
    use ward_matrix::crypto::SasSessionManager;
    use ward_matrix::http::MatrixHttp;
    use ward_matrix::sync::SyncUpdate;

    let cancel_payload = Arc::new(Mutex::new(None::<serde_json::Value>));
    let cap = Arc::clone(&cancel_payload);

    let base = spawn_mock_server(4, move |_method, path, body| {
        if path.contains("m.key.verification.cancel") {
            *cap.lock().unwrap() = serde_json::from_str(&body).ok();
        }
        ("200 OK", "{}".to_string())
    })
    .await;

    let http = MatrixHttp::new(&MatrixConfig {
        homeserver_url: base,
        access_token: Some("tok".into()),
        ..Default::default()
    })
    .unwrap();
    let store = Arc::new(InMemoryCryptoStore::default());
    let crypto = AsyncMutex::new(
        MatrixCryptoMachine::load_or_create("@alice:ex", "A1", [4u8; 32], store).unwrap(),
    );
    let mgr = SasSessionManager::new();

    // 1. Incoming request from Bob
    let mut u1 = SyncUpdate::default();
    u1.to_device.push(ToDeviceEvent {
        sender: "@bob:ex".into(),
        event_type: "m.key.verification.request".into(),
        content: json!({
            "from_device": "B1",
            "transaction_id": "tx-bad-commit",
            "methods": ["m.sas.v1"],
        }),
    });
    let evs1 = mgr.process_to_device_events(&http, &crypto, &u1, &[]).await;
    assert_eq!(evs1.len(), 1);
    assert_eq!(evs1[0].phase, "INCOMING_REQUEST");

    // 2. Alice accepts (sends ready + start, records our_start_content)
    let started = mgr.accept_request(&http, &crypto, "tx-bad-commit").await.unwrap();
    assert_eq!(started.phase, "STARTED");

    // 3. Bob sends accept with bogus commitment, then key
    let mut u2 = SyncUpdate::default();
    u2.to_device.push(ToDeviceEvent {
        sender: "@bob:ex".into(),
        event_type: "m.key.verification.accept".into(),
        content: json!({
            "transaction_id": "tx-bad-commit",
            "commitment": "bogusCommitmentBase64",
        }),
    });
    u2.to_device.push(ToDeviceEvent {
        sender: "@bob:ex".into(),
        event_type: "m.key.verification.key".into(),
        content: json!({
            "transaction_id": "tx-bad-commit",
            "key": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
        }),
    });
    let evs2 = mgr.process_to_device_events(&http, &crypto, &u2, &[]).await;
    assert_eq!(evs2.len(), 1);
    assert_eq!(evs2[0].phase, "CANCELLED");

    let sent_cancel = cancel_payload.lock().unwrap().clone().expect("cancel sent");
    assert_eq!(
        sent_cancel["messages"]["@bob:ex"]["B1"]["code"],
        "m.mismatched_commitment"
    );
}

#[tokio::test]
async fn delete_device_and_delete_devices_preserve_uiaa_session() {
    use ward_matrix::MatrixConfig;
    use ward_matrix::admin::delete_devices;
    use ward_matrix::auth::delete_device;
    use ward_matrix::http::MatrixHttp;

    let base = spawn_mock_server(2, |_method, _path, _body| {
        (
            "401 Unauthorized",
            json!({
                "session": "uiaa-sess-99",
                "flows": [{ "stages": ["m.login.password"] }],
                "params": {}
            })
            .to_string(),
        )
    })
    .await;

    let http = MatrixHttp::new(&MatrixConfig {
        homeserver_url: base,
        access_token: Some("tok".into()),
        ..Default::default()
    })
    .unwrap();

    let u1 = delete_device(&http, "OLDDEV", None).await.unwrap().expect("uiaa");
    assert_eq!(u1.session.as_deref(), Some("uiaa-sess-99"));
    assert_eq!(u1.flows.len(), 1);

    let u2 = delete_devices(&http, &["OLDDEV".to_string()], None)
        .await
        .unwrap()
        .expect("uiaa");
    assert_eq!(u2.session.as_deref(), Some("uiaa-sess-99"));
    assert_eq!(u2.flows[0].stages, vec!["m.login.password"]);
}

#[tokio::test]
async fn auth_metadata_msc2965_and_preview_url_v3_fallbacks() {
    use ward_matrix::MatrixConfig;
    use ward_matrix::discovery::get_auth_metadata;
    use ward_matrix::http::MatrixHttp;
    use ward_matrix::media::preview_url;

    let base = spawn_mock_server(4, |_method, path, _body| {
        if path == "/_matrix/client/v1/auth_metadata" {
            (
                "404 Not Found",
                json!({"errcode": "M_UNRECOGNIZED", "error": "not found"}).to_string(),
            )
        } else if path == "/_matrix/client/unstable/org.matrix.msc2965/auth_metadata" {
            (
                "200 OK",
                json!({
                    "issuer": "https://auth.ex",
                    "authorization_endpoint": "https://auth.ex/authorize",
                    "token_endpoint": "https://auth.ex/token"
                })
                .to_string(),
            )
        } else if path.starts_with("/_matrix/client/v1/media/preview_url") {
            (
                "404 Not Found",
                json!({"errcode": "M_UNRECOGNIZED", "error": "not found"}).to_string(),
            )
        } else if path.starts_with("/_matrix/media/v3/preview_url") {
            ("200 OK", json!({"og:title": "Legacy Preview"}).to_string())
        } else {
            ("404 Not Found", "{}".to_string())
        }
    })
    .await;

    let http = MatrixHttp::new(&MatrixConfig {
        homeserver_url: base,
        access_token: Some("tok".into()),
        ..Default::default()
    })
    .unwrap();

    let meta = get_auth_metadata(&http).await.unwrap();
    assert_eq!(meta.issuer, "https://auth.ex");
    assert_eq!(meta.token_endpoint, "https://auth.ex/token");

    let preview = preview_url(&http, "https://example.org", None).await.unwrap();
    assert_eq!(preview.title.as_deref(), Some("Legacy Preview"));
}

#[tokio::test]
async fn olm_decrypt_to_device_verifies_inner_sender_identity() {
    use std::sync::Mutex;
    use ward_matrix::MatrixConfig;
    use ward_matrix::http::MatrixHttp;

    let uploaded_otks = Arc::new(Mutex::new(json!({})));
    let cap = Arc::clone(&uploaded_otks);

    let base = spawn_mock_server(2, move |_method, path, body| {
        if path == "/_matrix/client/v3/keys/upload" {
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            *cap.lock().unwrap() = v["one_time_keys"].clone();
            (
                "200 OK",
                json!({"one_time_key_counts": {"signed_curve25519": 50}}).to_string(),
            )
        } else if path == "/_matrix/client/v3/keys/claim" {
            let otks = cap.lock().unwrap().clone();
            let first_entry = otks
                .as_object()
                .and_then(|m| m.iter().next())
                .map(|(k, v)| json!({ k: v }))
                .unwrap_or_else(|| json!({}));
            (
                "200 OK",
                json!({
                    "one_time_keys": {
                        "@bob:ex": { "BOB1": first_entry }
                    }
                })
                .to_string(),
            )
        } else {
            ("404 Not Found", "{}".to_string())
        }
    })
    .await;

    let http = MatrixHttp::new(&MatrixConfig {
        homeserver_url: base,
        access_token: Some("tok".into()),
        ..Default::default()
    })
    .unwrap();

    let store_a = Arc::new(InMemoryCryptoStore::default());
    let store_b = Arc::new(InMemoryCryptoStore::default());
    let alice = MatrixCryptoMachine::load_or_create(
        "@alice:ex",
        "ALICE1",
        [5u8; 32],
        Arc::clone(&store_a) as Arc<dyn CryptoStore>,
    )
    .unwrap();
    let mut bob = MatrixCryptoMachine::load_or_create(
        "@bob:ex",
        "BOB1",
        [6u8; 32],
        Arc::clone(&store_b) as Arc<dyn CryptoStore>,
    )
    .unwrap();

    bob.olm
        .upload_keys_if_needed(&http, Some(0), true, false)
        .await
        .unwrap();

    let bob_dev = StoredDevice {
        user_id: "@bob:ex".into(),
        device_id: "BOB1".into(),
        display_name: "Bob".into(),
        curve25519_key: bob.olm.curve25519_key_b64(),
        ed25519_key: bob.olm.ed25519_key_b64(),
        trust: TrustLevel::Verified,
        algorithms: vec!["m.olm.v1.curve25519-aes-sha2".into()],
        signatures_json: "{}".into(),
        deleted: false,
    };
    store_a.save_device(&bob_dev).unwrap();
    alice
        .olm
        .ensure_olm_sessions(&http, &[("@bob:ex".into(), "BOB1".into())])
        .await
        .unwrap();

    // Message 1: valid sender succeeds
    let ct1 = alice
        .olm
        .encrypt_to_device("@bob:ex", &bob_dev, "m.dummy", &json!({"ok": 1}))
        .unwrap();
    let dec1 = bob
        .olm
        .decrypt_to_device(&ToDeviceEvent {
            sender: "@alice:ex".into(),
            event_type: "m.room.encrypted".into(),
            content: ct1,
        })
        .unwrap();
    assert_eq!(dec1.event_type, "m.dummy");

    // Message 2: spoofed outer sender must be rejected per Matrix E2EE spec §11.12.2.2
    let ct2 = alice
        .olm
        .encrypt_to_device("@bob:ex", &bob_dev, "m.dummy", &json!({"ok": 2}))
        .unwrap();
    let spoofed = bob.olm.decrypt_to_device(&ToDeviceEvent {
        sender: "@mallory:ex".into(),
        event_type: "m.room.encrypted".into(),
        content: ct2,
    });
    assert!(spoofed.is_err());
}
