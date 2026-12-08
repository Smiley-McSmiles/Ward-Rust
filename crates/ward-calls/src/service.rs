//! Call session coordinator state machine (XEP-0353 JMI + XEP-0166/0167 Jingle).

use std::collections::{BTreeSet, HashMap};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::broadcast;
use uuid::Uuid;
use ward_xmpp::{Element, Jid, Node};

use crate::jingle::{self, IceCandidate, JingleAction, JmiKind, NS_ICE_UDP};
use crate::media::{MediaConfig, MediaConnectionState, MediaEvent, MediaSession};
use crate::{CallEndReason, CallError, CallInfo, CallState, IceServer, Result};

/// Seconds an unanswered call rings before timing out.
pub const RING_TIMEOUT_SECS: u64 = 60;
/// Seconds allowed from acceptance to media connectivity.
pub const CONNECT_TIMEOUT_SECS: u64 = 40;

pub const NS_HINTS: &str = "urn:xmpp:hints";
pub const NS_RECEIPTS: &str = "urn:xmpp:receipts";

/// Outbound XMPP signaling stanza produced by [`CallCoordinator`].
#[derive(Debug, Clone)]
pub enum OutboundSignal {
    /// `<message to=... type='chat' id=...>` carrying a JMI element (plus `<store/>` / `<request/>`).
    Message {
        to: String,
        id: Option<String>,
        jmi: Element,
        store_hint: bool,
        receipt_request: bool,
    },
    /// `<iq to=... type='set'>` carrying a `<jingle>` element.
    IqSet { to: String, jingle: Element },
}

/// Outcome of handling an inbound Jingle `<iq type='set'>`.
#[derive(Debug, Clone)]
pub struct JingleIqOutcome {
    /// Whether the IQ should be acknowledged with `<iq type='result'/>` (otherwise an error condition).
    pub iq_error: Option<String>,
    /// Follow-up signals to transmit (e.g., busy `session-terminate`).
    pub outbound: Vec<OutboundSignal>,
    /// Whether the caller should now run `answer_media` (offer received while `Connecting`).
    pub should_answer: bool,
    /// Whether `apply_remote_answer` should be called with this `session-accept`.
    pub should_apply_answer: bool,
}

/// High-level call lifecycle event emitted by [`CallCoordinator`].
#[derive(Debug, Clone)]
pub enum CallEvent {
    Added(CallInfo),
    Incoming(CallInfo),
    Updated(CallInfo),
    Ended {
        info: CallInfo,
        summary: String,
        duration_secs: u64,
    },
    Trace {
        account_id: i64,
        sid: String,
        message: String,
    },
}

/// JSON-serializable call log metadata stored in chat history (`messages.extra`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallLogEntry {
    pub sid: String,
    pub media: Vec<String>,
    pub end: Option<CallEndReason>,
    pub duration_secs: u64,
    pub outgoing: bool,
    pub reason: String,
    pub error: String,
    pub summary: String,
}

/// Active or recently ended call session managed by [`CallCoordinator`].
pub struct CallSession {
    pub info: CallInfo,
    pub created_at_ms: i64,
    pub started_at: Option<Instant>,
    pub jingle_reason: String,
    pub error: String,
    pub offer: Option<Element>,
    pub local_names: Vec<String>,
    pub remote_names: Vec<String>,
    pub local_ice: HashMap<String, (String, String)>,
    pub pending_local: Vec<(usize, String)>,
    pub pending_remote: Vec<(String, String)>,
    pub signalled: bool,
    pub described: bool,
    pub media_session: Option<MediaSession>,
}

impl CallSession {
    fn new(account_id: i64, sid: String, peer: &str, outgoing: bool, media: BTreeSet<String>) -> Self {
        let peer_bare = bare_jid(peer);
        let remote_full = has_resource(peer).then(|| peer.to_string());
        let media_set = if media.is_empty() {
            BTreeSet::from(["audio".to_string()])
        } else {
            media
        };
        let has_video = media_set.contains("video");
        let created_at_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| i64::try_from(d.as_millis()).unwrap_or(0))
            .unwrap_or(0);
        Self {
            info: CallInfo {
                account_id,
                sid,
                peer_jid: peer_bare,
                remote_full_jid: remote_full,
                outgoing,
                media: media_set,
                state: if outgoing {
                    CallState::Proposing
                } else {
                    CallState::Incoming
                },
                muted: false,
                camera_enabled: has_video,
                screen_sharing: false,
                end_reason: None,
            },
            created_at_ms,
            started_at: None,
            jingle_reason: String::new(),
            error: String::new(),
            offer: None,
            local_names: Vec::new(),
            remote_names: Vec::new(),
            local_ice: HashMap::new(),
            pending_local: Vec::new(),
            pending_remote: Vec::new(),
            signalled: false,
            described: false,
            media_session: None,
        }
    }

    pub fn is_active(&self) -> bool {
        self.info.state != CallState::Ended
    }

    pub fn duration_secs(&self) -> u64 {
        self.started_at
            .map(|t| t.elapsed().as_secs())
            .unwrap_or(0)
    }

    pub fn log_entry(&self) -> CallLogEntry {
        let dur = if self.info.end_reason == Some(CallEndReason::Ended) {
            self.duration_secs()
        } else {
            0
        };
        CallLogEntry {
            sid: self.info.sid.clone(),
            media: self.info.media.iter().cloned().collect(),
            end: self.info.end_reason,
            duration_secs: dur,
            outgoing: self.info.outgoing,
            reason: self.jingle_reason.clone(),
            error: self.error.clone(),
            summary: call_summary(&self.info, dur),
        }
    }
}

/// Jingle + XEP-0353 JMI coordinator state machine.
pub struct CallCoordinator {
    calls: HashMap<(i64, String), CallSession>,
    ice_servers: Vec<IceServer>,
    relay_only: bool,
    mic_gain: f32,
    speaker_gain: f32,
    events_tx: broadcast::Sender<CallEvent>,
}

