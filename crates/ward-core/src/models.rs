//! Domain models, runtime state structs, errors, and reactive `CoreEvent` definitions.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
pub use ward_calls::{CallEndReason, CallInfo, CallState};
pub use ward_storage::{
    AccountRow, AttachmentRow, CapsRow, ChatPreview, ChatRow, ContactRow, MamStateRow,
    MessageEditRow, MessageRow, NewAttachment, NewMessage, OccupantRow, OmemoDeviceRow,
    PendingOpRow, PgpKeyRow, PqDeviceRow, Protocol, ReactionRow, ReceiptRow, RequestRow,
    ScheduledRow, SearchHit, message_status,
};
use ward_xmpp::stanzas::ParsedMessage;

#[derive(Debug, Error)]
pub enum CoreError {
    #[error("storage error: {0}")]
    Storage(#[from] ward_storage::StorageError),
    #[error("XMPP error: {0}")]
    Xmpp(#[from] ward_xmpp::XmppError),
    #[error("OMEMO error: {0}")]
    Omemo(#[from] ward_omemo::OmemoError),
    #[error("call error: {0}")]
    Call(#[from] ward_calls::CallError),
    #[error("encryption blocked: {0}")]
    EncryptionBlocked(String),
    #[error("only this device: cannot send encrypted note to self")]
    OnlyThisDevice,
    #[error("no peer PQ devices: {0}")]
    PqNoPeerDevices(String),
    #[error("not connected: {0}")]
    NotConnected(String),
    #[error("account not found: {0}")]
    AccountNotFound(i64),
    #[error("chat not found: {0}")]
    ChatNotFound(i64),
    #[error("upload error: {0}")]
    Upload(String),
    #[error("HTTP error ({status}): {message}")]
    Http { status: u16, message: String },
    #[error("cancelled")]
    Cancelled,
    #[error("GPG error: {0}")]
    Gpg(String),
    #[error("registration error ({condition}): {message}")]
    Registration { condition: String, message: String },
    #[error("MUC error ({condition}): {message}")]
    Muc { condition: String, message: String },
    #[error("Matrix error: {0}")]
    Matrix(#[from] ward_matrix::MatrixError),
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, CoreError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountState {
    Offline,
    Connecting,
    Online,
    Error,
    Disabled,
    Locked,
}

impl AccountState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::Connecting => "connecting",
            Self::Online => "online",
            Self::Error => "error",
            Self::Disabled => "disabled",
            Self::Locked => "locked",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EncryptionPolicy {
    Default,
    Pq,
    Omemo,
    Omemo2,
    OmemoLegacy,
    Pgp,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRuntime {
    pub row: AccountRow,
    pub state: AccountState,
    pub step: String,
    pub error: String,
    pub error_kind: String,
    pub show: String,
    pub status: String,
    pub nickname: String,
    pub avatar: String,
    pub is_admin: bool,
    pub can_upload: bool,
    pub upload_limit: u64,
    pub has_mam: bool,
    pub omemo_ready: bool,
    pub unread: i64,
}

impl AccountRuntime {
    pub fn from_row(row: AccountRow) -> Self {
        let nickname = row
            .options
            .get("nickname")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let show = row
            .options
            .get("_show")
            .and_then(|v| v.as_str())
            .unwrap_or("available")
            .to_string();
        let status = row
            .options
            .get("_status")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let avatar = row
            .options
            .get("_avatar_path")
            .and_then(|v| v.as_str())
            .filter(|p| !p.is_empty() && std::path::Path::new(p).is_file())
            .unwrap_or("")
            .to_string();
        let state = if row.enabled {
            AccountState::Offline
        } else {
            AccountState::Disabled
        };
        Self {
            row,
            state,
            step: String::new(),
            error: String::new(),
            error_kind: String::new(),
            show,
            status,
            nickname,
            avatar,
            is_admin: false,
            can_upload: false,
            upload_limit: 0,
            has_mam: false,
            omemo_ready: false,
            unread: 0,
        }
    }

    pub fn display_name(&self) -> String {
        if !self.row.label.is_empty() {
            self.row.label.clone()
        } else if !self.nickname.is_empty() {
            self.nickname.clone()
        } else {
            self.row.jid.clone()
        }
    }

    pub fn is_matrix(&self) -> bool {
        self.row.protocol.is_matrix()
    }

    pub fn option(&self, key: &str) -> Value {
        if let Some(v) = self.row.options.get(key) {
            return v.clone();
        }
        ward_storage::schema::account_default(key).unwrap_or(Value::Null)
    }

    pub fn option_str(&self, key: &str) -> String {
        self.option(key).as_str().unwrap_or("").to_string()
    }

    pub fn option_bool(&self, key: &str) -> bool {
        self.option(key).as_bool().unwrap_or(false)
    }

    pub fn option_i64(&self, key: &str) -> i64 {
        self.option(key).as_i64().unwrap_or(0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourcePresence {
    pub show: String,
    pub status: String,
    pub priority: i32,
    pub caps: String,
    pub idle: Option<i64>,
}

pub fn show_order(show: &str) -> u8 {
    match show {
        "chat" | "available" => 0,
        "dnd" => 1,
        "away" => 2,
        "xa" => 3,
        "offline" => 4,
        "error" => 5,
        _ => 9,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContactRuntime {
    pub row: ContactRow,
    pub show: String,
    pub status: String,
    pub avatar: String,
    pub idle_since: i64,
    pub display_name: String,
    pub resources: BTreeMap<String, ResourcePresence>,
}

impl ContactRuntime {
    pub fn from_row(row: ContactRow, avatar: String) -> Self {
        let mut c = Self {
            row,
            show: "offline".to_string(),
            status: String::new(),
            avatar,
            idle_since: 0,
            display_name: String::new(),
            resources: BTreeMap::new(),
        };
        c.refresh_name();
        c
    }

    pub fn refresh_name(&mut self) {
        self.display_name = ward_storage::names::contact_display_name(&self.row).to_string();
    }

    pub fn best_presence(&self) -> (String, String) {
        if self.resources.is_empty() {
            return ("offline".to_string(), String::new());
        }
        let best = self
            .resources
            .values()
            .min_by_key(|r| (-r.priority, show_order(&r.show)))
            .unwrap();
        (best.show.clone(), best.status.clone())
    }

    pub fn sees_us(&self) -> bool {
        matches!(self.row.subscription.as_str(), "from" | "both")
    }

    pub fn we_see(&self) -> bool {
        matches!(self.row.subscription.as_str(), "to" | "both")
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatRuntime {
    pub row: ChatRow,
    pub preview: String,
    pub preview_sender: String,
    pub typing: String,
    pub avatar: String,
    pub show: String,
    pub subject: String,
    pub member_count: i64,
    pub joined: bool,
    pub join_error: String,
    pub our_nick: String,
    pub our_role: String,
    pub our_affiliation: String,
    pub encryptable: bool,
    pub encryption_state: String,
    pub encryption_reason: String,
    pub new_devices: usize,
}

impl ChatRuntime {
    pub fn from_row(row: ChatRow) -> Self {
        Self {
            row,
            preview: String::new(),
            preview_sender: String::new(),
            typing: String::new(),
            avatar: String::new(),
            show: "offline".to_string(),
            subject: String::new(),
            member_count: 0,
            joined: false,
            join_error: String::new(),
            our_nick: String::new(),
            our_role: String::new(),
            our_affiliation: String::new(),
            encryptable: false,
            encryption_state: String::new(),
            encryption_reason: String::new(),
            new_devices: 0,
        }
    }

    pub fn is_group(&self) -> bool {
        self.row.chat_type == "groupchat"
    }

    pub fn is_muted(&self, now_ms: i64) -> bool {
        self.row.muted_until == -1 || self.row.muted_until > now_ms
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReactionSummary {
    pub emoji: String,
    pub senders: Vec<String>,
    pub includes_me: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MessageView {
    pub row: MessageRow,
    pub sender_name: String,
    pub reactions: Vec<ReactionSummary>,
    pub attachments: Vec<AttachmentRow>,
    pub reply_preview: String,
    pub reply_author: String,
    pub reply_target: i64,
    pub mentions_me: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceItem {
    pub jid: String,
    pub device_id: i64,
    pub fingerprint: String,
    pub label: String,
    pub trust: String,
    pub active: bool,
    pub inactive: bool,
    pub own: bool,
    pub this_device: bool,
    pub versions: String,
    pub first_seen: i64,
    pub last_used: i64,
    pub kind: String, // "pq" | "omemo" | "pgp"
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MucOccupant {
    pub nick: String,
    pub real_jid: String,
    pub occupant_id: String,
    pub role: String,
    pub affiliation: String,
    pub show: String,
    pub status: String,
    pub avatar: String,
    pub hats: String,
    pub is_self: bool,
}

pub fn role_order(role: &str) -> u8 {
    match role {
        "moderator" => 0,
        "participant" => 1,
        "visitor" => 2,
        "none" => 3,
        _ => 9,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notification {
    pub id: String,
    pub chat_id: i64,
    pub account_id: i64,
    pub title: String,
    pub body: String,
    pub icon: String,
    pub sound: String,
    pub priority: String,
    pub is_request: bool,
}

#[derive(Debug, Clone)]
pub struct IncomingMessage {
    pub pm: ParsedMessage,
    pub outgoing: bool,
    pub peer: String,
    pub when: i64,
    pub mode: String, // "live" | "catchup" | "scrollback"
    pub archive_id: String,
    pub encryption: String,
    pub sender_device: i64,
    pub trust: String,
    pub decrypt_error: String,
    pub extra: HashMap<String, Value>,
}

impl IncomingMessage {
    pub fn new(
        pm: ParsedMessage,
        outgoing: bool,
        peer: String,
        when: i64,
        mode: impl Into<String>,
        archive_id: impl Into<String>,
    ) -> Self {
        Self {
            pm,
            outgoing,
            peer,
            when,
            mode: mode.into(),
            archive_id: archive_id.into(),
            encryption: String::new(),
            sender_device: 0,
            trust: String::new(),
            decrypt_error: String::new(),
            extra: HashMap::new(),
        }
    }
}

/// Reactive events broadcast from `Core` to `ward-gtk`, `ward-bridge`, and `ApiServer`.
#[derive(Debug, Clone)]
pub enum CoreEvent {
    AccountUpdated(AccountRow),
    AccountRemoved(i64),
    AccountStateChanged {
        account_id: i64,
        state: AccountState,
        error: Option<String>,
    },
    ContactUpdated(ContactRow),
    ChatUpdated(ChatRow),
    ChatRemoved(i64),
    MessageReceived(MessageRow),
    MessageUpdated(MessageRow),
    SendFailed {
        chat_id: i64,
        message_id: i64,
        reason: String,
    },
    TypingChanged {
        chat_id: i64,
        senders: Vec<String>,
    },
    UnreadChanged,
    RequestsChanged,
    ScheduledChanged,
    CallUpdated(ward_calls::CallInfo),
    CertProblem {
        account_id: i64,
        host: String,
        sha256: String,
        reason: String,
    },
    PreQuantumWarning {
        chat_id: Option<i64>,
        jid: String,
        protocol: String,
    },
    MucJoined {
        chat_id: i64,
    },
    MucLeft {
        chat_id: i64,
        reason: String,
    },
    MucInvite {
        account_id: i64,
        room: String,
        from: String,
        reason: String,
        password: String,
    },
    OccupantsChanged {
        chat_id: i64,
    },
    SubscriptionRequest {
        account_id: i64,
        jid: String,
        kind: String,
    },
    DevicesChanged {
        account_id: i64,
        jid: String,
    },
    NewDevices {
        chat_id: Option<i64>,
        jid: String,
        protocol: String,
        devices: Vec<DeviceItem>,
    },
    TransferProgress {
        attachment_id: i64,
        progress: f64,
    },
    NotificationShown(Notification),
    NotificationWithdrawn(String),
    XmlStanza {
        account_id: i64,
        incoming: bool,
        stanza: String,
    },
    E2eReady {
        account_id: i64,
        protocol: String,
    },
    MatrixVerificationUpdated(MatrixVerificationEvent),
    MatrixUnverifiedLoginChanged {
        account_id: i64,
        alert: Option<MatrixUnverifiedDeviceAlert>,
    },
}

#[derive(Debug, Clone)]
pub struct MatrixUnverifiedDeviceAlert {
    pub account_id: i64,
    pub user_id: String,
    pub device_id: String,
    pub display_name: String,
    pub last_seen_ip: String,
    pub last_seen_ts: i64,
    pub total_unverified: usize,
}

#[derive(Debug, Clone)]
pub struct MatrixVerificationEvent {
    pub account_id: i64,
    pub transaction_id: String,
    pub user_id: String,
    pub device_id: String,
    pub phase: String,
    pub emojis: Vec<(String, String)>,
    pub decimals: Option<(u16, u16, u16)>,
}
