//! Unix-socket JSON-RPC 2.0 server and client backed directly by `ward_core::Core`.

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, oneshot, Mutex};
use tokio::task::JoinHandle;
use tracing::{info, warn};
use ward_core::{
    message_status, AccountRuntime, AttachmentRow, ChatRuntime, Core, CoreEvent, MessageRow,
    MessageView, NewMessage, Protocol,
};
use ward_storage::util::bare_jid;

use crate::runner::BridgeRunner;
use crate::{BridgeError, Result};

pub fn serialize_attachment(att: &AttachmentRow) -> Value {
    let encrypted = !att.aes_key.is_empty() || att.url.starts_with("aesgcm://");
    json!({
        "id": att.id,
        "name": att.name,
        "mime": att.mime,
        "size": att.size,
        "width": att.width,
        "height": att.height,
        "local_path": att.local_path,
        "thumbnail": att.thumbnail,
        "state": att.state,
        "encrypted": encrypted,
    })
}

pub fn serialize_message(
    row: &MessageRow,
    sender_name: &str,
    attachments: &[AttachmentRow],
) -> Value {
    let serialized_atts: Vec<Value> = attachments.iter().map(serialize_attachment).collect();
    json!({
        "id": row.id,
        "chat_id": row.chat_id,
        "timestamp": row.timestamp,
        "direction": row.direction,
        "outgoing": row.direction == 1,
        "sender": row.sender,
        "sender_jid": row.sender_jid,
        "sender_name": sender_name,
        "kind": row.kind,
        "body": row.body,
        "status": row.status,
        "encrypted": !row.encryption.is_empty(),
        "encryption": row.encryption,
        "reply_to": row.reply_to,
        "thread_root_id": row.thread_root_id,
        "attachments": serialized_atts,
    })
}

pub fn serialize_message_view(view: &MessageView) -> Value {
    serialize_message(&view.row, &view.sender_name, &view.attachments)
}

fn serialize_chat_fields(c: &ChatRuntime, protocol: &str, room_type: &str) -> Value {
    json!({
        "id": c.row.id,
        "account_id": c.row.account_id,
        "jid": c.row.jid,
        "protocol": protocol,
        "type": c.row.chat_type,
        "room_type": room_type,
        "joined": c.joined,
        "name": c.row.name,
        "unread": c.row.unread,
        "last_activity": c.row.last_activity,
        "preview": c.preview,
        "encryption": c.row.encryption,
        "encryption_state": c.encryption_state,
    })
}

pub fn serialize_chat(c: &ChatRuntime) -> Value {
    let room_type = c
        .row
        .options
        .get("room_type")
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let protocol = if c.row.jid.starts_with('!') || !room_type.is_empty() {
        "matrix"
    } else {
        "xmpp"
    };
    serialize_chat_fields(c, protocol, room_type)
}

pub fn serialize_chat_with_core(core: &Core, c: &ChatRuntime) -> Value {
    let protocol = core
        .accounts
        .get(c.row.account_id)
        .map(|a| a.row.protocol.as_str())
        .unwrap_or_else(|| {
            if c.row.jid.starts_with('!') {
                "matrix"
            } else {
                "xmpp"
            }
        });
    let mut room_type = c
        .row
        .options
        .get("room_type")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if room_type.is_empty() && protocol == "matrix" {
        room_type = core
            .db
            .with_db(|db| db.get_matrix_room(c.row.account_id, &c.row.jid))
            .ok()
            .flatten()
            .map(|r| r.room_type)
            .unwrap_or_default();
    }
    serialize_chat_fields(c, protocol, &room_type)
}

fn is_matrix_target(target: &str) -> bool {
    let t = target.trim();
    t.starts_with('@')
        || t.starts_with('!')
        || t.starts_with('#')
        || (t.contains(':') && !t.contains('@'))
}

fn normalize_matrix_room_target(target: &str) -> String {
    let t = target.trim();
    if t.starts_with('!') || t.starts_with('#') {
        t.to_string()
    } else if t.contains(':') && !t.contains('@') {
        format!("#{t}")
    } else {
        t.to_string()
    }
}

struct Waiter {
    id: u64,
    chat_id: Option<i64>,
    tx: oneshot::Sender<(ChatRuntime, MessageRow)>,
}

/// Dispatches JSON-RPC 2.0 methods against a running `Core` (and optional `BridgeRunner`).
pub struct ApiHandler {
    pub core: Arc<Core>,
    pub bridge: Option<Arc<BridgeRunner>>,
    waiters: Arc<Mutex<Vec<Waiter>>>,
    next_waiter_id: AtomicU64,
    event_task: std::sync::Mutex<Option<JoinHandle<()>>>,
}

impl ApiHandler {
    pub fn new(core: Arc<Core>, bridge: Option<Arc<BridgeRunner>>) -> Arc<Self> {
        let waiters: Arc<Mutex<Vec<Waiter>>> = Arc::new(Mutex::new(Vec::new()));
        let mut rx = core.subscribe();
        let w_clone = waiters.clone();
        let core_weak = Arc::downgrade(&core);
        let handle = tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(CoreEvent::MessageReceived(msg)) => {
                        if msg.direction != 0 {
                            continue;
                        }
                        let Some(c) = core_weak.upgrade() else {
                            break;
                        };
                        let Some(chat) = c.chats.get(msg.chat_id) else {
                            continue;
                        };
                        let mut guard = w_clone.lock().await;
                        let mut i = 0;
                        while i < guard.len() {
                            let matches = guard[i].chat_id.is_none()
                                || guard[i].chat_id == Some(chat.row.id);
                            if matches {
                                let w = guard.remove(i);
                                let _ = w.tx.send((chat.clone(), msg.clone()));
                            } else {
                                i += 1;
                            }
                        }
                    }
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        Arc::new(Self {
            core,
            bridge,
            waiters,
            next_waiter_id: AtomicU64::new(1),
            event_task: std::sync::Mutex::new(Some(handle)),
        })
    }

