//! Domain & database row structs matching the Ward SQLite schema (`0001_init.sql`..`0005_matrix.sql`).

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Supported messaging protocols.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Protocol {
    #[default]
    Xmpp,
    Matrix,
}

impl Protocol {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Xmpp => "xmpp",
            Self::Matrix => "matrix",
        }
    }

    pub fn is_xmpp(&self) -> bool {
        matches!(self, Self::Xmpp)
    }

    pub fn is_matrix(&self) -> bool {
        matches!(self, Self::Matrix)
    }

    pub fn from_db(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "matrix" => Self::Matrix,
            _ => Self::Xmpp,
        }
    }
}

impl fmt::Display for Protocol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Protocol {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "xmpp" => Ok(Self::Xmpp),
            "matrix" => Ok(Self::Matrix),
            other => Err(format!("unknown protocol: {other}")),
        }
    }
}

/// Message delivery status values (matches `ward/core/models.py`).
pub mod status {
    pub const FAILED: i32 = -1;
    pub const PENDING: i32 = 0;
    pub const SENT: i32 = 1;
    pub const DELIVERED: i32 = 2;
    pub const READ: i32 = 3;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRow {
    pub id: i64,
    pub jid: String,
    pub resource: String,
    pub enabled: bool,
    pub color: String,
    pub label: String,
    pub position: i64,
    pub options: Value,
    pub created_at: i64,
    #[serde(default)]
    pub protocol: Protocol,
    #[serde(default)]
    pub homeserver_url: String,
    #[serde(default)]
    pub matrix_device_id: String,
    #[serde(default)]
    pub sync_token: String,
    #[serde(default)]
    pub sliding_sync_pos: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactRow {
    pub id: i64,
    pub account_id: i64,
    pub jid: String,
    pub name: String,
    pub nickname: String,
    pub pep_nick: String,
    pub groups: Vec<String>,
    pub subscription: String,
    pub ask: String,
    pub in_roster: bool,
    pub avatar_hash: String,
    pub blocked: bool,
    pub is_gateway: bool,
    pub last_seen: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRow {
    pub id: i64,
    pub account_id: i64,
    pub jid: String,
    pub chat_type: String,
    pub name: String,
    pub pinned: bool,
    pub muted_until: i64,
    pub archived: bool,
    pub open: bool,
    pub is_request: bool,
    pub draft: String,
    pub last_read_id: i64,
    pub last_activity: i64,
    pub unread: i64,
    pub mentions: i64,
    pub folder: String,
    pub encryption: String,
    pub notify: String,
    pub options: Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageRow {
    pub id: i64,
    pub chat_id: i64,
    pub stanza_id: Option<String>,
    pub origin_id: Option<String>,
    pub msg_id: Option<String>,
    pub sender: String,
    pub sender_jid: String,
    pub occupant_id: String,
    pub direction: i32,
    pub timestamp: i64,
    pub body: String,
    pub is_markdown: bool,
    pub kind: String,
    pub encryption: String,
    pub sender_device: Option<i64>,
    pub trust_at_receipt: String,
    pub edited: bool,
    pub retracted: i32,
    pub reply_to: String,
    pub reply_to_jid: String,
    pub status: i32,
    pub error: String,
    pub extra: Value,
    #[serde(default)]
    pub thread_root_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewMessage {
    pub chat_id: i64,
    pub stanza_id: Option<String>,
    pub origin_id: Option<String>,
    pub msg_id: Option<String>,
    pub sender: String,
    pub sender_jid: String,
    pub occupant_id: String,
    pub direction: i32,
    pub timestamp: i64,
    pub body: String,
    pub is_markdown: bool,
    pub kind: String,
    pub encryption: String,
    pub sender_device: Option<i64>,
    pub trust_at_receipt: String,
    pub edited: bool,
    pub retracted: i32,
    pub reply_to: String,
    pub reply_to_jid: String,
    pub status: i32,
    pub error: String,
    pub extra: Value,
    #[serde(default)]
    pub thread_root_id: String,
}

impl Default for NewMessage {
    fn default() -> Self {
        Self {
            chat_id: 0,
            stanza_id: None,
            origin_id: None,
            msg_id: None,
            sender: String::new(),
            sender_jid: String::new(),
            occupant_id: String::new(),
            direction: 0,
            timestamp: 0,
            body: String::new(),
            is_markdown: false,
            kind: "text".to_string(),
            encryption: String::new(),
            sender_device: None,
            trust_at_receipt: String::new(),
            edited: false,
            retracted: 0,
            reply_to: String::new(),
            reply_to_jid: String::new(),
            status: status::PENDING,
            error: String::new(),
            extra: Value::Object(Default::default()),
            thread_root_id: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageEditRow {
    pub id: i64,
    pub message_id: i64,
    pub body: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRow {
    pub id: i64,
    pub message_id: i64,
    pub url: String,
    pub aes_key: String,
    pub aes_iv: String,
    pub name: String,
    pub mime: String,
    pub size: Option<i64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub duration: Option<i32>,
    pub sha256: String,
    pub local_path: String,
    pub thumbnail: String,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewAttachment {
    pub url: String,
    pub aes_key: String,
    pub aes_iv: String,
    pub name: String,
    pub mime: String,
    pub size: Option<i64>,
    pub width: Option<i32>,
    pub height: Option<i32>,
    pub duration: Option<i32>,
    pub sha256: String,
    pub local_path: String,
    pub thumbnail: String,
    pub state: String,
}

impl Default for NewAttachment {
    fn default() -> Self {
        Self {
            url: String::new(),
            aes_key: String::new(),
            aes_iv: String::new(),
            name: String::new(),
            mime: String::new(),
            size: None,
            width: None,
            height: None,
            duration: None,
            sha256: String::new(),
            local_path: String::new(),
            thumbnail: String::new(),
            state: "remote".to_string(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionRow {
    pub message_id: i64,
    pub sender: String,
    pub emojis: Vec<String>,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptRow {
    pub message_id: i64,
    pub recipient: String,
    pub delivered_at: Option<i64>,
    pub displayed_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MamStateRow {
    pub account_id: i64,
    pub archive: String,
    pub last_id: String,
    pub last_ts: i64,
    pub oldest_id: String,
    pub complete: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingOpRow {
    pub id: i64,
    pub chat_id: i64,
    pub target: String,
    pub kind: String,
    pub payload: Value,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OmemoDeviceRow {
    pub account_id: i64,
    pub jid: String,
    pub device_id: i64,
    pub first_seen: i64,
    pub last_message: Option<i64>,
    pub verified_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PqDeviceRow {
    pub account_id: i64,
    pub jid: String,
    pub device_id: i64,
    pub label: String,
    pub trust: String,
    pub fingerprint: String,
    pub active: bool,
    pub first_seen: i64,
    pub last_message: Option<i64>,
    pub verified_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PgpKeyRow {
    pub account_id: i64,
    pub jid: String,
    pub fingerprint: String,
    pub trust: String,
    pub announced: bool,
    pub first_seen: i64,
    pub last_seen: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OccupantRow {
    pub chat_id: i64,
    pub occupant_id: String,
    pub nick: String,
    pub real_jid: String,
    pub last_seen: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CapsRow {
    pub node: String,
    pub identities: Value,
    pub features: Vec<String>,
    pub forms: Value,
    pub fetched_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestRow {
    pub account_id: i64,
    pub jid: String,
    pub kind: String,
    pub text: String,
    pub timestamp: i64,
    pub chat_id: i64,
    #[serde(default)]
    pub encryption: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScheduledRow {
    pub id: String,
    pub account_id: i64,
    pub chat_id: i64,
    #[serde(default)]
    pub jid: String,
    pub text: String,
    pub send_at: i64,
    #[serde(default)]
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchHit {
    pub message_id: i64,
    pub chat_id: i64,
    pub sender: String,
    pub direction: i32,
    pub timestamp: i64,
    pub body: String,
    pub is_markdown: bool,
    pub snippet: String,
    pub chat_name: String,
    pub chat_jid: String,
    pub chat_type: String,
    pub account_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatPreview {
    pub chat_id: i64,
    pub message: MessageRow,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixRoomRow {
    pub account_id: i64,
    pub room_id: String,
    pub canonical_alias: String,
    pub room_version: String,
    pub room_type: String,
    pub is_direct: bool,
    pub prev_batch: String,
    pub encrypted: bool,
    pub encryption_algo: String,
    pub rotation_ms: i64,
    pub rotation_msgs: i64,
    pub join_rule: String,
    pub history_visibility: String,
    pub power_levels_json: String,
    pub tombstone_room_id: String,
    #[serde(default = "default_empty_json_array")]
    pub pinned_event_ids_json: String,
    #[serde(default)]
    pub fully_read_event_id: String,
    #[serde(default)]
    pub marked_unread: bool,
    #[serde(default = "default_guest_access")]
    pub guest_access: String,
    #[serde(default = "default_empty_json_object")]
    pub server_acl_json: String,
    #[serde(default = "default_empty_json_array")]
    pub alt_aliases_json: String,
    #[serde(default)]
    pub predecessor_room_id: String,
}

fn default_empty_json_array() -> String {
    "[]".to_string()
}

fn default_empty_json_object() -> String {
    "{}".to_string()
}

fn default_guest_access() -> String {
    "forbidden".to_string()
}

impl Default for MatrixRoomRow {
    fn default() -> Self {
        Self {
            account_id: 0,
            room_id: String::new(),
            canonical_alias: String::new(),
            room_version: String::new(),
            room_type: String::new(),
            is_direct: false,
            prev_batch: String::new(),
            encrypted: false,
            encryption_algo: String::new(),
            rotation_ms: 604_800_000,
            rotation_msgs: 100,
            join_rule: "invite".to_string(),
            history_visibility: "shared".to_string(),
            power_levels_json: "{}".to_string(),
            tombstone_room_id: String::new(),
            pinned_event_ids_json: "[]".to_string(),
            fully_read_event_id: String::new(),
            marked_unread: false,
            guest_access: "forbidden".to_string(),
            server_acl_json: "{}".to_string(),
            alt_aliases_json: "[]".to_string(),
            predecessor_room_id: String::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixReadReceiptRow {
    pub chat_id: i64,
    pub user_id: String,
    pub thread_id: String,
    pub event_id: String,
    pub receipt_type: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixPollVoteRow {
    pub chat_id: i64,
    pub poll_event_id: String,
    pub sender: String,
    pub answers_json: String,
    pub timestamp: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixUtdEventRow {
    pub chat_id: i64,
    pub event_id: String,
    pub session_id: String,
    pub sender_key: String,
    pub raw_event_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixWidgetRow {
    pub chat_id: i64,
    pub state_key: String,
    pub widget_id: String,
    pub widget_type: String,
    pub name: String,
    pub url: String,
    pub creator: String,
    pub raw_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixSpaceChildRow {
    pub account_id: i64,
    pub space_id: String,
    pub child_room_id: String,
    pub order_key: String,
    pub suggested: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixCryptoAccountRow {
    pub account_id: i64,
    pub device_id: String,
    pub olm_account_pickle: String,
    pub cross_signing_json: String,
    pub backup_version: String,
    pub backup_key_b64: String,
    pub ssss_default_key_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixDeviceRow {
    pub account_id: i64,
    pub user_id: String,
    pub device_id: String,
    pub display_name: String,
    pub curve25519_key: String,
    pub ed25519_key: String,
    pub trust: String,
    pub algorithms_json: String,
    pub signatures_json: String,
    pub deleted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixOlmSessionRow {
    pub account_id: i64,
    pub sender_key: String,
    pub session_id: String,
    pub pickle: String,
    pub created_at: i64,
    pub last_used: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixMegolmInboundRow {
    pub account_id: i64,
    pub room_id: String,
    pub sender_key: String,
    pub session_id: String,
    pub pickle: String,
    pub forwarding_chain_json: String,
    pub backed_up: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixMegolmOutboundRow {
    pub account_id: i64,
    pub room_id: String,
    pub session_id: String,
    pub pickle: String,
    pub created_at: i64,
    pub message_count: i64,
    pub shared_devices_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatrixAccountDataRow {
    pub account_id: i64,
    pub room_id: String,
    pub event_type: String,
    pub content_json: String,
}
