//! Runtime bridge connecting Ward's incoming XMPP messages, invites,
//! pre-quantum warnings, and tool approvals to AI agent harnesses.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock as StdRwLock};
use std::time::Duration;

use serde_json::{Map, Value};
use tokio::sync::{broadcast, oneshot, Mutex};
use tokio::task::JoinHandle;
use tracing::{debug, error, info, warn};
use ward_core::util::bare_jid;
use ward_core::{AttachmentRow, ChatRuntime, Core, CoreEvent, MessageRow};
use ward_omemo::TrustLevel;
use ward_storage::util::write_bytes_atomic;
use ward_storage::WardPaths;

use crate::adapters::{
    build_prompt, chat_workdir, delete_session, derive_session_id, ensure_private_dir_0700,
    kill_process_tree, run_harness,
};
use crate::api::serialize_attachment;
use crate::cards::{self, Card, PROVIDERS};
use crate::commands::{is_admin_command, parse_command};
use crate::config::{resolve_model_alias, thinking_modes_for, BridgeConfig};
use crate::menu::render_help;
use crate::BridgeError;

fn warning_suffix(text: &str) -> String {
    if text.is_empty() {
        String::new()
    } else {
        format!("\n\n{text}")
    }
}

fn pre_quantum_label(proto: &str) -> &'static str {
    match proto {
        "omemo2" => "OMEMO 2",
        "omemo" => "OMEMO (0.3)",
        _ => "",
    }
}

#[derive(Debug)]
pub struct ChatState {
    pub harness: String,
    pub model: String,
    pub card: Option<Card>,
    pub provider: String,
    pub thinking: String,
    pub nonce: u32,
    pub is_admin: bool,
    pub pending_texts: Vec<String>,
    pub pending_atts: Vec<AttachmentRow>,
    pub pending_sender: String,
    pub pending_is_admin: bool,
    pub pending_thread_root_id: String,
    pub debounce_task: Option<JoinHandle<()>>,
    pub run_task: Option<JoinHandle<()>>,
    pub run_turn_id: u64,
    pub cancel_tx: Option<oneshot::Sender<()>>,
    pub active_pid: Arc<AtomicI32>,
    pub replied_via_mcp: bool,
    pub interrupted: bool,
}

impl ChatState {
    fn new(harness: String, model: String, card: Option<Card>, is_admin: bool) -> Self {
        Self {
            harness,
            model,
            card,
            provider: String::new(),
            thinking: String::new(),
            nonce: 0,
            is_admin,
            pending_texts: Vec::new(),
            pending_atts: Vec::new(),
            pending_sender: String::new(),
            pending_is_admin: is_admin,
            pending_thread_root_id: String::new(),
            debounce_task: None,
            run_task: None,
            run_turn_id: 0,
            cancel_tx: None,
            active_pid: Arc::new(AtomicI32::new(0)),
            replied_via_mcp: false,
            interrupted: false,
        }
    }

    pub fn is_running(&self) -> bool {
        self.run_task.as_ref().is_some_and(|t| !t.is_finished())
    }

    pub fn queued_count(&self) -> usize {
        self.pending_texts.len() + self.pending_atts.len()
    }
}

#[derive(Debug)]
pub struct PendingApproval {
    pub kind: String, // "contact" | "muc_invite" | "tool"
    pub target: String,
    pub account_id: i64,
    pub from_jid: String,
    pub password: String,
    pub tx: Option<oneshot::Sender<bool>>,
}

/// Routes incoming XMPP messages, invites, pre-quantum notices, and tool-clearance requests.
pub struct BridgeRunner {
    pub core: Arc<Core>,
    pub config: BridgeConfig,
    pub sock_path: PathBuf,
    pub state_path: Option<PathBuf>,
    states: StdRwLock<HashMap<i64, Arc<Mutex<ChatState>>>>,
    pending_approvals: Mutex<Vec<PendingApproval>>,
    notified_keys: StdMutex<HashSet<(String, i64, String)>>,
    preq_notified: StdMutex<HashSet<(i64, String)>>,
    event_task: StdMutex<Option<JoinHandle<()>>>,
}

impl BridgeRunner {
    /// Construct a `BridgeRunner`, restore persisted per-chat states, and subscribe to `Core`.
    pub fn start(
        core: Arc<Core>,
        config: BridgeConfig,
        sock_path: PathBuf,
        state_path: Option<PathBuf>,
    ) -> Arc<Self> {
        let resolved_state_path = match state_path {
            Some(p) => Some(p),
            None => {
                if sock_path
                    .parent()
                    .and_then(|p| p.file_name())
                    .is_some_and(|n| n == "state")
                {
                    sock_path.parent().map(|p| p.join("bridge_state.json"))
                } else {
                    None
                }
            }
        };

        let runner = Arc::new(Self {
            core: core.clone(),
            config,
            sock_path,
            state_path: resolved_state_path,
            states: StdRwLock::new(HashMap::new()),
            pending_approvals: Mutex::new(Vec::new()),
            notified_keys: StdMutex::new(HashSet::new()),
            preq_notified: StdMutex::new(HashSet::new()),
            event_task: StdMutex::new(None),
        });

        runner.load_states();

        let rx = core.subscribe();
        let weak = Arc::downgrade(&runner);
        let handle = tokio::spawn(async move {
            Self::event_loop(weak, rx).await;
        });
        *runner.event_task.lock().unwrap() = Some(handle);
        runner
    }