    pub async fn close(&self) {
        if let Some(h) = self.event_task.lock().unwrap().take() {
            h.abort();
        }
        self.waiters.lock().await.clear();
    }

    fn is_account_online(&self, account_id: i64) -> bool {
        self.core
            .backends
            .get(account_id)
            .map(|b| b.online())
            .unwrap_or_else(|| {
                self.core
                    .sessions
                    .get(account_id)
                    .is_some_and(|s| s.online())
            })
    }

    fn chat_protocol(&self, c: &ChatRuntime) -> &'static str {
        self.core
            .accounts
            .get(c.row.account_id)
            .map(|a| a.row.protocol.as_str())
            .unwrap_or_else(|| {
                if c.row.jid.starts_with('!') {
                    "matrix"
                } else {
                    "xmpp"
                }
            })
    }

    fn select_account_for_target(
        &self,
        target: &str,
        account_id: Option<i64>,
    ) -> Result<AccountRuntime> {
        if let Some(aid) = account_id {
            return self
                .core
                .accounts
                .get(aid)
                .ok_or_else(|| BridgeError::Other(format!("Account not found: {aid}")));
        }
        let accs = self.core.accounts.list();
        if accs.is_empty() {
            return Err(BridgeError::Other("No accounts configured".into()));
        }
        let want_proto = if is_matrix_target(target) {
            Protocol::Matrix
        } else {
            Protocol::Xmpp
        };
        accs.iter()
            .find(|a| a.row.protocol == want_proto && self.is_account_online(a.row.id))
            .or_else(|| {
                accs.iter()
                    .find(|a| a.row.protocol == want_proto && a.row.enabled)
            })
            .or_else(|| accs.iter().find(|a| a.row.protocol == want_proto))
            .cloned()
            .ok_or_else(|| {
                BridgeError::Other(format!("No {} account configured", want_proto.as_str()))
            })
    }

    fn find_matrix_dm_chat(&self, account_id: i64, user_id: &str) -> Option<ChatRuntime> {
        if let Ok(Some(ad)) = self
            .core
            .db
            .with_db(|db| db.get_matrix_account_data(account_id, "", "m.direct"))
            && let Ok(map) = serde_json::from_str::<Value>(&ad.content_json)
            && let Some(rooms) = map.get(user_id).and_then(|v| v.as_array())
        {
            for rid in rooms.iter().filter_map(|v| v.as_str()) {
                if let Some(c) = self.core.chats.find_matrix_room(account_id, rid) {
                    return Some(c);
                }
            }
        }
        if let Some(mx) = self.core.backends.get_matrix(account_id)
            && let Ok(rooms) = self.core.db.with_db(|db| db.list_matrix_rooms(account_id))
        {
            for r in rooms.into_iter().filter(|r| r.is_direct) {
                let members = mx.members_for_room(&r.room_id);
                if members.len() <= 2 && members.iter().any(|m| m.real_jid == user_id)
                    && let Some(c) = self.core.chats.find_matrix_room(account_id, &r.room_id)
                {
                    return Some(c);
                }
            }
        }
        None
    }

    fn find_matrix_room_by_alias(&self, account_id: i64, alias: &str) -> Option<ChatRuntime> {
        let norm = normalize_matrix_room_target(alias);
        let rooms = self
            .core
            .db
            .with_db(|db| db.list_matrix_rooms(account_id))
            .ok()?;
        for r in rooms {
            if r.canonical_alias.eq_ignore_ascii_case(&norm)
                && let Some(c) = self.core.chats.find_matrix_room(account_id, &r.room_id)
            {
                return Some(c);
            }
        }
        None
    }

    fn find_chat_on_account(&self, account_id: i64, target: &str) -> Option<ChatRuntime> {
        if let Some(c) = self
            .core
            .chats
            .find(account_id, target, "chat")
            .or_else(|| self.core.chats.find_matrix_room(account_id, target))
        {
            return Some(c);
        }
        let is_matrix = self
            .core
            .accounts
            .get(account_id)
            .is_some_and(|a| a.row.protocol == Protocol::Matrix);
        if is_matrix {
            if target.starts_with('@') {
                return self.find_matrix_dm_chat(account_id, target);
            }
            if target.starts_with('#') || (target.contains(':') && !target.contains('@')) {
                return self.find_matrix_room_by_alias(account_id, target);
            }
        }
        None
    }

    fn resolve_chat(
        &self,
        chat_id: Option<i64>,
        jid: Option<&str>,
        account_id: Option<i64>,
    ) -> Result<ChatRuntime> {
        if let Some(cid) = chat_id {
            return self
                .core
                .chats
                .get(cid)
                .ok_or_else(|| BridgeError::Other(format!("Unknown chat_id: {cid}")));
        }
        if let Some(j) = jid.map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(aid) = account_id {
                if let Some(c) = self.find_chat_on_account(aid, j) {
                    return Ok(c);
                }
            } else {
                let want_proto = if is_matrix_target(j) {
                    Protocol::Matrix
                } else {
                    Protocol::Xmpp
                };
                let accs = self.core.accounts.list();
                for acc in accs.iter().filter(|a| a.row.protocol == want_proto) {
                    if let Some(c) = self.find_chat_on_account(acc.row.id, j) {
                        return Ok(c);
                    }
                }
                for acc in accs.iter().filter(|a| a.row.protocol != want_proto) {
                    if let Some(c) = self.find_chat_on_account(acc.row.id, j) {
                        return Ok(c);
                    }
                }
            }
        }
        Err(BridgeError::Other(
            "Chat not found (provide chat_id or jid)".into(),
        ))
    }

    async fn get_or_create_chat(
        &self,
        chat_id: Option<i64>,
        jid: Option<&str>,
        account_id: Option<i64>,
    ) -> Result<ChatRuntime> {
        if chat_id.is_some() {
            return self.resolve_chat(chat_id, jid, account_id);
        }
        let Some(j) = jid.map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(BridgeError::Other("Provide chat_id or jid".into()));
        };
        if let Ok(existing) = self.resolve_chat(None, Some(j), account_id) {
            return Ok(existing);
        }
        let acc = self.select_account_for_target(j, account_id)?;
        let acc_id = acc.row.id;

        if acc.row.protocol == Protocol::Matrix {
            if j.starts_with('@') {
                if let Some(mx) = self.core.backends.get_matrix(acc_id)
                    && mx.online()
                {
                    let client = mx.require_client()?;
                    let own_uid = mx
                        .own_user_id()
                        .unwrap_or_else(|| acc.row.jid.clone());
                    let room_id =
                        ward_matrix::rooms::create_dm(&client.http, &own_uid, j, true).await?;
                    let chat = mx.hydrate_room(&room_id).await?;
                    return Ok(chat);
                }
                return Ok(self
                    .core
                    .chats
                    .get_or_create(acc_id, j, "chat", "", true, false)
                    .await?);
            }
            if j.starts_with('!') || j.starts_with('#') || (j.contains(':') && !j.contains('@')) {
                let norm = normalize_matrix_room_target(j);
                if let Some(mx) = self.core.backends.get_matrix(acc_id)
                    && mx.online()
                {
                    let (_rid, chat) = mx.join_room_with_via(&norm, &[]).await?;
                    return Ok(chat);
                }
                return Ok(self
                    .core
                    .chats
                    .get_or_create(acc_id, &norm, "groupchat", "", true, false)
                    .await?);
            }
        }

        Ok(self
            .core
            .chats
            .get_or_create(acc_id, j, "chat", "", true, false)
            .await?)
    }

    pub async fn dispatch(&self, method: &str, params: Value) -> Result<Value> {
        let p = params.as_object().cloned().unwrap_or_default();

        match method {
            "status" | "ward_status" => {
                let mut accounts = Vec::new();
                for acc in self.core.accounts.list() {
                    let online = self.is_account_online(acc.row.id);
                    let state = acc.state.as_str().to_string();
                    accounts.push(json!({
                        "id": acc.row.id,
                        "jid": acc.row.jid,
                        "protocol": acc.row.protocol.as_str(),
                        "homeserver_url": acc.row.homeserver_url,
                        "matrix_device_id": acc.row.matrix_device_id,
                        "enabled": acc.row.enabled,
                        "online": online,
                        "state": state,
                    }));
                }
                let mut pref_proto = self.core.settings.get_str("encryption.protocol");
                if pref_proto.is_empty() {
                    pref_proto = "pq".to_string();
                }
                let pgp_avail = self.core.pgp.available().await;
                let unread_total: i64 = self
                    .core
                    .chats
                    .list()
                    .iter()
                    .map(|c| c.row.unread)
                    .sum();
                Ok(json!({
                    "version": env!("CARGO_PKG_VERSION"),
                    "pq": self.core.pq.available(),
                    "preferred_protocol": pref_proto,
                    "omemo": self.core.omemo.available(),
                    "pgp": pgp_avail,
                    "matrix": true,
                    "accounts": accounts,
                    "unread_total": unread_total,
                }))
            }

            "resync_history" => {
                let account_id = p.get("account_id").and_then(|v| v.as_i64());
                let report = self.core.resync_history(account_id).await;
                Ok(json!(report))
            }

            "list_chats" => {
                let limit = p
                    .get("limit")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(50)
                    .clamp(1, 200) as usize;
                let unread_only = p
                    .get("unread_only")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let account_id_filter = p.get("account_id").and_then(|v| v.as_i64());
                let protocol_filter = p
                    .get("protocol")
                    .and_then(|v| v.as_str())
                    .map(|s| s.trim().to_ascii_lowercase())
                    .filter(|s| !s.is_empty());
                let mut chats = self.core.chats.list();
                chats.sort_by_key(|a| std::cmp::Reverse(a.row.last_activity));
                if let Some(aid) = account_id_filter {
                    chats.retain(|c| c.row.account_id == aid);
                }
                if let Some(ref proto) = protocol_filter {
                    chats.retain(|c| self.chat_protocol(c) == proto.as_str());
                }
                if unread_only {
                    chats.retain(|c| c.row.unread > 0);
                }
                let serialized: Vec<Value> = chats
                    .iter()
                    .take(limit)
                    .map(|c| serialize_chat_with_core(&self.core, c))
                    .collect();
                Ok(json!({ "chats": serialized }))
            }

            "get_messages" => {
                let chat_id = p.get("chat_id").and_then(|v| v.as_i64());
                let jid = p.get("jid").and_then(|v| v.as_str());
                let account_id = p.get("account_id").and_then(|v| v.as_i64());
                let chat = self.resolve_chat(chat_id, jid, account_id)?;
                let limit = p
                    .get("limit")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(30)
                    .clamp(1, 200) as usize;
                let before_id = p.get("before_id").and_then(|v| v.as_i64()).unwrap_or(0);

                let cid = chat.row.id;
                let rows: Vec<MessageRow> = self
                    .core
                    .db
                    .run(move |db| {
                        let before_cursor = if before_id > 0 {
                            db.get_message(before_id)?.map(|m| (m.timestamp, m.id))
                        } else {
                            None
                        };
                        let page = db.load_messages_page(cid, before_cursor, limit * 2)?;
                        let filtered: Vec<MessageRow> = page
                            .into_iter()
                            .filter(|r| r.retracted == 0 && (before_id <= 0 || r.id < before_id))
                            .collect();
                        let start = filtered.len().saturating_sub(limit);
                        Ok(filtered[start..].to_vec())
                    })
                    .await?;
                let views = self.core.chats.hydrate_messages(cid, &rows).await?;
                let serialized: Vec<Value> = views.iter().map(serialize_message_view).collect();
                Ok(json!({
                    "chat": serialize_chat_with_core(&self.core, &chat),
                    "messages": serialized,
                }))
            }

            "search_messages" => {
                let query = p
                    .get("query")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if query.is_empty() {
                    return Ok(json!({ "results": [] }));
                }
                let limit = p
                    .get("limit")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(20)
                    .clamp(1, 100) as usize;
                let chat_id = p.get("chat_id").and_then(|v| v.as_i64());
                let hits = self.core.search.search(&query, chat_id, limit).await?;
                let results: Vec<Value> = hits
                    .into_iter()
                    .map(|h| {
                        json!({
                            "id": h.message_id,
                            "chat_id": h.chat_id,
                            "timestamp": h.timestamp,
                            "sender": h.sender,
                            "body": h.body,
                            "chat_jid": h.chat_jid,
                        })
                    })
                    .collect();
                Ok(json!({ "results": results }))
            }

            "send_message" => {
                let body = p
                    .get("body")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if body.is_empty() {
                    return Err(BridgeError::Other("body is required".into()));
                }
                let chat = self
                    .get_or_create_chat(
                        p.get("chat_id").and_then(|v| v.as_i64()),
                        p.get("jid").and_then(|v| v.as_str()),
                        p.get("account_id").and_then(|v| v.as_i64()),
                    )
                    .await?;
                let reply_to = if let Some(rid) = p.get("reply_to_id").and_then(|v| v.as_i64()) {
                    match self.core.chats.get_cached_message(chat.row.id, rid) {
                        Some(v) => Some(v),
                        None => self.core.chats.reload_message(chat.row.id, rid).await?,
                    }
                } else {
                    None
                };
                let thread_root_id = p
                    .get("thread_root_id")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let msg = if let Some(ref troot) = thread_root_id
                    && self.chat_protocol(&chat) == "matrix"
                {
                    let acc = self
                        .core
                        .accounts
                        .get(chat.row.account_id)
                        .ok_or_else(|| BridgeError::Other("Account not found".into()))?;
                    let is_md = self.core.settings.get_bool("chats.markdown");
                    let mut extra = serde_json::Map::new();
                    let mut r_id = String::new();
                    let mut r_jid = String::new();
                    if let Some(ref rt) = reply_to {
                        r_id = rt
                            .row
                            .stanza_id
                            .clone()
                            .or_else(|| rt.row.msg_id.clone())
                            .unwrap_or_default();
                        r_jid = rt.row.sender.clone();
                        extra.insert("reply_target".into(), json!(rt.row.id));
                        extra.insert("reply_author".into(), json!(rt.sender_name));
                    }
                    let nm = NewMessage {
                        chat_id: chat.row.id,
                        origin_id: Some(uuid::Uuid::new_v4().to_string()),
                        msg_id: Some(uuid::Uuid::new_v4().to_string()),
                        sender: acc.row.jid.clone(),
                        sender_jid: acc.row.jid.clone(),
                        direction: 1,
                        timestamp: chrono::Utc::now().timestamp_millis(),
                        body: body.clone(),
                        is_markdown: is_md,
                        kind: if body.starts_with("/me ") {
                            "me"
                        } else {
                            "text"
                        }
                        .to_string(),
                        encryption: String::new(),
                        reply_to: r_id,
                        reply_to_jid: r_jid,
                        status: message_status::PENDING,
                        extra: Value::Object(extra),
                        thread_root_id: troot.clone(),
                        ..Default::default()
                    };
                    let row = self
                        .core
                        .db
                        .run(move |db| db.insert_message(&nm, &[], Some(&nm.body)))
                        .await?;
                    let view = self
                        .core
                        .chats
                        .reload_message(chat.row.id, row.id)
                        .await?
                        .ok_or_else(|| BridgeError::Other("Inserted message missing".into()))?;
                    self.core.chats.show_message(chat.row.id, &view).await;
                    let mut ch_row = self
                        .core
                        .chats
                        .get(chat.row.id)
                        .map(|c| c.row)
                        .unwrap_or_else(|| chat.row.clone());
                    ch_row.draft.clear();
                    ch_row.last_read_id = ch_row.last_read_id.max(row.id);
                    ch_row.unread = 0;
                    ch_row.mentions = 0;
                    let _ = self.core.chats.save(&ch_row).await;

                    if let Some(mx) = self.core.backends.get_matrix(chat.row.account_id)
                        && mx.online()
                    {
                        let method = self.core.e2e.method(&chat);
                        if method == "blocked" {
                            let mid = view.row.id;
                            let _ = self
                                .core
                                .db
                                .run(move |db| {
                                    db.update_message_status(
                                        mid,
                                        message_status::FAILED,
                                        "Encryption blocked (fail-closed)",
                                    )
                                })
                                .await;
                            return Err(BridgeError::Other(
                                "Cannot send message: room encryption is blocked".into(),
                            ));
                        }
                        let encrypted = method == "matrix_e2ee";
                        let reply_id = reply_to.as_ref().and_then(|r| {
                            r.row
                                .stanza_id
                                .as_deref()
                                .or(r.row.msg_id.as_deref())
                                .map(str::to_string)
                        });
                        match mx
                            .send_text(
                                &chat,
                                &body,
                                reply_id.as_deref(),
                                Some(troot.as_str()),
                                encrypted,
                            )
                            .await
                        {
                            Ok(ev_id) => {
                                let mid = view.row.id;
                                let ev_c = ev_id.clone();
                                let _ = self
                                    .core
                                    .db
                                    .run(move |db| {
                                        db.update_message_status(mid, message_status::SENT, "")?;
                                        db.update_message_sent_ids(
                                            mid,
                                            &ev_c,
                                            if encrypted { "matrix_e2ee" } else { "" },
                                        )?;
                                        Ok(())
                                    })
                                    .await;
                                self.core
                                    .chats
                                    .reload_message(chat.row.id, view.row.id)
                                    .await?
                                    .unwrap_or(view)
                            }
                            Err(e) => {
                                let mid = view.row.id;
                                let err_msg = e.to_string();
                                let _ = self
                                    .core
                                    .db
                                    .run(move |db| {
                                        db.update_message_status(
                                            mid,
                                            message_status::FAILED,
                                            &err_msg,
                                        )
                                    })
                                    .await;
                                return Err(e.into());
                            }
                        }
                    } else {
                        view
                    }
                } else {
                    self.core
                        .messaging
                        .send_text(&chat, &body, reply_to.as_ref(), false)
                        .await?
                };
                if let Some(ref br) = self.bridge {
                    br.mark_mcp_reply(chat.row.id).await;
                }
                Ok(json!({
                    "sent": serialize_message_view(&msg),
                    "chat_id": chat.row.id,
                }))
            }

            "send_file" => {
                let path_str = p
                    .get("path")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                if path_str.is_empty() || !Path::new(&path_str).is_file() {
                    return Err(BridgeError::Other(format!(
                        "File does not exist: {path_str}"
                    )));
                }
                let chat = self
                    .get_or_create_chat(
                        p.get("chat_id").and_then(|v| v.as_i64()),
                        p.get("jid").and_then(|v| v.as_str()),
                        p.get("account_id").and_then(|v| v.as_i64()),
                    )
                    .await?;
                let caption = p.get("caption").and_then(|v| v.as_str()).unwrap_or("");
                let msg = self
                    .core
                    .files
                    .send_file(&chat, Path::new(&path_str), caption, false)
                    .await?;
                if let Some(ref br) = self.bridge {
                    br.mark_mcp_reply(chat.row.id).await;
                }
                Ok(json!({
                    "sent": serialize_message_view(&msg),
                    "chat_id": chat.row.id,
                }))
            }

            "send_reaction" => {
                let message_id = p
                    .get("message_id")
                    .and_then(|v| v.as_i64())
                    .ok_or_else(|| BridgeError::Other("message_id is required".into()))?;
                let emoji = p
                    .get("emoji")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if emoji.is_empty() {
                    return Err(BridgeError::Other("emoji is required".into()));
                }
                let chat = self.resolve_chat(
                    p.get("chat_id").and_then(|v| v.as_i64()),
                    p.get("jid").and_then(|v| v.as_str()),
                    p.get("account_id").and_then(|v| v.as_i64()),
                )?;
                let msg = match self.core.chats.get_cached_message(chat.row.id, message_id) {
                    Some(v) => v,
                    None => self
                        .core
                        .chats
                        .reload_message(chat.row.id, message_id)
                        .await?
                        .ok_or_else(|| {
                            BridgeError::Other(format!("Message not found: {message_id}"))
                        })?,
                };
                self.core.messaging.react(&chat, &msg, &emoji).await?;
                Ok(json!({ "ok": true }))
            }

            "mark_read" => {
                let chat = self.resolve_chat(
                    p.get("chat_id").and_then(|v| v.as_i64()),
                    p.get("jid").and_then(|v| v.as_str()),
                    p.get("account_id").and_then(|v| v.as_i64()),
                )?;
                self.core.messaging.mark_read(chat.row.id).await?;
                Ok(json!({ "ok": true }))
            }

            "list_requests" => {
                let reqs: Vec<Value> = self
                    .core
                    .requests
                    .list()
                    .into_iter()
                    .map(|r| {
                        let pre_quantum = r.encryption == "omemo" || r.encryption == "omemo2";
                        json!({
                            "account_id": r.account_id,
                            "jid": r.jid,
                            "kind": r.kind,
                            "text": r.text,
                            "timestamp": r.timestamp,
                            "encryption": r.encryption,
                            "pre_quantum": pre_quantum,
                        })
                    })
                    .collect();
                let room_invites = match self.bridge {
                    Some(ref br) => br.pending_room_invites().await,
                    None => Vec::new(),
                };
                Ok(json!({
                    "requests": reqs,
                    "room_invites": room_invites,
                }))
            }

            "join_room" => {
                let raw_room = p
                    .get("room")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if raw_room.is_empty() {
                    return Err(BridgeError::Other("room is required".into()));
                }
                let req_acc = p.get("account_id").and_then(|v| v.as_i64());
                let acc = self.select_account_for_target(&raw_room, req_acc)?;
                if acc.row.protocol == Protocol::Matrix {
                    let norm_room = normalize_matrix_room_target(&raw_room);
                    let via: Vec<String> = p
                        .get("via")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str().map(str::trim))
                                .filter(|s| !s.is_empty())
                                .map(ToOwned::to_owned)
                                .collect()
                        })
                        .unwrap_or_default();
                    let mx = self
                        .core
                        .backends
                        .get_matrix(acc.row.id)
                        .filter(|m| m.online())
                        .ok_or_else(|| BridgeError::Other("Matrix account session is offline".into()))?;
                    let (joined_room_id, chat) = mx.join_room_with_via(&norm_room, &via).await?;
                    return Ok(json!({
                        "ok": true,
                        "protocol": "matrix",
                        "room": joined_room_id,
                        "chat": serialize_chat_with_core(&self.core, &chat),
                    }));
                }
                let nick = p.get("nick").and_then(|v| v.as_str()).unwrap_or("");
                let password = p.get("password").and_then(|v| v.as_str()).unwrap_or("");
                let sess = self
                    .core
                    .sessions
                    .get(acc.row.id)
                    .filter(|s| s.online())
                    .ok_or_else(|| BridgeError::Other("Account session is offline".into()))?;
                let chat = self
                    .core
                    .muc
                    .join(&sess, &raw_room, nick, password, true)
                    .await?;
                Ok(json!({
                    "ok": true,
                    "protocol": "xmpp",
                    "room": chat.row.jid,
                    "chat": serialize_chat_with_core(&self.core, &chat),
                }))
            }

            "send_invite" => {
                let jid = p
                    .get("jid")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if !(jid.contains('@') || jid.starts_with('@')) {
                    return Err(BridgeError::Other("Valid jid is required".into()));
                }
                let room = p
                    .get("room")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                let reason = p.get("reason").and_then(|v| v.as_str()).unwrap_or("");
                let req_acc = p.get("account_id").and_then(|v| v.as_i64());

                if !room.is_empty() {
                    let chat = self.resolve_chat(None, Some(&room), req_acc)?;
                    return self.invite_to_group(&chat, &jid, reason, &room).await;
                }
                if let Some(cid) = p.get("chat_id").and_then(|v| v.as_i64()) {
                    let chat = self.resolve_chat(Some(cid), None, None)?;
                    if chat.is_group() {
                        return self.invite_to_group(&chat, &jid, reason, &chat.row.jid).await;
                    }
                }
                let acc = self.select_account_for_target(&jid, req_acc)?;
                if acc.row.protocol == Protocol::Matrix {
                    let mx = self
                        .core
                        .backends
                        .get_matrix(acc.row.id)
                        .filter(|m| m.online())
                        .ok_or_else(|| {
                            BridgeError::Other("Matrix account session is offline".into())
                        })?;
                    let client = mx.require_client()?;
                    let own_uid = mx
                        .own_user_id()
                        .unwrap_or_else(|| acc.row.jid.clone());
                    let room_id =
                        ward_matrix::rooms::create_dm(&client.http, &own_uid, &jid, true).await?;
                    let _ = mx.hydrate_room(&room_id).await;
                    return Ok(json!({
                        "ok": true,
                        "kind": "matrix_dm",
                        "room": room_id,
                        "jid": jid,
                    }));
                }
                let sess = self
                    .core
                    .sessions
                    .get(acc.row.id)
                    .filter(|s| s.online())
                    .ok_or_else(|| BridgeError::Other("Account session is offline".into()))?;
                self.core
                    .roster
                    .add_contact(&sess, &jid, "", &[], true, "")
                    .await?;
                self.core
                    .chats
                    .get_or_create(acc.row.id, &jid, "chat", "", true, false)
                    .await?;
                Ok(json!({
                    "ok": true,
                    "kind": "contact",
                    "jid": jid,
                }))
            }

            "accept_request" => {
                let jid = p.get("jid").and_then(|v| v.as_str()).unwrap_or("").trim();
                let room = p.get("room").and_then(|v| v.as_str()).unwrap_or("").trim();
                let target = if !jid.is_empty() { jid } else { room };
                if let Some(ref br) = self.bridge {
                    let msg = br.resolve_pending_approval(true, target).await;
                    return Ok(json!({ "ok": true, "message": msg }));
                }
                if target.is_empty() {
                    return Err(BridgeError::Other("Provide jid or room".into()));
                }
                let req_acc = p.get("account_id").and_then(|v| v.as_i64());
                let acc_id = self.resolve_request_account(target, req_acc)?;
                self.core.accept_request(acc_id, target).await?;
                Ok(json!({ "ok": true, "target": target, "jid": jid, "room": room }))
            }

            "decline_request" => {
                let jid = p.get("jid").and_then(|v| v.as_str()).unwrap_or("").trim();
                let room = p.get("room").and_then(|v| v.as_str()).unwrap_or("").trim();
                let target = if !jid.is_empty() { jid } else { room };
                if let Some(ref br) = self.bridge {
                    let msg = br.resolve_pending_approval(false, target).await;
                    return Ok(json!({ "ok": true, "message": msg }));
                }
                if target.is_empty() {
                    return Err(BridgeError::Other("Provide jid or room".into()));
                }
                let req_acc = p.get("account_id").and_then(|v| v.as_i64());
                let acc_id = self.resolve_request_account(target, req_acc)?;
                let block = p.get("block").and_then(|v| v.as_bool()).unwrap_or(false);
                self.core.decline_request(acc_id, target, block).await?;
                Ok(json!({ "ok": true, "target": target, "jid": jid, "room": room }))
            }

            "request_tool_clearance" => {
                let tool_name = p
                    .get("tool_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                if tool_name.is_empty() {
                    return Err(BridgeError::Other("tool_name is required".into()));
                }
                let requester_jid = p
                    .get("requester_jid")
                    .and_then(|v| v.as_str())
                    .map(ToOwned::to_owned)
                    .or_else(|| std::env::var("WARD_PEER_JID").ok())
                    .unwrap_or_default()
                    .trim()
                    .to_string();
                let Some(ref br) = self.bridge else {
                    return Ok(json!({
                        "approved": false,
                        "reason": "No bridge admin clearance handler active",
                    }));
                };
                let timeout_s = p
                    .get("timeout")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(120.0)
                    .clamp(5.0, 300.0);
                let approved = br
                    .request_tool_clearance(
                        &requester_jid,
                        &tool_name,
                        Duration::from_secs_f64(timeout_s),
                    )
                    .await;
                Ok(json!({
                    "approved": approved,
                    "tool_name": tool_name,
                }))
            }

            "wait_for_messages" => {
                let timeout_s = p
                    .get("timeout")
                    .and_then(|v| v.as_f64())
                    .unwrap_or(60.0)
                    .clamp(0.1, 300.0);
                let chat_id = p.get("chat_id").and_then(|v| v.as_i64());
                let waiter_id = self.next_waiter_id.fetch_add(1, Ordering::SeqCst);
                let (tx, rx) = oneshot::channel();
                self.waiters.lock().await.push(Waiter {
                    id: waiter_id,
                    chat_id,
                    tx,
                });

                let res = tokio::time::timeout(Duration::from_secs_f64(timeout_s), rx).await;
                match res {
                    Ok(Ok((chat, msg))) => {
                        let mut atts = self.load_attachments(msg.id).await;
                        for _ in 0..10 {
                            if atts.is_empty()
                                || atts.iter().all(|a| a.state == "done" || a.state == "failed")
                            {
                                break;
                            }
                            tokio::time::sleep(Duration::from_millis(100)).await;
                            atts = self.load_attachments(msg.id).await;
                        }
                        let sender_name = if let Ok(views) =
                            self.core.chats.hydrate_messages(chat.row.id, std::slice::from_ref(&msg)).await
                            && let Some(v) = views.first()
                        {
                            v.sender_name.clone()
                        } else {
                            msg.sender.clone()
                        };
                        Ok(json!({
                            "messages": [{
                                "chat": serialize_chat_with_core(&self.core, &chat),
                                "message": serialize_message(&msg, &sender_name, &atts),
                            }]
                        }))
                    }
                    _ => {
                        let mut guard = self.waiters.lock().await;
                        guard.retain(|w| w.id != waiter_id);
                        Ok(json!({
                            "messages": [],
                            "timed_out": true,
                        }))
                    }
                }
            }

            _ => Err(BridgeError::Other(format!("Unknown method: {method}"))),
        }
    }

    async fn invite_to_group(
        &self,
        chat: &ChatRuntime,
        jid: &str,
        reason: &str,
        reported_room: &str,
    ) -> Result<Value> {
        if self.chat_protocol(chat) == "matrix" {
            let mx = self
                .core
                .backends
                .get_matrix(chat.row.account_id)
                .filter(|m| m.online())
                .ok_or_else(|| BridgeError::Other("Matrix account session is offline".into()))?;
            mx.invite_user(&chat.row.jid, jid).await?;
            return Ok(json!({
                "ok": true,
                "kind": "matrix_room",
                "room": chat.row.jid,
                "jid": jid,
            }));
        }
        let sess = self
            .core
            .sessions
            .get(chat.row.account_id)
            .filter(|s| s.online())
            .ok_or_else(|| BridgeError::Other("Account session is offline".into()))?;
        self.core
            .muc
            .invite(&sess, &chat.row.jid, jid, reason, false)
            .await?;
        Ok(json!({
            "ok": true,
            "kind": "muc",
            "room": reported_room,
            "jid": jid,
        }))
    }

    fn resolve_request_account(&self, target: &str, req_acc: Option<i64>) -> Result<i64> {
        if let Some(id) = req_acc {
            return Ok(id);
        }
        if let Some(req) = self.core.requests.list().into_iter().find(|r| {
            r.jid.eq_ignore_ascii_case(target)
                || bare_jid(&r.jid).eq_ignore_ascii_case(target)
        }) {
            return Ok(req.account_id);
        }
        Ok(self.select_account_for_target(target, None)?.row.id)
    }

    async fn load_attachments(&self, msg_id: i64) -> Vec<AttachmentRow> {
        self.core
            .db
            .run(move |db| db.load_attachments_for_messages(&[msg_id]))
            .await
            .ok()
            .and_then(|mut m| m.remove(&msg_id))
            .unwrap_or_default()
    }
}

