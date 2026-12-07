//! Unified End-to-End Encryption Policy Engine:
//! cascade (`PQ -> OMEMO 2 -> Legacy OMEMO -> PGP -> Plain`), error ring buffer, and diagnostics.

use std::collections::VecDeque;
use std::sync::{Arc, RwLock, Weak};

use serde::{Deserialize, Serialize};
use ward_xmpp::stanzas::NS_CLIENT;
use ward_xmpp::Element;

use crate::core::Core;
use crate::i18n::tr;
use crate::models::{ChatRuntime, CoreError, IncomingMessage, Result};
use crate::session::AccountSession;
use crate::util::timestamp_secs;

pub const MAX_RECENT_ERRORS: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptionErrorEntry {
    pub timestamp: i64,
    pub protocol: String,
    pub context: String,
    pub detail: String,
    pub account_id: i64,
}

fn format_age(seconds: Option<i64>) -> String {
    match seconds {
        None => "never".to_string(),
        Some(s) if s < 60 => format!("{s}s ago"),
        Some(s) if s < 3600 => format!("{}m ago", s / 60),
        Some(s) if s < 86_400 => format!("{}h ago", s / 3600),
        Some(s) => format!("{}d {}h ago", s / 86_400, (s % 86_400) / 3600),
    }
}

/// Orchestrates E2E policy resolution, stanza encryption/decryption cascade, and diagnostics.
pub struct E2E {
    core: Weak<Core>,
    recent_errors: RwLock<VecDeque<EncryptionErrorEntry>>,
}

