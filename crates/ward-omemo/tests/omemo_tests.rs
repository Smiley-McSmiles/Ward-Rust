use std::collections::BTreeMap;

use ward_omemo::crypto::{
    curve25519_pub_to_ed25519_pub, ed25519_pub_to_curve25519_pub, generate_xeddsa_identity,
    xeddsa_sign, xeddsa_verify_ed25519, xeddsa_verify_montgomery,
};
use ward_omemo::ratchet::{DoubleRatchetSession, SESSION_VERSION_LEGACY, SESSION_VERSION_OMEMO2};
use ward_omemo::sce;
use ward_omemo::stanzas::{
    DeviceListEntry, build_bundle, build_device_list, build_encrypted, is_key_exchange,
    parse_bundle, parse_device_list, parse_encrypted,
};
use ward_omemo::store::{key_double_ratchet, repair_device_lists};
use ward_omemo::trust::{self, TrustEntry};
use ward_omemo::{
    MemoryStore, OmemoError, OmemoManager, OmemoStore, OmemoVersion, TrustLevel,
};

fn exchange_bundles(
    mgr_a: &OmemoManager<MemoryStore>,
    jid_a: &str,
    mgr_b: &OmemoManager<MemoryStore>,
    jid_b: &str,
    version: OmemoVersion,
) -> (u32, u32) {
    let b_a = mgr_a.own_bundle(version).unwrap();
    let b_b = mgr_b.own_bundle(version).unwrap();
    let did_a = b_a.device_id;
    let did_b = b_b.device_id;
    mgr_a.process_bundle(jid_b, b_b).unwrap();
    mgr_b.process_bundle(jid_a, b_a).unwrap();
    (did_a, did_b)
}

#[test]
fn omemo2_alice_bob_1to1_bidirectional_roundtrip() {
    let alice = OmemoManager::new(MemoryStore::new());
    let bob = OmemoManager::new(MemoryStore::new());
    alice.init("alice@example.com").unwrap();
    bob.init("bob@example.com").unwrap();

    let (alice_did, bob_did) = exchange_bundles(
        &alice,
        "alice@example.com",
        &bob,
        "bob@example.com",
        OmemoVersion::Omemo2,
    );

    // Alice -> Bob (kex=true)
    let env1 = alice
        .encrypt_sce(
            &[("bob@example.com", bob_did)],
            "bob@example.com",
            &["<body xmlns='jabber:client'>Hello Bob via OMEMO 2!</body>"],
        )
        .unwrap();
    assert!(env1.keys[0].1[0].prekey);

    let xml1 = build_encrypted(&env1).unwrap();
    let parsed1 = parse_encrypted(&xml1).unwrap();
    assert!(!is_key_exchange(&parsed1));

    let (dec1, sce1) = bob
        .decrypt_sce("alice@example.com/phone", &["bob@example.com"], &parsed1)
        .unwrap();
    assert_eq!(dec1.version, OmemoVersion::Omemo2);
    assert_eq!(dec1.sender_device_id, alice_did);
    assert_eq!(sce1.body.as_deref(), Some("Hello Bob via OMEMO 2!"));

    // Bob -> Alice (ratchet advances, kex=false)
    let env2 = bob
        .encrypt_sce(
            &[("alice@example.com", alice_did)],
            "alice@example.com",
            &["<body xmlns='jabber:client'>Hi Alice, got it!</body>"],
        )
        .unwrap();
    assert!(!env2.keys[0].1[0].prekey);

    let (dec2, sce2) = alice
        .decrypt_sce("bob@example.com", &["alice@example.com"], &env2)
        .unwrap();
    assert_eq!(sce2.body.as_deref(), Some("Hi Alice, got it!"));
    assert_eq!(dec2.trust, TrustLevel::Blind);

    // Alice -> Bob again (pending_kex retired after receiving Bob's reply)
    let env3 = alice
        .encrypt(
            &[("bob@example.com", bob_did)],
            OmemoVersion::Omemo2,
            b"follow-up raw payload",
        )
        .unwrap();
    assert!(!env3.keys[0].1[0].prekey);
    let dec3 = bob.decrypt("alice@example.com", &env3).unwrap();
    assert_eq!(dec3.plaintext, b"follow-up raw payload");
}

