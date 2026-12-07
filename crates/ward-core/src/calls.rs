//! Voice & video calls: wraps `ward_calls::CallCoordinator`, XEP-0215 TURN/STUN
//! discovery, JMI/Jingle stanza routing, call timers, and chat call-log persistence.

use std::collections::HashMap;
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use serde_json::json;
use tokio::sync::Mutex;
use tokio::task::JoinHandle;
use ward_calls::service::call_summary;
use ward_calls::turn::{
    build_extdisco_request, credentials_for, parse_manual, TurnCache, NS_EXTDISCO1,
};
use ward_calls::{
    CallCoordinator, CallEndReason, CallEvent, CallInfo, CallState, IceServer, OutboundSignal,
    NS_EXTDISCO,
};
use ward_storage::util::bare_jid;
use ward_storage::NewMessage;
use ward_xmpp::stanzas::NS_HINTS;
use ward_xmpp::Element;

use crate::core::Core;
use crate::models::{CoreError, CoreEvent, Result};
use crate::session::AccountSession;
use crate::util::{timestamp_ms, timestamp_secs};

const RING_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

/// Bridges `ward_calls::CallCoordinator` with `AccountSession` stanzas and chat history.
pub struct CallService {
    core: Weak<Core>,
    coordinator: Mutex<CallCoordinator>,
    turn_cache: Mutex<TurnCache>,
    timers: Mutex<HashMap<(i64, String), JoinHandle<()>>>,
    traces: RwLock<HashMap<(i64, String), Vec<String>>>,
}

