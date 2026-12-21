//! Contacts, presence, subscriptions (RFC 6121), blocking (XEP-0191),
//! spam reporting (XEP-0377), nicknames (XEP-0172), and avatars (XEP-0084 + XEP-0153).

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use sha1::{Digest, Sha1};
use tokio::sync::Mutex;
use ward_storage::util::bare_jid;
use ward_storage::{ContactRow, DbHandle, WardPaths};
use ward_xmpp::stanzas::{parse_stamp, NS_CLIENT, NS_NICK};
use ward_xmpp::Element;

use crate::core::Core;
use crate::models::{ContactRuntime, CoreError, CoreEvent, ResourcePresence, Result};
use crate::pep::Pep;
use crate::session::AccountSession;
use crate::util::timestamp_ms;

pub const NS_ROSTER: &str = "jabber:iq:roster";
pub const NS_BLOCKING: &str = "urn:xmpp:blocking";
pub const NS_REPORTING: &str = "urn:xmpp:reporting:1";
pub const NS_AVATAR_META: &str = "urn:xmpp:avatar:metadata";
pub const NS_AVATAR_DATA: &str = "urn:xmpp:avatar:data";
pub const NS_VCARD: &str = "vcard-temp";
pub const NS_VCARD_UPDATE: &str = "vcard-temp:x:update";
pub const NS_IDLE: &str = "urn:xmpp:idle:1";
pub const NS_CAPS: &str = "http://jabber.org/protocol/caps";
pub const NS_MUC_USER: &str = "http://jabber.org/protocol/muc#user";
pub const NS_MUC: &str = "http://jabber.org/protocol/muc";

/// Validate a lower-case hex SHA-1 digest.
pub fn valid_sha1(s: &str) -> Option<String> {
    let clean = s.trim().to_ascii_lowercase();
    if clean.len() == 40 && clean.chars().all(|c| c.is_ascii_hexdigit()) {
        Some(clean)
    } else {
        None
    }
}

/// Path to cached avatar bytes if present on disk.
pub fn avatar_path(paths: &WardPaths, sha1_hex: &str) -> Option<String> {
    let sha = valid_sha1(sha1_hex)?;
    let p = paths.avatars_cache().join(sha);
    if p.exists() {
        Some(p.to_string_lossy().into_owned())
    } else {
        None
    }
}

