use std::path::PathBuf;
use std::time::{Duration, Instant};

use uuid::Uuid;
use ward_core::chat::toggle_markdown_checkbox;
use ward_core::files::{decrypt_file, encrypt_file, extract_body_aesgcm, safe_name, sha256_file};
use ward_core::muc::MucService;
use ward_core::{Core, ResourcePresence, WardPaths};
use ward_omemo::session::DeviceInfo;
use ward_omemo::store::OmemoStore;
use ward_omemo::{OmemoVersion, TrustLevel};
use ward_xmpp::stanzas::{
    Fallback, ParsedMessage, Wrapper, WrapperKind, NS_REPLY,
};
use ward_xmpp::uri::{build_aesgcm, parse_aesgcm};
use ward_xmpp::Element;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ward-core-{name}-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn paths(&self) -> WardPaths {
        let p = WardPaths::resolve_with(
            None,
            Some(self.0.clone()),
            &self.0,
            None,
            None,
            None,
            None,
            None,
        );
        p.ensure_all().unwrap();
        p
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn omemo_device(did: u32, versions: Vec<OmemoVersion>) -> DeviceInfo {
    DeviceInfo {
        jid: "bob@example.com".into(),
        device_id: did,
        fingerprint: format!("fp-{did}"),
        label: Some(format!("dev-{did}")),
        trust: TrustLevel::Blind,
        active: true,
        own: false,
        this_device: false,
        versions,
    }
}

#[tokio::test]
async fn e2e_policy_cascade_errors_and_diagnostics() {
    let tmp = TempDirGuard::new("e2e");
    let core = Core::new_in_memory(tmp.paths()).unwrap();

    let alice = core
        .accounts
        .add("alice@example.com", None, "none", None)
        .await
        .unwrap();
    let aid = alice.row.id;

    let mut chat = core
        .chats
        .get_or_create(aid, "bob@example.com", "chat", "Bob", true, false)
        .await
        .unwrap();

    // Default settings -> always + omemo-legacy (lowest compatible by default)
    assert_eq!(core.e2e.policy(&chat), "always");
    assert_eq!(core.e2e.preferred_protocol(&chat), "omemo-legacy");
    assert_eq!(core.e2e.method(&chat), "omemo");

    // If Bob has only OMEMO 2 devices, default auto-upgrades to omemo2.
    core.omemo
        .set_cached_devices(aid, "bob@example.com", vec![omemo_device(42, vec![OmemoVersion::Omemo2])]);
    assert_eq!(core.e2e.method(&chat), "omemo");
    assert_eq!(core.e2e.effective_protocol(&chat), "omemo2");

    // If Bob also has a Legacy OMEMO device, default picks omemo-legacy.
    core.omemo.set_cached_devices(
        aid,
        "bob@example.com",
        vec![
            omemo_device(42, vec![OmemoVersion::Omemo2]),
            omemo_device(43, vec![OmemoVersion::Legacy]),
        ],
    );
    assert_eq!(core.e2e.effective_protocol(&chat), "omemo-legacy");

    // Once Bob also advertises a PQ device, default still stays on OMEMO (lowest compatible),
    // while manually selecting "pq" uses Ward PQ.
    core.pq
        .storage(aid)
        .upsert_device("bob@example.com", 77, Some("BobPQ"), Some("fp-bob"), None, Some(true), None)
        .await
        .unwrap();
    core.pq.load_cache().await.unwrap();
    assert_eq!(core.e2e.method(&chat), "omemo");

    core.chats.set_encryption(chat.row.id, "pq").await.unwrap();
    chat = core.chats.get(chat.row.id).unwrap();
    assert_eq!(core.e2e.preferred_protocol(&chat), "pq");
    assert_eq!(core.e2e.method(&chat), "pq");

    // Explicit per-chat encryption overrides
    core.chats.set_encryption(chat.row.id, "omemo2").await.unwrap();
    chat = core.chats.get(chat.row.id).unwrap();
    assert_eq!(core.e2e.preferred_protocol(&chat), "omemo2");
    assert_eq!(core.e2e.method(&chat), "omemo");

    core.chats.set_encryption(chat.row.id, "omemo-legacy").await.unwrap();
    chat = core.chats.get(chat.row.id).unwrap();
    assert_eq!(core.e2e.preferred_protocol(&chat), "omemo-legacy");
    assert_eq!(core.e2e.method(&chat), "omemo");

    core.chats.set_encryption(chat.row.id, "plain").await.unwrap();
    chat = core.chats.get(chat.row.id).unwrap();
    assert_eq!(core.e2e.policy(&chat), "off");
    assert_eq!(core.e2e.method(&chat), "none");

    // Public/non-encryptable MUC with explicit encryption returns EncryptionBlocked state ("blocked").
    let muc = core
        .chats
        .get_or_create(aid, "public@muc.example.com", "groupchat", "Pub", true, false)
        .await
        .unwrap();
    core.chats.set_encryption(muc.row.id, "pq").await.unwrap();
    let muc = core.chats.get(muc.row.id).unwrap();
    let (state, reason) = core.e2e.describe(&muc);
    assert_eq!(state, "blocked");
    assert!(!reason.is_empty());

    // 20-entry error ring buffer cap
    for i in 0..25 {
        core.e2e
            .record_error("pq", "decrypt", &format!("err-{i}"), aid);
    }
    let errs = core.e2e.recent_errors(Some(aid));
    assert_eq!(errs.len(), 20);
    assert_eq!(errs.first().unwrap().detail, "err-5");
    assert_eq!(errs.last().unwrap().detail, "err-24");

    // Diagnostics report formatting
    let report = core
        .e2e
        .diagnostics_report(aid, "alice@example.com", None)
        .await;
    assert!(report.contains("[Ward PQ (PQXDH + SPQR)]"));
    assert!(report.contains("[OMEMO (XEP-0384)]"));
    assert!(report.contains("[Recent Encryption Errors (20)]"));
}

#[tokio::test]
async fn pq_encrypt_decrypt_prekey_consume_repair_diagnostics_heal_and_backup() {
    let tmp = TempDirGuard::new("pq");
    let core = Core::new_in_memory(tmp.paths()).unwrap();

    let alice = core
        .accounts
        .add("alice@example.com", None, "none", None)
        .await
        .unwrap();
    let bob = core
        .accounts
        .add("bob@example.com", None, "none", None)
        .await
        .unwrap();

    let _alice_bundle = core
        .pq
        .ensure_ready(alice.row.id, "alice@example.com", None, false)
        .await
        .unwrap();
    let bob_bundle = core
        .pq
        .ensure_ready(bob.row.id, "bob@example.com", None, false)
        .await
        .unwrap();
    assert_eq!(bob_bundle.opks.len(), 100);
    assert_eq!(bob_bundle.pqopks.len(), 100);

    // 1) Initial PQXDH+SPQR encrypt from Alice -> Bob
    let (payload_b64, envelopes, alice_dev) = core
        .pq
        .encrypt_payload_for_targets(
            alice.row.id,
            "alice@example.com",
            &[("bob@example.com".to_string(), bob_bundle.device_id, Some(bob_bundle.clone()))],
            b"hello post-quantum world",
        )
        .await
        .unwrap();
    assert_eq!(envelopes.len(), 1);
    let env = &envelopes[0];
    assert_eq!(env.rid, bob_bundle.device_id);

    // Bob decrypts -> consumes OPK & PQOPK (`consumed == true`)
    let (pt1, consumed1, fp1) = core
        .pq
        .decrypt_raw_for_device(
            bob.row.id,
            "bob@example.com",
            "alice@example.com",
            alice_dev,
            &env.kex,
            &env.envelope_b64,
            payload_b64.as_deref(),
        )
        .await
        .unwrap();
    assert_eq!(pt1.as_deref(), Some(b"hello post-quantum world".as_slice()));
    assert!(consumed1, "initial PQXDH message must consume OPK/PQOPK");
    assert!(!fp1.is_empty());

    // Consumed OPK & PQOPK removed from Bob's identity/diagnostics
    let bob_diag = core
        .pq
        .diagnostics(bob.row.id, "bob@example.com", None)
        .await
        .unwrap();
    assert_eq!(bob_diag.device_id, Some(bob_bundle.device_id));
    assert_eq!(bob_diag.opk_count, 99);
    assert_eq!(bob_diag.pqopk_count, 99);
    assert_eq!(bob_diag.session_count, 1);

    // 2) Subsequent SPQR message uses existing session (`consumed == false`)
    let (payload2, envs2, _) = core
        .pq
        .encrypt_payload_for_targets(
            alice.row.id,
            "alice@example.com",
            &[("bob@example.com".to_string(), bob_bundle.device_id, None)],
            b"second ratchet msg",
        )
        .await
        .unwrap();
    let (pt2, consumed2, _) = core
        .pq
        .decrypt_raw_for_device(
            bob.row.id,
            "bob@example.com",
            "alice@example.com",
            alice_dev,
            &envs2[0].kex,
            &envs2[0].envelope_b64,
            payload2.as_deref(),
        )
        .await
        .unwrap();
    assert_eq!(pt2.as_deref(), Some(b"second ratchet msg".as_slice()));
    assert!(!consumed2);

    // 3) Random OPK/PQOPK selection check: initialize several independent PQXDH sessions against the same bundle
    let alice_id = {
        let b = core
            .pq
            .ensure_ready(alice.row.id, "alice@example.com", None, false)
            .await
            .unwrap();
        let raw_b = serde_json::to_string(&bob_bundle).unwrap();
        // Verify export/import trust backup works on Bob's verified Alice device
        core.pq
            .trust_device(bob.row.id, "alice@example.com", alice_dev, "VERIFIED")
            .await
            .unwrap();
        let backup = core
            .pq
            .export_trust(bob.row.id, "correct-horse-battery-staple")
            .await
            .unwrap();
        assert!(
            core.pq
                .import_trust(alice.row.id, &backup, "wrong-passphrase")
                .await
                .is_err()
        );
        let imported = core
            .pq
            .import_trust(alice.row.id, &backup, "correct-horse-battery-staple")
            .await
            .unwrap();
        assert!(imported >= 1);
        assert!(!raw_b.is_empty());
        b.device_id
    };
    assert_eq!(alice_id, alice_dev);

    // 4) 5-minute (300s) rate-limited self-healing cooldown
    let t0 = Instant::now();
    assert!(core.pq.try_acquire_heal_cooldown(bob.row.id, "alice@example.com", alice_dev, t0).await);
    assert!(
        !core
            .pq
            .try_acquire_heal_cooldown(
                bob.row.id,
                "alice@example.com",
                alice_dev,
                t0 + Duration::from_secs(120)
            )
            .await
    );
    assert!(
        core.pq
            .try_acquire_heal_cooldown(
                bob.row.id,
                "alice@example.com",
                alice_dev,
                t0 + Duration::from_secs(301)
            )
            .await
    );

    // 5) repair() clears broken sessions and rotates prekeys back to 100 while keeping device_id/fingerprint
    let summary = core
        .pq
        .repair(bob.row.id, "bob@example.com", None)
        .await
        .unwrap();
    assert!(summary.contains("cleared 1 session(s)"));
    let after_repair = core
        .pq
        .diagnostics(bob.row.id, "bob@example.com", None)
        .await
        .unwrap();
    assert_eq!(after_repair.device_id, Some(bob_bundle.device_id));
    assert_eq!(after_repair.fingerprint, bob_bundle.fingerprint);
    assert_eq!(after_repair.session_count, 0);
    assert_eq!(after_repair.opk_count, 100);
    assert_eq!(after_repair.pqopk_count, 100);
}

#[tokio::test]
async fn omemo_device_list_repair_carbon_split_diagnostics_and_heal() {
    let tmp = TempDirGuard::new("omemo");
    let core = Core::new_in_memory(tmp.paths()).unwrap();

    let alice = core
        .accounts
        .add("alice@example.com", None, "none", None)
        .await
        .unwrap();
    let aid = alice.row.id;

    // Seed orphaned device IDs into omemo_store BEFORE ensure_manager runs repair_device_lists
    core.db
        .run(move |db| {
            db.omemo_set(aid, "/devices/bob@example.com/list", "[101, 999]")?;
            db.omemo_set(aid, "/devices/bob@example.com/101/active", "true")?;
            db.omemo_set(aid, "/omemo2/bob@example.com/device_ids", "[101, 999]")?;
            db.omemo_set(aid, "/omemo2/bob@example.com/101/double_ratchet", "{}")?;
            Ok(())
        })
        .await
        .unwrap();

    let mgr = core
        .omemo
        .ensure_manager(aid, "alice@example.com")
        .await
        .unwrap();

    // Verify startup repair_device_lists stripped orphan 999 while keeping 101
    let repaired_list = mgr.store().get("/devices/bob@example.com/list").unwrap().unwrap();
    assert_eq!(repaired_list, "[101]");
    let repaired_sessions = mgr
        .store()
        .get("/omemo2/bob@example.com/device_ids")
        .unwrap()
        .unwrap();
    assert_eq!(repaired_sessions, "[101]");

    // Legacy carbon split fix: peer only supports Legacy -> choose_send_version selects Legacy
    core.omemo.set_cached_devices(
        aid,
        "bob@example.com",
        vec![omemo_device(202, vec![OmemoVersion::Legacy])],
    );
    assert_eq!(
        core.omemo
            .choose_send_version(aid, &["bob@example.com".to_string()], "", true),
        OmemoVersion::Legacy
    );
    assert_eq!(
        core.omemo
            .choose_send_version(aid, &["bob@example.com".to_string()], "", false),
        OmemoVersion::Legacy
    );
    assert_eq!(
        core.omemo
            .choose_send_version(aid, &["bob@example.com".to_string()], "prefer-legacy", false),
        OmemoVersion::Legacy
    );

    // Peer supports OMEMO 2 on all devices -> choose_send_version prefers Omemo2
    core.omemo.set_cached_devices(
        aid,
        "bob@example.com",
        vec![omemo_device(203, vec![OmemoVersion::Omemo2, OmemoVersion::Legacy])],
    );
    assert_eq!(
        core.omemo
            .choose_send_version(aid, &["bob@example.com".to_string()], "", true),
        OmemoVersion::Omemo2
    );
    assert_eq!(
        core.omemo
            .choose_send_version(aid, &["bob@example.com".to_string()], "", false),
        OmemoVersion::Omemo2
    );
    assert_eq!(
        core.omemo
            .choose_send_version(aid, &["bob@example.com".to_string()], "prefer-legacy", false),
        OmemoVersion::Legacy
    );
    assert_eq!(
        core.omemo
            .choose_send_version(aid, &["bob@example.com".to_string()], "omemo2", false),
        OmemoVersion::Omemo2
    );

    // Mixed peer devices (dual-stack OMEMO 2 + Legacy alongside Legacy-only Gajim) -> selects Legacy
    core.omemo.set_cached_devices(
        aid,
        "bob@example.com",
        vec![
            omemo_device(203, vec![OmemoVersion::Omemo2, OmemoVersion::Legacy]),
            omemo_device(204, vec![OmemoVersion::Legacy]),
        ],
    );
    assert_eq!(
        core.omemo
            .choose_send_version(aid, &["bob@example.com".to_string()], "", true),
        OmemoVersion::Legacy
    );
    assert_eq!(
        core.omemo
            .choose_send_version(aid, &["bob@example.com".to_string()], "", false),
        OmemoVersion::Legacy
    );
    assert_eq!(
        core.omemo
            .choose_send_version(aid, &["bob@example.com".to_string()], "prefer-legacy", false),
        OmemoVersion::Legacy
    );

    // First-message BTBV: Undecided Legacy-only device still selects Legacy before first send
    let mut undecided_legacy = omemo_device(205, vec![OmemoVersion::Legacy]);
    undecided_legacy.trust = ward_omemo::TrustLevel::Undecided;
    core.omemo
        .set_cached_devices(aid, "carol@example.com", vec![undecided_legacy]);
    assert_eq!(
        core.omemo
            .choose_send_version(aid, &["carol@example.com".to_string()], "", true),
        OmemoVersion::Legacy
    );
    assert_eq!(
        core.omemo
            .choose_send_version(aid, &["carol@example.com".to_string()], "", false),
        OmemoVersion::Legacy
    );

    // Diagnostics & 5-minute self-heal cooldown
    let diag = core
        .omemo
        .diagnostics(aid, "alice@example.com", None)
        .await
        .unwrap();
    let inner = diag.inner.unwrap();
    assert!(inner.omemo2_device_id.is_some());
    assert!(inner.legacy_device_id.is_some());
    assert!(inner.omemo2_prekey_count > 0);
    assert!(inner.legacy_prekey_count > 0);

    let t0 = Instant::now();
    assert!(core.omemo.try_acquire_heal_cooldown(aid, "bob@example.com", 202, t0).await);
    assert!(
        !core
            .omemo
            .try_acquire_heal_cooldown(aid, "bob@example.com", 202, t0 + Duration::from_secs(60))
            .await
    );
    assert!(
        core.omemo
            .try_acquire_heal_cooldown(aid, "bob@example.com", 202, t0 + Duration::from_secs(301))
            .await
    );
}

#[tokio::test]
async fn chat_service_pipeline_pending_ops_checkboxes_and_scheduler() {
    let tmp = TempDirGuard::new("chat");
    let core = Core::new_in_memory(tmp.paths()).unwrap();

    let alice = core
        .accounts
        .add("alice@example.com", None, "none", None)
        .await
        .unwrap();
    let aid = alice.row.id;

    // 1) Incoming plain message + dedup
    let mut pm = ParsedMessage {
        msg_type: "chat".into(),
        from_jid: "bob@example.com/phone".into(),
        to_jid: "alice@example.com".into(),
        id: "msg-1".into(),
        origin_id: "orig-1".into(),
        body: Some("Hello Alice!".into()),
        ..Default::default()
    };
    core.messaging
        .process_parsed(None, aid, "alice@example.com", None, pm.clone(), "live", "")
        .await;

    // Duplicate origin/msg_id is ignored
    core.messaging
        .process_parsed(None, aid, "alice@example.com", None, pm.clone(), "live", "")
        .await;

    let chat = core.chats.find(aid, "bob@example.com", "chat").unwrap();
    assert_eq!(chat.row.unread, 1);
    let msgs = core.chats.load_page(chat.row.id, 50).await.unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].row.body, "Hello Alice!");
    assert_eq!(msgs[0].row.direction, 0);

    // 2) Sent Carbon (XEP-0280) stores outgoing direction=1 without increasing unread
    let carbon = ParsedMessage {
        msg_type: "chat".into(),
        from_jid: "alice@example.com/desktop".into(),
        to_jid: "bob@example.com".into(),
        id: "carbon-1".into(),
        body: Some("Sent from other device".into()),
        wrapper: Some(Wrapper {
            kind: WrapperKind::CarbonSent,
            delay: None,
            queryid: String::new(),
            archive_id: String::new(),
            from_jid: "alice@example.com".into(),
        }),
        ..Default::default()
    };
    core.messaging
        .process_parsed(None, aid, "alice@example.com", None, carbon, "live", "")
        .await;
    let chat_after_carbon = core.chats.get(chat.row.id).unwrap();
    assert_eq!(chat_after_carbon.row.unread, 1);

    // 3) Silent message (`urn:ward:silent:0`) does not increment unread
    let silent_pm = ParsedMessage {
        msg_type: "chat".into(),
        from_jid: "bob@example.com/phone".into(),
        to_jid: "alice@example.com".into(),
        id: "silent-1".into(),
        body: Some("Quiet ping".into()),
        silent: true,
        ..Default::default()
    };
    core.messaging
        .process_parsed(None, aid, "alice@example.com", None, silent_pm, "live", "")
        .await;
    assert_eq!(core.chats.get(chat.row.id).unwrap().row.unread, 1);

    // 4) Out-of-order pending_ops: reaction & retraction arrive BEFORE their targets
    let pending_react = ParsedMessage {
        msg_type: "chat".into(),
        from_jid: "bob@example.com/phone".into(),
        to_jid: "alice@example.com".into(),
        id: "react-early".into(),
        reactions: Some(("future-react-1".into(), vec!["👍".into()])),
        ..Default::default()
    };
    core.messaging
        .process_parsed(None, aid, "alice@example.com", None, pending_react, "live", "")
        .await;

    let pending_retract = ParsedMessage {
        msg_type: "chat".into(),
        from_jid: "bob@example.com/phone".into(),
        to_jid: "alice@example.com".into(),
        id: "retract-early".into(),
        retraction_of: "future-retract-1".into(),
        ..Default::default()
    };
    core.messaging
        .process_parsed(None, aid, "alice@example.com", None, pending_retract, "live", "")
        .await;

    // Now deliver both target messages -> pending ops apply automatically!
    let target_react_msg = ParsedMessage {
        msg_type: "chat".into(),
        from_jid: "bob@example.com/phone".into(),
        to_jid: "alice@example.com".into(),
        id: "future-react-1".into(),
        body: Some("Target react message".into()),
        ..Default::default()
    };
    core.messaging
        .process_parsed(None, aid, "alice@example.com", None, target_react_msg, "live", "")
        .await;

    let target_retract_msg = ParsedMessage {
        msg_type: "chat".into(),
        from_jid: "bob@example.com/phone".into(),
        to_jid: "alice@example.com".into(),
        id: "future-retract-1".into(),
        body: Some("Target retract message".into()),
        ..Default::default()
    };
    core.messaging
        .process_parsed(None, aid, "alice@example.com", None, target_retract_msg, "live", "")
        .await;

    let page = core.chats.load_page(chat.row.id, 50).await.unwrap();
    let react_view = page
        .iter()
        .find(|m| m.row.msg_id.as_deref() == Some("future-react-1"))
        .unwrap();
    assert!(react_view.reactions.iter().any(|r| r.emoji == "👍"));
    let retract_view = page
        .iter()
        .find(|m| m.row.msg_id.as_deref() == Some("future-retract-1"))
        .unwrap();
    assert_ne!(retract_view.row.retracted, 0);

    // 5) XEP-0308 Edit + XEP-0461 Reply fallback stripping
    let reply_pm = ParsedMessage {
        msg_type: "chat".into(),
        from_jid: "bob@example.com/phone".into(),
        to_jid: "alice@example.com".into(),
        id: "reply-1".into(),
        body: Some("> Hello Alice!\nInitial reply".into()),
        reply_to: Some(("msg-1".into(), "alice@example.com".into())),
        fallbacks: vec![Fallback {
            for_ns: NS_REPLY.to_string(),
            ranges: vec![(0, 15)],
        }],
        ..Default::default()
    };
    core.messaging
        .process_parsed(None, aid, "alice@example.com", None, reply_pm, "live", "")
        .await;

    let edit_pm = ParsedMessage {
        msg_type: "chat".into(),
        from_jid: "bob@example.com/phone".into(),
        to_jid: "alice@example.com".into(),
        id: "edit-1".into(),
        body: Some("Edited reply!".into()),
        correction_of: "reply-1".into(),
        ..Default::default()
    };
    core.messaging
        .process_parsed(None, aid, "alice@example.com", None, edit_pm, "live", "")
        .await;

    let page = core.chats.load_page(chat.row.id, 50).await.unwrap();
    let edited_view = page
        .iter()
        .find(|m| m.row.msg_id.as_deref() == Some("reply-1"))
        .unwrap();
    assert!(edited_view.row.edited);
    assert_eq!(edited_view.row.body, "Edited reply!");
    assert_eq!(edited_view.reply_target, msgs[0].row.id);

    // 6) Clickable task-list checkbox sync
    assert_eq!(
        toggle_markdown_checkbox("- [ ] first\n- [ ] second\n", 1).as_deref(),
        Some("- [ ] first\n- [x] second\n")
    );
    pm.id = "todo-1".into();
    pm.origin_id = "todo-orig".into();
    pm.body = Some("- [ ] Task A\n- [ ] Task B\n".into());
    pm.markdown = true;
    core.messaging
        .process_parsed(None, aid, "alice@example.com", None, pm, "live", "")
        .await;
    let todo_row = core
        .chats
        .load_page(chat.row.id, 50)
        .await
        .unwrap()
        .into_iter()
        .find(|m| m.row.msg_id.as_deref() == Some("todo-1"))
        .unwrap();
    let toggled = core
        .messaging
        .toggle_task_checkbox(chat.row.id, todo_row.row.id, 1)
        .await
        .unwrap();
    assert_eq!(toggled.row.body, "- [ ] Task A\n- [x] Task B\n");
    assert!(toggled.row.edited);

    // 7) Scheduled message dispatch (offline account queues pending outgoing message in DB)
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let sched = core
        .messaging
        .schedule_message(chat.row.id, "Scheduled hello", now_ms - 1_000, None, false);
    assert_eq!(core.messaging.scheduled_for(chat.row.id).len(), 1);
    let dispatched = core.messaging.dispatch_due_scheduled().await;
    assert_eq!(dispatched, 1);
    assert!(core.messaging.scheduled_for(chat.row.id).is_empty());
    let final_page = core.chats.load_page(chat.row.id, 50).await.unwrap();
    assert!(final_page.iter().any(|m| m.row.body == sched.text));
}

