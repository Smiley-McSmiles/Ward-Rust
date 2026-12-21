//! Chat list state, pagination, message hydration, Saved Messages, and retention.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, RwLock, Weak};

use serde_json::{Map, Value};
use ward_markup::preview_text;
use ward_storage::util::bare_jid;
use ward_storage::{AttachmentRow, ChatRow, DbHandle, MessageRow, ReactionRow};

use crate::core::Core;
use crate::i18n::tr;
use crate::models::{
    ChatRuntime, ContactRuntime, CoreError, CoreEvent, MessageView, ReactionSummary, Result,
};
use crate::roster::avatar_path;

/// Manages chats (`ChatRuntime`) and hydrates timeline pages (`MessageView`).
pub struct Chats {
    core: Weak<Core>,
    db: DbHandle,
    by_id: RwLock<HashMap<i64, ChatRuntime>>,
    by_key: RwLock<HashMap<(i64, String, String), i64>>,
    messages_by_id: RwLock<HashMap<i64, HashMap<i64, MessageView>>>,
    loaded_bounds: RwLock<HashMap<i64, (i64, i64)>>, // oldest (timestamp, id)
    has_more: RwLock<HashMap<i64, bool>>,
    remote_exhausted: RwLock<HashSet<i64>>,
}

impl Chats {
    pub fn new(core: Weak<Core>, db: DbHandle) -> Self {
        Self {
            core,
            db,
            by_id: RwLock::new(HashMap::new()),
            by_key: RwLock::new(HashMap::new()),
            messages_by_id: RwLock::new(HashMap::new()),
            loaded_bounds: RwLock::new(HashMap::new()),
            has_more: RwLock::new(HashMap::new()),
            remote_exhausted: RwLock::new(HashSet::new()),
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    fn emit(&self, ev: CoreEvent) {
        if let Some(c) = self.core() {
            c.emit(ev);
        }
    }

    pub async fn load(&self) -> Result<()> {
        let (rows, previews) = self
            .db
            .run(|db| Ok((db.list_chats()?, db.load_chat_previews()?)))
            .await?;
        let preview_map: HashMap<i64, MessageRow> =
            previews.into_iter().map(|p| (p.chat_id, p.message)).collect();

        let mut id_map = HashMap::with_capacity(rows.len());
        let mut key_map = HashMap::with_capacity(rows.len());
        let core_opt = self.core();
        let mut fix_saved_requests = Vec::new();

        for row in rows {
            let mut rt = ChatRuntime::from_row(row);
            if let Some(m) = preview_map.get(&rt.row.id) {
                rt.preview = preview_from_fields(
                    &m.body,
                    &m.kind,
                    m.retracted,
                    m.direction == 1,
                    m.is_markdown,
                );
                rt.preview_sender = m.sender.clone();
            }
            if let Some(core) = &core_opt {
                if rt.row.chat_type == "chat" {
                    if let Some(c) = core.roster.contacts.get(rt.row.account_id, &rt.row.jid) {
                        apply_contact_to_chat(&mut rt, &c);
                    }
                    if core
                        .accounts
                        .get(rt.row.account_id)
                        .is_some_and(|a| bare_jid(&a.row.jid) == rt.row.jid)
                    {
                        rt.row.name = tr("Saved Messages");
                        if rt.row.is_request {
                            rt.row.is_request = false;
                            fix_saved_requests.push(rt.row.clone());
                        }
                    }
                } else if let Some(av) = rt
                    .row
                    .options
                    .get("avatar_hash")
                    .and_then(|v| v.as_str())
                    .and_then(|sha| avatar_path(&core.paths, sha))
                {
                    rt.avatar = av;
                }
                if rt.avatar.is_empty()
                    && let Some(av) = rt
                        .row
                        .options
                        .get("_avatar_path")
                        .and_then(|v| v.as_str())
                        .filter(|p| !p.is_empty() && std::path::Path::new(p).is_file())
                {
                    rt.avatar = av.to_string();
                }
            }
            key_map.insert(
                (
                    rt.row.account_id,
                    rt.row.jid.clone(),
                    rt.row.chat_type.clone(),
                ),
                rt.row.id,
            );
            id_map.insert(rt.row.id, rt);
        }
        *self.by_id.write().unwrap() = id_map;
        *self.by_key.write().unwrap() = key_map;
        for row in fix_saved_requests {
            let _ = self.db.run(move |db| db.save_chat(&row)).await;
        }
        Ok(())
    }

    pub fn get(&self, chat_id: i64) -> Option<ChatRuntime> {
        self.by_id.read().unwrap().get(&chat_id).cloned()
    }

    pub fn find(&self, account_id: i64, jid: &str, chat_type: &str) -> Option<ChatRuntime> {
        let key = (account_id, bare_jid(jid), chat_type.to_string());
        let id = *self.by_key.read().unwrap().get(&key)?;
        self.get(id)
    }

    pub fn find_matrix_room(&self, account_id: i64, room_id: &str) -> Option<ChatRuntime> {
        self.find(account_id, room_id, "groupchat")
            .or_else(|| self.find(account_id, room_id, "dm"))
            .or_else(|| self.find(account_id, room_id, "chat"))
    }

    pub async fn set_chat_type(&self, chat_id: i64, new_type: &str) -> Result<()> {
        let Some(existing) = self.get(chat_id) else {
            return Ok(());
        };
        if existing.row.chat_type == new_type {
            return Ok(());
        }
        let old_type = existing.row.chat_type.clone();
        let aid = existing.row.account_id;
        let jid = existing.row.jid.clone();
        let nt = new_type.to_string();
        self.db
            .run(move |db| {
                db.connection().execute(
                    "UPDATE chats SET chat_type = ?1 WHERE id = ?2",
                    (&nt, chat_id),
                )?;
                Ok(())
            })
            .await?;

        {
            let mut by_key = self.by_key.write().unwrap();
            by_key.remove(&(aid, bare_jid(&jid), old_type));
            by_key.insert((aid, bare_jid(&jid), new_type.to_string()), chat_id);
        }
        if let Some(updated) = self.update_runtime(chat_id, |c| {
            c.row.chat_type = new_type.to_string();
        }) {
            self.emit(CoreEvent::ChatUpdated(updated.row));
        }
        Ok(())
    }

    pub fn list(&self) -> Vec<ChatRuntime> {
        let mut v: Vec<_> = self.by_id.read().unwrap().values().cloned().collect();
        v.sort_by(|a, b| {
            b.row
                .pinned
                .cmp(&a.row.pinned)
                .then_with(|| b.row.last_activity.cmp(&a.row.last_activity))
                .then_with(|| a.row.id.cmp(&b.row.id))
        });
        v
    }

    pub fn for_account(&self, account_id: i64) -> Vec<ChatRuntime> {
        self.list()
            .into_iter()
            .filter(|c| c.row.account_id == account_id)
            .collect()
    }

    pub fn is_saved_messages(&self, chat: &ChatRuntime) -> bool {
        if chat
            .row
            .options
            .get("saved_messages")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return true;
        }
        if chat.row.chat_type != "chat" {
            return false;
        }
        self.core()
            .and_then(|c| c.accounts.get(chat.row.account_id))
            .is_some_and(|a| bare_jid(&a.row.jid) == chat.row.jid)
    }

    pub async fn get_or_create(
        &self,
        account_id: i64,
        jid: &str,
        chat_type: &str,
        name: &str,
        open: bool,
        is_request: bool,
    ) -> Result<ChatRuntime> {
        let is_matrix = self
            .core()
            .and_then(|c| c.accounts.get(account_id))
            .is_some_and(|a| a.row.protocol == ward_storage::models::Protocol::Matrix);
        let bare = if is_matrix {
            jid.trim().to_string()
        } else {
            bare_jid(jid)
        };
        let is_saved = chat_type == "chat"
            && self
                .core()
                .and_then(|c| c.accounts.get(account_id))
                .is_some_and(|a| bare_jid(&a.row.jid) == bare);
        let is_request = if is_saved { false } else { is_request };
        if let Some(mut existing) = self.find(account_id, &bare, chat_type) {
            let mut changed = false;
            if open && !existing.row.open {
                existing.row.open = true;
                changed = true;
            }
            if is_saved && existing.row.is_request {
                existing.row.is_request = false;
                changed = true;
            }
            if changed {
                self.save(&existing.row).await?;
            }
            return Ok(existing);
        }
        let mut display_name = name.to_string();
        if display_name.is_empty()
            && chat_type == "chat"
            && let Some(core) = self.core()
        {
            if core
                .accounts
                .get(account_id)
                .is_some_and(|a| bare_jid(&a.row.jid) == bare)
            {
                display_name = tr("Saved Messages");
            } else if let Some(c) = core.roster.contacts.get(account_id, &bare) {
                display_name = c.display_name;
            }
        }
        let b_clone = bare.clone();
        let ct_clone = chat_type.to_string();
        let dn_clone = display_name;
        let row = self
            .db
            .run(move |db| db.get_or_create_chat(account_id, &b_clone, &ct_clone, &dn_clone, open, is_request))
            .await?;
        let mut rt = ChatRuntime::from_row(row.clone());
        if let Some(core) = self.core()
            && chat_type == "chat"
            && let Some(c) = core.roster.contacts.get(account_id, &bare)
        {
            apply_contact_to_chat(&mut rt, &c);
        }
        self.by_key.write().unwrap().insert(
            (account_id, bare, chat_type.to_string()),
            row.id,
        );
        self.by_id.write().unwrap().insert(row.id, rt.clone());
        self.emit(CoreEvent::ChatUpdated(row));
        if let Some(core) = self.core() {
            core.e2e.refresh(rt.row.id);
        }
        Ok(self.get(rt.row.id).unwrap_or(rt))
    }

    /// Open a 1:1 Saved Messages chat for an account ("Note to Self").
    pub async fn open_saved_messages(&self, account_id: i64) -> Result<ChatRuntime> {
        let Some(core) = self.core() else {
            return Err(CoreError::AccountNotFound(account_id));
        };
        let acc = core
            .accounts
            .get(account_id)
            .ok_or(CoreError::AccountNotFound(account_id))?;
        self.get_or_create(
            account_id,
            &bare_jid(&acc.row.jid),
            "chat",
            &tr("Saved Messages"),
            true,
            false,
        )
        .await
    }

    pub async fn save(&self, row: &ChatRow) -> Result<()> {
        let r = row.clone();
        self.db.run(move |db| db.save_chat(&r)).await?;
        if let Some(rt) = self.by_id.write().unwrap().get_mut(&row.id) {
            rt.row = row.clone();
        }
        self.emit(CoreEvent::ChatUpdated(row.clone()));
        Ok(())
    }

    pub fn update_runtime<F>(&self, chat_id: i64, f: F) -> Option<ChatRuntime>
    where
        F: FnOnce(&mut ChatRuntime),
    {
        let mut map = self.by_id.write().unwrap();
        let entry = map.get_mut(&chat_id)?;
        f(entry);
        let cloned = entry.clone();
        drop(map);
        self.emit(CoreEvent::ChatUpdated(cloned.row.clone()));
        Some(cloned)
    }

    pub fn set_show(&self, chat_id: i64, show: &str) {
        self.update_runtime(chat_id, |c| {
            c.show = show.to_string();
        });
    }

    pub fn set_avatar(&self, chat_id: i64, path: &str) {
        self.update_runtime(chat_id, |c| {
            c.avatar = path.to_string();
        });
    }

    pub fn set_typing(&self, chat_id: i64, who: &str) {
        if let Some(c) = self.update_runtime(chat_id, |c| c.typing = who.to_string()) {
            let senders = if c.typing.is_empty() {
                Vec::new()
            } else {
                vec![c.typing]
            };
            self.emit(CoreEvent::TypingChanged { chat_id, senders });
        }
    }

    pub async fn refresh_chat_from_contact(&self, chat_id: i64, c: &ContactRuntime) -> Result<()> {
        let Some(mut chat) = self.get(chat_id) else {
            return Ok(());
        };
        if self.is_saved_messages(&chat) {
            return Ok(());
        }
        let changed_name = chat.row.name != c.display_name;
        chat.row.name = c.display_name.clone();
        chat.show = c.show.clone();
        if !c.avatar.is_empty() {
            chat.avatar = c.avatar.clone();
        }
        if let Some(entry) = self.by_id.write().unwrap().get_mut(&chat_id) {
            *entry = chat.clone();
        }
        if changed_name {
            let r = chat.row.clone();
            self.db.run(move |db| db.save_chat(&r)).await?;
        }
        self.emit(CoreEvent::ChatUpdated(chat.row));
        Ok(())
    }

    pub async fn set_pinned(&self, chat_id: i64, pinned: bool) -> Result<()> {
        let mut chat = self.get(chat_id).ok_or(CoreError::ChatNotFound(chat_id))?;
        chat.row.pinned = pinned;
        self.save(&chat.row).await
    }

    pub async fn set_muted(&self, chat_id: i64, muted_until: i64) -> Result<()> {
        let mut chat = self.get(chat_id).ok_or(CoreError::ChatNotFound(chat_id))?;
        chat.row.muted_until = muted_until;
        self.save(&chat.row).await
    }

    pub async fn set_archived(&self, chat_id: i64, archived: bool) -> Result<()> {
        let mut chat = self.get(chat_id).ok_or(CoreError::ChatNotFound(chat_id))?;
        chat.row.archived = archived;
        self.save(&chat.row).await
    }

    pub async fn set_folder(&self, chat_id: i64, folder: &str) -> Result<()> {
        let mut chat = self.get(chat_id).ok_or(CoreError::ChatNotFound(chat_id))?;
        chat.row.folder = folder.trim().to_string();
        self.save(&chat.row).await
    }

    pub async fn set_draft(&self, chat_id: i64, draft: &str) -> Result<()> {
        let mut chat = self.get(chat_id).ok_or(CoreError::ChatNotFound(chat_id))?;
        chat.row.draft = draft.to_string();
        self.save(&chat.row).await
    }

    pub async fn set_encryption(&self, chat_id: i64, enc: &str) -> Result<()> {
        let mut chat = self.get(chat_id).ok_or(CoreError::ChatNotFound(chat_id))?;
        if let Some(core) = self.core()
            && core.e2e.is_matrix_encrypted_room(&chat)
            && matches!(enc, "plain" | "off")
        {
            return Err(CoreError::EncryptionBlocked(
                "Matrix room encryption is permanent and cannot be disabled".into(),
            ));
        }
        chat.row.encryption = enc.to_string();
        self.save(&chat.row).await?;
        if let Some(core) = self.core() {
            core.e2e.refresh(chat_id);
        }
        Ok(())
    }

    pub async fn set_notify(&self, chat_id: i64, notify: &str) -> Result<()> {
        let mut chat = self.get(chat_id).ok_or(CoreError::ChatNotFound(chat_id))?;
        chat.row.notify = notify.to_string();
        self.save(&chat.row).await
    }

    pub async fn set_option(&self, chat_id: i64, key: &str, value: Value) -> Result<()> {
        let mut chat = self.get(chat_id).ok_or(CoreError::ChatNotFound(chat_id))?;
        let obj = chat.row.options.as_object_mut();
        match obj {
            Some(m) => {
                if value.is_null() {
                    m.remove(key);
                } else {
                    m.insert(key.to_string(), value);
                }
            }
            None => {
                let mut m = Map::new();
                if !value.is_null() {
                    m.insert(key.to_string(), value);
                }
                chat.row.options = Value::Object(m);
            }
        }
        self.save(&chat.row).await
    }

    pub async fn close(&self, chat_id: i64) -> Result<()> {
        let mut chat = self.get(chat_id).ok_or(CoreError::ChatNotFound(chat_id))?;
        chat.row.open = false;
        self.save(&chat.row).await
    }

    pub async fn delete_chat(&self, chat_id: i64) -> Result<()> {
        let removed_files = self.db.run(move |db| db.delete_chat(chat_id)).await?;
        let removed = self.by_id.write().unwrap().remove(&chat_id);
        if let Some(c) = removed {
            self.by_key.write().unwrap().remove(&(
                c.row.account_id,
                c.row.jid,
                c.row.chat_type,
            ));
        }
        self.messages_by_id.write().unwrap().remove(&chat_id);
        self.loaded_bounds.write().unwrap().remove(&chat_id);
        self.has_more.write().unwrap().remove(&chat_id);
        self.remote_exhausted.write().unwrap().remove(&chat_id);
        if let Some(core) = self.core() {
            for p in removed_files {
                core.files.forget(&p);
            }
            core.notifier.remove_chat(chat_id);
        }
        self.emit(CoreEvent::ChatRemoved(chat_id));
        self.emit(CoreEvent::UnreadChanged);
        Ok(())
    }

    pub fn drop_account(&self, account_id: i64) {
        let ids: Vec<i64> = self
            .by_id
            .read()
            .unwrap()
            .values()
            .filter(|c| c.row.account_id == account_id)
            .map(|c| c.row.id)
            .collect();
        for cid in ids {
            if let Some(c) = self.by_id.write().unwrap().remove(&cid) {
                self.by_key.write().unwrap().remove(&(
                    c.row.account_id,
                    c.row.jid,
                    c.row.chat_type,
                ));
            }
            self.messages_by_id.write().unwrap().remove(&cid);
            self.loaded_bounds.write().unwrap().remove(&cid);
            self.has_more.write().unwrap().remove(&cid);
            self.remote_exhausted.write().unwrap().remove(&cid);
        }
        self.emit(CoreEvent::UnreadChanged);
    }

    pub fn total_unread(&self) -> (i64, i64) {
        let now = crate::util::timestamp_ms();
        let mut total = 0i64;
        let mut unmuted = 0i64;
        for c in self.by_id.read().unwrap().values() {
            if c.row.is_request || c.row.archived {
                continue;
            }
            total += c.row.unread;
            if !c.is_muted(now) {
                unmuted += c.row.unread;
            }
        }
        (total, unmuted)
    }

    pub fn cached_messages(&self, chat_id: i64) -> Vec<MessageView> {
        let guard = self.messages_by_id.read().unwrap();
        let Some(map) = guard.get(&chat_id) else {
            return Vec::new();
        };
        let mut out: Vec<_> = map.values().cloned().collect();
        out.sort_by_key(|m| (m.row.timestamp, m.row.id));
        out
    }

    pub fn get_cached_message(&self, chat_id: i64, msg_id: i64) -> Option<MessageView> {
        self.messages_by_id
            .read()
            .unwrap()
            .get(&chat_id)
            .and_then(|m| m.get(&msg_id))
            .cloned()
    }

    pub fn has_loaded_page(&self, chat_id: i64) -> bool {
        self.has_more.read().unwrap().contains_key(&chat_id)
    }

    pub fn mark_remote_exhausted(&self, chat_id: i64) {
        self.remote_exhausted.write().unwrap().insert(chat_id);
    }

    pub fn reset_remote_exhausted(&self, chat_id: i64) {
        self.remote_exhausted.write().unwrap().remove(&chat_id);
    }

    pub fn has_more_history(&self, chat_id: i64) -> bool {
        if *self.has_more.read().unwrap().get(&chat_id).unwrap_or(&true) {
            return true;
        }
        if self.remote_exhausted.read().unwrap().contains(&chat_id) {
            return false;
        }
        let Some(chat) = self.get(chat_id) else {
            return false;
        };
        if chat
            .row
            .options
            .get("history_complete")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            return false;
        }
        let Some(core) = self.core() else {
            return false;
        };
        if let Some(mx) = core.backends.get_matrix(chat.row.account_id) {
            return mx.online();
        }
        if let Some(sess) = core.sessions.get(chat.row.account_id) {
            let archive = chat.is_group().then_some(chat.row.jid.as_str());
            return sess.online() && core.history.supported(&sess, archive);
        }
        false
    }