#[test]
fn legacy_omemo_alice_bob_1to1_bidirectional_roundtrip() {
    let alice = OmemoManager::new(MemoryStore::new());
    let bob = OmemoManager::new(MemoryStore::new());
    alice.init("alice@example.com").unwrap();
    bob.init("bob@example.com").unwrap();

    let (alice_did, bob_did) = exchange_bundles(
        &alice,
        "alice@example.com",
        &bob,
        "bob@example.com",
        OmemoVersion::Legacy,
    );

    let env1 = alice
        .encrypt(
            &[("bob@example.com", bob_did)],
            OmemoVersion::Legacy,
            b"Hello Bob via Legacy OMEMO 0.3!",
        )
        .unwrap();
    assert_eq!(env1.version, OmemoVersion::Legacy);
    assert!(env1.iv.as_ref().is_some_and(|iv| iv.len() == 12));
    assert!(env1.keys[0].1[0].prekey);

    let xml1 = build_encrypted(&env1).unwrap();
    let parsed1 = parse_encrypted(&xml1).unwrap();
    assert!(!is_key_exchange(&parsed1));

    let dec1 = bob.decrypt("alice@example.com", &parsed1).unwrap();
    assert_eq!(dec1.version, OmemoVersion::Legacy);
    assert_eq!(dec1.sender_device_id, alice_did);
    assert_eq!(dec1.plaintext, b"Hello Bob via Legacy OMEMO 0.3!");

    let env2 = bob
        .encrypt(
            &[("alice@example.com", alice_did)],
            OmemoVersion::Legacy,
            b"Legacy reply back to Alice",
        )
        .unwrap();
    assert!(!env2.keys[0].1[0].prekey);

    let dec2 = alice.decrypt("bob@example.com", &env2).unwrap();
    assert_eq!(dec2.plaintext, b"Legacy reply back to Alice");

    let env3 = alice
        .encrypt(
            &[("bob@example.com", bob_did)],
            OmemoVersion::Legacy,
            b"Legacy third message",
        )
        .unwrap();
    assert!(!env3.keys[0].1[0].prekey);
    let dec3 = bob.decrypt("alice@example.com", &env3).unwrap();
    assert_eq!(dec3.plaintext, b"Legacy third message");
}

#[test]
fn multi_device_roundtrips_omemo2_and_legacy() {
    for version in [OmemoVersion::Omemo2, OmemoVersion::Legacy] {
        let alice1 = OmemoManager::new(MemoryStore::new());
        let alice2 = OmemoManager::new(MemoryStore::new());
        let bob1 = OmemoManager::new(MemoryStore::new());
        let bob2 = OmemoManager::new(MemoryStore::new());
        let charlie = OmemoManager::new(MemoryStore::new());

        alice1.init("alice@example.com").unwrap();
        alice2.init("alice@example.com").unwrap();
        bob1.init("bob@example.com").unwrap();
        bob2.init("bob@example.com").unwrap();
        charlie.init("charlie@example.com").unwrap();

        let b_a2 = alice2.own_bundle(version).unwrap();
        let b_b1 = bob1.own_bundle(version).unwrap();
        let b_b2 = bob2.own_bundle(version).unwrap();

        let a2_did = b_a2.device_id;
        let b1_did = b_b1.device_id;
        let b2_did = b_b2.device_id;

        alice1.process_bundle("alice@example.com", b_a2).unwrap();
        alice1.process_bundle("bob@example.com", b_b1).unwrap();
        alice1.process_bundle("bob@example.com", b_b2).unwrap();

        let msg = b"multi-device secret message";
        let env = alice1
            .encrypt(
                &[
                    ("alice@example.com", a2_did),
                    ("bob@example.com", b1_did),
                    ("bob@example.com", b2_did),
                ],
                version,
                msg,
            )
            .unwrap();

        let xml = build_encrypted(&env).unwrap();
        let parsed = parse_encrypted(&xml).unwrap();

        assert_eq!(alice2.decrypt("alice@example.com", &parsed).unwrap().plaintext, msg);
        assert_eq!(bob1.decrypt("alice@example.com", &parsed).unwrap().plaintext, msg);
        assert_eq!(bob2.decrypt("alice@example.com", &parsed).unwrap().plaintext, msg);

        // Charlie was not included -> NotForThisDevice
        let err = charlie.decrypt("alice@example.com", &parsed).unwrap_err();
        assert!(matches!(err, OmemoError::NotForThisDevice));
    }
}