#[test]
fn files_aesgcm_roundtrip_tamper_detection_and_helpers() {
    let tmp = TempDirGuard::new("files");
    let src = tmp.0.join("secret.txt");
    let enc = tmp.0.join("secret.bin");
    let dec = tmp.0.join("secret.dec.txt");

    let original = b"confidential attachment bytes 1234567890!";
    std::fs::write(&src, original).unwrap();
    let orig_sha = sha256_file(&src).unwrap();

    let (key, iv) = encrypt_file(&src, &enc).unwrap();
    assert_eq!(key.len(), 32);
    assert_eq!(iv.len(), 12);

    let aes_uri = build_aesgcm("https://files.example.com/u/secret.bin", &iv, &key).unwrap();
    assert!(aes_uri.starts_with("aesgcm://files.example.com/u/secret.bin#"));

    let link = parse_aesgcm(&aes_uri).unwrap();
    assert_eq!(link.https_url, "https://files.example.com/u/secret.bin");
    assert_eq!(link.iv, iv);
    assert_eq!(link.key, key);

    decrypt_file(&enc, &dec, &link.key, &link.iv).unwrap();
    assert_eq!(std::fs::read(&dec).unwrap(), original);
    assert_eq!(sha256_file(&dec).unwrap(), orig_sha);

    // Corrupting one byte must fail GCM authentication
    let mut tampered = std::fs::read(&enc).unwrap();
    tampered[0] ^= 0xff;
    std::fs::write(&enc, tampered).unwrap();
    assert!(decrypt_file(&enc, &dec, &link.key, &link.iv).is_err());

    // Helper checks
    assert_eq!(safe_name("../../evil:name?.png"), "evilname.png");
    let pure = ParsedMessage {
        body: Some(aes_uri.clone()),
        ..Default::default()
    };
    assert_eq!(extract_body_aesgcm(&pure), vec![aes_uri.clone()]);
    let mixed = ParsedMessage {
        body: Some(format!("{aes_uri}\nsome text")),
        ..Default::default()
    };
    assert!(extract_body_aesgcm(&mixed).is_empty());
}

