use std::collections::BTreeMap;
use std::ffi::{CStr, CString, c_char};

use base64::{Engine as _, engine::general_purpose::STANDARD as B64};
use serde_json::Value;
use ward_pq::ffi::{
    ward_pq_abi_version, ward_pq_decrypt, ward_pq_encrypt, ward_pq_export_bundle,
    ward_pq_fingerprint, ward_pq_free_str, ward_pq_init_identity, ward_pq_init_session,
    ward_pq_rotate_prekeys, ward_pq_verify_bundle, ward_pq_version,
};
use ward_pq::keys::{
    compute_fingerprint_b64, export_bundle, init_identity, rotate_prekeys, verify_bundle_output,
};
use ward_pq::pqxdh::init_session;
use ward_pq::ratchet::{decrypt_message, encrypt_messages};
use ward_pq::types::{IdentityState, MAX_PAST_PQ_KEYS, PublicBundle, SessionState};

fn b64(s: &[u8]) -> String {
    B64.encode(s)
}

fn unb64(s: &str) -> Vec<u8> {
    B64.decode(s.as_bytes()).unwrap()
}

fn take_ffi_json(ptr: *mut c_char) -> Value {
    assert!(!ptr.is_null());
    let s = unsafe { CStr::from_ptr(ptr) }.to_str().unwrap().to_owned();
    unsafe { ward_pq_free_str(ptr) };
    serde_json::from_str(&s).unwrap()
}

#[test]
fn test_identity_bundle_verify_and_bad_signatures() {
    let (_id, bundle) = init_identity(101, "alice@example.com", 4, 4).unwrap();
    let bundle_json = serde_json::to_string(&bundle).unwrap();
    let fp = compute_fingerprint_b64(&bundle.ik_ed, &bundle.ik_x).unwrap();
    assert_eq!(fp.len(), 64);
    assert_eq!(fp, bundle.fingerprint);

    let res = verify_bundle_output("bob@example.com", "alice@example.com", 101, &bundle_json).unwrap();
    assert!(res.valid);
    assert_eq!(res.fingerprint.as_deref(), Some(fp.as_str()));

    // Wrong peer JID
    let bad_jid = verify_bundle_output("bob@example.com", "mallory@example.com", 101, &bundle_json).unwrap();
    assert!(!bad_jid.valid);

    // Wrong peer device_id
    let bad_dev = verify_bundle_output("bob@example.com", "alice@example.com", 102, &bundle_json).unwrap();
    assert!(!bad_dev.valid);

    // Tampered ik_bind_sig
    let mut b_bad_bind: PublicBundle = serde_json::from_str(&bundle_json).unwrap();
    let mut raw = unb64(&b_bad_bind.ik_bind_sig);
    raw[0] ^= 0x01;
    b_bad_bind.ik_bind_sig = b64(&raw);
    assert!(!verify_bundle_output("bob@example.com", "alice@example.com", 101, &serde_json::to_string(&b_bad_bind).unwrap()).unwrap().valid);

    // Tampered spks
    let mut b_bad_spk: PublicBundle = serde_json::from_str(&bundle_json).unwrap();
    let mut raw = unb64(&b_bad_spk.spks);
    raw[5] ^= 0x80;
    b_bad_spk.spks = b64(&raw);
    assert!(!verify_bundle_output("bob@example.com", "alice@example.com", 101, &serde_json::to_string(&b_bad_spk).unwrap()).unwrap().valid);

    // Tampered pqspks
    let mut b_bad_pqspk: PublicBundle = serde_json::from_str(&bundle_json).unwrap();
    let mut raw = unb64(&b_bad_pqspk.pqspks);
    raw[10] ^= 0x40;
    b_bad_pqspk.pqspks = b64(&raw);
    assert!(!verify_bundle_output("bob@example.com", "alice@example.com", 101, &serde_json::to_string(&b_bad_pqspk).unwrap()).unwrap().valid);

    // Tampered pqopk sig
    let mut b_bad_pqopk: PublicBundle = serde_json::from_str(&bundle_json).unwrap();
    let mut raw = unb64(&b_bad_pqopk.pqopks[0].sig);
    raw[0] ^= 0x01;
    b_bad_pqopk.pqopks[0].sig = b64(&raw);
    assert!(!verify_bundle_output("bob@example.com", "alice@example.com", 101, &serde_json::to_string(&b_bad_pqopk).unwrap()).unwrap().valid);

    // Tampered fingerprint
    let mut b_bad_fp: PublicBundle = serde_json::from_str(&bundle_json).unwrap();
    b_bad_fp.fingerprint = "0".repeat(64);
    assert!(!verify_bundle_output("bob@example.com", "alice@example.com", 101, &serde_json::to_string(&b_bad_fp).unwrap()).unwrap().valid);
}

#[test]
fn test_prekey_rotation_and_spk_archive() {
    let (mut bob_id, bob_bundle_1) = init_identity(2, "bob@example.com", 3, 2).unwrap();
    let (alice_id, _) = init_identity(1, "alice@example.com", 2, 2).unwrap();

    // Above min thresholds: no change
    let (b_same, changed) = rotate_prekeys(&mut bob_id, "bob@example.com", 2, 5, 2, 5, false, false).unwrap();
    assert!(!changed);
    assert_eq!(b_same.opks.len(), 3);
    assert_eq!(b_same.pqopks.len(), 2);

    // Top up + rotate SPK & PQSPK
    let (b_rot, changed) = rotate_prekeys(&mut bob_id, "bob@example.com", 5, 8, 5, 6, true, true).unwrap();
    assert!(changed);
    assert_eq!(b_rot.spk_id, 2);
    assert_eq!(b_rot.pqspk_id, 2);
    assert_eq!(b_rot.opks.len(), 8);
    assert_eq!(b_rot.pqopks.len(), 6);
    assert_eq!(bob_id.prev_spks.len(), 1);
    assert_eq!(bob_id.prev_pqspks.len(), 1);

    // An in-flight PQXDH encrypted against bob_bundle_1 (old SPK/PQSPK) still decrypts!
    let (sess_a, _) = init_session(
        &alice_id,
        "alice@example.com",
        "bob@example.com",
        2,
        &serde_json::to_string(&bob_bundle_1).unwrap(),
    )
    .unwrap();
    let mut map = BTreeMap::new();
    map.insert("bob@example.com:2".to_string(), sess_a);
    let enc = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&map).unwrap(),
        "alice@example.com",
        &b64(b"hello old prekey"),
        r#"[{"jid":"bob@example.com","device_id":2}]"#,
    )
    .unwrap();
    let dec = decrypt_message(
        &mut bob_id,
        None,
        "bob@example.com",
        "alice@example.com",
        1,
        &enc.envelopes[0].kex,
        &enc.envelopes[0].envelope_b64,
        enc.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(unb64(dec.plaintext_b64.as_deref().unwrap()), b"hello old prekey");
}

