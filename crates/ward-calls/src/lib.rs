//! Pure-Rust Jingle (XEP-0166 / 0167 / 0353), STUN/TURN (XEP-0215), and
//! Sans-IO WebRTC media engine (`str0m`) for Ward audio/video calls.

pub mod audio;
pub mod jingle;
pub mod media;
pub mod service;
pub mod stun;
pub mod turn;

pub use jingle::{IceCandidate, JingleAction, JmiKind};
pub use media::{
    FrameTransform, MediaConfig, MediaConnectionState, MediaEvent, MediaFrame, MediaSession,
    MediaTrackKind, RenegotiationOptions,
};
pub use service::{CallCoordinator, CallEvent, CallLogEntry, CallSession, OutboundSignal};

use std::collections::BTreeSet;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const NS_JINGLE: &str = "urn:xmpp:jingle:1";
pub const NS_JINGLE_RTP: &str = "urn:xmpp:jingle:apps:rtp:1";
pub const NS_JINGLE_ICE_UDP: &str = "urn:xmpp:jingle:transports:ice-udp:1";
pub const NS_JINGLE_DTLS: &str = "urn:xmpp:jingle:apps:dtls:0";
pub const NS_JMI: &str = "urn:xmpp:jingle-message:0";
pub const NS_EXTDISCO: &str = "urn:xmpp:extdisco:2";

#[derive(Debug, Error)]
pub enum CallError {
    #[error("ICE/STUN error: {0}")]
    Ice(String),
    #[error("Jingle signaling error: {0}")]
    Jingle(String),
    #[error("WebRTC media error: {0}")]
    Media(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, CallError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CallState {
    Proposing,
    Ringing,
    Incoming,
    Connecting,
    Active,
    Ended,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CallEndReason {
    Missed,
    Declined,
    Busy,
    Cancelled,
    Failed,
    Ended,
    Elsewhere,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IceServer {
    pub kind: String, // "stun" | "stuns" | "turn" | "turns"
    pub host: String,
    pub port: u16,
    pub transport: String, // "udp" | "tcp"
    pub username: Option<String>,
    pub password: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CallInfo {
    pub account_id: i64,
    pub sid: String,
    pub peer_jid: String,
    pub remote_full_jid: Option<String>,
    pub outgoing: bool,
    pub media: BTreeSet<String>,
    pub state: CallState,
    pub muted: bool,
    pub camera_enabled: bool,
    pub screen_sharing: bool,
    pub end_reason: Option<CallEndReason>,
}