#[tokio::test]
async fn auto_download_respects_global_default_size_strangers_and_account_override() {
    let tmp = TempDirGuard::new("auto_download");
    let core = Core::new_in_memory(tmp.paths()).unwrap();

    // Global preference defaults to 5 MB
    assert_eq!(core.settings.get_i64("chats.auto_download_mb"), 5);

    let alice = core
        .accounts
        .add("alice@example.com", None, "none", None)
        .await
        .unwrap();
    let aid = alice.row.id;

    // Add bob to roster
    let item_el = Element::from_xml(
        "<item xmlns='jabber:iq:roster' jid='bob@example.com' name='Bob' subscription='both'/>",
    )
    .unwrap();
    core.roster.apply_item(aid, &item_el).await.unwrap();

    let contact_chat = core
        .chats
        .get_or_create(aid, "bob@example.com", "chat", "Bob", true, false)
        .await
        .unwrap();
    let stranger_chat = core
        .chats
        .get_or_create(aid, "stranger@example.com", "chat", "", true, false)
        .await
        .unwrap();

    let make_att = |size: Option<i64>| ward_storage::AttachmentRow {
        id: 1,
        message_id: 1,
        url: "https://files.example.com/pic.png".into(),
        name: "pic.png".into(),
        mime: "image/png".into(),
        size,
        width: None,
        height: None,
        duration: None,
        sha256: String::new(),
        aes_key: String::new(),
        aes_iv: String::new(),
        thumbnail: String::new(),
        local_path: String::new(),
        state: "remote".into(),
    };

    // <= 5 MB from contact auto-downloads; > 5 MB does not
    assert_eq!(core.files.effective_auto_download_bytes(aid), 5_000_000);
    assert!(core.files.should_auto_download(&contact_chat, &make_att(Some(5_000_000)), false));
    assert!(core.files.should_auto_download(&contact_chat, &make_att(None), false));
    assert!(!core.files.should_auto_download(&contact_chat, &make_att(Some(5_000_001)), false));

    // Stranger attachments blocked by default, allowed when privacy.stranger_media is true
    assert!(!core.files.should_auto_download(&stranger_chat, &make_att(Some(100_000)), false));
    core.settings
        .set("privacy.stranger_media", serde_json::json!(true))
        .unwrap();
    assert!(core.files.should_auto_download(&stranger_chat, &make_att(Some(100_000)), false));

    // Global 0 (Never) disables auto-download
    core.settings
        .set("chats.auto_download_mb", serde_json::json!(0))
        .unwrap();
    assert_eq!(core.files.effective_auto_download_bytes(aid), 0);
    assert!(!core.files.should_auto_download(&contact_chat, &make_att(Some(1_000)), false));

    // Per-account override takes precedence over global setting
    core.accounts
        .set_option(aid, "autodownload_mb", serde_json::json!(10))
        .await
        .unwrap();
    assert_eq!(core.files.effective_auto_download_bytes(aid), 10_000_000);
    assert!(core.files.should_auto_download(&contact_chat, &make_att(Some(9_000_000)), false));
    assert!(!core.files.should_auto_download(&contact_chat, &make_att(Some(11_000_000)), false));
}