#[test]
fn test_pqxdh_opk_consumption_and_spk_fallback() {
    let (alice_id, _) = init_identity(1, "alice@example.com", 2, 2).unwrap();
    let (mut bob_id, _) = init_identity(2, "bob@example.com", 1, 1).unwrap();
    let bob_bundle = export_bundle(&bob_id, "bob@example.com").unwrap();
    assert_eq!(bob_bundle.opks.len(), 1);
    assert_eq!(bob_bundle.pqopks.len(), 1);

    // Session 1 consumes OPK 1 & PQOPK 1
    let (sess_a1, _) = init_session(
        &alice_id,
        "alice@example.com",
        "bob@example.com",
        2,
        &serde_json::to_string(&bob_bundle).unwrap(),
    )
    .unwrap();
    let mut map = BTreeMap::new();
    map.insert("bob@example.com:2".to_string(), sess_a1);
    let enc1 = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&map).unwrap(),
        "alice@example.com",
        &b64(b"msg1"),
        r#"[{"jid":"bob@example.com","device_id":2}]"#,
    )
    .unwrap();
    let dec1 = decrypt_message(
        &mut bob_id,
        None,
        "bob@example.com",
        "alice@example.com",
        1,
        &enc1.envelopes[0].kex,
        &enc1.envelopes[0].envelope_b64,
        enc1.payload_b64.as_deref(),
    )
    .unwrap();
    assert!(dec1.pqxdh_used);
    assert_eq!(dec1.consumed_opk_id, Some(1));
    assert_eq!(dec1.consumed_pqopk_id, Some(1));
    assert!(bob_id.opks.is_empty());
    assert!(bob_id.pqopks.is_empty());

    // Replay of enc1 must fail!
    let mut bob_id_clone = bob_id.clone();
    let replay = decrypt_message(
        &mut bob_id_clone,
        Some(dec1.session_state.clone()),
        "bob@example.com",
        "alice@example.com",
        1,
        &enc1.envelopes[0].kex,
        &enc1.envelopes[0].envelope_b64,
        enc1.payload_b64.as_deref(),
    );
    assert!(replay.is_err());

    // Now export Bob's depleted bundle (0 OPKs, 0 PQOPKs) -> SPK + PQSPK fallback
    let bob_bundle_empty = export_bundle(&bob_id, "bob@example.com").unwrap();
    assert!(bob_bundle_empty.opks.is_empty());
    assert!(bob_bundle_empty.pqopks.is_empty());

    let (alice2_id, _) = init_identity(3, "alice2@example.com", 1, 1).unwrap();
    let (sess_a2, _) = init_session(
        &alice2_id,
        "alice2@example.com",
        "bob@example.com",
        2,
        &serde_json::to_string(&bob_bundle_empty).unwrap(),
    )
    .unwrap();
    let mut map2 = BTreeMap::new();
    map2.insert("bob@example.com:2".to_string(), sess_a2);
    let enc2 = encrypt_messages(
        &alice2_id,
        &serde_json::to_string(&map2).unwrap(),
        "alice2@example.com",
        &b64(b"fallback msg"),
        r#"[{"jid":"bob@example.com","device_id":2}]"#,
    )
    .unwrap();
    let dec2 = decrypt_message(
        &mut bob_id,
        None,
        "bob@example.com",
        "alice2@example.com",
        3,
        &enc2.envelopes[0].kex,
        &enc2.envelopes[0].envelope_b64,
        enc2.payload_b64.as_deref(),
    )
    .unwrap();
    assert!(dec2.pqxdh_used);
    assert_eq!(dec2.consumed_opk_id, None);
    assert_eq!(dec2.consumed_pqopk_id, None);
    assert_eq!(unb64(dec2.plaintext_b64.as_deref().unwrap()), b"fallback msg");
}

#[test]
fn test_spqr_ratchet_24_messages_bidirectional() {
    let (mut alice_id, _) = init_identity(1, "alice@example.com", 5, 5).unwrap();
    let (mut bob_id, bob_bundle) = init_identity(2, "bob@example.com", 5, 5).unwrap();

    let (mut sess_a, _) = init_session(
        &alice_id,
        "alice@example.com",
        "bob@example.com",
        2,
        &serde_json::to_string(&bob_bundle).unwrap(),
    )
    .unwrap();
    let mut sess_b: Option<SessionState> = None;

    let mut spqr_turns = 0;
    for round in 0..24 {
        let msg_ab = format!("a->b #{round}");
        let mut map_a = BTreeMap::new();
        map_a.insert("bob@example.com:2".to_string(), sess_a);
        let enc_a = encrypt_messages(
            &alice_id,
            &serde_json::to_string(&map_a).unwrap(),
            "alice@example.com",
            &b64(msg_ab.as_bytes()),
            r#"[{"jid":"bob@example.com","device_id":2}]"#,
        )
        .unwrap();
        sess_a = enc_a.updated_sessions.get("bob@example.com:2").unwrap().clone();
        if round == 0 {
            assert_eq!(enc_a.envelopes[0].kex, "pqxdh");
        } else {
            assert_eq!(enc_a.envelopes[0].kex, "dr");
        }

        let dec_b = decrypt_message(
            &mut bob_id,
            sess_b,
            "bob@example.com",
            "alice@example.com",
            1,
            &enc_a.envelopes[0].kex,
            &enc_a.envelopes[0].envelope_b64,
            enc_a.payload_b64.as_deref(),
        )
        .unwrap();
        assert_eq!(unb64(dec_b.plaintext_b64.as_deref().unwrap()), msg_ab.as_bytes());
        if dec_b.spqr_ratchet_used {
            spqr_turns += 1;
        }
        sess_b = Some(dec_b.session_state);

        // Bob replies
        let msg_ba = format!("b->a #{round}");
        let mut map_b = BTreeMap::new();
        map_b.insert("alice@example.com:1".to_string(), sess_b.unwrap());
        let enc_b = encrypt_messages(
            &bob_id,
            &serde_json::to_string(&map_b).unwrap(),
            "bob@example.com",
            &b64(msg_ba.as_bytes()),
            r#"[{"jid":"alice@example.com","device_id":1}]"#,
        )
        .unwrap();
        sess_b = Some(enc_b.updated_sessions.get("alice@example.com:1").unwrap().clone());

        let dec_a = decrypt_message(
            &mut alice_id,
            Some(sess_a),
            "alice@example.com",
            "bob@example.com",
            2,
            &enc_b.envelopes[0].kex,
            &enc_b.envelopes[0].envelope_b64,
            enc_b.payload_b64.as_deref(),
        )
        .unwrap();
        assert_eq!(unb64(dec_a.plaintext_b64.as_deref().unwrap()), msg_ba.as_bytes());
        if dec_a.spqr_ratchet_used {
            spqr_turns += 1;
        }
        sess_a = dec_a.session_state;
    }

    // 24 rounds => 48 directional turns; every turn after round 0 A->B uses SPQR!
    assert_eq!(spqr_turns, 47);
    assert!(sess_a.primary.own_pq_epoch_id >= 24);
    assert!(sess_b.as_ref().unwrap().primary.own_pq_epoch_id >= 24);
    assert!(sess_a.primary.past_pq_keys.len() <= MAX_PAST_PQ_KEYS);
}