impl CallService {
    pub fn new(core: Weak<Core>) -> Self {
        Self {
            core,
            coordinator: Mutex::new(CallCoordinator::new(Vec::new(), false)),
            turn_cache: Mutex::new(TurnCache::new()),
            timers: Mutex::new(HashMap::new()),
            traces: RwLock::new(HashMap::new()),
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    /// Spawn the background listener that forwards `CallEvent`s to `CoreEvent::CallUpdated`
    /// and writes completed/incoming calls into the chat timeline.
    pub async fn start_event_pump(&self) -> JoinHandle<()> {
        let mut rx = self.coordinator.lock().await.subscribe();
        let weak = self.core.clone();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ev) => {
                        let Some(core) = weak.upgrade() else {
                            break;
                        };
                        match ev {
                            CallEvent::Added(info) | CallEvent::Updated(info) => {
                                core.emit(CoreEvent::CallUpdated(info));
                            }
                            CallEvent::Incoming(info) => {
                                core.calls.record_call(&info, false).await;
                                core.emit(CoreEvent::CallUpdated(info));
                            }
                            CallEvent::Ended {
                                info,
                                summary: _,
                                duration_secs,
                            } => {
                                core.calls.cancel_timer(info.account_id, &info.sid).await;
                                let dur = if info.end_reason == Some(CallEndReason::Ended) {
                                    duration_secs
                                } else {
                                    0
                                };
                                core.calls.record_call_with_duration(&info, dur, false).await;
                                core.emit(CoreEvent::CallUpdated(info));
                            }
                            CallEvent::Trace {
                                account_id,
                                sid,
                                message,
                            } => {
                                let mut guard = core.calls.traces.write().unwrap();
                                let list = guard.entry((account_id, sid)).or_default();
                                list.push(message);
                                if list.len() > 200 {
                                    list.remove(0);
                                }
                            }
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
        })
    }

    pub async fn list_calls(&self) -> Vec<CallInfo> {
        self.coordinator.lock().await.list_calls()
    }

    pub async fn active_call(&self) -> Option<CallInfo> {
        self.coordinator.lock().await.active_call().cloned()
    }

    pub async fn get_call_info(&self, account_id: i64, sid: &str) -> Option<CallInfo> {
        self.coordinator.lock().await.get_call_info(account_id, sid)
    }

    pub fn trace_log(&self, account_id: i64, sid: &str) -> Vec<String> {
        self.traces
            .read()
            .unwrap()
            .get(&(account_id, sid.to_string()))
            .cloned()
            .unwrap_or_default()
    }

    pub fn manual_ice_servers(&self) -> Vec<IceServer> {
        let Some(core) = self.core() else {
            return Vec::new();
        };
        let manual_stun = core.settings.get_str("calls.stun");
        let manual_turn = core.settings.get_str("calls.turn");
        let relay_only = core.settings.get_bool("calls.relay_only");
        let mut servers = Vec::new();
        if !relay_only {
            servers.extend(parse_manual(&manual_stun, "stun"));
        }
        servers.extend(parse_manual(&manual_turn, "turn"));
        self.apply_manual_credentials(&core, &mut servers);
        servers
    }

    fn apply_manual_credentials(&self, core: &Core, servers: &mut [IceServer]) {
        let secret = core.settings.get_str("calls.turn_secret");
        let user = core.settings.get_str("calls.turn_user");
        let pass = core.settings.get_str("calls.turn_password");
        let ttl = core.settings.get_i64("calls.turn_ttl").max(60) as u64;
        for srv in servers.iter_mut() {
            if matches!(srv.kind.as_str(), "turn" | "turns")
                && srv.username.as_deref().unwrap_or("").is_empty()
            {
                let (u, p) = credentials_for(
                    srv,
                    (!secret.is_empty()).then_some(secret.as_str()),
                    &user,
                    &pass,
                    ttl,
                );
                if !u.is_empty() {
                    srv.username = Some(u);
                    srv.password = Some(p);
                }
            }
        }
    }

    pub async fn refresh_turn(&self, session: &AccountSession) -> Vec<IceServer> {
        let Some(core) = self.core() else {
            return Vec::new();
        };
        let discover = core.settings.get_bool("calls.discover");
        let manual_stun = core.settings.get_str("calls.stun");
        let manual_turn = core.settings.get_str("calls.turn");
        let relay_only = core.settings.get_bool("calls.relay_only");
        let now = timestamp_secs().max(0) as u64;

        if discover {
            let need_fetch = self
                .turn_cache
                .lock()
                .await
                .get_valid(session.account_id, now)
                .is_none();
            if need_fetch {
                let domain = session.domain();
                let mut found = Vec::new();
                for ns in [NS_EXTDISCO, NS_EXTDISCO1] {
                    let req = build_extdisco_request(ns);
                    match session
                        .iq("get", Some(&domain), req, Duration::from_secs(10))
                        .await
                    {
                        Ok(iq) => {
                            let servers = self
                                .turn_cache
                                .lock()
                                .await
                                .store_from_element(session.account_id, &iq, now);
                            tracing::debug!(
                                account_id = session.account_id,
                                domain = %domain,
                                ns,
                                count = servers.len(),
                                "XEP-0215 TURN/STUN discovery completed"
                            );
                            if !servers.is_empty() {
                                found = servers;
                                break;
                            }
                        }
                        Err(e) => {
                            tracing::debug!(
                                account_id = session.account_id,
                                domain = %domain,
                                ns,
                                error = %e,
                                "XEP-0215 discovery query failed"
                            );
                        }
                    }
                }
                let _ = found;
            }
        }

        let mut servers = if discover {
            self.turn_cache.lock().await.combined_servers(
                session.account_id,
                &manual_stun,
                &manual_turn,
                relay_only,
                now,
            )
        } else {
            self.manual_ice_servers()
        };
        self.apply_manual_credentials(&core, &mut servers);
        servers
    }

    async fn sync_ice_config(&self, session: &AccountSession) {
        let servers = self.refresh_turn(session).await;
        let relay_only = self
            .core()
            .is_some_and(|c| c.settings.get_bool("calls.relay_only"));
        let mut coord = self.coordinator.lock().await;
        coord.set_ice_servers(servers);
        coord.set_relay_only(relay_only);
    }

    pub async fn start_call(
        &self,
        account_id: i64,
        peer_jid: &str,
        video: bool,
    ) -> Result<CallInfo> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let session = core
            .sessions
            .get(account_id)
            .ok_or_else(|| CoreError::NotConnected("account offline".into()))?;
        if !session.online() {
            return Err(CoreError::NotConnected("account offline".into()));
        }
        self.sync_ice_config(&session).await;
        let (info, signal) = self
            .coordinator
            .lock()
            .await
            .start_outgoing(account_id, &bare_jid(peer_jid), video)?;
        self.record_call(&info, false).await;
        self.dispatch_signals(&session, vec![signal]).await;
        self.arm_ring_timeout(account_id, &info.sid).await;
        Ok(info)
    }

