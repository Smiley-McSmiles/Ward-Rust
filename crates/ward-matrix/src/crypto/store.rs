//! Storage trait (`CryptoStore`) for Matrix E2EE state, plus an in-memory
//! implementation for unit tests and ephemeral sessions.

use crate::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::RwLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustLevel {
    Verified,
    CrossSigned,
    Unverified,
    Blacklisted,
    IdentityChanged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredDevice {
    pub user_id: String,
    pub device_id: String,
    pub display_name: String,
    pub curve25519_key: String,
    pub ed25519_key: String,
    pub trust: TrustLevel,
    pub algorithms: Vec<String>,
    pub signatures_json: String,
    pub deleted: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredOlmSession {
    pub sender_key: String,
    pub session_id: String,
    pub pickle: String,
    pub created_at: i64,
    pub last_used: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredInboundMegolm {
    pub room_id: String,
    pub sender_key: String,
    pub session_id: String,
    pub pickle: String,
    pub forwarding_chain: Vec<String>,
    pub backed_up: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredOutboundMegolm {
    pub room_id: String,
    pub session_id: String,
    pub pickle: String,
    pub created_at: i64,
    pub message_count: u64,
    pub shared_devices: BTreeMap<String, Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredRoomEncryption {
    pub encrypted: bool,
    pub algorithm: String,
    pub rotation_ms: u64,
    pub rotation_msgs: u64,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredCrossSigning {
    pub master_public: Option<String>,
    pub master_private_b64: Option<String>,
    pub self_signing_public: Option<String>,
    pub self_signing_private_b64: Option<String>,
    pub user_signing_public: Option<String>,
    pub user_signing_private_b64: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct StoredBackupInfo {
    pub version: String,
    pub decryption_key_b64: String,
    pub ssss_default_key_id: String,
}

/// Persistence interface for Matrix E2EE keys and sessions.
/// Implemented by `ward-storage` (SQLite) and `InMemoryCryptoStore`.
pub trait CryptoStore: Send + Sync {
    fn load_olm_account(&self) -> Result<Option<String>>;
    fn save_olm_account(&self, pickle: &str) -> Result<()>;

    fn get_olm_sessions(&self, sender_key: &str) -> Result<Vec<StoredOlmSession>>;
    fn save_olm_session(&self, session: &StoredOlmSession) -> Result<()>;

    fn get_inbound_megolm(
        &self,
        room_id: &str,
        sender_key: &str,
        session_id: &str,
    ) -> Result<Option<StoredInboundMegolm>>;
    fn save_inbound_megolm(&self, session: &StoredInboundMegolm) -> Result<()>;
    fn list_unbacked_up_megolm(&self) -> Result<Vec<StoredInboundMegolm>>;
    fn mark_megolm_backed_up(
        &self,
        room_id: &str,
        sender_key: &str,
        session_id: &str,
    ) -> Result<()>;

    fn get_outbound_megolm(&self, room_id: &str) -> Result<Option<StoredOutboundMegolm>>;
    fn save_outbound_megolm(&self, session: &StoredOutboundMegolm) -> Result<()>;
    fn delete_outbound_megolm(&self, room_id: &str) -> Result<()>;

    fn get_device(&self, user_id: &str, device_id: &str) -> Result<Option<StoredDevice>>;
    fn list_user_devices(&self, user_id: &str) -> Result<Vec<StoredDevice>>;
    fn save_device(&self, device: &StoredDevice) -> Result<()>;
    fn mark_user_devices_deleted(&self, user_id: &str) -> Result<()>;

    fn get_room_encryption(&self, room_id: &str) -> Result<StoredRoomEncryption>;
    fn set_room_encryption(&self, room_id: &str, cfg: &StoredRoomEncryption) -> Result<()>;

    fn load_cross_signing(&self) -> Result<StoredCrossSigning>;
    fn save_cross_signing(&self, cs: &StoredCrossSigning) -> Result<()>;

    fn load_backup_info(&self) -> Result<StoredBackupInfo>;
    fn save_backup_info(&self, info: &StoredBackupInfo) -> Result<()>;
}

#[derive(Default)]
struct MemState {
    olm_account: Option<String>,
    olm_sessions: BTreeMap<(String, String), StoredOlmSession>,
    inbound_megolm: BTreeMap<(String, String, String), StoredInboundMegolm>,
    outbound_megolm: BTreeMap<String, StoredOutboundMegolm>,
    devices: BTreeMap<(String, String), StoredDevice>,
    room_encryption: BTreeMap<String, StoredRoomEncryption>,
    cross_signing: StoredCrossSigning,
    backup_info: StoredBackupInfo,
}

/// Thread-safe in-memory `CryptoStore` for tests and ephemeral clients.
#[derive(Default)]
pub struct InMemoryCryptoStore {
    inner: RwLock<MemState>,
}

impl InMemoryCryptoStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl CryptoStore for InMemoryCryptoStore {
    fn load_olm_account(&self) -> Result<Option<String>> {
        Ok(self.inner.read().unwrap().olm_account.clone())
    }

    fn save_olm_account(&self, pickle: &str) -> Result<()> {
        self.inner.write().unwrap().olm_account = Some(pickle.to_string());
        Ok(())
    }

    fn get_olm_sessions(&self, sender_key: &str) -> Result<Vec<StoredOlmSession>> {
        let guard = self.inner.read().unwrap();
        let mut list: Vec<_> = guard
            .olm_sessions
            .iter()
            .filter(|((sk, _), _)| sk == sender_key)
            .map(|(_, v)| v.clone())
            .collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.last_used));
        Ok(list)
    }

    fn save_olm_session(&self, session: &StoredOlmSession) -> Result<()> {
        self.inner.write().unwrap().olm_sessions.insert(
            (session.sender_key.clone(), session.session_id.clone()),
            session.clone(),
        );
        Ok(())
    }

    fn get_inbound_megolm(
        &self,
        room_id: &str,
        sender_key: &str,
        session_id: &str,
    ) -> Result<Option<StoredInboundMegolm>> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .inbound_megolm
            .get(&(
                room_id.to_string(),
                sender_key.to_string(),
                session_id.to_string(),
            ))
            .cloned())
    }

    fn save_inbound_megolm(&self, session: &StoredInboundMegolm) -> Result<()> {
        self.inner.write().unwrap().inbound_megolm.insert(
            (
                session.room_id.clone(),
                session.sender_key.clone(),
                session.session_id.clone(),
            ),
            session.clone(),
        );
        Ok(())
    }

    fn list_unbacked_up_megolm(&self) -> Result<Vec<StoredInboundMegolm>> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .inbound_megolm
            .values()
            .filter(|s| !s.backed_up)
            .cloned()
            .collect())
    }

    fn mark_megolm_backed_up(
        &self,
        room_id: &str,
        sender_key: &str,
        session_id: &str,
    ) -> Result<()> {
        if let Some(s) = self.inner.write().unwrap().inbound_megolm.get_mut(&(
            room_id.to_string(),
            sender_key.to_string(),
            session_id.to_string(),
        )) {
            s.backed_up = true;
        }
        Ok(())
    }

    fn get_outbound_megolm(&self, room_id: &str) -> Result<Option<StoredOutboundMegolm>> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .outbound_megolm
            .get(room_id)
            .cloned())
    }

    fn save_outbound_megolm(&self, session: &StoredOutboundMegolm) -> Result<()> {
        self.inner
            .write()
            .unwrap()
            .outbound_megolm
            .insert(session.room_id.clone(), session.clone());
        Ok(())
    }

    fn delete_outbound_megolm(&self, room_id: &str) -> Result<()> {
        self.inner.write().unwrap().outbound_megolm.remove(room_id);
        Ok(())
    }

    fn get_device(&self, user_id: &str, device_id: &str) -> Result<Option<StoredDevice>> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .devices
            .get(&(user_id.to_string(), device_id.to_string()))
            .cloned())
    }

    fn list_user_devices(&self, user_id: &str) -> Result<Vec<StoredDevice>> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .devices
            .iter()
            .filter(|((uid, _), d)| uid == user_id && !d.deleted)
            .map(|(_, d)| d.clone())
            .collect())
    }

    fn save_device(&self, device: &StoredDevice) -> Result<()> {
        self.inner.write().unwrap().devices.insert(
            (device.user_id.clone(), device.device_id.clone()),
            device.clone(),
        );
        Ok(())
    }

    fn mark_user_devices_deleted(&self, user_id: &str) -> Result<()> {
        let mut guard = self.inner.write().unwrap();
        for ((uid, _), dev) in guard.devices.iter_mut() {
            if uid == user_id {
                dev.deleted = true;
            }
        }
        Ok(())
    }

    fn get_room_encryption(&self, room_id: &str) -> Result<StoredRoomEncryption> {
        Ok(self
            .inner
            .read()
            .unwrap()
            .room_encryption
            .get(room_id)
            .cloned()
            .unwrap_or_default())
    }

    fn set_room_encryption(&self, room_id: &str, cfg: &StoredRoomEncryption) -> Result<()> {
        // Matrix spec invariant: encryption on a room is permanent and irreversible.
        let mut guard = self.inner.write().unwrap();
        if let Some(existing) = guard.room_encryption.get(room_id)
            && existing.encrypted
            && !cfg.encrypted
        {
            return Err(crate::MatrixError::EncryptedRoomFailClosed(format!(
                "cannot disable encryption on room {room_id}"
            )));
        }
        guard
            .room_encryption
            .insert(room_id.to_string(), cfg.clone());
        Ok(())
    }

    fn load_cross_signing(&self) -> Result<StoredCrossSigning> {
        Ok(self.inner.read().unwrap().cross_signing.clone())
    }

    fn save_cross_signing(&self, cs: &StoredCrossSigning) -> Result<()> {
        self.inner.write().unwrap().cross_signing = cs.clone();
        Ok(())
    }

    fn load_backup_info(&self) -> Result<StoredBackupInfo> {
        Ok(self.inner.read().unwrap().backup_info.clone())
    }

    fn save_backup_info(&self, info: &StoredBackupInfo) -> Result<()> {
        self.inner.write().unwrap().backup_info = info.clone();
        Ok(())
    }
}
