//! History sync with the server archive (XEP-0313 MAM with XEP-0059 RSM paging)
//! and server archive preferences (XEP-0441) (mirrors `ward/core/history.py`).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tracing::{debug, info};
use ward_storage::{DbHandle, MamStateRow};
use ward_xmpp::forms::{self, DataForm, Field, FieldType, FormKind};
use ward_xmpp::stanzas::format_stamp;
use ward_xmpp::{Element, NS_MAM, XmppError};

use crate::Core;
use crate::models::ChatRuntime;
use crate::session::AccountSession;
use crate::util;
use crate::{CoreError, Result};

pub const NS_RSM: &str = "http://jabber.org/protocol/rsm";
pub const PAGE_SIZE: usize = 100;

#[derive(Debug, Clone)]
pub struct MamQuery {
    pub queryid: String,
    pub account_id: i64,
    pub archive: String,
    pub muc: bool,
    pub mode: String, // "catchup" | "scrollback"
}

#[derive(Debug, Clone)]
pub struct MamPage {
    pub complete: bool,
    pub first: String,
    pub last: String,
    /// `None` when the server omitted `<count>` in RSM `<set>` (optional per XEP-0059).
    pub count: Option<usize>,
}

pub struct HistoryService {
    core: Weak<Core>,
    db: DbHandle,
    queries: Mutex<HashMap<String, MamQuery>>,
    catching_up: Mutex<HashSet<(i64, String)>>,
}