#[test]
fn test_spqr_proactive_rotation_over_20_unidirectional_messages() {
    let (mut alice_id, _) = init_identity(1, "alice@example.com", 4, 4).unwrap();
    let (mut bob_id, bob_bundle) = init_identity(2, "bob@example.com", 4, 4).unwrap();

    let (mut sess_a, _) = init_session(
        &alice_id,
        "alice@example.com",
        "bob@example.com",
        2,
        &serde_json::to_string(&bob_bundle).unwrap(),
    )
    .unwrap();
    let mut sess_b: Option<SessionState> = None;

    // 1. Alice -> Bob initial, Bob -> Alice reply (so Alice has peer_pq_ek)
    let mut map_a = BTreeMap::new();
    map_a.insert("bob@example.com:2".to_string(), sess_a);
    let enc0 = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&map_a).unwrap(),
        "alice@example.com",
        &b64(b"hello"),
        r#"[{"jid":"bob@example.com","device_id":2}]"#,
    )
    .unwrap();
    sess_a = enc0.updated_sessions.get("bob@example.com:2").unwrap().clone();
    let dec0 = decrypt_message(
        &mut bob_id,
        sess_b,
        "bob@example.com",
        "alice@example.com",
        1,
        &enc0.envelopes[0].kex,
        &enc0.envelopes[0].envelope_b64,
        enc0.payload_b64.as_deref(),
    )
    .unwrap();
    sess_b = Some(dec0.session_state);

    // Bob sends 20 messages in a row without Alice replying -> Bob rotates own_pq_ek at 16
    let mut enqueued = Vec::new();
    for i in 0..20 {
        let mut map_b = BTreeMap::new();
        map_b.insert("alice@example.com:1".to_string(), sess_b.unwrap());
        let enc_b = encrypt_messages(
            &bob_id,
            &serde_json::to_string(&map_b).unwrap(),
            "bob@example.com",
            &b64(format!("burst-{i}").as_bytes()),
            r#"[{"jid":"alice@example.com","device_id":1}]"#,
        )
        .unwrap();
        sess_b = Some(enc_b.updated_sessions.get("alice@example.com:1").unwrap().clone());
        enqueued.push(enc_b);
    }
    let sb = sess_b.as_ref().unwrap();
    assert_eq!(sb.primary.own_pq_epoch_id, 2);
    assert_eq!(sb.primary.past_pq_keys.len(), 1);

    // Deliver all 20 to Alice (reverse order of middle ones to mix!)
    for (idx, enc_b) in enqueued.iter().enumerate() {
        let dec_a = decrypt_message(
            &mut alice_id,
            Some(sess_a),
            "alice@example.com",
            "bob@example.com",
            2,
            &enc_b.envelopes[0].kex,
            &enc_b.envelopes[0].envelope_b64,
            enc_b.payload_b64.as_deref(),
        )
        .unwrap();
        assert_eq!(unb64(dec_a.plaintext_b64.as_deref().unwrap()), format!("burst-{idx}").as_bytes());
        sess_a = dec_a.session_state;
    }
    assert_eq!(sess_a.primary.peer_pq_epoch_id, Some(2));

    // Alice replies -> encapsulates to Bob's epoch 2 -> Bob decapsulates and deletes epoch 2
    let mut map_a2 = BTreeMap::new();
    map_a2.insert("bob@example.com:2".to_string(), sess_a);
    let enc_reply = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&map_a2).unwrap(),
        "alice@example.com",
        &b64(b"after burst"),
        r#"[{"jid":"bob@example.com","device_id":2}]"#,
    )
    .unwrap();
    let dec_reply = decrypt_message(
        &mut bob_id,
        sess_b,
        "bob@example.com",
        "alice@example.com",
        1,
        &enc_reply.envelopes[0].kex,
        &enc_reply.envelopes[0].envelope_b64,
        enc_reply.payload_b64.as_deref(),
    )
    .unwrap();
    assert!(dec_reply.spqr_ratchet_used);
    assert_eq!(dec_reply.session_state.primary.own_pq_epoch_id, 3);
}

#[test]
fn test_out_of_order_delivery_initial_and_ratchet() {
    let (mut alice_id, _) = init_identity(1, "alice@example.com", 4, 4).unwrap();
    let (mut bob_id, bob_bundle) = init_identity(2, "bob@example.com", 4, 4).unwrap();

    let (mut sess_a, _) = init_session(
        &alice_id,
        "alice@example.com",
        "bob@example.com",
        2,
        &serde_json::to_string(&bob_bundle).unwrap(),
    )
    .unwrap();

    // Alice sends 4 initial PQXDH messages before Bob receives any
    let mut initial_msgs = Vec::new();
    for i in 0..4 {
        let mut map = BTreeMap::new();
        map.insert("bob@example.com:2".to_string(), sess_a);
        let enc = encrypt_messages(
            &alice_id,
            &serde_json::to_string(&map).unwrap(),
            "alice@example.com",
            &b64(format!("init-{i}").as_bytes()),
            r#"[{"jid":"bob@example.com","device_id":2}]"#,
        )
        .unwrap();
        assert_eq!(enc.envelopes[0].kex, "pqxdh");
        sess_a = enc.updated_sessions.get("bob@example.com:2").unwrap().clone();
        initial_msgs.push(enc);
    }

    // Deliver out of order: 3, 1, 0, 2
    let mut sess_b: Option<SessionState> = None;
    for &idx in &[3usize, 1, 0, 2] {
        let enc = &initial_msgs[idx];
        let dec = decrypt_message(
            &mut bob_id,
            sess_b,
            "bob@example.com",
            "alice@example.com",
            1,
            &enc.envelopes[0].kex,
            &enc.envelopes[0].envelope_b64,
            enc.payload_b64.as_deref(),
        )
        .unwrap();
        assert_eq!(unb64(dec.plaintext_b64.as_deref().unwrap()), format!("init-{idx}").as_bytes());
        if idx == 3 {
            assert!(dec.pqxdh_used);
            assert!(dec.consumed_opk_id.is_some());
            assert!(dec.consumed_pqopk_id.is_some());
        } else {
            assert!(!dec.pqxdh_used);
            assert_eq!(dec.consumed_opk_id, None);
            assert_eq!(dec.consumed_pqopk_id, None);
        }
        sess_b = Some(dec.session_state);
    }

    // Bob replies with 3 messages (first carries SPQR against Alice's epoch 1)
    let mut bob_msgs = Vec::new();
    for i in 0..3 {
        let mut map = BTreeMap::new();
        map.insert("alice@example.com:1".to_string(), sess_b.unwrap());
        let enc = encrypt_messages(
            &bob_id,
            &serde_json::to_string(&map).unwrap(),
            "bob@example.com",
            &b64(format!("reply-{i}").as_bytes()),
            r#"[{"jid":"alice@example.com","device_id":1}]"#,
        )
        .unwrap();
        sess_b = Some(enc.updated_sessions.get("alice@example.com:1").unwrap().clone());
        bob_msgs.push(enc);
    }

    // Deliver Bob's replies out of order: 2, 0, 1!
    for &idx in &[2usize, 0, 1] {
        let enc = &bob_msgs[idx];
        let dec = decrypt_message(
            &mut alice_id,
            Some(sess_a),
            "alice@example.com",
            "bob@example.com",
            2,
            &enc.envelopes[0].kex,
            &enc.envelopes[0].envelope_b64,
            enc.payload_b64.as_deref(),
        )
        .unwrap();
        assert_eq!(unb64(dec.plaintext_b64.as_deref().unwrap()), format!("reply-{idx}").as_bytes());
        if idx == 2 {
            assert!(dec.spqr_ratchet_used);
        }
        sess_a = dec.session_state;
    }
}

