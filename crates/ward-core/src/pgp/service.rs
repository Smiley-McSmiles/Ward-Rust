//! XEP-0373 (OpenPGP for XMPP) and XEP-0374 (OpenPGP IM `<signcrypt/>`).

use std::collections::BTreeSet;
use std::sync::{Arc, Weak};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use ward_storage::util::bare_jid;
use ward_storage::{DbHandle, PgpKeyRow};
use ward_xmpp::stanzas::{self, NS_CLIENT, NS_HINTS};
use ward_xmpp::{pep, Element};

use crate::core::Core;
use crate::models::{ChatRuntime, CoreError, IncomingMessage, Result};
use crate::pep::{open_publish_options, Pep};
use crate::pgp::gnupg;
use crate::pq::service::{apply_sce_content_xml, split_sce_children};
use crate::session::AccountSession;
use crate::util::{timestamp_ms, timestamp_secs};

pub const NS_OPENPGP: &str = "urn:xmpp:openpgp:0";
pub const NS_OPENPGP_KEYS: &str = "urn:xmpp:openpgp:0:public-keys";
pub const NS_OPENPGP_PK_NOTIFY: &str = "urn:xmpp:openpgp:0:public-keys:";
const FALLBACK_BODY: &str = "This message is encrypted with OpenPGP for XMPP (XEP-0373).";

/// Manages XEP-0373 PEP public keys and XEP-0374 signcrypted IM messages.
pub struct PgpService {
    core: Weak<Core>,
    db: DbHandle,
}

