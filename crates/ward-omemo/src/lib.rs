//! Pure-Rust OMEMO 2 (XEP-0384), Legacy OMEMO (0.3), X3DH, Double Ratchet,
//! XEdDSA, and Stanza Content Encryption (XEP-0420) for Ward.

pub mod crypto;
pub mod ratchet;
pub mod sce;
pub mod session;
pub mod stanzas;
pub mod store;
pub mod trust;

pub use sce::SceEnvelope;
pub use session::{DeviceInfo, OmemoDiagnostics, OmemoManager};
pub use stanzas::DeviceListEntry;
pub use store::{MemoryStore, OmemoStore};
pub use trust::TrustEntry;

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const NS_OMEMO2: &str = "urn:xmpp:omemo:2";
pub const NS_OMEMO2_DEVICES: &str = "urn:xmpp:omemo:2:devices";
pub const NS_OMEMO2_BUNDLES: &str = "urn:xmpp:omemo:2:bundles";
pub const NS_OMEMO_LEGACY: &str = "eu.siacs.conversations.axolotl";
pub const NS_OMEMO_LEGACY_DEVICES: &str = "eu.siacs.conversations.axolotl.devicelist";
pub const NS_OMEMO_LEGACY_BUNDLES: &str = "eu.siacs.conversations.axolotl.bundles";
pub const NS_SCE: &str = "urn:xmpp:sce:1";

#[derive(Debug, Error)]
pub enum OmemoError {
    #[error("cryptographic failure: {0}")]
    Crypto(String),
    #[error("invalid key material: {0}")]
    InvalidKey(String),
    #[error("missing session for {jid}:{device_id}")]
    NoSession { jid: String, device_id: u32 },
    #[error("not encrypted for this device")]
    NotForThisDevice,
    #[error("duplicate or replayed message")]
    DuplicateMessage,
    #[error("untrusted device {jid}:{device_id}")]
    UntrustedDevice { jid: String, device_id: u32 },
    #[error("SCE envelope error: {0}")]
    Sce(String),
    #[error("storage error: {0}")]
    Storage(String),
}

pub type Result<T> = std::result::Result<T, OmemoError>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum OmemoVersion {
    Omemo2,
    Legacy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TrustLevel {
    Verified,
    Trusted,
    Blind,
    Undecided,
    Distrusted,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreKeyBundle {
    pub version: OmemoVersion,
    pub device_id: u32,
    pub identity_key: Vec<u8>,
    pub signed_prekey_id: u32,
    pub signed_prekey: Vec<u8>,
    pub signed_prekey_sig: Vec<u8>,
    pub prekeys: Vec<(u32, Vec<u8>)>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptedKeyElement {
    pub rid: u32,
    pub prekey: bool,
    pub payload: Vec<u8>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EncryptedEnvelope {
    pub version: OmemoVersion,
    pub sender_device_id: u32,
    pub keys: Vec<(String, Vec<EncryptedKeyElement>)>,
    pub iv: Option<Vec<u8>>,
    pub payload: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecryptedMessage {
    pub version: OmemoVersion,
    pub sender_jid: String,
    pub sender_device_id: u32,
    pub identity_fingerprint: String,
    pub trust: TrustLevel,
    /// Raw UTF-8 body (Legacy OMEMO) or SCE `<envelope/>` XML (OMEMO 2).
    pub plaintext: Vec<u8>,
}