/// Async Unix domain socket server speaking newline-delimited JSON-RPC 2.0.
pub struct ApiServer {
    pub socket_path: PathBuf,
    pub core: Arc<Core>,
    pub handler: Arc<ApiHandler>,
    accept_task: Option<JoinHandle<()>>,
}

impl ApiServer {
    pub fn new(socket_path: PathBuf, core: Arc<Core>) -> Self {
        Self::with_bridge(socket_path, core, None)
    }

    pub fn with_bridge(
        socket_path: PathBuf,
        core: Arc<Core>,
        bridge: Option<Arc<BridgeRunner>>,
    ) -> Self {
        let handler = ApiHandler::new(core.clone(), bridge);
        Self {
            socket_path,
            core,
            handler,
            accept_task: None,
        }
    }

    pub async fn start(&mut self) -> Result<()> {
        if let Some(parent) = self.socket_path.parent() {
            fs::create_dir_all(parent)?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o700))?;
        }
        if self.socket_path.exists() {
            let _ = fs::remove_file(&self.socket_path);
        }
        let listener = UnixListener::bind(&self.socket_path)?;
        fs::set_permissions(&self.socket_path, fs::Permissions::from_mode(0o600))?;
        info!("API socket listening on {}", self.socket_path.display());

        let handler = self.handler.clone();
        let task = tokio::spawn(async move {
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let h = handler.clone();
                        tokio::spawn(async move {
                            handle_client(stream, h).await;
                        });
                    }
                    Err(e) => {
                        warn!("API accept error: {e}");
                        break;
                    }
                }
            }
        });
        self.accept_task = Some(task);
        Ok(())
    }

    pub async fn serve(
        socket_path: PathBuf,
        core: Arc<Core>,
        bridge: Option<Arc<BridgeRunner>>,
    ) -> Result<Self> {
        let mut srv = Self::with_bridge(socket_path, core, bridge);
        srv.start().await?;
        Ok(srv)
    }

    pub async fn stop(&mut self) {
        self.handler.close().await;
        if let Some(t) = self.accept_task.take() {
            t.abort();
        }
        if self.socket_path.exists() {
            let _ = fs::remove_file(&self.socket_path);
        }
    }
}