    pub async fn load_page(&self, chat_id: i64, limit: usize) -> Result<Vec<MessageView>> {
        let rows = self
            .db
            .run(move |db| db.load_messages_page(chat_id, None, limit))
            .await?;
        let more = rows.len() >= limit;
        self.has_more.write().unwrap().insert(chat_id, more);
        let views = self.hydrate_messages(chat_id, &rows).await?;
        if let Some(oldest) = views.first() {
            self.loaded_bounds
                .write()
                .unwrap()
                .insert(chat_id, (oldest.row.timestamp, oldest.row.id));
        }
        let mut map = HashMap::with_capacity(views.len());
        for v in &views {
            map.insert(v.row.id, v.clone());
        }
        self.messages_by_id.write().unwrap().insert(chat_id, map);
        Ok(views)
    }

    pub async fn load_older(&self, chat_id: i64, limit: usize) -> Result<Vec<MessageView>> {
        let bound = self.loaded_bounds.read().unwrap().get(&chat_id).copied();
        let rows = self
            .db
            .run(move |db| db.load_messages_page(chat_id, bound, limit))
            .await?;
        let more = rows.len() >= limit;
        self.has_more.write().unwrap().insert(chat_id, more);
        let views = self.hydrate_messages(chat_id, &rows).await?;
        if let Some(oldest) = views.first() {
            self.loaded_bounds
                .write()
                .unwrap()
                .insert(chat_id, (oldest.row.timestamp, oldest.row.id));
        }
        {
            let mut guard = self.messages_by_id.write().unwrap();
            let map = guard.entry(chat_id).or_default();
            for v in &views {
                map.insert(v.row.id, v.clone());
            }
        }
        Ok(views)
    }