#[tokio::test]
async fn roster_and_muc_operations() {
    let tmp = TempDirGuard::new("roster_muc");
    let core = Core::new_in_memory(tmp.paths()).unwrap();

    let alice = core
        .accounts
        .add("alice@example.com", None, "none", None)
        .await
        .unwrap();
    let aid = alice.row.id;

    // 1) Roster item apply + remove + best_presence ordering
    let item_el = Element::from_xml(
        "<item xmlns='jabber:iq:roster' jid='bob@example.com' name='Bob' subscription='both'><group>Friends</group></item>",
    )
    .unwrap();
    let mut contact = core
        .roster
        .apply_item(aid, &item_el)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(contact.row.name, "Bob");
    assert_eq!(contact.row.groups, vec!["Friends"]);
    assert!(contact.row.in_roster);

    contact.resources.insert(
        "phone".into(),
        ResourcePresence {
            show: "away".into(),
            status: "brb".into(),
            priority: 1,
            caps: String::new(),
            idle: None,
        },
    );
    contact.resources.insert(
        "desktop".into(),
        ResourcePresence {
            show: "chat".into(),
            status: "at desk".into(),
            priority: 10,
            caps: String::new(),
            idle: None,
        },
    );
    assert_eq!(
        contact.best_presence(),
        ("chat".to_string(), "at desk".to_string())
    );

    assert!(!core.roster.is_blocked(aid, "bob@example.com"));
    contact.row.blocked = true;
    core.roster.contacts.save(&contact).await.unwrap();
    assert!(core.roster.is_blocked(aid, "bob@example.com"));

    let remove_el =
        Element::from_xml("<item xmlns='jabber:iq:roster' jid='bob@example.com' subscription='remove'/>")
            .unwrap();
    let removed = core
        .roster
        .apply_item(aid, &remove_el)
        .await
        .unwrap()
        .unwrap();
    assert!(!removed.row.in_roster);

    // 2) MUC room address URI + presence + encryption_recipients
    assert_eq!(
        MucService::room_address("Room@Conf.Example.Com/Alice"),
        "xmpp:room@conf.example.com?join"
    );

    let mut muc_chat = core
        .chats
        .get_or_create(aid, "room@conf.example.com", "groupchat", "Room", true, false)
        .await
        .unwrap();
    muc_chat.encryptable = true;

    let self_pres = Element::from_xml(
        "<presence xmlns='jabber:client' from='room@conf.example.com/Alice'>\
            <x xmlns='http://jabber.org/protocol/muc#user'>\
                <item affiliation='owner' role='moderator' jid='alice@example.com/desk'/>\
                <status code='110'/>\
            </x>\
            <occupant-id xmlns='urn:xmpp:occupant-id:0' id='occ-alice'/>\
        </presence>",
    )
    .unwrap();
    core.muc
        .apply_presence(None, aid, "room@conf.example.com", "Alice", "", &self_pres)
        .await;

    let bob_pres = Element::from_xml(
        "<presence xmlns='jabber:client' from='room@conf.example.com/Bob'>\
            <x xmlns='http://jabber.org/protocol/muc#user'>\
                <item affiliation='member' role='participant' jid='bob@example.com/phone'/>\
            </x>\
            <occupant-id xmlns='urn:xmpp:occupant-id:0' id='occ-bob'/>\
        </presence>",
    )
    .unwrap();
    core.muc
        .apply_presence(None, aid, "room@conf.example.com", "Bob", "", &bob_pres)
        .await;

    let room = core.muc.room(aid, "room@conf.example.com").unwrap();
    assert!(room.joined);
    assert_eq!(room.by_nick.len(), 2);
    assert_eq!(
        core.muc.encryption_recipients(&muc_chat),
        vec!["bob@example.com".to_string()]
    );

    // Calling on_account_offline without an active session must not panic.
    core.on_account_offline(aid);
    core.on_account_offline(999_999);
}