    async fn event_loop(
        weak: std::sync::Weak<Self>,
        mut rx: broadcast::Receiver<CoreEvent>,
    ) {
        loop {
            match rx.recv().await {
                Ok(ev) => {
                    let Some(runner) = weak.upgrade() else {
                        break;
                    };
                    match ev {
                        CoreEvent::MessageReceived(row) => {
                            runner.on_message_received(row);
                        }
                        CoreEvent::RequestsChanged => {
                            let r = runner.clone();
                            tokio::spawn(async move {
                                r.check_requests().await;
                            });
                        }
                        CoreEvent::MucInvite {
                            account_id,
                            room,
                            from,
                            password,
                            ..
                        } => {
                            runner.on_muc_invite(account_id, &room, &from, &password);
                        }
                        CoreEvent::PreQuantumWarning {
                            chat_id,
                            jid,
                            protocol,
                        } => {
                            runner.on_pre_quantum_chat(chat_id, &jid, &protocol);
                        }
                        _ => {}
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    warn!("BridgeRunner event receiver lagged by {n} events");
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        }
    }

    pub async fn close(&self) {
        if let Some(h) = self.event_task.lock().unwrap().take() {
            h.abort();
        }
        {
            let mut guard = self.pending_approvals.lock().await;
            for mut p in guard.drain(..) {
                if let Some(tx) = p.tx.take() {
                    let _ = tx.send(false);
                }
            }
        }
        let chat_states: Vec<Arc<Mutex<ChatState>>> =
            self.states.read().unwrap().values().cloned().collect();
        for st_arc in chat_states {
            let mut st = st_arc.lock().await;
            Self::stop_turn_locked(&mut st, false);
        }
    }

    pub async fn mark_mcp_reply(&self, chat_id: i64) {
        let st_opt = self.states.read().unwrap().get(&chat_id).cloned();
        if let Some(st_arc) = st_opt {
            let mut st = st_arc.lock().await;
            st.replied_via_mcp = true;
        }
    }

    pub async fn pending_room_invites(&self) -> Vec<Value> {
        let guard = self.pending_approvals.lock().await;
        guard
            .iter()
            .filter(|p| p.kind == "muc_invite")
            .map(|p| {
                serde_json::json!({
                    "account_id": p.account_id,
                    "room": p.target,
                    "from": p.from_jid,
                })
            })
            .collect()
    }

    pub async fn chat_status_snapshot(&self, chat_id: i64) -> Option<(bool, usize, bool, String)> {
        let st_arc = self.states.read().unwrap().get(&chat_id).cloned()?;
        let st = st_arc.lock().await;
        Some((
            st.is_running(),
            st.queued_count(),
            st.interrupted,
            st.harness.clone(),
        ))
    }

    fn cards_root(&self) -> PathBuf {
        if !self.config.cards_dir.trim().is_empty() {
            crate::adapters::expand_user_path(&self.config.cards_dir)
        } else {
            WardPaths::resolve(None).config_dir.join("models")
        }
    }

    fn default_card(&self, is_admin: bool) -> Option<Card> {
        let role = if is_admin { "admin" } else { "guest" };
        cards::default_card(&self.cards_root(), role, PROVIDERS)
    }

    fn apply_card(st: &ChatState) -> String {
        let Some(ref card) = st.card else {
            return String::new();
        };
        if st.harness != "opencode" {
            return String::new();
        }
        match cards::write_opencode_config(card, None) {
            Ok(_) => String::new(),
            Err(exc) => {
                warn!("could not apply card {}: {}", card.id, exc);
                format!("I couldn't apply the card's settings to opencode: {exc}")
            }
        }
    }

    fn load_states(&self) {
        let Some(ref path) = self.state_path else {
            return;
        };
        if !path.is_file() {
            return;
        }
        let Ok(raw_str) = std::fs::read_to_string(path) else {
            return;
        };
        let Ok(raw_val) = serde_json::from_str::<Value>(&raw_str) else {
            return;
        };
        let Some(raw_obj) = raw_val.as_object() else {
            return;
        };
        let root = self.cards_root();
        let mut map = self.states.write().unwrap();

        for (k, entry) in raw_obj {
            let Ok(cid) = k.parse::<i64>() else {
                continue;
            };
            let Some(obj) = entry.as_object() else {
                continue;
            };
            let mut harness = obj
                .get("harness")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(&self.config.default_harness)
                .to_string();
            if !self.config.harnesses.contains_key(&harness) {
                harness = self.config.default_harness.clone();
            }
            let is_admin = obj
                .get("is_admin")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            let role = if is_admin { "admin" } else { "guest" };
            let card_id = obj.get("card_id").and_then(|v| v.as_str()).unwrap_or("");
            let card = if !card_id.is_empty() {
                cards::find_card(&cards::cards_for_role(&root, role, PROVIDERS), card_id)
            } else {
                None
            };
            let model = obj
                .get("model")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| card.as_ref().map(|c| c.model.clone()).unwrap_or_default());
            let provider = obj
                .get("provider")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let thinking = obj
                .get("thinking")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let nonce = obj
                .get("nonce")
                .and_then(|v| v.as_u64())
                .unwrap_or(0) as u32;

            let mut st = ChatState::new(harness, model, card, is_admin);
            st.provider = provider;
            st.thinking = thinking;
            st.nonce = nonce;
            Self::apply_card(&st);
            map.insert(cid, Arc::new(Mutex::new(st)));
        }
    }

    async fn save_states(&self) {
        let Some(ref path) = self.state_path else {
            return;
        };
        let entries: Vec<(i64, Arc<Mutex<ChatState>>)> = self
            .states
            .read()
            .unwrap()
            .iter()
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        let mut data = Map::new();
        for (cid, st_arc) in entries {
            let st = st_arc.lock().await;
            data.insert(
                cid.to_string(),
                serde_json::json!({
                    "harness": st.harness,
                    "model": st.model,
                    "card_id": st.card.as_ref().map(|c| c.id.as_str()).unwrap_or(""),
                    "provider": st.provider,
                    "thinking": st.thinking,
                    "nonce": st.nonce,
                    "is_admin": st.is_admin,
                }),
            );
        }
        match serde_json::to_vec_pretty(&Value::Object(data)) {
            Ok(bytes) => {
                if let Err(e) = write_bytes_atomic(path, &bytes, 0o600) {
                    warn!("could not save {}: {}", path.display(), e);
                }
            }
            Err(e) => warn!("could not serialize {}: {}", path.display(), e),
        }
    }

    fn get_or_init_state(&self, chat_id: i64, is_admin: bool) -> Arc<Mutex<ChatState>> {
        if let Some(existing) = self.states.read().unwrap().get(&chat_id).cloned() {
            return existing;
        }
        let card = self.default_card(is_admin);
        let harness = if is_admin {
            self.config.default_harness.clone()
        } else {
            self.config.guest_harness.clone()
        };
        let model = card.as_ref().map(|c| c.model.clone()).unwrap_or_else(|| {
            if is_admin {
                self.config.default_model.clone()
            } else {
                self.config.guest_model.clone()
            }
        });
        let st = ChatState::new(harness, model, card, is_admin);
        Self::apply_card(&st);
        let arc = Arc::new(Mutex::new(st));
        let mut guard = self.states.write().unwrap();
        guard.entry(chat_id).or_insert_with(|| arc.clone()).clone()
    }

    fn is_matrix_account(&self, account_id: i64) -> bool {
        self.core
            .accounts
            .get(account_id)
            .is_some_and(|a| a.row.protocol == ward_core::Protocol::Matrix)
    }

    pub fn select_account_for_admin(&self, admin_jid: &str) -> Option<ward_core::AccountRuntime> {
        let accs = self.core.accounts.list();
        if accs.is_empty() {
            return None;
        }
        let want_proto = if admin_jid.trim().starts_with('@') {
            ward_core::Protocol::Matrix
        } else {
            ward_core::Protocol::Xmpp
        };
        let is_online = |id: i64| -> bool {
            self.core
                .backends
                .get(id)
                .map(|b| b.online())
                .unwrap_or_else(|| self.core.sessions.get(id).is_some_and(|s| s.online()))
        };
        accs.iter()
            .find(|a| a.row.protocol == want_proto && is_online(a.row.id))
            .or_else(|| {
                accs.iter()
                    .find(|a| a.row.protocol == want_proto && a.row.enabled)
            })
            .or_else(|| accs.iter().find(|a| a.row.protocol == want_proto))
            .or_else(|| accs.first())
            .cloned()
    }

    async fn notify_admin(&self, text: &str) {
        let admin_jid = self.config.assigned_admin();
        if admin_jid.is_empty() {
            return;
        }
        let Some(acc) = self.select_account_for_admin(&admin_jid) else {
            return;
        };
        let chat = if acc.row.protocol == ward_core::Protocol::Matrix {
            let mut found = self
                .core
                .chats
                .find(acc.row.id, &admin_jid, "chat")
                .or_else(|| self.core.chats.find(acc.row.id, &admin_jid, "groupchat"));
            if found.is_none()
                && let Ok(Some(ad)) = self
                    .core
                    .db
                    .with_db(|db| db.get_matrix_account_data(acc.row.id, "", "m.direct"))
                && let Ok(map) = serde_json::from_str::<Value>(&ad.content_json)
                && let Some(rooms) = map.get(&admin_jid).and_then(|v| v.as_array())
            {
                for rid in rooms.iter().filter_map(|v| v.as_str()) {
                    if let Some(c) = self
                        .core
                        .chats
                        .find(acc.row.id, rid, "groupchat")
                        .or_else(|| self.core.chats.find(acc.row.id, rid, "chat"))
                    {
                        found = Some(c);
                        break;
                    }
                }
            }
            if let Some(c) = found {
                c
            } else if let Some(mx) = self.core.backends.get_matrix(acc.row.id)
                && mx.online()
                && let Ok(client) = mx.require_client()
            {
                let own_uid = mx.own_user_id().unwrap_or_else(|| acc.row.jid.clone());
                match ward_matrix::rooms::create_dm(&client.http, &own_uid, &admin_jid, true).await
                {
                    Ok(room_id) => match mx.hydrate_room(&room_id).await {
                        Ok(c) => c,
                        Err(_) => return,
                    },
                    Err(_) => return,
                }
            } else {
                match self
                    .core
                    .chats
                    .get_or_create(acc.row.id, &admin_jid, "chat", "", true, false)
                    .await
                {
                    Ok(c) => c,
                    Err(_) => return,
                }
            }
        } else {
            match self.core.chats.find(acc.row.id, &admin_jid, "chat") {
                Some(c) => c,
                None => match self
                    .core
                    .chats
                    .get_or_create(acc.row.id, &admin_jid, "chat", "", true, false)
                    .await
                {
                    Ok(c) => c,
                    Err(_) => return,
                },
            }
        };
        let _ = self.core.messaging.send_text(&chat, text, None, false).await;
    }

    // ------------------------------------------------------------------ incoming invites / requests / PQ warnings

    fn on_pre_quantum_chat(self: &Arc<Self>, chat_id: Option<i64>, jid: &str, proto: &str) {
        let label = pre_quantum_label(proto);
        if label.is_empty() {
            return;
        }
        let bare = bare_jid(jid);
        let acc_id = chat_id
            .and_then(|cid| self.core.chats.get(cid))
            .map(|c| c.row.account_id)
            .unwrap_or(0);
        {
            let mut guard = self.preq_notified.lock().unwrap();
            if guard.contains(&(acc_id, bare.clone())) || guard.contains(&(0, bare.clone())) {
                return;
            }
            guard.insert((acc_id, bare.clone()));
            guard.insert((0, bare.clone()));
        }
        let runner = self.clone();
        let msg = format!(
            "Pre-quantum encryption warning: newly initiated chat with {bare} is using {label} \
             (pre-quantum encryption instead of PQ)."
        );
        tokio::spawn(async move {
            runner.notify_admin(&msg).await;
        });
    }

    pub async fn check_requests(&self) {
        for req in self.core.requests.list() {
            if req.kind == "muc_invite" {
                continue;
            }
            let key = ("contact".to_string(), req.account_id, req.jid.clone());
            {
                let mut guard = self.notified_keys.lock().unwrap();
                if !guard.insert(key) {
                    continue;
                }
            }
            if self.config.auto_accept_owners && self.config.is_admin(&req.jid) {
                let _ = self.core.accept_request(req.account_id, &req.jid).await;
                continue;
            }
            self.pending_approvals.lock().await.push(PendingApproval {
                kind: "contact".to_string(),
                target: req.jid.clone(),
                account_id: req.account_id,
                from_jid: String::new(),
                password: String::new(),
                tx: None,
            });
            let label = pre_quantum_label(&req.encryption);
            if !label.is_empty() {
                let bare = bare_jid(&req.jid);
                {
                    let mut guard = self.preq_notified.lock().unwrap();
                    guard.insert((req.account_id, bare.clone()));
                    guard.insert((0, bare));
                }
                self.notify_admin(&format!(
                    "Pending contact request from {} (Warning: using pre-quantum {} encryption instead of PQ). \
                     Reply `approve` or `deny`.",
                    req.jid, label
                ))
                .await;
            } else {
                self.notify_admin(&format!(
                    "Pending contact request from {}. Reply `approve` or `deny`.",
                    req.jid
                ))
                .await;
            }
        }
    }

    fn on_muc_invite(self: &Arc<Self>, account_id: i64, room: &str, from: &str, password: &str) {
        let room_bare = bare_jid(room);
        let sender_bare = bare_jid(from);
        if room_bare.is_empty() {
            return;
        }
        let key = ("muc_invite".to_string(), account_id, room_bare.clone());
        {
            let mut guard = self.notified_keys.lock().unwrap();
            if !guard.insert(key) {
                return;
            }
        }
        if self.config.auto_accept_owners && self.config.is_admin(&sender_bare) {
            let core = self.core.clone();
            let pw = password.to_string();
            let is_matrix = core
                .accounts
                .get(account_id)
                .is_some_and(|a| a.row.protocol == ward_core::Protocol::Matrix);
            tokio::spawn(async move {
                if is_matrix {
                    if let Some(mx) = core.backends.get_matrix(account_id) {
                        let _ = mx.accept_room_invite(&room_bare).await;
                    }
                } else if let Some(sess) = core.sessions.get(account_id) {
                    let _ = core.muc.join(&sess, &room_bare, "", &pw, true).await;
                }
            });
            return;
        }
        let runner = self.clone();
        let pw = password.to_string();
        tokio::spawn(async move {
            runner.pending_approvals.lock().await.push(PendingApproval {
                kind: "muc_invite".to_string(),
                target: room_bare.clone(),
                account_id,
                from_jid: sender_bare.clone(),
                password: pw,
                tx: None,
            });
            let who = if sender_bare.is_empty() {
                "unknown"
            } else {
                &sender_bare
            };
            runner
                .notify_admin(&format!(
                    "Pending room invite to {room_bare} from {who}. Reply `approve` or `deny`."
                ))
                .await;
        });
    }

    pub async fn request_tool_clearance(
        &self,
        requester_jid: &str,
        tool_name: &str,
        timeout: Duration,
    ) -> bool {
        if self.config.is_admin(requester_jid) {
            return true;
        }
        if self.config.assigned_admin().is_empty() {
            return false;
        }
        let (tx, rx) = oneshot::channel();
        {
            let mut guard = self.pending_approvals.lock().await;
            guard.push(PendingApproval {
                kind: "tool".to_string(),
                target: tool_name.to_string(),
                account_id: 0,
                from_jid: requester_jid.to_string(),
                password: String::new(),
                tx: Some(tx),
            });
        }
        let bare = bare_jid(requester_jid);
        let who = if bare.is_empty() { "guest" } else { &bare };
        self.notify_admin(&format!(
            "Guest {who} is requesting clearance to use tool `{tool_name}`. Reply `approve` or `deny`."
        ))
        .await;

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(approved)) => approved,
            _ => {
                let mut guard = self.pending_approvals.lock().await;
                if let Some(idx) = guard
                    .iter()
                    .rposition(|p| p.kind == "tool" && p.target == tool_name && p.from_jid == requester_jid)
                {
                    guard.remove(idx);
                }
                false
            }
        }
    }