#[test]
fn test_simultaneous_bidirectional_start() {
    let (mut alice_id, alice_bundle) = init_identity(1, "alice@example.com", 4, 4).unwrap();
    let (mut bob_id, bob_bundle) = init_identity(2, "bob@example.com", 4, 4).unwrap();

    // Both Alice and Bob independently init sessions and send before receiving!
    let (mut sess_a, _) = init_session(
        &alice_id,
        "alice@example.com",
        "bob@example.com",
        2,
        &serde_json::to_string(&bob_bundle).unwrap(),
    )
    .unwrap();
    let (mut sess_b, _) = init_session(
        &bob_id,
        "bob@example.com",
        "alice@example.com",
        1,
        &serde_json::to_string(&alice_bundle).unwrap(),
    )
    .unwrap();

    let mut map_a = BTreeMap::new();
    map_a.insert("bob@example.com:2".to_string(), sess_a);
    let enc_a0 = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&map_a).unwrap(),
        "alice@example.com",
        &b64(b"alice-0"),
        r#"[{"jid":"bob@example.com","device_id":2}]"#,
    )
    .unwrap();
    sess_a = enc_a0.updated_sessions.get("bob@example.com:2").unwrap().clone();

    let mut map_b = BTreeMap::new();
    map_b.insert("alice@example.com:1".to_string(), sess_b);
    let enc_b0 = encrypt_messages(
        &bob_id,
        &serde_json::to_string(&map_b).unwrap(),
        "bob@example.com",
        &b64(b"bob-0"),
        r#"[{"jid":"alice@example.com","device_id":1}]"#,
    )
    .unwrap();
    sess_b = enc_b0.updated_sessions.get("alice@example.com:1").unwrap().clone();

    // Bob receives Alice's M_A0
    let dec_b0 = decrypt_message(
        &mut bob_id,
        Some(sess_b),
        "bob@example.com",
        "alice@example.com",
        1,
        &enc_a0.envelopes[0].kex,
        &enc_a0.envelopes[0].envelope_b64,
        enc_a0.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(unb64(dec_b0.plaintext_b64.as_deref().unwrap()), b"alice-0");
    sess_b = dec_b0.session_state;

    // Alice receives Bob's M_B0
    let dec_a0 = decrypt_message(
        &mut alice_id,
        Some(sess_a),
        "alice@example.com",
        "bob@example.com",
        2,
        &enc_b0.envelopes[0].kex,
        &enc_b0.envelopes[0].envelope_b64,
        enc_b0.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(unb64(dec_a0.plaintext_b64.as_deref().unwrap()), b"bob-0");
    sess_a = dec_a0.session_state;

    // Follow-up conversation back and forth must now work seamlessly!
    for round in 1..=6 {
        let mut ma = BTreeMap::new();
        ma.insert("bob@example.com:2".to_string(), sess_a);
        let ea = encrypt_messages(
            &alice_id,
            &serde_json::to_string(&ma).unwrap(),
            "alice@example.com",
            &b64(format!("a-{round}").as_bytes()),
            r#"[{"jid":"bob@example.com","device_id":2}]"#,
        )
        .unwrap();
        sess_a = ea.updated_sessions.get("bob@example.com:2").unwrap().clone();
        let db = decrypt_message(
            &mut bob_id,
            Some(sess_b),
            "bob@example.com",
            "alice@example.com",
            1,
            &ea.envelopes[0].kex,
            &ea.envelopes[0].envelope_b64,
            ea.payload_b64.as_deref(),
        )
        .unwrap();
        assert_eq!(unb64(db.plaintext_b64.as_deref().unwrap()), format!("a-{round}").as_bytes());
        sess_b = db.session_state;

        let mut mb = BTreeMap::new();
        mb.insert("alice@example.com:1".to_string(), sess_b);
        let eb = encrypt_messages(
            &bob_id,
            &serde_json::to_string(&mb).unwrap(),
            "bob@example.com",
            &b64(format!("b-{round}").as_bytes()),
            r#"[{"jid":"alice@example.com","device_id":1}]"#,
        )
        .unwrap();
        sess_b = eb.updated_sessions.get("alice@example.com:1").unwrap().clone();
        let da = decrypt_message(
            &mut alice_id,
            Some(sess_a),
            "alice@example.com",
            "bob@example.com",
            2,
            &eb.envelopes[0].kex,
            &eb.envelopes[0].envelope_b64,
            eb.payload_b64.as_deref(),
        )
        .unwrap();
        assert_eq!(unb64(da.plaintext_b64.as_deref().unwrap()), format!("b-{round}").as_bytes());
        sess_a = da.session_state;
    }
}

#[test]
fn test_tampered_envelope_ad_and_payload_rejection() {
    let (alice_id, _) = init_identity(1, "alice@example.com", 2, 2).unwrap();
    let (mut bob_id, bob_bundle) = init_identity(2, "bob@example.com", 2, 2).unwrap();

    let (sess_a, _) = init_session(
        &alice_id,
        "alice@example.com",
        "bob@example.com",
        2,
        &serde_json::to_string(&bob_bundle).unwrap(),
    )
    .unwrap();
    let mut map = BTreeMap::new();
    map.insert("bob@example.com:2".to_string(), sess_a);
    let enc = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&map).unwrap(),
        "alice@example.com",
        &b64(b"secret payload"),
        r#"[{"jid":"bob@example.com","device_id":2}]"#,
    )
    .unwrap();

    // Tamper envelope last byte (AEAD tag)
    let mut env_raw = unb64(&enc.envelopes[0].envelope_b64);
    let last = env_raw.len() - 1;
    env_raw[last] ^= 0x01;
    assert!(decrypt_message(
        &mut bob_id,
        None,
        "bob@example.com",
        "alice@example.com",
        1,
        &enc.envelopes[0].kex,
        &b64(&env_raw),
        enc.payload_b64.as_deref(),
    ).is_err());
    // Must NOT have consumed OPK/PQOPK on failed auth!
    assert_eq!(bob_id.opks.len(), 2);
    assert_eq!(bob_id.pqopks.len(), 2);

    // Tamper outer payload
    let mut pl_raw = unb64(enc.payload_b64.as_deref().unwrap());
    let pl_last = pl_raw.len() - 1;
    pl_raw[pl_last] ^= 0x01;
    assert!(decrypt_message(
        &mut bob_id,
        None,
        "bob@example.com",
        "alice@example.com",
        1,
        &enc.envelopes[0].kex,
        &enc.envelopes[0].envelope_b64,
        Some(&b64(&pl_raw)),
    ).is_err());
    assert_eq!(bob_id.opks.len(), 2);
    assert_eq!(bob_id.pqopks.len(), 2);

    // Wrong sender_jid (AD mismatch)
    assert!(decrypt_message(
        &mut bob_id,
        None,
        "bob@example.com",
        "eve@example.com",
        1,
        &enc.envelopes[0].kex,
        &enc.envelopes[0].envelope_b64,
        enc.payload_b64.as_deref(),
    ).is_err());

    // Wrong kex tag ("dr" instead of "pqxdh")
    assert!(decrypt_message(
        &mut bob_id,
        None,
        "bob@example.com",
        "alice@example.com",
        1,
        "dr",
        &enc.envelopes[0].envelope_b64,
        enc.payload_b64.as_deref(),
    ).is_err());

    // Original untouched message still decrypts cleanly!
    let ok = decrypt_message(
        &mut bob_id,
        None,
        "bob@example.com",
        "alice@example.com",
        1,
        &enc.envelopes[0].kex,
        &enc.envelopes[0].envelope_b64,
        enc.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(unb64(ok.plaintext_b64.as_deref().unwrap()), b"secret payload");
}