impl E2E {
    pub fn new(core: Weak<Core>) -> Self {
        Self {
            core,
            recent_errors: RwLock::new(VecDeque::with_capacity(MAX_RECENT_ERRORS)),
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub fn record_error(&self, protocol: &str, context: &str, detail: &str, account_id: i64) {
        let mut guard = self.recent_errors.write().unwrap();
        if guard.len() >= MAX_RECENT_ERRORS {
            guard.pop_front();
        }
        guard.push_back(EncryptionErrorEntry {
            timestamp: timestamp_secs(),
            protocol: protocol.to_string(),
            context: context.to_string(),
            detail: detail.to_string(),
            account_id,
        });
    }

    pub fn recent_errors(&self, account_id: Option<i64>) -> Vec<EncryptionErrorEntry> {
        let guard = self.recent_errors.read().unwrap();
        match account_id {
            None => guard.iter().cloned().collect(),
            Some(aid) => guard
                .iter()
                .filter(|e| e.account_id == 0 || e.account_id == aid)
                .cloned()
                .collect(),
        }
    }

    /// Resolve effective policy: `"always"` | `"when_available"` | `"off"`.
    pub fn policy(&self, chat: &ChatRuntime) -> String {
        if matches!(chat.row.encryption.as_str(), "plain" | "off") {
            return "off".to_string();
        }
        let Some(core) = self.core() else {
            return "always".to_string();
        };
        let mut pol = core
            .accounts
            .get(chat.row.account_id)
            .map(|a| a.option_str("encryption"))
            .unwrap_or_else(|| "default".to_string());
        if pol.is_empty() || pol == "default" {
            pol = core.settings.get_str("encryption.default");
        }
        if pol == "pq" {
            pol = "always".to_string();
        }
        if matches!(
            chat.row.encryption.as_str(),
            "omemo2" | "omemo-legacy" | "pq" | "pqxdh" | "spqr"
        ) {
            return "always".to_string();
        }
        if matches!(chat.row.encryption.as_str(), "omemo" | "pgp") && pol == "off" {
            return "always".to_string();
        }
        if pol.is_empty() {
            "always".to_string()
        } else {
            pol
        }
    }

    /// Resolve preferred protocol: `"pq"` | `"omemo2"` | `"omemo-legacy"` | `"pgp"`.
    pub fn preferred_protocol(&self, chat: &ChatRuntime) -> String {
        match chat.row.encryption.as_str() {
            "pq" | "pqxdh" | "spqr" => return "pq".to_string(),
            "omemo" | "omemo-legacy" => return "omemo-legacy".to_string(),
            "omemo2" | "pgp" => return chat.row.encryption.clone(),
            _ => {}
        }
        if let Some(core) = self.core() {
            if core
                .accounts
                .get(chat.row.account_id)
                .is_some_and(|a| a.option_str("encryption") == "pq")
            {
                return "pq".to_string();
            }
            let s = core.settings.get_str("encryption.protocol");
            if !s.is_empty() {
                return s;
            }
        }
        "omemo-legacy".to_string()
    }

    /// Determine which method will handle this chat: `"pq"` | `"omemo"` | `"pgp"` | `"none"`.
    pub fn method(&self, chat: &ChatRuntime) -> &'static str {
        if self.policy(chat) == "off" {
            return "none";
        }
        match chat.row.encryption.as_str() {
            "pgp" => return "pgp",
            "pq" | "pqxdh" | "spqr" => return "pq",
            "omemo" | "omemo2" | "omemo-legacy" => return "omemo",
            _ => {}
        }
        let Some(core) = self.core() else {
            return "pq";
        };
        if core
            .accounts
            .get(chat.row.account_id)
            .is_some_and(|a| a.option_str("encryption") == "pq")
        {
            return "pq";
        }
        let pref = self.preferred_protocol(chat);
        let pq_ok = core.pq.available();
        let omemo_ok = core.omemo.available();
        let aid = chat.row.account_id;

        if pref == "pq" {
            if !pq_ok {
                return "omemo";
            }
            if chat.row.chat_type == "chat" {
                if core.pq.has_peer_devices(aid, &chat.row.jid) {
                    return "pq";
                }
                if omemo_ok && core.omemo.has_peer_devices(aid, &chat.row.jid) {
                    return "omemo";
                }
                return "pq";
            }
            if chat.row.chat_type == "groupchat" && chat.encryptable {
                let recips = core.muc.encryption_recipients(chat);
                if !recips.is_empty() && recips.iter().all(|j| core.pq.has_peer_devices(aid, j)) {
                    return "pq";
                }
                if !recips.is_empty()
                    && omemo_ok
                    && recips.iter().any(|j| {
                        !core.pq.has_peer_devices(aid, j) && core.omemo.has_peer_devices(aid, j)
                    })
                {
                    return "omemo";
                }
            }
            return "pq";
        }

        if !omemo_ok {
            return if pq_ok { "pq" } else { "omemo" };
        }
        if pq_ok {
            if chat.row.chat_type == "chat" {
                if core.pq.has_peer_devices(aid, &chat.row.jid)
                    && !core.omemo.has_peer_devices(aid, &chat.row.jid)
                {
                    return "pq";
                }
            } else if chat.row.chat_type == "groupchat" && chat.encryptable {
                let recips = core.muc.encryption_recipients(chat);
                if !recips.is_empty()
                    && recips.iter().all(|j| core.pq.has_peer_devices(aid, j))
                    && !recips.iter().all(|j| core.omemo.has_peer_devices(aid, j))
                {
                    return "pq";
                }
            }
        }
        "omemo"
    }

    /// Resolve the concrete protocol that will actually be used for `chat`:
    /// `"pq"` | `"omemo2"` | `"omemo-legacy"` | `"pgp"` | `"none"`.
    pub fn effective_protocol(&self, chat: &ChatRuntime) -> &'static str {
        match self.method(chat) {
            "none" => "none",
            "pgp" => "pgp",
            "pq" => "pq",
            _ => {
                let Some(core) = self.core() else {
                    return "omemo2";
                };
                let pref = self.preferred_protocol(chat);
                let force = if chat.row.encryption == "omemo2" {
                    "omemo2"
                } else if matches!(chat.row.encryption.as_str(), "omemo" | "omemo-legacy") {
                    "omemo-legacy"
                } else if pref == "omemo-legacy" {
                    "prefer-legacy"
                } else {
                    ""
                };
                let recips: Vec<String> = if chat.row.chat_type == "groupchat" {
                    core.muc.encryption_recipients(chat)
                } else {
                    vec![chat.row.jid.clone()]
                };
                match core
                    .omemo
                    .choose_send_version(chat.row.account_id, &recips, force, true)
                {
                    ward_omemo::OmemoVersion::Legacy => "omemo-legacy",
                    ward_omemo::OmemoVersion::Omemo2 => "omemo2",
                }
            }
        }
    }