impl HistoryService {
    pub fn new(core: Weak<Core>, db: DbHandle) -> Self {
        Self {
            core,
            db,
            queries: Mutex::new(HashMap::new()),
            catching_up: Mutex::new(HashSet::new()),
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub fn query(&self, queryid: &str) -> Option<MamQuery> {
        self.queries.lock().unwrap().get(queryid).cloned()
    }

    pub fn supported(&self, session: &AccountSession, archive: Option<&str>) -> bool {
        let is_own = archive.is_none_or(|a| a == session.jid());
        if is_own {
            return session.account_features().contains(NS_MAM);
        }
        let arch = archive.unwrap_or("");
        if session
            .services()
            .get(arch)
            .is_some_and(|i| i.features.contains(NS_MAM))
        {
            return true;
        }
        if let Some(core) = self.core()
            && let Some(room) = core.muc.room(session.account_id, arch)
        {
            return room.features.contains(NS_MAM);
        }
        false
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_page(
        &self,
        session: &AccountSession,
        archive: Option<&str>,
        mode: &str,
        muc: bool,
        with_jid: Option<&str>,
        start_secs: Option<f64>,
        after: Option<&str>,
        before: Option<&str>,
        max_items: usize,
    ) -> Result<MamPage> {
        let qid = util::random_id(10);
        let archive_bare = archive
            .map(util::bare_jid)
            .unwrap_or_else(|| session.jid());

        {
            self.queries.lock().unwrap().insert(
                qid.clone(),
                MamQuery {
                    queryid: qid.clone(),
                    account_id: session.account_id,
                    archive: archive_bare,
                    muc,
                    mode: mode.to_string(),
                },
            );
        }

        let mut q = Element::new("query", NS_MAM).with_attr("queryid", &qid);
        let mut fields = vec![Field {
            var: "FORM_TYPE".to_string(),
            field_type: FieldType::Hidden,
            values: vec![NS_MAM.to_string()],
            ..Default::default()
        }];
        if let Some(w) = with_jid.filter(|s| !s.is_empty()) {
            fields.push(Field {
                var: "with".to_string(),
                values: vec![w.to_string()],
                ..Default::default()
            });
        }
        if let Some(st) = start_secs {
            fields.push(Field {
                var: "start".to_string(),
                values: vec![format_stamp(st)],
                ..Default::default()
            });
        }
        let form = DataForm {
            kind: FormKind::Submit,
            fields,
            ..Default::default()
        };
        q.add_child(forms::to_element(&form, FormKind::Submit, false));

        let mut rsm = Element::new("set", NS_RSM);
        rsm.add_child(Element::new("max", NS_RSM).with_text(max_items.to_string()));
        if let Some(a) = after.filter(|s| !s.is_empty()) {
            rsm.add_child(Element::new("after", NS_RSM).with_text(a));
        }
        if let Some(b) = before {
            let mut bel = Element::new("before", NS_RSM);
            if !b.is_empty() {
                bel.set_text(b);
            }
            rsm.add_child(bel);
        }
        q.add_child(rsm);

        let iq_res = session.iq("set", archive, q, Duration::from_secs(60)).await;
        if let Some(core) = self.core() {
            core.messaging.drain(session.account_id).await;
        }
        self.queries.lock().unwrap().remove(&qid);

        let res = iq_res?;
        let Some(fin) = res.child("fin", NS_MAM) else {
            return Ok(MamPage {
                complete: true,
                first: String::new(),
                last: String::new(),
                count: Some(0),
            });
        };
        let complete = matches!(fin.attr("complete"), Some("true" | "1"));
        let set_el = fin.child("set", NS_RSM);
        let first = set_el
            .and_then(|s| s.child_text("first", NS_RSM))
            .unwrap_or_default();
        let last = set_el
            .and_then(|s| s.child_text("last", NS_RSM))
            .unwrap_or_default();
        let count = set_el
            .and_then(|s| s.child_text("count", NS_RSM))
            .and_then(|s| s.parse::<usize>().ok());
        Ok(MamPage {
            complete,
            first,
            last,
            count,
        })
    }

    pub async fn on_online(&self, session: &AccountSession, resumed: bool) -> Result<()> {
        if resumed || !self.supported(session, None) {
            return Ok(());
        }
        let _ = self.catch_up(session, None, false).await;
        Ok(())
    }

    pub async fn catch_up(
        &self,
        session: &AccountSession,
        archive: Option<&str>,
        muc: bool,
    ) -> usize {
        let aid = session.account_id;
        let key = archive
            .map(util::bare_jid)
            .unwrap_or_else(|| session.jid());
        {
            let mut set = self.catching_up.lock().unwrap();
            if set.contains(&(aid, key.clone())) {
                return 0;
            }
            set.insert((aid, key.clone()));
        }

        if let Some(core) = self.core() {
            core.e2e.history_sync(aid, true);
        }

        let mut pages = 0usize;
        let res: Result<()> = async {
            let key_clone = key.clone();
            let state = self
                .db
                .run(move |db| db.get_mam_state(aid, &key_clone))
                .await?;
            let mut after = state
                .as_ref()
                .map(|s| s.last_id.clone())
                .filter(|s| !s.is_empty());
            let mut start = if after.is_none() {
                let days = if muc {
                    2
                } else {
                    self.core()
                        .and_then(|c| c.accounts.get(aid))
                        .map(|a| a.option_i64("first_sync_days").max(1))
                        .unwrap_or(7)
                };
                Some(util::now_secs() - (days as f64) * 86400.0)
            } else {
                None
            };

            loop {
                let page = match self
                    .fetch_page(
                        session,
                        archive,
                        "catchup",
                        muc,
                        None,
                        start,
                        after.as_deref(),
                        None,
                        PAGE_SIZE,
                    )
                    .await
                {
                    Ok(p) => p,
                    Err(CoreError::Xmpp(XmppError::Stanza { ref condition, .. }))
                        if condition == "item-not-found" && after.is_some() =>
                    {
                        start = Some(
                            state
                                .as_ref()
                                .map(|s| (s.last_ts as f64) / 1000.0)
                                .unwrap_or_else(|| util::now_secs() - 86400.0),
                        );
                        after = None;
                        continue;
                    }
                    Err(e) => return Err(e),
                };

                pages += 1;
                let unchanged_cursor = !page.last.is_empty()
                    && after.as_deref() == Some(page.last.as_str());
                if !page.last.is_empty() {
                    after = Some(page.last.clone());
                    let st = MamStateRow {
                        account_id: aid,
                        archive: key.clone(),
                        last_id: page.last.clone(),
                        last_ts: util::now_ms(),
                        oldest_id: state
                            .as_ref()
                            .map(|s| s.oldest_id.clone())
                            .unwrap_or_default(),
                        complete: page.complete,
                    };
                    self.db.run(move |db| db.upsert_mam_state(&st)).await?;
                }
                if page.complete
                    || page.last.is_empty()
                    || unchanged_cursor
                    || page.count == Some(0)
                    || pages > 200
                {
                    break;
                }
            }
            Ok(())
        }
        .await;

        if let Err(e) = res {
            info!("history catch-up of {key} failed: {e}");
        }

        self.catching_up.lock().unwrap().remove(&(aid, key));
        if let Some(core) = self.core() {
            core.e2e.history_sync(aid, false);
        }
        pages
    }

    pub async fn resync_chat(&self, session: &AccountSession, chat: &ChatRuntime) -> Result<usize> {
        let group = chat.is_group();
        let archive = group.then_some(chat.row.jid.as_str());
        if !self.supported(session, archive) {
            return Err(CoreError::Other(
                "the server does not archive messages".into(),
            ));
        }
        let aid = session.account_id;
        let key = archive
            .map(util::bare_jid)
            .unwrap_or_else(|| session.jid());
        {
            let mut set = self.catching_up.lock().unwrap();
            if set.contains(&(aid, key.clone())) {
                return Ok(0);
            }
            set.insert((aid, key.clone()));
        }

        if let Some(core) = self.core() {
            let _ = core
                .chats
                .set_option(chat.row.id, "history_complete", serde_json::Value::Bool(false))
                .await;
            core.e2e.history_sync(aid, true);
        }

        let mut pages = 0usize;
        let mut before = String::new();
        let res: Result<()> = async {
            loop {
                let page = self
                    .fetch_page(
                        session,
                        archive,
                        "scrollback",
                        group,
                        if group { None } else { Some(&chat.row.jid) },
                        None,
                        None,
                        Some(&before),
                        PAGE_SIZE,
                    )
                    .await?;
                pages += 1;
                if page.complete
                    || page.first.is_empty()
                    || page.first == before
                    || page.count == Some(0)
                    || pages > 200
                {
                    break;
                }
                before = page.first;
            }
            Ok(())
        }
        .await;

        self.catching_up.lock().unwrap().remove(&(aid, key));
        if let Some(core) = self.core() {
            core.e2e.history_sync(aid, false);
        }
        res?;
        Ok(pages)
    }

    pub async fn fetch_older(&self, chat: &ChatRuntime) -> bool {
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
            if !mx.online() {
                return false;
            }
            return mx.backfill_room(&chat.row.jid, 100).await.unwrap_or(0) > 0;
        }
        let Some(session) = core.sessions.get(chat.row.account_id) else {
            return false;
        };
        if !session.online() {
            return false;
        }
        let group = chat.is_group();
        let archive = group.then_some(chat.row.jid.as_str());
        if !self.supported(&session, archive) {
            return false;
        }

        let cid = chat.row.id;
        let (oldest_sid, before_max) = self
            .db
            .run(move |db| {
                let sid: Option<String> = db
                    .connection()
                    .query_row(
                        "SELECT stanza_id FROM messages WHERE chat_id = ?1 \
                         AND stanza_id IS NOT NULL AND stanza_id != '' \
                         ORDER BY timestamp ASC, id ASC LIMIT 1",
                        [cid],
                        |r| r.get(0),
                    )
                    .ok();
                let max_id = db.latest_message_id(cid)?;
                Ok((sid.unwrap_or_default(), max_id))
            })
            .await
            .unwrap_or((String::new(), 0));

        let page = match self
            .fetch_page(
                &session,
                archive,
                "scrollback",
                group,
                if group { None } else { Some(&chat.row.jid) },
                None,
                None,
                Some(&oldest_sid),
                50,
            )
            .await
        {
            Ok(p) => p,
            Err(e) => {
                debug!("loading older messages failed: {e}");
                return false;
            }
        };

        let after_max = self
            .db
            .run(move |db| db.latest_message_id(cid))
            .await
            .unwrap_or(before_max);

        if page.complete || page.count == Some(0) || page.first.is_empty() {
            let _ = core
                .chats
                .set_option(cid, "history_complete", serde_json::Value::Bool(true))
                .await;
        }

        after_max > before_max
    }

    /// Run XMPP MAM catch-up on an XMPP account (1:1 account archive + joined MUC rooms)
    /// and return the number of synced pages.
    pub async fn sync_account(&self, account_id: i64) -> Result<usize> {
        let Some(core) = self.core() else {
            return Ok(0);
        };
        let Some(session) = core.sessions.get(account_id) else {
            return Ok(0);
        };
        if !session.online() {
            return Ok(0);
        }
        let mut total_pages = 0usize;
        if self.supported(&session, None) {
            total_pages += self.catch_up(&session, None, false).await;
        }
        for chat in core.chats.for_account(account_id) {
            if chat.is_group() && chat.joined && self.supported(&session, Some(&chat.row.jid)) {
                total_pages += self.catch_up(&session, Some(&chat.row.jid), true).await;
            }
        }
        Ok(total_pages)
    }

    /// XEP-0441 Get MAM preferences.
    pub async fn get_prefs(&self, session: &AccountSession) -> Result<String> {
        let res = session
            .iq("get", None, Element::new("prefs", NS_MAM), Duration::from_secs(20))
            .await?;
        Ok(res
            .child("prefs", NS_MAM)
            .and_then(|p| p.attr("default"))
            .unwrap_or("always")
            .to_string())
    }

    /// XEP-0441 Set MAM preferences.
    pub async fn set_prefs(&self, session: &AccountSession, default: &str) -> Result<()> {
        let mut p = Element::new("prefs", NS_MAM).with_attr("default", default);
        p.add_child(Element::new("always", NS_MAM));
        p.add_child(Element::new("never", NS_MAM));
        session
            .iq("set", None, p, Duration::from_secs(20))
            .await?;
        Ok(())
    }
}