    pub async fn resolve_pending_approval(&self, approve: bool, target: &str) -> String {
        let mut item = {
            let mut guard = self.pending_approvals.lock().await;
            if guard.is_empty() {
                return "No pending requests or tool clearances.".to_string();
            }
            let idx = if !target.trim().is_empty() {
                let want = target.trim().to_ascii_lowercase();
                let Some(pos) = guard
                    .iter()
                    .rposition(|p| p.target.to_ascii_lowercase() == want)
                else {
                    return format!("No pending request matching `{target}`.");
                };
                pos
            } else {
                guard.len() - 1
            };
            guard.remove(idx)
        };

        if item.kind == "tool" {
            if let Some(tx) = item.tx.take() {
                let _ = tx.send(approve);
            }
            let verb = if approve { "Approved" } else { "Denied" };
            return format!("{verb} tool `{}`.", item.target);
        }
        if item.kind == "muc_invite" {
            let is_matrix = self.is_matrix_account(item.account_id);
            if is_matrix {
                if approve {
                    let Some(mx) = self
                        .core
                        .backends
                        .get_matrix(item.account_id)
                        .filter(|m| m.online())
                    else {
                        return format!("Account session offline for `{}`.", item.target);
                    };
                    let _ = mx.accept_room_invite(&item.target).await;
                    return format!("Joined room `{}`.", item.target);
                }
                if let Some(mx) = self.core.backends.get_matrix(item.account_id)
                    && mx.online()
                {
                    let _ = mx.decline_room_invite(&item.target).await;
                }
                let _ = self.core.requests.remove(item.account_id, &item.target).await;
                return format!("Denied room invite to `{}`.", item.target);
            }
            if approve {
                let Some(sess) = self.core.sessions.get(item.account_id) else {
                    return format!("Account session offline for `{}`.", item.target);
                };
                let _ = self
                    .core
                    .muc
                    .join(&sess, &item.target, "", &item.password, true)
                    .await;
                let _ = self.core.requests.remove(item.account_id, &item.target).await;
                return format!("Joined room `{}`.", item.target);
            }
            let _ = self.core.requests.remove(item.account_id, &item.target).await;
            return format!("Denied room invite to `{}`.", item.target);
        }

        if self.core.accounts.get(item.account_id).is_none() {
            return format!("Account not found for `{}`.", item.target);
        }
        if approve {
            let _ = self.core.accept_request(item.account_id, &item.target).await;
            format!("Accepted contact `{}`.", item.target)
        } else {
            let _ = self
                .core
                .decline_request(item.account_id, &item.target, false)
                .await;
            format!("Denied contact `{}`.", item.target)
        }
    }

    // ------------------------------------------------------------------ incoming messages

    pub fn message_mentions_bot(&self, chat: &ChatRuntime, body: &str) -> bool {
        let lower = body.to_ascii_lowercase();
        let mut needles: Vec<String> = Vec::new();
        if !chat.our_nick.trim().is_empty() {
            needles.push(chat.our_nick.trim().to_ascii_lowercase());
        }
        if let Some(acc) = self.core.accounts.get(chat.row.account_id) {
            if acc.row.protocol == ward_core::Protocol::Matrix {
                if !acc.row.jid.trim().is_empty() {
                    let uid = acc.row.jid.trim().to_ascii_lowercase();
                    if let Some(local) = uid.strip_prefix('@').and_then(|s| s.split(':').next())
                        && !local.is_empty()
                    {
                        needles.push(local.to_string());
                    }
                    needles.push(uid);
                }
                if !acc.nickname.trim().is_empty() {
                    needles.push(acc.nickname.trim().to_ascii_lowercase());
                }
            } else if !acc.nickname.trim().is_empty() {
                needles.push(acc.nickname.trim().to_ascii_lowercase());
            }
        }
        if needles.is_empty() {
            return true;
        }
        needles.iter().any(|n| lower.contains(n))
    }

    fn on_message_received(self: &Arc<Self>, row: MessageRow) {
        if row.direction != 0 || row.kind == "status" {
            return;
        }
        let Some(chat) = self.core.chats.get(row.chat_id) else {
            return;
        };
        let sender = if !row.sender_jid.is_empty() {
            row.sender_jid.clone()
        } else {
            chat.row.jid.clone()
        };
        let is_admin = self.config.is_admin(&sender);
        if !is_admin && !self.config.allow_guests {
            return;
        }
        if chat.row.chat_type == "groupchat"
            && self.config.room_respond == "mention"
            && !self.message_mentions_bot(&chat, &row.body)
        {
            return;
        }
        let runner = self.clone();
        tokio::spawn(async move {
            runner.handle_inbound(chat, row, sender, Some(is_admin)).await;
        });
    }

