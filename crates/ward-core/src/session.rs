//! Per-account XMPP session lifecycle, exponential-backoff reconnect, XEP-0198 SM
//! resumption, certificate pinning prompts, XML console buffer, and stanza dispatch
//! (mirrors `ward/core/session.py`).

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, RwLock, Weak};
use std::time::Duration;

use tokio::sync::{Notify, oneshot};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use ward_storage::SecretMode;
use ward_xmpp::disco::DiscoInfo;
use ward_xmpp::stanzas::NS_STANZAS;
use ward_xmpp::{
    CertInfo, CertPinDecision, ConnectConfig, Element, Jid, NS_CLIENT, PinPromptCallback,
    SmState, StreamEvent, XmppClient, XmppError,
};

use crate::Core;
use crate::models::{AccountState, CoreEvent};
use crate::util;
use crate::{CoreError, Result};

pub const XML_HISTORY_BYTES: usize = 1_000_000;

#[derive(Debug, Clone)]
pub struct XmlLogEntry {
    pub timestamp: f64,
    pub incoming: bool,
    pub stanza: String,
}

#[derive(Default)]
struct XmlRingBuffer {
    entries: VecDeque<XmlLogEntry>,
    total_bytes: usize,
}

impl XmlRingBuffer {
    fn push(&mut self, incoming: bool, masked: String) {
        let len = masked.len();
        self.entries.push_back(XmlLogEntry {
            timestamp: util::now_secs(),
            incoming,
            stanza: masked,
        });
        self.total_bytes += len;
        while self.total_bytes > XML_HISTORY_BYTES
            && let Some(front) = self.entries.pop_front()
        {
            self.total_bytes -= front.stanza.len();
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.total_bytes = 0;
    }
}

fn mask_secrets(xml: &str) -> String {
    let mut out = xml.to_string();
    for tag in ["password", "auth", "response"] {
        let open = format!("<{tag}");
        let close = format!("</{tag}>");
        let mut cursor = 0usize;
        while let Some(rel) = out[cursor..].find(&open) {
            let start = cursor + rel;
            let after_name = start + open.len();
            let boundary_ok = out
                .as_bytes()
                .get(after_name)
                .is_some_and(|b| matches!(b, b'>' | b' ' | b'\t' | b'\r' | b'\n' | b'/'));
            if !boundary_ok {
                cursor = after_name;
                continue;
            }
            let Some(gt_rel) = out[after_name..].find('>') else {
                break;
            };
            let gt = after_name + gt_rel;
            if gt > 0 && out.as_bytes()[gt - 1] == b'/' {
                cursor = gt + 1;
                continue;
            }
            let content_start = gt + 1;
            let Some(end_rel) = out[content_start..].find(&close) else {
                break;
            };
            out.replace_range(content_start..content_start + end_rel, "***");
            cursor = content_start + 3 + close.len();
        }
    }
    out
}

pub struct AccountSession {
    pub account_id: i64,
    core: Weak<Core>,
    client: RwLock<Option<XmppClient>>,
    password: RwLock<Option<String>>,
    wanted: AtomicBool,
    bound_jid: RwLock<String>,
    server_features: RwLock<BTreeSet<String>>,
    server_info: RwLock<Option<DiscoInfo>>,
    account_features: RwLock<BTreeSet<String>>,
    services: RwLock<BTreeMap<String, DiscoInfo>>,
    sm_state: RwLock<Option<SmState>>,
    cert_responder: Mutex<Option<(CertInfo, oneshot::Sender<CertPinDecision>)>>,
    last_cert_info: RwLock<Option<CertInfo>>,
    attempt: AtomicU32,
    retry_notify: Notify,
    online_notify: Notify,
    runner: Mutex<Option<JoinHandle<()>>>,
    xml_history: Mutex<XmlRingBuffer>,
    pub console_active: AtomicBool,
    inactive: AtomicBool,
}

impl AccountSession {
    pub fn new(account_id: i64, core: Weak<Core>) -> Arc<Self> {
        Arc::new(Self {
            account_id,
            core,
            client: RwLock::new(None),
            password: RwLock::new(None),
            wanted: AtomicBool::new(false),
            bound_jid: RwLock::new(String::new()),
            server_features: RwLock::new(BTreeSet::new()),
            server_info: RwLock::new(None),
            account_features: RwLock::new(BTreeSet::new()),
            services: RwLock::new(BTreeMap::new()),
            sm_state: RwLock::new(None),
            cert_responder: Mutex::new(None),
            last_cert_info: RwLock::new(None),
            attempt: AtomicU32::new(0),
            retry_notify: Notify::new(),
            online_notify: Notify::new(),
            runner: Mutex::new(None),
            xml_history: Mutex::new(XmlRingBuffer::default()),
            console_active: AtomicBool::new(false),
            inactive: AtomicBool::new(false),
        })
    }

