//! Messaging pipeline (`ChatService`): ordered stanza processing, deduplication,
//! XEP-0280 carbons, XEP-0308 edits, XEP-0424 retractions, XEP-0425 moderation,
//! XEP-0444 reactions, XEP-0461 replies, XEP-0184 receipts, XEP-0333 markers,
//! XEP-0490 MDS sync, XEP-0085 chat states, `urn:ward:silent:0`, clickable
//! task-list checkbox sync, pending offline ops, outbox retry, and scheduled messages.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot, Mutex};
use tokio::task::JoinHandle;
use uuid::Uuid;
use ward_storage::db::{load_scheduled, save_scheduled};
use ward_storage::message_status;
use ward_storage::util::bare_jid;
use ward_storage::{DbHandle, NewAttachment, NewMessage, PendingOpRow, ScheduledRow};
use ward_xmpp::stanzas::{
    self, ChatState, MarkerKind, ParsedMessage, WrapperKind, NS_HINTS,
};
use ward_xmpp::{pep, Element};

use crate::core::Core;
use crate::models::{ChatRuntime, CoreError, CoreEvent, IncomingMessage, MessageView, Result};
use crate::pep::{whitelist_publish_options, Pep};
use crate::search::index_text;
use crate::session::AccountSession;
use crate::util::timestamp_ms;

pub const NS_MDS: &str = "urn:xmpp:mds:displayed:0";
pub const NS_JMI: &str = "urn:xmpp:jingle-message:0";
const TYPING_TIMEOUT: Duration = Duration::from_secs(12);
const CHATSTATE_IDLE_PAUSE: Duration = Duration::from_secs(6);

enum QueueItem {
    Stanza(Arc<AccountSession>, Element),
    Drain(oneshot::Sender<()>),
}

#[derive(Debug, Clone, Default)]
struct ScheduledMeta {
    reply_to: String,
    silent: bool,
}

/// Manages sending, receiving, editing, retracting, reacting, and scheduling messages.
pub struct ChatService {
    core: Weak<Core>,
    db: DbHandle,
    scheduled_path: PathBuf,
    queues: Mutex<HashMap<i64, mpsc::UnboundedSender<QueueItem>>>,
    scheduled: RwLock<Vec<ScheduledRow>>,
    scheduled_meta: RwLock<HashMap<String, ScheduledMeta>>,
    typing_timers: Mutex<HashMap<(i64, String), JoinHandle<()>>>,
    sent_state: RwLock<HashMap<i64, String>>,
    own_state_timers: Mutex<HashMap<i64, JoinHandle<()>>>,
}