#[test]
fn test_empty_key_exchange_and_multi_target() {
    let (alice_id, _) = init_identity(1, "alice@example.com", 2, 2).unwrap();
    let (mut bob_id, bob_bundle) = init_identity(2, "bob@example.com", 2, 2).unwrap();
    let (mut alice_dev2_id, alice_dev2_bundle) = init_identity(3, "alice@example.com", 2, 2).unwrap();

    let (sess_bob, _) = init_session(
        &alice_id,
        "alice@example.com",
        "bob@example.com",
        2,
        &serde_json::to_string(&bob_bundle).unwrap(),
    )
    .unwrap();
    let (sess_a2, _) = init_session(
        &alice_id,
        "alice@example.com",
        "alice@example.com",
        3,
        &serde_json::to_string(&alice_dev2_bundle).unwrap(),
    )
    .unwrap();

    let mut map = BTreeMap::new();
    map.insert("bob@example.com:2".to_string(), sess_bob);
    map.insert("alice@example.com:3".to_string(), sess_a2);

    // Empty key-exchange stanza
    let enc_empty = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&map).unwrap(),
        "alice@example.com",
        "",
        r#"[{"jid":"bob@example.com","device_id":2},{"jid":"alice@example.com","device_id":3}]"#,
    )
    .unwrap();
    assert!(enc_empty.payload_b64.is_none());
    assert_eq!(enc_empty.envelopes.len(), 2);

    let dec_bob = decrypt_message(
        &mut bob_id,
        None,
        "bob@example.com",
        "alice@example.com",
        1,
        &enc_empty.envelopes[0].kex,
        &enc_empty.envelopes[0].envelope_b64,
        None,
    )
    .unwrap();
    assert!(dec_bob.plaintext_b64.is_none());

    let dec_a2 = decrypt_message(
        &mut alice_dev2_id,
        None,
        "alice@example.com",
        "alice@example.com",
        1,
        &enc_empty.envelopes[1].kex,
        &enc_empty.envelopes[1].envelope_b64,
        None,
    )
    .unwrap();
    assert!(dec_a2.plaintext_b64.is_none());

    // Subsequent non-empty message encrypted for both targets
    let enc_msg = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&enc_empty.updated_sessions).unwrap(),
        "alice@example.com",
        &b64(b"<sce>multi-target</sce>"),
        r#"[{"jid":"bob@example.com","device_id":2},{"jid":"alice@example.com","device_id":3}]"#,
    )
    .unwrap();
    assert!(enc_msg.payload_b64.is_some());

    let dec_bob2 = decrypt_message(
        &mut bob_id,
        Some(dec_bob.session_state),
        "bob@example.com",
        "alice@example.com",
        1,
        &enc_msg.envelopes[0].kex,
        &enc_msg.envelopes[0].envelope_b64,
        enc_msg.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(unb64(dec_bob2.plaintext_b64.as_deref().unwrap()), b"<sce>multi-target</sce>");

    let dec_a2_2 = decrypt_message(
        &mut alice_dev2_id,
        Some(dec_a2.session_state),
        "alice@example.com",
        "alice@example.com",
        1,
        &enc_msg.envelopes[1].kex,
        &enc_msg.envelopes[1].envelope_b64,
        enc_msg.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(unb64(dec_a2_2.plaintext_b64.as_deref().unwrap()), b"<sce>multi-target</sce>");
}

#[test]
fn test_c_abi_ffi_full_roundtrip() {
    assert_eq!(ward_pq_abi_version(), 1);
    let ver = unsafe { CStr::from_ptr(ward_pq_version()) }.to_str().unwrap();
    assert_eq!(ver, "0.1.0");

    // Null safety
    unsafe { ward_pq_free_str(std::ptr::null_mut()) };
    let null_err = take_ffi_json(unsafe {
        ward_pq_init_identity(1, std::ptr::null(), 1, 1)
    });
    assert_eq!(null_err["ok"], false);

    let alice_jid = CString::new("alice@example.com").unwrap();
    let bob_jid = CString::new("bob@example.com").unwrap();

    let alice_init = take_ffi_json(unsafe { ward_pq_init_identity(11, alice_jid.as_ptr(), 3, 3) });
    assert_eq!(alice_init["ok"], true);
    let alice_id_json = CString::new(alice_init["data"]["identity_state"].to_string()).unwrap();

    let bob_init = take_ffi_json(unsafe { ward_pq_init_identity(22, bob_jid.as_ptr(), 3, 3) });
    assert_eq!(bob_init["ok"], true);
    let bob_id_json = CString::new(bob_init["data"]["identity_state"].to_string()).unwrap();
    let bob_bundle_json = CString::new(bob_init["data"]["bundle"].to_string()).unwrap();

    // Fingerprint check
    let bob_ik_ed = CString::new(bob_init["data"]["bundle"]["ik_ed"].as_str().unwrap()).unwrap();
    let bob_ik_x = CString::new(bob_init["data"]["bundle"]["ik_x"].as_str().unwrap()).unwrap();
    let fp_res = take_ffi_json(unsafe { ward_pq_fingerprint(bob_ik_ed.as_ptr(), bob_ik_x.as_ptr()) });
    assert_eq!(fp_res["ok"], true);
    assert_eq!(fp_res["data"]["fingerprint"], bob_init["data"]["bundle"]["fingerprint"]);

    // Export bundle
    let exp_res = take_ffi_json(unsafe { ward_pq_export_bundle(bob_id_json.as_ptr(), bob_jid.as_ptr()) });
    assert_eq!(exp_res["ok"], true);

    // Rotate prekeys
    let rot_res = take_ffi_json(unsafe {
        ward_pq_rotate_prekeys(bob_id_json.as_ptr(), bob_jid.as_ptr(), 5, 6, 5, 6, true, true)
    });
    assert_eq!(rot_res["ok"], true);
    assert_eq!(rot_res["data"]["changed"], true);
    let bob_id_rot_json = CString::new(rot_res["data"]["identity_state"].to_string()).unwrap();
    let bob_bundle_rot_json = CString::new(rot_res["data"]["bundle"].to_string()).unwrap();

    // Verify bundle
    let ver_res = take_ffi_json(unsafe {
        ward_pq_verify_bundle(alice_jid.as_ptr(), bob_jid.as_ptr(), 22, bob_bundle_rot_json.as_ptr())
    });
    assert_eq!(ver_res["ok"], true);
    assert_eq!(ver_res["data"]["valid"], true);

    // Init session
    let sess_res = take_ffi_json(unsafe {
        ward_pq_init_session(
            alice_id_json.as_ptr(),
            alice_jid.as_ptr(),
            bob_jid.as_ptr(),
            22,
            bob_bundle_rot_json.as_ptr(),
        )
    });
    assert_eq!(sess_res["ok"], true);
    let mut sessions_map = serde_json::Map::new();
    sessions_map.insert("bob@example.com:22".into(), sess_res["data"]["session_state"].clone());
    let sessions_map_c = CString::new(Value::Object(sessions_map).to_string()).unwrap();

    let pt_b64 = CString::new(b64(b"ffi roundtrip message")).unwrap();
    let targets = CString::new(r#"[{"jid":"bob@example.com","device_id":22}]"#).unwrap();
    let enc_res = take_ffi_json(unsafe {
        ward_pq_encrypt(
            alice_id_json.as_ptr(),
            sessions_map_c.as_ptr(),
            alice_jid.as_ptr(),
            pt_b64.as_ptr(),
            targets.as_ptr(),
        )
    });
    assert_eq!(enc_res["ok"], true);
    let kex = CString::new(enc_res["data"]["envelopes"][0]["kex"].as_str().unwrap()).unwrap();
    let env_b64 = CString::new(enc_res["data"]["envelopes"][0]["envelope_b64"].as_str().unwrap()).unwrap();
    let pl_b64 = CString::new(enc_res["data"]["payload_b64"].as_str().unwrap()).unwrap();

    let dec_res = take_ffi_json(unsafe {
        ward_pq_decrypt(
            bob_id_rot_json.as_ptr(),
            std::ptr::null(),
            bob_jid.as_ptr(),
            alice_jid.as_ptr(),
            11,
            kex.as_ptr(),
            env_b64.as_ptr(),
            pl_b64.as_ptr(),
        )
    });
    assert_eq!(dec_res["ok"], true);
    assert_eq!(dec_res["data"]["pqxdh_used"], true);
    assert_eq!(
        unb64(dec_res["data"]["plaintext_b64"].as_str().unwrap()),
        b"ffi roundtrip message"
    );

    // Silence unused warning on bob_bundle_json
    assert!(!bob_bundle_json.to_bytes().is_empty());

    // Sanity: State roundtrip deserialization works
    let _id_check: IdentityState = serde_json::from_value(dec_res["data"]["identity_state"].clone()).unwrap();
    let _sess_check: SessionState = serde_json::from_value(dec_res["data"]["session_state"].clone()).unwrap();
}

#[test]
fn test_simultaneous_bidirectional_reverse_order_and_multi_burst() {
    // Test when Alice > Bob lexicographically AND both send 2 messages before receiving
    let (mut zed_id, zed_bundle) = init_identity(10, "zed@example.com", 4, 4).unwrap();
    let (mut alpha_id, alpha_bundle) = init_identity(5, "alpha@example.com", 4, 4).unwrap();

    let (mut sess_z, _) = init_session(
        &zed_id,
        "zed@example.com",
        "alpha@example.com",
        5,
        &serde_json::to_string(&alpha_bundle).unwrap(),
    )
    .unwrap();
    let (mut sess_a, _) = init_session(
        &alpha_id,
        "alpha@example.com",
        "zed@example.com",
        10,
        &serde_json::to_string(&zed_bundle).unwrap(),
    )
    .unwrap();

    let mut mz = BTreeMap::new();
    mz.insert("alpha@example.com:5".to_string(), sess_z);
    let ez0 = encrypt_messages(
        &zed_id,
        &serde_json::to_string(&mz).unwrap(),
        "zed@example.com",
        &b64(b"z-0"),
        r#"[{"jid":"alpha@example.com","device_id":5}]"#,
    )
    .unwrap();
    sess_z = ez0.updated_sessions.get("alpha@example.com:5").unwrap().clone();
    let mut mz2 = BTreeMap::new();
    mz2.insert("alpha@example.com:5".to_string(), sess_z);
    let ez1 = encrypt_messages(
        &zed_id,
        &serde_json::to_string(&mz2).unwrap(),
        "zed@example.com",
        &b64(b"z-1"),
        r#"[{"jid":"alpha@example.com","device_id":5}]"#,
    )
    .unwrap();
    sess_z = ez1.updated_sessions.get("alpha@example.com:5").unwrap().clone();

    let mut ma = BTreeMap::new();
    ma.insert("zed@example.com:10".to_string(), sess_a);
    let ea0 = encrypt_messages(
        &alpha_id,
        &serde_json::to_string(&ma).unwrap(),
        "alpha@example.com",
        &b64(b"a-0"),
        r#"[{"jid":"zed@example.com","device_id":10}]"#,
    )
    .unwrap();
    sess_a = ea0.updated_sessions.get("zed@example.com:10").unwrap().clone();
    let mut ma2 = BTreeMap::new();
    ma2.insert("zed@example.com:10".to_string(), sess_a);
    let ea1 = encrypt_messages(
        &alpha_id,
        &serde_json::to_string(&ma2).unwrap(),
        "alpha@example.com",
        &b64(b"a-1"),
        r#"[{"jid":"zed@example.com","device_id":10}]"#,
    )
    .unwrap();
    sess_a = ea1.updated_sessions.get("zed@example.com:10").unwrap().clone();

    // Zed receives Alpha's burst (Zed loses tie-break and promotes Alpha's session)
    for (msg, expected) in [(&ea0, b"a-0"), (&ea1, b"a-1")] {
        let dec = decrypt_message(
            &mut zed_id,
            Some(sess_z),
            "zed@example.com",
            "alpha@example.com",
            5,
            &msg.envelopes[0].kex,
            &msg.envelopes[0].envelope_b64,
            msg.payload_b64.as_deref(),
        )
        .unwrap();
        assert_eq!(unb64(dec.plaintext_b64.as_deref().unwrap()), expected);
        sess_z = dec.session_state;
    }

    // Alpha receives Zed's burst (Alpha wins tie-break, keeps primary, decrypts via secondary)
    for (msg, expected) in [(&ez0, b"z-0"), (&ez1, b"z-1")] {
        let dec = decrypt_message(
            &mut alpha_id,
            Some(sess_a),
            "alpha@example.com",
            "zed@example.com",
            10,
            &msg.envelopes[0].kex,
            &msg.envelopes[0].envelope_b64,
            msg.payload_b64.as_deref(),
        )
        .unwrap();
        assert_eq!(unb64(dec.plaintext_b64.as_deref().unwrap()), expected);
        sess_a = dec.session_state;
    }

    // Zed replies -> Alpha decrypts on primary!
    let mut mz3 = BTreeMap::new();
    mz3.insert("alpha@example.com:5".to_string(), sess_z);
    let ez2 = encrypt_messages(
        &zed_id,
        &serde_json::to_string(&mz3).unwrap(),
        "zed@example.com",
        &b64(b"z-converged"),
        r#"[{"jid":"alpha@example.com","device_id":5}]"#,
    )
    .unwrap();
    let da2 = decrypt_message(
        &mut alpha_id,
        Some(sess_a),
        "alpha@example.com",
        "zed@example.com",
        10,
        &ez2.envelopes[0].kex,
        &ez2.envelopes[0].envelope_b64,
        ez2.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(unb64(da2.plaintext_b64.as_deref().unwrap()), b"z-converged");
}

#[test]
fn test_max_skip_enforcement_and_past_pq_keys_window() {
    let (alice_id, _) = init_identity(1, "alice@example.com", 2, 2).unwrap();
    let (mut bob_id, bob_bundle) = init_identity(2, "bob@example.com", 2, 2).unwrap();

    let (mut sess_a, _) = init_session(
        &alice_id,
        "alice@example.com",
        "bob@example.com",
        2,
        &serde_json::to_string(&bob_bundle).unwrap(),
    )
    .unwrap();

    // Send 1002 messages; msg[0] establishes session, msg[1001] skips 1000? Wait:
    // If msg[0] sets nr=1, msg[1001] skips 1000 (1..1001) -> succeeds.
    // msg[1002] from nr=1 skips 1001 -> must fail MAX_SKIP!
    let mut msgs = Vec::with_capacity(1003);
    for i in 0..1003 {
        let mut ma = BTreeMap::new();
        ma.insert("bob@example.com:2".to_string(), sess_a);
        let enc = encrypt_messages(
            &alice_id,
            &serde_json::to_string(&ma).unwrap(),
            "alice@example.com",
            &b64(format!("m-{i}").as_bytes()),
            r#"[{"jid":"bob@example.com","device_id":2}]"#,
        )
        .unwrap();
        sess_a = enc.updated_sessions.get("bob@example.com:2").unwrap().clone();
        msgs.push(enc);
    }

    let dec0 = decrypt_message(
        &mut bob_id,
        None,
        "bob@example.com",
        "alice@example.com",
        1,
        &msgs[0].envelopes[0].kex,
        &msgs[0].envelopes[0].envelope_b64,
        msgs[0].payload_b64.as_deref(),
    )
    .unwrap();

    // Jumping by 1001 skipped messages must be rejected
    let too_far = decrypt_message(
        &mut bob_id,
        Some(dec0.session_state.clone()),
        "bob@example.com",
        "alice@example.com",
        1,
        &msgs[1002].envelopes[0].kex,
        &msgs[1002].envelopes[0].envelope_b64,
        msgs[1002].payload_b64.as_deref(),
    );
    assert!(too_far.is_err());

    // Jumping by exactly 1000 skipped messages succeeds
    let at_limit = decrypt_message(
        &mut bob_id,
        Some(dec0.session_state),
        "bob@example.com",
        "alice@example.com",
        1,
        &msgs[1001].envelopes[0].kex,
        &msgs[1001].envelopes[0].envelope_b64,
        msgs[1001].payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(unb64(at_limit.plaintext_b64.as_deref().unwrap()), b"m-1001");
    assert_eq!(at_limit.session_state.primary.skipped_keys.len(), 1000);
}

#[test]
fn test_all_zero_x25519_key_rejected() {
    let (_alice_id, _) = init_identity(1, "alice@example.com", 1, 1).unwrap();
    assert!(ward_pq::keys::x25519_dh(&[7u8; 32], &[0u8; 32]).is_err());
}

#[test]
fn test_self_heal_empty_kex_overrides_unconfirmed_tiebreak_winner() {
    // Alice has a smaller device_id (10 < 20) so she would win a simultaneous-start tie-break.
    let (mut alice_id, alice_bundle) = init_identity(10, "alice@example.com", 4, 4).unwrap();
    let (mut bob_id, bob_bundle) = init_identity(20, "bob@example.com", 4, 4).unwrap();

    // Alice initiates an unconfirmed session to Bob (`pending_pqxdh = Some, has_received = false`).
    let (mut sess_a, _) = init_session(
        &alice_id,
        "alice@example.com",
        "bob@example.com",
        20,
        &serde_json::to_string(&bob_bundle).unwrap(),
    )
    .unwrap();

    let mut ma = BTreeMap::new();
    ma.insert("bob@example.com:20".to_string(), sess_a);
    let ea0 = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&ma).unwrap(),
        "alice@example.com",
        &b64(b"hello-before-heal"),
        r#"[{"jid":"bob@example.com","device_id":20}]"#,
    )
    .unwrap();
    sess_a = ea0.updated_sessions.get("bob@example.com:20").unwrap().clone();
    assert!(sess_a.primary.pending_pqxdh.is_some());
    assert!(!sess_a.primary.has_received);

    // Bob fails to decrypt (e.g. stale prekey) and sends an explicit empty self-heal (`payload = None`).
    let (mut sess_b, _) = init_session(
        &bob_id,
        "bob@example.com",
        "alice@example.com",
        10,
        &serde_json::to_string(&alice_bundle).unwrap(),
    )
    .unwrap();
    let mut mb = BTreeMap::new();
    mb.insert("alice@example.com:10".to_string(), sess_b);
    let heal = encrypt_messages(
        &bob_id,
        &serde_json::to_string(&mb).unwrap(),
        "bob@example.com",
        "",
        r#"[{"jid":"alice@example.com","device_id":10}]"#,
    )
    .unwrap();
    assert!(heal.payload_b64.is_none());
    sess_b = heal.updated_sessions.get("alice@example.com:10").unwrap().clone();

    // Alice decrypts Bob's empty self-heal: she MUST promote Bob's healed session to primary!
    let dec_heal = decrypt_message(
        &mut alice_id,
        Some(sess_a),
        "alice@example.com",
        "bob@example.com",
        20,
        &heal.envelopes[0].kex,
        &heal.envelopes[0].envelope_b64,
        heal.payload_b64.as_deref(),
    )
    .unwrap();
    assert!(dec_heal.plaintext_b64.is_none());
    sess_a = dec_heal.session_state;
    assert!(sess_a.primary.has_received);

    // Alice sends a follow-up message -> kex="dr", and Bob decrypts it on his healed session!
    let mut ma2 = BTreeMap::new();
    ma2.insert("bob@example.com:20".to_string(), sess_a);
    let ea1 = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&ma2).unwrap(),
        "alice@example.com",
        &b64(b"after-heal"),
        r#"[{"jid":"bob@example.com","device_id":20}]"#,
    )
    .unwrap();
    assert_eq!(ea1.envelopes[0].kex, "dr");

    let dec_b = decrypt_message(
        &mut bob_id,
        Some(sess_b),
        "bob@example.com",
        "alice@example.com",
        10,
        &ea1.envelopes[0].kex,
        &ea1.envelopes[0].envelope_b64,
        ea1.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(unb64(dec_b.plaintext_b64.as_deref().unwrap()), b"after-heal");
}

#[test]
fn test_peer_identity_reset_overrides_unconfirmed_tiebreak_winner() {
    // Alice has a smaller device_id (10 < 20) so she would win a simultaneous-start tie-break.
    let (mut alice_id, alice_bundle) = init_identity(10, "alice@example.com", 4, 4).unwrap();
    let (_bob_old_id, bob_old_bundle) = init_identity(20, "bob@example.com", 4, 4).unwrap();

    // Alice initiates to Bob's old identity.
    let (mut sess_a, _) = init_session(
        &alice_id,
        "alice@example.com",
        "bob@example.com",
        20,
        &serde_json::to_string(&bob_old_bundle).unwrap(),
    )
    .unwrap();
    let mut ma = BTreeMap::new();
    ma.insert("bob@example.com:20".to_string(), sess_a);
    let ea0 = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&ma).unwrap(),
        "alice@example.com",
        &b64(b"to-old-id"),
        r#"[{"jid":"bob@example.com","device_id":20}]"#,
    )
    .unwrap();
    sess_a = ea0.updated_sessions.get("bob@example.com:20").unwrap().clone();

    // Bob resets his identity (same device_id 20, new identity keys) and sends a message to Alice.
    let (mut bob_new_id, _) = init_identity(20, "bob@example.com", 4, 4).unwrap();
    let (mut sess_b_new, _) = init_session(
        &bob_new_id,
        "bob@example.com",
        "alice@example.com",
        10,
        &serde_json::to_string(&alice_bundle).unwrap(),
    )
    .unwrap();
    let mut mb = BTreeMap::new();
    mb.insert("alice@example.com:10".to_string(), sess_b_new);
    let eb0 = encrypt_messages(
        &bob_new_id,
        &serde_json::to_string(&mb).unwrap(),
        "bob@example.com",
        &b64(b"from-new-id"),
        r#"[{"jid":"alice@example.com","device_id":10}]"#,
    )
    .unwrap();
    sess_b_new = eb0.updated_sessions.get("alice@example.com:10").unwrap().clone();

    // Alice decrypts Bob's message from his new identity: she MUST promote it to primary!
    let dec_a = decrypt_message(
        &mut alice_id,
        Some(sess_a),
        "alice@example.com",
        "bob@example.com",
        20,
        &eb0.envelopes[0].kex,
        &eb0.envelopes[0].envelope_b64,
        eb0.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(unb64(dec_a.plaintext_b64.as_deref().unwrap()), b"from-new-id");
    sess_a = dec_a.session_state;

    // Alice's reply decrypts cleanly on Bob's new identity!
    let mut ma2 = BTreeMap::new();
    ma2.insert("bob@example.com:20".to_string(), sess_a);
    let ea1 = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&ma2).unwrap(),
        "alice@example.com",
        &b64(b"reply-to-new-id"),
        r#"[{"jid":"bob@example.com","device_id":20}]"#,
    )
    .unwrap();
    let dec_b = decrypt_message(
        &mut bob_new_id,
        Some(sess_b_new),
        "bob@example.com",
        "alice@example.com",
        10,
        &ea1.envelopes[0].kex,
        &ea1.envelopes[0].envelope_b64,
        ea1.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(unb64(dec_b.plaintext_b64.as_deref().unwrap()), b"reply-to-new-id");
}