#[test]
fn out_of_order_and_replay_protection() {
    for version in [OmemoVersion::Omemo2, OmemoVersion::Legacy] {
        let alice = OmemoManager::new(MemoryStore::new());
        let bob = OmemoManager::new(MemoryStore::new());
        alice.init("alice@example.com").unwrap();
        bob.init("bob@example.com").unwrap();

        let (alice_did, bob_did) = exchange_bundles(
            &alice,
            "alice@example.com",
            &bob,
            "bob@example.com",
            version,
        );

        // Alice sends 3 messages before Bob replies (all kex=true / prekey=true with same EK)
        let m0 = alice.encrypt(&[("bob@example.com", bob_did)], version, b"msg-0").unwrap();
        let m1 = alice.encrypt(&[("bob@example.com", bob_did)], version, b"msg-1").unwrap();
        let m2 = alice.encrypt(&[("bob@example.com", bob_did)], version, b"msg-2").unwrap();

        // Bob receives out of order: m2, then m0, then m1
        assert_eq!(bob.decrypt("alice@example.com", &m2).unwrap().plaintext, b"msg-2");
        assert_eq!(bob.decrypt("alice@example.com", &m0).unwrap().plaintext, b"msg-0");
        assert_eq!(bob.decrypt("alice@example.com", &m1).unwrap().plaintext, b"msg-1");

        // Replay of m0 must fail with DuplicateMessage
        let replay = bob.decrypt("alice@example.com", &m0).unwrap_err();
        assert!(matches!(replay, OmemoError::DuplicateMessage));

        // Now Bob sends a reply, then Alice sends 2 more, Bob replies in between, and delayed msg arrives
        let r0 = bob.encrypt(&[("alice@example.com", alice_did)], version, b"bob-r0").unwrap();
        assert_eq!(alice.decrypt("bob@example.com", &r0).unwrap().plaintext, b"bob-r0");

        let a3 = alice.encrypt(&[("bob@example.com", bob_did)], version, b"msg-3").unwrap();
        let a4 = alice.encrypt(&[("bob@example.com", bob_did)], version, b"msg-4").unwrap();
        assert_eq!(bob.decrypt("alice@example.com", &a4).unwrap().plaintext, b"msg-4");

        // Bob replies again (ratchet advances), THEN delayed a3 from previous DH epoch arrives!
        let r1 = bob.encrypt(&[("alice@example.com", alice_did)], version, b"bob-r1").unwrap();
        assert_eq!(alice.decrypt("bob@example.com", &r1).unwrap().plaintext, b"bob-r1");
        let a5 = alice.encrypt(&[("bob@example.com", bob_did)], version, b"msg-5").unwrap();
        assert_eq!(bob.decrypt("alice@example.com", &a5).unwrap().plaintext, b"msg-5");

        // Delayed a3 from skipped cache still decrypts cleanly!
        assert_eq!(bob.decrypt("alice@example.com", &a3).unwrap().plaintext, b"msg-3");
    }
}

#[test]
fn replacement_kex_true_omemo2_session_stays_version_4() {
    let alice = OmemoManager::new(MemoryStore::new());
    let bob = OmemoManager::new(MemoryStore::new());
    alice.init("alice@example.com").unwrap();
    bob.init("bob@example.com").unwrap();

    let (alice_did, bob_did) = exchange_bundles(
        &alice,
        "alice@example.com",
        &bob,
        "bob@example.com",
        OmemoVersion::Omemo2,
    );

    // Establish initial v4 session and advance ratchet both ways.
    let m1 = alice
        .encrypt(&[("bob@example.com", bob_did)], OmemoVersion::Omemo2, b"initial")
        .unwrap();
    assert_eq!(bob.decrypt("alice@example.com", &m1).unwrap().plaintext, b"initial");
    let r1 = bob
        .encrypt(&[("alice@example.com", alice_did)], OmemoVersion::Omemo2, b"reply")
        .unwrap();
    assert_eq!(alice.decrypt("bob@example.com", &r1).unwrap().plaintext, b"reply");

    // Verify stored session at Bob is version 4.
    let sess_key = key_double_ratchet(OmemoVersion::Omemo2, "alice@example.com", alice_did);
    let sess_before: DoubleRatchetSession =
        serde_json::from_str(&bob.store().get(&sess_key).unwrap().unwrap()).unwrap();
    assert_eq!(sess_before.version, SESSION_VERSION_OMEMO2);
    assert_eq!(sess_before.version, 4);

    // Alice replaces her session with Bob (sending a new kex=true message with a fresh EK).
    let fresh_bob_bundle = bob.own_bundle(OmemoVersion::Omemo2).unwrap();
    alice.process_bundle("bob@example.com", fresh_bob_bundle).unwrap();
    let kex_heal = alice
        .replace_session("bob@example.com", bob_did, OmemoVersion::Omemo2)
        .unwrap();
    assert!(kex_heal.keys[0].1[0].prekey);
    assert!(is_key_exchange(&kex_heal));

    // Bob processes the incoming replacement kex=true message.
    let dec_heal = bob.decrypt("alice@example.com", &kex_heal).unwrap();
    assert!(dec_heal.plaintext.is_empty());

    // CRITICAL INVARIANT: replacement kex=true OMEMO 2 session MUST have version == 4 (never v3).
    let sess_after: DoubleRatchetSession =
        serde_json::from_str(&bob.store().get(&sess_key).unwrap().unwrap()).unwrap();
    assert_eq!(sess_after.version, 4);
    assert_ne!(sess_after.version, SESSION_VERSION_LEGACY);
    assert_ne!(sess_after.initial_ek, sess_before.initial_ek);

    // Subsequent bidirectional OMEMO 2 messages work seamlessly on the replaced v4 session.
    let m2 = alice
        .encrypt(
            &[("bob@example.com", bob_did)],
            OmemoVersion::Omemo2,
            b"after replacement",
        )
        .unwrap();
    assert_eq!(bob.decrypt("alice@example.com", &m2).unwrap().plaintext, b"after replacement");

    let r2 = bob
        .encrypt(
            &[("alice@example.com", alice_did)],
            OmemoVersion::Omemo2,
            b"bob ack after replacement",
        )
        .unwrap();
    assert_eq!(
        alice.decrypt("bob@example.com", &r2).unwrap().plaintext,
        b"bob ack after replacement"
    );
}