    pub async fn handle_inbound(
        self: &Arc<Self>,
        chat: ChatRuntime,
        msg: MessageRow,
        sender: String,
        is_admin_opt: Option<bool>,
    ) {
        let is_admin = is_admin_opt.unwrap_or_else(|| self.config.is_admin(&sender));
        let bare_allowed = chat.row.chat_type != "groupchat";
        if let Some((cmd, arg)) = parse_command(&msg.body, bare_allowed) {
            if is_admin_command(&cmd) && !is_admin {
                let _ = self
                    .core
                    .messaging
                    .send_text(&chat, "Permission denied: admin only.", None, false)
                    .await;
                return;
            }
            self.run_command(&chat, &cmd, &arg, is_admin).await;
            return;
        }

        // Wait briefly for in-flight attachment auto-downloads before queueing.
        let mut atts = self.load_message_attachments(msg.id).await;
        for _ in 0..30 {
            if atts.is_empty() || atts.iter().all(|a| a.state == "done" || a.state == "failed") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            atts = self.load_message_attachments(msg.id).await;
        }

        let st_arc = self.get_or_init_state(chat.row.id, is_admin);
        let should_schedule = {
            let mut st = st_arc.lock().await;
            if !msg.body.is_empty() {
                st.pending_texts.push(msg.body);
            }
            for att in atts {
                st.pending_atts.push(att);
            }
            st.pending_sender = sender.clone();
            st.pending_is_admin = is_admin;
            if !msg.thread_root_id.is_empty() {
                st.pending_thread_root_id = msg.thread_root_id.clone();
            }
            !st.is_running()
        };

        if should_schedule {
            self.schedule_flush(chat, sender, st_arc, is_admin, None).await;
        }
    }

    async fn load_message_attachments(&self, msg_id: i64) -> Vec<AttachmentRow> {
        self.core
            .db
            .run(move |db| db.load_attachments_for_messages(&[msg_id]))
            .await
            .ok()
            .and_then(|mut m| m.remove(&msg_id))
            .unwrap_or_default()
    }