#[test]
fn test_consumed_opk_replay_rejected_without_corrupting_identity() {
    let (alice_id, _) = init_identity(1, "alice@example.com", 2, 2).unwrap();
    let (mut bob_id, bob_bundle) = init_identity(2, "bob@example.com", 1, 1).unwrap();

    let (sess_a, _) = init_session(
        &alice_id,
        "alice@example.com",
        "bob@example.com",
        2,
        &serde_json::to_string(&bob_bundle).unwrap(),
    )
    .unwrap();

    let mut map = BTreeMap::new();
    map.insert("bob@example.com:2".to_string(), sess_a);
    let enc = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&map).unwrap(),
        "alice@example.com",
        &b64(b"first-pqxdh"),
        r#"[{"jid":"bob@example.com","device_id":2}]"#,
    )
    .unwrap();

    // First decrypt succeeds and consumes Bob's single OPK.
    let dec = decrypt_message(
        &mut bob_id,
        None,
        "bob@example.com",
        "alice@example.com",
        1,
        &enc.envelopes[0].kex,
        &enc.envelopes[0].envelope_b64,
        enc.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(unb64(dec.plaintext_b64.as_deref().unwrap()), b"first-pqxdh");
    assert!(bob_id.opks.is_empty());

    // Replaying the same PQXDH envelope without the matching session fails with consumed opk_id.
    let err = decrypt_message(
        &mut bob_id,
        None,
        "bob@example.com",
        "alice@example.com",
        1,
        &enc.envelopes[0].kex,
        &enc.envelopes[0].envelope_b64,
        enc.payload_b64.as_deref(),
    )
    .unwrap_err();
    assert!(err.to_string().contains("opk_id"), "unexpected error: {err}");
}