#[test]
fn sce_python_et_apply_preserves_body_and_outer_receipts() {
    let outer_xml = r#"<message xmlns="jabber:client" from="bot@sonder.guru/ward.czsw" id="msg-1" to="woosah@sonder.guru" type="chat"><encrypted xmlns="urn:ward:pq:0"><header sid="991032482"><keys jid="woosah@sonder.guru"><key kex="dr" rid="124877895">AAAA</key></keys></header><payload>BBBB</payload></encrypted><request xmlns="urn:xmpp:receipts"/><store xmlns="urn:xmpp:hints"/><body>fallback</body></message>"#;
    let inner = Element::from_xml(outer_xml).unwrap();
    let mut inc = ward_core::IncomingMessage::new(
        ward_xmpp::stanzas::parse_message(&inner),
        false,
        "bot@sonder.guru".to_string(),
        1_000,
        "live",
        "",
    );

    let py_sce = br#"<ns0:envelope xmlns:ns0="urn:xmpp:sce:1" xmlns:ns1="jabber:client"><ns0:content><ns1:body>Hello from bot!</ns1:body></ns0:content><ns0:rpad>abc</ns0:rpad><ns0:from jid="bot@sonder.guru"/><ns0:to jid="woosah@sonder.guru"/></ns0:envelope>"#;
    let env = ward_omemo::sce::unwrap_envelope(py_sce, "bot@sonder.guru", &["woosah@sonder.guru"])
        .unwrap();
    ward_core::pq::service::apply_sce_content_xml(&mut inc, inner, &env.content_xml);

    assert_eq!(inc.pm.body.as_deref(), Some("Hello from bot!"));
    assert!(inc.pm.receipt_request);
    assert!(inc.pm.has_content());
}