    fn schedule_flush<'a>(
        self: &'a Arc<Self>,
        chat: ChatRuntime,
        sender: String,
        st_arc: Arc<Mutex<ChatState>>,
        is_admin: bool,
        delay_ms_override: Option<u64>,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + 'a>> {
        Box::pin(async move {
            let wait_ms = delay_ms_override.unwrap_or(self.config.debounce_ms);
            let runner = self.clone();
            let st_clone = st_arc.clone();

            let mut st = st_arc.lock().await;
            if let Some(h) = st.debounce_task.take() {
                h.abort();
            }
            let handle = tokio::spawn(async move {
                if wait_ms > 0 {
                    tokio::time::sleep(Duration::from_millis(wait_ms)).await;
                }
                let (already_running, eff_sender, eff_admin) = {
                    let guard = st_clone.lock().await;
                    let s = if guard.pending_sender.is_empty() {
                        sender
                    } else {
                        guard.pending_sender.clone()
                    };
                    (guard.is_running(), s, guard.pending_is_admin || is_admin)
                };
                if already_running {
                    return;
                }
                runner.dispatch_turn(chat, eff_sender, st_clone, eff_admin).await;
            });
            st.debounce_task = Some(handle);
        })
    }

    fn stop_turn_locked(st: &mut ChatState, mark_interrupted: bool) -> bool {
        let mut stopped = false;
        let mut was_running = false;
        if let Some(h) = st.debounce_task.take()
            && !h.is_finished()
        {
            h.abort();
            stopped = true;
        }
        if !st.pending_texts.is_empty() || !st.pending_atts.is_empty() {
            st.pending_texts.clear();
            st.pending_atts.clear();
            stopped = true;
        }
        if let Some(tx) = st.cancel_tx.take() {
            let _ = tx.send(());
            stopped = true;
            was_running = true;
        }
        if st.run_task.as_ref().is_some_and(|h| !h.is_finished()) {
            stopped = true;
            was_running = true;
        }
        let pid = st.active_pid.load(Ordering::SeqCst);
        if pid > 0 {
            kill_process_tree(pid, libc::SIGTERM);
            stopped = true;
            was_running = true;
        }
        if was_running && mark_interrupted {
            st.interrupted = true;
        }
        stopped
    }

    pub async fn stop_turn(&self, chat_id: i64, mark_interrupted: bool) -> bool {
        let Some(st_arc) = self.states.read().unwrap().get(&chat_id).cloned() else {
            return false;
        };
        let mut st = st_arc.lock().await;
        Self::stop_turn_locked(&mut st, mark_interrupted)
    }

    fn current_line(st: &ChatState) -> String {
        let model = if st.model.is_empty() {
            "the harness default".to_string()
        } else {
            format!("`{}`", st.model)
        };
        if let Some(ref card) = st.card {
            format!("card **{}** (`{}`) on {}", card.name, card.id, model)
        } else {
            format!("model {model}")
        }
    }

    fn model_label(st: &ChatState) -> String {
        if let Some(ref card) = st.card {
            format!("Card: `{}` | Model: `{}`", card.id, st.model)
        } else {
            let m = if st.model.is_empty() {
                "default"
            } else {
                &st.model
            };
            format!("Model: `{m}`")
        }
    }

    fn model_reply(&self, st: &mut ChatState, arg: &str, is_admin: bool) -> String {
        let role = if is_admin { "admin" } else { "guest" };
        let root = self.cards_root();
        let arg = arg.trim();
        if arg.is_empty() {
            return format!(
                "This chat uses {}. Pick a card with `model <card-id>`.",
                Self::current_line(st)
            );
        }
        if matches!(arg.to_ascii_lowercase().as_str(), "default" | "reset" | "off") {
            let card = cards::default_card(&root, role, PROVIDERS);
            if let Some(card) = card {
                st.model = card.model.clone();
                st.card = Some(card.clone());
                let warn = Self::apply_card(st);
                return format!(
                    "Reset to the default card **{}** (`{}`).{}",
                    card.name,
                    card.id,
                    warning_suffix(&warn)
                );
            }
            st.card = None;
            st.model = if is_admin {
                self.config.default_model.clone()
            } else {
                self.config.guest_model.clone()
            };
            let m_desc = if st.model.is_empty() {
                "the harness default".to_string()
            } else {
                format!("`{}`", st.model)
            };
            return format!(
                "No default card in `{}` or `{}`, so this chat now uses {}.",
                root.join(role).display(),
                root.display(),
                m_desc
            );
        }
        let avail_cards = cards::cards_for_role(&root, role, PROVIDERS);
        if let Some(found) = cards::find_card(&avail_cards, arg) {
            st.model = found.model.clone();
            st.card = Some(found.clone());
            let warn = Self::apply_card(st);
            return format!(
                "Model switched to card **{}** (`{}`) for this chat. Its persona applies on the next turn.{}",
                found.name,
                found.id,
                warning_suffix(&warn)
            );
        }
        if is_admin {
            let model = resolve_model_alias(&self.config, arg);
            if model != arg || arg.contains('/') {
                st.card = None;
                st.model = model.clone();
                if let Some((prov, _)) = model.split_once('/') {
                    st.provider = prov.to_ascii_lowercase();
                }
                return format!(
                    "Switched model to `{model}`. No card is active, so no persona applies."
                );
            }
            if !st.provider.is_empty() {
                st.card = None;
                st.model = format!("{}/{arg}", st.provider);
                return format!(
                    "Switched model to `{}`. No card is active, so no persona applies.",
                    st.model
                );
            }
        }
        format!("No card or allowed model matches `{arg}`. Send `help` to list the cards.")
    }

    fn available_providers(&self, is_admin: bool) -> Vec<String> {
        let mut provs: BTreeSet<String> = ["opencode", "openrouter", "venice", "ollama"]
            .into_iter()
            .map(ToOwned::to_owned)
            .collect();
        let role = if is_admin { "admin" } else { "guest" };
        for card in cards::cards_for_role(&self.cards_root(), role, PROVIDERS) {
            if let Some((p, _)) = card.model.split_once('/') {
                let p = p.trim().to_ascii_lowercase();
                if !p.is_empty() {
                    provs.insert(p);
                }
            }
        }
        for m in std::iter::once(&self.config.default_model)
            .chain(std::iter::once(&self.config.guest_model))
            .chain(self.config.aliases.values())
        {
            if let Some((p, _)) = m.split_once('/') {
                let p = p.trim().to_ascii_lowercase();
                if !p.is_empty() {
                    provs.insert(p);
                }
            }
        }
        let cfg_path = cards::opencode_config_path();
        if cfg_path.is_file()
            && let Ok(raw) = std::fs::read_to_string(&cfg_path)
            && let Ok(val) = serde_json::from_str::<Value>(&raw)
            && let Some(obj) = val.get("providers").and_then(|v| v.as_object())
        {
            for k in obj.keys() {
                let p = k.trim().to_ascii_lowercase();
                if !p.is_empty() {
                    provs.insert(p);
                }
            }
        }
        provs.into_iter().collect()
    }

    fn active_provider(st: &ChatState) -> String {
        if !st.provider.is_empty() {
            return st.provider.clone();
        }
        if let Some((p, _)) = st.model.split_once('/') {
            let p = p.trim().to_ascii_lowercase();
            if !p.is_empty() {
                return p;
            }
        }
        "default".to_string()
    }

    fn provider_reply(&self, st: &mut ChatState, arg: &str, is_admin: bool) -> String {
        let provs = self.available_providers(is_admin);
        let avail = provs
            .iter()
            .map(|p| format!("`{p}`"))
            .collect::<Vec<_>>()
            .join(", ");
        let sub = arg.trim().to_ascii_lowercase();
        if sub.is_empty() || sub == "list" {
            return format!(
                "Active provider: `{}`\nAvailable providers: {}",
                Self::active_provider(st),
                avail
            );
        }
        if matches!(sub.as_str(), "default" | "reset" | "off") {
            st.provider.clear();
            if let Some(card) = self.default_card(is_admin) {
                st.model = card.model.clone();
                st.card = Some(card.clone());
                let warn = Self::apply_card(st);
                return format!(
                    "Reset provider to default (`{}`, card **{}**).{}",
                    Self::active_provider(st),
                    card.name,
                    warning_suffix(&warn)
                );
            }
            st.card = None;
            st.model = if is_admin {
                self.config.default_model.clone()
            } else {
                self.config.guest_model.clone()
            };
            return format!("Reset provider to default (`{}`).", Self::active_provider(st));
        }

        st.provider = sub.clone();
        let prefix = format!("{sub}/");
        if st.model.to_ascii_lowercase().starts_with(&prefix) {
            return format!("Active provider set to `{sub}` (keeping `{}`).", st.model);
        }
        let role = if is_admin { "admin" } else { "guest" };
        let root = self.cards_root();
        if let Some(dcard) = cards::default_card(&root, role, PROVIDERS)
            && dcard.model.to_ascii_lowercase().starts_with(&prefix)
        {
            st.model = dcard.model.clone();
            st.card = Some(dcard.clone());
            let warn = Self::apply_card(st);
            return format!(
                "Switched provider to `{sub}` (card **{}**, `{}`).{}",
                dcard.name,
                st.model,
                warning_suffix(&warn)
            );
        }
        let base_default = if is_admin {
            &self.config.default_model
        } else {
            &self.config.guest_model
        };
        if !base_default.is_empty() && base_default.to_ascii_lowercase().starts_with(&prefix) {
            st.card = None;
            st.model = base_default.clone();
            return format!("Switched provider to `{sub}` (`{}`).", st.model);
        }
        for card in cards::cards_for_role(&root, role, PROVIDERS) {
            if card.model.to_ascii_lowercase().starts_with(&prefix) {
                st.model = card.model.clone();
                st.card = Some(card.clone());
                let warn = Self::apply_card(st);
                return format!(
                    "Switched provider to `{sub}` (card **{}**, `{}`).{}",
                    card.name,
                    st.model,
                    warning_suffix(&warn)
                );
            }
        }
        st.card = None;
        st.model.clear();
        format!("Switched provider to `{sub}`. Pick a model with `model <name>`.")
    }

    async fn pending_line(&self) -> String {
        let guard = self.pending_approvals.lock().await;
        if guard.is_empty() {
            return "Nothing is waiting for a decision.".to_string();
        }
        let mut lines = vec!["Waiting for a decision:".to_string()];
        for p in guard.iter() {
            if p.kind == "tool" {
                let bare = bare_jid(&p.from_jid);
                let who = if bare.is_empty() { "a guest" } else { &bare };
                lines.push(format!("- tool `{}` for {who}", p.target));
            } else if p.kind == "muc_invite" {
                let who = if p.from_jid.is_empty() {
                    "unknown"
                } else {
                    &p.from_jid
                };
                lines.push(format!("- room `{}` from {who}", p.target));
            } else {
                lines.push(format!("- contact `{}`", p.target));
            }
        }
        lines.push("Reply `approve [target]` or `deny [target]`.".to_string());
        lines.join("\n")
    }

    pub async fn run_command(
        &self,
        chat: &ChatRuntime,
        cmd: &str,
        arg: &str,
        is_admin: bool,
    ) -> String {
        let st_arc = self.get_or_init_state(chat.row.id, is_admin);
        let reply = match cmd {
            "help" => {
                let root = self.cards_root();
                let role = if is_admin { "admin" } else { "guest" };
                let current = {
                    let st = st_arc.lock().await;
                    Self::current_line(&st)
                };
                let mut harnesses: Vec<String> =
                    self.config.harnesses.keys().cloned().collect();
                harnesses.sort();
                render_help(
                    is_admin,
                    &current,
                    &cards::cards_for_role(&root, role, PROVIDERS),
                    cards::default_card(&root, role, PROVIDERS).as_ref(),
                    &root.join(role).to_string_lossy(),
                    &harnesses,
                )
            }
            "harness" => {
                let mut sorted: Vec<String> = self.config.harnesses.keys().cloned().collect();
                sorted.sort();
                let avail = sorted
                    .iter()
                    .map(|h| format!("`{h}`"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let trimmed = arg.trim();
                if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("list") {
                    let st = st_arc.lock().await;
                    format!("Active harness: `{}`\nAvailable harnesses: {avail}", st.harness)
                } else if !self.config.harnesses.contains_key(trimmed) {
                    format!("Unknown harness `{trimmed}`. Available: {avail}")
                } else {
                    {
                        let mut st = st_arc.lock().await;
                        st.harness = trimmed.to_string();
                    }
                    self.save_states().await;
                    format!("Switched harness to `{trimmed}`.")
                }
            }
            "provider" => {
                let r = {
                    let mut st = st_arc.lock().await;
                    self.provider_reply(&mut st, arg, is_admin)
                };
                self.save_states().await;
                r
            }
            "model" => {
                let r = {
                    let mut st = st_arc.lock().await;
                    self.model_reply(&mut st, arg, is_admin)
                };
                self.save_states().await;
                r
            }
            "thinking" => {
                let mut save = false;
                let r = {
                    let mut st = st_arc.lock().await;
                    let cfg = self.config.harnesses.get(&st.harness);
                    let kind = cfg
                        .map(|c| {
                            if c.kind.is_empty() {
                                st.harness.as_str()
                            } else {
                                c.kind.as_str()
                            }
                        })
                        .unwrap_or(st.harness.as_str());
                    let modes = thinking_modes_for(kind, &st.model);
                    let trimmed = arg.trim();
                    if trimmed.is_empty() {
                        format!(
                            "Thinking: `{}` | Available for `{}`: {}",
                            if st.thinking.is_empty() {
                                "default"
                            } else {
                                &st.thinking
                            },
                            if st.model.is_empty() {
                                &st.harness
                            } else {
                                &st.model
                            },
                            modes.join(", ")
                        )
                    } else if matches!(trimmed.to_ascii_lowercase().as_str(), "default" | "reset") {
                        st.thinking.clear();
                        save = true;
                        "Reset thinking to default.".to_string()
                    } else {
                        let low = trimmed.to_ascii_lowercase();
                        let mode = if low == "off" { "none" } else { low.as_str() };
                        if !modes.iter().any(|m| m == mode) {
                            format!(
                                "Unsupported thinking mode `{trimmed}`. Available: {}",
                                modes.join(", ")
                            )
                        } else {
                            st.thinking = mode.to_string();
                            save = true;
                            format!("Set thinking to `{mode}`.")
                        }
                    }
                };
                if save {
                    self.save_states().await;
                }
                r
            }
            "invite" => {
                let parts: Vec<&str> = arg.split_whitespace().collect();
                if parts.is_empty() || !parts[0].contains('@') {
                    "Usage: !invite <jid> [room]".to_string()
                } else {
                    let target_jid = parts[0];
                    let room = if parts.len() > 1 {
                        parts[1].to_string()
                    } else if chat.is_group() {
                        chat.row.jid.clone()
                    } else {
                        String::new()
                    };
                    let is_matrix = self.is_matrix_account(chat.row.account_id);
                    if !room.is_empty() {
                        let rchat_opt = if is_matrix {
                            self.core
                                .chats
                                .find_matrix_room(chat.row.account_id, &room)
                        } else {
                            self.core
                                .chats
                                .find(chat.row.account_id, &room, "groupchat")
                                .or_else(|| self.core.chats.find(chat.row.account_id, &room, "chat"))
                        };
                        let Some(rchat) = rchat_opt
                        else {
                            return self
                                .send_command_reply(chat, format!("Room `{room}` not found."))
                                .await;
                        };
                        if is_matrix {
                            let Some(mx) = self
                                .core
                                .backends
                                .get_matrix(chat.row.account_id)
                                .filter(|m| m.online())
                            else {
                                return self
                                    .send_command_reply(
                                        chat,
                                        format!(
                                            "Cannot invite `{target_jid}`: Matrix account is offline."
                                        ),
                                    )
                                    .await;
                            };
                            if let Err(e) = mx.invite_user(&rchat.row.jid, target_jid).await {
                                format!("Failed to invite `{target_jid}`: {e}")
                            } else {
                                format!("Invited `{target_jid}` to `{room}`.")
                            }
                        } else {
                            let Some(sess) = self.core.sessions.get(chat.row.account_id) else {
                                return self
                                    .send_command_reply(
                                        chat,
                                        format!("Cannot invite `{target_jid}`: account is offline."),
                                    )
                                    .await;
                            };
                            if !sess.online() {
                                return self
                                    .send_command_reply(
                                        chat,
                                        format!("Cannot invite `{target_jid}`: account is offline."),
                                    )
                                    .await;
                            }
                            if let Err(e) = self
                                .core
                                .muc
                                .invite(&sess, &rchat.row.jid, target_jid, "", false)
                                .await
                            {
                                format!("Failed to invite `{target_jid}`: {e}")
                            } else {
                                format!("Invited `{target_jid}` to `{room}`.")
                            }
                        }
                    } else if is_matrix {
                        let Some(mx) = self
                            .core
                            .backends
                            .get_matrix(chat.row.account_id)
                            .filter(|m| m.online())
                        else {
                            return self
                                .send_command_reply(
                                    chat,
                                    format!(
                                        "Cannot invite `{target_jid}`: Matrix account is offline."
                                    ),
                                )
                                .await;
                        };
                        let Ok(client) = mx.require_client() else {
                            return self
                                .send_command_reply(
                                    chat,
                                    format!(
                                        "Cannot invite `{target_jid}`: Matrix client unavailable."
                                    ),
                                )
                                .await;
                        };
                        let own_uid = mx.own_user_id().unwrap_or_else(|| {
                            self.core
                                .accounts
                                .get(chat.row.account_id)
                                .map(|a| a.row.jid)
                                .unwrap_or_default()
                        });
                        match ward_matrix::rooms::create_dm(
                            &client.http,
                            &own_uid,
                            target_jid,
                            true,
                        )
                        .await
                        {
                            Ok(room_id) => {
                                let _ = mx.hydrate_room(&room_id).await;
                                format!("Created Matrix DM `{room_id}` with `{target_jid}`.")
                            }
                            Err(e) => format!("Failed to create Matrix DM with `{target_jid}`: {e}"),
                        }
                    } else {
                        let Some(sess) = self.core.sessions.get(chat.row.account_id) else {
                            return self
                                .send_command_reply(
                                    chat,
                                    format!("Cannot invite `{target_jid}`: account is offline."),
                                )
                                .await;
                        };
                        if !sess.online() {
                            format!("Cannot invite `{target_jid}`: account is offline.")
                        } else {
                            let _ = self
                                .core
                                .roster
                                .add_contact(&sess, target_jid, "", &[], true, "")
                                .await;
                            let _ = self
                                .core
                                .chats
                                .get_or_create(chat.row.account_id, target_jid, "chat", "", true, false)
                                .await;
                            format!("Sent contact invite to `{target_jid}`.")
                        }
                    }
                }
            }
            "join" => {
                let room = arg.split_whitespace().next().unwrap_or("");
                let is_matrix_room = room.starts_with('!') || room.starts_with('#');
                if is_matrix_room || self.is_matrix_account(chat.row.account_id) {
                    if !is_matrix_room {
                        "Usage: `join <!room:server | #alias:server>`".to_string()
                    } else if let Some(mx) = self
                        .core
                        .backends
                        .get_matrix(chat.row.account_id)
                        .filter(|m| m.online())
                    {
                        match mx.join_room_with_via(room, &[]).await {
                            Ok((rid, _)) => format!("Joined `{rid}`."),
                            Err(e) => format!("Failed to join `{room}`: {e}"),
                        }
                    } else {
                        format!("Cannot join `{room}`: Matrix account is offline.")
                    }
                } else if !room.contains('@') {
                    "Usage: `join <room@conference.host>`".to_string()
                } else if let Some(sess) = self.core.sessions.get(chat.row.account_id)
                    && sess.online()
                {
                    match self.core.muc.join(&sess, room, "", "", true).await {
                        Ok(_) => format!("Joining `{room}`."),
                        Err(e) => format!("Failed to join `{room}`: {e}"),
                    }
                } else {
                    format!("Cannot join `{room}`: account is offline.")
                }
            }
            "pending" => self.pending_line().await,
            "accept" | "deny" => self.resolve_pending_approval(cmd == "accept", arg).await,
            "keys" => self.handle_keys_command(chat, arg).await,
            "new" | "clear" => {
                let (harness_name, nonce_now) = {
                    let mut st = st_arc.lock().await;
                    Self::stop_turn_locked(&mut st, false);
                    st.interrupted = false;
                    (st.harness.clone(), st.nonce)
                };
                let cfg = self.config.harnesses.get(&harness_name).cloned();
                let kind = cfg
                    .as_ref()
                    .map(|c| {
                        if c.kind.is_empty() {
                            c.name.as_str()
                        } else {
                            c.kind.as_str()
                        }
                    })
                    .unwrap_or(harness_name.as_str());

                let reply_str = if let Some(ref c) = cfg
                    && kind == "opencode"
                {
                    let acc_jid = self
                        .core
                        .accounts
                        .get(chat.row.account_id)
                        .map(|a| a.row.jid)
                        .unwrap_or_default();
                    let sid = derive_session_id(
                        &acc_jid,
                        &chat.row.jid,
                        &harness_name,
                        &self.config.session_version,
                        nonce_now,
                    );
                    let workdir = chat_workdir(
                        &self.config.workdir,
                        &acc_jid,
                        &chat.row.jid,
                        &c.workspace,
                    );
                    let res =
                        delete_session(c, &sid, &workdir.to_string_lossy()).await;
                    let msg_low = format!("{} {}", res.stderr, res.stdout).to_ascii_lowercase();
                    let mut st = st_arc.lock().await;
                    if res.returncode == 0 || msg_low.contains("not found") {
                        st.nonce = 0;
                        if cmd == "clear" {
                            "Cleared this chat. Deleted the OpenCode session; next message starts fresh.".to_string()
                        } else {
                            "Deleted the OpenCode session; next message starts fresh.".to_string()
                        }
                    } else {
                        st.nonce += 1;
                        let prefix = if cmd == "clear" { "Cleared this chat. " } else { "" };
                        format!("{prefix}Started a fresh session for `{harness_name}`.")
                    }
                } else {
                    let mut st = st_arc.lock().await;
                    st.nonce += 1;
                    let prefix = if cmd == "clear" { "Cleared this chat. " } else { "" };
                    format!("{prefix}Started a fresh session for `{harness_name}`.")
                };
                self.save_states().await;
                reply_str
            }
            "stop" => {
                let (stopped, harness) = {
                    let mut st = st_arc.lock().await;
                    let s = Self::stop_turn_locked(&mut st, true);
                    (s, st.harness.clone())
                };
                if stopped {
                    format!("Stopped the running `{harness}` turn.")
                } else {
                    "Nothing is running right now.".to_string()
                }
            }
            "status" => {
                let st = st_arc.lock().await;
                let running = st.is_running();
                let queued = st.queued_count();
                let q_part = if queued > 0 {
                    format!(" | Queued: {queued}")
                } else {
                    String::new()
                };
                let is_matrix = self.is_matrix_account(chat.row.account_id);
                if is_matrix {
                    let mut encrypted = chat.row.encryption == "matrix_e2ee"
                        || chat.encryption_state == "matrix_e2ee";
                    if !encrypted
                        && let Some(mx) = self.core.backends.get_matrix(chat.row.account_id)
                    {
                        encrypted = mx.is_room_encrypted(chat).await;
                    }
                    let enc_state = if !chat.encryption_state.is_empty() {
                        chat.encryption_state.as_str()
                    } else if encrypted {
                        "matrix_e2ee"
                    } else {
                        "unencrypted"
                    };
                    format!(
                        "Harness: `{}` | {} | Thinking: `{}` | Running: {}{} | Megolm: {} ({})",
                        st.harness,
                        Self::model_label(&st),
                        if st.thinking.is_empty() {
                            "default"
                        } else {
                            &st.thinking
                        },
                        if running { "yes" } else { "no" },
                        q_part,
                        if encrypted { "on" } else { "off" },
                        enc_state
                    )
                } else {
                    let pq = self.core.pq.available();
                    let omemo = self.core.omemo.available();
                    format!(
                        "Harness: `{}` | {} | Thinking: `{}` | Running: {}{} | PQ: {} | OMEMO: {}",
                        st.harness,
                        Self::model_label(&st),
                        if st.thinking.is_empty() {
                            "default"
                        } else {
                            &st.thinking
                        },
                        if running { "yes" } else { "no" },
                        q_part,
                        if pq { "on" } else { "off" },
                        if omemo { "on" } else { "off" }
                    )
                }
            }
            _ => return String::new(),
        };

        self.send_command_reply(chat, reply).await
    }

    async fn send_command_reply(&self, chat: &ChatRuntime, reply: String) -> String {
        let _ = self.core.messaging.send_text(chat, &reply, None, false).await;
        reply
    }

    pub async fn handle_keys_command(&self, chat: &ChatRuntime, arg: &str) -> String {
        let parts: Vec<&str> = arg.split_whitespace().collect();
        let mut sub = "status";
        let mut target = String::new();
        if !parts.is_empty() {
            let first = parts[0].to_ascii_lowercase();
            if matches!(first.as_str(), "status" | "refresh" | "reset") {
                sub = match first.as_str() {
                    "refresh" => "refresh",
                    "reset" => "reset",
                    _ => "status",
                };
                if parts.len() > 1 && parts[1].contains('@') {
                    target = if parts[1].starts_with('@') {
                        parts[1].trim().to_string()
                    } else {
                        bare_jid(parts[1])
                    };
                }
            } else if parts[0].contains('@') {
                target = if parts[0].starts_with('@') {
                    parts[0].trim().to_string()
                } else {
                    bare_jid(parts[0])
                };
            } else {
                return "Usage: `keys [refresh / reset] [jid]`".to_string();
            }
        }
        if target.is_empty() {
            let is_matrix = self.is_matrix_account(chat.row.account_id);
            if chat.row.chat_type == "chat" {
                target = bare_jid(&chat.row.jid);
            } else if is_matrix {
                target = chat.row.jid.clone();
            } else {
                return "Specify a JID in a room: `!keys refresh <jid>`".to_string();
            }
        }

        let Some(acc) = self.core.accounts.get(chat.row.account_id) else {
            return format!("Cannot manage keys for `{target}`: account not found.");
        };
        if acc.row.protocol == ward_core::Protocol::Matrix {
            return match self.core.backends.get_matrix(chat.row.account_id) {
                Some(mx) if mx.online() => {
                    if sub == "refresh" {
                        let mut user_ids = Vec::new();
                        if target.starts_with('@') {
                            user_ids.push(target.clone());
                        } else if chat.row.jid.starts_with('!') {
                            user_ids = mx
                                .members_for_room(&chat.row.jid)
                                .into_iter()
                                .filter(|m| m.real_jid.starts_with('@'))
                                .map(|m| m.real_jid)
                                .collect();
                        }
                        if user_ids.is_empty()
                            && let Some(own) = mx.own_user_id()
                        {
                            user_ids.push(own);
                        }
                        if let Ok(client) = mx.require_client()
                            && let Some(crypto) = mx.crypto()
                        {
                            let guard = crypto.lock().await;
                            if let Err(e) = guard.olm.query_device_keys(&client.http, &user_ids).await
                            {
                                return format!("Failed to refresh Matrix device keys: {e}");
                            }
                        }
                    }
                    let d = mx.diagnostics().await;
                    format!(
                        "Matrix E2EE for `{}`: device=`{}` cross_signing={} backup=`{}` olm={} megolm_in={} megolm_out={}",
                        d.user_id,
                        d.device_id,
                        if d.cross_signing_ready { "ready" } else { "unset" },
                        if d.backup_version.is_empty() { "none" } else { &d.backup_version },
                        d.olm_sessions,
                        d.megolm_inbound,
                        d.megolm_outbound
                    )
                }
                _ => format!("Cannot manage keys for `{target}`: Matrix account is offline."),
            };
        }
        let Some(sess) = self.core.sessions.get(chat.row.account_id) else {
            return format!("Cannot manage keys for `{target}`: account is offline.");
        };
        if !sess.online() {
            return format!("Cannot manage keys for `{target}`: account is offline.");
        }

        let own_jid = sess.jid();
        self.apply_keys_action(chat.row.account_id, &own_jid, Some(&sess), sub, &target)
            .await
    }

    /// Execute `status` / `refresh` / `reset` on PQ and OMEMO key stores for `target`.
    pub async fn apply_keys_action(
        &self,
        account_id: i64,
        own_jid: &str,
        sess: Option<&ward_core::session::AccountSession>,
        sub: &str,
        target: &str,
    ) -> String {
        let pq_ok = self.core.pq.available();
        let omemo_ok = self.core.omemo.available();

        if sub == "reset" {
            if pq_ok {
                let _ = self.core.pq.forget_contact(account_id, target).await;
            }
            if omemo_ok {
                let _ = self
                    .core
                    .omemo
                    .forget_contact(account_id, own_jid, target)
                    .await;
            }
        }

        if (sub == "refresh" || sub == "reset")
            && let Some(s) = sess
        {
            if pq_ok {
                let _ = self.core.pq.refresh_devices(s, target, true).await;
                if let Ok(devs) = self.core.pq.list_devices(s, target, false).await {
                    for d in devs {
                        if d.active && d.trust == "undecided" {
                            let _ = self
                                .core
                                .pq
                                .trust_device(account_id, target, d.device_id as u32, "BLIND")
                                .await;
                        }
                    }
                }
            }
            if omemo_ok {
                let _ = self.core.omemo.refresh(s, target, true).await;
                if let Ok(devs) = self
                    .core
                    .omemo
                    .list_devices(account_id, own_jid, target)
                    .await
                {
                    for d in devs {
                        if d.active && d.trust == "undecided" {
                            let _ = self
                                .core
                                .omemo
                                .set_trust(
                                    account_id,
                                    own_jid,
                                    target,
                                    d.device_id as u32,
                                    TrustLevel::Blind,
                                )
                                .await;
                        }
                    }
                }
            }
        }

        let mut lines = Vec::new();
        if sub == "reset" {
            lines.push(format!("Reset and refreshed encryption sessions for `{target}`."));
        } else if sub == "refresh" {
            lines.push(format!("Refreshed encryption keys for `{target}`."));
        } else {
            lines.push(format!("Encryption keys for `{target}`:"));
        }

        if pq_ok {
            let devs = if let Some(s) = sess {
                self.core
                    .pq
                    .list_devices(s, target, false)
                    .await
                    .unwrap_or_default()
            } else {
                self.core
                    .pq
                    .storage(account_id)
                    .list_devices(Some(&bare_jid(target)))
                    .await
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| ward_core::DeviceItem {
                        jid: r.jid,
                        device_id: r.device_id,
                        fingerprint: r.fingerprint,
                        label: r.label,
                        trust: r.trust.to_ascii_lowercase(),
                        active: r.active,
                        inactive: !r.active,
                        own: false,
                        this_device: false,
                        versions: "pq".to_string(),
                        first_seen: r.first_seen,
                        last_used: r.last_message.unwrap_or(0),
                        kind: "pq".to_string(),
                    })
                    .collect()
            };
            if devs.is_empty() {
                lines.push("- **Ward PQ:** none".to_string());
            } else {
                let items: Vec<String> = devs
                    .iter()
                    .map(|d| {
                        let lbl = if d.label.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", d.label)
                        };
                        let inact = if !d.active { ", inactive" } else { "" };
                        format!("`{}`{lbl} ({}{inact})", d.device_id, d.trust)
                    })
                    .collect();
                lines.push(format!("- **Ward PQ:** {}", items.join(", ")));
            }
        }

        if omemo_ok {
            let devs = self
                .core
                .omemo
                .list_devices(account_id, own_jid, target)
                .await
                .unwrap_or_default();
            if devs.is_empty() {
                lines.push("- **OMEMO:** none".to_string());
            } else {
                let items: Vec<String> = devs
                    .iter()
                    .map(|d| {
                        let lbl = if d.label.is_empty() {
                            String::new()
                        } else {
                            format!(" {}", d.label)
                        };
                        let inact = if !d.active { ", inactive" } else { "" };
                        format!("`{}`{lbl} ({}{inact})", d.device_id, d.trust)
                    })
                    .collect();
                lines.push(format!("- **OMEMO:** {}", items.join(", ")));
            }
        }

        lines.join("\n")
    }

    // ------------------------------------------------------------------ turn dispatch

    async fn dispatch_turn(
        self: &Arc<Self>,
        chat: ChatRuntime,
        sender_jid: String,
        st_arc: Arc<Mutex<ChatState>>,
        is_admin: bool,
    ) {
        let mut st = st_arc.lock().await;
        if st.is_running() {
            return;
        }
        let texts = std::mem::take(&mut st.pending_texts);
        let raw_atts = std::mem::take(&mut st.pending_atts);
        let thread_root_id = std::mem::take(&mut st.pending_thread_root_id);
        if texts.is_empty() && raw_atts.is_empty() {
            return;
        }

        let harness_name = st.harness.clone();
        let Some(cfg) = self.config.harnesses.get(&harness_name).cloned() else {
            drop(st);
            let _ = self
                .core
                .messaging
                .send_text(
                    &chat,
                    &format!("Configured harness `{harness_name}` not found."),
                    None,
                    false,
                )
                .await;
            return;
        };

        st.run_turn_id += 1;
        let turn_id = st.run_turn_id;
        let (cancel_tx, mut cancel_rx) = oneshot::channel::<()>();
        st.cancel_tx = Some(cancel_tx);
        st.replied_via_mcp = false;

        let model = st.model.clone();
        let thinking = st.thinking.clone();
        let nonce = st.nonce;
        let card = st.card.clone();
        let was_interrupted = st.interrupted;
        st.interrupted = false;
        let active_pid = st.active_pid.clone();

        let runner = self.clone();
        let st_for_task = st_arc.clone();

        let handle = tokio::spawn(async move {
            // Download any remote attachments before launching harness, abortable via cancel_rx.
            let mut live_atts = raw_atts;
            let has_remote = live_atts.iter().any(|a| a.state == "remote");
            if has_remote {
                for a in &live_atts {
                    if a.state == "remote" {
                        let core_c = runner.core.clone();
                        let att_c = a.clone();
                        let aid = chat.row.account_id;
                        tokio::spawn(async move {
                            let _ = core_c.files.download_attachment(&att_c, aid).await;
                        });
                    }
                }
            }
            if !live_atts.is_empty() {
                let msg_ids: Vec<i64> = live_atts.iter().map(|a| a.message_id).collect();
                for _ in 0..150 {
                    if live_atts
                        .iter()
                        .all(|a| a.state == "done" || a.state == "failed")
                    {
                        break;
                    }
                    tokio::select! {
                        _ = &mut cancel_rx => {
                            let mut s = st_for_task.lock().await;
                            if s.run_turn_id == turn_id {
                                s.run_task = None;
                                s.cancel_tx = None;
                            }
                            return;
                        }
                        _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                    }
                    let ids_c = msg_ids.clone();
                    if let Ok(map) = runner
                        .core
                        .db
                        .run(move |db| db.load_attachments_for_messages(&ids_c))
                        .await
                    {
                        let mut updated = Vec::new();
                        for a in &live_atts {
                            if let Some(list) = map.get(&a.message_id)
                                && let Some(fresh) = list.iter().find(|x| x.id == a.id)
                            {
                                updated.push(fresh.clone());
                            } else {
                                updated.push(a.clone());
                            }
                        }
                        live_atts = updated;
                    }
                }
            }

            let mut atts: Vec<Value> = live_atts.iter().map(serialize_attachment).collect();
            let body = texts.join("\n").trim().to_string();
            if body.is_empty() && atts.is_empty() {
                let mut s = st_for_task.lock().await;
                if s.run_turn_id == turn_id {
                    s.run_task = None;
                    s.cancel_tx = None;
                }
                return;
            }

            let role = if is_admin { "admin" } else { "guest" };
            let acc_jid = runner
                .core
                .accounts
                .get(chat.row.account_id)
                .map(|a| a.row.jid)
                .unwrap_or_default();
            let sid = derive_session_id(
                &acc_jid,
                &chat.row.jid,
                &harness_name,
                &runner.config.session_version,
                nonce,
            );
            let workdir = chat_workdir(
                &runner.config.workdir,
                &acc_jid,
                &chat.row.jid,
                &cfg.workspace,
            );

            for att in &mut atts {
                if let Some(lp) = att.get("local_path").and_then(|v| v.as_str())
                    && !lp.is_empty()
                    && Path::new(lp).is_file()
                {
                    let att_dir = workdir.join("attachments");
                    let _ = ensure_private_dir_0700(&att_dir);
                    if let Some(fname) = Path::new(lp).file_name() {
                        let dst = att_dir.join(fname);
                        if !dst.exists() {
                            let _ = std::fs::copy(lp, &dst);
                        }
                        att["local_path"] = Value::String(dst.to_string_lossy().into_owned());
                    }
                }
            }

            let persona = card
                .as_ref()
                .map(|c| cards::render_system(c, &sender_jid))
                .unwrap_or_default();
            let card_name = card.as_ref().map(|c| c.name.as_str()).unwrap_or("");
            let protocol = runner
                .core
                .accounts
                .get(chat.row.account_id)
                .map(|a| a.row.protocol.as_str())
                .unwrap_or_else(|| {
                    if chat.row.jid.starts_with('!') {
                        "matrix"
                    } else {
                        "xmpp"
                    }
                });
            let prompt = build_prompt(
                protocol,
                chat.row.id,
                &sender_jid,
                &body,
                &atts,
                &runner.sock_path.to_string_lossy(),
                role,
                &thinking,
                &workdir.to_string_lossy(),
                card_name,
                &persona,
                was_interrupted,
                &thread_root_id,
            );
            let agent = if is_admin {
                runner.config.admin_agent.clone()
            } else {
                runner.config.guest_agent.clone()
            };

            info!(
                "Bridge launching harness={} model={} thinking={} chat={}",
                harness_name,
                if model.is_empty() { "default" } else { &model },
                if thinking.is_empty() {
                    "default"
                } else {
                    &thinking
                },
                chat.row.jid
            );

            let core_for_typing = runner.core.clone();
            let chat_id = chat.row.id;
            let typing_task = tokio::spawn(async move {
                loop {
                    core_for_typing
                        .messaging
                        .set_chat_state(chat_id, "composing", true)
                        .await;
                    tokio::time::sleep(Duration::from_secs(10)).await;
                }
            });

            let res = run_harness(
                &cfg,
                &sid,
                &prompt,
                chat.row.id,
                &sender_jid,
                &atts,
                &runner.sock_path.to_string_lossy(),
                &model,
                &thinking,
                role,
                &workdir.to_string_lossy(),
                Some(active_pid),
                Some(cancel_rx),
                &agent,
            )
            .await;

            typing_task.abort();
            runner
                .core
                .messaging
                .set_chat_state(chat.row.id, "paused", false)
                .await;

            let mut cancelled = false;
            match res {
                Ok(out) => {
                    info!(
                        "Bridge harness={} finished rc={} stdout={}B stderr={}B",
                        harness_name,
                        out.returncode,
                        out.stdout.len(),
                        out.stderr.len()
                    );
                    let replied_via_mcp = {
                        let s = st_for_task.lock().await;
                        s.replied_via_mcp
                    };
                    if out.returncode != 0 {
                        let err = if !out.stderr.is_empty() {
                            &out.stderr
                        } else if !out.stdout.is_empty() {
                            &out.stdout
                        } else {
                            "no output"
                        };
                        let snippet: String = err.chars().take(500).collect();
                        let _ = runner
                            .core
                            .messaging
                            .send_text(
                                &chat,
                                &format!(
                                    "Harness `{}` exited ({}): {}",
                                    harness_name, out.returncode, snippet
                                ),
                                None,
                                false,
                            )
                            .await;
                    } else if runner.config.fallback_stdout
                        && !out.stdout.is_empty()
                        && !replied_via_mcp
                    {
                        let _ = runner
                            .core
                            .messaging
                            .send_text(&chat, &out.stdout, None, false)
                            .await;
                    }
                }
                Err(BridgeError::Cancelled) => {
                    debug!("Bridge turn cancelled for chat {}", chat.row.id);
                    cancelled = true;
                }
                Err(e) => {
                    error!("Bridge turn failed: {e}");
                    let _ = runner
                        .core
                        .messaging
                        .send_text(&chat, &format!("Bridge error: {e}"), None, false)
                        .await;
                }
            }

            let follow_up = {
                let mut s = st_for_task.lock().await;
                if s.run_turn_id == turn_id {
                    s.run_task = None;
                    s.cancel_tx = None;
                }
                if !cancelled && (!s.pending_texts.is_empty() || !s.pending_atts.is_empty()) {
                    let f_sender = if s.pending_sender.is_empty() {
                        sender_jid.clone()
                    } else {
                        s.pending_sender.clone()
                    };
                    Some((f_sender, s.pending_is_admin))
                } else {
                    None
                }
            };

            if let Some((f_sender, f_admin)) = follow_up {
                Box::pin(runner.schedule_flush(chat, f_sender, st_for_task, f_admin, Some(0))).await;
            }
        });

        st.run_task = Some(handle);
    }
}
