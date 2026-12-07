//! Domain & database row structs matching the Ward SQLite schema (`0001_init.sql`..`0004_pq.sql`).

use serde::{Deserialize, Serialize};
use serde_json::Value;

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