    pub async fn accept(&self, account_id: i64, sid: &str, video: Option<bool>) -> Result<()> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let session = core
            .sessions
            .get(account_id)
            .ok_or_else(|| CoreError::NotConnected("account offline".into()))?;
        self.sync_ice_config(&session).await;
        let own_jid = bare_jid(&session.jid());
        let bound_jid = session.bound_jid();
        let signals = self
            .coordinator
            .lock()
            .await
            .accept_incoming(account_id, sid, &own_jid, video)
            .await?;
        self.dispatch_signals(&session, signals).await;
        let has_offer = self
            .coordinator
            .lock()
            .await
            .get_call(account_id, sid)
            .is_some_and(|c| c.offer.is_some());
        if has_offer {
            let answer_sig = self
                .coordinator
                .lock()
                .await
                .answer_media(account_id, sid, &bound_jid)
                .await?;
            self.dispatch_signals(&session, vec![answer_sig]).await;
        }
        self.arm_connect_timeout(account_id, sid).await;
        Ok(())
    }

    pub async fn decline(&self, account_id: i64, sid: &str) -> Result<()> {
        let signals = self
            .coordinator
            .lock()
            .await
            .decline_incoming(account_id, sid)
            .await?;
        if let Some(core) = self.core()
            && let Some(session) = core.sessions.get(account_id)
        {
            self.dispatch_signals(&session, signals).await;
        }
        Ok(())
    }

    pub async fn hang_up(&self, account_id: i64, sid: &str) -> Result<()> {
        let signals = self
            .coordinator
            .lock()
            .await
            .hang_up(account_id, sid)
            .await?;
        if let Some(core) = self.core()
            && let Some(session) = core.sessions.get(account_id)
        {
            self.dispatch_signals(&session, signals).await;
        }
        Ok(())
    }

    pub async fn set_muted(&self, account_id: i64, sid: &str, muted: bool) {
        self.coordinator
            .lock()
            .await
            .set_muted(account_id, sid, muted);
    }

    pub async fn set_camera(&self, account_id: i64, sid: &str, enabled: bool) {
        self.coordinator
            .lock()
            .await
            .set_camera(account_id, sid, enabled);
    }

    pub async fn set_screen(&self, account_id: i64, sid: &str, enabled: bool) -> Result<()> {
        self.coordinator
            .lock()
            .await
            .set_screen(account_id, sid, enabled)?;
        Ok(())
    }

    pub async fn account_offline(&self, account_id: i64) {
        self.coordinator.lock().await.account_offline(account_id).await;
    }

    pub async fn handle_jmi(
        &self,
        session: &AccountSession,
        from_jid: &str,
        to_jid: &str,
        jmi_el: &Element,
        outgoing_msg: bool,
        archived: bool,
    ) {
        let Some(core) = self.core() else {
            return;
        };
        let enabled = core.settings.get_bool("calls.enabled");
        let blocked = core.roster.is_blocked(session.account_id, from_jid);
        let own_jid = bare_jid(&session.jid());
        let Ok(signals) = self
            .coordinator
            .lock()
            .await
            .handle_jmi(
                session.account_id,
                &own_jid,
                from_jid,
                to_jid,
                jmi_el,
                outgoing_msg,
                archived,
                enabled,
                blocked,
            )
            .await
        else {
            return;
        };
        self.dispatch_signals(session, signals).await;

        if let Some((kind, sid, _, _)) = ward_calls::jingle::parse_jmi(jmi_el) {
            if kind == ward_calls::jingle::JmiKind::Propose && !archived && !outgoing_msg {
                self.arm_ring_timeout(session.account_id, &sid).await;
            } else if matches!(
                kind,
                ward_calls::jingle::JmiKind::Proceed | ward_calls::jingle::JmiKind::Accept
            ) && !outgoing_msg
            {
                let should_init = self
                    .coordinator
                    .lock()
                    .await
                    .get_call_info(session.account_id, &sid)
                    .is_some_and(|i| i.outgoing && i.state == CallState::Connecting);
                if should_init {
                    self.sync_ice_config(session).await;
                    let bound = session.bound_jid();
                    if let Ok(sig) = self
                        .coordinator
                        .lock()
                        .await
                        .initiate_media(session.account_id, &sid, &bound)
                        .await
                    {
                        self.dispatch_signals(session, vec![sig]).await;
                        self.arm_connect_timeout(session.account_id, &sid).await;
                    }
                }
            }
        }
    }

    pub async fn on_jingle_iq(&self, session: &AccountSession, iq: &Element, _jingle_el: &Element) {
        self.handle_jingle_iq(session, iq).await;
    }

    pub async fn handle_jingle_iq(&self, session: &AccountSession, iq: &Element) {
        let Some(core) = self.core() else {
            return;
        };
        let frm = iq.attr("from").unwrap_or("");
        let Some(jingle_el) = iq.child("jingle", ward_calls::NS_JINGLE) else {
            session.reply_iq_error(iq, "bad-request");
            return;
        };
        let enabled = core.settings.get_bool("calls.enabled");
        let blocked = core.roster.is_blocked(session.account_id, frm);
        let outcome = match self
            .coordinator
            .lock()
            .await
            .handle_jingle_iq(session.account_id, frm, jingle_el, enabled, blocked)
            .await
        {
            Ok(o) => o,
            Err(_) => {
                session.reply_iq_error(iq, "bad-request");
                return;
            }
        };
        if let Some(err) = outcome.iq_error {
            session.reply_iq_error(iq, &err);
            return;
        }
        session.reply_iq_result(iq, None);
        self.dispatch_signals(session, outcome.outbound).await;

        let sid = jingle_el.attr("sid").unwrap_or("").to_string();
        if outcome.should_answer {
            self.sync_ice_config(session).await;
            let bound = session.bound_jid();
            if let Ok(sig) = self
                .coordinator
                .lock()
                .await
                .answer_media(session.account_id, &sid, &bound)
                .await
            {
                self.dispatch_signals(session, vec![sig]).await;
                self.arm_connect_timeout(session.account_id, &sid).await;
            }
        } else if outcome.should_apply_answer {
            let _ = self
                .coordinator
                .lock()
                .await
                .apply_remote_answer(session.account_id, &sid, jingle_el)
                .await;
        } else if jingle_el.attr("action") == Some("session-initiate")
            && self
                .coordinator
                .lock()
                .await
                .get_call_info(session.account_id, &sid)
                .is_some_and(|i| i.state == CallState::Incoming)
        {
            self.arm_ring_timeout(session.account_id, &sid).await;
        }
    }

    async fn dispatch_signals(&self, session: &AccountSession, signals: Vec<OutboundSignal>) {
        let core_opt = self.core();
        for sig in signals {
            match sig {
                OutboundSignal::Message {
                    to,
                    id,
                    jmi,
                    store_hint,
                    receipt_request,
                } => {
                    let mut msg = session.new_message(&to, "chat", id.as_deref());
                    msg.add_child(jmi);
                    if store_hint {
                        msg.add_child(Element::new("store", NS_HINTS));
                    }
                    if receipt_request {
                        msg.add_child(Element::new("request", ward_xmpp::stanzas::NS_RECEIPTS));
                    }
                    let _ = session.send_stanza(msg);
                }
                OutboundSignal::IqSet { to, jingle } => {
                    if let Some(ref core) = core_opt
                        && let Some(s) = core.sessions.get(session.account_id)
                    {
                        tokio::spawn(async move {
                            let _ = s.iq("set", Some(&to), jingle, Duration::from_secs(20)).await;
                        });
                    }
                }
            }
        }
    }

    async fn arm_ring_timeout(&self, account_id: i64, sid: &str) {
        self.cancel_timer(account_id, sid).await;
        let weak = self.core.clone();
        let sid_owned = sid.to_string();
        let h = tokio::spawn(async move {
            tokio::time::sleep(RING_TIMEOUT).await;
            if let Some(core) = weak.upgrade() {
                let sigs = core
                    .calls
                    .coordinator
                    .lock()
                    .await
                    .on_ring_timeout(account_id, &sid_owned)
                    .await;
                if let Some(sess) = core.sessions.get(account_id) {
                    core.calls.dispatch_signals(&sess, sigs).await;
                }
            }
        });
        self.timers
            .lock()
            .await
            .insert((account_id, sid.to_string()), h);
    }

    async fn arm_connect_timeout(&self, account_id: i64, sid: &str) {
        self.cancel_timer(account_id, sid).await;
        let weak = self.core.clone();
        let sid_owned = sid.to_string();
        let h = tokio::spawn(async move {
            tokio::time::sleep(CONNECT_TIMEOUT).await;
            if let Some(core) = weak.upgrade() {
                let sigs = core
                    .calls
                    .coordinator
                    .lock()
                    .await
                    .on_connect_timeout(account_id, &sid_owned)
                    .await;
                if let Some(sess) = core.sessions.get(account_id) {
                    core.calls.dispatch_signals(&sess, sigs).await;
                }
            }
        });
        self.timers
            .lock()
            .await
            .insert((account_id, sid.to_string()), h);
    }

    async fn cancel_timer(&self, account_id: i64, sid: &str) {
        if let Some(h) = self
            .timers
            .lock()
            .await
            .remove(&(account_id, sid.to_string()))
        {
            h.abort();
        }
    }

    async fn record_call(&self, info: &CallInfo, only_new: bool) {
        self.record_call_with_duration(info, 0, only_new).await;
    }

    async fn record_call_with_duration(&self, info: &CallInfo, duration_secs: u64, only_new: bool) {
        let Some(core) = self.core() else {
            return;
        };
        let Some(acc) = core.accounts.get(info.account_id) else {
            return;
        };
        let Ok(chat) = core
            .chats
            .get_or_create(info.account_id, &info.peer_jid, "chat", "", true, false)
            .await
        else {
            return;
        };
        let end_str = info
            .end_reason
            .map(|e| format!("{e:?}").to_lowercase())
            .unwrap_or_default();
        let summary_str = call_summary(info, duration_secs);
        let extra = json!({
            "call": {
                "sid": info.sid,
                "media": info.media.iter().cloned().collect::<Vec<_>>(),
                "end": end_str,
                "duration": duration_secs,
                "outgoing": info.outgoing,
                "summary": summary_str,
            }
        });
        let cid = chat.row.id;
        let sid_clone = info.sid.clone();
        if let Ok(Some(existing)) = core
            .db
            .run(move |db| db.find_message_by_ref(cid, &sid_clone, None, None))
            .await
            && existing.kind == "call"
        {
            if only_new {
                return;
            }
            let ex_id = existing.id;
            let ex_st = existing.status;
            let _ = core
                .db
                .run(move |db| db.update_message_delivery(ex_id, "", ex_st, "", &extra))
                .await;
            if let Ok(Some(view)) = core.chats.reload_message(chat.row.id, existing.id).await {
                core.emit(CoreEvent::MessageUpdated(view.row));
            }
            return;
        }
        let nm = NewMessage {
            chat_id: chat.row.id,
            msg_id: Some(info.sid.clone()),
            sender: if info.outgoing {
                bare_jid(&acc.row.jid)
            } else {
                info.peer_jid.clone()
            },
            direction: if info.outgoing { 1 } else { 0 },
            timestamp: timestamp_ms(),
            body: summary_str,
            kind: "call".to_string(),
            status: 0,
            extra,
            ..Default::default()
        };
        if let Ok(row) = core.db.run(move |db| db.insert_message(&nm, &[], None)).await
            && let Ok(Some(view)) = core.chats.reload_message(chat.row.id, row.id).await
        {
            core.chats.show_message(chat.row.id, &view).await;
            if info.end_reason == Some(CallEndReason::Missed) && !info.outgoing {
                let mut ch = core.chats.get(chat.row.id).unwrap_or(chat);
                ch.row.unread += 1;
                let _ = core.chats.save(&ch.row).await;
                core.emit(CoreEvent::UnreadChanged);
            }
        }
    }
}