async fn handle_client(stream: UnixStream, handler: Arc<ApiHandler>) {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();

    while let Ok(Some(line)) = lines.next_line().await {
        if line.trim().is_empty() {
            continue;
        }
        let mut req_id = Value::Null;
        let resp = match serde_json::from_str::<Value>(&line) {
            Ok(req) => {
                if let Some(id) = req.get("id") {
                    req_id = id.clone();
                }
                let method = req
                    .get("method")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let params = req.get("params").cloned().unwrap_or_else(|| json!({}));
                if method.is_empty() {
                    json!({
                        "jsonrpc": "2.0",
                        "id": req_id,
                        "error": { "code": -32600, "message": "Missing method" }
                    })
                } else {
                    match handler.dispatch(&method, params).await {
                        Ok(result) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "result": result,
                        }),
                        Err(e) => json!({
                            "jsonrpc": "2.0",
                            "id": req_id,
                            "error": { "code": -32000, "message": e.to_string() },
                        }),
                    }
                }
            }
            Err(e) => json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "error": { "code": -32700, "message": e.to_string() },
            }),
        };

        let mut out = match serde_json::to_string(&resp) {
            Ok(s) => s,
            Err(_) => continue,
        };
        out.push('\n');
        if writer.write_all(out.as_bytes()).await.is_err() {
            break;
        }
        if writer.flush().await.is_err() {
            break;
        }
    }
}