impl ChatService {
    pub fn new(core: Weak<Core>, db: DbHandle, scheduled_path: PathBuf) -> Self {
        let initial = load_scheduled(&scheduled_path);
        Self {
            core,
            db,
            scheduled_path,
            queues: Mutex::new(HashMap::new()),
            scheduled: RwLock::new(initial),
            scheduled_meta: RwLock::new(HashMap::new()),
            typing_timers: Mutex::new(HashMap::new()),
            sent_state: RwLock::new(HashMap::new()),
            own_state_timers: Mutex::new(HashMap::new()),
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub fn register_pep_handlers(core: &Arc<Core>) {
        let weak = Arc::downgrade(core);
        core.pep.register(
            NS_MDS,
            move |session, _frm, items, _retracted| {
                let weak = weak.clone();
                async move {
                    if let Some(c) = weak.upgrade() {
                        c.messaging.on_mds(&session, &items).await;
                    }
                }
            },
            true,
        );
    }

    // ------------------------------------------------------------------ Scheduled Messages

    fn persist_scheduled(&self) {
        let items = self.scheduled.read().unwrap().clone();
        let _ = save_scheduled(&self.scheduled_path, &items);
    }

    pub fn scheduled_for(&self, chat_id: i64) -> Vec<ScheduledRow> {
        let mut items: Vec<_> = self
            .scheduled
            .read()
            .unwrap()
            .iter()
            .filter(|s| s.chat_id == chat_id)
            .cloned()
            .collect();
        items.sort_by_key(|s| s.send_at);
        items
    }

    pub fn schedule_message(
        &self,
        chat_id: i64,
        text: &str,
        send_at_ms: i64,
        reply_to: Option<&str>,
        silent: bool,
    ) -> ScheduledRow {
        let (account_id, jid) = self
            .core()
            .and_then(|c| c.chats.get(chat_id))
            .map(|c| (c.row.account_id, c.row.jid))
            .unwrap_or((0, String::new()));
        let id = Uuid::new_v4().simple().to_string();
        let row = ScheduledRow {
            id: id.clone(),
            account_id,
            chat_id,
            jid,
            text: text.to_string(),
            send_at: send_at_ms,
            created_at: timestamp_ms(),
        };
        self.scheduled_meta.write().unwrap().insert(
            id,
            ScheduledMeta {
                reply_to: reply_to.unwrap_or("").to_string(),
                silent,
            },
        );
        self.scheduled.write().unwrap().push(row.clone());
        self.persist_scheduled();
        if let Some(c) = self.core() {
            c.emit(CoreEvent::ScheduledChanged);
        }
        row
    }

    pub fn cancel_scheduled(&self, item_id: &str) -> bool {
        let mut guard = self.scheduled.write().unwrap();
        let before = guard.len();
        guard.retain(|s| s.id != item_id);
        let changed = guard.len() != before;
        drop(guard);
        if changed {
            self.scheduled_meta.write().unwrap().remove(item_id);
            self.persist_scheduled();
            if let Some(c) = self.core() {
                c.emit(CoreEvent::ScheduledChanged);
            }
        }
        changed
    }

    pub fn update_scheduled(
        &self,
        item_id: &str,
        text: Option<&str>,
        send_at_ms: Option<i64>,
        silent: Option<bool>,
    ) -> Option<ScheduledRow> {
        let mut guard = self.scheduled.write().unwrap();
        let item = guard.iter_mut().find(|s| s.id == item_id)?;
        if let Some(t) = text {
            item.text = t.to_string();
        }
        if let Some(ts) = send_at_ms {
            item.send_at = ts;
        }
        let cloned = item.clone();
        drop(guard);
        if let Some(s) = silent {
            let mut m = self.scheduled_meta.write().unwrap();
            m.entry(item_id.to_string()).or_default().silent = s;
        }
        self.persist_scheduled();
        if let Some(c) = self.core() {
            c.emit(CoreEvent::ScheduledChanged);
        }
        Some(cloned)
    }

    pub async fn dispatch_due_scheduled(&self) -> usize {
        let now = timestamp_ms();
        let due: Vec<ScheduledRow> = {
            let mut guard = self.scheduled.write().unwrap();
            let (ready, pending): (Vec<_>, Vec<_>) =
                guard.drain(..).partition(|s| s.send_at <= now);
            *guard = pending;
            ready
        };
        if due.is_empty() {
            return 0;
        }
        self.persist_scheduled();
        let Some(core) = self.core() else {
            return 0;
        };
        let mut sent = 0usize;
        for item in due {
            let meta = self
                .scheduled_meta
                .write()
                .unwrap()
                .remove(&item.id)
                .unwrap_or_default();
            if let Some(chat) = core.chats.get(item.chat_id) {
                let reply = if meta.reply_to.is_empty() {
                    None
                } else {
                    let cid = chat.row.id;
                    let r_ref = meta.reply_to.clone();
                    self.db
                        .run(move |db| db.find_message_by_ref(cid, &r_ref, None, None))
                        .await
                        .ok()
                        .flatten()
                        .and_then(|r| core.chats.get_cached_message(chat.row.id, r.id))
                };
                if self
                    .send_text(&chat, &item.text, reply.as_ref(), meta.silent)
                    .await
                    .is_ok()
                {
                    sent += 1;
                }
            }
        }
        core.emit(CoreEvent::ScheduledChanged);
        sent
    }

    pub fn spawn_scheduler(core: &Arc<Core>) -> JoinHandle<()> {
        let weak = Arc::downgrade(core);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(5));
            loop {
                tick.tick().await;
                let Some(c) = weak.upgrade() else {
                    break;
                };
                let _ = c.messaging.dispatch_due_scheduled().await;
            }
        })
    }

    // ------------------------------------------------------------------ Queue & Dispatch

    async fn worker_tx(&self, account_id: i64) -> mpsc::UnboundedSender<QueueItem> {
        let mut guard = self.queues.lock().await;
        if let Some(tx) = guard.get(&account_id)
            && !tx.is_closed()
        {
            return tx.clone();
        }
        let (tx, mut rx) = mpsc::unbounded_channel::<QueueItem>();
        let weak = self.core.clone();
        let fut = async move {
            while let Some(item) = rx.recv().await {
                match item {
                    QueueItem::Stanza(session, el) => {
                        if let Some(core) = weak.upgrade() {
                            core.messaging.handle_stanza(&session, &el).await;
                        }
                    }
                    QueueItem::Drain(done) => {
                        let _ = done.send(());
                    }
                }
            }
        };
        if let Some(core) = self.core() {
            core.spawn(fut);
        } else {
            tokio::spawn(fut);
        }
        guard.insert(account_id, tx.clone());
        tx
    }

    pub fn enqueue(&self, session: Arc<AccountSession>, el: Element) {
        if let Some(core) = self.core() {
            let weak = self.core.clone();
            let aid = session.account_id;
            core.spawn(async move {
                if let Some(core) = weak.upgrade() {
                    let tx = core.messaging.worker_tx(aid).await;
                    let _ = tx.send(QueueItem::Stanza(session, el));
                }
            });
        }
    }

    pub async fn drain(&self, account_id: i64) {
        let tx = {
            let guard = self.queues.lock().await;
            guard.get(&account_id).cloned()
        };
        if let Some(tx) = tx {
            let (done_tx, done_rx) = oneshot::channel();
            if tx.send(QueueItem::Drain(done_tx)).is_ok() {
                let _ = done_rx.await;
            }
        }
    }

    pub async fn handle_stanza(&self, session: &AccountSession, el: &Element) {
        let Some(core) = self.core() else {
            return;
        };
        if let Some(sess_arc) = core.sessions.get(session.account_id)
            && core.pep.handle(&sess_arc, el).await
        {
            return;
        }
        let pm = stanzas::parse_message(el);

        if let Some(ref w) = pm.wrapper {
            let own_bare = bare_jid(&session.jid());
            let domain = session.domain();
            if !stanzas::is_valid_wrapper_sender(w, &own_bare, &domain, |r| {
                core.muc.has_room(session.account_id, r)
            }) {
                return;
            }
            if w.kind == WrapperKind::Mam {
                let Some(q) = core.history.query(&w.queryid) else {
                    return;
                };
                if q.account_id != session.account_id
                    || (!w.from_jid.is_empty() && bare_jid(&w.from_jid) != q.archive)
                {
                    return;
                }
            }
        }

        let (inner_el, _) = stanzas::unwrap_message(el);
        if let Some(jmi_el) = find_jmi_element(inner_el) {
            let own = bare_jid(&session.jid());
            let (outgoing, archived) = match pm.wrapper.as_ref().map(|w| w.kind) {
                Some(WrapperKind::CarbonSent) => (true, false),
                Some(WrapperKind::Mam) => (bare_jid(&pm.from_jid) == own, true),
                _ => (bare_jid(&pm.from_jid) == own, false),
            };
            core.calls
                .handle_jmi(session, &pm.from_jid, &pm.to_jid, &jmi_el, outgoing, archived)
                .await;
            return;
        }

        let (mode, archive_id) = match pm.wrapper.as_ref() {
            Some(w) if w.kind == WrapperKind::Mam => {
                let qid = &w.queryid;
                let m = core
                    .history
                    .query(qid)
                    .map(|q| q.mode)
                    .unwrap_or_else(|| "catchup".to_string());
                (m, w.archive_id.clone())
            }
            _ => ("live".to_string(), String::new()),
        };

        self.process_parsed(
            Some(session),
            session.account_id,
            &session.jid(),
            Some(el),
            pm,
            &mode,
            &archive_id,
        )
        .await;
    }

    /// Process a parsed message (directly callable from async unit tests without a socket).
    #[allow(clippy::too_many_arguments)]
    pub async fn process_parsed(
        &self,
        session: Option<&AccountSession>,
        account_id: i64,
        own_jid_raw: &str,
        raw_el: Option<&Element>,
        pm: ParsedMessage,
        mode: &str,
        archive_id: &str,
    ) {
        let Some(core) = self.core() else {
            return;
        };
        let own = bare_jid(own_jid_raw);
        let from_bare = bare_jid(&pm.from_jid);

        if pm.msg_type == "error" && pm.error.is_some() {
            self.on_error(account_id, &pm).await;
            return;
        }

        if let Some((room, password, reason)) = pm.direct_invite.clone() {
            let room_bare = bare_jid(&room);
            if !core.roster.is_blocked(account_id, &from_bare) {
                let _ = core
                    .requests
                    .add_request(account_id, &room_bare, &reason, "muc_invite", 0, "")
                    .await;
                core.emit(CoreEvent::MucInvite {
                    account_id,
                    room: room_bare,
                    from: from_bare,
                    reason,
                    password,
                });
            }
            return;
        }
        if let Some(ref mu) = pm.muc_user
            && !mu.invite_from.is_empty()
            && !core.roster.is_blocked(account_id, &mu.invite_from)
        {
            let room_bare = bare_jid(&pm.from_jid);
            let _ = core
                .requests
                .add_request(
                    account_id,
                    &room_bare,
                    &mu.invite_reason,
                    "muc_invite",
                    0,
                    "",
                )
                .await;
            core.emit(CoreEvent::MucInvite {
                account_id,
                room: room_bare,
                from: bare_jid(&mu.invite_from),
                reason: mu.invite_reason.clone(),
                password: mu.password.clone(),
            });
            return;
        }

        let is_group = pm.msg_type == "groupchat";
        let is_pm = !is_group
            && (pm.muc_user.is_some() || core.muc.has_room(account_id, &from_bare));

        if is_group
            && let Some(ref subj) = pm.subject
            && !pm.has_content()
        {
            if let Some(sess) = session {
                core.muc.on_subject(sess, &from_bare, subj).await;
            }
            return;
        }

        let to_bare = bare_jid(&pm.to_jid);
        let is_self_chat =
            !is_group && !is_pm && from_bare == own && (to_bare.is_empty() || to_bare == own);
        if is_self_chat
            && pm.wrapper.is_none()
            && session.is_some_and(|s| pm.from_jid == s.bound_jid())
        {
            // Our own Saved Messages copy reflected back by the server: already stored when sent.
            return;
        }

        let outgoing = if is_group {
            let nick = pm.from_jid.split_once('/').map(|x| x.1).unwrap_or("");
            !nick.is_empty()
                && core
                    .muc
                    .room(account_id, &from_bare)
                    .is_some_and(|r| r.our_nick == nick)
        } else if is_self_chat {
            true
        } else if let Some(ref w) = pm.wrapper
            && w.kind == WrapperKind::CarbonSent
        {
            true
        } else {
            (from_bare == own && pm.wrapper.as_ref().is_some_and(|w| w.kind == WrapperKind::Mam))
                || (from_bare == own && !is_pm && !pm.to_jid.is_empty() && to_bare != own)
        };

        let peer = if is_group {
            from_bare.clone()
        } else if is_pm {
            pm.from_jid.clone()
        } else if is_self_chat {
            own.clone()
        } else if outgoing {
            to_bare.clone()
        } else {
            from_bare.clone()
        };
        if peer.is_empty() {
            return;
        }

        if !is_group && !outgoing && core.roster.is_blocked(account_id, &from_bare) {
            return;
        }

        let chat_type = if is_group { "groupchat" } else { "chat" };
        let existing_chat = core.chats.find(account_id, &peer, chat_type);

        // Skip decrypting already-stored messages (incoming or outgoing carbon/MAM replays).
        // Forward-secret ratchets (OMEMO & Ward PQ) discard message keys after first decrypt,
        // so re-decrypting an already-stored stanza would only log spurious replay errors.
        if pm.is_encrypted()
            && let Some(ref ch) = existing_chat
        {
            let sid = if is_group {
                pm.stanza_ids.get(&peer).cloned()
            } else {
                pm.stanza_ids.get(&own).cloned()
            }
            .or_else(|| (!archive_id.is_empty()).then(|| archive_id.to_string()));
            let cid = ch.row.id;
            for ref_cand in [
                sid.as_deref(),
                (!pm.origin_id.is_empty()).then_some(pm.origin_id.as_str()),
                (!pm.id.is_empty()).then_some(pm.id.as_str()),
            ]
            .into_iter()
            .flatten()
            {
                let rc = ref_cand.to_string();
                if let Ok(Some(dup)) = self
                    .db
                    .run(move |db| db.find_message_by_ref(cid, &rc, None, None))
                    .await
                {
                    if dup.stanza_id.is_none()
                        && let Some(ref s) = sid
                    {
                        let s_c = s.clone();
                        let did = dup.id;
                        let _ = self
                            .db
                            .run(move |db| db.update_message_stanza_id(did, &s_c))
                            .await;
                    }
                    return;
                }
            }
        }

        let when = pm
            .delay
            .or_else(|| pm.wrapper.as_ref().and_then(|w| w.delay))
            .map(|s| (s * 1000.0) as i64)
            .unwrap_or_else(timestamp_ms);

        let mut inc = IncomingMessage::new(pm, outgoing, peer.clone(), when, mode, archive_id);
        if inc.pm.is_encrypted()
            && let (Some(sess), Some(el)) = (session, raw_el)
        {
            core.e2e.decrypt(sess, el, &mut inc).await;
        }

        if let Some(mod_info) = inc.pm.moderation.clone()
            && is_group
            && let Ok(chat) = core
                .chats
                .get_or_create(account_id, &peer, "groupchat", "", false, false)
                .await
        {
            self.apply_retraction(&chat, &mod_info.target, &mod_info.by, 3)
                .await;
            return;
        }

        let in_roster = core
            .roster
            .contacts
            .get(account_id, &peer)
            .is_some_and(|c| c.row.in_roster);

        if !inc.pm.has_content()
            && inc.decrypt_error.is_empty()
            && inc.pm.correction_of.is_empty()
            && inc.pm.retraction_of.is_empty()
            && inc.pm.reactions.is_none()
            && inc.pm.receipt_for.is_empty()
            && inc.pm.marker.is_none()
        {
            if let (Some(cs), Some(chat)) = (inc.pm.chat_state, existing_chat)
                && mode == "live"
                && !outgoing
            {
                let who = if is_group {
                    inc.pm
                        .from_jid
                        .split_once('/')
                        .map(|x| x.1)
                        .unwrap_or("")
                        .to_string()
                } else {
                    chat.row.name.clone()
                };
                self.on_typing(&chat, &who, cs).await;
            }
            return;
        }

        let is_request = !is_group && !outgoing && existing_chat.is_none() && !in_roster && peer != own;
        let chat = if let Some(ch) = existing_chat {
            if !ch.row.open && mode == "live" {
                let mut open_ch = ch.clone();
                open_ch.row.open = true;
                let _ = core.chats.save(&open_ch.row).await;
                open_ch
            } else {
                ch
            }
        } else {
            let Ok(ch) = core
                .chats
                .get_or_create(account_id, &peer, chat_type, "", !is_request, is_request)
                .await
            else {
                return;
            };
            if is_request && inc.pm.has_content() {
                let preview = inc.pm.display_body();
                let _ = core
                    .requests
                    .add_request(
                        account_id,
                        &peer,
                        &preview,
                        "message",
                        ch.row.id,
                        &inc.encryption,
                    )
                    .await;
            }
            ch
        };

        let sender = if is_group {
            inc.pm
                .from_jid
                .split_once('/')
                .map(|x| x.1)
                .unwrap_or(&peer)
                .to_string()
        } else if outgoing {
            own.clone()
        } else {
            peer.clone()
        };

        if !inc.pm.receipt_for.is_empty() {
            self.mark_status(&chat, &inc.pm.receipt_for, message_status::DELIVERED)
                .await;
            return;
        }
        if let Some((kind, ref target)) = inc.pm.marker {
            match kind {
                MarkerKind::Displayed => {
                    if outgoing {
                        self.read_up_to(&chat, target).await;
                    } else {
                        self.mark_read_by_peer(&chat, target).await;
                    }
                }
                MarkerKind::Received => {
                    if !outgoing {
                        self.mark_status(&chat, target, message_status::DELIVERED)
                            .await;
                    }
                }
                MarkerKind::Acknowledged => {}
            }
            if !inc.pm.has_content() {
                return;
            }
        }
        if !inc.pm.correction_of.is_empty() {
            self.apply_correction(&chat, &inc, &sender).await;
            return;
        }
        if !inc.pm.retraction_of.is_empty() {
            let ret_id = inc.pm.retraction_of.clone();
            self.apply_retraction(&chat, &ret_id, &sender, 1).await;
            return;
        }
        if let Some((ref target, ref emojis)) = inc.pm.reactions {
            self.apply_reactions(&chat, target, &sender, emojis, inc.when)
                .await;
            return;
        }

        if !inc.pm.has_content() && inc.decrypt_error.is_empty() {
            return;
        }

        if !outgoing && mode == "live" {
            self.clear_typing(chat.row.id).await;
        }

        if mode == "live"
            && !outgoing
            && !is_group
            && inc.pm.receipt_request
            && !inc.pm.id.is_empty()
            && let Some(sess) = session
            && sess.online()
        {
            let mut ack = sess.new_message(&inc.pm.from_jid, "chat", None);
            ack.add_child(
                Element::new("received", stanzas::NS_RECEIPTS).with_attr("id", &inc.pm.id),
            );
            let _ = sess.send_stanza(ack);
        }

        let stanza_id = if is_group {
            inc.pm.stanza_ids.get(&peer).cloned()
        } else {
            inc.pm.stanza_ids.get(&own).cloned()
        }
        .or_else(|| (!archive_id.is_empty()).then(|| archive_id.to_string()));
        let origin_id = (!inc.pm.origin_id.is_empty()).then(|| inc.pm.origin_id.clone());
        let msg_id = (!inc.pm.id.is_empty()).then(|| inc.pm.id.clone());

        let cid = chat.row.id;
        for ref_cand in [stanza_id.as_deref(), origin_id.as_deref(), msg_id.as_deref()]
            .into_iter()
            .flatten()
        {
            let rc = ref_cand.to_string();
            if let Ok(Some(dup)) = self
                .db
                .run(move |db| db.find_message_by_ref(cid, &rc, None, None))
                .await
            {
                if dup.stanza_id.is_none()
                    && let Some(ref sid) = stanza_id
                {
                    let sid_c = sid.clone();
                    let did = dup.id;
                    let _ = self
                        .db
                        .run(move |db| db.update_message_stanza_id(did, &sid_c))
                        .await;
                }
                return;
            }
        }

        let clean_body = if inc.decrypt_error.is_empty() {
            inc.pm.display_body()
        } else {
            String::new()
        };

        let mut extra = Map::new();
        if inc.pm.silent {
            extra.insert("silent".into(), json!(true));
        }
        if let Some(ref sp) = inc.pm.spoiler {
            extra.insert("spoiler".into(), json!(sp));
        }

        let mut reply_to = String::new();
        let mut reply_to_jid = String::new();
        if let Some((ref first, ref second)) = inc.pm.reply_to {
            let (resolved_id, resolved_jid) = resolve_reply_pair(first, second);
            reply_to = resolved_id.to_string();
            reply_to_jid = resolved_jid.to_string();
            let rt_clone = reply_to.clone();
            if let Ok(Some(target_row)) = self
                .db
                .run(move |db| db.find_message_by_ref(cid, &rt_clone, None, None))
                .await
            {
                extra.insert("reply_target".into(), json!(target_row.id));
                extra.insert(
                    "reply_preview".into(),
                    json!(crate::chats::preview_from_fields(
                        &target_row.body,
                        &target_row.kind,
                        target_row.retracted,
                        target_row.direction == 1,
                        target_row.is_markdown,
                    )),
                );
                extra.insert("reply_author".into(), json!(target_row.sender));
                if target_row.direction == 1 {
                    extra.insert("reply_to_me".into(), json!(true));
                }
            }
        }

        let mut clean_body = clean_body;
        let attachments = build_incoming_attachments(&inc.pm, &mut clean_body);
        if !attachments.is_empty() {
            tracing::debug!(
                chat_id = chat.row.id,
                count = attachments.len(),
                remaining_body_len = clean_body.len(),
                "incoming message attachments parsed"
            );
        }
        let mentions_me = if is_group && !outgoing {
            let mention_uris: Vec<String> = inc.pm.mentions.iter().map(|m| m.0.clone()).collect();
            let hit = core
                .notifier
                .mentions_me(&chat, &clean_body, &chat.our_nick, &mention_uris);
            if hit {
                extra.insert("mentions_me".into(), json!(true));
            }
            hit
        } else {
            false
        };

        let sender_jid = if is_group {
            core.muc
                .room(account_id, &peer)
                .and_then(|r| r.by_nick.get(&sender).map(|o| o.real_jid.clone()))
                .unwrap_or_default()
        } else {
            sender.clone()
        };

        let nm = NewMessage {
            chat_id: chat.row.id,
            stanza_id,
            origin_id,
            msg_id,
            sender,
            sender_jid,
            occupant_id: inc.pm.occupant_id.clone(),
            direction: if outgoing { 1 } else { 0 },
            timestamp: when,
            body: clean_body.clone(),
            is_markdown: inc.pm.markdown,
            kind: if clean_body.starts_with("/me ") {
                "me"
            } else if clean_body.is_empty() && !attachments.is_empty() {
                "file"
            } else {
                "text"
            }
            .to_string(),
            encryption: inc.encryption.clone(),
            sender_device: (inc.sender_device > 0).then_some(inc.sender_device),
            trust_at_receipt: inc.trust.clone(),
            edited: false,
            retracted: 0,
            reply_to,
            reply_to_jid,
            status: if outgoing {
                message_status::SENT
            } else {
                message_status::DELIVERED
            },
            error: inc.decrypt_error.clone(),
            extra: Value::Object(extra),
            thread_root_id: String::new(),
        };

        let fts = (!clean_body.is_empty()).then(|| index_text(&clean_body, inc.pm.markdown));
        let Ok(row) = self
            .db
            .run(move |db| db.insert_message(&nm, &attachments, fts.as_deref()))
            .await
        else {
            return;
        };

        if let Ok(Some(mut view)) = core.chats.reload_message(chat.row.id, row.id).await {
            self.apply_pending(&chat, &mut view).await;
            core.chats.show_message(chat.row.id, &view).await;

            if !outgoing && !inc.pm.silent {
                if mode == "live" && core.is_viewing(chat.row.id) && core.window_focused() {
                    if let Some(mut ch) = core.chats.get(chat.row.id) {
                        ch.row.last_read_id = ch.row.last_read_id.max(row.id);
                        ch.row.unread = 0;
                        ch.row.mentions = 0;
                        let _ = core.chats.save(&ch.row).await;
                    }
                    let c2 = core.clone();
                    let cid = chat.row.id;
                    core.spawn(async move {
                        let _ = c2.messaging.mark_read(cid).await;
                    });
                } else {
                    if let Some(mut ch) = core.chats.get(chat.row.id) {
                        ch.row.unread += 1;
                        if mentions_me {
                            ch.row.mentions += 1;
                        }
                        let _ = core.chats.save(&ch.row).await;
                        core.emit(CoreEvent::UnreadChanged);
                    }
                    core.notifier.on_message_received(&chat, &view, mode);
                }
            }

            if mode != "scrollback" && !view.attachments.is_empty() {
                let limit = core.files.effective_auto_download_bytes(chat.row.account_id);
                if limit > 0 {
                    for att in &view.attachments {
                        if core.files.should_auto_download(&chat, att, outgoing) {
                            let c2 = core.clone();
                            let att_c = att.clone();
                            let aid = chat.row.account_id;
                            let cid = chat.row.id;
                            let mid = view.row.id;
                            core.spawn(async move {
                                let _ = c2
                                    .files
                                    .download_attachment_with_limit(&att_c, aid, Some(limit))
                                    .await;
                                if let Ok(Some(updated)) = c2.chats.reload_message(cid, mid).await {
                                    c2.emit(CoreEvent::MessageUpdated(updated.row));
                                }
                            });
                        }
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------ Sending

    pub async fn send_text(
        &self,
        chat: &ChatRuntime,
        text: &str,
        reply_to: Option<&MessageView>,
        silent: bool,
    ) -> Result<MessageView> {
        self.send_inner(chat, text, &[], &[], reply_to, silent).await
    }

    pub async fn send_message_with_attachments(
        &self,
        chat: &ChatRuntime,
        text: &str,
        attachments: &[NewAttachment],
        file_infos: &[stanzas::FileInfo],
    ) -> Result<MessageView> {
        self.send_inner(chat, text, attachments, file_infos, None, false)
            .await
    }

    /// Insert a pending outgoing file message (`state = "uploading"`) and show it in the chat
    /// immediately before HTTP upload begins (matching Python Ward's `Files.send_file`).
    pub async fn insert_pending_file_message(
        &self,
        chat: &ChatRuntime,
        caption: &str,
        att: NewAttachment,
    ) -> Result<MessageView> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let chat = core
            .chats
            .get(chat.row.id)
            .unwrap_or_else(|| chat.clone());
        let acc = core
            .accounts
            .get(chat.row.account_id)
            .ok_or(CoreError::AccountNotFound(chat.row.account_id))?;

        let msg_uuid = Uuid::new_v4().to_string();
        let origin_uuid = Uuid::new_v4().to_string();
        let when = timestamp_ms();
        let is_md = core.settings.get_bool("chats.markdown");
        let nm = NewMessage {
            chat_id: chat.row.id,
            origin_id: Some(origin_uuid),
            msg_id: Some(msg_uuid),
            sender: bare_jid(&acc.row.jid),
            sender_jid: bare_jid(&acc.row.jid),
            direction: 1,
            timestamp: when,
            body: caption.to_string(),
            is_markdown: is_md,
            kind: if caption.is_empty() { "file" } else { "text" }.to_string(),
            encryption: String::new(),
            reply_to: String::new(),
            reply_to_jid: String::new(),
            status: message_status::PENDING,
            extra: Value::Object(Map::new()),
            ..Default::default()
        };
        let fts = index_text(caption, is_md);
        let row = self
            .db
            .run(move |db| db.insert_message(&nm, &[att], Some(&fts)))
            .await?;
        let view = core
            .chats
            .reload_message(chat.row.id, row.id)
            .await?
            .ok_or_else(|| CoreError::Other("inserted file message missing".into()))?;
        core.chats.show_message(chat.row.id, &view).await;
        let mut ch_row = core
            .chats
            .get(chat.row.id)
            .map(|c| c.row)
            .unwrap_or_else(|| chat.row.clone());
        ch_row.draft.clear();
        ch_row.last_read_id = ch_row.last_read_id.max(row.id);
        ch_row.unread = 0;
        ch_row.mentions = 0;
        let _ = core.chats.save(&ch_row).await;
        Ok(view)
    }

    /// Transmit a previously inserted file message after its HTTP upload succeeds.
    pub async fn transmit_uploaded_file_message(
        &self,
        session: &AccountSession,
        chat: &ChatRuntime,
        view: &MessageView,
        file_infos: &[stanzas::FileInfo],
    ) -> Result<MessageView> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let chat = core
            .chats
            .get(chat.row.id)
            .unwrap_or_else(|| chat.clone());
        self.transmit(session, &chat, view, file_infos, None, false)
            .await?;
        Ok(core
            .chats
            .reload_message(chat.row.id, view.row.id)
            .await?
            .unwrap_or_else(|| view.clone()))
    }

    /// Mark an outgoing file message as failed after upload failure or cancellation.
    pub async fn fail_file_message(&self, chat_id: i64, message_id: i64, err: &str) {
        self.fail_message(chat_id, message_id, err).await;
    }

    async fn send_inner(
        &self,
        chat: &ChatRuntime,
        text: &str,
        attachments: &[NewAttachment],
        file_infos: &[stanzas::FileInfo],
        reply_to: Option<&MessageView>,
        silent: bool,
    ) -> Result<MessageView> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let chat = core
            .chats
            .get(chat.row.id)
            .unwrap_or_else(|| chat.clone());
        let acc = core
            .accounts
            .get(chat.row.account_id)
            .ok_or(CoreError::AccountNotFound(chat.row.account_id))?;

        let msg_uuid = Uuid::new_v4().to_string();
        let origin_uuid = Uuid::new_v4().to_string();
        let when = timestamp_ms();
        let is_md = core.settings.get_bool("chats.markdown");

        let mut extra = Map::new();
        if silent {
            extra.insert("silent".into(), json!(true));
        }
        let mut r_id = String::new();
        let mut r_jid = String::new();
        if let Some(rt) = reply_to {
            r_id = rt
                .row
                .stanza_id
                .clone()
                .or_else(|| rt.row.msg_id.clone())
                .unwrap_or_default();
            r_jid = rt.row.sender.clone();
            extra.insert("reply_target".into(), json!(rt.row.id));
            extra.insert(
                "reply_preview".into(),
                json!(crate::chats::preview_from_fields(
                    &rt.row.body,
                    &rt.row.kind,
                    rt.row.retracted,
                    rt.row.direction == 1,
                    rt.row.is_markdown,
                )),
            );
            extra.insert("reply_author".into(), json!(rt.sender_name));
        }

        if !file_infos.is_empty() {
            extra.insert(
                "file_infos".into(),
                serde_json::to_value(file_infos).unwrap_or(Value::Null),
            );
        }

        let nm = NewMessage {
            chat_id: chat.row.id,
            origin_id: Some(origin_uuid),
            msg_id: Some(msg_uuid),
            sender: bare_jid(&acc.row.jid),
            sender_jid: bare_jid(&acc.row.jid),
            direction: 1,
            timestamp: when,
            body: text.to_string(),
            is_markdown: is_md,
            kind: if text.starts_with("/me ") {
                "me"
            } else if text.is_empty() && !attachments.is_empty() {
                "file"
            } else {
                "text"
            }
            .to_string(),
            encryption: String::new(),
            reply_to: r_id,
            reply_to_jid: r_jid,
            status: message_status::PENDING,
            extra: Value::Object(extra),
            ..Default::default()
        };

        let fts = index_text(text, is_md);
        let atts = attachments.to_vec();
        let row = self
            .db
            .run(move |db| db.insert_message(&nm, &atts, Some(&fts)))
            .await?;
        let view = core
            .chats
            .reload_message(chat.row.id, row.id)
            .await?
            .ok_or_else(|| CoreError::Other("inserted message missing".into()))?;
        core.chats.show_message(chat.row.id, &view).await;
        let mut ch_row = core
            .chats
            .get(chat.row.id)
            .map(|c| c.row)
            .unwrap_or_else(|| chat.row.clone());
        ch_row.draft.clear();
        ch_row.last_read_id = ch_row.last_read_id.max(row.id);
        ch_row.unread = 0;
        ch_row.mentions = 0;
        let _ = core.chats.save(&ch_row).await;

        if let Some(mx) = core.backends.get_matrix(chat.row.account_id)
            && mx.online()
        {
            let encrypted = core.e2e.method(&chat) == "matrix_e2ee";
            let reply_id = reply_to.and_then(|r| {
                r.row
                    .stanza_id
                    .as_deref()
                    .or(r.row.msg_id.as_deref())
                    .map(str::to_string)
            });
            let thread_root = (!view.row.thread_root_id.is_empty())
                .then(|| view.row.thread_root_id.clone());
            let ev_id = mx
                .send_text(
                    &chat,
                    text,
                    reply_id.as_deref(),
                    thread_root.as_deref(),
                    encrypted,
                )
                .await?;
            let mid = view.row.id;
            let ev_c = ev_id.clone();
            let _ = self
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
            return Ok(core
                .chats
                .reload_message(chat.row.id, view.row.id)
                .await?
                .unwrap_or(view));
        }

        if let Some(sess) = core.sessions.get(chat.row.account_id)
            && sess.online()
        {
            self.transmit(&sess, &chat, &view, file_infos, reply_to, silent)
                .await?;
            return Ok(core
                .chats
                .reload_message(chat.row.id, view.row.id)
                .await?
                .unwrap_or(view));
        }
        Ok(view)
    }

    pub fn build_stanza(
        &self,
        session: &AccountSession,
        chat: &ChatRuntime,
        view: &MessageView,
        file_infos: &[stanzas::FileInfo],
        reply_to: Option<&MessageView>,
        silent: bool,
    ) -> Element {
        let mtype = if chat.is_group() { "groupchat" } else { "chat" };
        let mut msg = session.new_message(&chat.row.jid, mtype, view.row.msg_id.as_deref());
        if let Some(ref oid) = view.row.origin_id {
            stanzas::add_origin_id(&mut msg, oid);
        }

        let mut body_text = view.row.body.clone();
        if let Some(rt) = reply_to
            && !view.row.reply_to.is_empty()
        {
            let quote: String = rt
                .row
                .body
                .lines()
                .map(|l| format!("> {l}"))
                .collect::<Vec<_>>()
                .join("\n");
            let prefix = if quote.is_empty() {
                String::new()
            } else {
                let p = format!("{quote}\n");
                body_text = format!("{p}{body_text}");
                p
            };
            stanzas::add_reply(&mut msg, &view.row.reply_to_jid, &view.row.reply_to, &prefix);
        }

        // Append attachment share URL(s) to the wire <body> (matching Python Ward's
        // `url if not msg.body else f"{msg.body}\n{url}"`) so both SFS and non-SFS
        // clients can retrieve the file, while keeping the local DB body clean.
        for fi in file_infos {
            if !fi.url.is_empty() && !body_text.contains(&fi.url) {
                if body_text.is_empty() {
                    body_text = fi.url.clone();
                } else {
                    body_text.push('\n');
                    body_text.push_str(&fi.url);
                }
            }
        }

        stanzas::set_body(&mut msg, &body_text);
        if view.row.is_markdown {
            stanzas::add_markdown_flag(&mut msg);
        }
        if silent {
            stanzas::add_silent(&mut msg);
        }
        for fi in file_infos {
            if !fi.encrypted {
                stanzas::add_oob(&mut msg, &fi.url, &fi.desc);
                stanzas::add_file_sharing(&mut msg, fi, "inline");
            }
        }
        let is_saved = chat.row.jid == bare_jid(&session.jid());
        if !chat.is_group() && !is_saved {
            stanzas::add_receipt_request(&mut msg);
        }
        stanzas::add_markable(&mut msg);
        if self
            .core()
            .is_some_and(|c| c.settings.get_bool("chats.send_typing"))
        {
            stanzas::add_chat_state(&mut msg, ChatState::Active);
        }
        stanzas::add_hint(&mut msg, "store");
        msg
    }

    async fn transmit(
        &self,
        session: &AccountSession,
        chat: &ChatRuntime,
        view: &MessageView,
        file_infos: &[stanzas::FileInfo],
        reply_to: Option<&MessageView>,
        silent: bool,
    ) -> Result<()> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let chat = core
            .chats
            .get(chat.row.id)
            .unwrap_or_else(|| chat.clone());
        let raw = self.build_stanza(session, &chat, view, file_infos, reply_to, silent);
        match core.e2e.encrypt(session, &chat, &raw).await {
            Ok((stanza, enc)) => {
                if let Err(e) = session.send_stanza_async(stanza).await {
                    self.fail_message(chat.row.id, view.row.id, &e.to_string())
                        .await;
                    return Err(e);
                }
                let mid = view.row.id;
                let extra_c = view.row.extra.clone();
                let enc_c = enc.clone();
                let _ = self
                    .db
                    .run(move |db| {
                        db.update_message_delivery(mid, &enc_c, message_status::SENT, "", &extra_c)
                    })
                    .await;
                if let Ok(Some(updated)) = core.chats.reload_message(chat.row.id, view.row.id).await
                {
                    core.emit(CoreEvent::MessageUpdated(updated.row));
                }
                Ok(())
            }
            Err(CoreError::OnlyThisDevice) => {
                let mid = view.row.id;
                let mut extra_c = view.row.extra.clone();
                if let Some(obj) = extra_c.as_object_mut() {
                    obj.remove("outbox");
                    obj.insert("local_only".into(), json!(true));
                }
                let enc_name = if core.e2e.method(&chat) == "pq" {
                    "pq"
                } else {
                    "omemo2"
                };
                let _ = self
                    .db
                    .run(move |db| {
                        db.update_message_delivery(
                            mid,
                            enc_name,
                            message_status::SENT,
                            "",
                            &extra_c,
                        )
                    })
                    .await;
                if let Ok(Some(updated)) = core.chats.reload_message(chat.row.id, view.row.id).await
                {
                    core.emit(CoreEvent::MessageUpdated(updated.row));
                }
                Ok(())
            }
            Err(e) => {
                let reason = e.to_string();
                self.fail_message(chat.row.id, view.row.id, &reason).await;
                Err(e)
            }
        }
    }

    async fn fail_message(&self, chat_id: i64, message_id: i64, reason: &str) {
        let r = reason.to_string();
        let _ = self
            .db
            .run(move |db| db.update_message_status(message_id, message_status::FAILED, &r))
            .await;
        if let Some(core) = self.core() {
            if let Ok(Some(updated)) = core.chats.reload_message(chat_id, message_id).await {
                core.emit(CoreEvent::MessageUpdated(updated.row));
            }
            core.emit(CoreEvent::SendFailed {
                chat_id,
                message_id,
                reason: reason.to_string(),
            });
        }
    }

    pub async fn retry(&self, chat_id: i64, message_id: i64) -> Result<()> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let chat = core
            .chats
            .get(chat_id)
            .ok_or(CoreError::ChatNotFound(chat_id))?;
        let view = core
            .chats
            .reload_message(chat_id, message_id)
            .await?
            .ok_or_else(|| CoreError::Other("message not found".into()))?;
        let session = core
            .sessions
            .get(chat.row.account_id)
            .ok_or_else(|| CoreError::NotConnected("account offline".into()))?;
        let (silent, file_infos) = extract_outbox_meta(&view);
        self.transmit(&session, &chat, &view, &file_infos, None, silent)
            .await
    }

    pub async fn flush_outbox(&self, session: &AccountSession) {
        let Some(core) = self.core() else {
            return;
        };
        let aid = session.account_id;
        let Ok(rows) = self.db.run(move |db| db.list_outbox_messages(aid)).await else {
            return;
        };
        for row in rows {
            if let Some(chat) = core.chats.get(row.chat_id)
                && let Ok(Some(view)) = core.chats.reload_message(row.chat_id, row.id).await
            {
                let (silent, file_infos) = extract_outbox_meta(&view);
                let _ = self
                    .transmit(session, &chat, &view, &file_infos, None, silent)
                    .await;
            }
        }
    }

    // ------------------------------------------------------------------ Edits, Checkbox Sync, Retractions, Reactions

    pub async fn correct(&self, chat: &ChatRuntime, msg: &MessageView, new_text: &str) -> Result<()> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let chat = core
            .chats
            .get(chat.row.id)
            .unwrap_or_else(|| chat.clone());
        let target_id = msg
            .row
            .msg_id
            .clone()
            .or_else(|| msg.row.origin_id.clone())
            .ok_or_else(|| CoreError::Other("message has no ID to correct".into()))?;
        let is_md = core.settings.get_bool("chats.markdown");
        if let Some(mx) = core.backends.get_matrix(chat.row.account_id)
            && mx.online()
        {
            let encrypted = core.e2e.method(&chat) == "matrix_e2ee";
            mx.send_edit(&chat, &target_id, new_text, encrypted).await?;
        } else if let Some(sess) = core.sessions.get(chat.row.account_id)
            && sess.online()
        {
            let mtype = if chat.is_group() { "groupchat" } else { "chat" };
            let sid = Uuid::new_v4().to_string();
            let mut st = sess.new_message(&chat.row.jid, mtype, Some(&sid));
            stanzas::add_origin_id(&mut st, &sid);
            stanzas::set_body(&mut st, new_text);
            stanzas::add_correction(&mut st, &target_id);
            if is_md {
                stanzas::add_markdown_flag(&mut st);
            }
            stanzas::add_hint(&mut st, "store");
            match core.e2e.encrypt(&sess, &chat, &st).await {
                Ok((out, _)) => sess.send_stanza_async(out).await?,
                Err(CoreError::OnlyThisDevice) => {}
                Err(e) => return Err(e),
            }
        }

        let fts = index_text(new_text, is_md);
        let mid = msg.row.id;
        let body_c = new_text.to_string();
        self.db
            .run(move |db| db.apply_correction(mid, &body_c, is_md, Some(&fts)))
            .await?;
        if let Ok(Some(updated)) = core.chats.reload_message(chat.row.id, msg.row.id).await {
            core.emit(CoreEvent::MessageUpdated(updated.row));
        }
        Ok(())
    }

    /// Clickable task-list checkbox sync: toggles the `checkbox_index`-th `- [ ]` / `- [x]`
    /// item in `body`, persists the correction locally, and sends XEP-0308 correction when outgoing & online.
    pub async fn toggle_task_checkbox(
        &self,
        chat_id: i64,
        message_id: i64,
        checkbox_index: usize,
    ) -> Result<MessageView> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let chat = core
            .chats
            .get(chat_id)
            .ok_or(CoreError::ChatNotFound(chat_id))?;
        let msg = core
            .chats
            .reload_message(chat_id, message_id)
            .await?
            .ok_or_else(|| CoreError::Other("message not found".into()))?;
        let Some(new_body) = toggle_markdown_checkbox(&msg.row.body, checkbox_index) else {
            return Err(CoreError::Other(format!(
                "task checkbox index {checkbox_index} not found"
            )));
        };

        if msg.row.direction == 1 {
            self.correct(&chat, &msg, &new_body).await?;
        } else {
            let is_md = msg.row.is_markdown;
            let fts = index_text(&new_body, is_md);
            self.db
                .run(move |db| db.apply_correction(message_id, &new_body, is_md, Some(&fts)))
                .await?;
            if let Some(updated) = core.chats.reload_message(chat_id, message_id).await? {
                core.emit(CoreEvent::MessageUpdated(updated.row.clone()));
                return Ok(updated);
            }
        }
        core.chats
            .reload_message(chat_id, message_id)
            .await?
            .ok_or_else(|| CoreError::Other("message missing after toggle".into()))
    }

    pub async fn retract(&self, chat: &ChatRuntime, msg: &MessageView) -> Result<()> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let chat = core
            .chats
            .get(chat.row.id)
            .unwrap_or_else(|| chat.clone());
        let target_id = if chat.is_group() {
            msg.row
                .stanza_id
                .clone()
                .or_else(|| msg.row.origin_id.clone())
                .or_else(|| msg.row.msg_id.clone())
        } else {
            msg.row
                .origin_id
                .clone()
                .or_else(|| msg.row.msg_id.clone())
        }
        .ok_or_else(|| CoreError::Other("message has no ID to retract".into()))?;
        if let Some(mx) = core.backends.get_matrix(chat.row.account_id)
            && mx.online()
        {
            mx.redact(&chat.row.jid, &target_id, None).await?;
        } else if let Some(sess) = core.sessions.get(chat.row.account_id)
            && sess.online()
        {
            let mtype = if chat.is_group() { "groupchat" } else { "chat" };
            let sid = Uuid::new_v4().to_string();
            let mut st = sess.new_message(&chat.row.jid, mtype, Some(&sid));
            stanzas::add_origin_id(&mut st, &sid);
            stanzas::add_retraction(&mut st, &target_id);
            match core.e2e.encrypt(&sess, &chat, &st).await {
                Ok((out, _)) => sess.send_stanza_async(out).await?,
                Err(CoreError::OnlyThisDevice) => {}
                Err(e) => return Err(e),
            }
        }
        let mid = msg.row.id;
        let paths = self.db.run(move |db| db.retract_message(mid, 1, None)).await?;
        for p in paths {
            core.files.forget(&p);
        }
        if let Ok(Some(updated)) = core.chats.reload_message(chat.row.id, msg.row.id).await {
            core.emit(CoreEvent::MessageUpdated(updated.row));
        }
        Ok(())
    }

    pub async fn react(&self, chat: &ChatRuntime, msg: &MessageView, emoji: &str) -> Result<()> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let chat = &core
            .chats
            .get(chat.row.id)
            .unwrap_or_else(|| chat.clone());
        let Some(acc) = core.accounts.get(chat.row.account_id) else {
            return Err(CoreError::AccountNotFound(chat.row.account_id));
        };
        let own = bare_jid(&acc.row.jid);
        let target_id = if chat.is_group() {
            msg.row.stanza_id.clone().or_else(|| msg.row.msg_id.clone())
        } else {
            msg.row.msg_id.clone().or_else(|| msg.row.origin_id.clone())
        }
        .ok_or_else(|| CoreError::Other("message has no ID to react to".into()))?;

        let mut mine: Vec<String> = msg
            .reactions
            .iter()
            .filter(|r| r.includes_me)
            .map(|r| r.emoji.clone())
            .collect();
        let removing = if let Some(pos) = mine.iter().position(|e| e == emoji) {
            mine.remove(pos);
            true
        } else {
            mine.push(emoji.to_string());
            false
        };

        let ts = timestamp_ms();
        if let Some(mx) = core.backends.get_matrix(chat.row.account_id)
            && mx.online()
        {
            if removing {
                mx.retract_reaction(chat.row.id, msg.row.id, &chat.row.jid, &target_id, &own, emoji)
                    .await?;
            } else {
                match mx.send_reaction(&chat.row.jid, &target_id, emoji).await {
                    Ok(react_ev_id) if !react_ev_id.is_empty() => {
                        let cid = chat.row.id;
                        let mid = msg.row.id;
                        let own_c = own.clone();
                        let em_c = emoji.to_string();
                        self.db
                            .run(move |db| {
                                db.record_matrix_reaction_event(
                                    cid,
                                    mid,
                                    &react_ev_id,
                                    &own_c,
                                    &em_c,
                                    ts,
                                )
                            })
                            .await?;
                    }
                    Ok(_) => {}
                    Err(CoreError::Matrix(ward_matrix::MatrixError::Api {
                        ref errcode,
                        ..
                    })) if errcode == "M_DUPLICATE_ANNOTATION" => {
                        if let Ok(ids) = mx
                            .find_own_reaction_event_ids(&chat.row.jid, &target_id, emoji)
                            .await
                        {
                            let cid = chat.row.id;
                            let mid = msg.row.id;
                            let own_c = own.clone();
                            let em_c = emoji.to_string();
                            let _ = self
                                .db
                                .run(move |db| {
                                    for rid in ids {
                                        db.record_matrix_reaction_event(
                                            cid, mid, &rid, &own_c, &em_c, ts,
                                        )?;
                                    }
                                    Ok(())
                                })
                                .await;
                        }
                    }
                    Err(e) => return Err(e),
                }
            }
        } else if let Some(sess) = core.sessions.get(chat.row.account_id)
            && sess.online()
        {
            let mtype = if chat.is_group() { "groupchat" } else { "chat" };
            let sid = Uuid::new_v4().to_string();
            let mut st = sess.new_message(&chat.row.jid, mtype, Some(&sid));
            stanzas::add_origin_id(&mut st, &sid);
            stanzas::add_reactions(&mut st, &target_id, &mine);
            match core.e2e.encrypt(&sess, chat, &st).await {
                Ok((out, _)) => sess.send_stanza_async(out).await?,
                Err(CoreError::OnlyThisDevice) => {}
                Err(e) => return Err(e),
            }
        }

        let mid = msg.row.id;
        let own_c = own.clone();
        let mine_c = mine.clone();
        self.db
            .run(move |db| db.set_reactions(mid, &own_c, &mine_c, ts))
            .await?;
        if let Ok(Some(updated)) = core.chats.reload_message(chat.row.id, msg.row.id).await {
            core.emit(CoreEvent::MessageUpdated(updated.row));
        }
        Ok(())
    }

    // ------------------------------------------------------------------ Incoming Side-Effects & Pending Ops

    async fn apply_correction(&self, chat: &ChatRuntime, inc: &IncomingMessage, sender: &str) {
        let new_body = inc.pm.display_body();
        let target_ref = inc.pm.correction_of.clone();
        let cid = chat.row.id;
        let s_c = sender.to_string();
        let tr_c = target_ref.clone();
        if let Ok(Some(row)) = self
            .db
            .run(move |db| db.find_message_by_ref(cid, &tr_c, Some(&s_c), None))
            .await
        {
            let fts = index_text(&new_body, inc.pm.markdown);
            let md = inc.pm.markdown;
            let nb = new_body;
            let rid = row.id;
            if self
                .db
                .run(move |db| db.apply_correction(rid, &nb, md, Some(&fts)))
                .await
                .is_ok()
                && let Some(core) = self.core()
                && let Ok(Some(updated)) = core.chats.reload_message(chat.row.id, row.id).await
            {
                core.emit(CoreEvent::MessageUpdated(updated.row));
            }
        } else {
            let payload = json!({
                "sender": sender,
                "body": new_body,
                "markdown": inc.pm.markdown,
            });
            let _ = self
                .db
                .run(move |db| db.insert_pending_op(cid, &target_ref, "correction", &payload))
                .await;
        }
    }

    async fn apply_retraction(&self, chat: &ChatRuntime, target_ref: &str, sender: &str, how: i32) {
        let cid = chat.row.id;
        let tr_c = target_ref.to_string();
        let s_c = sender.to_string();
        if let Ok(Some(row)) = self
            .db
            .run(move |db| {
                let sf = if how == 1 { Some(s_c.as_str()) } else { None };
                db.find_message_by_ref(cid, &tr_c, sf, None)
            })
            .await
        {
            let patch = (how == 3).then(|| {
                let mut m = Map::new();
                m.insert("moderated_by".into(), json!(sender));
                m
            });
            let rid = row.id;
            if let Ok(paths) = self
                .db
                .run(move |db| db.retract_message(rid, how, patch.as_ref()))
                .await
                && let Some(core) = self.core()
            {
                for p in paths {
                    core.files.forget(&p);
                }
                if let Ok(Some(updated)) = core.chats.reload_message(chat.row.id, row.id).await {
                    core.emit(CoreEvent::MessageUpdated(updated.row));
                }
            }
        } else {
            let tr2 = target_ref.to_string();
            let payload = json!({"sender": sender, "how": how});
            let _ = self
                .db
                .run(move |db| db.insert_pending_op(cid, &tr2, "retraction", &payload))
                .await;
        }
    }

    async fn apply_reactions(
        &self,
        chat: &ChatRuntime,
        target_ref: &str,
        sender: &str,
        emojis: &[String],
        when: i64,
    ) {
        let cid = chat.row.id;
        let tr_c = target_ref.to_string();
        if let Ok(Some(row)) = self
            .db
            .run(move |db| db.find_message_by_ref(cid, &tr_c, None, None))
            .await
        {
            let rid = row.id;
            let s_c = sender.to_string();
            let em_c = emojis.to_vec();
            let _ = self
                .db
                .run(move |db| db.set_reactions(rid, &s_c, &em_c, when))
                .await;
            if let Some(core) = self.core()
                && let Ok(Some(updated)) = core.chats.reload_message(chat.row.id, row.id).await
            {
                core.emit(CoreEvent::MessageUpdated(updated.row));
            }
        } else {
            let tr2 = target_ref.to_string();
            let payload = json!({"sender": sender, "emojis": emojis, "when": when});
            let _ = self
                .db
                .run(move |db| db.insert_pending_op(cid, &tr2, "reactions", &payload))
                .await;
        }
    }

    async fn apply_pending(&self, chat: &ChatRuntime, view: &mut MessageView) {
        let mut refs: Vec<String> = Vec::new();
        if let Some(ref s) = view.row.stanza_id {
            refs.push(s.clone());
        }
        if let Some(ref o) = view.row.origin_id {
            refs.push(o.clone());
        }
        if let Some(ref m) = view.row.msg_id {
            refs.push(m.clone());
        }
        if refs.is_empty() {
            return;
        }
        let cid = chat.row.id;
        let Ok(ops) = self
            .db
            .run(move |db| {
                let r: Vec<&str> = refs.iter().map(String::as_str).collect();
                db.take_pending_ops(cid, &r)
            })
            .await
        else {
            return;
        };
        if ops.is_empty() {
            return;
        }
        for op in ops {
            self.apply_one_pending_op(chat, view.row.id, &op).await;
        }
        if let Some(core) = self.core()
            && let Ok(Some(reloaded)) = core.chats.reload_message(chat.row.id, view.row.id).await
        {
            *view = reloaded;
        }
    }

    async fn apply_one_pending_op(&self, _chat: &ChatRuntime, mid: i64, op: &PendingOpRow) {
        match op.kind.as_str() {
            "reactions" => {
                let sender = op
                    .payload
                    .get("sender")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let emojis: Vec<String> = op
                    .payload
                    .get("emojis")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let when = op
                    .payload
                    .get("when")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(op.timestamp);
                let _ = self
                    .db
                    .run(move |db| db.set_reactions(mid, &sender, &emojis, when))
                    .await;
            }
            "retraction" => {
                let how = op
                    .payload
                    .get("how")
                    .and_then(|v| v.as_i64())
                    .unwrap_or(2) as i32;
                let patch = (how == 3).then(|| {
                    let sender = op
                        .payload
                        .get("sender")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    let mut m = Map::new();
                    m.insert("moderated_by".into(), json!(sender));
                    m
                });
                if let Ok(paths) = self
                    .db
                    .run(move |db| db.retract_message(mid, how, patch.as_ref()))
                    .await
                    && let Some(core) = self.core()
                {
                    for p in paths {
                        core.files.forget(&p);
                    }
                }
            }
            "correction" => {
                let body = op
                    .payload
                    .get("body")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let md = op
                    .payload
                    .get("markdown")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let fts = index_text(&body, md);
                let _ = self
                    .db
                    .run(move |db| db.apply_correction(mid, &body, md, Some(&fts)))
                    .await;
            }
            _ => {}
        }
    }

    async fn mark_status(&self, chat: &ChatRuntime, target_ref: &str, new_status: i32) {
        let cid = chat.row.id;
        let tr_c = target_ref.to_string();
        if let Ok(Some(row)) = self
            .db
            .run(move |db| db.find_message_by_ref(cid, &tr_c, None, Some(1)))
            .await
            && row.status < new_status
        {
            let rid = row.id;
            if self
                .db
                .run(move |db| db.update_message_status(rid, new_status, ""))
                .await
                .is_ok()
                && let Some(core) = self.core()
                && let Ok(Some(updated)) = core.chats.reload_message(chat.row.id, row.id).await
            {
                core.emit(CoreEvent::MessageUpdated(updated.row));
            }
        }
    }

    async fn mark_read_by_peer(&self, chat: &ChatRuntime, target_ref: &str) {
        let cid = chat.row.id;
        let tr_c = target_ref.to_string();
        if let Ok(Some(row)) = self
            .db
            .run(move |db| db.find_message_by_ref(cid, &tr_c, None, Some(1)))
            .await
        {
            let ts = row.timestamp;
            if let Ok(changed_ids) = self
                .db
                .run(move |db| db.mark_outgoing_read_up_to(cid, ts))
                .await
                && let Some(core) = self.core()
            {
                for mid in changed_ids {
                    if let Ok(Some(updated)) = core.chats.reload_message(chat.row.id, mid).await {
                        core.emit(CoreEvent::MessageUpdated(updated.row));
                    }
                }
            }
        }
    }

    async fn read_up_to(&self, chat: &ChatRuntime, target_ref: &str) {
        let Some(core) = self.core() else {
            return;
        };
        let cid = chat.row.id;
        let tr_c = target_ref.to_string();
        if let Ok(Some(row)) = self
            .db
            .run(move |db| db.find_message_by_ref(cid, &tr_c, None, None))
            .await
            && let Some(mut ch) = core.chats.get(chat.row.id)
        {
            ch.row.last_read_id = ch.row.last_read_id.max(row.id);
            ch.row.unread = 0;
            ch.row.mentions = 0;
            let _ = core.chats.save(&ch.row).await;
            core.emit(CoreEvent::UnreadChanged);
        }
    }

    pub async fn mark_read(&self, chat_id: i64) -> Result<()> {
        let Some(core) = self.core() else {
            return Ok(());
        };
        let Some(mut chat) = core.chats.get(chat_id) else {
            return Ok(());
        };
        let latest = self
            .db
            .run(move |db| db.latest_message_id(chat_id))
            .await
            .unwrap_or(0);
        chat.row.last_read_id = chat.row.last_read_id.max(latest);
        chat.row.unread = 0;
        chat.row.mentions = 0;
        core.chats.save(&chat.row).await?;
        core.emit(CoreEvent::UnreadChanged);
        core.notifier.chat_read(chat_id);

        if let Some(mx) = core.backends.get_matrix(chat.row.account_id)
            && mx.online()
            && let Ok(Some(row)) = self.db.run(move |db| db.get_message(latest)).await
            && let Some(ev_id) = row.stanza_id.as_deref().or(row.msg_id.as_deref())
        {
            let _ = mx.mark_read(&chat.row.jid, ev_id).await;
        }

        if let Some(sess) = core.sessions.get(chat.row.account_id)
            && sess.online()
            && let Ok(Some(row)) = self.db.run(move |db| db.get_message(latest)).await
        {
            let already_sent = chat
                .row
                .options
                .get("marker_sent")
                .and_then(|v| v.as_i64())
                == Some(row.id);
            if already_sent {
                return Ok(());
            }
            let _ = core
                .chats
                .set_option(chat_id, "marker_sent", json!(row.id))
                .await;
            let marker_id = if chat.is_group() {
                row.stanza_id.clone()
            } else {
                row.msg_id.clone().or_else(|| row.stanza_id.clone())
            }
            .unwrap_or_default();
            let is_saved = chat.row.jid == bare_jid(&sess.jid());
            if core.settings.get_bool("chats.send_markers")
                && !chat.row.is_request
                && !is_saved
                && !marker_id.is_empty()
                && row.direction == 0
            {
                let mtype = if chat.is_group() { "groupchat" } else { "chat" };
                let mut m = sess.new_message(&chat.row.jid, mtype, None);
                m.add_child(
                    Element::new("displayed", stanzas::NS_MARKERS).with_attr("id", &marker_id),
                );
                m.add_child(Element::new("store", NS_HINTS));
                if let Ok((out, _)) = core.e2e.encrypt(&sess, &chat, &m).await {
                    let _ = sess.send_stanza_async(out).await;
                }
            }
            if let Some(sid_val) = row.stanza_id.as_deref().filter(|s| !s.is_empty()) {
                let mut mds = Element::new("displayed", NS_MDS);
                let mut f = Element::new("forwarded", stanzas::NS_FORWARD);
                let sid = Element::new("stanza-id", stanzas::NS_SID)
                    .with_attr("id", sid_val)
                    .with_attr(
                        "by",
                        if chat.is_group() {
                            chat.row.jid.clone()
                        } else {
                            bare_jid(&sess.jid())
                        },
                    );
                f.add_child(sid);
                mds.add_child(f);
                let opts = whitelist_publish_options();
                let _ = Pep::publish(&sess, NS_MDS, mds, Some(&chat.row.jid), Some(&opts)).await;
            }
        }
        Ok(())
    }

    async fn on_mds(&self, session: &AccountSession, items: &[pep::PepItem]) {
        let Some(core) = self.core() else {
            return;
        };
        for it in items {
            let jid = bare_jid(&it.id);
            if let Some(p) = &it.payload
                && let Some(fwd) = p.child("forwarded", stanzas::NS_FORWARD)
                && let Some(sid_el) = fwd.child("stanza-id", stanzas::NS_SID)
                && let Some(sid) = sid_el.attr("id")
                && let Some(chat) = core
                    .chats
                    .find(session.account_id, &jid, "chat")
                    .or_else(|| core.chats.find(session.account_id, &jid, "groupchat"))
            {
                self.read_up_to(&chat, sid).await;
            }
        }
    }

    // ------------------------------------------------------------------ Chat States & Error/Ack

    async fn send_chat_state_stanza(&self, chat_id: i64, state: &str) {
        let Some(core) = self.core() else {
            return;
        };
        let Some(chat) = core.chats.get(chat_id) else {
            return;
        };
        self.sent_state
            .write()
            .unwrap()
            .insert(chat_id, state.to_string());
        if let Some(mx) = core.backends.get_matrix(chat.row.account_id)
            && mx.online()
            && core.settings.get_bool("chats.send_typing")
        {
            let _ = mx.send_typing(&chat.row.jid, state == "composing").await;
            return;
        }
        if let Some(sess) = core.sessions.get(chat.row.account_id)
            && sess.online()
            && core.settings.get_bool("chats.send_typing")
        {
            if chat.is_group() && !chat.joined {
                return;
            }
            if !chat.is_group()
                && !core
                    .roster
                    .contacts
                    .get(chat.row.account_id, &chat.row.jid)
                    .is_some_and(|c| c.sees_us() && !c.row.blocked)
            {
                return;
            }
            let mtype = if chat.is_group() { "groupchat" } else { "chat" };
            let mut m = sess.new_message(&chat.row.jid, mtype, None);
            m.add_child(Element::new(state, stanzas::NS_CHATSTATES));
            m.add_child(Element::new("no-store", NS_HINTS));
            let _ = sess.send_stanza_async(m).await;
        }
    }

    pub async fn set_chat_state(&self, chat_id: i64, state: &str, force: bool) {
        let same = self
            .sent_state
            .read()
            .unwrap()
            .get(&chat_id)
            .map(String::as_str)
            == Some(state);
        if !force && same {
            return;
        }
        if let Some(h) = self.own_state_timers.lock().await.remove(&chat_id) {
            h.abort();
        }
        if state == "composing"
            && let Some(core) = self.core()
        {
            let weak = self.core.clone();
            if let Some(h) = core.spawn_handle(async move {
                tokio::time::sleep(CHATSTATE_IDLE_PAUSE).await;
                if let Some(c) = weak.upgrade() {
                    c.messaging.send_chat_state_stanza(chat_id, "paused").await;
                }
            }) {
                self.own_state_timers.lock().await.insert(chat_id, h);
            }
        }
        self.send_chat_state_stanza(chat_id, state).await;
    }

    async fn on_typing(&self, chat: &ChatRuntime, who: &str, state: ChatState) {
        let Some(core) = self.core() else {
            return;
        };
        let key = (chat.row.id, who.to_string());
        if let Some(h) = self.typing_timers.lock().await.remove(&key) {
            h.abort();
        }
        if state == ChatState::Composing {
            core.chats.set_typing(chat.row.id, who);
            let weak = self.core.clone();
            let chat_id = chat.row.id;
            if let Some(h) = core.spawn_handle(async move {
                tokio::time::sleep(TYPING_TIMEOUT).await;
                if let Some(c) = weak.upgrade() {
                    c.chats.set_typing(chat_id, "");
                }
            }) {
                self.typing_timers.lock().await.insert(key, h);
            }
        } else {
            core.chats.set_typing(chat.row.id, "");
        }
    }

    async fn clear_typing(&self, chat_id: i64) {
        self.typing_timers.lock().await.retain(|(cid, _), h| {
            if *cid == chat_id {
                h.abort();
                false
            } else {
                true
            }
        });
        if let Some(core) = self.core() {
            core.chats.set_typing(chat_id, "");
        }
    }

    pub async fn on_acked(&self, account_id: i64, msg_id: &str) {
        let Some(core) = self.core() else {
            return;
        };
        for chat in core.chats.for_account(account_id) {
            let cid = chat.row.id;
            let mid_c = msg_id.to_string();
            if let Ok(Some(row)) = self
                .db
                .run(move |db| db.find_message_by_ref(cid, &mid_c, None, Some(1)))
                .await
                && row.status < message_status::SENT
            {
                let rid = row.id;
                let _ = self
                    .db
                    .run(move |db| db.update_message_status(rid, message_status::SENT, ""))
                    .await;
                if let Ok(Some(updated)) = core.chats.reload_message(chat.row.id, row.id).await {
                    core.emit(CoreEvent::MessageUpdated(updated.row));
                }
                break;
            }
        }
    }

    async fn on_error(&self, account_id: i64, pm: &ParsedMessage) {
        let Some(core) = self.core() else {
            return;
        };
        let Some((ref cond, ref text)) = pm.error else {
            return;
        };
        let reason = if text.is_empty() {
            cond.clone()
        } else {
            format!("{cond}: {text}")
        };
        let peer = bare_jid(&pm.from_jid);
        if let Some(chat) = core
            .chats
            .find(account_id, &peer, "chat")
            .or_else(|| core.chats.find(account_id, &peer, "groupchat"))
            && !pm.id.is_empty()
        {
            let cid = chat.row.id;
            let id_c = pm.id.clone();
            if let Ok(Some(row)) = self
                .db
                .run(move |db| db.find_message_by_ref(cid, &id_c, None, Some(1)))
                .await
            {
                self.fail_message(chat.row.id, row.id, &reason).await;
            }
        }
    }

    pub fn shutdown(&self) {
        self.persist_scheduled();
    }
}

