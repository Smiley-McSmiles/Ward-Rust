//! Multi-User Chat (XEP-0045), Bookmarks 2 (XEP-0402), Occupant IDs (XEP-0421),
//! Message Moderation (XEP-0425), Self-Ping (XEP-0410), and Channel Search (XEP-0433).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;
use ward_storage::util::bare_jid;
use ward_storage::OccupantRow;
use ward_xmpp::stanzas::{NS_CLIENT, NS_CONFERENCE, NS_OCCUPANT_ID, NS_STANZAS};
use ward_xmpp::{forms, pep, uri, Element};

use crate::core::Core;
use crate::models::{role_order, ChatRuntime, CoreError, CoreEvent, MucOccupant, Result};
use crate::pep::{whitelist_publish_options, Pep};
use crate::roster::{avatar_path, valid_sha1, NS_VCARD_UPDATE};
use crate::session::AccountSession;
use crate::util::timestamp_ms;

pub const NS_MUC: &str = "http://jabber.org/protocol/muc";
pub const NS_MUC_USER: &str = "http://jabber.org/protocol/muc#user";
pub const NS_MUC_OWNER: &str = "http://jabber.org/protocol/muc#owner";
pub const NS_MUC_ADMIN: &str = "http://jabber.org/protocol/muc#admin";
pub const NS_BOOKMARKS2: &str = "urn:xmpp:bookmarks:1";
pub const NS_BOOKMARKS_LEGACY: &str = "storage:bookmarks";
pub const NS_PRIVATE: &str = "jabber:iq:private";
pub const NS_MAM: &str = "urn:xmpp:mam:2";
pub const NS_HATS: &str = "urn:xmpp:hats:0";
pub const NS_PING: &str = "urn:xmpp:ping";
pub const NS_CHANNEL_SEARCH: &str = "urn:xmpp:channel-search:0";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Bookmark {
    pub jid: String,
    pub name: String,
    pub nick: String,
    pub password: String,
    pub autojoin: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomMember {
    pub jid: String,
    pub nick: String,
    pub affiliation: String,
    pub role: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelResult {
    pub jid: String,
    pub name: String,
    pub description: String,
    pub users: u64,
    pub is_open: bool,
}

#[derive(Debug, Clone)]
pub struct RoomState {
    pub chat_id: i64,
    pub account_id: i64,
    pub room_jid: String,
    pub our_nick: String,
    pub password: String,
    pub joined: bool,
    pub join_error: String,
    pub features: BTreeSet<String>,
    pub encryptable: bool,
    pub subject: String,
    pub by_nick: HashMap<String, MucOccupant>,
    pub by_occupant_id: HashMap<String, MucOccupant>,
    pub members: Vec<RoomMember>,
    pub banned: Vec<RoomMember>,
    pub info_queried: bool,
}

impl RoomState {
    fn new(chat_id: i64, account_id: i64, room_jid: &str) -> Self {
        Self {
            chat_id,
            account_id,
            room_jid: bare_jid(room_jid),
            our_nick: String::new(),
            password: String::new(),
            joined: false,
            join_error: String::new(),
            features: BTreeSet::new(),
            encryptable: false,
            subject: String::new(),
            by_nick: HashMap::new(),
            by_occupant_id: HashMap::new(),
            members: Vec::new(),
            banned: Vec::new(),
            info_queried: false,
        }
    }

    pub fn is_anonymous(&self) -> bool {
        !self.features.contains("muc_nonanonymous")
    }

    pub fn supports_occupant_id(&self) -> bool {
        self.features.contains(NS_OCCUPANT_ID)
    }

    pub fn supports_mam(&self) -> bool {
        self.features.contains(NS_MAM)
    }

    pub fn sorted_occupants(&self) -> Vec<MucOccupant> {
        let mut out: Vec<_> = self.by_nick.values().cloned().collect();
        out.sort_by(|a, b| {
            role_order(&a.role)
                .cmp(&role_order(&b.role))
                .then_with(|| a.nick.to_lowercase().cmp(&b.nick.to_lowercase()))
        });
        out
    }
}

/// Manages XEP-0045 rooms, XEP-0402 bookmarks, XEP-0421 occupant IDs, and XEP-0425 moderation.
pub struct MucService {
    core: Weak<Core>,
    rooms: RwLock<HashMap<(i64, String), RoomState>>,
    bookmarks: RwLock<HashMap<i64, HashMap<String, Bookmark>>>,
}

impl MucService {
    pub fn new(core: Weak<Core>) -> Self {
        Self {
            core,
            rooms: RwLock::new(HashMap::new()),
            bookmarks: RwLock::new(HashMap::new()),
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub fn register_pep_handlers(core: &Arc<Core>) {
        let weak = Arc::downgrade(core);
        core.pep.register(
            NS_BOOKMARKS2,
            move |session, _frm, items, retracted| {
                let weak = weak.clone();
                async move {
                    if let Some(c) = weak.upgrade() {
                        c.muc.on_bookmarks_event(&session, &items, &retracted).await;
                    }
                }
            },
            true,
        );
    }

    pub fn has_room(&self, account_id: i64, room_jid: &str) -> bool {
        self.rooms
            .read()
            .unwrap()
            .contains_key(&(account_id, bare_jid(room_jid)))
    }

    pub fn room(&self, account_id: i64, room_jid: &str) -> Option<RoomState> {
        self.rooms
            .read()
            .unwrap()
            .get(&(account_id, bare_jid(room_jid)))
            .cloned()
    }

    pub fn list_occupants(&self, account_id: i64, room_jid: &str) -> Vec<MucOccupant> {
        self.room(account_id, room_jid)
            .map(|r| r.sorted_occupants())
            .unwrap_or_default()
    }

    pub fn drop_account(&self, account_id: i64) {
        self.rooms
            .write()
            .unwrap()
            .retain(|(aid, _), _| *aid != account_id);
        self.bookmarks.write().unwrap().remove(&account_id);
    }

    pub fn on_offline(&self, account_id: i64) {
        let mut guard = self.rooms.write().unwrap();
        let mut updates = Vec::new();
        for ((aid, _), room) in guard.iter_mut() {
            if *aid == account_id {
                room.joined = false;
                room.by_nick.clear();
                updates.push(room.chat_id);
            }
        }
        drop(guard);
        if let Some(core) = self.core() {
            for cid in updates {
                core.chats.update_runtime(cid, |c| {
                    c.joined = false;
                    c.member_count = 0;
                });
            }
        }
    }

    pub async fn on_online(&self, session: &AccountSession, _resumed: bool) -> Result<()> {
        let Some(core) = self.core() else {
            return Ok(());
        };
        let _ = self.sync_bookmarks(session).await;
        let chats = core.chats.for_account(session.account_id);
        for chat in chats {
            if chat.is_group() && chat.row.open && !chat.row.archived {
                let nick = chat
                    .row
                    .options
                    .get("nick")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let password = chat
                    .row
                    .options
                    .get("password")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let _ = self
                    .join(session, &chat.row.jid, &nick, &password, true)
                    .await;
            }
        }
        Ok(())
    }

    fn default_nick(&self, account_id: i64) -> String {
        if let Some(core) = self.core()
            && let Some(acc) = core.accounts.get(account_id)
        {
            if !acc.nickname.is_empty() {
                return acc.nickname;
            }
            if !acc.row.label.is_empty() {
                return acc.row.label;
            }
            return acc
                .row
                .jid
                .split('@')
                .next()
                .unwrap_or("ward")
                .to_string();
        }
        "ward".to_string()
    }

    pub async fn join(
        &self,
        session: &AccountSession,
        room_jid: &str,
        nick: &str,
        password: &str,
        history: bool,
    ) -> Result<ChatRuntime> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let bare = bare_jid(room_jid);
        let chat = core
            .chats
            .get_or_create(session.account_id, &bare, "groupchat", "", true, false)
            .await?;

        let chosen_nick = if !nick.trim().is_empty() {
            nick.trim().to_string()
        } else if !chat.our_nick.is_empty() {
            chat.our_nick.clone()
        } else {
            self.default_nick(session.account_id)
        };

        {
            let mut guard = self.rooms.write().unwrap();
            let room = guard
                .entry((session.account_id, bare.clone()))
                .or_insert_with(|| RoomState::new(chat.row.id, session.account_id, &bare));
            room.chat_id = chat.row.id;
            room.our_nick = chosen_nick.clone();
            room.password = password.to_string();
            room.join_error.clear();
            room.by_nick.clear();
        }

        core.chats.update_runtime(chat.row.id, |c| {
            c.our_nick = chosen_nick.clone();
            c.join_error.clear();
        });

        let to = format!("{bare}/{chosen_nick}");
        let mut x = Element::new("x", NS_MUC);
        if !password.is_empty() {
            x.add_child(Element::new("password", NS_MUC).with_text(password));
        }
        if !history {
            x.add_child(Element::new("history", NS_MUC).with_attr("maxstanzas", "0"));
        } else if chat.row.last_activity > 0 {
            let secs = (chat.row.last_activity as f64) / 1000.0;
            x.add_child(
                Element::new("history", NS_MUC)
                    .with_attr("since", ward_xmpp::stanzas::format_stamp(secs)),
            );
        }
        session.send_presence("", "", Some(&to), None, &[x])?;
        Ok(core.chats.get(chat.row.id).unwrap_or(chat))
    }

    pub async fn leave(&self, session: &AccountSession, room_jid: &str, close_chat: bool) -> Result<()> {
        let bare = bare_jid(room_jid);
        let (nick, chat_id) = {
            let mut guard = self.rooms.write().unwrap();
            if let Some(room) = guard.get_mut(&(session.account_id, bare.clone())) {
                room.joined = false;
                room.by_nick.clear();
                (room.our_nick.clone(), Some(room.chat_id))
            } else {
                (String::new(), None)
            }
        };
        if !nick.is_empty() {
            let to = format!("{bare}/{nick}");
            let _ = session.send_presence("", "", Some(&to), Some("unavailable"), &[]);
        }
        if let Some(core) = self.core() {
            let cid = chat_id.or_else(|| core.chats.find(session.account_id, &bare, "groupchat").map(|c| c.row.id));
            if let Some(cid) = cid {
                core.chats.update_runtime(cid, |c| {
                    c.joined = false;
                    c.member_count = 0;
                });
                if close_chat {
                    let _ = core.chats.close(cid).await;
                }
                core.emit(CoreEvent::MucLeft {
                    chat_id: cid,
                    reason: String::new(),
                });
            }
        }
        Ok(())
    }

    pub async fn create_room(
        &self,
        session: &AccountSession,
        room_jid: &str,
        name: &str,
        preset: &str,
        nick: &str,
    ) -> Result<ChatRuntime> {
        let bare = bare_jid(room_jid);
        let chat = self.join(session, &bare, nick, "", false).await?;
        let mut fields = vec![("muc#roomconfig_roomname", vec![name.to_string()])];
        match preset {
            "public" => {
                fields.push(("muc#roomconfig_publicroom", vec!["1".into()]));
                fields.push(("muc#roomconfig_membersonly", vec!["0".into()]));
                fields.push(("muc#roomconfig_whois", vec!["moderators".into()]));
                fields.push(("muc#roomconfig_persistentroom", vec!["1".into()]));
            }
            _ => {
                fields.push(("muc#roomconfig_publicroom", vec!["0".into()]));
                fields.push(("muc#roomconfig_membersonly", vec!["1".into()]));
                fields.push(("muc#roomconfig_whois", vec!["anyone".into()]));
                fields.push(("muc#roomconfig_persistentroom", vec!["1".into()]));
            }
        }
        let _ = self.configure_room(session, &bare, &fields).await;
        if let Some(core) = self.core()
            && !name.is_empty()
        {
            let mut ch = core.chats.get(chat.row.id).unwrap_or(chat.clone());
            ch.row.name = name.to_string();
            let _ = core.chats.save(&ch.row).await;
        }
        let _ = self
            .add_bookmark(
                session,
                Bookmark {
                    jid: bare.clone(),
                    name: name.to_string(),
                    nick: nick.to_string(),
                    password: String::new(),
                    autojoin: true,
                },
            )
            .await;
        Ok(self
            .core()
            .and_then(|c| c.chats.get(chat.row.id))
            .unwrap_or(chat))
    }

    pub async fn get_config(&self, session: &AccountSession, room_jid: &str) -> Result<Option<forms::DataForm>> {
        let bare = bare_jid(room_jid);
        let res = session
            .iq(
                "get",
                Some(&bare),
                Element::new("query", NS_MUC_OWNER),
                Duration::from_secs(30),
            )
            .await?;
        Ok(res
            .child("query", NS_MUC_OWNER)
            .and_then(|q| q.child("x", forms::NS_DATA_FORMS))
            .map(|x| forms::parse(x, None)))
    }

    pub async fn configure_room(
        &self,
        session: &AccountSession,
        room_jid: &str,
        updates: &[(&str, Vec<String>)],
    ) -> Result<()> {
        let bare = bare_jid(room_jid);
        let form_el = match self.get_config(session, &bare).await? {
            Some(mut f) => {
                for (k, vals) in updates {
                    f.set_values(k, vals.clone());
                }
                forms::to_element(&f, forms::FormKind::Submit, false)
            }
            None => forms::simple(
                "http://jabber.org/protocol/muc#roomconfig",
                updates,
                forms::FormKind::Submit,
            ),
        };
        let mut q = Element::new("query", NS_MUC_OWNER);
        q.add_child(form_el);
        session
            .iq("set", Some(&bare), q, Duration::from_secs(30))
            .await?;
        self.query_room_info(session, &bare).await;
        Ok(())
    }

    pub async fn query_room_info(&self, session: &AccountSession, room_jid: &str) {
        let Some(core) = self.core() else {
            return;
        };
        let bare = bare_jid(room_jid);
        let Ok(info) = core.disco.info(session, Some(&bare), "").await else {
            return;
        };
        let encryptable = info.features.contains("muc_membersonly")
            && info.features.contains("muc_nonanonymous");
        let name = info
            .identities
            .first()
            .map(|id| id.name.clone())
            .filter(|n| !n.is_empty());

        let chat_id = {
            let mut guard = self.rooms.write().unwrap();
            let Some(room) = guard.get_mut(&(session.account_id, bare.clone())) else {
                return;
            };
            room.features = info.features.clone();
            room.encryptable = encryptable;
            room.info_queried = true;
            room.chat_id
        };

        core.chats.update_runtime(chat_id, |c| {
            c.encryptable = encryptable;
            if let Some(ref n) = name
                && c.row.name.is_empty()
            {
                c.row.name = n.clone();
            }
        });
        if let Some(chat) = core.chats.get(chat_id) {
            let _ = core.chats.save(&chat.row).await;
            core.e2e.refresh(chat_id);
        }

        if encryptable {
            let _ = self.fetch_members(session, &bare).await;
        }
    }

    pub async fn fetch_members(&self, session: &AccountSession, room_jid: &str) -> Result<Vec<RoomMember>> {
        let bare = bare_jid(room_jid);
        let mut members = Vec::new();
        for aff in ["owner", "admin", "member"] {
            let mut q = Element::new("query", NS_MUC_ADMIN);
            q.add_child(Element::new("item", NS_MUC_ADMIN).with_attr("affiliation", aff));
            if let Ok(iq) = session
                .iq("get", Some(&bare), q, Duration::from_secs(20))
                .await
                && let Some(res_q) = iq.child("query", NS_MUC_ADMIN)
            {
                for it in res_q.children("item", NS_MUC_ADMIN) {
                    if let Some(j) = it.attr("jid") {
                        members.push(RoomMember {
                            jid: bare_jid(j),
                            nick: it.attr("nick").unwrap_or("").to_string(),
                            affiliation: it.attr("affiliation").unwrap_or(aff).to_string(),
                            role: it.attr("role").unwrap_or("").to_string(),
                            reason: it.child_text("reason", NS_MUC_ADMIN).unwrap_or_default(),
                        });
                    }
                }
            }
        }
        if let Some(room) = self
            .rooms
            .write()
            .unwrap()
            .get_mut(&(session.account_id, bare))
        {
            room.members = members.clone();
        }
        Ok(members)
    }

    /// Bare JIDs of every non-self member or occupant with a known real JID (for PQ/OMEMO encryption).
    pub fn encryption_recipients(&self, chat: &ChatRuntime) -> Vec<String> {
        let Some(room) = self.room(chat.row.account_id, &chat.row.jid) else {
            return Vec::new();
        };
        let own_jid = self
            .core()
            .and_then(|c| c.accounts.get(chat.row.account_id))
            .map(|a| bare_jid(&a.row.jid))
            .unwrap_or_default();
        let mut out = BTreeSet::new();
        for m in &room.members {
            if !m.jid.is_empty() && m.jid != own_jid {
                out.insert(m.jid.clone());
            }
        }
        for occ in room.by_nick.values() {
            if !occ.real_jid.is_empty() && bare_jid(&occ.real_jid) != own_jid {
                out.insert(bare_jid(&occ.real_jid));
            }
        }
        out.into_iter().collect()
    }

    pub async fn on_presence(
        &self,
        session: &AccountSession,
        frm: &str,
        res: &str,
        ptype: &str,
        el: &Element,
    ) {
        self.apply_presence(Some(session), session.account_id, frm, res, ptype, el)
            .await;
    }

    pub async fn apply_presence(
        &self,
        session: Option<&AccountSession>,
        account_id: i64,
        frm: &str,
        res: &str,
        ptype: &str,
        el: &Element,
    ) {
        let Some(core) = self.core() else {
            return;
        };
        let bare = bare_jid(frm);
        let nick = res.to_string();

        if ptype == "error" {
            let msg = el
                .child("error", NS_CLIENT)
                .and_then(|e| e.child_text("text", NS_STANZAS))
                .unwrap_or_else(|| "Failed to join group".to_string());
            if let Some(room) = self
                .rooms
                .write()
                .unwrap()
                .get_mut(&(account_id, bare.clone()))
            {
                room.joined = false;
                room.join_error = msg.clone();
                let cid = room.chat_id;
                core.chats.update_runtime(cid, |c| {
                    c.joined = false;
                    c.join_error = msg.clone();
                });
            }
            return;
        }

        let Some(chat) = core.chats.find(account_id, &bare, "groupchat") else {
            return;
        };
        let chat_id = chat.row.id;

        let x = el.child("x", NS_MUC_USER);
        let item = x.and_then(|x| x.child("item", NS_MUC_USER));
        let statuses: BTreeSet<u16> = x
            .map(|x| {
                x.children("status", NS_MUC_USER)
                    .into_iter()
                    .filter_map(|s| s.attr("code").and_then(|c| c.parse::<u16>().ok()))
                    .collect()
            })
            .unwrap_or_default();

        let is_self = statuses.contains(&110)
            || self
                .room(account_id, &bare)
                .is_some_and(|r| !r.our_nick.is_empty() && r.our_nick == nick);

        let occ_id = el
            .child("occupant-id", NS_OCCUPANT_ID)
            .and_then(|o| o.attr("id"))
            .unwrap_or("")
            .to_string();

        let real_jid = item
            .and_then(|i| i.attr("jid"))
            .map(bare_jid)
            .unwrap_or_default();
        let role = item
            .and_then(|i| i.attr("role"))
            .unwrap_or(if ptype == "unavailable" {
                "none"
            } else {
                "participant"
            })
            .to_string();
        let affiliation = item
            .and_then(|i| i.attr("affiliation"))
            .unwrap_or("none")
            .to_string();

        if ptype == "unavailable" {
            let mut renamed_to: Option<String> = None;
            if let Some(room) = self
                .rooms
                .write()
                .unwrap()
                .get_mut(&(account_id, bare.clone()))
            {
                if statuses.contains(&303)
                    && let Some(new_nick) = item.and_then(|i| i.attr("nick"))
                    && !new_nick.is_empty()
                {
                    if let Some(mut old) = room.by_nick.remove(&nick) {
                        old.nick = new_nick.to_string();
                        room.by_nick.insert(new_nick.to_string(), old);
                    }
                    if is_self {
                        room.our_nick = new_nick.to_string();
                        renamed_to = Some(new_nick.to_string());
                    }
                } else {
                    room.by_nick.remove(&nick);
                    if is_self {
                        room.joined = false;
                    }
                }
            }
            if let Some(new_nick) = renamed_to {
                core.chats.update_runtime(chat_id, |c| {
                    c.our_nick = new_nick;
                });
            } else if is_self && !statuses.contains(&303) {
                let reason = if statuses.contains(&301) {
                    "banned"
                } else if statuses.contains(&307) {
                    "kicked"
                } else {
                    ""
                };
                core.chats.update_runtime(chat_id, |c| {
                    c.joined = false;
                });
                core.emit(CoreEvent::MucLeft {
                    chat_id,
                    reason: reason.to_string(),
                });
            }
        } else {
            let show = el
                .child_text("show", NS_CLIENT)
                .unwrap_or_else(|| "available".to_string());
            let status = el.child_text("status", NS_CLIENT).unwrap_or_default();
            let avatar = el
                .child("x", NS_VCARD_UPDATE)
                .and_then(|v| v.child_text("photo", NS_VCARD_UPDATE))
                .and_then(|s| valid_sha1(&s))
                .and_then(|sha| avatar_path(&core.paths, &sha))
                .unwrap_or_default();
            let hats = el
                .child("hats", NS_HATS)
                .map(|h| {
                    h.children("hat", NS_HATS)
                        .into_iter()
                        .filter_map(|hat| hat.attr("title"))
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();

            let occ = MucOccupant {
                nick: nick.clone(),
                real_jid: real_jid.clone(),
                occupant_id: occ_id.clone(),
                role: role.clone(),
                affiliation: affiliation.clone(),
                show,
                status,
                avatar,
                hats,
                is_self,
            };

            let mut need_info = false;
            {
                let mut guard = self.rooms.write().unwrap();
                let room = guard
                    .entry((account_id, bare.clone()))
                    .or_insert_with(|| RoomState::new(chat_id, account_id, &bare));
                if !nick.is_empty() {
                    room.by_nick.insert(nick.clone(), occ.clone());
                }
                if !occ_id.is_empty() {
                    room.by_occupant_id.insert(occ_id.clone(), occ.clone());
                }
                if is_self {
                    room.joined = true;
                    room.our_nick = nick.clone();
                    if !room.info_queried {
                        need_info = true;
                    }
                }
            }

            if !occ_id.is_empty() {
                let occ_row = OccupantRow {
                    chat_id,
                    occupant_id: occ_id,
                    nick: nick.clone(),
                    real_jid,
                    last_seen: timestamp_ms(),
                };
                let _ = core.db.run(move |db| db.upsert_occupant(&occ_row)).await;
            }

            if is_self {
                core.chats.update_runtime(chat_id, |c| {
                    c.joined = true;
                    c.join_error.clear();
                    c.our_nick = nick.clone();
                    c.our_role = role;
                    c.our_affiliation = affiliation;
                });
                core.emit(CoreEvent::MucJoined { chat_id });
                if need_info && let Some(sess) = session {
                    self.query_room_info(sess, &bare).await;
                }
            }
        }

        let count = self
            .room(account_id, &bare)
            .map(|r| r.by_nick.len() as i64)
            .unwrap_or(0);
        core.chats.update_runtime(chat_id, |c| {
            c.member_count = count;
        });
        core.emit(CoreEvent::OccupantsChanged { chat_id });
    }

    pub async fn on_subject(
        &self,
        session: &AccountSession,
        room_jid: &str,
        subject: &str,
    ) {
        let bare = bare_jid(room_jid);
        let chat_id = {
            let mut guard = self.rooms.write().unwrap();
            let Some(room) = guard.get_mut(&(session.account_id, bare)) else {
                return;
            };
            room.subject = subject.to_string();
            room.chat_id
        };
        if let Some(core) = self.core() {
            core.chats.update_runtime(chat_id, |c| {
                c.subject = subject.to_string();
            });
        }
    }

    pub async fn set_subject(&self, session: &AccountSession, room_jid: &str, subject: &str) -> Result<()> {
        let bare = bare_jid(room_jid);
        let mut m = session.new_message(&bare, "groupchat", None);
        m.add_child(Element::new("subject", NS_CLIENT).with_text(subject));
        session.send_stanza(m)
    }

    pub async fn change_nick(&self, session: &AccountSession, room_jid: &str, new_nick: &str) -> Result<()> {
        let bare = bare_jid(room_jid);
        let to = format!("{bare}/{}", new_nick.trim());
        session.send_presence("", "", Some(&to), None, &[])?;
        if let Some(room) = self
            .rooms
            .write()
            .unwrap()
            .get_mut(&(session.account_id, bare))
        {
            room.our_nick = new_nick.trim().to_string();
        }
        Ok(())
    }

    pub async fn invite(
        &self,
        session: &AccountSession,
        room_jid: &str,
        invitee_jid: &str,
        reason: &str,
        mediated: bool,
    ) -> Result<()> {
        let bare_room = bare_jid(room_jid);
        let bare_user = bare_jid(invitee_jid);
        if mediated {
            let mut msg = session.new_message(&bare_room, "normal", None);
            let mut x = Element::new("x", NS_MUC_USER);
            let mut inv = Element::new("invite", NS_MUC_USER).with_attr("to", &bare_user);
            if !reason.is_empty() {
                inv.add_child(Element::new("reason", NS_MUC_USER).with_text(reason));
            }
            x.add_child(inv);
            msg.add_child(x);
            session.send_stanza(msg)
        } else {
            let mut msg = session.new_message(&bare_user, "normal", None);
            let mut x = Element::new("x", NS_CONFERENCE).with_attr("jid", &bare_room);
            if !reason.is_empty() {
                x.set_attr("reason", reason);
            }
            msg.add_child(x);
            session.send_stanza(msg)
        }
    }

    pub async fn send_pm(
        &self,
        session: &AccountSession,
        room_jid: &str,
        nick: &str,
        text: &str,
    ) -> Result<()> {
        let bare = bare_jid(room_jid);
        let to = format!("{bare}/{nick}");
        let mut msg = session.new_message(&to, "chat", None);
        msg.add_child(Element::new("body", NS_CLIENT).with_text(text));
        msg.add_child(Element::new("x", NS_MUC_USER));
        session.send_stanza(msg)
    }

    pub async fn kick(
        &self,
        session: &AccountSession,
        room_jid: &str,
        nick: &str,
        reason: &str,
    ) -> Result<()> {
        self.set_role(session, room_jid, nick, "none", reason).await
    }

    pub async fn set_role(
        &self,
        session: &AccountSession,
        room_jid: &str,
        nick: &str,
        role: &str,
        reason: &str,
    ) -> Result<()> {
        let bare = bare_jid(room_jid);
        let mut q = Element::new("query", NS_MUC_ADMIN);
        let mut item = Element::new("item", NS_MUC_ADMIN)
            .with_attr("nick", nick)
            .with_attr("role", role);
        if !reason.is_empty() {
            item.add_child(Element::new("reason", NS_MUC_ADMIN).with_text(reason));
        }
        q.add_child(item);
        session
            .iq("set", Some(&bare), q, Duration::from_secs(20))
            .await?;
        Ok(())
    }

    pub async fn set_affiliation(
        &self,
        session: &AccountSession,
        room_jid: &str,
        jid: &str,
        affiliation: &str,
        reason: &str,
    ) -> Result<()> {
        let bare = bare_jid(room_jid);
        let mut q = Element::new("query", NS_MUC_ADMIN);
        let mut item = Element::new("item", NS_MUC_ADMIN)
            .with_attr("jid", bare_jid(jid))
            .with_attr("affiliation", affiliation);
        if !reason.is_empty() {
            item.add_child(Element::new("reason", NS_MUC_ADMIN).with_text(reason));
        }
        q.add_child(item);
        session
            .iq("set", Some(&bare), q, Duration::from_secs(20))
            .await?;
        Ok(())
    }

    /// XEP-0425 Message Moderation (`urn:xmpp:message-moderate:1` with legacy v0 fallback).
    pub async fn moderate(
        &self,
        session: &AccountSession,
        room_jid: &str,
        stanza_id: &str,
        reason: &str,
    ) -> Result<()> {
        let bare = bare_jid(room_jid);
        let [mod_v1, mod_v0] = ward_xmpp::stanzas::moderation_request(stanza_id, reason);
        let prefer_v0 = self.room(session.account_id, &bare).is_some_and(|r| {
            !r.features.contains(ward_xmpp::stanzas::NS_MODERATE)
                && r.features.contains(ward_xmpp::stanzas::NS_MODERATE_0)
        });
        let (first, fallback) = if prefer_v0 {
            (mod_v0, mod_v1)
        } else {
            (mod_v1, mod_v0)
        };
        match session
            .iq("set", Some(&bare), first, Duration::from_secs(20))
            .await
        {
            Ok(_) => Ok(()),
            Err(CoreError::Xmpp(ward_xmpp::XmppError::Stanza { ref condition, .. }))
                if matches!(
                    condition.as_str(),
                    "feature-not-implemented" | "service-unavailable"
                ) =>
            {
                session
                    .iq("set", Some(&bare), fallback, Duration::from_secs(20))
                    .await?;
                Ok(())
            }
            Err(e) => Err(e),
        }
    }

    /// XEP-0410 MUC Self-Ping check; returns true if still joined.
    pub async fn self_ping(&self, session: &AccountSession, room_jid: &str) -> bool {
        let bare = bare_jid(room_jid);
        let Some(room) = self.room(session.account_id, &bare) else {
            return false;
        };
        if room.our_nick.is_empty() {
            return false;
        }
        let target = format!("{bare}/{}", room.our_nick);
        session
            .iq(
                "get",
                Some(&target),
                Element::new("ping", NS_PING),
                Duration::from_secs(15),
            )
            .await
            .is_ok()
    }

    // ------------------------------------------------------------------ Bookmarks (XEP-0402 + legacy)

    pub async fn sync_bookmarks(&self, session: &AccountSession) -> Result<Vec<Bookmark>> {
        let mut map = HashMap::new();
        if let Ok(items) = Pep::get_items(session, None, NS_BOOKMARKS2, &[], None).await {
            for it in items {
                if let Some(b) = parse_bookmark_item(&it) {
                    map.insert(b.jid.clone(), b);
                }
            }
        }
        if map.is_empty() {
            let mut q = Element::new("query", NS_PRIVATE);
            q.add_child(Element::new("storage", NS_BOOKMARKS_LEGACY));
            if let Ok(iq) = session
                .iq("get", None, q, Duration::from_secs(20))
                .await
                && let Some(st) = iq
                    .child("query", NS_PRIVATE)
                    .and_then(|q| q.child("storage", NS_BOOKMARKS_LEGACY))
            {
                for conf in st.children("conference", NS_BOOKMARKS_LEGACY) {
                    let jid = bare_jid(conf.attr("jid").unwrap_or(""));
                    if jid.is_empty() {
                        continue;
                    }
                    let b = Bookmark {
                        jid: jid.clone(),
                        name: conf.attr("name").unwrap_or("").to_string(),
                        nick: conf.child_text("nick", NS_BOOKMARKS_LEGACY).unwrap_or_default(),
                        password: conf.child_text("password", NS_BOOKMARKS_LEGACY).unwrap_or_default(),
                        autojoin: matches!(conf.attr("autojoin"), Some("true" | "1")),
                    };
                    map.insert(jid, b);
                }
            }
        }
        let list: Vec<_> = map.values().cloned().collect();
        self.bookmarks
            .write()
            .unwrap()
            .insert(session.account_id, map);
        self.apply_autojoin_bookmarks(session, &list).await;
        Ok(list)
    }

    async fn apply_autojoin_bookmarks(&self, session: &AccountSession, bookmarks: &[Bookmark]) {
        let Some(core) = self.core() else {
            return;
        };
        for b in bookmarks {
            if !b.autojoin {
                continue;
            }
            if let Ok(mut chat) = core
                .chats
                .get_or_create(session.account_id, &b.jid, "groupchat", &b.name, true, false)
                .await
            {
                if !b.nick.is_empty() {
                    let _ = core
                        .chats
                        .set_option(chat.row.id, "nick", json!(b.nick))
                        .await;
                    chat.our_nick = b.nick.clone();
                }
                if !b.password.is_empty() {
                    let _ = core
                        .chats
                        .set_option(chat.row.id, "password", json!(b.password))
                        .await;
                }
                if !self.room(session.account_id, &b.jid).is_some_and(|r| r.joined) {
                    let _ = self
                        .join(session, &b.jid, &b.nick, &b.password, true)
                        .await;
                }
            }
        }
    }

    pub async fn add_bookmark(&self, session: &AccountSession, bm: Bookmark) -> Result<()> {
        let bare = bare_jid(&bm.jid);
        let mut conf = Element::new("conference", NS_BOOKMARKS2)
            .with_attr("autojoin", if bm.autojoin { "true" } else { "false" });
        if !bm.name.is_empty() {
            conf.set_attr("name", &bm.name);
        }
        if !bm.nick.is_empty() {
            conf.add_child(Element::new("nick", NS_BOOKMARKS2).with_text(&bm.nick));
        }
        if !bm.password.is_empty() {
            conf.add_child(Element::new("password", NS_BOOKMARKS2).with_text(&bm.password));
        }
        Pep::publish(
            session,
            NS_BOOKMARKS2,
            conf,
            Some(&bare),
            Some(&whitelist_publish_options()),
        )
        .await?;
        self.bookmarks
            .write()
            .unwrap()
            .entry(session.account_id)
            .or_default()
            .insert(bare, bm);
        Ok(())
    }

    pub async fn remove_bookmark(&self, session: &AccountSession, room_jid: &str) -> Result<()> {
        let bare = bare_jid(room_jid);
        Pep::retract(session, NS_BOOKMARKS2, &bare, true).await?;
        if let Some(m) = self.bookmarks.write().unwrap().get_mut(&session.account_id) {
            m.remove(&bare);
        }
        Ok(())
    }

    async fn on_bookmarks_event(
        &self,
        session: &AccountSession,
        items: &[pep::PepItem],
        retracted: &[String],
    ) {
        let mut added = Vec::new();
        {
            let mut guard = self.bookmarks.write().unwrap();
            let map = guard.entry(session.account_id).or_default();
            for r in retracted {
                map.remove(&bare_jid(r));
            }
            for it in items {
                if let Some(bm) = parse_bookmark_item(it) {
                    added.push(bm.clone());
                    map.insert(bm.jid.clone(), bm);
                }
            }
        }
        self.apply_autojoin_bookmarks(session, &added).await;
    }

    /// XEP-0433 Extended Channel Search.
    pub async fn search_channels(
        &self,
        session: &AccountSession,
        service: &str,
        query: &str,
    ) -> Result<Vec<ChannelResult>> {
        let mut search = Element::new("search", NS_CHANNEL_SEARCH);
        search.add_child(forms::simple(
            "urn:xmpp:channel-search:0:search-params",
            &[("q", vec![query.to_string()])],
            forms::FormKind::Submit,
        ));
        let iq = session
            .iq("get", Some(service), search, Duration::from_secs(20))
            .await?;
        let mut out = Vec::new();
        if let Some(res) = iq.child("result", NS_CHANNEL_SEARCH) {
            for item in res.children("item", NS_CHANNEL_SEARCH) {
                let jid = bare_jid(
                    item.attr("address")
                        .or_else(|| item.attr("jid"))
                        .unwrap_or(""),
                );
                if jid.is_empty() {
                    continue;
                }
                out.push(ChannelResult {
                    jid,
                    name: item.attr("name").unwrap_or("").to_string(),
                    description: item.child_text("description", NS_CHANNEL_SEARCH).unwrap_or_default(),
                    users: item
                        .attr("nusers")
                        .or_else(|| item.attr("users"))
                        .and_then(|u| u.parse::<u64>().ok())
                        .unwrap_or(0),
                    is_open: item.attr("is-open").is_none_or(|v| v != "false" && v != "0"),
                });
            }
        }
        Ok(out)
    }

    /// Format an `xmpp:room@muc?join` invite URI.
    pub fn room_address(room_jid: &str) -> String {
        uri::build_xmpp(
            &bare_jid(room_jid),
            "join",
            &BTreeMap::new(),
            &BTreeMap::new(),
            &BTreeMap::new(),
        )
    }
}

fn parse_bookmark_item(it: &pep::PepItem) -> Option<Bookmark> {
    let payload = it.payload.as_ref()?;
    if payload.name != "conference" {
        return None;
    }
    let jid = bare_jid(&it.id);
    if jid.is_empty() {
        return None;
    }
    Some(Bookmark {
        jid,
        name: payload.attr("name").unwrap_or("").to_string(),
        nick: payload.child_text("nick", NS_BOOKMARKS2).unwrap_or_default(),
        password: payload.child_text("password", NS_BOOKMARKS2).unwrap_or_default(),
        autojoin: matches!(payload.attr("autojoin"), Some("true" | "1")),
    })
}