    pub fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub fn jid(&self) -> String {
        self.core()
            .and_then(|c| c.accounts.get(self.account_id))
            .map(|a| a.row.jid)
            .unwrap_or_default()
    }

    pub fn domain(&self) -> String {
        util::domain_part(&self.jid())
    }

    pub fn bound_jid(&self) -> String {
        let b = self.bound_jid.read().unwrap().clone();
        if b.is_empty() { self.jid() } else { b }
    }

    pub fn online(&self) -> bool {
        self.client.read().unwrap().is_some()
            && self
                .core()
                .and_then(|c| c.accounts.get(self.account_id))
                .is_some_and(|a| a.state == AccountState::Online)
    }

    pub fn sm_enabled(&self) -> bool {
        self.sm_state
            .read()
            .unwrap()
            .as_ref()
            .is_some_and(|s| s.enabled)
    }

    pub fn server_features(&self) -> BTreeSet<String> {
        self.server_features.read().unwrap().clone()
    }

    pub fn account_features(&self) -> BTreeSet<String> {
        self.account_features.read().unwrap().clone()
    }

    pub fn server_info(&self) -> Option<DiscoInfo> {
        self.server_info.read().unwrap().clone()
    }

    pub fn services(&self) -> BTreeMap<String, DiscoInfo> {
        self.services.read().unwrap().clone()
    }

    pub fn set_disco_state(
        &self,
        server_info: DiscoInfo,
        account_features: BTreeSet<String>,
        services: BTreeMap<String, DiscoInfo>,
    ) {
        // Preserve stream-level features (e.g. `urn:xmpp:features:rosterver`) negotiated
        // before disco#info ran, merging disco features on top.
        self.server_features
            .write()
            .unwrap()
            .extend(server_info.features.iter().cloned());
        *self.server_info.write().unwrap() = Some(server_info);
        *self.account_features.write().unwrap() = account_features;
        *self.services.write().unwrap() = services;
    }

    pub fn need_client(&self) -> Result<XmppClient> {
        self.client
            .read()
            .unwrap()
            .clone()
            .ok_or_else(|| CoreError::NotConnected(self.jid()))
    }

    pub fn set_state(&self, state: AccountState, step: &str, error: &str, kind: &str) {
        let Some(core) = self.core() else {
            return;
        };
        core.accounts.update_runtime(self.account_id, |acc| {
            acc.state = state;
            acc.step = step.to_string();
            acc.error = error.to_string();
            acc.error_kind = kind.to_string();
        });
        core.emit(CoreEvent::AccountStateChanged {
            account_id: self.account_id,
            state,
            error: (!error.is_empty()).then(|| error.to_string()),
        });
    }

    pub fn set_password(&self, password: &str) {
        *self.password.write().unwrap() = Some(password.to_string());
    }

    /// Start connecting and keep reconnecting with exponential backoff until `stop()`.
    pub async fn start(self: &Arc<Self>, password: Option<&str>) -> Result<()> {
        if let Some(pw) = password {
            *self.password.write().unwrap() = Some(pw.to_string());
        }
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core shut down".into()));
        };
        let Some(acc) = core.accounts.get(self.account_id) else {
            return Err(CoreError::AccountNotFound(self.account_id));
        };

        if self.wanted.load(Ordering::SeqCst)
            && matches!(acc.state, AccountState::Connecting | AccountState::Online)
        {
            return Ok(());
        }

        let has_pw = self
            .password
            .read()
            .unwrap()
            .as_deref()
            .is_some_and(|p| !p.is_empty());
        if !has_pw {
            let mode = SecretMode::from_str_lossy(&acc.option_str("store_password"));
            match core.secrets.lookup_or_fallback(&acc.row.jid, mode, "password").await {
                Ok(Some(p)) if !p.is_empty() => {
                    *self.password.write().unwrap() = Some(p);
                }
                Ok(_) => {
                    self.set_state(
                        AccountState::Error,
                        "",
                        "Enter the password to connect",
                        "password-needed",
                    );
                    return Ok(());
                }
                Err(e) => {
                    self.set_state(
                        AccountState::Error,
                        "",
                        &format!("The keyring is not available: {e}"),
                        "keyring",
                    );
                    return Ok(());
                }
            }
        }

