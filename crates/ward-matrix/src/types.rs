//! Strongly-typed Matrix Client-Server API (v1.1–v1.16 + MSCs) data types.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fmt;

/// Validated Matrix User ID (`@localpart:server`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UserId(String);

impl UserId {
    pub fn parse(s: impl Into<String>) -> crate::Result<Self> {
        let s = s.into();
        if !s.starts_with('@') || !s.contains(':') || s.len() < 4 {
            return Err(crate::MatrixError::InvalidIdentifier(format!(
                "invalid Matrix user ID: {s}"
            )));
        }
        let (local, server) = s[1..].split_once(':').ok_or_else(|| {
            crate::MatrixError::InvalidIdentifier(format!("invalid Matrix user ID: {s}"))
        })?;
        if local.is_empty() || server.is_empty() {
            return Err(crate::MatrixError::InvalidIdentifier(format!(
                "invalid Matrix user ID: {s}"
            )));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn localpart(&self) -> &str {
        self.0[1..].split_once(':').map(|(l, _)| l).unwrap_or("")
    }

    pub fn server_name(&self) -> &str {
        self.0[1..].split_once(':').map(|(_, s)| s).unwrap_or("")
    }
}

impl fmt::Display for UserId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for UserId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Validated Matrix Room ID (`!opaque_id:server`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoomId(String);

impl RoomId {
    pub fn parse(s: impl Into<String>) -> crate::Result<Self> {
        let s = s.into();
        if !s.starts_with('!') || s.len() < 3 {
            return Err(crate::MatrixError::InvalidIdentifier(format!(
                "invalid Matrix room ID: {s}"
            )));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RoomId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for RoomId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Validated Matrix Room Alias (`#localpart:server`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RoomAlias(String);

impl RoomAlias {
    pub fn parse(s: impl Into<String>) -> crate::Result<Self> {
        let s = s.into();
        if !s.starts_with('#') || !s.contains(':') || s.len() < 4 {
            return Err(crate::MatrixError::InvalidIdentifier(format!(
                "invalid Matrix room alias: {s}"
            )));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RoomAlias {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Matrix Event ID (`$...`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EventId(String);

impl EventId {
    pub fn parse(s: impl Into<String>) -> crate::Result<Self> {
        let s = s.into();
        if !s.starts_with('$') || s.len() < 2 {
            return Err(crate::MatrixError::InvalidIdentifier(format!(
                "invalid Matrix event ID: {s}"
            )));
        }
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for EventId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Matrix Device ID.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeviceId(String);

impl DeviceId {
    pub fn new(s: impl Into<String>) -> Self {
        Self(s.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DeviceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Matrix Content URI (`mxc://server_name/media_id`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MxcUri(String);

impl MxcUri {
    pub fn parse(s: impl Into<String>) -> crate::Result<Self> {
        let s = s.into();
        let rest = s.strip_prefix("mxc://").ok_or_else(|| {
            crate::MatrixError::InvalidIdentifier(format!("invalid mxc URI: {s}"))
        })?;
        let (server, media_id) = rest.split_once('/').ok_or_else(|| {
            crate::MatrixError::InvalidIdentifier(format!("invalid mxc URI: {s}"))
        })?;
        if server.is_empty() || media_id.is_empty() || media_id.contains('/') {
            return Err(crate::MatrixError::InvalidIdentifier(format!(
                "invalid mxc URI: {s}"
            )));
        }
        Ok(Self(s))
    }

    pub fn parts(&self) -> (&str, &str) {
        let rest = &self.0["mxc://".len()..];
        rest.split_once('/').unwrap_or(("", ""))
    }

    pub fn server_name(&self) -> &str {
        self.parts().0
    }

    pub fn media_id(&self) -> &str {
        self.parts().1
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MxcUri {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Generic Matrix event envelope (timeline / state / account_data / ephemeral).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatrixEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    #[serde(default)]
    pub content: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub origin_server_ts: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub room_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsigned: Option<UnsignedData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacts: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnsignedData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub age: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transaction_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub redacted_because: Option<Box<MatrixEvent>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prev_content: Option<Value>,
    #[serde(default, rename = "m.relations", skip_serializing_if = "Option::is_none")]
    pub relations: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToDeviceEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub sender: String,
    #[serde(default)]
    pub content: Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Membership {
    Invite,
    Join,
    Knock,
    Leave,
    Ban,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinRule {
    Public,
    Knock,
    Invite,
    Private,
    Restricted,
    KnockRestricted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryVisibility {
    Invited,
    Joined,
    Shared,
    WorldReadable,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoomEncryptionConfig {
    pub algorithm: String,
    #[serde(default = "default_rotation_ms")]
    pub rotation_period_ms: u64,
    #[serde(default = "default_rotation_msgs")]
    pub rotation_period_msgs: u64,
}

fn default_rotation_ms() -> u64 {
    604_800_000 // 7 days
}

fn default_rotation_msgs() -> u64 {
    100
}

impl Default for RoomEncryptionConfig {
    fn default() -> Self {
        Self {
            algorithm: "m.megolm.v1.aes-sha2".to_string(),
            rotation_period_ms: default_rotation_ms(),
            rotation_period_msgs: default_rotation_msgs(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PowerLevels {
    #[serde(default)]
    pub users: BTreeMap<String, i64>,
    #[serde(default)]
    pub users_default: i64,
    #[serde(default)]
    pub events: BTreeMap<String, i64>,
    #[serde(default)]
    pub events_default: i64,
    #[serde(default = "default_50")]
    pub state_default: i64,
    #[serde(default = "default_50")]
    pub ban: i64,
    #[serde(default = "default_50")]
    pub kick: i64,
    #[serde(default = "default_50")]
    pub redact: i64,
    #[serde(default)]
    pub invite: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notifications: Option<NotificationPowerLevels>,
}

fn default_50() -> i64 {
    50
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NotificationPowerLevels {
    #[serde(default = "default_50")]
    pub room: i64,
}

/// `m.relates_to` block for replies, edits, reactions, and threads.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RelatesTo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(
        default,
        rename = "m.in_reply_to",
        skip_serializing_if = "Option::is_none"
    )]
    pub in_reply_to: Option<InReplyTo>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_falling_back: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InReplyTo {
    pub event_id: String,
}

/// Intentional mentions (CS v1.7+ `m.mentions`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Mentions {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub user_ids: Vec<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub room: bool,
}

/// Encrypted media file descriptor (`EncryptedFile` v2, AES-256-CTR + SHA-256).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptedFile {
    pub url: String,
    pub key: JsonWebKey,
    pub iv: String,
    pub hashes: BTreeMap<String, String>,
    pub v: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonWebKey {
    pub kty: String,
    pub key_ops: Vec<String>,
    pub alg: String,
    pub k: String,
    pub ext: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MediaInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mimetype: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<u64>,
    #[serde(
        default,
        rename = "xyz.amorgan.blurhash",
        skip_serializing_if = "Option::is_none"
    )]
    pub blurhash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thumbnail_file: Option<EncryptedFile>,
}

/// MSC1767 / MSC3245 voice message audio metadata.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VoiceAudioMetadata {
    pub duration: u64,
    #[serde(default)]
    pub waveform: Vec<u16>,
}

/// MSC3381 Poll start (`org.matrix.msc3381.poll.start` / `m.poll.start`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PollStartContent {
    pub kind: PollKind,
    pub max_selections: u32,
    pub question: ExtensibleText,
    pub answers: Vec<PollAnswer>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PollKind {
    #[serde(rename = "m.disclosed")]
    Disclosed,
    #[serde(rename = "m.undisclosed")]
    Undisclosed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PollAnswer {
    pub id: String,
    #[serde(rename = "m.text", alias = "text", alias = "org.matrix.msc1767.text")]
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensibleText {
    #[serde(rename = "m.text")]
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpaceChildInfo {
    pub room_id: String,
    #[serde(default)]
    pub via: Vec<String>,
    #[serde(default)]
    pub order: Option<String>,
    #[serde(default)]
    pub suggested: bool,
    #[serde(default)]
    pub room_type: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub num_joined_members: u64,
    #[serde(default)]
    pub children_state: Vec<MatrixEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PresenceState {
    Online,
    Unavailable,
    Offline,
}

/// User profile (`GET /_matrix/client/v3/profile/{userId}`).
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UserProfile {
    #[serde(default)]
    pub displayname: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Device keys uploaded to `/_matrix/client/v3/keys/upload`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeviceKeys {
    pub user_id: String,
    pub device_id: String,
    pub algorithms: Vec<String>,
    pub keys: BTreeMap<String, String>,
    #[serde(default)]
    pub signatures: BTreeMap<String, BTreeMap<String, String>>,
}

/// Cross-signing key (`m.cross_signing.*`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossSigningKey {
    pub user_id: String,
    pub usage: Vec<String>,
    pub keys: BTreeMap<String, String>,
    #[serde(default)]
    pub signatures: BTreeMap<String, BTreeMap<String, String>>,
}

/// Push rule (CS v1.1+ `m.push_rules`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PushRule {
    pub rule_id: String,
    pub default: bool,
    pub enabled: bool,
    #[serde(default)]
    pub actions: Vec<Value>,
    #[serde(default)]
    pub conditions: Vec<Value>,
    #[serde(default)]
    pub pattern: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PushRuleset {
    #[serde(default, rename = "override")]
    pub override_rules: Vec<PushRule>,
    #[serde(default)]
    pub content: Vec<PushRule>,
    #[serde(default)]
    pub room: Vec<PushRule>,
    #[serde(default)]
    pub sender: Vec<PushRule>,
    #[serde(default)]
    pub underride: Vec<PushRule>,
}