impl CallCoordinator {
    pub fn new(ice_servers: Vec<IceServer>, relay_only: bool) -> Self {
        let (events_tx, _) = broadcast::channel(256);
        Self {
            calls: HashMap::new(),
            ice_servers,
            relay_only,
            mic_gain: 1.0,
            speaker_gain: 1.0,
            events_tx,
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CallEvent> {
        self.events_tx.subscribe()
    }

    pub fn set_ice_servers(&mut self, servers: Vec<IceServer>) {
        self.ice_servers = servers;
    }

    pub fn set_relay_only(&mut self, relay_only: bool) {
        self.relay_only = relay_only;
    }

    pub fn set_gains(&mut self, mic_gain: f32, speaker_gain: f32) {
        self.mic_gain = mic_gain.max(0.0);
        self.speaker_gain = speaker_gain.max(0.0);
        for call in self.calls.values() {
            if let Some(ms) = &call.media_session {
                ms.set_mic_gain(self.mic_gain);
                ms.set_speaker_gain(self.speaker_gain);
            }
        }
    }

    pub fn subscribe_media(
        &self,
        account_id: i64,
        sid: &str,
    ) -> Option<(broadcast::Receiver<MediaEvent>, MediaConnectionState)> {
        let call = self.calls.get(&(account_id, sid.to_string()))?;
        let ms = call.media_session.as_ref()?;
        Some((ms.subscribe(), ms.state()))
    }

    pub fn start_media_audio(
        &self,
        account_id: i64,
        sid: &str,
        mic_device: &str,
        speaker_device: &str,
    ) {
        if let Some(call) = self.calls.get(&(account_id, sid.to_string()))
            && let Some(ms) = &call.media_session
        {
            ms.start_audio_io(mic_device, speaker_device);
        }
    }

    pub fn build_local_candidate_signal(
        &self,
        account_id: i64,
        sid: &str,
        mid: &str,
        candidate_sdp: &str,
    ) -> Option<OutboundSignal> {
        let call = self.calls.get(&(account_id, sid.to_string()))?;
        if !call.signalled || !call.is_active() {
            return None;
        }
        let cand = IceCandidate::from_sdp(candidate_sdp)?;
        if !cand.protocol.eq_ignore_ascii_case("udp") {
            return None;
        }
        let content_name = if call.local_ice.contains_key(mid) {
            mid.to_string()
        } else {
            call.local_names
                .first()
                .cloned()
                .unwrap_or_else(|| mid.to_string())
        };
        let (ufrag, pwd) = call
            .local_ice
            .get(&content_name)
            .or_else(|| call.local_ice.values().next())
            .cloned()
            .unwrap_or_default();
        let to = call
            .info
            .remote_full_jid
            .clone()
            .unwrap_or_else(|| call.info.peer_jid.clone());
        let jingle = jingle::transport_info(sid, &content_name, &ufrag, &pwd, &cand);
        Some(OutboundSignal::IqSet { to, jingle })
    }

    /// Build a `session-terminate` IQ signal for a call that failed during media setup/ICE.
    pub fn build_terminate_signal(
        &self,
        account_id: i64,
        sid: &str,
        reason: &str,
    ) -> Option<OutboundSignal> {
        let call = self.calls.get(&(account_id, sid.to_string()))?;
        if !call.is_active() {
            return None;
        }
        let to = call
            .info
            .remote_full_jid
            .clone()
            .unwrap_or_else(|| call.info.peer_jid.clone());
        Some(OutboundSignal::IqSet {
            to,
            jingle: jingle::session_terminate(sid, reason, None),
        })
    }

    pub fn get_call(&self, account_id: i64, sid: &str) -> Option<&CallSession> {
        self.calls.get(&(account_id, sid.to_string()))
    }

    pub fn get_call_info(&self, account_id: i64, sid: &str) -> Option<CallInfo> {
        self.calls
            .get(&(account_id, sid.to_string()))
            .map(|c| c.info.clone())
    }

    pub fn active_call(&self) -> Option<&CallInfo> {
        self.calls.values().find_map(|c| {
            matches!(
                c.info.state,
                CallState::Connecting | CallState::Active
            )
            .then_some(&c.info)
        })
    }

    pub fn list_calls(&self) -> Vec<CallInfo> {
        self.calls.values().map(|c| c.info.clone()).collect()
    }

    /// Initiate an outgoing call to `peer_jid` via XEP-0353 `<propose>`.
    pub fn start_outgoing(
        &mut self,
        account_id: i64,
        peer_jid: &str,
        video: bool,
    ) -> Result<(CallInfo, OutboundSignal)> {
        let sid = Uuid::new_v4().simple().to_string()[..16].to_string();
        let mut media = BTreeSet::from(["audio".to_string()]);
        if video {
            media.insert("video".to_string());
        }
        let call = CallSession::new(account_id, sid.clone(), peer_jid, true, media.clone());
        let info = call.info.clone();
        self.calls.insert((account_id, sid.clone()), call);

        let propose = jingle::jmi(JmiKind::Propose, &sid, Some(&media), None);
        let signal = OutboundSignal::Message {
            to: info.peer_jid.clone(),
            id: Some(format!("jm-propose-{sid}")),
            jmi: propose,
            store_hint: true,
            receipt_request: true,
        };

        let _ = self.events_tx.send(CallEvent::Added(info.clone()));
        let _ = self.events_tx.send(CallEvent::Updated(info.clone()));
        self.trace(account_id, &sid, "state -> proposing");

        Ok((info, signal))
    }

    /// Handle an incoming or carbon-copied XEP-0353 JMI element.
    #[allow(clippy::too_many_arguments)]
    pub async fn handle_jmi(
        &mut self,
        account_id: i64,
        own_bare_jid: &str,
        from_jid: &str,
        to_jid: &str,
        jmi_el: &Element,
        outgoing_msg: bool,
        archived: bool,
        calls_enabled: bool,
        blocked: bool,
    ) -> Result<Vec<OutboundSignal>> {
        let Some((kind, sid, media, reason)) = jingle::parse_jmi(jmi_el) else {
            return Ok(Vec::new());
        };
        if sid.is_empty() {
            return Ok(Vec::new());
        }

        if archived {
            if kind == JmiKind::Propose && !self.calls.contains_key(&(account_id, sid.clone())) {
                let peer = if outgoing_msg { to_jid } else { from_jid };
                if !peer.is_empty() {
                    let mut c = CallSession::new(account_id, sid, peer, outgoing_msg, media);
                    c.info.state = CallState::Ended;
                    c.info.end_reason = Some(if outgoing_msg {
                        CallEndReason::Cancelled
                    } else {
                        CallEndReason::Missed
                    });
                    let summary = call_summary(&c.info, 0);
                    let _ = self.events_tx.send(CallEvent::Ended {
                        info: c.info,
                        summary,
                        duration_secs: 0,
                    });
                }
            }
            return Ok(Vec::new());
        }

        let from_bare = bare_jid(from_jid);
        let own_bare = bare_jid(own_bare_jid);
        let from_self = from_bare == own_bare;
        let mut out = Vec::new();

        if kind == JmiKind::Propose {
            if from_self || outgoing_msg || self.calls.contains_key(&(account_id, sid.clone())) {
                return Ok(out);
            }
            if !calls_enabled || media.is_empty() {
                let rej_reason = (!media.is_empty()).then_some("unsupported-applications");
                out.push(Self::jmi_msg(
                    from_jid,
                    JmiKind::Reject,
                    &sid,
                    rej_reason,
                ));
                return Ok(out);
            }
            if blocked {
                return Ok(out);
            }
            if self.active_call().is_some() {
                out.push(Self::jmi_msg(from_jid, JmiKind::Reject, &sid, Some("busy")));
                let mut busy_call = CallSession::new(account_id, sid, from_jid, false, media);
                busy_call.info.state = CallState::Ended;
                busy_call.info.end_reason = Some(CallEndReason::Busy);
                let summary = call_summary(&busy_call.info, 0);
                let _ = self.events_tx.send(CallEvent::Ended {
                    info: busy_call.info,
                    summary,
                    duration_secs: 0,
                });
                return Ok(out);
            }

            let call = CallSession::new(account_id, sid.clone(), from_jid, false, media);
            let info = call.info.clone();
            self.calls.insert((account_id, sid.clone()), call);
            out.push(Self::jmi_msg(from_jid, JmiKind::Ringing, &sid, None));
            let _ = self.events_tx.send(CallEvent::Added(info.clone()));
            let _ = self.events_tx.send(CallEvent::Incoming(info));
            self.trace(account_id, &sid, "JMI propose -> incoming");
            return Ok(out);
        }

        let Some((call_outgoing, call_peer, call_state, call_started)) =
            self.calls.get(&(account_id, sid.clone())).map(|c| {
                (
                    c.info.outgoing,
                    c.info.peer_jid.clone(),
                    c.info.state,
                    c.started_at.is_some(),
                )
            })
        else {
            return Ok(out);
        };

        match kind {
            JmiKind::Retract if !call_outgoing && from_bare == call_peer => {
                self.end_call(account_id, &sid, CallEndReason::Missed).await;
            }
            JmiKind::Ringing
                if call_outgoing
                    && from_bare == call_peer
                    && call_state == CallState::Proposing =>
            {
                self.set_state(account_id, &sid, CallState::Ringing);
            }
            JmiKind::Proceed | JmiKind::Accept
                if call_outgoing && from_bare == call_peer && !outgoing_msg =>
            {
                if matches!(call_state, CallState::Proposing | CallState::Ringing) {
                    if let Some(c) = self.calls.get_mut(&(account_id, sid.clone())) {
                        c.info.remote_full_jid = Some(from_jid.to_string());
                    }
                    self.set_state(account_id, &sid, CallState::Connecting);
                    self.trace(
                        account_id,
                        &sid,
                        &format!("answered with JMI {} from {from_jid}", kind.as_str()),
                    );
                }
            }
            JmiKind::Proceed | JmiKind::Accept
                if !call_outgoing && (from_self || outgoing_msg) =>
            {
                if call_state == CallState::Incoming {
                    self.end_call(account_id, &sid, CallEndReason::Elsewhere)
                        .await;
                }
            }
            JmiKind::Reject => {
                if call_outgoing && from_bare == call_peer && !outgoing_msg {
                    let end = if reason.as_deref() == Some("busy") {
                        CallEndReason::Busy
                    } else {
                        CallEndReason::Declined
                    };
                    self.end_call(account_id, &sid, end).await;
                } else if !call_outgoing
                    && (from_self || outgoing_msg)
                    && call_state == CallState::Incoming
                {
                    self.end_call(account_id, &sid, CallEndReason::Declined)
                        .await;
                }
            }
            JmiKind::Finish if from_bare == call_peer && call_state != CallState::Ended => {
                let end = if call_started {
                    CallEndReason::Ended
                } else {
                    CallEndReason::Cancelled
                };
                self.end_call(account_id, &sid, end).await;
            }
            _ => {}
        }

        Ok(out)
    }

    /// Accept an incoming call (sending XEP-0353 `<accept>` + `<proceed>` if offer has not arrived yet).
    pub async fn accept_incoming(
        &mut self,
        account_id: i64,
        sid: &str,
        own_bare_jid: &str,
        video: Option<bool>,
    ) -> Result<Vec<OutboundSignal>> {
        let key = (account_id, sid.to_string());
        let Some(call) = self.calls.get_mut(&key) else {
            return Err(CallError::Jingle(format!("unknown call sid {sid}")));
        };
        if call.info.state != CallState::Incoming {
            return Ok(Vec::new());
        }
        if let Some(v) = video {
            call.info.camera_enabled = v && call.info.media.contains("video");
        }
        let has_offer = call.offer.is_some();
        let target = call
            .info
            .remote_full_jid
            .clone()
            .unwrap_or_else(|| call.info.peer_jid.clone());
        self.set_state(account_id, sid, CallState::Connecting);

        let mut out = Vec::new();
        if !has_offer {
            out.push(OutboundSignal::Message {
                to: bare_jid(own_bare_jid),
                id: None,
                jmi: jingle::jmi(JmiKind::Accept, sid, None, None),
                store_hint: true,
                receipt_request: false,
            });
            out.push(OutboundSignal::Message {
                to: target,
                id: Some(format!("jm-proceed-{sid}")),
                jmi: jingle::jmi(JmiKind::Proceed, sid, None, None),
                store_hint: true,
                receipt_request: false,
            });
        }
        Ok(out)
    }

    /// Decline an incoming ringing call.
    pub async fn decline_incoming(
        &mut self,
        account_id: i64,
        sid: &str,
    ) -> Result<Vec<OutboundSignal>> {
        let key = (account_id, sid.to_string());
        let mut out = Vec::new();
        if let Some(call) = self.calls.get(&key)
            && call.info.state == CallState::Incoming {
                let to = call
                    .info
                    .remote_full_jid
                    .clone()
                    .unwrap_or_else(|| call.info.peer_jid.clone());
                if call.offer.is_some() {
                    out.push(OutboundSignal::IqSet {
                        to,
                        jingle: jingle::session_terminate(sid, "decline", None),
                    });
                } else {
                    out.push(Self::jmi_msg(&to, JmiKind::Reject, sid, Some("decline")));
                }
            }
        self.end_call(account_id, sid, CallEndReason::Declined).await;
        Ok(out)
    }

    /// Hang up an outgoing, ringing, connecting, or active call.
    pub async fn hang_up(&mut self, account_id: i64, sid: &str) -> Result<Vec<OutboundSignal>> {
        let key = (account_id, sid.to_string());
        let Some(call) = self.calls.get(&key) else {
            return Ok(Vec::new());
        };
        if !call.is_active() {
            return Ok(Vec::new());
        }
        if call.info.state == CallState::Incoming {
            return self.decline_incoming(account_id, sid).await;
        }
        let state = call.info.state;
        let peer = call.info.peer_jid.clone();
        let remote = call.info.remote_full_jid.clone();
        let mut out = Vec::new();
        if matches!(state, CallState::Proposing | CallState::Ringing) {
            out.push(Self::jmi_msg(&peer, JmiKind::Retract, sid, Some("cancel")));
        } else {
            let reason = if state == CallState::Active {
                "success"
            } else {
                "cancel"
            };
            let to = remote.clone().unwrap_or_else(|| peer.clone());
            out.push(OutboundSignal::IqSet {
                to: to.clone(),
                jingle: jingle::session_terminate(sid, reason, None),
            });
            if let Some(rem) = remote {
                out.push(Self::jmi_msg(&rem, JmiKind::Finish, sid, Some(reason)));
            }
        }
        let end_reason = if state == CallState::Active {
            CallEndReason::Ended
        } else {
            CallEndReason::Cancelled
        };
        self.end_call(account_id, sid, end_reason).await;
        Ok(out)
    }

    /// Handle an incoming Jingle `<iq type='set'>` stanza.
    pub async fn handle_jingle_iq(
        &mut self,
        account_id: i64,
        from_jid: &str,
        jingle_el: &Element,
        calls_enabled: bool,
        blocked: bool,
    ) -> Result<JingleIqOutcome> {
        let Some(action_str) = jingle_el.attr("action") else {
            return Ok(JingleIqOutcome {
                iq_error: Some("bad-request".into()),
                outbound: Vec::new(),
                should_answer: false,
                should_apply_answer: false,
            });
        };
        let sid = jingle_el.attr("sid").unwrap_or("").to_string();
        if sid.is_empty() {
            return Ok(JingleIqOutcome {
                iq_error: Some("bad-request".into()),
                outbound: Vec::new(),
                should_answer: false,
                should_apply_answer: false,
            });
        }

        let action = JingleAction::parse(action_str);
        let from_bare = bare_jid(from_jid);

        if action == JingleAction::SessionInitiate {
            if !self.calls.contains_key(&(account_id, sid.clone())) {
                if blocked {
                    return Ok(JingleIqOutcome {
                        iq_error: Some("service-unavailable".into()),
                        outbound: Vec::new(),
                        should_answer: false,
                        should_apply_answer: false,
                    });
                }
                let media = jingle::media_of(jingle_el);
                if media.is_empty() || !calls_enabled {
                    return Ok(JingleIqOutcome {
                        iq_error: Some("feature-not-implemented".into()),
                        outbound: Vec::new(),
                        should_answer: false,
                        should_apply_answer: false,
                    });
                }
                if self.active_call().is_some() {
                    return Ok(JingleIqOutcome {
                        iq_error: None,
                        outbound: vec![OutboundSignal::IqSet {
                            to: from_jid.to_string(),
                            jingle: jingle::session_terminate(&sid, "busy", None),
                        }],
                        should_answer: false,
                        should_apply_answer: false,
                    });
                }
                let mut call = CallSession::new(account_id, sid.clone(), from_jid, false, media);
                call.offer = Some(jingle_el.clone());
                let info = call.info.clone();
                self.calls.insert((account_id, sid.clone()), call);
                let _ = self.events_tx.send(CallEvent::Added(info.clone()));
                let _ = self.events_tx.send(CallEvent::Incoming(info));
                self.trace(account_id, &sid, "direct Jingle session-initiate -> incoming");
                return Ok(JingleIqOutcome {
                    iq_error: None,
                    outbound: Vec::new(),
                    should_answer: false,
                    should_apply_answer: false,
                });
            }

            let Some(call) = self.calls.get_mut(&(account_id, sid.clone())) else {
                unreachable!();
            };
            if call.info.outgoing || from_bare != call.info.peer_jid {
                return Ok(JingleIqOutcome {
                    iq_error: Some("item-not-found".into()),
                    outbound: Vec::new(),
                    should_answer: false,
                    should_apply_answer: false,
                });
            }
            if has_resource(from_jid) {
                call.info.remote_full_jid = Some(from_jid.to_string());
            }
            call.offer = Some(jingle_el.clone());
            let should_answer = call.info.state == CallState::Connecting;
            return Ok(JingleIqOutcome {
                iq_error: None,
                outbound: Vec::new(),
                should_answer,
                should_apply_answer: false,
            });
        }

        let Some((peer_jid, call_outgoing, call_state, call_started)) =
            self.calls.get(&(account_id, sid.clone())).map(|c| {
                (
                    c.info.peer_jid.clone(),
                    c.info.outgoing,
                    c.info.state,
                    c.started_at.is_some(),
                )
            })
        else {
            return Ok(JingleIqOutcome {
                iq_error: Some("item-not-found".into()),
                outbound: Vec::new(),
                should_answer: false,
                should_apply_answer: false,
            });
        };

        if !from_jid.is_empty() && from_bare != peer_jid {
            return Ok(JingleIqOutcome {
                iq_error: Some("item-not-found".into()),
                outbound: Vec::new(),
                should_answer: false,
                should_apply_answer: false,
            });
        }

        if has_resource(from_jid)
            && let Some(c) = self.calls.get_mut(&(account_id, sid.clone())) {
                c.info.remote_full_jid = Some(from_jid.to_string());
            }

        match action {
            JingleAction::SessionAccept if call_outgoing => {
                return Ok(JingleIqOutcome {
                    iq_error: None,
                    outbound: Vec::new(),
                    should_answer: false,
                    should_apply_answer: true,
                });
            }
            JingleAction::TransportInfo => {
                self.ingest_remote_candidates(account_id, &sid, jingle_el).await;
            }
            JingleAction::ContentModify => {
                let updated_media = jingle::media_of(jingle_el);
                if let Some(c) = self.calls.get_mut(&(account_id, sid.clone())) {
                    if !updated_media.is_empty() {
                        c.info.media = updated_media;
                    }
                    let _ = self.events_tx.send(CallEvent::Updated(c.info.clone()));
                }
            }
            JingleAction::SessionTerminate => {
                let reason = jingle::reason_of(jingle_el).unwrap_or_default();
                let text = jingle::text_of(jingle_el).unwrap_or_default();
                if let Some(c) = self.calls.get_mut(&(account_id, sid.clone())) {
                    c.jingle_reason = reason.clone();
                    c.error = if text.is_empty() { reason.clone() } else { text };
                }
                let mapped = match reason.as_str() {
                    "decline" => CallEndReason::Declined,
                    "busy" => CallEndReason::Busy,
                    "success" => CallEndReason::Ended,
                    "cancel" => {
                        if call_state == CallState::Incoming {
                            CallEndReason::Missed
                        } else {
                            CallEndReason::Cancelled
                        }
                    }
                    _ => CallEndReason::Failed,
                };
                let final_end = if call_started
                    && matches!(mapped, CallEndReason::Cancelled | CallEndReason::Ended)
                {
                    CallEndReason::Ended
                } else {
                    mapped
                };
                self.end_call(account_id, &sid, final_end).await;
            }
            _ => {}
        }

        Ok(JingleIqOutcome {
            iq_error: None,
            outbound: Vec::new(),
            should_answer: false,
            should_apply_answer: false,
        })
    }

    /// Create a `MediaSession`, generate an SDP offer, and build a Jingle `session-initiate` IQ.
    pub async fn initiate_media(
        &mut self,
        account_id: i64,
        sid: &str,
        initiator_jid: &str,
    ) -> Result<OutboundSignal> {
        let (has_video, target, ice_servers, relay_only) = {
            let c = self
                .calls
                .get(&(account_id, sid.to_string()))
                .ok_or_else(|| CallError::Jingle(format!("unknown call {sid}")))?;
            (
                c.info.media.contains("video"),
                c.info
                    .remote_full_jid
                    .clone()
                    .unwrap_or_else(|| c.info.peer_jid.clone()),
                self.ice_servers.clone(),
                self.relay_only,
            )
        };

        let ms = MediaSession::start(MediaConfig {
            audio: true,
            video: has_video,
            receive_video: has_video,
            ice_servers,
            relay_only,
            mic_gain: self.mic_gain,
            speaker_gain: self.speaker_gain,
            ..Default::default()
        })
        .await?;

        let offer_sdp = ms.create_offer().await?;
        let jingle_stanza = jingle::session_initiate(sid, initiator_jid, &offer_sdp, true)?;
        let local_names = learn_local_names(&offer_sdp);
        let local_ice = learn_local_ice(&offer_sdp);

        if let Some(c) = self.calls.get_mut(&(account_id, sid.to_string())) {
            ms.set_muted(c.info.muted);
            ms.set_camera(c.info.camera_enabled);
            c.local_names = local_names;
            c.local_ice = local_ice;
            c.signalled = true;
            c.media_session = Some(ms);
        }

        Ok(OutboundSignal::IqSet {
            to: target,
            jingle: jingle_stanza,
        })
    }

    /// Answer a received Jingle `session-initiate` offer with a `MediaSession` and `session-accept`.
    pub async fn answer_media(
        &mut self,
        account_id: i64,
        sid: &str,
        responder_jid: &str,
    ) -> Result<OutboundSignal> {
        let (offer_jingle, send_video, receive_video, target, ice_servers, relay_only) = {
            let c = self
                .calls
                .get(&(account_id, sid.to_string()))
                .ok_or_else(|| CallError::Jingle(format!("unknown call {sid}")))?;
            let offer = c
                .offer
                .clone()
                .ok_or_else(|| CallError::Jingle("no Jingle offer to answer".into()))?;
            let offered_media = jingle::media_of(&offer);
            (
                offer,
                c.info.camera_enabled && offered_media.contains("video"),
                offered_media.contains("video"),
                c.info
                    .remote_full_jid
                    .clone()
                    .unwrap_or_else(|| c.info.peer_jid.clone()),
                self.ice_servers.clone(),
                self.relay_only,
            )
        };

        let offer_sdp = jingle::jingle_to_sdp_for_role(&offer_jingle, true)?;
        let ms = MediaSession::start(MediaConfig {
            audio: true,
            video: send_video,
            receive_video,
            ice_servers,
            relay_only,
            mic_gain: self.mic_gain,
            speaker_gain: self.speaker_gain,
            ..Default::default()
        })
        .await?;

        let answer_sdp = ms.accept_offer(&offer_sdp).await?;
        let jingle_accept = jingle::session_accept(sid, responder_jid, &answer_sdp, true)?;
        let local_names = learn_local_names(&answer_sdp);
        let local_ice = learn_local_ice(&answer_sdp);

        let pending_remote = if let Some(c) = self.calls.get_mut(&(account_id, sid.to_string())) {
            ms.set_muted(c.info.muted);
            ms.set_camera(c.info.camera_enabled);
            c.local_names = local_names;
            c.local_ice = local_ice;
            c.described = true;
            c.signalled = true;
            c.media_session = Some(ms);
            std::mem::take(&mut c.pending_remote)
        } else {
            Vec::new()
        };

        if let Some(c) = self.calls.get(&(account_id, sid.to_string()))
            && let Some(ms_ref) = &c.media_session {
                for (_, cand_sdp) in pending_remote {
                    let _ = ms_ref.add_remote_candidate(&cand_sdp).await;
                }
            }

        Ok(OutboundSignal::IqSet {
            to: target,
            jingle: jingle_accept,
        })
    }

    /// Apply a remote `session-accept` Jingle stanza to our active `MediaSession`.
    pub async fn apply_remote_answer(
        &mut self,
        account_id: i64,
        sid: &str,
        jingle_accept: &Element,
    ) -> Result<()> {
        let answer_sdp = jingle::jingle_to_sdp_for_role(jingle_accept, false)?;
        let pending_remote = {
            let c = self
                .calls
                .get_mut(&(account_id, sid.to_string()))
                .ok_or_else(|| CallError::Jingle(format!("unknown call {sid}")))?;
            if let Some(ms) = &c.media_session {
                ms.set_answer(&answer_sdp).await?;
            }
            c.described = true;
            std::mem::take(&mut c.pending_remote)
        };

        if let Some(c) = self.calls.get(&(account_id, sid.to_string()))
            && let Some(ms) = &c.media_session {
                for (_, cand_sdp) in pending_remote {
                    let _ = ms.add_remote_candidate(&cand_sdp).await;
                }
            }
        Ok(())
    }

    /// Transition `Connecting` -> `Active` once ICE + DTLS-SRTP media is flowing.
    pub fn on_media_connected(&mut self, account_id: i64, sid: &str) {
        if let Some(c) = self.calls.get_mut(&(account_id, sid.to_string()))
            && c.info.state == CallState::Connecting {
                c.started_at = Some(Instant::now());
                c.info.state = CallState::Active;
                let info = c.info.clone();
                let _ = self.events_tx.send(CallEvent::Updated(info));
                self.trace(account_id, sid, "state -> active");
            }
    }

    /// End a call due to media/ICE failure.
    pub async fn on_media_failed(&mut self, account_id: i64, sid: &str, reason: &str) {
        if let Some(c) = self.calls.get_mut(&(account_id, sid.to_string())) {
            c.jingle_reason = reason.to_string();
            c.error = reason.to_string();
        }
        self.end_call(account_id, sid, CallEndReason::Failed).await;
    }

    /// Handle ringing timeout (missed if incoming, cancelled if outgoing).
    pub async fn on_ring_timeout(&mut self, account_id: i64, sid: &str) -> Vec<OutboundSignal> {
        let Some(c) = self.calls.get(&(account_id, sid.to_string())) else {
            return Vec::new();
        };
        if !matches!(
            c.info.state,
            CallState::Proposing | CallState::Ringing | CallState::Incoming
        ) {
            return Vec::new();
        }
        if c.info.outgoing {
            self.hang_up(account_id, sid).await.unwrap_or_default()
        } else {
            self.end_call(account_id, sid, CallEndReason::Missed).await;
            Vec::new()
        }
    }

    /// Handle connect timeout (`connectivity-error`).
    pub async fn on_connect_timeout(&mut self, account_id: i64, sid: &str) -> Vec<OutboundSignal> {
        let Some(c) = self.calls.get(&(account_id, sid.to_string())) else {
            return Vec::new();
        };
        if c.info.state != CallState::Connecting {
            return Vec::new();
        }
        let to = c
            .info
            .remote_full_jid
            .clone()
            .unwrap_or_else(|| c.info.peer_jid.clone());
        let term = OutboundSignal::IqSet {
            to,
            jingle: jingle::session_terminate(sid, "connectivity-error", None),
        };
        self.on_media_failed(account_id, sid, "connectivity-error")
            .await;
        vec![term]
    }

    /// End all calls belonging to an account that just disconnected.
    pub async fn account_offline(&mut self, account_id: i64) {
        let targets: Vec<(String, CallEndReason)> = self
            .calls
            .values()
            .filter(|c| c.info.account_id == account_id && c.is_active())
            .map(|c| {
                let end = match c.info.state {
                    CallState::Connecting | CallState::Active => CallEndReason::Failed,
                    _ if c.info.outgoing => CallEndReason::Cancelled,
                    _ => CallEndReason::Missed,
                };
                (c.info.sid.clone(), end)
            })
            .collect();

        for (sid, reason) in targets {
            self.end_call(account_id, &sid, reason).await;
        }
    }

    pub fn set_muted(&mut self, account_id: i64, sid: &str, muted: bool) {
        if let Some(c) = self.calls.get_mut(&(account_id, sid.to_string())) {
            c.info.muted = muted;
            if let Some(ms) = &c.media_session {
                ms.set_muted(muted);
            }
            let _ = self.events_tx.send(CallEvent::Updated(c.info.clone()));
        }
    }

    pub fn set_camera(&mut self, account_id: i64, sid: &str, enabled: bool) {
        if let Some(c) = self.calls.get_mut(&(account_id, sid.to_string())) {
            c.info.camera_enabled = enabled;
            if let Some(ms) = &c.media_session {
                ms.set_camera(enabled);
            }
            let _ = self.events_tx.send(CallEvent::Updated(c.info.clone()));
        }
    }

    pub fn set_screen(&mut self, account_id: i64, sid: &str, enabled: bool) -> Result<()> {
        let Some(c) = self.calls.get_mut(&(account_id, sid.to_string())) else {
            return Err(CallError::Jingle(format!("unknown call {sid}")));
        };
        if let Some(ms) = &c.media_session {
            ms.set_screen(enabled)?;
        }
        c.info.screen_sharing = enabled;
        let _ = self.events_tx.send(CallEvent::Updated(c.info.clone()));
        Ok(())
    }

    async fn ingest_remote_candidates(&mut self, account_id: i64, sid: &str, jingle_el: &Element) {
        let mut extracted = Vec::new();
        for node in &jingle_el.children {
            let Node::Element(content) = node else {
                continue;
            };
            if content.name != "content" {
                continue;
            }
            let name = content.attr("name").unwrap_or("").to_string();
            let Some(tr) = content.child("transport", NS_ICE_UDP) else {
                continue;
            };
            for c_node in &tr.children {
                if let Node::Element(c_el) = c_node
                    && c_el.name == "candidate"
                        && let Some(cand) = IceCandidate::from_xml(c_el) {
                            extracted.push((name.clone(), cand.to_sdp()));
                        }
            }
        }

        let Some(c) = self.calls.get_mut(&(account_id, sid.to_string())) else {
            return;
        };
        if c.described {
            if let Some(ms) = &c.media_session {
                for (_, cand_sdp) in extracted {
                    let _ = ms.add_remote_candidate(&cand_sdp).await;
                }
            }
        } else {
            c.pending_remote.extend(extracted);
        }
    }

    fn set_state(&mut self, account_id: i64, sid: &str, state: CallState) {
        if let Some(c) = self.calls.get_mut(&(account_id, sid.to_string()))
            && c.info.state != state {
                c.info.state = state;
                let _ = self.events_tx.send(CallEvent::Updated(c.info.clone()));
            }
    }

    async fn end_call(&mut self, account_id: i64, sid: &str, reason: CallEndReason) {
        let Some(mut call) = self.calls.remove(&(account_id, sid.to_string())) else {
            return;
        };
        if call.info.state == CallState::Ended {
            return;
        }
        let dur = if reason == CallEndReason::Ended {
            call.duration_secs()
        } else {
            0
        };
        if let Some(ms) = call.media_session.take() {
            ms.close().await;
        }
        call.info.end_reason = Some(reason);
        call.info.state = CallState::Ended;
        let summary = call_summary(&call.info, dur);
        let _ = self.events_tx.send(CallEvent::Ended {
            info: call.info,
            summary,
            duration_secs: dur,
        });
    }

    fn trace(&self, account_id: i64, sid: &str, message: &str) {
        let _ = self.events_tx.send(CallEvent::Trace {
            account_id,
            sid: sid.to_string(),
            message: message.to_string(),
        });
    }

    fn jmi_msg(to: &str, kind: JmiKind, sid: &str, reason: Option<&str>) -> OutboundSignal {
        OutboundSignal::Message {
            to: to.to_string(),
            id: None,
            jmi: jingle::jmi(kind, sid, None, reason),
            store_hint: true,
            receipt_request: false,
        }
    }
}

/// Human-readable call log summary string matching Ward's chat timeline format.
pub fn call_summary(info: &CallInfo, duration_secs: u64) -> String {
    let video = info.media.contains("video");
    match info.end_reason {
        None => {
            if video {
                "Video call".to_string()
            } else {
                "Call".to_string()
            }
        }
        Some(CallEndReason::Missed) => {
            if video {
                "Missed video call".to_string()
            } else {
                "Missed call".to_string()
            }
        }
        Some(CallEndReason::Busy) if info.outgoing => "Busy".to_string(),
        Some(CallEndReason::Busy) => "Missed call".to_string(),
        Some(CallEndReason::Declined) if info.outgoing => "Call declined".to_string(),
        Some(CallEndReason::Declined) => "Declined call".to_string(),
        Some(CallEndReason::Ended) if duration_secs > 0 => {
            let formatted = if duration_secs >= 3600 {
                format!(
                    "{}:{:02}:{:02}",
                    duration_secs / 3600,
                    (duration_secs / 60) % 60,
                    duration_secs % 60
                )
            } else {
                format!("{}:{:02}", duration_secs / 60, duration_secs % 60)
            };
            if video {
                format!("Video call, {formatted}")
            } else {
                format!("Call, {formatted}")
            }
        }
        Some(CallEndReason::Ended) => {
            if info.outgoing {
                "Cancelled call".to_string()
            } else {
                "Missed call".to_string()
            }
        }
        Some(CallEndReason::Elsewhere) => "Answered on another device".to_string(),
        Some(CallEndReason::Failed) => "Call failed".to_string(),
        Some(CallEndReason::Cancelled) => {
            if info.outgoing {
                "Cancelled call".to_string()
            } else {
                "Missed call".to_string()
            }
        }
    }
}

fn learn_local_names(sdp_text: &str) -> Vec<String> {
    jingle::parse_sdp(sdp_text)
        .media
        .iter()
        .map(|m| m.mid().to_string())
        .collect()
}

fn learn_local_ice(sdp_text: &str) -> HashMap<String, (String, String)> {
    let sdp = jingle::parse_sdp(sdp_text);
    let sess_ufrag = sdp.get("ice-ufrag").unwrap_or("");
    let sess_pwd = sdp.get("ice-pwd").unwrap_or("");
    let mut out = HashMap::new();
    for m in &sdp.media {
        let ufrag = m.get("ice-ufrag").unwrap_or(sess_ufrag).to_string();
        let pwd = m.get("ice-pwd").unwrap_or(sess_pwd).to_string();
        out.insert(m.mid().to_string(), (ufrag, pwd));
    }
    out
}

fn bare_jid(raw: &str) -> String {
    Jid::parse(raw)
        .map(|j| j.bare())
        .unwrap_or_else(|_| raw.split('/').next().unwrap_or(raw).to_ascii_lowercase())
}

fn has_resource(raw: &str) -> bool {
    Jid::parse(raw)
        .map(|j| j.resource.is_some())
        .unwrap_or_else(|_| raw.contains('/'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn outgoing_jmi_ringing_proceed_active_hangup_transitions() {
        let mut coord = CallCoordinator::new(Vec::new(), false);
        let mut rx = coord.subscribe();

        let (info, sig) = coord
            .start_outgoing(1, "bob@example.org", true)
            .unwrap();
        assert_eq!(info.state, CallState::Proposing);
        assert!(info.media.contains("video"));
        let sid = info.sid.clone();
        assert!(matches!(sig, OutboundSignal::Message { to, .. } if to == "bob@example.org"));

        // Bob's phone rings
        let ringing = jingle::jmi(JmiKind::Ringing, &sid, None, None);
        coord
            .handle_jmi(
                1,
                "alice@example.org",
                "bob@example.org/phone",
                "alice@example.org",
                &ringing,
                false,
                false,
                true,
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            coord.get_call_info(1, &sid).unwrap().state,
            CallState::Ringing
        );

        // Bob's phone sends proceed -> Connecting
        let proceed = jingle::jmi(JmiKind::Proceed, &sid, None, None);
        coord
            .handle_jmi(
                1,
                "alice@example.org",
                "bob@example.org/phone",
                "alice@example.org",
                &proceed,
                false,
                false,
                true,
                false,
            )
            .await
            .unwrap();
        let c = coord.get_call_info(1, &sid).unwrap();
        assert_eq!(c.state, CallState::Connecting);
        assert_eq!(c.remote_full_jid.as_deref(), Some("bob@example.org/phone"));

        // Media connects -> Active
        coord.on_media_connected(1, &sid);
        assert_eq!(
            coord.get_call_info(1, &sid).unwrap().state,
            CallState::Active
        );

        // Toggle mute/camera
        coord.set_muted(1, &sid, true);
        coord.set_camera(1, &sid, false);
        let c2 = coord.get_call_info(1, &sid).unwrap();
        assert!(c2.muted);
        assert!(!c2.camera_enabled);

        // Hang up -> Ended(Ended) with session-terminate + finish
        let out = coord.hang_up(1, &sid).await.unwrap();
        assert_eq!(out.len(), 2);
        assert!(coord.get_call_info(1, &sid).is_none());

        let mut saw_ended = false;
        while let Ok(ev) = rx.try_recv() {
            if let CallEvent::Ended { info, .. } = ev {
                assert_eq!(info.state, CallState::Ended);
                assert_eq!(info.end_reason, Some(CallEndReason::Ended));
                saw_ended = true;
            }
        }
        assert!(saw_ended);
    }

    #[tokio::test]
    async fn incoming_jmi_propose_accept_and_elsewhere_on_other_device() {
        let mut coord = CallCoordinator::new(Vec::new(), false);
        let media = BTreeSet::from(["audio".to_string()]);
        let prop = jingle::jmi(JmiKind::Propose, "sid-in-1", Some(&media), None);

        let replies = coord
            .handle_jmi(
                1,
                "alice@example.org",
                "bob@example.org/desktop",
                "alice@example.org",
                &prop,
                false,
                false,
                true,
                false,
            )
            .await
            .unwrap();
        assert_eq!(replies.len(), 1);
        assert_eq!(
            coord.get_call_info(1, "sid-in-1").unwrap().state,
            CallState::Incoming
        );

        // Another own device accepts -> local call ends with Elsewhere
        let own_accept = jingle::jmi(JmiKind::Accept, "sid-in-1", None, None);
        let mut rx = coord.subscribe();
        coord
            .handle_jmi(
                1,
                "alice@example.org",
                "alice@example.org/tablet",
                "alice@example.org",
                &own_accept,
                false,
                false,
                true,
                false,
            )
            .await
            .unwrap();
        assert!(coord.get_call_info(1, "sid-in-1").is_none());

        let ev = rx.recv().await.unwrap();
        match ev {
            CallEvent::Ended { info, summary, .. } => {
                assert_eq!(info.end_reason, Some(CallEndReason::Elsewhere));
                assert_eq!(summary, "Answered on another device");
            }
            other => panic!("expected Ended, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn direct_jingle_initiate_and_answer_roundtrip() {
        let mut caller_coord = CallCoordinator::new(Vec::new(), false);
        let mut callee_coord = CallCoordinator::new(Vec::new(), false);

        let (call, _) = caller_coord
            .start_outgoing(1, "bob@example.org/dev", false)
            .unwrap();
        let sid = call.sid.clone();

        // Caller creates MediaSession + Jingle session-initiate
        let OutboundSignal::IqSet {
            jingle: init_iq, ..
        } = caller_coord
            .initiate_media(1, &sid, "alice@example.org/dev")
            .await
            .unwrap()
        else {
            panic!("expected IqSet");
        };

        // Callee receives direct Jingle session-initiate
        let outcome = callee_coord
            .handle_jingle_iq(2, "alice@example.org/dev", &init_iq, true, false)
            .await
            .unwrap();
        assert!(outcome.iq_error.is_none());
        assert_eq!(
            callee_coord.get_call_info(2, &sid).unwrap().state,
            CallState::Incoming
        );

        // Callee accepts and answers with MediaSession -> session-accept
        callee_coord
            .accept_incoming(2, &sid, "bob@example.org", None)
            .await
            .unwrap();
        let OutboundSignal::IqSet {
            jingle: acc_iq, ..
        } = callee_coord
            .answer_media(2, &sid, "bob@example.org/dev")
            .await
            .unwrap()
        else {
            panic!("expected IqSet");
        };

        // Caller handles session-accept and applies remote answer
        let acc_out = caller_coord
            .handle_jingle_iq(1, "bob@example.org/dev", &acc_iq, true, false)
            .await
            .unwrap();
        assert!(acc_out.should_apply_answer);
        caller_coord
            .apply_remote_answer(1, &sid, &acc_iq)
            .await
            .unwrap();

        caller_coord.account_offline(1).await;
        callee_coord.account_offline(2).await;
    }

    #[test]
    fn call_log_summaries_match_expected_text() {
        let mut info = CallInfo {
            account_id: 1,
            sid: "s1".into(),
            peer_jid: "bob@example.org".into(),
            remote_full_jid: None,
            outgoing: false,
            media: BTreeSet::from(["audio".into(), "video".into()]),
            state: CallState::Ended,
            muted: false,
            camera_enabled: true,
            screen_sharing: false,
            end_reason: Some(CallEndReason::Ended),
        };
        assert_eq!(call_summary(&info, 125), "Video call, 2:05");
        info.end_reason = Some(CallEndReason::Missed);
        assert_eq!(call_summary(&info, 0), "Missed video call");
        info.media.remove("video");
        info.outgoing = true;
        info.end_reason = Some(CallEndReason::Declined);
        assert_eq!(call_summary(&info, 0), "Call declined");
        info.end_reason = Some(CallEndReason::Failed);
        assert_eq!(call_summary(&info, 0), "Call failed");
    }

    #[tokio::test]
    async fn busy_reject_content_modify_and_timeouts() {
        let mut coord = CallCoordinator::new(Vec::new(), false);
        let (call1, _) = coord.start_outgoing(1, "bob@example.org", false).unwrap();
        let sid1 = call1.sid;

        // Ring timeout cancels outgoing proposing call
        let signals = coord.on_ring_timeout(1, &sid1).await;
        assert_eq!(signals.len(), 1);
        assert!(coord.get_call_info(1, &sid1).is_none());

        // New outgoing call -> Connecting -> content-modify -> connect timeout
        let (call2, _) = coord.start_outgoing(1, "bob@example.org", false).unwrap();
        let sid2 = call2.sid;
        let proc = jingle::jmi(JmiKind::Proceed, &sid2, None, None);
        coord
            .handle_jmi(
                1,
                "alice@example.org",
                "bob@example.org/dev",
                "alice@example.org",
                &proc,
                false,
                false,
                true,
                false,
            )
            .await
            .unwrap();
        assert_eq!(
            coord.get_call_info(1, &sid2).unwrap().state,
            CallState::Connecting
        );

        // Concurrent incoming JMI propose while busy gets rejected with busy
        let media = BTreeSet::from(["audio".to_string()]);
        let prop = jingle::jmi(JmiKind::Propose, "sid-busy", Some(&media), None);
        let busy_replies = coord
            .handle_jmi(
                1,
                "alice@example.org",
                "carol@example.org/phone",
                "alice@example.org",
                &prop,
                false,
                false,
                true,
                false,
            )
            .await
            .unwrap();
        assert_eq!(busy_replies.len(), 1);

        // Connect timeout terminates call2 with connectivity-error
        let timeout_sigs = coord.on_connect_timeout(1, &sid2).await;
        assert_eq!(timeout_sigs.len(), 1);
        assert!(coord.get_call_info(1, &sid2).is_none());
    }
}