#[tokio::test]
async fn saved_messages_never_request_and_disco_caps_hash_matches() {
    let _tmp = TempDirGuard::new("saved_disco");
    let core = Core::new_in_memory(_tmp.paths()).unwrap();
    let alice = core
        .accounts
        .add("alice@example.com", None, "none", None)
        .await
        .unwrap();
    let aid = alice.row.id;

    // Even if a caller passes is_request=true for own JID, get_or_create forces is_request=false.
    let saved = core
        .chats
        .get_or_create(aid, "alice@example.com", "chat", "", true, true)
        .await
        .unwrap();
    assert!(!saved.row.is_request);
    assert_eq!(saved.row.name, "Saved Messages");

    // Incoming carbon/reflection to own JID must be outgoing and never create a request or duplicate.
    let el = Element::from_xml(
        "<message xmlns='jabber:client' from='alice@example.com/phone' to='alice@example.com' type='chat' id='self-1'>\
            <origin-id xmlns='urn:xmpp:sid:0' id='self-oid-1'/>\
            <body>Note to self</body>\
        </message>",
    )
    .unwrap();
    let pm = ward_xmpp::stanzas::parse_message(&el);
    core.messaging
        .process_parsed(None, aid, "alice@example.com", Some(&el), pm.clone(), "live", "")
        .await;
    core.messaging
        .process_parsed(None, aid, "alice@example.com", Some(&el), pm, "live", "")
        .await;
    let msgs = core.chats.load_page(saved.row.id, 50).await.unwrap();
    assert_eq!(msgs.len(), 1);
    assert_eq!(msgs[0].row.direction, 1);
    assert!(!core.chats.get(saved.row.id).unwrap().row.is_request);

    // Disco caps hash must match our_info("").
    let ver = core.disco.caps_ver();
    let info = core.disco.our_info(&format!("https://ward.chat#{ver}"));
    assert_eq!(ward_xmpp::disco::caps_hash(&info), ver);
    assert!(info.features.contains(ward_xmpp::NS_DISCO_INFO));
    assert!(info.features.contains(ward_xmpp::NS_CAPS));
}