/// Persist avatar bytes atomically into `paths.avatars_cache()` keyed by SHA-1 hex.
pub fn save_avatar(paths: &WardPaths, data: &[u8]) -> Result<(String, PathBuf)> {
    let sha = hex::encode(Sha1::digest(data));
    let dir = paths.avatars_cache();
    std::fs::create_dir_all(&dir).map_err(|e| CoreError::Other(e.to_string()))?;
    let target = dir.join(&sha);
    if !target.exists() {
        let tmp = dir.join(format!(".{sha}.tmp.{}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&tmp, data).map_err(|e| CoreError::Other(e.to_string()))?;
        std::fs::rename(&tmp, &target).map_err(|e| CoreError::Other(e.to_string()))?;
    }
    Ok((sha, target))
}

/// In-memory contact directory backed by SQLite `contacts` table.
pub struct Contacts {
    db: DbHandle,
    paths: WardPaths,
    by_key: RwLock<HashMap<(i64, String), ContactRuntime>>,
    core: Weak<Core>,
}

impl Contacts {
    pub fn new(core: Weak<Core>, db: DbHandle, paths: WardPaths) -> Self {
        Self {
            db,
            paths,
            by_key: RwLock::new(HashMap::new()),
            core,
        }
    }

    fn emit(&self, ev: CoreEvent) {
        if let Some(c) = self.core.upgrade() {
            c.emit(ev);
        }
    }

    pub fn get(&self, account_id: i64, jid: &str) -> Option<ContactRuntime> {
        let bare = bare_jid(jid);
        self.by_key.read().unwrap().get(&(account_id, bare)).cloned()
    }

    pub fn for_account(&self, account_id: i64) -> Vec<ContactRuntime> {
        self.by_key
            .read()
            .unwrap()
            .iter()
            .filter(|((aid, _), _)| *aid == account_id)
            .map(|(_, c)| c.clone())
            .collect()
    }

    pub fn all(&self) -> Vec<ContactRuntime> {
        self.by_key.read().unwrap().values().cloned().collect()
    }

    pub async fn load(&self) -> Result<()> {
        let av_dir = self.paths.avatars_cache();
        let rows = self.db.run(|db| db.list_contacts(None)).await?;
        let mut map = HashMap::with_capacity(rows.len());
        for row in rows {
            let av = valid_sha1(&row.avatar_hash)
                .map(|s| av_dir.join(s))
                .filter(|p| p.exists())
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default();
            let key = (row.account_id, row.jid.clone());
            map.insert(key, ContactRuntime::from_row(row, av));
        }
        *self.by_key.write().unwrap() = map;
        Ok(())
    }

    pub async fn ensure(&self, account_id: i64, jid: &str, in_roster: bool) -> Result<ContactRuntime> {
        let bare = bare_jid(jid);
        if let Some(existing) = self.get(account_id, &bare) {
            return Ok(existing);
        }
        let row = ContactRow {
            id: 0,
            account_id,
            jid: bare.clone(),
            name: String::new(),
            nickname: String::new(),
            pep_nick: String::new(),
            groups: Vec::new(),
            subscription: "none".to_string(),
            ask: String::new(),
            in_roster,
            avatar_hash: String::new(),
            blocked: false,
            is_gateway: false,
            last_seen: None,
        };
        let saved = self.db.run(move |db| db.upsert_contact(&row)).await?;
        let mut rt = ContactRuntime::from_row(saved.clone(), String::new());
        rt.refresh_name();
        self.by_key
            .write()
            .unwrap()
            .insert((account_id, bare), rt.clone());
        self.emit(CoreEvent::ContactUpdated(saved));
        Ok(rt)
    }

    pub async fn save(&self, c: &ContactRuntime) -> Result<ContactRuntime> {
        let mut updated = c.clone();
        updated.refresh_name();
        let to_save = updated.row.clone();
        let saved = self.db.run(move |db| db.upsert_contact(&to_save)).await?;
        updated.row = saved.clone();
        self.by_key
            .write()
            .unwrap()
            .insert((saved.account_id, saved.jid.clone()), updated.clone());
        self.emit(CoreEvent::ContactUpdated(saved));
        Ok(updated)
    }

    pub fn update_in_memory<F>(&self, account_id: i64, jid: &str, f: F) -> Option<ContactRuntime>
    where
        F: FnOnce(&mut ContactRuntime),
    {
        let bare = bare_jid(jid);
        let mut map = self.by_key.write().unwrap();
        let entry = map.get_mut(&(account_id, bare))?;
        f(entry);
        entry.refresh_name();
        let clone = entry.clone();
        drop(map);
        self.emit(CoreEvent::ContactUpdated(clone.row.clone()));
        Some(clone)
    }

    pub fn drop_account(&self, account_id: i64) {
        self.by_key.write().unwrap().retain(|(aid, _), _| *aid != account_id);
    }
}

/// Manages RFC 6121 roster, presence, avatars, nicknames, and blocking.
pub struct Roster {
    core: Weak<Core>,
    pub contacts: Contacts,
    blocklists: RwLock<HashMap<i64, BTreeSet<String>>>,
    avatar_inflight: Mutex<BTreeSet<(i64, String, String)>>,
    vcard_inflight: Mutex<BTreeSet<(i64, String)>>,
}

impl Roster {
    pub fn new(core: Weak<Core>, db: DbHandle, paths: WardPaths) -> Self {
        Self {
            contacts: Contacts::new(core.clone(), db, paths),
            core,
            blocklists: RwLock::new(HashMap::new()),
            avatar_inflight: Mutex::new(BTreeSet::new()),
            vcard_inflight: Mutex::new(BTreeSet::new()),
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub fn register_pep_handlers(core: &Arc<Core>) {
        let weak_core = Arc::downgrade(core);
        core.pep.register(
            NS_NICK,
            {
                let weak_core = weak_core.clone();
                move |session, frm, items, retracted| {
                    let weak_core = weak_core.clone();
                    async move {
                        if let Some(c) = weak_core.upgrade() {
                            c.roster
                                .on_pep_nick(&session, &frm, &items, &retracted)
                                .await;
                        }
                    }
                }
            },
            true,
        );
        core.pep.register(
            NS_AVATAR_META,
            move |session, frm, items, retracted| {
                let weak_core = weak_core.clone();
                async move {
                    if let Some(c) = weak_core.upgrade() {
                        c.roster
                            .on_pep_avatar_meta(&session, &frm, &items, &retracted)
                            .await;
                    }
                }
            },
            true,
        );
    }

    pub fn drop_account(&self, account_id: i64) {
        self.contacts.drop_account(account_id);
        self.blocklists.write().unwrap().remove(&account_id);
    }

    pub fn is_blocked(&self, account_id: i64, jid: &str) -> bool {
        let bare = bare_jid(jid);
        if self
            .blocklists
            .read()
            .unwrap()
            .get(&account_id)
            .is_some_and(|set| set.contains(&bare))
        {
            return true;
        }
        self.contacts
            .get(account_id, &bare)
            .is_some_and(|c| c.row.blocked)
    }

    pub async fn on_online(&self, session: &AccountSession, resumed: bool) -> Result<()> {
        if !resumed {
            let _ = self.fetch_roster(session).await;
            let _ = self.fetch_blocklist(session).await;
            self.send_initial_presence(session);
            let _ = self.fetch_own_avatar_vcard(session).await;
        }
        Ok(())
    }

    pub async fn fetch_roster(&self, session: &AccountSession) -> Result<()> {
        let Some(core) = self.core() else {
            return Ok(());
        };
        let aid = session.account_id;
        let ver_key = format!("roster:{aid}:ver");
        let have_roster = self
            .contacts
            .for_account(aid)
            .iter()
            .any(|c| c.row.in_roster);
        let ver = if have_roster {
            let k = ver_key.clone();
            core.db
                .run(move |db| db.kv_get(&k))
                .await
                .ok()
                .flatten()
                .unwrap_or_default()
        } else {
            String::new()
        };

        let mut q = Element::new("query", NS_ROSTER);
        if session.server_features().contains("urn:xmpp:features:rosterver") {
            q.set_attr("ver", &ver);
        }
        let iq = session
            .iq("get", None, q, Duration::from_secs(30))
            .await?;
        let Some(query) = iq.child("query", NS_ROSTER) else {
            return Ok(());
        };
        let new_ver = query.attr("ver").unwrap_or("").to_string();

        let mut seen: BTreeSet<String> = BTreeSet::new();
        let items = query.children("item", NS_ROSTER);
        let item_count = items.len();
        for item in items {
            if let Some(c) = self.apply_item(aid, item).await? {
                seen.insert(c.row.jid);
            }
        }
        if item_count > 0 || ver.is_empty() {
            for existing in self.contacts.for_account(aid) {
                if existing.row.in_roster && !seen.contains(&existing.row.jid) {
                    let mut c = existing;
                    c.row.in_roster = false;
                    c.row.subscription = "none".into();
                    c.row.ask.clear();
                    let _ = self.contacts.save(&c).await;
                }
            }
        }
        if !new_ver.is_empty() {
            let _ = core.db.run(move |db| db.kv_set(&ver_key, &new_ver)).await;
        }
        Ok(())
    }

    pub async fn apply_item(&self, account_id: i64, item: &Element) -> Result<Option<ContactRuntime>> {
        let jid = bare_jid(item.attr("jid").unwrap_or(""));
        if jid.is_empty() {
            return Ok(None);
        }
        let sub = item.attr("subscription").unwrap_or("none").to_string();
        if sub == "remove" {
            if let Some(mut c) = self.contacts.get(account_id, &jid) {
                c.row.in_roster = false;
                c.row.subscription = "none".into();
                c.row.ask.clear();
                c.resources.clear();
                c.show = "offline".into();
                c.status.clear();
                let saved = self.contacts.save(&c).await?;
                return Ok(Some(saved));
            }
            return Ok(None);
        }
        let mut c = self.contacts.ensure(account_id, &jid, true).await?;
        c.row.in_roster = true;
        c.row.name = item.attr("name").unwrap_or("").to_string();
        c.row.subscription = sub;
        c.row.ask = item.attr("ask").unwrap_or("").to_string();
        c.row.groups = item
            .children("group", NS_ROSTER)
            .into_iter()
            .filter_map(|g| {
                let txt = g.text();
                let t = txt.trim();
                (!t.is_empty()).then(|| t.to_string())
            })
            .collect();
        let saved = self.contacts.save(&c).await?;
        if let Some(core) = self.core()
            && let Some(chat) = core.chats.find(account_id, &jid, "chat")
        {
            let _ = core.chats.refresh_chat_from_contact(chat.row.id, &saved).await;
        }
        Ok(Some(saved))
    }

    pub async fn on_roster_push(&self, session: &AccountSession, iq: &Element) {
        let _ = self.handle_roster_push(session, iq).await;
    }

    pub async fn handle_roster_push(&self, session: &AccountSession, iq: &Element) -> Result<()> {
        let own = bare_jid(&session.jid());
        let frm = bare_jid(iq.attr("from").unwrap_or(""));
        if !frm.is_empty() && frm != own {
            session.reply_iq_error(iq, "forbidden");
            return Ok(());
        }
        session.reply_iq_result(iq, None);
        if let Some(q) = iq.child("query", NS_ROSTER) {
            for item in q.children("item", NS_ROSTER) {
                let _ = self.apply_item(session.account_id, item).await;
            }
            if let Some(ver) = q.attr("ver").filter(|v| !v.is_empty())
                && let Some(core) = self.core()
            {
                let key = format!("roster:{}:ver", session.account_id);
                let v = ver.to_string();
                let _ = core.db.run(move |db| db.kv_set(&key, &v)).await;
            }
        }
        Ok(())
    }

    async fn roster_set(
        &self,
        session: &AccountSession,
        jid: &str,
        name: Option<&str>,
        groups: Option<&[String]>,
        subscription: Option<&str>,
    ) -> Result<()> {
        let mut q = Element::new("query", NS_ROSTER);
        let mut item = Element::new("item", NS_ROSTER);
        item.set_attr("jid", bare_jid(jid));
        if let Some(n) = name
            && !n.is_empty()
        {
            item.set_attr("name", n);
        }
        if let Some(s) = subscription {
            item.set_attr("subscription", s);
        }
        if let Some(gs) = groups {
            for g in gs {
                if !g.is_empty() {
                    item.add_child(Element::new("group", NS_ROSTER).with_text(g));
                }
            }
        }
        q.add_child(item);
        session.iq("set", None, q, Duration::from_secs(30)).await?;
        Ok(())
    }

    pub async fn add_contact(
        &self,
        session: &AccountSession,
        jid: &str,
        name: &str,
        groups: &[String],
        subscribe: bool,
        nickname: &str,
    ) -> Result<ContactRuntime> {
        let bare = bare_jid(jid);
        self.roster_set(session, &bare, Some(name), Some(groups), None)
            .await?;
        let mut c = self.contacts.ensure(session.account_id, &bare, true).await?;
        if !name.is_empty() {
            c.row.name = name.to_string();
        }
        if !nickname.is_empty() {
            c.row.nickname = nickname.to_string();
        }
        c.row.in_roster = true;
        c.row.groups = groups.to_vec();
        let saved = self.contacts.save(&c).await?;
        if subscribe {
            let _ = session.send_presence("", "", Some(&bare), Some("subscribe"), &[]);
        }
        Ok(saved)
    }

    pub async fn remove_contact(&self, session: &AccountSession, jid: &str) -> Result<()> {
        let bare = bare_jid(jid);
        self.roster_set(session, &bare, None, None, Some("remove"))
            .await?;
        if let Some(mut c) = self.contacts.get(session.account_id, &bare) {
            c.row.in_roster = false;
            c.row.subscription = "none".into();
            c.row.ask.clear();
            let _ = self.contacts.save(&c).await;
        }
        Ok(())
    }

    pub async fn rename(&self, session: &AccountSession, c: &ContactRuntime, name: &str) -> Result<ContactRuntime> {
        self.roster_set(session, &c.row.jid, Some(name), Some(&c.row.groups), None)
            .await?;
        let mut updated = c.clone();
        updated.row.name = name.to_string();
        self.contacts.save(&updated).await
    }

    pub async fn set_groups(
        &self,
        session: &AccountSession,
        c: &ContactRuntime,
        groups: &[String],
    ) -> Result<ContactRuntime> {
        self.roster_set(session, &c.row.jid, Some(&c.row.name), Some(groups), None)
            .await?;
        let mut updated = c.clone();
        updated.row.groups = groups.to_vec();
        self.contacts.save(&updated).await
    }

    pub async fn set_local_nickname(&self, c: &ContactRuntime, nickname: &str) -> Result<ContactRuntime> {
        let mut updated = c.clone();
        updated.row.nickname = nickname.trim().to_string();
        self.contacts.save(&updated).await
    }

    pub async fn accept_subscription(&self, session: &AccountSession, jid: &str, also_subscribe: bool) {
        let bare = bare_jid(jid);
        let _ = session.send_presence("", "", Some(&bare), Some("subscribed"), &[]);
        if also_subscribe {
            let need_sub = self
                .contacts
                .get(session.account_id, &bare)
                .map(|c| !c.we_see() && c.row.ask != "subscribe")
                .unwrap_or(true);
            if need_sub {
                let _ = session.send_presence("", "", Some(&bare), Some("subscribe"), &[]);
            }
        }
        if let Some(core) = self.core() {
            let _ = core.requests.remove(session.account_id, &bare).await;
        }
    }

    pub async fn decline_subscription(&self, session: &AccountSession, jid: &str) {
        let bare = bare_jid(jid);
        let _ = session.send_presence("", "", Some(&bare), Some("unsubscribed"), &[]);
        if let Some(core) = self.core() {
            let _ = core.requests.remove(session.account_id, &bare).await;
        }
    }

    pub fn set_sharing(
        &self,
        session: &AccountSession,
        jid: &str,
        share_mine: Option<bool>,
        see_theirs: Option<bool>,
    ) {
        let bare = bare_jid(jid);
        if let Some(s) = share_mine {
            let _ = session.send_presence(
                "",
                "",
                Some(&bare),
                Some(if s { "subscribed" } else { "unsubscribed" }),
                &[],
            );
        }
        if let Some(t) = see_theirs {
            let _ = session.send_presence(
                "",
                "",
                Some(&bare),
                Some(if t { "subscribe" } else { "unsubscribe" }),
                &[],
            );
        }
    }

    pub fn send_initial_presence(&self, session: &AccountSession) {
        let Some(core) = self.core() else {
            return;
        };
        let Some(acc) = core.accounts.get(session.account_id) else {
            return;
        };
        let mut extra = vec![Element::new("c", NS_CAPS)
            .with_attr("hash", "sha-1")
            .with_attr("node", "https://ward.chat")
            .with_attr("ver", core.disco.caps_ver())];
        if let Some(c) = self.contacts.get(acc.row.id, &acc.row.jid)
            && let Some(sha) = valid_sha1(&c.row.avatar_hash)
        {
            let mut x = Element::new("x", NS_VCARD_UPDATE);
            x.add_child(Element::new("photo", NS_VCARD_UPDATE).with_text(sha));
            extra.push(x);
        }
        let _ = session.send_presence(&acc.show, &acc.status, None, None, &extra);
    }

    pub async fn on_presence(&self, session: &AccountSession, el: &Element) {
        self.handle_presence(session, el).await;
    }

    pub async fn handle_presence(&self, session: &AccountSession, el: &Element) {
        let frm = el.attr("from").unwrap_or("").to_string();
        if frm.is_empty() {
            return;
        }
        let bare = bare_jid(&frm);
        let res = frm.split_once('/').map(|(_, r)| r.to_string()).unwrap_or_default();
        let ptype = el.attr("type").unwrap_or("").to_string();

        if matches!(
            ptype.as_str(),
            "subscribe" | "subscribed" | "unsubscribe" | "unsubscribed"
        ) {
            self.on_subscription(session, &bare, &ptype, el).await;
            return;
        }

        if let Some(core) = self.core()
            && (el.child("x", NS_MUC_USER).is_some()
                || el.child("x", NS_MUC).is_some()
                || core.muc.has_room(session.account_id, &bare))
        {
            core.muc.on_presence(session, &frm, &res, &ptype, el).await;
            return;
        }

        if bare == bare_jid(&session.jid()) {
            self.on_own_presence(session, &res, &ptype, el).await;
            return;
        }

        if self.contacts.get(session.account_id, &bare).is_none() {
            if ptype == "error" || ptype == "unavailable" {
                return;
            }
            let _ = self.contacts.ensure(session.account_id, &bare, false).await;
        }

        self.apply_contact_presence(session, &bare, &res, &ptype, el).await;
    }

    async fn on_own_presence(&self, session: &AccountSession, res: &str, ptype: &str, el: &Element) {
        if let Some(x) = el.child("x", NS_VCARD_UPDATE)
            && let Some(photo) = x.child_text("photo", NS_VCARD_UPDATE)
            && let Some(sha) = valid_sha1(&photo)
        {
            self.maybe_fetch_vcard_avatar(session, &bare_jid(&session.jid()), &sha)
                .await;
        }
        let own_res = session.bound_jid().split_once('/').map(|x| x.1.to_string()).unwrap_or_default();
        if !res.is_empty()
            && res != own_res
            && ptype != "unavailable"
            && let Some(c) = el.child("c", NS_CAPS)
            && let Some(node) = c.attr("node")
            && let Some(ver) = c.attr("ver")
            && let Some(core) = self.core()
        {
            let full = format!("{}/{res}", bare_jid(&session.jid()));
            let caps_node = format!("{node}#{ver}");
            let _ = core.disco.caps_info(session, &full, &caps_node).await;
        }
    }

    async fn apply_contact_presence(
        &self,
        session: &AccountSession,
        bare: &str,
        res: &str,
        ptype: &str,
        el: &Element,
    ) {
        let mut caps_target: Option<(String, String)> = None;
        let mut vcard_sha: Option<String> = None;

        if ptype != "unavailable" && ptype != "error" {
            if let Some(c) = el.child("c", NS_CAPS)
                && let Some(node) = c.attr("node")
                && let Some(ver) = c.attr("ver")
            {
                let full = if res.is_empty() {
                    bare.to_string()
                } else {
                    format!("{bare}/{res}")
                };
                caps_target = Some((full, format!("{node}#{ver}")));
            }
            if let Some(x) = el.child("x", NS_VCARD_UPDATE)
                && let Some(photo) = x.child_text("photo", NS_VCARD_UPDATE)
            {
                vcard_sha = valid_sha1(&photo);
            }
        }

        let updated = self.contacts.update_in_memory(session.account_id, bare, |c| {
            if ptype == "unavailable" || ptype == "error" {
                if !res.is_empty() {
                    c.resources.remove(res);
                } else {
                    c.resources.clear();
                }
                c.row.last_seen = Some(timestamp_ms());
            } else {
                let show = el
                    .child_text("show", NS_CLIENT)
                    .filter(|s| matches!(s.as_str(), "chat" | "away" | "dnd" | "xa"))
                    .unwrap_or_else(|| "available".to_string());
                let status = el.child_text("status", NS_CLIENT).unwrap_or_default();
                let priority = el
                    .child_text("priority", NS_CLIENT)
                    .and_then(|s| s.parse::<i32>().ok())
                    .unwrap_or(0);
                let idle = el
                    .child("idle", NS_IDLE)
                    .and_then(|i| i.attr("since"))
                    .and_then(parse_stamp)
                    .map(|s| s as i64);
                let caps = caps_target.as_ref().map(|(_, cv)| cv.clone()).unwrap_or_default();
                c.resources.insert(
                    res.to_string(),
                    ResourcePresence {
                        show,
                        status,
                        priority,
                        caps,
                        idle,
                    },
                );
                c.row.last_seen = Some(timestamp_ms());
            }
            let (show, status) = c.best_presence();
            c.show = show;
            c.status = status;
            c.idle_since = c
                .resources
                .values()
                .filter_map(|r| r.idle)
                .min()
                .unwrap_or(0);
        });

        if let Some(c) = updated {
            let row_save = c.row.clone();
            let _ = self.contacts.db.run(move |db| db.upsert_contact(&row_save)).await;
            if let Some(core) = self.core()
                && let Some(chat) = core.chats.find(session.account_id, bare, "chat")
            {
                core.chats.set_show(chat.row.id, &c.show);
            }
        }

        if let (Some((full, node)), Some(core)) = (caps_target, self.core())
            && let Some(sess) = core.sessions.get(session.account_id)
        {
            let c2 = core.clone();
            core.spawn(async move {
                let _ = c2.disco.caps_info(&sess, &full, &node).await;
            });
        }

        if let Some(sha) = vcard_sha {
            self.maybe_fetch_vcard_avatar(session, bare, &sha).await;
        }
    }

    async fn on_subscription(&self, session: &AccountSession, bare: &str, ptype: &str, el: &Element) {
        if self.is_blocked(session.account_id, bare) {
            return;
        }
        let Some(core) = self.core() else {
            return;
        };
        match ptype {
            "subscribe" => {
                let text = el.child_text("status", NS_CLIENT).unwrap_or_default();
                if let Some(c) = self.contacts.get(session.account_id, bare)
                    && c.row.in_roster
                    && c.we_see()
                {
                    let _ = session.send_presence("", "", Some(bare), Some("subscribed"), &[]);
                    return;
                }
                let _ = core
                    .requests
                    .add_request(session.account_id, bare, &text, "subscription", 0, "")
                    .await;
                core.emit(CoreEvent::SubscriptionRequest {
                    account_id: session.account_id,
                    jid: bare.to_string(),
                    kind: "subscribe".to_string(),
                });
                self.probe_request_encryption(session, bare).await;
            }
            "subscribed" => {
                if let Ok(mut c) = self.contacts.ensure(session.account_id, bare, false).await {
                    c.row.ask.clear();
                    c.row.subscription = if c.sees_us() { "both" } else { "to" }.into();
                    let _ = self.contacts.save(&c).await;
                }
            }
            "unsubscribed" => {
                if let Some(mut c) = self.contacts.get(session.account_id, bare) {
                    c.row.ask.clear();
                    c.row.subscription = if c.sees_us() { "from" } else { "none" }.into();
                    let _ = self.contacts.save(&c).await;
                }
            }
            "unsubscribe" => {
                let _ = session.send_presence("", "", Some(bare), Some("unsubscribed"), &[]);
            }
            _ => {}
        }
    }

    async fn probe_request_encryption(&self, session: &AccountSession, bare: &str) {
        let Some(core) = self.core() else {
            return;
        };
        let aid = session.account_id;
        let _ = core.pq.refresh_devices(session, bare, false).await;
        let _ = core.omemo.refresh(session, bare, false).await;
        let has_pq = core.pq.has_peer_devices(aid, bare);
        let has_omemo = core.omemo.has_peer_devices(aid, bare);
        if !has_pq && !has_omemo {
            core.notify_pre_quantum(None, bare, "plain");
        }
    }

    async fn on_pep_nick(
        &self,
        session: &AccountSession,
        frm: &str,
        items: &[ward_xmpp::pep::PepItem],
        retracted: &[String],
    ) {
        let bare = bare_jid(frm);
        let nick = if !retracted.is_empty() && items.is_empty() {
            String::new()
        } else {
            items
                .iter()
                .filter_map(|it| it.payload.as_ref())
                .find_map(|p| {
                    if p.name == "nick" {
                        Some(p.text().trim().to_string())
                    } else {
                        p.child_text("nick", NS_NICK)
                    }
                })
                .unwrap_or_default()
        };
        if bare == bare_jid(&session.jid())
            && let Some(core) = self.core()
        {
            core.accounts.update_runtime(session.account_id, |a| {
                a.nickname = nick.clone();
            });
            return;
        }
        if let Some(updated) = self.contacts.update_in_memory(session.account_id, &bare, |c| {
            c.row.pep_nick = nick.clone();
        }) {
            let row_save = updated.row.clone();
            let _ = self.contacts.db.run(move |db| db.upsert_contact(&row_save)).await;
            if let Some(core) = self.core()
                && let Some(chat) = core.chats.find(session.account_id, &bare, "chat")
            {
                let _ = core.chats.refresh_chat_from_contact(chat.row.id, &updated).await;
            }
        }
    }

    async fn on_pep_avatar_meta(
        &self,
        session: &AccountSession,
        frm: &str,
        items: &[ward_xmpp::pep::PepItem],
        retracted: &[String],
    ) {
        let bare = bare_jid(frm);
        if !retracted.is_empty() && items.is_empty() {
            let _ = self.set_avatar_hash(session.account_id, &bare, "", "").await;
            return;
        }
        let info = items
            .iter()
            .filter_map(|it| it.payload.as_ref())
            .find(|p| p.name == "metadata")
            .and_then(|m| m.child("info", NS_AVATAR_META));
        let Some(info) = info else {
            return;
        };
        let Some(sha) = info.attr("id").and_then(valid_sha1) else {
            return;
        };
        let Some(core) = self.core() else {
            return;
        };
        if let Some(existing_path) = avatar_path(&core.paths, &sha) {
            let _ = self
                .set_avatar_hash(session.account_id, &bare, &sha, &existing_path)
                .await;
            return;
        }
        let key = (session.account_id, bare.clone(), sha.clone());
        {
            let mut inflight = self.avatar_inflight.lock().await;
            if !inflight.insert(key.clone()) {
                return;
            }
        }
        let res = Pep::get_items(session, Some(&bare), NS_AVATAR_DATA, &[&sha], Some(1)).await;
        self.avatar_inflight.lock().await.remove(&key);
        if let Ok(data_items) = res {
            for it in data_items {
                if let Some(p) = it.payload
                    && p.name == "data"
                    && let Ok(bytes) = B64.decode(p.text().split_whitespace().collect::<String>())
                    && let Ok((actual_sha, path)) = save_avatar(&core.paths, &bytes)
                {
                    let _ = self
                        .set_avatar_hash(
                            session.account_id,
                            &bare,
                            &actual_sha,
                            &path.to_string_lossy(),
                        )
                        .await;
                    break;
                }
            }
        }
    }

    async fn maybe_fetch_vcard_avatar(&self, session: &AccountSession, bare: &str, sha: &str) {
        let Some(core) = self.core() else {
            return;
        };
        if let Some(existing) = avatar_path(&core.paths, sha) {
            let _ = self
                .set_avatar_hash(session.account_id, bare, sha, &existing)
                .await;
            return;
        }
        let key = (session.account_id, bare.to_string());
        {
            let mut inflight = self.vcard_inflight.lock().await;
            if !inflight.insert(key.clone()) {
                return;
            }
        }
        let iq = session
            .iq(
                "get",
                Some(bare),
                Element::new("vCard", NS_VCARD),
                Duration::from_secs(30),
            )
            .await;
        self.vcard_inflight.lock().await.remove(&key);
        if let Ok(res) = iq
            && let Some(vc) = res.child("vCard", NS_VCARD)
            && let Some(photo) = vc.child("PHOTO", NS_VCARD)
            && let Some(binval) = photo.child_text("BINVAL", NS_VCARD)
            && let Ok(bytes) = B64.decode(binval.split_whitespace().collect::<String>())
            && let Ok((actual_sha, path)) = save_avatar(&core.paths, &bytes)
        {
            let _ = self
                .set_avatar_hash(
                    session.account_id,
                    bare,
                    &actual_sha,
                    &path.to_string_lossy(),
                )
                .await;
        }
    }

    async fn fetch_own_avatar_vcard(&self, session: &AccountSession) -> Result<()> {
        let own = bare_jid(&session.jid());
        if let Ok(items) = Pep::get_items(session, None, NS_AVATAR_META, &[], Some(1)).await
            && !items.is_empty()
        {
            self.on_pep_avatar_meta(session, &own, &items, &[]).await;
            return Ok(());
        }
        // XEP-0153 fallback: check own vCard-temp photo when PEP avatar metadata is absent.
        if let Some(core) = self.core()
            && let Ok(res) = session
                .iq(
                    "get",
                    None,
                    Element::new("vCard", NS_VCARD),
                    Duration::from_secs(30),
                )
                .await
            && let Some(vc) = res.child("vCard", NS_VCARD)
            && let Some(photo) = vc.child("PHOTO", NS_VCARD)
            && let Some(binval) = photo.child_text("BINVAL", NS_VCARD)
            && let Ok(bytes) = B64.decode(binval.split_whitespace().collect::<String>())
            && let Ok((actual_sha, path)) = save_avatar(&core.paths, &bytes)
        {
            let _ = self
                .set_avatar_hash(
                    session.account_id,
                    &own,
                    &actual_sha,
                    &path.to_string_lossy(),
                )
                .await;
        }
        Ok(())
    }

    async fn set_avatar_hash(
        &self,
        account_id: i64,
        bare: &str,
        sha: &str,
        path: &str,
    ) -> Result<()> {
        let Some(core) = self.core() else {
            return Ok(());
        };
        if core
            .accounts
            .get(account_id)
            .is_some_and(|a| bare_jid(&a.row.jid) == bare)
        {
            core.accounts.update_runtime(account_id, |a| {
                a.avatar = path.to_string();
            });
        }
        if let Some(updated) = self.contacts.update_in_memory(account_id, bare, |c| {
            c.row.avatar_hash = sha.to_string();
            c.avatar = path.to_string();
        }) {
            let row_save = updated.row.clone();
            let _ = self.contacts.db.run(move |db| db.upsert_contact(&row_save)).await;
        }
        if let Some(chat) = core.chats.find(account_id, bare, "chat") {
            core.chats.set_avatar(chat.row.id, path);
        }
        Ok(())
    }

    /// Publish own avatar bytes via XEP-0084 (`urn:xmpp:avatar:data` + `urn:xmpp:avatar:metadata`).
    pub async fn set_own_avatar(&self, session: &AccountSession, png_bytes: Option<&[u8]>) -> Result<()> {
        let Some(core) = self.core() else {
            return Ok(());
        };
        let own = bare_jid(&session.jid());
        if let Some(data) = png_bytes {
            let (sha, path) = save_avatar(&core.paths, data)?;
            let data_el = Element::new("data", NS_AVATAR_DATA).with_text(B64.encode(data));
            Pep::publish(session, NS_AVATAR_DATA, data_el, Some(&sha), None).await?;
            let (w, h) = match image::load_from_memory(data) {
                Ok(im) => (im.width(), im.height()),
                Err(_) => (96, 96),
            };
            let mut meta = Element::new("metadata", NS_AVATAR_META);
            meta.add_child(
                Element::new("info", NS_AVATAR_META)
                    .with_attr("id", &sha)
                    .with_attr("type", "image/png")
                    .with_attr("bytes", data.len().to_string())
                    .with_attr("width", w.to_string())
                    .with_attr("height", h.to_string()),
            );
            Pep::publish(session, NS_AVATAR_META, meta, Some(&sha), None).await?;
            self.set_avatar_hash(session.account_id, &own, &sha, &path.to_string_lossy())
                .await?;
            self.send_initial_presence(session);
        } else {
            let meta = Element::new("metadata", NS_AVATAR_META);
            let _ = Pep::publish(session, NS_AVATAR_META, meta, Some("current"), None).await;
            self.set_avatar_hash(session.account_id, &own, "", "").await?;
            self.send_initial_presence(session);
        }
        Ok(())
    }

    /// Publish own display nickname via XEP-0172 (`http://jabber.org/protocol/nick`).
    pub async fn set_own_nickname(&self, session: &AccountSession, nickname: &str) -> Result<()> {
        let nick_el = Element::new("nick", NS_NICK).with_text(nickname.trim());
        Pep::publish(session, NS_NICK, nick_el, Some("current"), None).await?;
        if let Some(core) = self.core() {
            core.accounts.update_runtime(session.account_id, |a| {
                a.nickname = nickname.trim().to_string();
            });
            let _ = core
                .accounts
                .set_option(
                    session.account_id,
                    "nickname",
                    serde_json::Value::String(nickname.trim().to_string()),
                )
                .await;
        }
        Ok(())
    }

    pub async fn fetch_blocklist(&self, session: &AccountSession) -> Result<()> {
        if !session.server_features().contains(NS_BLOCKING) {
            return Ok(());
        }
        let iq = session
            .iq(
                "get",
                None,
                Element::new("blocklist", NS_BLOCKING),
                Duration::from_secs(30),
            )
            .await?;
        let mut set = BTreeSet::new();
        if let Some(bl) = iq.child("blocklist", NS_BLOCKING) {
            for item in bl.children("item", NS_BLOCKING) {
                if let Some(j) = item.attr("jid") {
                    set.insert(bare_jid(j));
                }
            }
        }
        self.apply_blocklist(session.account_id, set).await;
        Ok(())
    }

    async fn apply_blocklist(&self, account_id: i64, blocked: BTreeSet<String>) {
        let prev = {
            let mut guard = self.blocklists.write().unwrap();
            guard.insert(account_id, blocked.clone()).unwrap_or_default()
        };
        for jid in blocked.difference(&prev) {
            let j = jid.clone();
            let _ = self
                .contacts
                .db
                .run(move |db| db.set_contact_blocked(account_id, &j, true))
                .await;
            self.contacts
                .update_in_memory(account_id, jid, |c| c.row.blocked = true);
        }
        for jid in prev.difference(&blocked) {
            let j = jid.clone();
            let _ = self
                .contacts
                .db
                .run(move |db| db.set_contact_blocked(account_id, &j, false))
                .await;
            self.contacts
                .update_in_memory(account_id, jid, |c| c.row.blocked = false);
        }
    }

    pub async fn on_block_push(&self, session: &AccountSession, iq: &Element) {
        let _ = self.handle_blocking_push(session, iq).await;
    }

    pub async fn handle_blocking_push(&self, session: &AccountSession, iq: &Element) -> Result<()> {
        // XEP-0191 §3.3 / §3.4: block/unblock pushes MUST originate from the user's own bare JID (or no `from`).
        let own = bare_jid(&session.jid());
        let frm = bare_jid(iq.attr("from").unwrap_or(""));
        if !frm.is_empty() && frm != own {
            session.reply_iq_error(iq, "forbidden");
            return Ok(());
        }
        session.reply_iq_result(iq, None);
        let aid = session.account_id;
        if let Some(b) = iq.child("block", NS_BLOCKING) {
            let added: Vec<String> = b
                .children("item", NS_BLOCKING)
                .into_iter()
                .filter_map(|i| i.attr("jid").map(bare_jid))
                .collect();
            let mut current = self
                .blocklists
                .read()
                .unwrap()
                .get(&aid)
                .cloned()
                .unwrap_or_default();
            for j in &added {
                current.insert(j.clone());
            }
            self.apply_blocklist(aid, current).await;
        } else if let Some(u) = iq.child("unblock", NS_BLOCKING) {
            let items: Vec<String> = u
                .children("item", NS_BLOCKING)
                .into_iter()
                .filter_map(|i| i.attr("jid").map(bare_jid))
                .collect();
            let mut current = self
                .blocklists
                .read()
                .unwrap()
                .get(&aid)
                .cloned()
                .unwrap_or_default();
            if items.is_empty() {
                current.clear();
            } else {
                for j in &items {
                    current.remove(j);
                }
            }
            self.apply_blocklist(aid, current).await;
        }
        Ok(())
    }

    pub async fn block(&self, session: &AccountSession, jid: &str, report_spam: bool) -> Result<()> {
        let bare = bare_jid(jid);
        let mut blk = Element::new("block", NS_BLOCKING);
        let mut item = Element::new("item", NS_BLOCKING).with_attr("jid", &bare);
        if report_spam {
            let mut rep = Element::new("report", NS_REPORTING)
                .with_attr("reason", "urn:xmpp:reporting:spam");
            rep.add_child(Element::new("text", NS_REPORTING).with_text("Spam"));
            item.add_child(rep);
        }
        blk.add_child(item);
        session
            .iq("set", None, blk, Duration::from_secs(30))
            .await?;
        let mut current = self
            .blocklists
            .read()
            .unwrap()
            .get(&session.account_id)
            .cloned()
            .unwrap_or_default();
        current.insert(bare.clone());
        self.apply_blocklist(session.account_id, current).await;
        if let Some(core) = self.core() {
            let _ = core.requests.remove(session.account_id, &bare).await;
        }
        Ok(())
    }

    pub async fn unblock(&self, session: &AccountSession, jid: &str) -> Result<()> {
        let bare = bare_jid(jid);
        let mut u = Element::new("unblock", NS_BLOCKING);
        u.add_child(Element::new("item", NS_BLOCKING).with_attr("jid", &bare));
        session.iq("set", None, u, Duration::from_secs(30)).await?;
        let mut current = self
            .blocklists
            .read()
            .unwrap()
            .get(&session.account_id)
            .cloned()
            .unwrap_or_default();
        current.remove(&bare);
        self.apply_blocklist(session.account_id, current).await;
        Ok(())
    }

    /// Resolve a path relative to `paths.avatars_cache()` safely.
    pub fn avatar_file(&self, sha: &str) -> Option<PathBuf> {
        let core = self.core()?;
        let valid = valid_sha1(sha)?;
        let p = core.paths.avatars_cache().join(valid);
        p.exists().then_some(p)
    }
}