impl PgpService {
    pub fn new(core: Weak<Core>, db: DbHandle) -> Self {
        Self { core, db }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub fn register_pep_handlers(core: &Arc<Core>) {
        let weak = Arc::downgrade(core);
        core.pep.register(
            NS_OPENPGP_KEYS,
            move |session, frm, items, _retracted| {
                let weak = weak.clone();
                async move {
                    if let Some(c) = weak.upgrade() {
                        c.pgp.on_keys_event(&session, &frm, &items).await;
                    }
                }
            },
            true,
        );
    }

    pub fn describe(&self, _chat: &ChatRuntime) -> (String, String) {
        (
            "encrypted".into(),
            "Encrypted end-to-end with OpenPGP (XEP-0373)".into(),
        )
    }

    pub async fn available(&self) -> bool {
        gnupg::gpg_available().await
    }

    pub async fn own_key_fingerprint(&self, account_id: i64, jid: &str) -> Option<String> {
        let key = format!("pgp:{account_id}:own_fpr");
        if let Ok(Some(fp)) = self.db.run(move |db| db.kv_get(&key)).await
            && !fp.is_empty()
        {
            return Some(fp);
        }
        let bare = bare_jid(jid);
        if let Ok(keys) = gnupg::list_keys(true).await {
            return keys
                .into_iter()
                .find(|k| k.uids.iter().any(|u| u.contains(&bare)))
                .map(|k| k.fingerprint);
        }
        None
    }

    pub async fn set_own_key(&self, account_id: i64, fingerprint: &str) -> Result<()> {
        let key = format!("pgp:{account_id}:own_fpr");
        let fp = fingerprint.to_string();
        self.db.run(move |db| db.kv_set(&key, &fp)).await?;
        Ok(())
    }

    pub async fn publish_own_key(&self, session: &AccountSession) -> Result<()> {
        let own = bare_jid(&session.jid());
        let Some(fp) = self.own_key_fingerprint(session.account_id, &own).await else {
            return Ok(());
        };
        let raw = gnupg::export_public_key(&fp).await?;
        let pubkey_el = Element::new("pubkey", NS_OPENPGP)
            .with_attr("date", stanzas::format_stamp(timestamp_secs() as f64))
            .with_child(Element::new("data", NS_OPENPGP).with_text(B64.encode(&raw)));
        let opts = open_publish_options("1");
        Pep::publish(
            session,
            &format!("{NS_OPENPGP_PK_NOTIFY}{fp}"),
            pubkey_el,
            Some("current"),
            Some(&opts),
        )
        .await?;

        let mut list = Element::new("public-keys-list", NS_OPENPGP);
        list.add_child(
            Element::new("pubkey-metadata", NS_OPENPGP)
                .with_attr("v4-fingerprint", &fp)
                .with_attr("date", stanzas::format_stamp(timestamp_secs() as f64)),
        );
        Pep::publish(
            session,
            NS_OPENPGP_KEYS,
            list,
            Some("current"),
            Some(&opts),
        )
        .await
    }

    async fn on_keys_event(
        &self,
        session: &AccountSession,
        frm: &str,
        items: &[pep::PepItem],
    ) {
        let bare = bare_jid(frm);
        let now = timestamp_ms();
        for it in items {
            let Some(p) = &it.payload else { continue };
            for meta in p.children("pubkey-metadata", NS_OPENPGP) {
                if let Some(fpr) = meta.attr("v4-fingerprint") {
                    let row = PgpKeyRow {
                        account_id: session.account_id,
                        jid: bare.clone(),
                        fingerprint: fpr.to_string(),
                        trust: "TRUSTED".to_string(),
                        announced: true,
                        first_seen: now,
                        last_seen: now,
                    };
                    let _ = self.db.run(move |db| db.pgp_upsert_key(&row)).await;
                    let _ = self.fetch_and_import_key(session, &bare, fpr).await;
                }
            }
        }
    }

    async fn fetch_and_import_key(
        &self,
        session: &AccountSession,
        jid: &str,
        fpr: &str,
    ) -> Result<()> {
        let items = Pep::get_items(
            session,
            Some(&bare_jid(jid)),
            &format!("{NS_OPENPGP_PK_NOTIFY}{fpr}"),
            &[],
            Some(1),
        )
        .await?;
        for it in items {
            if let Some(p) = it.payload
                && let Some(data_b64) = p.child_text("data", NS_OPENPGP)
                && let Ok(raw) = B64.decode(data_b64.split_whitespace().collect::<String>())
            {
                gnupg::import_key(&raw).await?;
            }
        }
        Ok(())
    }

    pub async fn encrypt_stanza(
        &self,
        session: &AccountSession,
        chat: &ChatRuntime,
        el: &Element,
    ) -> Result<Element> {
        let aid = session.account_id;
        let own = bare_jid(&session.jid());
        let own_fpr = self.own_key_fingerprint(aid, &own).await;

        let recips: Vec<String> = if chat.row.chat_type == "groupchat" {
            self.core()
                .map(|c| c.muc.encryption_recipients(chat))
                .unwrap_or_default()
        } else {
            vec![bare_jid(&chat.row.jid)]
        };

        let mut fpr_targets: BTreeSet<String> = BTreeSet::new();
        if let Some(ref f) = own_fpr {
            fpr_targets.insert(f.clone());
        }
        let mut peer_key_count = 0usize;
        for r in &recips {
            let r_owned = r.clone();
            for row in self
                .db
                .run(move |db| db.pgp_list_keys(aid, Some(&r_owned)))
                .await?
            {
                if row.trust != "DISTRUSTED" {
                    if *r != own {
                        peer_key_count += 1;
                    }
                    fpr_targets.insert(row.fingerprint);
                }
            }
        }
        let needs_peer_key = recips.iter().any(|r| *r != own);
        if fpr_targets.is_empty() || (needs_peer_key && peer_key_count == 0) {
            return Err(CoreError::EncryptionBlocked(format!(
                "No OpenPGP keys found for {}",
                chat.row.jid
            )));
        }

        let (inside, outside) = split_sce_children(el);
        let mut signcrypt = Element::new("signcrypt", NS_OPENPGP);
        for r in &recips {
            signcrypt.add_child(Element::new("to", NS_OPENPGP).with_attr("jid", r));
        }
        signcrypt.add_child(
            Element::new("time", NS_OPENPGP)
                .with_attr("stamp", stanzas::format_stamp(timestamp_secs() as f64)),
        );
        signcrypt.add_child(
            Element::new("rpad", NS_OPENPGP).with_text(crate::util::random_hex(16)),
        );
        let mut payload = Element::new("payload", NS_OPENPGP);
        for c in inside {
            payload.add_child(c);
        }
        signcrypt.add_child(payload);

        let target_vec: Vec<String> = fpr_targets.into_iter().collect();
        let ct = gnupg::encrypt_sign(
            signcrypt.to_xml().as_bytes(),
            &target_vec,
            own_fpr.as_deref(),
        )
        .await?;

        let mut out = Element::new(el.name.clone(), el.ns.clone());
        out.attrs = el.attrs.clone();
        for o in outside {
            if o.name != "body" {
                out.add_child(o);
            }
        }
        out.add_child(Element::new("openpgp", NS_OPENPGP).with_text(B64.encode(ct)));
        stanzas::add_eme(&mut out, NS_OPENPGP, "OpenPGP for XMPP");
        if el.child_text("body", NS_CLIENT).is_some() {
            out.add_child(Element::new("body", NS_CLIENT).with_text(FALLBACK_BODY));
        }
        if out.child("store", NS_HINTS).is_none() {
            out.add_child(Element::new("store", NS_HINTS));
        }
        Ok(out)
    }

    pub async fn decrypt_incoming(
        &self,
        session: &AccountSession,
        el: &Element,
        inc: &mut IncomingMessage,
    ) {
        inc.encryption = "pgp".to_string();
        let Some(pgp_el) = inc.pm.openpgp.clone() else {
            return;
        };
        let (inner, _) = stanzas::unwrap_message(el);
        let Ok(ct) = B64.decode(pgp_el.text().split_whitespace().collect::<String>()) else {
            inc.decrypt_error = "Malformed OpenPGP payload".to_string();
            return;
        };
        let (pt, _signer) = match gnupg::decrypt(&ct).await {
            Ok(v) => v,
            Err(e) => {
                if let Some(core) = self.core() {
                    core.e2e.record_error(
                        "pgp-decrypt",
                        &inc.peer,
                        &e.to_string(),
                        session.account_id,
                    );
                }
                inc.decrypt_error = format!("Could not decrypt OpenPGP message ({e})");
                return;
            }
        };
        let xml_str = String::from_utf8_lossy(&pt);
        if xml_str.contains("<!DOCTYPE") || xml_str.contains("<!ENTITY") {
            inc.decrypt_error = "Rejected an OpenPGP message: refusing XML with a document type".to_string();
            return;
        }
        let Ok(signcrypt) = Element::from_xml(&xml_str) else {
            inc.decrypt_error = "Invalid OpenPGP signcrypt XML".to_string();
            return;
        };
        if signcrypt.name != "signcrypt" || signcrypt.ns != NS_OPENPGP {
            inc.decrypt_error = "Rejected an OpenPGP message: not a signcrypt element".to_string();
            return;
        }
        let expect_to: Vec<String> = if inc.pm.msg_type == "groupchat" {
            vec![bare_jid(&inc.pm.from_jid), bare_jid(&session.jid())]
        } else if inc.outgoing {
            vec![bare_jid(&inc.peer)]
        } else {
            vec![bare_jid(&session.jid())]
        };
        let to_match = signcrypt
            .children("to", NS_OPENPGP)
            .into_iter()
            .any(|t| {
            t.attr("jid")
                .map(bare_jid)
                .is_some_and(|j| expect_to.contains(&j))
        });
        if !to_match {
            inc.decrypt_error = "Rejected an OpenPGP message: the message was meant for someone else".to_string();
            return;
        }
        if let Some(t_el) = signcrypt.child("time", NS_OPENPGP)
            && let Some(stamp_str) = t_el.attr("stamp")
            && let Some(stamp) = stanzas::parse_stamp(stamp_str)
            && stamp - (timestamp_secs() as f64) > 7.0 * 86_400.0
        {
            inc.decrypt_error = "Rejected an OpenPGP message: the message is dated in the future".to_string();
            return;
        }
        let content_xml: Vec<String> = signcrypt
            .child("payload", NS_OPENPGP)
            .map(|p| {
                p.children
                    .iter()
                    .filter_map(|n| match n {
                        ward_xmpp::Node::Element(c) => Some(c.to_xml()),
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default();
        apply_sce_content_xml(inc, inner.clone(), &content_xml);
    }
}