    pub async fn reload_message(&self, chat_id: i64, message_id: i64) -> Result<Option<MessageView>> {
        let Some(row) = self.db.run(move |db| db.get_message(message_id)).await? else {
            return Ok(None);
        };
        let mut views = self.hydrate_messages(chat_id, &[row]).await?;
        let Some(view) = views.pop() else {
            return Ok(None);
        };
        self.messages_by_id
            .write()
            .unwrap()
            .entry(chat_id)
            .or_default()
            .insert(view.row.id, view.clone());
        Ok(Some(view))
    }

    pub fn cache_message(&self, view: &MessageView) {
        self.messages_by_id
            .write()
            .unwrap()
            .entry(view.row.chat_id)
            .or_default()
            .insert(view.row.id, view.clone());
    }

    pub async fn hydrate_messages(
        &self,
        chat_id: i64,
        rows: &[MessageRow],
    ) -> Result<Vec<MessageView>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let ids: Vec<i64> = rows.iter().map(|r| r.id).collect();
        let (mut att_map, mut react_map): (
            HashMap<i64, Vec<AttachmentRow>>,
            HashMap<i64, Vec<ReactionRow>>,
        ) = self
            .db
            .run(move |db| {
                Ok((
                    db.load_attachments_for_messages(&ids)?,
                    db.load_reactions_for_messages(&ids)?,
                ))
            })
            .await?;