        self.wanted.store(true, Ordering::SeqCst);
        self.attempt.store(0, Ordering::SeqCst);

        let mut runner_guard = self.runner.lock().unwrap();
        if let Some(handle) = runner_guard.take() {
            handle.abort();
        }
        let sess = self.clone();
        let handle = if let Some(core) = self.core() {
            core.spawn_handle(async move {
                sess.connection_loop().await;
            })
        } else {
            Some(tokio::spawn(async move {
                sess.connection_loop().await;
            }))
        };
        *runner_guard = handle;
        Ok(())
    }

    pub async fn stop(&self, unavailable: bool) {
        self.wanted.store(false, Ordering::SeqCst);
        self.retry_notify.notify_waiters();

        if let Some(handle) = self.runner.lock().unwrap().take() {
            handle.abort();
        }

        if let Some((_info, tx)) = self.cert_responder.lock().unwrap().take() {
            let _ = tx.send(CertPinDecision::Reject);
        }

        let client_opt = self.client.write().unwrap().take();
        if let Some(client) = client_opt {
            if unavailable {
                let mut p = Element::new("presence", NS_CLIENT);
                p.set_attr("type", "unavailable");
                let _ = client.send_stanza(p).await;
            }
            let _ = client.disconnect().await;
        }

        if let Some(core) = self.core() {
            let enabled = core
                .accounts
                .get(self.account_id)
                .is_some_and(|a| a.row.enabled);
            self.set_state(
                if enabled {
                    AccountState::Offline
                } else {
                    AccountState::Disabled
                },
                "",
                "",
                "",
            );
            core.on_account_offline(self.account_id);
        }
    }

    pub fn retry_now(&self) {
        if self.wanted.load(Ordering::SeqCst) && !self.online() {
            self.attempt.store(0, Ordering::SeqCst);
            self.retry_notify.notify_waiters();
        }
    }

    fn next_backoff(&self) -> Duration {
        let cap_mins = self
            .core()
            .map(|c| c.settings.get_i64("advanced.reconnect_cap").max(1) as f64)
            .unwrap_or(5.0);
        let cap = cap_mins * 60.0;
        let att = self.attempt.fetch_add(1, Ordering::SeqCst).min(12);
        let base = cap.min(2.0f64.powi(att as i32));
        let mut rbytes = [0u8; 4];
        let _ = getrandom::fill(&mut rbytes);
        let frac = (u32::from_le_bytes(rbytes) as f64) / (u32::MAX as f64);
        let delay = (base * 0.5) + (base * 0.5) * frac;
        Duration::from_secs_f64(delay.max(1.0))
    }

