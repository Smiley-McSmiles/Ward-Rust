use std::path::PathBuf;
use std::sync::Arc;

use uuid::Uuid;
use ward_core::models::IncomingMessage;
use ward_core::pq::service::{apply_sce_content_xml, split_sce_children};
use ward_core::pq::stanzas::{self as pq_stanzas, PqKeyEnvelope, NS_PQ};
use ward_core::session::AccountSession;
use ward_core::{Core, CoreError, WardPaths};
use ward_xmpp::stanzas::{parse_message, NS_CLIENT, NS_HINTS, NS_REACTIONS};
use ward_xmpp::Element;

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ward-audit-{name}-{}", Uuid::new_v4().simple()));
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

#[tokio::test]
async fn saved_messages_self_device_never_encrypted_or_self_decrypted() {
    let tmp = TempDirGuard::new("saved-msg");
    let core = Core::new_in_memory(tmp.paths()).unwrap();
    let acc = core
        .accounts
        .add("woosah@sonder.guru", None, "none", None)
        .await
        .unwrap();
    let aid = acc.row.id;

    let bundle = core
        .pq
        .ensure_ready(aid, "woosah@sonder.guru", None, false)
        .await
        .unwrap();
    let own_id = bundle.device_id;

    // Seed a stale self-to-self session in pq_store and verify ensure_ready cleans it up.
    core.pq
        .storage(aid)
        .put_kv(&format!("session:woosah@sonder.guru:{own_id}"), "{}")
        .await
        .unwrap();
    assert!(
        core.pq
            .storage(aid)
            .get_kv(&format!("session:woosah@sonder.guru:{own_id}"))
            .await
            .unwrap()
            .is_some()
    );
    core.pq
        .ensure_ready(aid, "woosah@sonder.guru", None, false)
        .await
        .unwrap();
    assert!(
        core.pq
            .storage(aid)
            .get_kv(&format!("session:woosah@sonder.guru:{own_id}"))
            .await
            .unwrap()
            .is_none()
    );

    // Own device must never be encrypted to.
    let err = core
        .pq
        .encrypt_payload_for_targets(
            aid,
            "woosah@sonder.guru",
            &[("woosah@sonder.guru".to_string(), own_id, None)],
            b"hello self",
        )
        .await
        .unwrap_err();
    assert!(matches!(err, CoreError::OnlyThisDevice));

    // Own device must never be decrypted from via decrypt_raw_for_device.
    let raw_err = core
        .pq
        .decrypt_raw_for_device(
            aid,
            "woosah@sonder.guru",
            "woosah@sonder.guru",
            own_id,
            "pqxdh",
            "AAAA",
            None,
        )
        .await
        .unwrap_err();
    assert!(raw_err.to_string().contains("own device"));

    // Incoming Saved Messages carbon/MAM from own_jid + own_id must clear body/pq cleanly with no error.
    let sess = AccountSession::new(aid, Arc::downgrade(&core));
    let mut msg = Element::new("message", NS_CLIENT)
        .with_attr("from", "woosah@sonder.guru/Ward")
        .with_attr("to", "woosah@sonder.guru")
        .with_attr("type", "chat")
        .with_attr("id", "saved-1");
    msg.add_child(Element::new("body", NS_CLIENT).with_text("fallback"));
    msg.add_child(pq_stanzas::build_encrypted(
        own_id,
        &[PqKeyEnvelope {
            jid: "woosah@sonder.guru".to_string(),
            rid: 999_999, // encrypted only for another device (e.g. Android)
            kex: "dr".to_string(),
            envelope_b64: "AAAA".to_string(),
        }],
        Some("BBBB"),
    ));
    let pm = parse_message(&msg);
    let mut inc = IncomingMessage::new(pm, true, "woosah@sonder.guru".to_string(), 1_700_000_000_000, "mam", "");
    core.pq.decrypt_incoming(&sess, &msg, &mut inc).await;
    assert!(inc.decrypt_error.is_empty(), "unexpected error: {}", inc.decrypt_error);
    assert!(inc.pm.body.is_none());
    assert!(inc.pm.pq.is_none());
}

#[tokio::test]
async fn e2e_policy_off_and_plain_both_disable_encryption() {
    let tmp = TempDirGuard::new("policy-off");
    let core = Core::new_in_memory(tmp.paths()).unwrap();
    let acc = core
        .accounts
        .add("alice@example.com", None, "none", None)
        .await
        .unwrap();
    let mut chat = core
        .chats
        .get_or_create(acc.row.id, "bob@example.com", "chat", "Bob", true, false)
        .await
        .unwrap();

    core.chats.set_encryption(chat.row.id, "plain").await.unwrap();
    chat = core.chats.get(chat.row.id).unwrap();
    assert_eq!(core.e2e.policy(&chat), "off");
    assert_eq!(core.e2e.method(&chat), "none");

    core.chats.set_encryption(chat.row.id, "off").await.unwrap();
    chat = core.chats.get(chat.row.id).unwrap();
    assert_eq!(core.e2e.policy(&chat), "off");
    assert_eq!(core.e2e.method(&chat), "none");
}

#[test]
fn split_sce_children_and_apply_sce_content_xml_parity() {
    let mut msg = Element::new("message", NS_CLIENT)
        .with_attr("from", "bob@example.com/res")
        .with_attr("to", "alice@example.com")
        .with_attr("type", "chat")
        .with_attr("id", "m1");
    msg.add_child(Element::new("body", NS_CLIENT).with_text("hello"));
    msg.add_child(
        Element::new("reactions", NS_REACTIONS)
            .with_attr("id", "target-1")
            .with_child(Element::new("reaction", NS_REACTIONS).with_text("👍")),
    );
    msg.add_child(Element::new("composing", "http://jabber.org/protocol/chatstates"));
    msg.add_child(Element::new("store", NS_HINTS));

    let (inside, outside) = split_sce_children(&msg);
    assert_eq!(inside.len(), 3);
    assert_eq!(outside.len(), 1);
    assert_eq!(outside[0].name, "store");

    let mut enc_msg = Element::new("message", NS_CLIENT)
        .with_attr("from", "bob@example.com/res")
        .with_attr("to", "alice@example.com")
        .with_attr("type", "chat")
        .with_attr("id", "m1");
    enc_msg.add_child(Element::new("body", NS_CLIENT).with_text("fallback"));
    enc_msg.add_child(Element::new("encrypted", NS_PQ));

    let pm = parse_message(&enc_msg);
    let mut inc = IncomingMessage::new(pm, false, "bob@example.com".to_string(), 1_700_000_000_000, "live", "");
    let inside_xml: Vec<String> = inside.iter().map(|e| e.to_xml()).collect();
    apply_sce_content_xml(&mut inc, enc_msg, &inside_xml);
    assert_eq!(inc.pm.body.as_deref(), Some("hello"));
    assert!(inc.pm.reactions.is_some());
    assert!(inc.pm.pq.is_none());
}