#[test]
fn xeddsa_sign_verify_and_conversions() {
    let (sk, ed_pub) = generate_xeddsa_identity().unwrap();
    let mont_pub = ed25519_pub_to_curve25519_pub(&ed_pub).unwrap();
    let ed_roundtrip = curve25519_pub_to_ed25519_pub(&mont_pub, 0).unwrap();
    assert_eq!(ed_pub, ed_roundtrip);

    let msg = b"signed prekey payload";
    let sig = xeddsa_sign(&sk, msg).unwrap();

    xeddsa_verify_ed25519(&ed_pub, msg, &sig).unwrap();
    xeddsa_verify_montgomery(&mont_pub, msg, &sig).unwrap();

    // Tampered message fails
    assert!(xeddsa_verify_ed25519(&ed_pub, b"tampered", &sig).is_err());

    // Tampered signature fails
    let mut bad_sig = sig;
    bad_sig[0] ^= 0x01;
    assert!(xeddsa_verify_ed25519(&ed_pub, msg, &bad_sig).is_err());

    // Malformed / small-order keys fail
    assert!(ed25519_pub_to_curve25519_pub(&[0u8; 32]).is_err());
    assert!(ed25519_pub_to_curve25519_pub(&[0xFFu8; 32]).is_err());
    assert_eq!(trust::fingerprint(&[0u8; 32]), "");
    assert_eq!(trust::fingerprint(&[0xFFu8; 32]), "");

    // Bundle signature tampering rejected by process_bundle
    let alice = OmemoManager::new(MemoryStore::new());
    let bob = OmemoManager::new(MemoryStore::new());
    alice.init("alice@example.com").unwrap();
    let mut bad_bundle = bob.init("bob@example.com").unwrap();
    bad_bundle.signed_prekey_sig[10] ^= 0xFF;
    assert!(alice.process_bundle("bob@example.com", bad_bundle).is_err());
}