        let chat = self.get(chat_id);
        let core_opt = self.core();
        let own_jid = chat
            .as_ref()
            .and_then(|ch| core_opt.as_ref().and_then(|c| c.accounts.get(ch.row.account_id)))
            .map(|a| bare_jid(&a.row.jid))
            .unwrap_or_default();

        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let attachments = att_map.remove(&row.id).unwrap_or_default();
            let raw_reactions = react_map.remove(&row.id).unwrap_or_default();
            let reactions = aggregate_reactions(&raw_reactions, &own_jid);

            let sender_name = if row.direction == 1 {
                chat.as_ref()
                    .and_then(|ch| core_opt.as_ref().and_then(|c| c.accounts.get(ch.row.account_id)))
                    .map(|a| a.display_name())
                    .unwrap_or_else(|| "Me".to_string())
            } else if chat.as_ref().is_some_and(|ch| ch.is_group()) {
                row.sender.clone()
            } else if let (Some(ch), Some(c)) = (chat.as_ref(), core_opt.as_ref()) {
                c.roster
                    .contacts
                    .get(ch.row.account_id, &row.sender)
                    .map(|ct| ct.display_name)
                    .unwrap_or_else(|| ch.row.name.clone())
            } else {
                row.sender.clone()
            };

            let reply_preview = row
                .extra
                .get("reply_preview")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let reply_author = row
                .extra
                .get("reply_author")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let reply_target = row
                .extra
                .get("reply_target")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let mentions_me = row
                .extra
                .get("mentions_me")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);

            out.push(MessageView {
                row: row.clone(),
                sender_name,
                reactions,
                attachments,
                reply_preview,
                reply_author,
                reply_target,
                mentions_me,
            });
        }
        Ok(out)
    }

    pub async fn show_message(&self, chat_id: i64, view: &MessageView) {
        self.cache_message(view);
        if let Some(mut chat) = self.get(chat_id) {
            let preview = preview_from_fields(
                &view.row.body,
                &view.row.kind,
                view.row.retracted,
                view.row.direction == 1,
                view.row.is_markdown,
            );
            chat.preview = preview;
            chat.preview_sender = view.sender_name.clone();
            if view.row.timestamp > chat.row.last_activity {
                chat.row.last_activity = view.row.timestamp;
                let r = chat.row.clone();
                let _ = self.db.run(move |db| db.save_chat(&r)).await;
            }
            if let Some(entry) = self.by_id.write().unwrap().get_mut(&chat_id) {
                *entry = chat.clone();
            }
            self.emit(CoreEvent::ChatUpdated(chat.row));
        }
        self.emit(CoreEvent::MessageReceived(view.row.clone()));
    }

    pub async fn delete_for_me(&self, chat_id: i64, message_id: i64) -> Result<()> {
        let paths = self
            .db
            .run(move |db| db.retract_message(message_id, 1, None))
            .await?;
        if let Some(core) = self.core() {
            for p in paths {
                core.files.forget(&p);
            }
        }
        if let Some(view) = self.reload_message(chat_id, message_id).await? {
            self.emit(CoreEvent::MessageUpdated(view.row));
        }
        Ok(())
    }

    pub async fn clear_history(&self, chat_id: i64) -> Result<()> {
        let paths = self
            .db
            .run(move |db| db.clear_chat_history(chat_id))
            .await?;
        self.messages_by_id.write().unwrap().remove(&chat_id);
        self.loaded_bounds.write().unwrap().remove(&chat_id);
        self.has_more.write().unwrap().insert(chat_id, false);
        if let Some(core) = self.core() {
            for p in paths {
                core.files.forget(&p);
            }
        }
        if let Some(mut chat) = self.get(chat_id) {
            chat.preview.clear();
            chat.preview_sender.clear();
            chat.row.unread = 0;
            chat.row.mentions = 0;
            self.save(&chat.row).await?;
        }
        self.emit(CoreEvent::UnreadChanged);
        Ok(())
    }

    pub async fn apply_retention(&self, chat_id: i64, account_id: i64, cutoff_ms: i64) -> Result<usize> {
        let (removed, paths, _) = self
            .db
            .run(move |db| db.apply_retention(Some(chat_id), Some(account_id), cutoff_ms))
            .await?;
        if let Some(core) = self.core() {
            for p in paths {
                core.files.forget(&p);
            }
        }
        if removed > 0
            && let Some(map) = self.messages_by_id.write().unwrap().get_mut(&chat_id)
        {
            map.retain(|_, v| v.row.timestamp >= cutoff_ms);
        }
        Ok(removed)
    }

    /// Used by retention job across all accounts/chats.
    pub fn chat_ids_for_retention(&self) -> Vec<(i64, i64, i64)> {
        let now = crate::util::timestamp_ms();
        let Some(core) = self.core() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let default_days = core.settings.get_i64("privacy.retention_days");
        for chat in self.by_id.read().unwrap().values() {
            let days = chat
                .row
                .options
                .get("retention_days")
                .and_then(|v| v.as_i64())
                .unwrap_or(default_days);
            if days > 0 {
                let cutoff = now - days * 86_400_000;
                out.push((chat.row.id, chat.row.account_id, cutoff));
            }
        }
        out
    }

    #[allow(dead_code)]
    fn visible_chat_ids(&self) -> HashSet<i64> {
        self.by_id
            .read()
            .unwrap()
            .values()
            .filter(|c| c.row.open && !c.row.is_request)
            .map(|c| c.row.id)
            .collect()
    }
}