    pub fn describe(&self, chat: &ChatRuntime) -> (String, String) {
        let meth = self.method(chat);
        if meth == "none" {
            return ("plain".into(), tr("Encryption is off for this chat"));
        }
        if chat.row.chat_type == "groupchat" && !chat.encryptable {
            if self.policy(chat) == "always"
                && matches!(
                    chat.row.encryption.as_str(),
                    "pq" | "pqxdh" | "spqr" | "omemo" | "omemo2" | "omemo-legacy" | "pgp"
                )
            {
                return (
                    "blocked".into(),
                    tr("This group cannot be encrypted: it is public or members can't see each other's addresses"),
                );
            }
            return ("plain".into(), tr("Public groups are not encrypted"));
        }
        let Some(core) = self.core() else {
            return ("plain".into(), String::new());
        };
        match meth {
            "pgp" => core.pgp.describe(chat),
            "pq" => core.pq.describe(chat),
            _ => core.omemo.describe(chat),
        }
    }

    pub fn refresh(&self, chat_id: i64) {
        let Some(core) = self.core() else {
            return;
        };
        if let Some(chat) = core.chats.get(chat_id) {
            let (state, reason) = self.describe(&chat);
            core.chats.update_runtime(chat_id, |c| {
                c.encryption_state = state;
                c.encryption_reason = reason;
            });
        }
    }

    pub fn history_sync(&self, account_id: i64, started: bool) {
        if let Some(core) = self.core() {
            core.omemo.history_sync(account_id, started);
            core.pq.history_sync(account_id, started);
        }
    }

    pub async fn encrypt(
        &self,
        session: &AccountSession,
        chat: &ChatRuntime,
        el: &Element,
    ) -> Result<(Element, String)> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let meth = self.method(chat);
        let policy = self.policy(chat);
        let has_payload = el.child("body", NS_CLIENT).is_some()
            || el.child("reactions", ward_xmpp::stanzas::NS_REACTIONS).is_some()
            || el.child("reply", ward_xmpp::stanzas::NS_REPLY).is_some();
        if meth == "none" || !has_payload {
            return Ok((el.clone(), String::new()));
        }
        if chat.row.chat_type == "groupchat" && !chat.encryptable {
            if policy == "always"
                && matches!(
                    chat.row.encryption.as_str(),
                    "pq" | "pqxdh" | "spqr" | "omemo" | "omemo2" | "omemo-legacy" | "pgp"
                )
            {
                return Err(CoreError::EncryptionBlocked(tr("This group cannot be encrypted")));
            }
            return Ok((el.clone(), String::new()));
        }
        if meth == "pgp" {
            return Ok((core.pgp.encrypt_stanza(session, chat, el).await?, "pgp".into()));
        }

        let acc_forced_pq = core
            .accounts
            .get(chat.row.account_id)
            .is_some_and(|a| a.option_str("encryption") == "pq");
        let allow_pq_fallback =
            matches!(chat.row.encryption.as_str(), "" | "default") && !acc_forced_pq;
        let preferred = self.preferred_protocol(chat);