/// Toggle the `index`-th Markdown task-list checkbox (`- [ ]`, `* [x]`, `+ [X]`) in `body`.
pub fn toggle_markdown_checkbox(body: &str, target_idx: usize) -> Option<String> {
    let mut current = 0usize;
    let mut lines: Vec<String> = Vec::new();
    let mut toggled = false;

    for line in body.split_inclusive('\n') {
        let trimmed = line.trim_start();
        let leading = line.len() - trimmed.len();
        if !toggled
            && (trimmed.starts_with("- [ ] ")
                || trimmed.starts_with("- [x] ")
                || trimmed.starts_with("- [X] ")
                || trimmed.starts_with("* [ ] ")
                || trimmed.starts_with("* [x] ")
                || trimmed.starts_with("* [X] ")
                || trimmed.starts_with("+ [ ] ")
                || trimmed.starts_with("+ [x] ")
                || trimmed.starts_with("+ [X] "))
        {
            if current == target_idx {
                let bullet = &trimmed[..1];
                let checked = trimmed.as_bytes()[3] != b' ';
                let rest = &trimmed[6..];
                let mark = if checked { " " } else { "x" };
                lines.push(format!("{}{} [{}] {}", &line[..leading], bullet, mark, rest));
                toggled = true;
                continue;
            }
            current += 1;
        }
        lines.push(line.to_string());
    }

    toggled.then(|| lines.concat())
}