#[test]
fn sce_wrap_unwrap_and_sanitization() {
    let dirty_body = "<body xmlns='jabber:client'>hello \x1b[31mred\x1b[0m\x00\x07\nworld\t &amp; &lt;tag&gt;!</body>";
    let raw = sce::wrap_envelope(
        &[dirty_body],
        "bob@example.com/resource",
        "Alice@Example.com/laptop",
        None,
    )
    .unwrap();
    let env = sce::unwrap_envelope(&raw, "alice@example.com", &["bob@example.com"]).unwrap();
    assert_eq!(env.body.as_deref(), Some("hello [31mred[0m\nworld\t & <tag>!"));
    assert!(env.timestamp.is_some());

    // Sender mismatch rejected
    assert!(sce::unwrap_envelope(&raw, "eve@example.com", &["bob@example.com"]).is_err());
    // Recipient mismatch rejected
    assert!(sce::unwrap_envelope(&raw, "alice@example.com", &["charlie@example.com"]).is_err());
    // DOCTYPE / ENTITY rejected
    assert!(
        sce::unwrap_envelope(
            b"<!DOCTYPE foo><envelope xmlns='urn:xmpp:sce:1'/>",
            "alice@example.com",
            &["bob@example.com"]
        )
        .is_err()
    );

    // Future timestamp > 7 days rejected
    let far_future = 4_102_444_800.0; // year 2100
    let future_raw = sce::wrap_body("future", "bob@example.com", "alice@example.com", Some(far_future)).unwrap();
    assert!(sce::unwrap_envelope(&future_raw, "alice@example.com", &["bob@example.com"]).is_err());

    // Python ElementTree hoisted-prefix envelope produces standalone XML elements with explicit xmlns
    let py_et = br#"<ns0:envelope xmlns:ns0="urn:xmpp:sce:1" xmlns:ns1="jabber:client" xmlns:ns2="urn:ward:markdown:0" xmlns:ns3="urn:xmpp:sfs:0" xmlns:ns4="urn:xmpp:file:metadata:0"><ns0:content><ns1:body>Hello &amp; world</ns1:body><ns2:markdown/><ns3:file-sharing><ns4:file><ns4:name>a.png</ns4:name></ns4:file></ns3:file-sharing></ns0:content><ns0:rpad>abc</ns0:rpad><ns0:from jid="alice@example.com"/><ns0:to jid="bob@example.com"/></ns0:envelope>"#;
    let py_env = sce::unwrap_envelope(py_et, "alice@example.com", &["bob@example.com"]).unwrap();
    assert_eq!(py_env.body.as_deref(), Some("Hello & world"));
    assert_eq!(py_env.content_xml.len(), 3);
    assert!(!py_env.content_xml.iter().any(|s| s.contains("ns1:") || s.contains("ns2:") || s.contains("ns3:") || s.contains("ns4:")));
    assert!(py_env.content_xml[0].contains(r#"xmlns="jabber:client""#));
    assert!(py_env.content_xml[1].contains(r#"xmlns="urn:ward:markdown:0""#));
    assert!(py_env.content_xml[2].contains(r#"xmlns="urn:xmpp:sfs:0""#));
    assert!(py_env.content_xml[2].contains(r#"xmlns="urn:xmpp:file:metadata:0""#));

    // Android-style unprefixed <body> inherits urn:xmpp:sce:1 -> normalized to jabber:client
    let android_sce = br#"<envelope xmlns="urn:xmpp:sce:1"><content><body>Hi</body></content><rpad>xyz</rpad><from jid="alice@example.com"/><to jid="bob@example.com"/></envelope>"#;
    let android_env = sce::unwrap_envelope(android_sce, "alice@example.com", &["bob@example.com"]).unwrap();
    assert_eq!(android_env.body.as_deref(), Some("Hi"));
    assert_eq!(android_env.content_xml[0], r#"<body xmlns="jabber:client">Hi</body>"#);
}

#[test]
fn btbv_trust_model_and_backups() {
    let alice = OmemoManager::new(MemoryStore::new());
    let bob1 = OmemoManager::new(MemoryStore::new());
    let bob2 = OmemoManager::new(MemoryStore::new());
    alice.init("alice@example.com").unwrap();
    let b1 = bob1.init("bob@example.com").unwrap();
    let b2 = bob2.init("bob@example.com").unwrap();
    let b1_id = b1.device_id;
    let b2_id = b2.device_id;

    // First peer device is blind-trusted under BTBV
    alice.process_bundle("bob@example.com", b1).unwrap();
    let devs = alice.list_devices("bob@example.com").unwrap();
    assert_eq!(devs[0].trust, TrustLevel::Blind);
    assert_eq!(devs[0].trust.ui_label(), "trusted");

    // Once Bob has a Verified device, a newly seen device of Bob stays Undecided!
    alice.set_trust("bob@example.com", b1_id, TrustLevel::Verified).unwrap();
    alice.process_bundle("bob@example.com", b2).unwrap();
    let devs = alice.list_devices("bob@example.com").unwrap();
    let d1 = devs.iter().find(|d| d.device_id == b1_id).unwrap();
    let d2 = devs.iter().find(|d| d.device_id == b2_id).unwrap();
    assert_eq!(d1.trust, TrustLevel::Verified);
    assert_eq!(d2.trust, TrustLevel::Undecided);

    // Distrusting b1 makes encrypting solely to b1 fail with UntrustedDevice
    alice.set_trust("bob@example.com", b1_id, TrustLevel::Distrusted).unwrap();
    let err = alice
        .encrypt(&[("bob@example.com", b1_id)], OmemoVersion::Omemo2, b"nope")
        .unwrap_err();
    assert!(matches!(err, OmemoError::UntrustedDevice { .. }));

    // Re-verify b1 and distrust b2, then seal/unseal trust backup
    alice.set_trust("bob@example.com", b1_id, TrustLevel::Verified).unwrap();
    alice.set_trust("bob@example.com", b2_id, TrustLevel::Distrusted).unwrap();

    let trust_blob = alice.seal_backup("correct horse battery staple").unwrap();
    assert!(!String::from_utf8_lossy(&trust_blob).contains("correct horse"));

    // Wrong passphrase rejected
    assert!(trust::import_trust(&trust_blob, "wrong").is_err());
    // Wrong kind rejected
    assert!(trust::unseal::<serde_json::Value>(&trust_blob, "correct horse battery staple", "device").is_err());

    let imported = trust::import_trust(&trust_blob, "correct horse battery staple").unwrap();
    // alice has 2 own Verified devices (OMEMO 2 + Legacy) + bob b1 Verified + bob b2 Distrusted
    assert_eq!(imported.len(), 4);

    // Apply backup to a fresh Alice manager that only has Undecided/Blind entries
    let alice_clone = OmemoManager::with_btbv(MemoryStore::new(), false);
    alice_clone.init("alice@example.com").unwrap();
    alice_clone
        .process_bundle("bob@example.com", bob1.own_bundle(OmemoVersion::Omemo2).unwrap())
        .unwrap();
    alice_clone
        .process_bundle("bob@example.com", bob2.own_bundle(OmemoVersion::Omemo2).unwrap())
        .unwrap();
    let applied = alice_clone
        .unseal_backup(&trust_blob, "correct horse battery staple")
        .unwrap();
    assert_eq!(applied, 2);
    let restored_devs = alice_clone.list_devices("bob@example.com").unwrap();
    assert_eq!(
        restored_devs.iter().find(|d| d.device_id == b1_id).unwrap().trust,
        TrustLevel::Verified
    );
    assert_eq!(
        restored_devs.iter().find(|d| d.device_id == b2_id).unwrap().trust,
        TrustLevel::Distrusted
    );

    // Device backup seal/unseal migrates full identity + sessions
    let m_to_b1 = alice
        .encrypt(&[("bob@example.com", b1_id)], OmemoVersion::Omemo2, b"before backup")
        .unwrap();
    assert_eq!(
        bob1.decrypt("alice@example.com", &m_to_b1).unwrap().plaintext,
        b"before backup"
    );

    let dev_blob = alice.seal_device_backup("migrate-pw").unwrap();
    let migrated_alice = OmemoManager::new(MemoryStore::new());
    migrated_alice.unseal_device_backup(&dev_blob, "migrate-pw").unwrap();
    assert_eq!(
        migrated_alice.own_device_id(OmemoVersion::Omemo2).unwrap(),
        alice.own_device_id(OmemoVersion::Omemo2).unwrap()
    );
    let m_after = migrated_alice
        .encrypt(&[("bob@example.com", b1_id)], OmemoVersion::Omemo2, b"after migration")
        .unwrap();
    assert_eq!(
        bob1.decrypt("alice@example.com", &m_after).unwrap().plaintext,
        b"after migration"
    );
}

#[test]
fn pep_xml_roundtrips_and_diagnostics() {
    let alice = OmemoManager::new(MemoryStore::new());
    let bob = OmemoManager::new(MemoryStore::new());
    alice.init("alice@example.com").unwrap();
    bob.init("bob@example.com").unwrap();
    alice.set_own_label(Some("Ward Linux")).unwrap();

    for version in [OmemoVersion::Omemo2, OmemoVersion::Legacy] {
        let bundle = bob.own_bundle(version).unwrap();
        let bundle_xml = build_bundle(&bundle).unwrap();
        let parsed_bundle = parse_bundle(version, bundle.device_id, &bundle_xml).unwrap();
        assert_eq!(parsed_bundle.device_id, bundle.device_id);
        assert_eq!(parsed_bundle.signed_prekey_id, bundle.signed_prekey_id);
        assert_eq!(parsed_bundle.prekeys.len(), bundle.prekeys.len());

        // Process the XML-roundtripped bundle and verify encryption works!
        alice.process_bundle("bob@example.com", parsed_bundle).unwrap();

        let entries = vec![
            DeviceListEntry {
                id: bundle.device_id,
                label: if version == OmemoVersion::Omemo2 {
                    Some("Ward Phone".into())
                } else {
                    None
                },
            },
            DeviceListEntry {
                id: 999_111,
                label: None,
            },
        ];
        let dl_xml = build_device_list(version, &entries).unwrap();
        if version == OmemoVersion::Omemo2 {
            assert!(
                dl_xml.contains(r#"<devices xmlns="urn:xmpp:omemo:2">"#),
                "expected XEP-0384 urn:xmpp:omemo:2 namespace, got: {dl_xml}"
            );
            assert!(
                bundle_xml.contains(r#"<bundle xmlns="urn:xmpp:omemo:2">"#),
                "expected XEP-0384 urn:xmpp:omemo:2 bundle namespace, got: {bundle_xml}"
            );
            // Backwards-compat parsing of older `urn:xmpp:omemo:2:devices` payloads.
            let legacy_ns = r#"<devices xmlns="urn:xmpp:omemo:2:devices"><device id="765517951"/></devices>"#;
            let parsed_legacy_ns = parse_device_list(OmemoVersion::Omemo2, legacy_ns).unwrap();
            assert_eq!(parsed_legacy_ns.len(), 1);
            assert_eq!(parsed_legacy_ns[0].id, 765517951);
        }
        let parsed_dl = parse_device_list(version, &dl_xml).unwrap();
        assert_eq!(parsed_dl, entries);

        let env = alice
            .encrypt(&[("bob@example.com", bundle.device_id)], version, b"xml roundtrip")
            .unwrap();
        let enc_xml = build_encrypted(&env).unwrap();
        let parsed_enc = parse_encrypted(&enc_xml).unwrap();
        assert_eq!(
            bob.decrypt("alice@example.com", &parsed_enc).unwrap().plaintext,
            b"xml roundtrip"
        );
    }

    let diag = alice.diagnostics().unwrap();
    assert_eq!(diag.own_jid, "alice@example.com");
    assert_eq!(diag.omemo2_session_count, 1);
    assert_eq!(diag.legacy_session_count, 1);
    assert_eq!(diag.total_session_count, 2);
    assert_eq!(diag.omemo2_prekey_count, 100);
    assert_eq!(diag.legacy_prekey_count, 100);
}

#[test]
fn store_repair_prunes_orphaned_device_list_entries() {
    let store = MemoryStore::new();
    let mut seed = BTreeMap::new();
    seed.insert("/devices/bob@example.com/list".into(), "[10, 20]".into());
    seed.insert("/devices/bob@example.com/10/active".into(), "true".into());
    seed.insert("/omemo2/bob@example.com/device_ids".into(), "[10, 99]".into());
    seed.insert("/omemo2/bob@example.com/10/double_ratchet".into(), "{}".into());
    store.replace_all(&seed).unwrap();

    assert!(repair_device_lists(&store).unwrap());
    assert_eq!(
        store.get("/devices/bob@example.com/list").unwrap().as_deref(),
        Some("[10]")
    );
    assert_eq!(
        store.get("/omemo2/bob@example.com/device_ids").unwrap().as_deref(),
        Some("[10]")
    );
    assert!(!repair_device_lists(&store).unwrap());
}

#[test]
fn backup_trust_entry_roundtrip_helper() {
    let entries = vec![
        TrustEntry {
            jid: "bob@example.com".into(),
            fingerprint: "a".repeat(64),
            level: "VERIFIED".into(),
        },
        TrustEntry {
            jid: "eve@example.com".into(),
            fingerprint: "b".repeat(64),
            level: "BLIND".into(), // filtered out on export
        },
        TrustEntry {
            jid: "mallory@example.com".into(),
            fingerprint: "c".repeat(64),
            level: "DISTRUSTED".into(),
        },
    ];
    let blob = trust::export_trust(&entries, "pw").unwrap();
    let out = trust::import_trust(&blob, "pw").unwrap();
    assert_eq!(out.len(), 2);
    assert_eq!(out[0].jid, "bob@example.com");
    assert_eq!(out[1].jid, "mallory@example.com");
}

#[test]
fn sce_rejects_wrong_sender_or_recipient_and_future_timestamp() {
    let env = sce::wrap_body("hello", "bob@example.com", "alice@example.com", None).unwrap();

    // Wrong sender rejected
    let err_from = sce::unwrap_envelope(&env, "eve@example.com", &["bob@example.com"]).unwrap_err();
    assert!(err_from.to_string().contains("sent by someone else"));

    // Wrong recipient rejected
    let err_to = sce::unwrap_envelope(&env, "alice@example.com", &["carol@example.com"]).unwrap_err();
    assert!(err_to.to_string().contains("another conversation"));

    // Far-future timestamp (> 7 days) rejected
    let future_ts = 4_000_000_000.0;
    let future_env = sce::wrap_body("future", "bob@example.com", "alice@example.com", Some(future_ts)).unwrap();
    let err_time = sce::unwrap_envelope(&future_env, "alice@example.com", &["bob@example.com"]).unwrap_err();
    assert!(err_time.to_string().contains("future"));
}

#[test]
fn omemo2_ad_stays_fixed_initiator_then_responder_and_legacy_signal_sign_bit_verifies() {
    use ward_omemo::crypto::{
        curve25519_pub_to_ed25519_pub, generate_x25519_keypair, xeddsa_verify_montgomery,
    };
    use ward_omemo::ratchet::{DoubleRatchetSession, X25519KeyPair};
    use ward_omemo::crypto::OmemoKeyExchangeProto;

    // 1) Verify OMEMO 2 AD = IK_initiator || IK_responder on BOTH initiator and responder sides.
    let (a_ik_sk, a_ik_ed) = ward_omemo::crypto::generate_xeddsa_identity().unwrap();
    let (b_ik_sk, b_ik_ed) = ward_omemo::crypto::generate_xeddsa_identity().unwrap();
    let (b_spk_sk, b_spk_pk) = generate_x25519_keypair().unwrap();
    let (b_opk_sk, b_opk_pk) = generate_x25519_keypair().unwrap();

    let mut alice = DoubleRatchetSession::init_omemo2(
        &a_ik_sk, &a_ik_ed, &b_ik_ed, 1, &b_spk_pk, 1, &b_opk_pk,
    )
    .unwrap();
    let expected_ad: Vec<u8> = [a_ik_ed.as_slice(), b_ik_ed.as_slice()].concat();
    assert_eq!(alice.ad, expected_ad);

    let (is_kex, wire1) = alice.encrypt(b"hello from initiator").unwrap();
    assert!(is_kex);
    let kex = OmemoKeyExchangeProto::decode(&wire1).unwrap();
    let mut bob = DoubleRatchetSession::respond_omemo2(
        &b_ik_sk,
        &b_ik_ed,
        &X25519KeyPair { priv_key: b_spk_sk, pub_key: b_spk_pk },
        &X25519KeyPair { priv_key: b_opk_sk, pub_key: b_opk_pk },
        &kex,
    )
    .unwrap();
    // Responder MUST keep the exact same AD = IK_initiator || IK_responder (XEP-0384 / X3DH).
    assert_eq!(bob.ad, expected_ad);
    assert_eq!(
        bob.decrypt_omemo2_auth(&kex.message.encode()).unwrap(),
        b"hello from initiator"
    );
    let (reply_kex, wire2) = bob.encrypt(b"reply from responder").unwrap();
    assert!(!reply_kex);
    assert_eq!(
        alice.decrypt_omemo2_auth(&wire2).unwrap(),
        b"reply from responder"
    );

    // 2) Verify Signal legacy curve25519_sign signature with sign bit 1 packed in sig[63] & 0x80.
    // Construct an Ed25519 signing key whose Edwards public key has sign bit 1 (byte 31 MSB == 1).
    let mut seed = [0u8; 32];
    let mut found = false;
    for i in 1u8..=255 {
        seed[0] = i;
        let sk = ed25519_dalek::SigningKey::from_bytes(&seed);
        let pk_bytes = sk.verifying_key().to_bytes();
        if (pk_bytes[31] & 0x80) != 0 {
            let mont_pk = ward_omemo::crypto::ed25519_pub_to_curve25519_pub(&pk_bytes).unwrap();
            assert_eq!(curve25519_pub_to_ed25519_pub(&mont_pk, 1).unwrap(), pk_bytes);
            use ed25519_dalek::Signer as _;
            let mut sig = sk.sign(b"legacy prekey").to_bytes();
            assert_eq!(sig[63] & 0x80, 0);
            sig[63] |= 0x80; // Signal curve25519_sign packs Edwards sign bit into bit 7 of sig[63]
            xeddsa_verify_montgomery(&mont_pk, b"legacy prekey", &sig).unwrap();
            found = true;
            break;
        }
    }
    assert!(found);
}