        if meth == "pq" {
            match core.pq.encrypt_stanza(session, chat, el).await {
                Ok(res) => return Ok(res),
                Err(CoreError::PqNoPeerDevices(_)) if allow_pq_fallback => {
                    match core.omemo.encrypt_stanza(session, chat, el, "").await {
                        Ok(res) => return Ok(res),
                        Err(CoreError::EncryptionBlocked(_)) if policy != "always" => {
                            return Ok((el.clone(), String::new()));
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(CoreError::PqNoPeerDevices(_)) if policy != "always" => {
                    return Ok((el.clone(), String::new()));
                }
                Err(CoreError::EncryptionBlocked(_)) if policy != "always" => {
                    return Ok((el.clone(), String::new()));
                }
                Err(e) => return Err(e),
            }
        }

        let force = if chat.row.encryption == "omemo2" {
            "omemo2"
        } else if matches!(chat.row.encryption.as_str(), "omemo" | "omemo-legacy") {
            "omemo-legacy"
        } else if preferred == "omemo-legacy" {
            "prefer-legacy"
        } else {
            ""
        };
        match core.omemo.encrypt_stanza(session, chat, el, force).await {
            Ok(res) => Ok(res),
            Err(CoreError::EncryptionBlocked(_)) if policy != "always" => {
                Ok((el.clone(), String::new()))
            }
            Err(e) => Err(e),
        }
    }

    pub async fn decrypt(
        &self,
        session: &AccountSession,
        el: &Element,
        inc: &mut IncomingMessage,
    ) {
        let Some(core) = self.core() else {
            return;
        };
        if inc.pm.pq.is_some() {
            core.pq.decrypt_incoming(session, el, inc).await;
        } else if inc.pm.openpgp.is_some() {
            core.pgp.decrypt_incoming(session, el, inc).await;
        } else if inc.pm.omemo2.is_some() || inc.pm.omemo.is_some() {
            core.omemo.decrypt_incoming(session, el, inc).await;
        }
    }

    pub async fn diagnostics_report(
        &self,
        account_id: i64,
        own_jid: &str,
        session: Option<&AccountSession>,
    ) -> String {
        let Some(core) = self.core() else {
            return String::new();
        };
        let mut lines = vec![
            "=== Ward Encryption Diagnostics ===".to_string(),
            format!("Account: {own_jid}"),
            format!(
                "Status:  {}",
                if session.is_some_and(AccountSession::online) {
                    "online"
                } else {
                    "offline"
                }
            ),
            String::new(),
            "[Ward PQ (PQXDH + SPQR)]".to_string(),
        ];

        match core.pq.diagnostics(account_id, own_jid, session).await {
            Ok(d) => {
                lines.push(format!("  Available:         {}", if d.available { "yes" } else { "no" }));
                lines.push(format!("  Ready:             {}", if d.ready { "yes" } else { "no" }));
                lines.push(format!(
                    "  Device ID:         {}",
                    d.device_id
                        .map(|i| i.to_string())
                        .unwrap_or_else(|| "none".into())
                ));
                if !d.fingerprint.is_empty() {
                    let head: String = d.fingerprint.chars().take(16).collect();
                    let tail: String = d
                        .fingerprint
                        .chars()
                        .rev()
                        .take(8)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    lines.push(format!("  Fingerprint:       {head}...{tail}"));
                }
                lines.push(format!("  Remaining OPKs:    {}", d.opk_count));
                lines.push(format!("  Remaining PQOPKs:  {}", d.pqopk_count));
                lines.push(format!("  Active sessions:   {}", d.session_count));
                lines.push(format!(
                    "  Last SPK rotation: {}",
                    format_age(d.last_spk_rotation_age_s)
                ));
                if d.pep_checked {
                    lines.push(format!(
                        "  PEP listed:        {} ({} device(s))",
                        if d.pep_listed { "YES" } else { "NO" },
                        d.pep_device_count
                    ));
                    lines.push(format!(
                        "  PEP bundle:        {}",
                        if d.pep_bundle_present { "YES" } else { "NO" }
                    ));
                    if !d.pep_error.is_empty() {
                        lines.push(format!("  PEP error:         {}", d.pep_error));
                    }
                }
            }
            Err(e) => lines.push(format!("  Error:  {e}")),
        }

        lines.push(String::new());
        lines.push("[OMEMO (XEP-0384)]".to_string());
        match core.omemo.diagnostics(account_id, own_jid, session).await {
            Ok(d) => {
                if let Some(inner) = d.inner {
                    lines.push(format!(
                        "  OMEMO 2 Device ID: {}",
                        inner
                            .omemo2_device_id
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "none".into())
                    ));
                    lines.push(format!(
                        "  Legacy Device ID:  {}",
                        inner
                            .legacy_device_id
                            .map(|v| v.to_string())
                            .unwrap_or_else(|| "none".into())
                    ));
                    lines.push(format!(
                        "  Active sessions:   {} (OMEMO 2: {}, Legacy: {})",
                        inner.total_session_count,
                        inner.omemo2_session_count,
                        inner.legacy_session_count
                    ));
                    lines.push(format!(
                        "  Prekeys remaining: OMEMO 2: {}, Legacy: {}",
                        inner.omemo2_prekey_count, inner.legacy_prekey_count
                    ));
                }
                if d.pep_checked {
                    lines.push(format!(
                        "  PEP listed:        OMEMO2={} Legacy={}",
                        d.pep_listed_omemo2, d.pep_listed_legacy
                    ));
                    lines.push(format!(
                        "  PEP bundles:       OMEMO2={} Legacy={}",
                        d.pep_bundle2_present, d.pep_bundle1_present
                    ));
                }
            }
            Err(e) => lines.push(format!("  Error:  {e}")),
        }

        let errs = self.recent_errors(Some(account_id));
        lines.push(String::new());
        lines.push(format!("[Recent Encryption Errors ({})]", errs.len()));
        if errs.is_empty() {
            lines.push("  none".to_string());
        } else {
            for e in errs {
                lines.push(format!("  [{}] {}: {}", e.protocol, e.context, e.detail));
            }
        }
        lines.join("\n")
    }
}