fn find_jmi_element(el: &Element) -> Option<Element> {
    for name in ["propose", "retract", "accept", "proceed", "reject", "finish", "ringing"] {
        if let Some(c) = el.child(name, NS_JMI) {
            return Some(c.clone());
        }
    }
    None
}

fn build_incoming_attachments(pm: &ParsedMessage, body: &mut String) -> Vec<NewAttachment> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();

    for fi in &pm.files {
        if fi.url.is_empty() || !seen.insert(fi.url.clone()) {
            continue;
        }
        let (aes_key, aes_iv) = if fi.url.starts_with("aesgcm://")
            && let Some(parsed) = ward_xmpp::uri::parse_aesgcm(&fi.url)
        {
            (hex::encode(parsed.key), hex::encode(parsed.iv))
        } else {
            (String::new(), String::new())
        };
        out.push(NewAttachment {
            url: fi.url.clone(),
            aes_key,
            aes_iv,
            name: fi.name.clone(),
            mime: fi.mime.clone(),
            size: fi.size.map(|s| s as i64),
            width: fi.width.map(|w| w as i32),
            height: fi.height.map(|h| h as i32),
            duration: fi.duration.map(|d| d as i32),
            sha256: fi.sha256.clone(),
            local_path: String::new(),
            thumbnail: String::new(),
            state: "remote".to_string(),
        });
    }

    for (url, desc) in &pm.oob {
        if url.is_empty() || !seen.insert(url.clone()) {
            continue;
        }
        let (aes_key, aes_iv) = if url.starts_with("aesgcm://")
            && let Some(parsed) = ward_xmpp::uri::parse_aesgcm(url)
        {
            (hex::encode(parsed.key), hex::encode(parsed.iv))
        } else {
            (String::new(), String::new())
        };
        let name = if !desc.is_empty() {
            desc.clone()
        } else {
            url.split('#')
                .next()
                .and_then(|u| u.split('?').next())
                .and_then(|u| u.rsplit('/').next())
                .filter(|s| !s.is_empty())
                .unwrap_or("file")
                .to_string()
        };
        out.push(NewAttachment {
            url: url.clone(),
            aes_key,
            aes_iv,
            name,
            state: "remote".to_string(),
            ..Default::default()
        });
    }

    // Pull any `aesgcm://` links out of the body (even when accompanied by a caption),
    // matching Python Ward's `ChatService._body_aesgcm`.
    if body.to_ascii_lowercase().contains("aesgcm://") {
        let mut kept: Vec<String> = Vec::new();
        for line in body.lines() {
            let mut rest = line.to_string();
            for token in line.split_whitespace() {
                let url = token.trim_end_matches(|c: char| ".,;:!?)]}'\"".contains(c));
                if !url.to_ascii_lowercase().starts_with("aesgcm://") {
                    continue;
                }
                let Some(parsed) = ward_xmpp::uri::parse_aesgcm(url) else {
                    continue;
                };
                rest = rest.replacen(url, "", 1);
                if seen.insert(url.to_string()) {
                    let mut name = parsed
                        .https_url
                        .split('?')
                        .next()
                        .and_then(|u| u.rsplit('/').next())
                        .unwrap_or("file")
                        .to_string();
                    if name.to_ascii_lowercase().ends_with(".enc") {
                        name.truncate(name.len() - 4);
                        if let Some(prev) = kept.last().map(|s| s.trim().to_string())
                            && !prev.is_empty()
                            && prev.len() <= 200
                        {
                            name = prev;
                            kept.pop();
                        }
                    }
                    if name.is_empty() {
                        name = "file".to_string();
                    }
                    out.push(NewAttachment {
                        url: url.to_string(),
                        aes_key: hex::encode(parsed.key),
                        aes_iv: hex::encode(parsed.iv),
                        name,
                        state: "remote".to_string(),
                        ..Default::default()
                    });
                }
            }
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                kept.push(trimmed.to_string());
            }
        }
        *body = kept.join("\n").trim().to_string();
    }

    // Strip any remaining bare attachment URLs (from SFS or OOB) from the body
    // so the bubble doesn't render the raw upload link above the media preview.
    if !seen.is_empty() && !body.is_empty() {
        let kept: Vec<&str> = body
            .lines()
            .filter(|line| !seen.contains(line.trim()))
            .collect();
        *body = kept.join("\n").trim().to_string();
    }

    // Fill in guessed MIME types when missing.
    for att in &mut out {
        if att.mime.is_empty() {
            let hint = if !att.name.is_empty() {
                att.name.as_str()
            } else {
                att.url.split('#').next().unwrap_or(&att.url)
            };
            att.mime = crate::files::guess_mime(std::path::Path::new(hint));
        }
    }

    out
}