    async fn connection_loop(self: Arc<Self>) {
        while self.wanted.load(Ordering::SeqCst) {
            let Some(core) = self.core() else {
                return;
            };
            let Some(acc) = core.accounts.get(self.account_id) else {
                return;
            };
            let password = self.password.read().unwrap().clone().unwrap_or_default();
            if password.is_empty() {
                self.set_state(
                    AccountState::Error,
                    "",
                    "Enter the password to connect",
                    "password-needed",
                );
                return;
            }

            let Ok(jid) = Jid::parse(&acc.row.jid) else {
                self.set_state(AccountState::Error, "", "Invalid JID", "auth");
                return;
            };

            self.set_state(AccountState::Connecting, "resolving", "", "");

            let mut cfg = ConnectConfig::new(jid, password);
            let res_opt = acc.option_str("resource");
            if !res_opt.is_empty() {
                cfg.resource = Some(res_opt);
            } else if !acc.row.resource.is_empty() {
                cfg.resource = Some(acc.row.resource.clone());
            }
            let host = acc.option_str("host");
            let port = acc.option_i64("port");
            if !host.is_empty() {
                cfg.host_override = Some((host, if port > 0 { port as u16 } else { 5222 }));
            }
            cfg.direct_tls = acc.option_str("tls") == "direct";
            cfg.allow_plain = acc.option_bool("allow_plain");

            let proxy_mode = acc.option_str("proxy");
            if proxy_mode == "tor" {
                cfg.proxy_url = Some("socks5h://127.0.0.1:9050".to_string());
            } else if proxy_mode == "custom" {
                let ph = acc.option_str("proxy_host");
                let pp = acc.option_i64("proxy_port");
                let pt = acc.option_str("proxy_type");
                if !ph.is_empty() && pp > 0 {
                    let scheme = if pt == "http" { "http" } else { "socks5h" };
                    cfg.proxy_url = Some(format!("{scheme}://{ph}:{pp}"));
                }
            }

            // Pre-populate pinned certificate for this domain if previously pinned
            if let Some(pins) = acc.row.options.get("pinned_certs").and_then(|v| v.as_array())
                && let Some(pin) = pins
                    .iter()
                    .filter_map(|p| p.get("sha256").and_then(|s| s.as_str()))
                    .next_back()
            {
                cfg.pinned_cert_sha256 = Some(pin.to_string());
            }

            cfg.sm_resume = self.sm_state.read().unwrap().clone();
            if cfg.sm_resume.is_some()
                && let Some((_, prev_res)) = self.bound_jid.read().unwrap().split_once('/')
                && !prev_res.is_empty()
            {
                cfg.resource = Some(prev_res.to_string());
            }

            let weak_self = Arc::downgrade(&self);
            cfg.pin_callback = Some(PinPromptCallback::new(move |info: CertInfo| {
                let weak_s = weak_self.clone();
                async move {
                    let Some(sess) = weak_s.upgrade() else {
                        return CertPinDecision::Reject;
                    };
                    let (tx, rx) = oneshot::channel();
                    *sess.last_cert_info.write().unwrap() = Some(info.clone());
                    *sess.cert_responder.lock().unwrap() = Some((info.clone(), tx));
                    sess.set_state(
                        AccountState::Error,
                        "",
                        &format!("The server's certificate is not trusted: {}", info.reason),
                        "certificate",
                    );
                    if let Some(c) = sess.core() {
                        c.emit(CoreEvent::CertProblem {
                            account_id: sess.account_id,
                            host: info.host.clone(),
                            sha256: info.sha256.clone(),
                            reason: info.reason.clone(),
                        });
                    }
                    match tokio::time::timeout(Duration::from_secs(300), rx).await {
                        Ok(Ok(decision)) => decision,
                        _ => {
                            sess.cert_responder.lock().unwrap().take();
                            CertPinDecision::Reject
                        }
                    }
                }
            }));

            match XmppClient::connect(cfg).await {
                Ok((client, mut event_rx)) => {
                    *self.client.write().unwrap() = Some(client.clone());
                    self.attempt.store(0, Ordering::SeqCst);

                    while let Some(ev) = event_rx.recv().await {
                        match ev {
                            StreamEvent::Connecting { step } => {
                                self.set_state(AccountState::Connecting, &step, "", "");
                            }
                            StreamEvent::Connected { bound_jid, resumed } => {
                                *self.bound_jid.write().unwrap() = bound_jid.full();
                                *self.server_features.write().unwrap() = client.server_features().await;
                                self.set_state(AccountState::Online, "syncing", "", "");
                                self.online_notify.notify_waiters();
                                if let Some(c) = self.core() {
                                    let c2 = c.clone();
                                    let s2 = self.clone();
                                    c.spawn(async move {
                                        c2.on_account_online(s2, resumed).await;
                                    });
                                }
                            }
                            StreamEvent::Message(el) => {
                                if let Some(c) = self.core() {
                                    c.messaging.enqueue(self.clone(), el);
                                }
                            }
                            StreamEvent::Presence(el) => {
                                if let Some(c) = self.core() {
                                    c.roster.on_presence(&self, &el).await;
                                }
                            }
                            StreamEvent::Iq(el) => {
                                if let Some(c) = self.core() {
                                    let s2 = self.clone();
                                    c.spawn(async move {
                                        s2.handle_incoming_iq(el).await;
                                    });
                                } else {
                                    self.handle_incoming_iq(el).await;
                                }
                            }
                            StreamEvent::Xml { incoming, xml } => {
                                self.record_xml_str(incoming, xml);
                            }
                            StreamEvent::StanzaAcked { id } => {
                                if let Some(c) = self.core() {
                                    let c2 = c.clone();
                                    let aid = self.account_id;
                                    c.spawn(async move {
                                        c2.messaging.on_acked(aid, &id).await;
                                    });
                                }
                            }
                            StreamEvent::CertificateProblem { host, sha256, reason, .. } => {
                                if let Some(c) = self.core() {
                                    c.emit(CoreEvent::CertProblem {
                                        account_id: self.account_id,
                                        host,
                                        sha256,
                                        reason,
                                    });
                                }
                            }
                            StreamEvent::Disconnected { reason } => {
                                debug!("account {} disconnected: {reason}", self.account_id);
                                *self.sm_state.write().unwrap() = Some(client.sm_snapshot().await);
                                *self.client.write().unwrap() = None;
                                if let Some(c) = self.core() {
                                    c.on_account_offline(self.account_id);
                                }
                                if !self.wanted.load(Ordering::SeqCst) {
                                    self.set_state(AccountState::Offline, "", "", "");
                                } else {
                                    self.set_state(AccountState::Error, "waiting", &reason, "network");
                                }
                                break;
                            }
                        }
                    }

                    // Ensure client cleared if channel closed
                    *self.client.write().unwrap() = None;
                }
                Err(XmppError::Auth(msg)) => {
                    warn!("account {} auth failed: {msg}", self.account_id);
                    self.wanted.store(false, Ordering::SeqCst);
                    self.set_state(AccountState::Error, "", &msg, "auth");
                    return;
                }
                Err(XmppError::Tls(msg)) => {
                    warn!("account {} TLS failed: {msg}", self.account_id);
                    self.wanted.store(false, Ordering::SeqCst);
                    self.set_state(AccountState::Error, "", &msg, "certificate");
                    return;
                }
                Err(e) => {
                    let msg = e.to_string();
                    info!("account {} connect failed: {msg}", self.account_id);
                    self.set_state(AccountState::Error, "waiting", &msg, "network");
                }
            }

            if !self.wanted.load(Ordering::SeqCst) {
                break;
            }
            let delay = self.next_backoff();
            debug!("account {} retrying in {:?}", self.account_id, delay);
            tokio::select! {
                _ = tokio::time::sleep(delay) => {}
                _ = self.retry_notify.notified() => {}
            }
        }
    }