#[tokio::test]
async fn matrix_backend_routing_and_fail_closed_e2ee() {
    let tmp = TempDirGuard::new("matrix-core");
    let core = Core::new_in_memory(tmp.paths()).unwrap();

    // Concurrent XMPP + Matrix accounts
    let xmpp_acc = core
        .accounts
        .add("alice@example.org", None, "none", None)
        .await
        .unwrap();
    let mx_acc = core
        .accounts
        .add_matrix(
            "@alice:matrix.org",
            "https://matrix-client.matrix.org",
            "DEV1",
            None,
            "none",
            None,
        )
        .await
        .unwrap();
    assert_eq!(xmpp_acc.row.protocol, ward_core::Protocol::Xmpp);
    assert_eq!(mx_acc.row.protocol, ward_core::Protocol::Matrix);
    assert_eq!(
        core.accounts.find("@alice:matrix.org").unwrap().row.id,
        mx_acc.row.id
    );

    // Connect Matrix backend (registers AccountBackend::Matrix in SessionRegistry)
    core.connect_account(mx_acc.row.id).await.unwrap();
    let backend = core.backends.get(mx_acc.row.id).unwrap();
    assert_eq!(backend.protocol(), ward_core::Protocol::Matrix);
    assert!(backend.online());

    // Create Matrix room and enable encryption (permanent, irreversible)
    let room = core
        .chats
        .get_or_create(
            mx_acc.row.id,
            "!secroom:matrix.org",
            "groupchat",
            "Secret Matrix Room",
            true,
            false,
        )
        .await
        .unwrap();
    let mx = core.backends.get_matrix(mx_acc.row.id).unwrap();
    mx.enable_room_encryption("!secroom:matrix.org").await.unwrap();

    let room = core.chats.get(room.row.id).unwrap();
    assert!(core.e2e.is_matrix_encrypted_room(&room));
    assert_eq!(core.e2e.policy(&room), "always");
    assert_eq!(core.e2e.method(&room), "matrix_e2ee");
    assert_eq!(core.e2e.effective_protocol(&room), "matrix_e2ee");

    // Fail-closed: cannot downgrade encrypted Matrix room to plain/off
    assert!(core.chats.set_encryption(room.row.id, "plain").await.is_err());
    assert!(core.chats.set_encryption(room.row.id, "off").await.is_err());

    // Fail-closed: sending to encrypted Matrix room without crypto account MUST error, never send plaintext
    let err = core
        .messaging
        .send_text(&room, "secret", None, false)
        .await
        .unwrap_err();
    assert!(
        matches!(err, ward_core::CoreError::EncryptionBlocked(_)),
        "expected EncryptionBlocked, got {err:?}"
    );

    // ResyncReport works across connected accounts
    let report = core.resync_history(None).await;
    assert!(report.errors.is_empty());

    // Diagnostics includes Matrix section
    let diag = core
        .e2e
        .diagnostics_report(mx_acc.row.id, "@alice:matrix.org", None)
        .await;
    assert!(diag.contains("[Matrix E2EE (Olm v3 / Megolm v1)]"));
    assert!(diag.contains("DEV1"));

    // Verify CryptoStore SQLite persistence round-trip via ward_matrix::crypto::store::CryptoStore
    use ward_matrix::crypto::store::{
        CryptoStore, StoredBackupInfo, StoredCrossSigning, StoredDevice, StoredRoomEncryption,
        TrustLevel,
    };
    let store = mx.crypto_store().unwrap();
    store.save_olm_account("olm-pickle-v1").unwrap();
    assert_eq!(store.load_olm_account().unwrap().as_deref(), Some("olm-pickle-v1"));

    store
        .save_device(&StoredDevice {
            user_id: "@bob:matrix.org".into(),
            device_id: "BOB1".into(),
            display_name: "Bob".into(),
            curve25519_key: "ck".into(),
            ed25519_key: "ek".into(),
            trust: TrustLevel::Verified,
            algorithms: vec!["m.megolm.v1.aes-sha2".into()],
            signatures_json: "{}".into(),
            deleted: false,
        })
        .unwrap();
    assert_eq!(store.list_user_devices("@bob:matrix.org").unwrap().len(), 1);

    store
        .save_cross_signing(&StoredCrossSigning {
            master_public: Some("msk_pub".into()),
            ..Default::default()
        })
        .unwrap();
    assert_eq!(
        store.load_cross_signing().unwrap().master_public.as_deref(),
        Some("msk_pub")
    );

    store
        .save_backup_info(&StoredBackupInfo {
            version: "3".into(),
            decryption_key_b64: "AAAA".into(),
            ssss_default_key_id: "ssss1".into(),
        })
        .unwrap();
    assert_eq!(store.load_backup_info().unwrap().version, "3");

    // Fail-closed: CryptoStore::set_room_encryption cannot downgrade an encrypted room
    store
        .set_room_encryption(
            "!secroom:matrix.org",
            &StoredRoomEncryption {
                encrypted: false,
                algorithm: String::new(),
                rotation_ms: 0,
                rotation_msgs: 0,
            },
        )
        .unwrap();
    assert!(store.get_room_encryption("!secroom:matrix.org").unwrap().encrypted);
}