pub fn apply_contact_to_chat(chat: &mut ChatRuntime, c: &ContactRuntime) {
    if !c.display_name.is_empty() {
        chat.row.name = c.display_name.clone();
    }
    chat.show = c.show.clone();
    if !c.avatar.is_empty() {
        chat.avatar = c.avatar.clone();
    }
}

pub fn preview_from_fields(
    body: &str,
    kind: &str,
    retracted: i32,
    outgoing: bool,
    is_markdown: bool,
) -> String {
    if retracted > 0 {
        return if outgoing {
            tr("You deleted this message")
        } else {
            tr("This message was deleted")
        };
    }
    if kind == "call" {
        return tr("Call");
    }
    if is_markdown {
        preview_text(body, true, 120, None, false)
    } else {
        body.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(120)
            .collect()
    }
}

pub fn aggregate_reactions(rows: &[ReactionRow], own_jid: &str) -> Vec<ReactionSummary> {
    let mut order: Vec<String> = Vec::new();
    let mut by_emoji: HashMap<String, Vec<String>> = HashMap::new();
    for row in rows {
        for emoji in &row.emojis {
            let e = emoji.trim();
            if e.is_empty() {
                continue;
            }
            if !by_emoji.contains_key(e) {
                order.push(e.to_string());
            }
            by_emoji
                .entry(e.to_string())
                .or_default()
                .push(row.sender.clone());
        }
    }
    order
        .into_iter()
        .map(|emoji| {
            let senders = by_emoji.remove(&emoji).unwrap_or_default();
            let includes_me = !own_jid.is_empty() && senders.iter().any(|s| s == own_jid);
            ReactionSummary {
                emoji,
                senders,
                includes_me,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use ward_storage::models::Protocol;

    #[tokio::test]
    async fn has_more_history_respects_local_page_remote_exhausted_and_history_complete() {
        let paths = ward_storage::WardPaths::resolve(Some("test_chats_hist"));
        let core = Core::new_in_memory(paths).unwrap();
        let acc = core
            .accounts
            .add_matrix(
                "@alice:matrix.org",
                "https://matrix.org",
                "DEV1",
                None,
                "none",
                None,
            )
            .await
            .unwrap();
        let chat = core
            .chats
            .get_or_create(acc.row.id, "!room:matrix.org", "groupchat", "Room", true, false)
            .await
            .unwrap();
        assert_eq!(acc.row.protocol, Protocol::Matrix);

        // Load a page with 0 local rows (< limit): has_more[cid] is false, and offline Matrix
        // backend means has_more_history is false.
        let _ = core.chats.load_page(chat.row.id, 50).await.unwrap();
        assert!(core.chats.has_loaded_page(chat.row.id));
        assert!(!core.chats.has_more_history(chat.row.id));

        // If marked remote_exhausted or history_complete, stays false.
        core.chats.mark_remote_exhausted(chat.row.id);
        assert!(!core.chats.has_more_history(chat.row.id));
        core.chats.reset_remote_exhausted(chat.row.id);

        core.chats
            .set_option(chat.row.id, "history_complete", json!(true))
            .await
            .unwrap();
        assert!(!core.chats.has_more_history(chat.row.id));
    }
}