    async fn handle_incoming_iq(&self, iq: Element) {
        let iq_type = iq.attr("type").unwrap_or("");
        if iq_type != "set" && iq_type != "get" {
            return;
        }
        let Some(core) = self.core() else {
            return;
        };

        if iq_type == "get" {
            if let Some(q) = iq.child("query", ward_xmpp::NS_DISCO_INFO) {
                let node = q.attr("node").unwrap_or("");
                let expected = format!("https://ward.chat#{}", core.disco.caps_ver());
                if node.is_empty() || node == expected {
                    let info = core.disco.our_info(node);
                    self.reply_iq_result(&iq, Some(ward_xmpp::disco::build_info_response(&info)));
                } else {
                    self.reply_iq_error(&iq, "item-not-found");
                }
                return;
            }
            if iq.child("ping", ward_xmpp::NS_PING).is_some() {
                self.reply_iq_result(&iq, None);
                return;
            }
            if iq.child("query", ward_xmpp::disco::NS_VERSION).is_some() {
                let mut q = Element::new("query", ward_xmpp::disco::NS_VERSION);
                q.add_child(
                    Element::new("name", ward_xmpp::disco::NS_VERSION).with_text(crate::APP_NAME),
                );
                q.add_child(
                    Element::new("version", ward_xmpp::disco::NS_VERSION)
                        .with_text(env!("CARGO_PKG_VERSION")),
                );
                q.add_child(
                    Element::new("os", ward_xmpp::disco::NS_VERSION)
                        .with_text(std::env::consts::OS),
                );
                self.reply_iq_result(&iq, Some(q));
                return;
            }
        }

        if iq_type == "set" {
            if iq.child("query", ward_xmpp::NS_ROSTER).is_some() {
                core.roster.on_roster_push(self, &iq).await;
                return;
            }
            if iq.child("block", ward_xmpp::NS_BLOCKING).is_some()
                || iq.child("unblock", ward_xmpp::NS_BLOCKING).is_some()
            {
                core.roster.on_block_push(self, &iq).await;
                return;
            }
            if let Some(jingle_el) = iq.child("jingle", ward_calls::NS_JINGLE) {
                core.calls.on_jingle_iq(self, &iq, jingle_el).await;
                return;
            }
        }

        // Default IQ error reply for unhandled get/set
        self.reply_iq_error(&iq, "service-unavailable");
    }