/// Extract `(silent, file_infos)` metadata stored in `extra` for queued/retried outgoing messages.
fn extract_outbox_meta(view: &MessageView) -> (bool, Vec<stanzas::FileInfo>) {
    let silent = view
        .row
        .extra
        .get("silent")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let file_infos: Vec<stanzas::FileInfo> = view
        .row
        .extra
        .get("file_infos")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();
    (silent, file_infos)
}

/// Resolve XEP-0461 `ParsedMessage.reply_to` `(to_jid, msg_id)` into `(msg_id, to_jid)`,
/// while remaining compatible with callers that supply `(msg_id, to_jid)`.
fn resolve_reply_pair<'a>(first: &'a str, second: &'a str) -> (&'a str, &'a str) {
    if second.is_empty() && !first.is_empty() {
        return (first, second);
    }
    if !first.is_empty() && !first.contains('@') && second.contains('@') {
        return (first, second);
    }
    (second, first)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolve_reply_pair_handles_standard_and_compat_orders() {
        // Standard stanzas::parse_message order: (to_jid, msg_id)
        assert_eq!(
            resolve_reply_pair("alice@example.org/phone", "orig-42"),
            ("orig-42", "alice@example.org/phone")
        );
        // XEP-0461 without `to` attribute: ("", msg_id)
        assert_eq!(resolve_reply_pair("", "orig-42"), ("orig-42", ""));
        // Backwards-compatible order: (msg_id, to_jid)
        assert_eq!(
            resolve_reply_pair("msg-1", "alice@example.com"),
            ("msg-1", "alice@example.com")
        );
    }
}