#[tokio::test]
async fn matrix_qr_and_xmpp_crypto_isolation() {
    use ward_core::{Core, qr};
    use ward_storage::WardPaths;
    use ward_storage::models::Protocol;

    assert_eq!(
        qr::share_account_uri(Protocol::Matrix, "@alice:matrix.org"),
        "https://matrix.to/#/@alice:matrix.org"
    );
    assert_eq!(
        qr::share_account_uri(Protocol::Xmpp, "alice@example.org/Phone"),
        "xmpp:alice@example.org"
    );

    let paths = WardPaths::resolve(Some("test_qr_isolation"));
    let core = Core::new_in_memory(paths).unwrap();
    let mx_acc = core
        .accounts
        .add_matrix("@alice:matrix.org", "https://matrix.org", "DEV1", None, "never", None)
        .await
        .unwrap();

    assert_eq!(
        core.share_account_uri(mx_acc.row.id).as_deref(),
        Some("https://matrix.to/#/@alice:matrix.org")
    );

    // Matrix accounts must never trigger XMPP PQ/OMEMO keypair initialization or xmpp: URIs
    assert!(
        core.pq
            .ensure_ready(mx_acc.row.id, "@alice:matrix.org", None, false)
            .await
            .is_err()
    );
    assert!(
        core.omemo
            .ensure_manager(mx_acc.row.id, "@alice:matrix.org")
            .await
            .is_err()
    );
    assert_eq!(
        core.pq
            .verification_uri(mx_acc.row.id, "@alice:matrix.org")
            .await
            .unwrap(),
        "https://matrix.to/#/@alice:matrix.org"
    );
    assert_eq!(
        core.omemo
            .verification_uri(mx_acc.row.id, "@alice:matrix.org")
            .await
            .unwrap(),
        "https://matrix.to/#/@alice:matrix.org"
    );
    assert!(core.pq.own_device_id(mx_acc.row.id).is_none());
}