    pub fn reply_iq_result(&self, iq: &Element, payload: Option<Element>) {
        let mut reply = Element::new("iq", NS_CLIENT).with_attr("type", "result");
        if let Some(id) = iq.attr("id") {
            reply.set_attr("id", id);
        }
        if let Some(from) = iq.attr("from") {
            reply.set_attr("to", from);
        }
        if let Some(p) = payload {
            reply.add_child(p);
        }
        let _ = self.send_stanza(reply);
    }

    pub fn reply_iq_error(&self, iq: &Element, condition: &str) {
        let mut reply = Element::new("iq", NS_CLIENT).with_attr("type", "error");
        if let Some(id) = iq.attr("id") {
            reply.set_attr("id", id);
        }
        if let Some(from) = iq.attr("from") {
            reply.set_attr("to", from);
        }
        let mut err = Element::new("error", NS_CLIENT).with_attr("type", "cancel");
        err.add_child(Element::new(condition, NS_STANZAS));
        reply.add_child(err);
        let _ = self.send_stanza(reply);
    }

    async fn persist_pinned_cert(&self, info: &CertInfo) -> Result<()> {
        let Some(core) = self.core() else {
            return Ok(());
        };
        let Some(acc) = core.accounts.get(self.account_id) else {
            return Ok(());
        };
        let mut pins = acc
            .row
            .options
            .get("pinned_certs")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        pins.retain(|p| {
            p.get("sha256")
                .and_then(|s| s.as_str())
                .is_none_or(|s| !s.eq_ignore_ascii_case(&info.sha256))
        });
        pins.push(serde_json::json!({
            "sha256": info.sha256,
            "domain": info.domain,
            "subject": info.subject,
            "pinned_at": util::timestamp_secs(),
        }));
        core.accounts
            .set_option(
                self.account_id,
                "pinned_certs",
                serde_json::Value::Array(pins),
            )
            .await
    }

    /// Resolve a pending certificate prompt (`accept`: true/false, `pin`: persist to `pinned_certs`).
    pub async fn resolve_cert_problem(&self, accept: bool, pin: bool) -> Result<()> {
        let pending = self.cert_responder.lock().unwrap().take();
        if let Some((info, tx)) = pending {
            if accept && pin {
                let _ = self.persist_pinned_cert(&info).await;
            }
            let _ = tx.send(if accept {
                CertPinDecision::Accept
            } else {
                CertPinDecision::Reject
            });
            return Ok(());
        }

        // If the connection attempt already timed out / errored, pinning + retrying still works
        let cert_info = self.last_cert_info.read().unwrap().clone();
        if accept && pin
            && let Some(info) = cert_info
        {
            self.persist_pinned_cert(&info).await?;
            if let Some(core) = self.core()
                && let Some(sess) = core.sessions.get(self.account_id)
            {
                sess.start(None).await?;
            }
        }
        Ok(())
    }

    pub fn send_stanza(&self, elem: Element) -> Result<()> {
        let client = self.need_client()?;
        client.try_send_stanza(elem)?;
        Ok(())
    }

    pub async fn send_stanza_async(&self, elem: Element) -> Result<()> {
        let client = self.need_client()?;
        client.send_stanza(elem).await?;
        Ok(())
    }

    pub async fn iq(
        &self,
        iq_type: &str,
        to: Option<&str>,
        payload: Element,
        timeout: Duration,
    ) -> Result<Element> {
        let client = self.need_client()?;
        let res = client.iq(iq_type, to, payload, timeout).await?;
        Ok(res)
    }

    pub fn new_message(&self, to: &str, msg_type: &str, msg_id: Option<&str>) -> Element {
        ward_xmpp::stanzas::new_message(to, msg_type, msg_id)
    }