/// Async Unix-socket JSON-RPC 2.0 client.
pub struct ApiClient {
    pub socket_path: PathBuf,
    seq: AtomicU64,
}

impl ApiClient {
    pub fn new(socket_path: PathBuf) -> Self {
        Self {
            socket_path,
            seq: AtomicU64::new(0),
        }
    }

    pub async fn call_once(socket_path: &Path, method: &str, params: Value) -> Result<Value> {
        Self::new(socket_path.to_path_buf())
            .call(method, params, Some(Duration::from_secs(30)))
            .await
    }

    pub async fn call(
        &self,
        method: &str,
        params: Value,
        timeout: Option<Duration>,
    ) -> Result<Value> {
        let stream = UnixStream::connect(&self.socket_path).await?;
        let (reader, mut writer) = stream.into_split();
        let id = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let req = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": if params.is_null() { json!({}) } else { params },
        });
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');
        writer.write_all(line.as_bytes()).await?;
        writer.flush().await?;

        let mut lines = BufReader::new(reader).lines();
        let next_line = match timeout {
            Some(dur) => tokio::time::timeout(dur, lines.next_line())
                .await
                .map_err(|_| BridgeError::Other("API call timed out".into()))??,
            None => lines.next_line().await?,
        };
        let Some(raw) = next_line else {
            return Err(BridgeError::Other("Ward API socket closed".into()));
        };
        let resp: Value = serde_json::from_str(&raw)?;
        if let Some(err) = resp.get("error") {
            let code = err.get("code").and_then(|v| v.as_i64()).unwrap_or(-32000) as i32;
            let message = err
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("API error")
                .to_string();
            return Err(BridgeError::Rpc { code, message });
        }
        Ok(resp.get("result").cloned().unwrap_or(Value::Null))
    }
}