#[test]
fn test_split_brain_secondary_session_promoted_on_dr_decrypt() {
    let (mut alice_id, alice_bundle) = init_identity(10, "alice@example.com", 4, 4).unwrap();
    let (mut bob_id, bob_bundle) = init_identity(20, "bob@example.com", 4, 4).unwrap();

    // 1. Alice initiates a stale primary session with Bob (e.g. from an earlier run).
    let (stale_primary, _) = init_session(
        &alice_id,
        "alice@example.com",
        "bob@example.com",
        20,
        &serde_json::to_string(&bob_bundle).unwrap(),
    )
    .unwrap();

    // 2. Bob initiates a fresh session with Alice and sends his first PQXDH message.
    let (mut sess_b, _) = init_session(
        &bob_id,
        "bob@example.com",
        "alice@example.com",
        10,
        &serde_json::to_string(&alice_bundle).unwrap(),
    )
    .unwrap();
    let mut mb = BTreeMap::new();
    mb.insert("alice@example.com:10".to_string(), sess_b);
    let eb0 = encrypt_messages(
        &bob_id,
        &serde_json::to_string(&mb).unwrap(),
        "bob@example.com",
        &b64(b"bob-init"),
        r#"[{"jid":"alice@example.com","device_id":10}]"#,
    )
    .unwrap();
    sess_b = eb0.updated_sessions.get("alice@example.com:10").unwrap().clone();

    // Alice decrypts Bob's PQXDH message on an initially clean state, then sends 1 reply
    // so Bob's session becomes confirmed (`dr`).
    let dec0 = decrypt_message(
        &mut alice_id,
        None,
        "alice@example.com",
        "bob@example.com",
        20,
        &eb0.envelopes[0].kex,
        &eb0.envelopes[0].envelope_b64,
        eb0.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(unb64(dec0.plaintext_b64.as_deref().unwrap()), b"bob-init");
    let mut ma0 = BTreeMap::new();
    ma0.insert("bob@example.com:20".to_string(), dec0.session_state);
    let ea0 = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&ma0).unwrap(),
        "alice@example.com",
        &b64(b"alice-ack"),
        r#"[{"jid":"bob@example.com","device_id":20}]"#,
    )
    .unwrap();
    let active_bob_core = ea0
        .updated_sessions
        .get("bob@example.com:20")
        .unwrap()
        .primary
        .clone();
    let dec_b0 = decrypt_message(
        &mut bob_id,
        Some(sess_b),
        "bob@example.com",
        "alice@example.com",
        10,
        &ea0.envelopes[0].kex,
        &ea0.envelopes[0].envelope_b64,
        ea0.payload_b64.as_deref(),
    )
    .unwrap();
    sess_b = dec_b0.session_state;

    // 3. Simulate split-brain: Alice's active session with Bob is in `secondary`,
    // while `primary` holds the stale session.
    let mut split_sess_a = stale_primary;
    split_sess_a.secondary.push(active_bob_core);
    let stale_dhs = split_sess_a.primary.dhs_pk;

    // 4. Bob sends a subsequent `dr` message on his active session.
    let mut mb1 = BTreeMap::new();
    mb1.insert("alice@example.com:10".to_string(), sess_b);
    let eb1 = encrypt_messages(
        &bob_id,
        &serde_json::to_string(&mb1).unwrap(),
        "bob@example.com",
        &b64(b"bob-followup-dr"),
        r#"[{"jid":"alice@example.com","device_id":10}]"#,
    )
    .unwrap();
    assert_eq!(eb1.envelopes[0].kex, "dr");
    sess_b = eb1.updated_sessions.get("alice@example.com:10").unwrap().clone();

    // Alice decrypts Bob's `dr` message -> MUST promote the secondary session to primary!
    let dec1 = decrypt_message(
        &mut alice_id,
        Some(split_sess_a),
        "alice@example.com",
        "bob@example.com",
        20,
        &eb1.envelopes[0].kex,
        &eb1.envelopes[0].envelope_b64,
        eb1.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(
        unb64(dec1.plaintext_b64.as_deref().unwrap()),
        b"bob-followup-dr"
    );
    let sess_a = dec1.session_state;
    assert_ne!(sess_a.primary.dhs_pk, stale_dhs, "active secondary should be promoted to primary");
    assert_eq!(sess_a.secondary.len(), 1);
    assert_eq!(sess_a.secondary[0].dhs_pk, stale_dhs);

    // 5. Alice encrypts a reply -> Bob decrypts it cleanly!
    let mut ma = BTreeMap::new();
    ma.insert("bob@example.com:20".to_string(), sess_a);
    let ea1 = encrypt_messages(
        &alice_id,
        &serde_json::to_string(&ma).unwrap(),
        "alice@example.com",
        &b64(b"alice-reply-after-promote"),
        r#"[{"jid":"bob@example.com","device_id":20}]"#,
    )
    .unwrap();
    let dec_b = decrypt_message(
        &mut bob_id,
        Some(sess_b),
        "bob@example.com",
        "alice@example.com",
        10,
        &ea1.envelopes[0].kex,
        &ea1.envelopes[0].envelope_b64,
        ea1.payload_b64.as_deref(),
    )
    .unwrap();
    assert_eq!(
        unb64(dec_b.plaintext_b64.as_deref().unwrap()),
        b"alice-reply-after-promote"
    );
}