    pub fn send_presence(
        &self,
        show: &str,
        status: &str,
        to: Option<&str>,
        ptype: Option<&str>,
        extra: &[Element],
    ) -> Result<()> {
        let mut p = Element::new("presence", NS_CLIENT);
        if let Some(t) = to.filter(|s| !s.is_empty()) {
            p.set_attr("to", t);
        }
        if let Some(pt) = ptype.filter(|s| !s.is_empty()) {
            p.set_attr("type", pt);
        } else if matches!(show, "away" | "dnd" | "xa" | "chat") {
            p.add_child(Element::new("show", NS_CLIENT).with_text(show));
        }
        if !status.is_empty() {
            p.add_child(Element::new("status", NS_CLIENT).with_text(status));
        }
        if ptype.is_none()
            && let Some(core) = self.core()
            && let Some(acc) = core.accounts.get(self.account_id)
        {
            let prio = acc.option_i64("priority");
            p.add_child(Element::new("priority", NS_CLIENT).with_text(prio.to_string()));
        }
        for ext in extra {
            p.add_child(ext.clone());
        }
        self.send_stanza(p)
    }

    pub async fn set_inactive(&self, inactive: bool) {
        self.inactive.store(inactive, Ordering::SeqCst);
        if let Ok(client) = self.need_client() {
            let _ = client.set_csi(inactive).await;
        }
    }

    pub async fn wait_online(&self, timeout: Duration) -> Result<()> {
        if self.online() {
            return Ok(());
        }
        tokio::time::timeout(timeout, self.online_notify.notified())
            .await
            .map_err(|_| CoreError::Other("timed out waiting for account to come online".into()))?;
        Ok(())
    }

    fn record_xml_str(&self, incoming: bool, xml: String) {
        let devtools = self
            .core()
            .is_some_and(|c| c.settings.get_bool("advanced.devtools"));
        if !devtools && !self.console_active.load(Ordering::SeqCst) {
            return;
        }
        let masked = mask_secrets(&xml);
        self.xml_history.lock().unwrap().push(incoming, masked.clone());
        if let Some(c) = self.core() {
            c.emit(CoreEvent::XmlStanza {
                account_id: self.account_id,
                incoming,
                stanza: masked,
            });
        }
    }

    pub fn xml_history(&self) -> Vec<XmlLogEntry> {
        self.xml_history
            .lock()
            .unwrap()
            .entries
            .iter()
            .cloned()
            .collect()
    }

    pub fn clear_xml_history(&self) {
        self.xml_history.lock().unwrap().clear();
    }
}

pub struct SessionManager {
    core: Weak<Core>,
    sessions: RwLock<HashMap<i64, Arc<AccountSession>>>,
}

impl SessionManager {
    pub fn new(core: Weak<Core>) -> Self {
        Self {
            core,
            sessions: RwLock::new(HashMap::new()),
        }
    }

    pub fn get(&self, account_id: i64) -> Option<Arc<AccountSession>> {
        self.sessions.read().unwrap().get(&account_id).cloned()
    }

    pub fn session_for(&self, account_id: i64) -> Arc<AccountSession> {
        let mut map = self.sessions.write().unwrap();
        if let Some(existing) = map.get(&account_id) {
            return existing.clone();
        }
        let s = AccountSession::new(account_id, self.core.clone());
        map.insert(account_id, s.clone());
        s
    }

    pub fn list(&self) -> Vec<Arc<AccountSession>> {
        self.sessions.read().unwrap().values().cloned().collect()
    }

    pub async fn remove(&self, account_id: i64) {
        let sess = self.sessions.write().unwrap().remove(&account_id);
        if let Some(s) = sess {
            s.stop(true).await;
        }
    }

    pub fn retry_all(&self) {
        for s in self.list() {
            s.retry_now();
        }
    }

    pub async fn stop_all(&self) {
        let list: Vec<Arc<AccountSession>> = self.sessions.write().unwrap().drain().map(|(_, s)| s).collect();
        for s in list {
            let _ = tokio::time::timeout(Duration::from_secs(4), s.stop(true)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::mask_secrets;

    #[test]
    fn mask_secrets_redacts_all_occurrences_and_preserves_similar_tags() {
        let xml = "<iq><auth mechanism='PLAIN'>secret1</auth><author>Alice</author><password>pw1</password><password>pw2</password><response xmlns='urn:ietf:params:xml:ns:xmpp-sasl'>tok</response></iq>";
        let masked = mask_secrets(xml);
        assert!(!masked.contains("secret1"));
        assert!(!masked.contains("pw1"));
        assert!(!masked.contains("pw2"));
        assert!(!masked.contains(">tok<"));
        assert!(masked.contains("<author>Alice</author>"));
    }
}
