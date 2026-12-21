//! Matrix account session: SQLite-backed crypto store bridge, sync/event pump,
//! fail-closed E2EE messaging, rooms/Spaces, media, and VoIP v1 / MatrixRTC hooks.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, RwLock, Weak};

use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{Mutex, Notify};
use tokio::task::JoinHandle;
use ward_matrix::admin::{
    AdminCapabilities, AdminRoomCommandResult, CreateRegistrationTokenRequest, DeleteRoomRequest,
    FederationDestinationsResponse, PurgeMediaCacheResponse, RegistrationToken,
    RegistrationTokensResponse, SynapseRoomsResponse, SynapseUsersResponse,
    UpsertSynapseUserRequest, WhoisResponse,
};
use ward_matrix::auth::{DeviceInfo, UiaaSession};
use ward_matrix::crypto::store::{
    CryptoStore, StoredBackupInfo, StoredCrossSigning, StoredDevice, StoredInboundMegolm,
    StoredOlmSession, StoredOutboundMegolm, StoredRoomEncryption, TrustLevel,
};
use ward_matrix::crypto::{MatrixCryptoMachine, SasEventUpdate, SasSessionManager};
use ward_matrix::sync::{SyncEngine, SyncFilter, SyncUpdate};
use ward_matrix::types::{MatrixEvent, PresenceState, SpaceChildInfo};
use ward_matrix::{MatrixClient, MatrixConfig, MatrixError};
use ward_storage::models::{
    MatrixAccountDataRow, MatrixCryptoAccountRow, MatrixDeviceRow, MatrixMegolmInboundRow,
    MatrixMegolmOutboundRow, MatrixOlmSessionRow, MatrixPollVoteRow, MatrixReadReceiptRow,
    MatrixRoomRow, MatrixSpaceChildRow, MatrixUtdEventRow, MatrixWidgetRow, NewAttachment,
    NewMessage,
};
use ward_storage::{DbHandle, SecretMode};

use crate::core::Core;
use crate::models::{
    AccountState, ChatRuntime, CoreError, CoreEvent, MucOccupant, Result, message_status,
};
use crate::mxc_cache::MxcAvatarCache;

impl Core {
    /// Return an `MxcAvatarCache` rooted at `self.paths.cache_dir`.
    pub fn mxc_cache(&self) -> MxcAvatarCache {
        MxcAvatarCache::new(self.paths.cache_dir.clone())
    }
}

/// Summary of Matrix E2EE state for diagnostics & trust UI.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MatrixDiagnostics {
    pub account_id: i64,
    pub user_id: String,
    pub homeserver_url: String,
    pub device_id: String,
    pub has_crypto_account: bool,
    pub cross_signing_ready: bool,
    pub backup_version: String,
    pub olm_sessions: usize,
    pub megolm_inbound: usize,
    pub megolm_outbound: usize,
    pub sync_token: String,
    pub sliding_sync_pos: String,
}

/// SQLite-backed Matrix crypto persistence adapter over `ward_storage::DbHandle`.
#[derive(Clone)]
pub struct SqliteMatrixCryptoStore {
    pub account_id: i64,
    pub db: DbHandle,
}

impl SqliteMatrixCryptoStore {
    pub fn new(account_id: i64, db: DbHandle) -> Self {
        Self { account_id, db }
    }

    pub async fn load_crypto_account(&self) -> Result<Option<MatrixCryptoAccountRow>> {
        let aid = self.account_id;
        Ok(self.db.run(move |db| db.get_matrix_crypto_account(aid)).await?)
    }

    pub async fn save_crypto_account(&self, row: MatrixCryptoAccountRow) -> Result<()> {
        Ok(self
            .db
            .run(move |db| db.upsert_matrix_crypto_account(&row))
            .await?)
    }

    pub async fn upsert_device(&self, row: MatrixDeviceRow) -> Result<()> {
        Ok(self.db.run(move |db| db.upsert_matrix_device(&row)).await?)
    }

    pub async fn list_devices(&self, user_id: String) -> Result<Vec<MatrixDeviceRow>> {
        let aid = self.account_id;
        Ok(self
            .db
            .run(move |db| db.list_matrix_devices(aid, &user_id))
            .await?)
    }

    pub async fn upsert_olm_session(&self, row: MatrixOlmSessionRow) -> Result<()> {
        Ok(self
            .db
            .run(move |db| db.upsert_matrix_olm_session(&row))
            .await?)
    }

    pub async fn list_olm_sessions(&self, sender_key: String) -> Result<Vec<MatrixOlmSessionRow>> {
        let aid = self.account_id;
        Ok(self
            .db
            .run(move |db| db.list_matrix_olm_sessions(aid, &sender_key))
            .await?)
    }

    pub async fn upsert_megolm_inbound(&self, row: MatrixMegolmInboundRow) -> Result<()> {
        Ok(self
            .db
            .run(move |db| db.upsert_matrix_megolm_inbound(&row))
            .await?)
    }

    pub async fn get_megolm_inbound(
        &self,
        room_id: String,
        sender_key: String,
        session_id: String,
    ) -> Result<Option<MatrixMegolmInboundRow>> {
        let aid = self.account_id;
        Ok(self
            .db
            .run(move |db| db.get_matrix_megolm_inbound(aid, &room_id, &sender_key, &session_id))
            .await?)
    }

    pub async fn upsert_megolm_outbound(&self, row: MatrixMegolmOutboundRow) -> Result<()> {
        Ok(self
            .db
            .run(move |db| db.upsert_matrix_megolm_outbound(&row))
            .await?)
    }

    pub async fn get_megolm_outbound(
        &self,
        room_id: String,
    ) -> Result<Option<MatrixMegolmOutboundRow>> {
        let aid = self.account_id;
        Ok(self
            .db
            .run(move |db| db.get_matrix_megolm_outbound(aid, &room_id))
            .await?)
    }

    pub async fn invalidate_megolm_outbound(&self, room_id: String) -> Result<()> {
        let aid = self.account_id;
        Ok(self
            .db
            .run(move |db| db.delete_matrix_megolm_outbound(aid, &room_id))
            .await?)
    }

    pub async fn upsert_account_data(&self, row: MatrixAccountDataRow) -> Result<()> {
        Ok(self
            .db
            .run(move |db| db.upsert_matrix_account_data(&row))
            .await?)
    }
}

fn trust_to_str(t: TrustLevel) -> &'static str {
    match t {
        TrustLevel::Verified => "verified",
        TrustLevel::CrossSigned => "cross_signed",
        TrustLevel::Unverified => "unverified",
        TrustLevel::Blacklisted => "blacklisted",
        TrustLevel::IdentityChanged => "identity_changed",
    }
}

fn trust_from_str(s: &str) -> TrustLevel {
    match s {
        "verified" => TrustLevel::Verified,
        "cross_signed" => TrustLevel::CrossSigned,
        "blacklisted" => TrustLevel::Blacklisted,
        "identity_changed" => TrustLevel::IdentityChanged,
        _ => TrustLevel::Unverified,
    }
}

fn map_db_err(e: ward_storage::StorageError) -> MatrixError {
    MatrixError::Storage(e.to_string())
}

impl CryptoStore for SqliteMatrixCryptoStore {
    fn load_olm_account(&self) -> ward_matrix::Result<Option<String>> {
        self.db
            .with_db(|db| {
                Ok(db
                    .get_matrix_crypto_account(self.account_id)?
                    .map(|r| r.olm_account_pickle)
                    .filter(|p| !p.is_empty()))
            })
            .map_err(map_db_err)
    }

    fn save_olm_account(&self, pickle: &str) -> ward_matrix::Result<()> {
        self.db
            .with_db(|db| {
                let mut row = db
                    .get_matrix_crypto_account(self.account_id)?
                    .unwrap_or_else(|| MatrixCryptoAccountRow {
                        account_id: self.account_id,
                        device_id: db
                            .get_account(self.account_id)
                            .ok()
                            .flatten()
                            .map(|a| a.matrix_device_id)
                            .unwrap_or_default(),
                        olm_account_pickle: String::new(),
                        cross_signing_json: "{}".to_string(),
                        backup_version: String::new(),
                        backup_key_b64: String::new(),
                        ssss_default_key_id: String::new(),
                    });
                row.olm_account_pickle = pickle.to_string();
                db.upsert_matrix_crypto_account(&row)
            })
            .map_err(map_db_err)
    }

    fn get_olm_sessions(&self, sender_key: &str) -> ward_matrix::Result<Vec<StoredOlmSession>> {
        self.db
            .with_db(|db| {
                let rows = db.list_matrix_olm_sessions(self.account_id, sender_key)?;
                Ok(rows
                    .into_iter()
                    .map(|r| StoredOlmSession {
                        sender_key: r.sender_key,
                        session_id: r.session_id,
                        pickle: r.pickle,
                        created_at: r.created_at,
                        last_used: r.last_used,
                    })
                    .collect())
            })
            .map_err(map_db_err)
    }

    fn save_olm_session(&self, session: &StoredOlmSession) -> ward_matrix::Result<()> {
        self.db
            .with_db(|db| {
                db.upsert_matrix_olm_session(&MatrixOlmSessionRow {
                    account_id: self.account_id,
                    sender_key: session.sender_key.clone(),
                    session_id: session.session_id.clone(),
                    pickle: session.pickle.clone(),
                    created_at: session.created_at,
                    last_used: session.last_used,
                })
            })
            .map_err(map_db_err)
    }

    fn get_inbound_megolm(
        &self,
        room_id: &str,
        sender_key: &str,
        session_id: &str,
    ) -> ward_matrix::Result<Option<StoredInboundMegolm>> {
        self.db
            .with_db(|db| {
                Ok(db
                    .get_matrix_megolm_inbound(self.account_id, room_id, sender_key, session_id)?
                    .map(|r| StoredInboundMegolm {
                        room_id: r.room_id,
                        sender_key: r.sender_key,
                        session_id: r.session_id,
                        pickle: r.pickle,
                        forwarding_chain: serde_json::from_str(&r.forwarding_chain_json)
                            .unwrap_or_default(),
                        backed_up: r.backed_up,
                    }))
            })
            .map_err(map_db_err)
    }

    fn save_inbound_megolm(&self, session: &StoredInboundMegolm) -> ward_matrix::Result<()> {
        let chain_json = serde_json::to_string(&session.forwarding_chain)
            .map_err(|e| MatrixError::Serialization(e.to_string()))?;
        self.db
            .with_db(|db| {
                db.upsert_matrix_megolm_inbound(&MatrixMegolmInboundRow {
                    account_id: self.account_id,
                    room_id: session.room_id.clone(),
                    sender_key: session.sender_key.clone(),
                    session_id: session.session_id.clone(),
                    pickle: session.pickle.clone(),
                    forwarding_chain_json: chain_json,
                    backed_up: session.backed_up,
                })
            })
            .map_err(map_db_err)
    }

    fn list_unbacked_up_megolm(&self) -> ward_matrix::Result<Vec<StoredInboundMegolm>> {
        self.db
            .with_db(|db| {
                Ok(db
                    .list_unbacked_up_megolm_inbound(self.account_id)?
                    .into_iter()
                    .map(|r| StoredInboundMegolm {
                        room_id: r.room_id,
                        sender_key: r.sender_key,
                        session_id: r.session_id,
                        pickle: r.pickle,
                        forwarding_chain: serde_json::from_str(&r.forwarding_chain_json)
                            .unwrap_or_default(),
                        backed_up: r.backed_up,
                    })
                    .collect())
            })
            .map_err(map_db_err)
    }

    fn mark_megolm_backed_up(
        &self,
        room_id: &str,
        sender_key: &str,
        session_id: &str,
    ) -> ward_matrix::Result<()> {
        self.db
            .with_db(|db| {
                db.mark_megolm_inbound_backed_up(self.account_id, room_id, sender_key, session_id)
            })
            .map_err(map_db_err)
    }

    fn get_outbound_megolm(&self, room_id: &str) -> ward_matrix::Result<Option<StoredOutboundMegolm>> {
        self.db
            .with_db(|db| {
                Ok(db
                    .get_matrix_megolm_outbound(self.account_id, room_id)?
                    .map(|r| StoredOutboundMegolm {
                        room_id: r.room_id,
                        session_id: r.session_id,
                        pickle: r.pickle,
                        created_at: r.created_at,
                        message_count: r.message_count as u64,
                        shared_devices: serde_json::from_str(&r.shared_devices_json)
                            .unwrap_or_else(|_| BTreeMap::new()),
                    }))
            })
            .map_err(map_db_err)
    }

    fn save_outbound_megolm(&self, session: &StoredOutboundMegolm) -> ward_matrix::Result<()> {
        let shared_json = serde_json::to_string(&session.shared_devices)
            .map_err(|e| MatrixError::Serialization(e.to_string()))?;
        self.db
            .with_db(|db| {
                db.upsert_matrix_megolm_outbound(&MatrixMegolmOutboundRow {
                    account_id: self.account_id,
                    room_id: session.room_id.clone(),
                    session_id: session.session_id.clone(),
                    pickle: session.pickle.clone(),
                    created_at: session.created_at,
                    message_count: session.message_count as i64,
                    shared_devices_json: shared_json,
                })
            })
            .map_err(map_db_err)
    }

    fn delete_outbound_megolm(&self, room_id: &str) -> ward_matrix::Result<()> {
        self.db
            .with_db(|db| db.delete_matrix_megolm_outbound(self.account_id, room_id))
            .map_err(map_db_err)
    }

    fn get_device(&self, user_id: &str, device_id: &str) -> ward_matrix::Result<Option<StoredDevice>> {
        self.db
            .with_db(|db| {
                Ok(db
                    .get_matrix_device(self.account_id, user_id, device_id)?
                    .map(|r| StoredDevice {
                        user_id: r.user_id,
                        device_id: r.device_id,
                        display_name: r.display_name,
                        curve25519_key: r.curve25519_key,
                        ed25519_key: r.ed25519_key,
                        trust: trust_from_str(&r.trust),
                        algorithms: serde_json::from_str(&r.algorithms_json).unwrap_or_default(),
                        signatures_json: r.signatures_json,
                        deleted: r.deleted,
                    }))
            })
            .map_err(map_db_err)
    }

    fn list_user_devices(&self, user_id: &str) -> ward_matrix::Result<Vec<StoredDevice>> {
        self.db
            .with_db(|db| {
                Ok(db
                    .list_matrix_devices(self.account_id, user_id)?
                    .into_iter()
                    .map(|r| StoredDevice {
                        user_id: r.user_id,
                        device_id: r.device_id,
                        display_name: r.display_name,
                        curve25519_key: r.curve25519_key,
                        ed25519_key: r.ed25519_key,
                        trust: trust_from_str(&r.trust),
                        algorithms: serde_json::from_str(&r.algorithms_json).unwrap_or_default(),
                        signatures_json: r.signatures_json,
                        deleted: r.deleted,
                    })
                    .collect())
            })
            .map_err(map_db_err)
    }

    fn save_device(&self, device: &StoredDevice) -> ward_matrix::Result<()> {
        let algos_json = serde_json::to_string(&device.algorithms)
            .map_err(|e| MatrixError::Serialization(e.to_string()))?;
        self.db
            .with_db(|db| {
                db.upsert_matrix_device(&MatrixDeviceRow {
                    account_id: self.account_id,
                    user_id: device.user_id.clone(),
                    device_id: device.device_id.clone(),
                    display_name: device.display_name.clone(),
                    curve25519_key: device.curve25519_key.clone(),
                    ed25519_key: device.ed25519_key.clone(),
                    trust: trust_to_str(device.trust).to_string(),
                    algorithms_json: algos_json,
                    signatures_json: device.signatures_json.clone(),
                    deleted: device.deleted,
                })
            })
            .map_err(map_db_err)
    }

    fn mark_user_devices_deleted(&self, user_id: &str) -> ward_matrix::Result<()> {
        self.db
            .with_db(|db| {
                for dev in db.list_matrix_devices(self.account_id, user_id)? {
                    db.mark_matrix_device_deleted(self.account_id, user_id, &dev.device_id)?;
                }
                Ok(())
            })
            .map_err(map_db_err)
    }

    fn get_room_encryption(&self, room_id: &str) -> ward_matrix::Result<StoredRoomEncryption> {
        self.db
            .with_db(|db| {
                Ok(db
                    .get_matrix_room(self.account_id, room_id)?
                    .map(|r| StoredRoomEncryption {
                        encrypted: r.encrypted,
                        algorithm: r.encryption_algo,
                        rotation_ms: r.rotation_ms.max(0) as u64,
                        rotation_msgs: r.rotation_msgs.max(0) as u64,
                    })
                    .unwrap_or_default())
            })
            .map_err(map_db_err)
    }

    fn set_room_encryption(
        &self,
        room_id: &str,
        cfg: &StoredRoomEncryption,
    ) -> ward_matrix::Result<()> {
        self.db
            .with_db(|db| {
                let mut row = db
                    .get_matrix_room(self.account_id, room_id)?
                    .unwrap_or_else(|| MatrixRoomRow {
                        account_id: self.account_id,
                        room_id: room_id.to_string(),
                        canonical_alias: String::new(),
                        room_version: String::new(),
                        room_type: String::new(),
                        is_direct: false,
                        prev_batch: String::new(),
                        encrypted: cfg.encrypted,
                        encryption_algo: cfg.algorithm.clone(),
                        rotation_ms: cfg.rotation_ms as i64,
                        rotation_msgs: cfg.rotation_msgs as i64,
                        join_rule: "invite".to_string(),
                        history_visibility: "shared".to_string(),
                        power_levels_json: "{}".to_string(),
                        tombstone_room_id: String::new(),
                        ..Default::default()
                    });
                // Fail-closed: never downgrade an already encrypted room
                row.encrypted = row.encrypted || cfg.encrypted;
                if !cfg.algorithm.is_empty() {
                    row.encryption_algo = cfg.algorithm.clone();
                }
                if cfg.rotation_ms > 0 {
                    row.rotation_ms = cfg.rotation_ms as i64;
                }
                if cfg.rotation_msgs > 0 {
                    row.rotation_msgs = cfg.rotation_msgs as i64;
                }
                db.upsert_matrix_room(&row)
            })
            .map_err(map_db_err)
    }

    fn load_cross_signing(&self) -> ward_matrix::Result<StoredCrossSigning> {
        self.db
            .with_db(|db| {
                Ok(db
                    .get_matrix_crypto_account(self.account_id)?
                    .and_then(|r| serde_json::from_str(&r.cross_signing_json).ok())
                    .unwrap_or_default())
            })
            .map_err(map_db_err)
    }

    fn save_cross_signing(&self, cs: &StoredCrossSigning) -> ward_matrix::Result<()> {
        let cs_json =
            serde_json::to_string(cs).map_err(|e| MatrixError::Serialization(e.to_string()))?;
        self.db
            .with_db(|db| {
                let mut row = db
                    .get_matrix_crypto_account(self.account_id)?
                    .unwrap_or_else(|| MatrixCryptoAccountRow {
                        account_id: self.account_id,
                        device_id: String::new(),
                        olm_account_pickle: String::new(),
                        cross_signing_json: "{}".to_string(),
                        backup_version: String::new(),
                        backup_key_b64: String::new(),
                        ssss_default_key_id: String::new(),
                    });
                row.cross_signing_json = cs_json;
                db.upsert_matrix_crypto_account(&row)
            })
            .map_err(map_db_err)
    }

    fn load_backup_info(&self) -> ward_matrix::Result<StoredBackupInfo> {
        self.db
            .with_db(|db| {
                Ok(db
                    .get_matrix_crypto_account(self.account_id)?
                    .map(|r| StoredBackupInfo {
                        version: r.backup_version,
                        decryption_key_b64: r.backup_key_b64,
                        ssss_default_key_id: r.ssss_default_key_id,
                    })
                    .unwrap_or_default())
            })
            .map_err(map_db_err)
    }

    fn save_backup_info(&self, info: &StoredBackupInfo) -> ward_matrix::Result<()> {
        self.db
            .with_db(|db| {
                let mut row = db
                    .get_matrix_crypto_account(self.account_id)?
                    .unwrap_or_else(|| MatrixCryptoAccountRow {
                        account_id: self.account_id,
                        device_id: String::new(),
                        olm_account_pickle: String::new(),
                        cross_signing_json: "{}".to_string(),
                        backup_version: String::new(),
                        backup_key_b64: String::new(),
                        ssss_default_key_id: String::new(),
                    });
                row.backup_version = info.version.clone();
                row.backup_key_b64 = info.decryption_key_b64.clone();
                row.ssss_default_key_id = info.ssss_default_key_id.clone();
                db.upsert_matrix_crypto_account(&row)
            })
            .map_err(map_db_err)
    }
}

/// Active Matrix account session managed by `SessionRegistry`.
pub struct MatrixSession {
    pub account_id: i64,
    core: Weak<Core>,
    state: RwLock<AccountState>,
    online: AtomicBool,
    stopped: AtomicBool,
    sync_wake: Arc<Notify>,
    client: RwLock<Option<Arc<MatrixClient>>>,
    crypto: RwLock<Option<Arc<Mutex<MatrixCryptoMachine>>>>,
    room_members: RwLock<HashMap<String, Vec<MucOccupant>>>,
    member_mxc_avatars: RwLock<HashMap<(String, String), String>>,
    user_mxc_avatars: RwLock<HashMap<String, String>>,
    user_avatar_paths: RwLock<HashMap<String, String>>,
    profile_fetched_users: std::sync::Mutex<HashSet<String>>,
    room_mxc_avatars: RwLock<HashMap<String, String>>,
    members_fully_loaded: RwLock<HashSet<String>>,
    fetching_members: std::sync::Mutex<HashSet<String>>,
    hydrating_rooms: std::sync::Mutex<HashSet<String>>,
    sync_task: RwLock<Option<JoinHandle<()>>>,
    mxc_cache: OnceLock<MxcAvatarCache>,
    key_request_times: std::sync::Mutex<HashMap<String, i64>>,
    sas_manager: SasSessionManager,
    pending_secret_requests: std::sync::Mutex<HashMap<String, String>>,
    unverified_login_alert: RwLock<Option<crate::MatrixUnverifiedDeviceAlert>>,
}

struct FetchingGuard<'a> {
    set: &'a std::sync::Mutex<HashSet<String>>,
    room_id: String,
}

impl Drop for FetchingGuard<'_> {
    fn drop(&mut self) {
        self.set.lock().unwrap().remove(&self.room_id);
    }
}

impl MatrixSession {
    pub fn new(core: Weak<Core>, account_id: i64) -> Self {
        Self {
            account_id,
            core,
            state: RwLock::new(AccountState::Offline),
            online: AtomicBool::new(false),
            stopped: AtomicBool::new(false),
            sync_wake: Arc::new(Notify::new()),
            client: RwLock::new(None),
            crypto: RwLock::new(None),
            room_members: RwLock::new(HashMap::new()),
            member_mxc_avatars: RwLock::new(HashMap::new()),
            user_mxc_avatars: RwLock::new(HashMap::new()),
            user_avatar_paths: RwLock::new(HashMap::new()),
            profile_fetched_users: std::sync::Mutex::new(HashSet::new()),
            room_mxc_avatars: RwLock::new(HashMap::new()),
            members_fully_loaded: RwLock::new(HashSet::new()),
            fetching_members: std::sync::Mutex::new(HashSet::new()),
            hydrating_rooms: std::sync::Mutex::new(HashSet::new()),
            sync_task: RwLock::new(None),
            mxc_cache: OnceLock::new(),
            key_request_times: std::sync::Mutex::new(HashMap::new()),
            sas_manager: SasSessionManager::new(),
            pending_secret_requests: std::sync::Mutex::new(HashMap::new()),
            unverified_login_alert: RwLock::new(None),
        }
    }

    /// Return the session's shared `MxcAvatarCache` (max 4 concurrent downloads).
    pub fn mxc_cache(&self) -> Option<MxcAvatarCache> {
        if let Some(c) = self.mxc_cache.get() {
            return Some(c.clone());
        }
        let core = self.core()?;
        let cache = MxcAvatarCache::new(core.paths.cache_dir.clone());
        let _ = self.mxc_cache.set(cache.clone());
        Some(cache)
    }

    pub fn cached_avatar_path(&self, mxc_url: &str, size: u32) -> Option<PathBuf> {
        self.mxc_cache()?.get_cached(mxc_url, size)
    }

    pub async fn fetch_avatar(&self, mxc_url: &str, size: u32) -> Result<PathBuf> {
        let client = self.require_client()?;
        let cache = self
            .mxc_cache()
            .ok_or_else(|| CoreError::Other("core dropped".into()))?;
        cache.get_or_fetch(&client.http, mxc_url, size).await
    }

    fn find_room_chat(&self, core: &Core, room_id: &str) -> Option<ChatRuntime> {
        core.chats.find_matrix_room(self.account_id, room_id)
    }

    fn resolve_mxc_cached(&self, mxc_url: &str, size: u32) -> String {
        if !mxc_url.starts_with("mxc://") {
            return String::new();
        }
        self.cached_avatar_path(mxc_url, size)
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default()
    }

    fn spawn_room_avatar_fetch(&self, chat_id: i64, mxc_url: &str) {
        if !mxc_url.starts_with("mxc://") {
            return;
        }
        let Some(core) = self.core() else { return };
        let Some(client) = self.client() else { return };
        let Some(cache) = self.mxc_cache() else { return };
        let mxc = mxc_url.to_string();
        let core_c = Arc::clone(&core);
        core.spawn(async move {
            if let Ok(path) = cache.get_or_fetch(&client.http, &mxc, 96).await {
                let path_str = path.to_string_lossy().to_string();
                core_c.chats.set_avatar(chat_id, &path_str);
                let need_persist = core_c
                    .chats
                    .get(chat_id)
                    .is_some_and(|c| {
                        c.row.options.get("_avatar_path").and_then(|v| v.as_str())
                            != Some(path_str.as_str())
                    });
                if need_persist {
                    let _ = core_c
                        .chats
                        .set_option(chat_id, "_avatar_path", json!(path_str))
                        .await;
                }
            }
        });
    }

    fn spawn_member_avatar_fetch(&self, chat_id: i64, room_id: &str, user_id: &str, mxc_url: &str) {
        if !mxc_url.starts_with("mxc://") {
            return;
        }
        let Some(core) = self.core() else { return };
        let Some(client) = self.client() else { return };
        let Some(cache) = self.mxc_cache() else { return };
        let mxc = mxc_url.to_string();
        let rid = room_id.to_string();
        let uid = user_id.to_string();
        let aid = self.account_id;
        let core_c = Arc::clone(&core);
        core.spawn(async move {
            if let Ok(path) = cache.get_or_fetch(&client.http, &mxc, 64).await {
                let path_str = path.to_string_lossy().to_string();
                if let Some(mx) = core_c.backends.get_matrix(aid) {
                    let path_changed = {
                        let mut paths = mx.user_avatar_paths.write().unwrap();
                        let prev = paths.insert(uid.clone(), path_str.clone());
                        prev.as_deref() != Some(path_str.as_str())
                    };
                    let mut updated = path_changed;
                    {
                        let mut guard = mx.room_members.write().unwrap();
                        for (room_key, list) in guard.iter_mut() {
                            for m in list.iter_mut().filter(|m| m.real_jid == uid) {
                                if (*room_key == rid || m.avatar.is_empty()) && m.avatar != path_str {
                                    m.avatar = path_str.clone();
                                    updated = true;
                                }
                            }
                        }
                    }
                    if chat_id > 0
                        && Some(uid.as_str()) != mx.own_user_id().as_deref()
                        && let Some(chat) = core_c.chats.get(chat_id)
                        && !chat.is_group()
                        && chat.avatar.is_empty()
                    {
                        core_c.chats.set_avatar(chat_id, &path_str);
                        let _ = core_c
                            .chats
                            .set_option(chat_id, "_avatar_path", json!(path_str.clone()))
                            .await;
                    }
                    if updated && chat_id > 0 {
                        core_c.emit(CoreEvent::OccupantsChanged { chat_id });
                    }
                }
            }
        });
    }

    /// Resolve a Matrix user's local avatar file path for UI rendering, kicking off
    /// an asynchronous MXC download (or one-time profile lookup for historical senders)
    /// when not yet cached on disk.
    pub fn member_avatar_for_ui(&self, chat_id: i64, room_id: &str, user_id: &str) -> String {
        let uid = user_id.trim();
        if uid.is_empty() {
            return String::new();
        }
        if !room_id.is_empty()
            && let Some(found) = self
                .room_members
                .read()
                .unwrap()
                .get(room_id)
                .and_then(|list| list.iter().find(|m| m.real_jid == uid))
                .filter(|m| !m.avatar.is_empty())
                .map(|m| m.avatar.clone())
        {
            return found;
        }
        if let Some(found) = self
            .user_avatar_paths
            .read()
            .unwrap()
            .get(uid)
            .filter(|p| !p.is_empty())
            .cloned()
        {
            return found;
        }

        let known_mxc = (!room_id.is_empty())
            .then(|| {
                self.member_mxc_avatars
                    .read()
                    .unwrap()
                    .get(&(room_id.to_string(), uid.to_string()))
                    .cloned()
            })
            .flatten()
            .or_else(|| self.user_mxc_avatars.read().unwrap().get(uid).cloned());

        if let Some(mxc) = known_mxc {
            if mxc.starts_with("mxc://") {
                let cached = self.resolve_mxc_cached(&mxc, 64);
                if !cached.is_empty() {
                    self.user_avatar_paths
                        .write()
                        .unwrap()
                        .insert(uid.to_string(), cached.clone());
                    if !room_id.is_empty()
                        && let Some(list) = self.room_members.write().unwrap().get_mut(room_id)
                        && let Some(m) = list.iter_mut().find(|m| m.real_jid == uid)
                    {
                        m.avatar = cached.clone();
                    }
                    return cached;
                }
                self.spawn_member_avatar_fetch(chat_id, room_id, uid, &mxc);
            }
            return String::new();
        }

        if self.online()
            && let Some(core) = self.core()
        {
            let aid = self.account_id;
            if !room_id.is_empty() && !self.has_full_members(room_id) {
                let rid = room_id.to_string();
                let core_c = Arc::clone(&core);
                core.spawn(async move {
                    if let Some(mx) = core_c.backends.get_matrix(aid) {
                        let _ = mx.fetch_room_members(&rid).await;
                    }
                });
            }
            if uid.starts_with('@')
                && self
                    .profile_fetched_users
                    .lock()
                    .unwrap()
                    .insert(uid.to_string())
                && let Some(client) = self.client()
                && let Some(cache) = self.mxc_cache()
            {
                let uid_s = uid.to_string();
                let rid_s = room_id.to_string();
                let core_c = Arc::clone(&core);
                core.spawn(async move {
                    let Ok(prof) = ward_matrix::rooms::get_profile(&client.http, &uid_s).await
                    else {
                        return;
                    };
                    let Some(mx) = core_c.backends.get_matrix(aid) else {
                        return;
                    };
                    if let Some(dn) = prof.displayname.filter(|s| !s.is_empty() && s != &uid_s)
                        && chat_id > 0
                    {
                        mx.backfill_sender_names(&core_c, chat_id, vec![(uid_s.clone(), dn)])
                            .await;
                    }
                    let mxc = prof.avatar_url.unwrap_or_default();
                    mx.user_mxc_avatars
                        .write()
                        .unwrap()
                        .insert(uid_s.clone(), mxc.clone());
                    if mxc.starts_with("mxc://")
                        && let Ok(path) = cache.get_or_fetch(&client.http, &mxc, 64).await
                    {
                        let path_str = path.to_string_lossy().to_string();
                        mx.user_avatar_paths
                            .write()
                            .unwrap()
                            .insert(uid_s.clone(), path_str.clone());
                        {
                            let mut guard = mx.room_members.write().unwrap();
                            for list in guard.values_mut() {
                                for m in list.iter_mut().filter(|m| m.real_jid == uid_s) {
                                    if m.avatar.is_empty() {
                                        m.avatar = path_str.clone();
                                    }
                                }
                            }
                        }
                        let _ = rid_s;
                        if chat_id > 0
                            && Some(uid_s.as_str()) != mx.own_user_id().as_deref()
                            && let Some(chat) = core_c.chats.get(chat_id)
                            && !chat.is_group()
                            && chat.avatar.is_empty()
                        {
                            core_c.chats.set_avatar(chat_id, &path_str);
                            let _ = core_c
                                .chats
                                .set_option(chat_id, "_avatar_path", json!(path_str))
                                .await;
                        }
                        if chat_id > 0 {
                            core_c.emit(CoreEvent::OccupantsChanged { chat_id });
                        }
                    }
                });
            }
        }
        String::new()
    }

    /// Download an `mxc://` avatar URL for this Matrix account and persist it onto `AccountRuntime`.
    pub async fn cache_and_set_own_avatar(&self, mxc_url: &str) -> Result<String> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        if !mxc_url.starts_with("mxc://") {
            return Ok(String::new());
        }
        let path = self.fetch_avatar(mxc_url, 96).await?;
        let path_str = path.to_string_lossy().to_string();
        if let Some(own_uid) = self.own_user_id() {
            self.user_mxc_avatars
                .write()
                .unwrap()
                .insert(own_uid.clone(), mxc_url.to_string());
            self.user_avatar_paths
                .write()
                .unwrap()
                .insert(own_uid, path_str.clone());
        }
        core.accounts.update_runtime(self.account_id, |a| {
            a.avatar = path_str.clone();
        });
        let _ = core
            .accounts
            .set_option(self.account_id, "_avatar_path", json!(path_str.clone()))
            .await;
        if let Some(acc) = core.accounts.get(self.account_id) {
            core.emit(CoreEvent::AccountUpdated(acc.row));
        }
        Ok(path_str)
    }

    /// Fetch the signed-in Matrix user's own global profile (`displayname` + `avatar_url`)
    /// so account avatars and outgoing Cozy message avatars render immediately.
    pub async fn refresh_own_profile(&self) {
        let Some(core) = self.core() else { return };
        let Some(client) = self.client() else { return };
        let Some(own_uid) = self.own_user_id().filter(|u| !u.is_empty()) else {
            return;
        };
        let Ok(prof) = ward_matrix::rooms::get_profile(&client.http, &own_uid).await else {
            return;
        };
        if let Some(dn) = prof.displayname.filter(|s| !s.trim().is_empty())
            && core
                .accounts
                .get(self.account_id)
                .is_some_and(|a| a.nickname.is_empty())
        {
            let _ = core
                .accounts
                .set_option(self.account_id, "nickname", json!(dn.trim()))
                .await;
        }
        if let Some(mxc) = prof.avatar_url.filter(|s| s.starts_with("mxc://")) {
            let _ = self.cache_and_set_own_avatar(&mxc).await;
        }
    }

    async fn backfill_sender_names(&self, core: &Core, chat_id: i64, updates: Vec<(String, String)>) {
        if updates.is_empty() {
            return;
        }
        let _ = core
            .db
            .run(move |db| {
                for (uid, displayname) in updates {
                    if !displayname.is_empty() && displayname != uid {
                        let _ = db.connection().execute(
                            "UPDATE messages SET sender = ?1 WHERE chat_id = ?2 AND sender_jid = ?3 AND (sender = '' OR sender = ?3)",
                            (&displayname, chat_id, &uid),
                        );
                    }
                }
                Ok(())
            })
            .await;
    }

    pub fn client(&self) -> Option<Arc<MatrixClient>> {
        self.client.read().unwrap().clone()
    }

    pub fn require_client(&self) -> Result<Arc<MatrixClient>> {
        if !self.online() {
            return Err(CoreError::NotConnected(format!(
                "Matrix account {} is offline",
                self.account_id
            )));
        }
        self.client().ok_or_else(|| {
            CoreError::NotConnected(format!("Matrix account {} has no active client", self.account_id))
        })
    }

    pub fn own_user_id(&self) -> Option<String> {
        self.core()
            .and_then(|c| c.accounts.get(self.account_id))
            .map(|a| a.row.jid)
    }

    fn require_own_user_id(&self) -> Result<String> {
        self.own_user_id()
            .filter(|u| !u.is_empty())
            .ok_or_else(|| CoreError::AccountNotFound(self.account_id))
    }

    pub fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub fn online(&self) -> bool {
        self.online.load(Ordering::SeqCst)
    }

    pub fn state(&self) -> AccountState {
        *self.state.read().unwrap()
    }

    fn set_state(&self, state: AccountState, step: &str, error: &str) {
        *self.state.write().unwrap() = state;
        self.online.store(state == AccountState::Online, Ordering::SeqCst);
        if let Some(core) = self.core() {
            core.accounts
                .set_state(self.account_id, state, step, error, "");
            core.emit(CoreEvent::AccountStateChanged {
                account_id: self.account_id,
                state,
                error: (!error.is_empty()).then(|| error.to_string()),
            });
        }
    }

    pub fn trigger_sync_now(&self) {
        self.sync_wake.notify_one();
    }

    pub fn crypto_store(&self) -> Option<SqliteMatrixCryptoStore> {
        let core = self.core()?;
        Some(SqliteMatrixCryptoStore::new(self.account_id, core.db.clone()))
    }

    async fn load_or_create_pickle_key(&self, core: &Core, secret_mode: &str) -> Result<[u8; 32]> {
        let pickle_id = format!("matrix_pickle:{}", self.account_id);
        let mode = match SecretMode::from_str_lossy(secret_mode) {
            SecretMode::Never => SecretMode::File,
            other => other,
        };
        if let Ok(Some(b64)) = core
            .secrets
            .lookup_or_fallback(&pickle_id, mode, "matrix_pickle")
            .await
            && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim())
            && bytes.len() == 32
        {
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            return Ok(key);
        }

        let aid = self.account_id;
        if let Ok(Some(row)) = core
            .db
            .run(move |db| db.get_matrix_account_data(aid, "", "ward.pickle_key"))
            .await
            && let Ok(val) = serde_json::from_str::<Value>(&row.content_json)
            && let Some(b64) = val["key"].as_str()
            && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64.trim())
            && bytes.len() == 32
        {
            let mut key = [0u8; 32];
            key.copy_from_slice(&bytes);
            return Ok(key);
        }

        let mut key = [0u8; 32];
        getrandom::fill(&mut key)
            .map_err(|e| CoreError::Other(format!("Matrix pickle key RNG failed: {e}")))?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(key);
        let _ = core
            .secrets
            .store_or_fallback(&pickle_id, &b64, mode, "matrix_pickle")
            .await;
        let row = MatrixAccountDataRow {
            account_id: self.account_id,
            room_id: String::new(),
            event_type: "ward.pickle_key".to_string(),
            content_json: json!({ "key": b64 }).to_string(),
        };
        let _ = core
            .db
            .run(move |db| db.upsert_matrix_account_data(&row))
            .await;
        Ok(key)
    }

    pub async fn start(&self, secret: Option<&str>) -> Result<()> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let Some(acc) = core.accounts.get(self.account_id) else {
            return Err(CoreError::AccountNotFound(self.account_id));
        };
        if let Some(prev) = self.sync_task.write().unwrap().take() {
            prev.abort();
        }
        self.stopped.store(false, Ordering::SeqCst);
        self.set_state(AccountState::Connecting, "matrix_discover", "");

        if acc.row.homeserver_url.is_empty() {
            self.set_state(
                AccountState::Error,
                "matrix_discover",
                "Missing Matrix homeserver URL",
            );
            return Err(CoreError::Other("missing Matrix homeserver URL".into()));
        }

        let token_opt = secret.map(str::trim).filter(|s| !s.is_empty());
        let refresh_opt = {
            let rt = acc.option_str("matrix_refresh_token");
            let trimmed = rt.trim().to_string();
            (!trimmed.is_empty()).then_some(trimmed)
        };
        let oidc_token_endpoint = acc.option_str("matrix_oidc_token_endpoint");
        let oidc_client_id = acc.option_str("matrix_oidc_client_id");
        let prefer_sliding = core.effective_matrix_sync_mode(self.account_id) != "v3";
        tracing::info!(
            account_id = self.account_id,
            homeserver = %acc.row.homeserver_url,
            prefer_sliding,
            has_token = token_opt.is_some(),
            has_refresh_token = refresh_opt.is_some(),
            "Starting Matrix session"
        );
        let cfg = MatrixConfig {
            homeserver_url: acc.row.homeserver_url.clone(),
            user_id: Some(acc.row.jid.clone()),
            device_id: (!acc.row.matrix_device_id.is_empty())
                .then(|| acc.row.matrix_device_id.clone()),
            access_token: token_opt.map(str::to_string),
            refresh_token: refresh_opt.clone(),
            proxy_url: core.proxy_for_account(self.account_id),
            prefer_sliding_sync: prefer_sliding,
            ..Default::default()
        };
        let client = Arc::new(MatrixClient::new(cfg)?);
        {
            let http_for_refresh = client.http.clone();
            let core_weak = self.core.clone();
            let aid = self.account_id;
            let ep = oidc_token_endpoint;
            let cid = oidc_client_id;
            client
                .http
                .set_refresh_hook(Some(Arc::new(move |rt: String| {
                    let http = http_for_refresh.clone();
                    let core_w = core_weak.clone();
                    let ep = ep.clone();
                    let cid = cid.clone();
                    Box::pin(async move {
                        let (new_access, new_refresh) = if !ep.is_empty()
                            && !cid.is_empty()
                            && !rt.starts_with("mcr_")
                        {
                            let tok = ward_matrix::auth::OidcPkceFlow::refresh_access_token(
                                &http, &ep, &cid, &rt,
                            )
                            .await?;
                            (tok.access_token, tok.refresh_token)
                        } else {
                            let resp = ward_matrix::auth::refresh_legacy_token(&http, &rt).await?;
                            (resp.access_token, resp.refresh_token)
                        };
                        if let Some(core) = core_w.upgrade() {
                            if let Err(e) =
                                core.accounts.set_matrix_access_token(aid, &new_access).await
                            {
                                tracing::warn!(
                                    account_id = aid,
                                    "Failed to persist refreshed Matrix access token: {e}"
                                );
                            }
                            if let Some(ref new_rt) = new_refresh
                                && !new_rt.is_empty()
                                && let Err(e) = core
                                    .accounts
                                    .set_option(aid, "matrix_refresh_token", json!(new_rt))
                                    .await
                            {
                                tracing::warn!(
                                    account_id = aid,
                                    "Failed to persist refreshed Matrix refresh token: {e}"
                                );
                            }
                        }
                        tracing::info!(
                            account_id = aid,
                            rotated_refresh = new_refresh.is_some(),
                            "Matrix access token refreshed"
                        );
                        Ok((new_access, new_refresh))
                    })
                })))
                .await;
        }
        *self.client.write().unwrap() = Some(client.clone());

        if token_opt.is_some() {
            {
                let aid_prof = self.account_id;
                let core_prof = Arc::clone(&core);
                core.spawn(async move {
                    if let Some(mx) = core_prof.backends.get_matrix(aid_prof) {
                        mx.refresh_own_profile().await;
                    }
                });
            }
            match ward_matrix::admin::get_joined_rooms(&client.http).await {
                Ok(joined_ids) => {
                    tracing::info!(
                        account_id = self.account_id,
                        count = joined_ids.len(),
                        "Matrix initial joined_rooms hydration"
                    );
                    let joined_set: HashSet<String> = joined_ids.into_iter().collect();
                    for chat in core.chats.for_account(self.account_id) {
                        if joined_set.contains(&chat.row.jid) {
                            let updated = core
                                .chats
                                .update_runtime(chat.row.id, |c| {
                                    c.joined = true;
                                    c.join_error.clear();
                                })
                                .unwrap_or(chat);
                            core.e2e.refresh(updated.row.id);
                            core.emit(CoreEvent::MucJoined {
                                chat_id: updated.row.id,
                            });
                            core.emit(CoreEvent::ChatUpdated(updated.row));
                        }
                    }
                }
                Err(e) => {
                    tracing::warn!(
                        account_id = self.account_id,
                        "Matrix initial get_joined_rooms failed: {e}"
                    );
                }
            }

            let secret_mode = acc.option_str("secret_mode");
            let pickle_key = self
                .load_or_create_pickle_key(&core, &secret_mode)
                .await?;
            let crypto_store = Arc::new(SqliteMatrixCryptoStore::new(
                self.account_id,
                core.db.clone(),
            ));
            let device_id = if !acc.row.matrix_device_id.is_empty() {
                acc.row.matrix_device_id.clone()
            } else {
                crypto_store
                    .load_crypto_account()
                    .await?
                    .map(|r| r.device_id)
                    .filter(|d| !d.is_empty())
                    .unwrap_or_else(|| "WARD_RUST".to_string())
            };
            let mut machine = MatrixCryptoMachine::load_or_create(
                &acc.row.jid,
                &device_id,
                pickle_key,
                crypto_store,
            )?;
            if let Ok(boot) = machine
                .bootstrap_device_keys_and_secrets(&client.http)
                .await
            {
                let _ = core
                    .accounts
                    .set_option(
                        self.account_id,
                        "matrix_unverified_session",
                        json!(!boot.own_verified),
                    )
                    .await;
                if boot.own_verified {
                    let _ = core
                        .accounts
                        .set_option(self.account_id, "matrix_recovery_unlocked", json!(true))
                        .await;
                }
                if !boot.secret_requests.is_empty() {
                    let mut pending = self.pending_secret_requests.lock().unwrap();
                    for (req_id, name) in boot.secret_requests {
                        pending.insert(req_id, name);
                    }
                }
            }
            *self.crypto.write().unwrap() = Some(Arc::new(Mutex::new(machine)));

            {
                let aid_alert = self.account_id;
                let core_alert = Arc::clone(&core);
                core.spawn(async move {
                    if let Some(mx) = core_alert.backends.get_matrix(aid_alert) {
                        mx.refresh_unverified_login_alerts().await;
                    }
                });
            }

            let aid = self.account_id;
            let core_weak = self.core.clone();
            let sync_wake = Arc::clone(&self.sync_wake);
            let sync_token = (!acc.row.sync_token.is_empty()).then(|| acc.row.sync_token.clone());
            let sliding_pos =
                (!acc.row.sliding_sync_pos.is_empty()).then(|| acc.row.sliding_sync_pos.clone());
            let http = client.http.clone();
            let handle = tokio::spawn(async move {
                let mut engine = SyncEngine::new(
                    http,
                    prefer_sliding,
                    SyncFilter {
                        lazy_load_members: true,
                        timeline_limit: 50,
                    },
                )
                .with_tokens(sync_token, sliding_pos);
                let mut backoff_secs = 2u64;
                loop {
                    let Some(core) = core_weak.upgrade() else {
                        break;
                    };
                    let Some(mx) = core.backends.get_matrix(aid) else {
                        break;
                    };
                    if mx.stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    let res = tokio::select! {
                        r = engine.sync_once(30_000) => r,
                        _ = sync_wake.notified() => {
                            if mx.stopped.load(Ordering::SeqCst) {
                                break;
                            }
                            engine.sync_once(0).await
                        }
                    };
                    match res {
                        Ok(update) => {
                            backoff_secs = 2;
                            tracing::debug!(
                                account_id = aid,
                                joined = update.joined_rooms.len(),
                                invited = update.invited_rooms.len(),
                                left = update.left_rooms.len(),
                                to_device = update.to_device.len(),
                                "Matrix sync_once completed"
                            );
                            if let Err(e) = mx.process_sync_update(&client, &update).await {
                                tracing::warn!(account_id = aid, "Matrix sync update error: {e}");
                            }
                            let v3_tok = engine.since_token().unwrap_or("").to_string();
                            let v4_pos = engine.sliding_pos().unwrap_or("").to_string();
                            let _ = core
                                .db
                                .run(move |db| db.update_account_sync_tokens(aid, &v3_tok, &v4_pos))
                                .await;
                        }
                        Err(MatrixError::Api {
                            status: 401,
                            soft_logout,
                            error,
                            ..
                        }) => {
                            tracing::error!(
                                account_id = aid,
                                soft_logout,
                                "Matrix sync unauthorized: {error}"
                            );
                            let msg = if error.to_lowercase().contains("sign in") {
                                error
                            } else {
                                format!("{error} — please sign in again")
                            };
                            mx.set_state(AccountState::Error, "matrix_sync", &msg);
                            break;
                        }
                        Err(e) => {
                            tracing::warn!(
                                account_id = aid,
                                "Matrix /sync error (retrying in {backoff_secs}s): {e}"
                            );
                            tokio::select! {
                                _ = tokio::time::sleep(std::time::Duration::from_secs(backoff_secs)) => {}
                                _ = sync_wake.notified() => {}
                            }
                            backoff_secs = (backoff_secs * 2).min(30);
                        }
                    }
                }
            });
            *self.sync_task.write().unwrap() = Some(handle);
        }

        self.set_state(AccountState::Online, "matrix_sync", "");
        Ok(())
    }

    pub async fn stop(&self, _unavailable: bool) {
        self.stopped.store(true, Ordering::SeqCst);
        self.sync_wake.notify_waiters();
        if let Some(handle) = self.sync_task.write().unwrap().take() {
            handle.abort();
        }
        *self.crypto.write().unwrap() = None;
        self.set_state(AccountState::Offline, "", "");
    }

    pub fn crypto(&self) -> Option<Arc<Mutex<MatrixCryptoMachine>>> {
        self.crypto.read().unwrap().clone()
    }

    pub fn members_for_room(&self, room_id: &str) -> Vec<MucOccupant> {
        self.room_members
            .read()
            .unwrap()
            .get(room_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn has_full_members(&self, room_id: &str) -> bool {
        self.members_fully_loaded
            .read()
            .unwrap()
            .contains(room_id)
    }

    fn role_affiliation_from_power_levels(
        power_levels: Option<&Value>,
        user_id: &str,
    ) -> (&'static str, &'static str) {
        let pl = power_levels
            .and_then(|p| p["users"][user_id].as_i64())
            .or_else(|| power_levels.and_then(|p| p["users_default"].as_i64()))
            .unwrap_or(0);
        if pl >= 100 {
            ("moderator", "owner")
        } else if pl >= 50 {
            ("moderator", "admin")
        } else {
            ("participant", "member")
        }
    }

    fn member_event_to_occupant(
        ev: &MatrixEvent,
        own_user_id: &str,
        power_levels: Option<&Value>,
    ) -> Option<MucOccupant> {
        let user_id = ev.state_key.as_deref().filter(|s| !s.is_empty())?;
        let membership = ev.content["membership"].as_str().unwrap_or("");
        if membership != "join" {
            return None;
        }
        let nick = ev.content["displayname"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or(user_id)
            .to_string();
        let raw_avatar = ev.content["avatar_url"]
            .as_str()
            .unwrap_or_default();
        let avatar = if raw_avatar.contains("://") {
            String::new()
        } else {
            raw_avatar.to_string()
        };
        let (role, affiliation) =
            Self::role_affiliation_from_power_levels(power_levels, user_id);
        Some(MucOccupant {
            nick,
            real_jid: user_id.to_string(),
            occupant_id: user_id.to_string(),
            role: role.to_string(),
            affiliation: affiliation.to_string(),
            show: "online".to_string(),
            status: String::new(),
            avatar,
            hats: String::new(),
            is_self: user_id == own_user_id,
        })
    }

    fn occupant_rank(o: &MucOccupant) -> u8 {
        match (o.role.as_str(), o.affiliation.as_str()) {
            ("moderator", "owner") => 0,
            ("moderator", "admin") => 1,
            ("moderator", _) => 2,
            ("participant", _) => 3,
            ("visitor", _) => 4,
            _ => 5,
        }
    }

    fn sort_occupants(members: &mut [MucOccupant]) {
        members.sort_by(|a, b| {
            Self::occupant_rank(a)
                .cmp(&Self::occupant_rank(b))
                .then_with(|| a.nick.to_lowercase().cmp(&b.nick.to_lowercase()))
        });
    }

    pub async fn fetch_room_members(&self, room_id: &str) -> Result<Vec<MucOccupant>> {

        let client = self.require_client()?;
        {
            let mut in_flight = self.fetching_members.lock().unwrap();
            if in_flight.contains(room_id) {
                return Ok(self.members_for_room(room_id));
            }
            in_flight.insert(room_id.to_string());
        }
        let _guard = FetchingGuard {
            set: &self.fetching_members,
            room_id: room_id.to_string(),
        };

        let own_uid = self.own_user_id().unwrap_or_default();
        let events = match ward_matrix::sync::get_joined_room_members(&client.http, room_id).await {
            Ok(evs) => evs,
            Err(e) => {
                tracing::warn!(
                    account_id = self.account_id,
                    room_id,
                    error = %e,
                    "Matrix fetch_room_members failed"
                );
                return Err(e.into());
            }
        };
        let power_levels = self
            .core()
            .and_then(|c| {
                let aid = self.account_id;
                let rid = room_id.to_string();
                c.db.with_db(|db| db.get_matrix_room(aid, &rid))
                    .ok()
                    .flatten()
                    .and_then(|r| serde_json::from_str::<Value>(&r.power_levels_json).ok())
            });
        let mut members: Vec<MucOccupant> = Vec::with_capacity(events.len());
        let mut avatar_fetches: Vec<(String, String)> = Vec::new();
        let mut displayname_backfills: Vec<(String, String)> = Vec::new();
        for ev in &events {
            if let Some(mut occ) =
                Self::member_event_to_occupant(ev, &own_uid, power_levels.as_ref())
            {
                let raw_avatar = ev.content["avatar_url"].as_str().unwrap_or_default();
                self.member_mxc_avatars
                    .write()
                    .unwrap()
                    .insert((room_id.to_string(), occ.real_jid.clone()), raw_avatar.to_string());
                if raw_avatar.starts_with("mxc://") {
                    self.user_mxc_avatars
                        .write()
                        .unwrap()
                        .insert(occ.real_jid.clone(), raw_avatar.to_string());
                    let cached = self.resolve_mxc_cached(raw_avatar, 64);
                    if !cached.is_empty() {
                        self.user_avatar_paths
                            .write()
                            .unwrap()
                            .insert(occ.real_jid.clone(), cached.clone());
                        occ.avatar = cached;
                    } else if avatar_fetches.len() < 24 {
                        avatar_fetches.push((occ.real_jid.clone(), raw_avatar.to_string()));
                    }
                }
                if occ.nick != occ.real_jid {
                    displayname_backfills.push((occ.real_jid.clone(), occ.nick.clone()));
                }
                members.push(occ);
            }
        }
        Self::sort_occupants(&mut members);
        let count = members.len();
        self.room_members
            .write()
            .unwrap()
            .insert(room_id.to_string(), members.clone());
        self.members_fully_loaded
            .write()
            .unwrap()
            .insert(room_id.to_string());
        let (our_role, our_aff) =
            Self::role_affiliation_from_power_levels(power_levels.as_ref(), &own_uid);
        if let Some(core) = self.core()
            && let Some(mut chat) = self.find_room_chat(&core, room_id)
        {
            if chat.row.name.is_empty() || chat.row.name.starts_with('!') {
                let others: Vec<&str> = members
                    .iter()
                    .filter(|m| m.real_jid != own_uid)
                    .map(|m| m.nick.as_str())
                    .collect();
                let derived = match others.len() {
                    0 => String::new(),
                    1 => others[0].to_string(),
                    2 => format!("{}, {}", others[0], others[1]),
                    n => format!("{} and {} others", others[0], n - 1),
                };
                if !derived.is_empty() && chat.row.name != derived {
                    chat.row.name = derived;
                    let _ = core.chats.save(&chat.row).await;
                }
            }
            let has_explicit_room_av = self
                .room_mxc_avatars
                .read()
                .unwrap()
                .get(room_id)
                .is_some_and(|m| m.starts_with("mxc://"));
            let peer_mxc_opt = if !has_explicit_room_av
                && (!chat.is_group() || (count <= 2 && chat.avatar.is_empty()))
                && let Some(peer) = members.iter().find(|m| m.real_jid != own_uid)
            {
                self.member_mxc_avatars
                    .read()
                    .unwrap()
                    .get(&(room_id.to_string(), peer.real_jid.clone()))
                    .cloned()
                    .filter(|m| m.starts_with("mxc://"))
            } else {
                None
            };
            if let Some(peer_mxc) = peer_mxc_opt {
                let cached_dm = self.resolve_mxc_cached(&peer_mxc, 96);
                if !cached_dm.is_empty() {
                    core.chats.set_avatar(chat.row.id, &cached_dm);
                    let _ = core
                        .chats
                        .set_option(chat.row.id, "_avatar_path", json!(cached_dm))
                        .await;
                } else {
                    self.spawn_room_avatar_fetch(chat.row.id, &peer_mxc);
                }
            }
            core.chats.update_runtime(chat.row.id, |c| {
                c.member_count = count as i64;
                c.our_role = our_role.to_string();
                c.our_affiliation = our_aff.to_string();
            });
            core.emit(CoreEvent::OccupantsChanged {
                chat_id: chat.row.id,
            });
            for (uid, mxc) in avatar_fetches {
                self.spawn_member_avatar_fetch(chat.row.id, room_id, &uid, &mxc);
            }
            self.backfill_sender_names(&core, chat.row.id, displayname_backfills)
                .await;
        }
        Ok(members)
    }

    pub async fn get_space_children(&self, space_id: &str) -> Result<Vec<SpaceChildInfo>> {
        let client = self.require_client()?;
        let resp =
            ward_matrix::rooms::get_space_hierarchy(&client.http, space_id, Some(1), Some(100), None)
                .await?;
        if let Some(core) = self.core() {
            let aid = self.account_id;
            let sid = space_id.to_string();
            let children: Vec<MatrixSpaceChildRow> = resp
                .rooms
                .iter()
                .filter(|r| r.room_id != sid)
                .map(|r| MatrixSpaceChildRow {
                    account_id: aid,
                    space_id: sid.clone(),
                    child_room_id: r.room_id.clone(),
                    order_key: r.order.clone().unwrap_or_default(),
                    suggested: r.suggested,
                })
                .collect();
            let _ = core
                .db
                .run(move |db| {
                    for c in &children {
                        db.upsert_matrix_space_child(c)?;
                    }
                    Ok(())
                })
                .await;
        }
        Ok(resp.rooms)
    }

    async fn apply_room_state_events(
        &self,
        room_id: &str,
        state_events: &[MatrixEvent],
        prev_batch: Option<&str>,
        member_count_override: Option<usize>,
    ) -> Result<ChatRuntime> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let aid = self.account_id;
        let rid = room_id.to_string();
        let own_uid = self.own_user_id().unwrap_or_default();

        let existing_room = core
            .db
            .run({
                let rid = rid.clone();
                move |db| db.get_matrix_room(aid, &rid)
            })
            .await?;

        let mut room_row = existing_room.unwrap_or(MatrixRoomRow {
            account_id: aid,
            room_id: rid.clone(),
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
            ..Default::default()
        });

        if let Some(pb) = prev_batch
            && !pb.is_empty()
            && room_row.prev_batch.is_empty()
        {
            room_row.prev_batch = pb.to_string();
        }

        let mut room_name = String::new();
        let mut room_topic = String::new();
        let mut room_avatar_mxc: Option<String> = None;
        let mut space_children: Vec<MatrixSpaceChildRow> = Vec::new();
        let mut removed_space_children: Vec<String> = Vec::new();
        let mut widget_events: Vec<(String, Option<Value>, String)> = Vec::new();
        let mut member_events: Vec<&MatrixEvent> = Vec::new();
        let mut member_left = false;

        for ev in state_events {
            let sk = ev.state_key.as_deref().unwrap_or("");
            match ev.event_type.as_str() {
                "m.room.name" if sk.is_empty() => {
                    if let Some(n) = ev.content["name"].as_str() {
                        room_name = n.to_string();
                    }
                }
                "m.room.topic" if sk.is_empty() => {
                    if let Some(t) = ev.content["topic"].as_str() {
                        room_topic = t.to_string();
                    }
                }
                "m.room.avatar" if sk.is_empty() => {
                    if let Some(u) = ev.content["url"].as_str() {
                        room_avatar_mxc = Some(u.to_string());
                    }
                }
                "m.room.canonical_alias" if sk.is_empty() => {
                    if let Some(a) = ev.content["alias"].as_str() {
                        room_row.canonical_alias = a.to_string();
                    }
                    if let Some(alt) = ev.content.get("alt_aliases").filter(|v| v.is_array()) {
                        room_row.alt_aliases_json = alt.to_string();
                    }
                }
                "m.room.create" if sk.is_empty() => {
                    if let Some(v) = ev.content["room_version"].as_str() {
                        room_row.room_version = v.to_string();
                    }
                    if let Some(rt) = ev.content["type"].as_str() {
                        room_row.room_type = rt.to_string();
                    }
                    if let Some(pred) = ev.content["predecessor"]["room_id"].as_str() {
                        room_row.predecessor_room_id = pred.to_string();
                    }
                }
                "m.room.encryption" if sk.is_empty() => {
                    room_row.encrypted = true;
                    if let Some(alg) = ev.content["algorithm"].as_str() {
                        room_row.encryption_algo = alg.to_string();
                    } else if room_row.encryption_algo.is_empty() {
                        room_row.encryption_algo = "m.megolm.v1.aes-sha2".to_string();
                    }
                    if let Some(ms) = ev.content["rotation_period_ms"].as_i64() {
                        room_row.rotation_ms = ms;
                    }
                    if let Some(msgs) = ev.content["rotation_period_msgs"].as_i64() {
                        room_row.rotation_msgs = msgs;
                    }
                }
                "m.room.join_rules" if sk.is_empty() => {
                    if let Some(jr) = ev.content["join_rule"].as_str() {
                        room_row.join_rule = jr.to_string();
                    }
                }
                "m.room.history_visibility" if sk.is_empty() => {
                    if let Some(hv) = ev.content["history_visibility"].as_str() {
                        room_row.history_visibility = hv.to_string();
                    }
                }
                "m.room.guest_access" if sk.is_empty() => {
                    if let Some(ga) = ev.content["guest_access"].as_str() {
                        room_row.guest_access = ga.to_string();
                    }
                }
                "m.room.server_acl" if sk.is_empty() => {
                    room_row.server_acl_json = ev.content.to_string();
                }
                "m.room.pinned_events" if sk.is_empty() => {
                    if let Some(pinned) = ev.content.get("pinned").filter(|v| v.is_array()) {
                        room_row.pinned_event_ids_json = pinned.to_string();
                    } else {
                        room_row.pinned_event_ids_json = "[]".to_string();
                    }
                }
                "m.room.power_levels" if sk.is_empty() => {
                    room_row.power_levels_json = ev.content.to_string();
                }
                "m.room.tombstone" if sk.is_empty() => {
                    if let Some(rep) = ev.content["replacement_room"].as_str() {
                        room_row.tombstone_room_id = rep.to_string();
                    }
                }
                "im.vector.modular.widgets" | "m.widget" if !sk.is_empty() => {
                    let has_url = ev.content["url"].as_str().is_some_and(|s| !s.is_empty());
                    let creator = ev.sender.clone().unwrap_or_default();
                    widget_events.push((
                        sk.to_string(),
                        has_url.then(|| ev.content.clone()),
                        creator,
                    ));
                }
                "m.space.child" if !sk.is_empty() => {
                    if ev.content["via"].is_array() {
                        space_children.push(MatrixSpaceChildRow {
                            account_id: aid,
                            space_id: rid.clone(),
                            child_room_id: sk.to_string(),
                            order_key: ev.content["order"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string(),
                            suggested: ev.content["suggested"].as_bool().unwrap_or(false),
                        });
                    } else {
                        removed_space_children.push(sk.to_string());
                    }
                }
                "m.room.member" if !sk.is_empty() => {
                    member_events.push(ev);
                }
                _ => {}
            }
        }

        let is_encrypted = room_row.encrypted;
        let room_type = room_row.room_type.clone();
        let canonical_alias = room_row.canonical_alias.clone();

        core.db
            .run({
                let row = room_row.clone();
                move |db| {
                    db.upsert_matrix_room(&row)?;
                    for c in &space_children {
                        db.upsert_matrix_space_child(c)?;
                    }
                    if !removed_space_children.is_empty() {
                        for child_id in &removed_space_children {
                            let _ = db.connection().execute(
                                "DELETE FROM matrix_space_children WHERE account_id = ?1 AND space_id = ?2 AND child_room_id = ?3",
                                (aid, &row.room_id, child_id),
                            );
                        }
                    }
                    Ok(())
                }
            })
            .await?;

        let mut members_changed = false;
        let mut member_avatar_fetches: Vec<(String, String)> = Vec::new();
        let mut displayname_backfills: Vec<(String, String)> = Vec::new();
        let power_levels: Option<Value> = serde_json::from_str(&room_row.power_levels_json).ok();
        let member_count = if !member_events.is_empty() {
            let mut guard = self.room_members.write().unwrap();
            let list = guard.entry(rid.clone()).or_default();
            let mut index_by_uid: HashMap<String, usize> = list
                .iter()
                .enumerate()
                .map(|(idx, m)| (m.real_jid.clone(), idx))
                .collect();
            let mut removed_uids: HashSet<String> = HashSet::new();

            for ev in member_events {
                let Some(uid) = ev.state_key.as_deref().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let membership = ev.content["membership"].as_str().unwrap_or("");
                if membership == "join" {
                    removed_uids.remove(uid);
                    if let Some(mut occ) =
                        Self::member_event_to_occupant(ev, &own_uid, power_levels.as_ref())
                    {
                        let raw_avatar = ev.content["avatar_url"].as_str().unwrap_or_default();
                        self.member_mxc_avatars
                            .write()
                            .unwrap()
                            .insert((rid.clone(), uid.to_string()), raw_avatar.to_string());
                        if raw_avatar.starts_with("mxc://") {
                            self.user_mxc_avatars
                                .write()
                                .unwrap()
                                .insert(uid.to_string(), raw_avatar.to_string());
                            let cached = self.resolve_mxc_cached(raw_avatar, 64);
                            if !cached.is_empty() {
                                self.user_avatar_paths
                                    .write()
                                    .unwrap()
                                    .insert(uid.to_string(), cached.clone());
                                occ.avatar = cached;
                            } else if member_avatar_fetches.len() < 24 {
                                member_avatar_fetches
                                    .push((uid.to_string(), raw_avatar.to_string()));
                            }
                        }
                        if occ.nick != uid {
                            displayname_backfills.push((uid.to_string(), occ.nick.clone()));
                        }
                        if let Some(&idx) = index_by_uid.get(uid) {
                            list[idx] = occ;
                        } else {
                            let idx = list.len();
                            index_by_uid.insert(uid.to_string(), idx);
                            list.push(occ);
                        }
                        members_changed = true;
                    }
                } else if matches!(membership, "leave" | "ban") {
                    if index_by_uid.contains_key(uid) {
                        removed_uids.insert(uid.to_string());
                        members_changed = true;
                    }
                    if uid != own_uid {
                        member_left = true;
                    }
                }
            }
            if !removed_uids.is_empty() {
                list.retain(|m| !removed_uids.contains(&m.real_jid));
            }
            if members_changed {
                Self::sort_occupants(list);
            }
            list.len()
        } else {
            self.room_members
                .read()
                .unwrap()
                .get(&rid)
                .map_or(0, Vec::len)
        };

        if member_left
            && is_encrypted
            && let Some(crypto) = self.crypto()
        {
            let guard = crypto.lock().await;
            let _ = guard.on_member_left_or_kicked(&rid);
        }

        let derived_dm_name = if room_name.is_empty() && canonical_alias.is_empty() {
            let guard = self.room_members.read().unwrap();
            let others: Vec<&str> = guard
                .get(&rid)
                .map(|list| {
                    list.iter()
                        .filter(|m| m.real_jid != own_uid)
                        .map(|m| m.nick.as_str())
                        .collect()
                })
                .unwrap_or_default();
            match others.len() {
                0 => String::new(),
                1 => others[0].to_string(),
                2 => format!("{}, {}", others[0], others[1]),
                n => format!("{} and {} others", others[0], n - 1),
            }
        } else {
            String::new()
        };

        let display_name = if !room_name.is_empty() {
            room_name.clone()
        } else if !canonical_alias.is_empty() {
            canonical_alias
        } else if !derived_dm_name.is_empty() {
            derived_dm_name.clone()
        } else {
            rid.clone()
        };

        let desired_chat_type = if room_row.is_direct { "dm" } else { "groupchat" };
        let mut chat = if let Some(existing) = self.find_room_chat(&core, &rid) {
            if existing.row.chat_type != desired_chat_type
                && !core.chats.is_saved_messages(&existing)
            {
                let _ = core.chats.set_chat_type(existing.row.id, desired_chat_type).await;
                core.chats.get(existing.row.id).unwrap_or(existing)
            } else {
                existing
            }
        } else {
            core.chats
                .get_or_create(aid, &rid, desired_chat_type, &display_name, true, false)
                .await?
        };

        let mut save_needed = false;
        if chat.row.is_request || !chat.row.open {
            chat.row.is_request = false;
            chat.row.open = true;
            save_needed = true;
        }
        if !room_name.is_empty() && chat.row.name != room_name {
            chat.row.name = room_name;
            save_needed = true;
        } else if !derived_dm_name.is_empty()
            && (chat.row.name.is_empty() || chat.row.name.starts_with('!'))
            && chat.row.name != derived_dm_name
        {
            chat.row.name = derived_dm_name;
            save_needed = true;
        }
        if is_encrypted && chat.row.encryption != "matrix_e2ee" {
            chat.row.encryption = "matrix_e2ee".to_string();
            save_needed = true;
        }
        if save_needed {
            core.chats.save(&chat.row).await?;
        }
        if room_type == "m.space"
            && chat.row.options.get("room_type").and_then(|v| v.as_str()) != Some("m.space")
        {
            let _ = core
                .chats
                .set_option(chat.row.id, "room_type", json!("m.space"))
                .await;
        }

        let effective_count = member_count_override.unwrap_or(member_count);
        let (our_role, our_aff) =
            Self::role_affiliation_from_power_levels(power_levels.as_ref(), &own_uid);
        let mut cached_room_avatar: Option<String> = None;
        let mut fetch_room_avatar_mxc: Option<String> = None;
        if let Some(ref mxc) = room_avatar_mxc {
            self.room_mxc_avatars
                .write()
                .unwrap()
                .insert(rid.clone(), mxc.clone());
            if mxc.starts_with("mxc://") {
                let cached = self.resolve_mxc_cached(mxc, 96);
                if !cached.is_empty() {
                    cached_room_avatar = Some(cached);
                } else {
                    fetch_room_avatar_mxc = Some(mxc.clone());
                }
            } else if mxc.is_empty() {
                cached_room_avatar = Some(String::new());
            }
        } else {
            let has_explicit_room_av = self
                .room_mxc_avatars
                .read()
                .unwrap()
                .get(&rid)
                .is_some_and(|m| m.starts_with("mxc://"));
            if !has_explicit_room_av
                && (room_row.is_direct || !chat.is_group() || (effective_count > 0 && effective_count <= 2 && chat.avatar.is_empty()))
            {
                let peer_uid = self
                    .room_members
                    .read()
                    .unwrap()
                    .get(&rid)
                    .and_then(|list| list.iter().find(|m| m.real_jid != own_uid).map(|m| m.real_jid.clone()));
                if let Some(puid) = peer_uid
                    && let Some(peer_mxc) = self
                        .member_mxc_avatars
                        .read()
                        .unwrap()
                        .get(&(rid.clone(), puid.clone()))
                        .cloned()
                        .or_else(|| self.user_mxc_avatars.read().unwrap().get(&puid).cloned())
                        .filter(|m| m.starts_with("mxc://"))
                {
                    let cached = self.resolve_mxc_cached(&peer_mxc, 96);
                    if !cached.is_empty() {
                        cached_room_avatar = Some(cached);
                    } else {
                        fetch_room_avatar_mxc = Some(peer_mxc);
                    }
                }
            }
        }
        if let Some(ref av) = cached_room_avatar
            && !av.is_empty()
            && chat.row.options.get("_avatar_path").and_then(|v| v.as_str()) != Some(av.as_str())
        {
            let _ = core
                .chats
                .set_option(chat.row.id, "_avatar_path", json!(av))
                .await;
        }
        let updated = core
            .chats
            .update_runtime(chat.row.id, |c| {
                c.joined = true;
                c.join_error.clear();
                if !room_topic.is_empty() {
                    c.subject = room_topic.clone();
                }
                if let Some(ref av) = cached_room_avatar {
                    c.avatar = av.clone();
                }
                if effective_count > 0 {
                    c.member_count = effective_count as i64;
                }
                c.our_role = our_role.to_string();
                c.our_affiliation = our_aff.to_string();
                c.encryptable = true;
            })
            .unwrap_or(chat);

        if let Some(mxc) = fetch_room_avatar_mxc {
            self.spawn_room_avatar_fetch(updated.row.id, &mxc);
        }
        for (uid, mxc) in member_avatar_fetches {
            self.spawn_member_avatar_fetch(updated.row.id, &rid, &uid, &mxc);
        }
        self.backfill_sender_names(&core, updated.row.id, displayname_backfills)
            .await;

        if !widget_events.is_empty() {
            let cid = updated.row.id;
            let _ = core
                .db
                .run(move |db| {
                    for (state_key, content_opt, creator) in widget_events {
                        if let Some(content) = content_opt {
                            let widget_id = content["id"]
                                .as_str()
                                .unwrap_or(&state_key)
                                .to_string();
                            let widget_type = content["type"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string();
                            let name = content["name"]
                                .as_str()
                                .unwrap_or(&widget_id)
                                .to_string();
                            let url = content["url"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string();
                            let w = MatrixWidgetRow {
                                chat_id: cid,
                                state_key,
                                widget_id,
                                widget_type,
                                name,
                                url,
                                creator,
                                raw_json: content.to_string(),
                            };
                            db.upsert_matrix_widget(&w)?;
                        } else {
                            db.delete_matrix_widget(cid, &state_key)?;
                        }
                    }
                    Ok(())
                })
                .await;
        }

        core.e2e.refresh(updated.row.id);
        core.emit(CoreEvent::ChatUpdated(updated.row.clone()));
        if members_changed {
            core.emit(CoreEvent::OccupantsChanged {
                chat_id: updated.row.id,
            });
        }
        Ok(updated)
    }

    async fn ingest_timeline_event(
        &self,
        chat: &ChatRuntime,
        ev: &MatrixEvent,
        emit_events: bool,
    ) -> Result<bool> {
        let Some(core) = self.core() else {
            return Ok(false);
        };
        if let Some(sk) = ev.state_key.as_deref() {
            if !core.settings.get_bool("chats.show_matrix_state_events") {
                return Ok(false);
            }
            let Some(ev_id) = ev.event_id.as_deref().filter(|s| !s.is_empty()) else {
                return Ok(false);
            };
            let sender = ev.sender.clone().unwrap_or_default();
            let sys_body = match ev.event_type.as_str() {
                "m.room.member" => {
                    let target = ev.content["displayname"]
                        .as_str()
                        .filter(|s| !s.is_empty())
                        .unwrap_or(sk);
                    match ev.content["membership"].as_str().unwrap_or("") {
                        "join" => format!("{target} joined the room"),
                        "leave" => {
                            if sender == sk {
                                format!("{target} left the room")
                            } else {
                                format!("{sender} removed {target}")
                            }
                        }
                        "invite" => format!("{sender} invited {target}"),
                        "ban" => format!("{sender} banned {target}"),
                        "knock" => format!("{target} requested to join"),
                        _ => return Ok(false),
                    }
                }
                "m.room.name" => {
                    let n = ev.content["name"].as_str().unwrap_or("");
                    format!("{sender} changed the room name to {n}")
                }
                "m.room.topic" => {
                    let t = ev.content["topic"].as_str().unwrap_or("");
                    format!("{sender} changed the room topic to {t}")
                }
                "m.room.encryption" => format!("{sender} enabled end-to-end encryption"),
                "m.room.tombstone" => {
                    let body = ev.content["body"].as_str().unwrap_or("This room has been upgraded");
                    body.to_string()
                }
                "m.room.pinned_events" => format!("{sender} updated pinned messages"),
                _ => return Ok(false),
            };
            let chat_id = chat.row.id;
            let ev_id_s = ev_id.to_string();
            let already = core
                .db
                .run(move |db| Ok(db.find_message_by_ref(chat_id, &ev_id_s, None, None)?.is_some()))
                .await?;
            if already {
                return Ok(false);
            }
            let ts = ev
                .origin_server_ts
                .map(|t| t as i64)
                .unwrap_or_else(ward_storage::util::now_ms);
            let nm = NewMessage {
                chat_id,
                stanza_id: Some(ev_id.to_string()),
                msg_id: Some(ev_id.to_string()),
                sender: sender.clone(),
                sender_jid: sender,
                direction: 0,
                timestamp: ts,
                body: sys_body,
                kind: "system".to_string(),
                status: message_status::DELIVERED,
                extra: json!({ "state_event": ev.event_type }),
                ..Default::default()
            };
            let row = core
                .db
                .run(move |db| db.insert_message(&nm, &[], None))
                .await?;
            if emit_events && let Ok(Some(view)) = core.chats.reload_message(chat_id, row.id).await {
                core.chats.show_message(chat_id, &view).await;
            }
            return Ok(false);
        }
        let Some(ev_id) = ev.event_id.as_deref().filter(|s| !s.is_empty()) else {
            return Ok(false);
        };
        let own_uid = self.own_user_id().unwrap_or_default();
        let sender = ev.sender.clone().unwrap_or_default();
        let chat_id = chat.row.id;

        if ev.event_type == "m.room.redaction" {
            if let Some(target_id) = ev
                .redacts
                .as_deref()
                .or_else(|| ev.content["redacts"].as_str())
                .filter(|s| !s.is_empty())
            {
                let tid = target_id.to_string();
                let ts = ev
                    .origin_server_ts
                    .map(|t| t as i64)
                    .unwrap_or_else(ward_storage::util::now_ms);
                let updated_row = core
                    .db
                    .run(move |db| {
                        if let Some(msg) = db.find_message_by_ref(chat_id, &tid, None, None)? {
                            let _ = db.retract_message(msg.id, 1, None)?;
                            return db.get_message(msg.id);
                        }
                        if let Some((mid, r_sender, r_emoji)) =
                            db.delete_matrix_reaction_event(chat_id, &tid)?
                            && !db.has_matrix_reaction_event(mid, &r_sender, &r_emoji)?
                        {
                            let existing = db.load_reactions_for_messages(&[mid])?;
                            let mut list: Vec<String> = existing
                                .get(&mid)
                                .into_iter()
                                .flatten()
                                .filter(|r| r.sender == r_sender)
                                .flat_map(|r| r.emojis.clone())
                                .collect();
                            list.retain(|e| e != &r_emoji);
                            db.set_reactions(mid, &r_sender, &list, ts)?;
                            return db.get_message(mid);
                        }
                        Ok(None)
                    })
                    .await?;
                if emit_events && let Some(row) = updated_row {
                    core.emit(CoreEvent::MessageUpdated(row));
                }
            }
            return Ok(false);
        }

        let (eff_type, eff_content, enc_label, dec_err) = if ev.event_type == "m.room.encrypted" {
            if let Some(crypto) = self.crypto() {
                let guard = crypto.lock().await;
                match guard.decrypt_room_event(&chat.row.jid, ev) {
                    Ok(dec) => (dec.event_type, dec.content, "matrix_e2ee".to_string(), None),
                    Err(e) => {
                        let sid = ev.content["session_id"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string();
                        let skey = ev.content["sender_key"]
                            .as_str()
                            .unwrap_or_default()
                            .to_string();
                        if !sid.is_empty() {
                            let utd = MatrixUtdEventRow {
                                chat_id,
                                event_id: ev_id.to_string(),
                                session_id: sid.clone(),
                                sender_key: skey.clone(),
                                raw_event_json: serde_json::to_string(ev).unwrap_or_default(),
                            };
                            let _ = core.db.run(move |db| db.insert_matrix_utd_event(&utd)).await;
                            let aid = self.account_id;
                            let rid = chat.row.jid.clone();
                            let core_c = Arc::clone(&core);
                            core.spawn(async move {
                                if let Some(mx) = core_c.backends.get_matrix(aid) {
                                    let _ = mx.request_room_key_rate_limited(&rid, &skey, &sid).await;
                                }
                            });
                        }
                        (
                            "m.room.message".to_string(),
                            json!({ "msgtype": "m.text", "body": format!("[Unable to decrypt: {e}]") }),
                            "matrix_e2ee".to_string(),
                            Some(e.to_string()),
                        )
                    }
                }
            } else {
                (
                    "m.room.message".to_string(),
                    json!({ "msgtype": "m.text", "body": "[Encrypted message: crypto unavailable]" }),
                    "matrix_e2ee".to_string(),
                    Some("crypto unavailable".to_string()),
                )
            }
        } else {
            (
                ev.event_type.clone(),
                ev.content.clone(),
                String::new(),
                None,
            )
        };

        if eff_type == "m.reaction" {
            let rel = &eff_content["m.relates_to"];
            if rel["rel_type"].as_str() == Some("m.annotation")
                && let (Some(target_id), Some(key)) =
                    (rel["event_id"].as_str(), rel["key"].as_str())
            {
                let tid = target_id.to_string();
                let key_s = key.to_string();
                let sender_c = sender.clone();
                let react_ev_id = ev_id.to_string();
                let ts = ev
                    .origin_server_ts
                    .map(|t| t as i64)
                    .unwrap_or_else(ward_storage::util::now_ms);
                let updated_row = core
                    .db
                    .run(move |db| {
                        if let Some(msg) = db.find_message_by_ref(chat_id, &tid, None, None)? {
                            let existing = db.load_reactions_for_messages(&[msg.id])?;
                            let mut list: Vec<String> = existing
                                .get(&msg.id)
                                .into_iter()
                                .flatten()
                                .filter(|r| r.sender == sender_c)
                                .flat_map(|r| r.emojis.clone())
                                .collect();
                            if !list.contains(&key_s) {
                                list.push(key_s.clone());
                            }
                            db.set_reactions(msg.id, &sender_c, &list, ts)?;
                            if !react_ev_id.is_empty() {
                                db.record_matrix_reaction_event(
                                    chat_id,
                                    msg.id,
                                    &react_ev_id,
                                    &sender_c,
                                    &key_s,
                                    ts,
                                )?;
                            }
                            return db.get_message(msg.id);
                        }
                        Ok(None)
                    })
                    .await?;
                if emit_events && let Some(row) = updated_row {
                    core.emit(CoreEvent::MessageUpdated(row));
                }
            }
            return Ok(false);
        }

        if let Some(mxc) = self
            .member_mxc_avatars
            .read()
            .unwrap()
            .get(&(chat.row.jid.clone(), sender.clone()))
            .cloned()
            && self.resolve_mxc_cached(&mxc, 64).is_empty()
        {
            self.spawn_member_avatar_fetch(chat_id, &chat.row.jid, &sender, &mxc);
        }

        if matches!(
            eff_type.as_str(),
            "org.matrix.msc3381.poll.response" | "m.poll.response"
        ) {
            if let Some(poll_ev_id) = eff_content["m.relates_to"]["event_id"].as_str() {
                let answers: Vec<String> = eff_content["org.matrix.msc3381.poll.response"]["answers"]
                    .as_array()
                    .or_else(|| eff_content["m.poll.response"]["answers"].as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let ts = ev
                    .origin_server_ts
                    .map(|t| t as i64)
                    .unwrap_or_else(ward_storage::util::now_ms);
                let vote = MatrixPollVoteRow {
                    chat_id,
                    poll_event_id: poll_ev_id.to_string(),
                    sender: sender.clone(),
                    answers_json: serde_json::to_string(&answers).unwrap_or_else(|_| "[]".into()),
                    timestamp: ts,
                };
                let pid = poll_ev_id.to_string();
                let updated_row = core
                    .db
                    .run(move |db| {
                        db.upsert_matrix_poll_vote(&vote)?;
                        Self::refresh_poll_message_extra_in_db(db, chat_id, &pid)
                    })
                    .await?;
                if emit_events && let Some(row) = updated_row {
                    core.emit(CoreEvent::MessageUpdated(row));
                }
            }
            return Ok(false);
        }

        if matches!(
            eff_type.as_str(),
            "org.matrix.msc3381.poll.end" | "m.poll.end"
        ) {
            if let Some(poll_ev_id) = eff_content["m.relates_to"]["event_id"].as_str() {
                let ts = ev
                    .origin_server_ts
                    .map(|t| t as i64)
                    .unwrap_or_else(ward_storage::util::now_ms);
                let vote = MatrixPollVoteRow {
                    chat_id,
                    poll_event_id: poll_ev_id.to_string(),
                    sender: sender.clone(),
                    answers_json: r#"{"end":true}"#.to_string(),
                    timestamp: ts,
                };
                let pid = poll_ev_id.to_string();
                let updated_row = core
                    .db
                    .run(move |db| {
                        db.upsert_matrix_poll_vote(&vote)?;
                        Self::refresh_poll_message_extra_in_db(db, chat_id, &pid)
                    })
                    .await?;
                if emit_events && let Some(row) = updated_row {
                    core.emit(CoreEvent::MessageUpdated(row));
                }
            }
            return Ok(false);
        }

        let is_poll = matches!(
            eff_type.as_str(),
            "org.matrix.msc3381.poll.start" | "m.poll.start"
        );
        if eff_type != "m.room.message" && eff_type != "m.sticker" && !is_poll {
            return Ok(false);
        }

        let rel = &eff_content["m.relates_to"];
        if rel["rel_type"].as_str() == Some("m.replace")
            && let Some(target_id) = rel["event_id"].as_str()
        {
            let new_body = eff_content["m.new_content"]["body"]
                .as_str()
                .or_else(|| eff_content["body"].as_str())
                .unwrap_or_default()
                .to_string();
            let tid = target_id.to_string();
            let updated_row = core
                .db
                .run(move |db| {
                    if let Some(msg) = db.find_message_by_ref(chat_id, &tid, None, None)? {
                        db.apply_correction(msg.id, &new_body, false, Some(&new_body))?;
                        return db.get_message(msg.id);
                    }
                    Ok(None)
                })
                .await?;
            if emit_events && let Some(row) = updated_row {
                core.emit(CoreEvent::MessageUpdated(row));
            }
            return Ok(false);
        }

        let ev_id_s = ev_id.to_string();
        let already = core
            .db
            .run(move |db| Ok(db.find_message_by_ref(chat_id, &ev_id_s, None, None)?.is_some()))
            .await?;
        if already {
            return Ok(false);
        }

        let direction = if sender == own_uid { 1 } else { 0 };
        let timestamp = ev
            .origin_server_ts
            .map(|t| t as i64)
            .unwrap_or_else(ward_storage::util::now_ms);
        let reply_to = rel["m.in_reply_to"]["event_id"]
            .as_str()
            .unwrap_or_default()
            .to_string();
        let thread_root_id = if rel["rel_type"].as_str() == Some("m.thread") {
            rel["event_id"].as_str().unwrap_or_default().to_string()
        } else {
            String::new()
        };

        let mut attachments: Vec<NewAttachment> = Vec::new();
        let mut extra = json!({});
        let (kind, body) = if is_poll {
            let poll_ev = MatrixEvent {
                event_type: eff_type.clone(),
                content: eff_content.clone(),
                event_id: Some(ev_id.to_string()),
                sender: Some(sender.clone()),
                origin_server_ts: ev.origin_server_ts,
                state_key: None,
                room_id: Some(chat.row.jid.clone()),
                unsigned: None,
                redacts: None,
            };
            if let Some(spec) = ward_matrix::messaging::PollSpec::from_event(&poll_ev) {
                extra["poll"] = json!({
                    "poll_event_id": spec.poll_event_id,
                    "question": spec.question,
                    "kind": match spec.kind {
                        ward_matrix::types::PollKind::Disclosed => "disclosed",
                        ward_matrix::types::PollKind::Undisclosed => "undisclosed",
                    },
                    "max_selections": spec.max_selections,
                    "answers": spec.answers.iter().map(|a| json!({
                        "id": a.id,
                        "text": a.text,
                    })).collect::<Vec<_>>(),
                    "closed": false,
                    "raw": eff_content.clone(),
                });
                ("text".to_string(), spec.question)
            } else {
                let q = eff_content["org.matrix.msc3381.poll.start"]["question"]["org.matrix.msc1767.text"]
                    .as_str()
                    .or_else(|| eff_content["org.matrix.msc3381.poll.start"]["question"]["m.text"].as_str())
                    .or_else(|| eff_content["org.matrix.msc1767.text"].as_str())
                    .unwrap_or("Poll")
                    .to_string();
                extra["poll"] = eff_content.clone();
                ("text".to_string(), q)
            }
        } else {
            let msgtype = eff_content["msgtype"].as_str().unwrap_or("m.text");
            let raw_body = eff_content["body"].as_str().unwrap_or_default().to_string();
            if let Some(fmt_body) = eff_content["formatted_body"].as_str()
                && fmt_body.contains("data-mx-spoiler")
            {
                extra["spoiler"] = json!(true);
            }
            match msgtype {
                "m.emote" => ("me".to_string(), raw_body),
                "m.image" | "m.file" | "m.video" | "m.audio" => {
                    let enc_file_val = &eff_content["file"];
                    let (url, aes_key) = if enc_file_val.is_object() {
                        (
                            enc_file_val["url"].as_str().unwrap_or_default().to_string(),
                            enc_file_val.to_string(),
                        )
                    } else {
                        (
                            eff_content["url"].as_str().unwrap_or_default().to_string(),
                            String::new(),
                        )
                    };
                    if !url.is_empty() {
                        attachments.push(NewAttachment {
                            url,
                            aes_key,
                            name: eff_content["filename"]
                                .as_str()
                                .unwrap_or(&raw_body)
                                .to_string(),
                            mime: eff_content["info"]["mimetype"]
                                .as_str()
                                .unwrap_or_default()
                                .to_string(),
                            size: eff_content["info"]["size"].as_i64(),
                            width: eff_content["info"]["w"].as_i64().map(|v| v as i32),
                            height: eff_content["info"]["h"].as_i64().map(|v| v as i32),
                            duration: eff_content["info"]["duration"].as_i64().map(|v| v as i32),
                            state: "remote".to_string(),
                            ..Default::default()
                        });
                    }
                    ("file".to_string(), raw_body)
                }
                _ => ("text".to_string(), raw_body),
            }
        };

        let sender_display = self
            .room_members
            .read()
            .unwrap()
            .get(&chat.row.jid)
            .and_then(|list| list.iter().find(|m| m.real_jid == sender))
            .map(|m| m.nick.clone())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| sender.clone());

        let nm = NewMessage {
            chat_id,
            stanza_id: Some(ev_id.to_string()),
            msg_id: Some(ev_id.to_string()),
            sender: sender_display,
            sender_jid: sender,
            direction,
            timestamp,
            body,
            kind,
            encryption: enc_label,
            reply_to,
            thread_root_id,
            status: if direction == 1 {
                message_status::SENT
            } else {
                message_status::DELIVERED
            },
            error: dec_err.unwrap_or_default(),
            extra,
            ..Default::default()
        };

        let troot_for_count = nm.thread_root_id.clone();
        let (row, updated_thread_root) = core
            .db
            .run(move |db| {
                let fts = (!nm.body.is_empty()).then_some(nm.body.as_str());
                let inserted = db.insert_message(&nm, &attachments, fts)?;
                let root_updated = if !troot_for_count.is_empty() {
                    Self::refresh_thread_reply_count_in_db(db, chat_id, &troot_for_count)?
                } else {
                    None
                };
                Ok((inserted, root_updated))
            })
            .await?;

        if emit_events && let Some(root_row) = updated_thread_root {
            core.emit(CoreEvent::MessageUpdated(root_row));
        }
        if emit_events && !row.reply_to.is_empty() {
            let reply_ev_id = row.reply_to.clone();
            let rid = chat.row.jid.clone();
            let cid = chat_id;
            let aid = self.account_id;
            let core_c = Arc::clone(&core);
            core.spawn(async move {
                let missing = core_c
                    .db
                    .run({
                        let eid = reply_ev_id.clone();
                        move |db| Ok(db.find_message_by_ref(cid, &eid, None, None)?.is_none())
                    })
                    .await
                    .unwrap_or(false);
                if missing && let Some(mx) = core_c.backends.get_matrix(aid)
                    && let Ok(ev) = mx.fetch_room_event(&rid, &reply_ev_id).await
                    && let Some(ev_id) = ev.event_id.as_deref()
                {
                    let sender = ev.sender.clone().unwrap_or_default();
                    let body = ev.content["body"].as_str().unwrap_or_default().to_string();
                    let ts = ev
                        .origin_server_ts
                        .map(|t| t as i64)
                        .unwrap_or_else(ward_storage::util::now_ms);
                    let nm = NewMessage {
                        chat_id: cid,
                        stanza_id: Some(ev_id.to_string()),
                        msg_id: Some(ev_id.to_string()),
                        sender: sender.clone(),
                        sender_jid: sender,
                        direction: 0,
                        timestamp: ts,
                        body,
                        kind: "text".to_string(),
                        status: message_status::DELIVERED,
                        ..Default::default()
                    };
                    let _ = core_c.db.run(move |db| db.insert_message(&nm, &[], None)).await;
                }
            });
        }
        if emit_events && let Ok(Some(view)) = core.chats.reload_message(chat_id, row.id).await {
            core.chats.show_message(chat_id, &view).await;
        }
        Ok(true)
    }

    async fn process_sync_update(
        &self,
        client: &MatrixClient,
        update: &SyncUpdate,
    ) -> Result<usize> {
        let Some(core) = self.core() else {
            return Ok(0);
        };
        let own_uid = self.own_user_id().unwrap_or_default();

        let decrypted_to_device = if let Some(crypto) = self.crypto() {
            let mut guard = crypto.lock().await;
            let dec = guard
                .process_sync_crypto(&client.http, update)
                .await
                .unwrap_or_default();
            for uid in &update.device_lists_left {
                let _ = guard.store().mark_user_devices_deleted(uid);
            }
            dec
        } else {
            Vec::new()
        };

        // Process interactive cross-device verification (m.key.verification.*)
        self.process_verification_events(&client.http, update, &decrypted_to_device)
            .await;

        if !own_uid.is_empty() && update.device_lists_changed.iter().any(|u| u == &own_uid) {
            let aid_alert = self.account_id;
            let core_alert = Arc::clone(&core);
            core.spawn(async move {
                if let Some(mx) = core_alert.backends.get_matrix(aid_alert) {
                    mx.refresh_unverified_login_alerts().await;
                }
            });
        }

        // Live UTD auto-decryption when Megolm keys arrive + m.secret.request / m.secret.send gossiping
        let mut arrived_sessions: Vec<(String, String)> = Vec::new();
        for ev in &update.to_device {
            if matches!(
                ev.event_type.as_str(),
                "m.room_key" | "m.forwarded_room_key"
            ) && let (Some(rid), Some(sid)) = (
                ev.content["room_id"].as_str(),
                ev.content["session_id"].as_str(),
            ) {
                arrived_sessions.push((rid.to_string(), sid.to_string()));
            } else if ev.event_type == "m.secret.request"
                && ev.sender == own_uid
                && let Ok(req) = ward_matrix::crypto::verification::parse_secret_request(&ev.content)
                && matches!(
                    req.action,
                    ward_matrix::crypto::verification::SecretRequestAction::Request
                )
                && let Some(secret_name) = req.name.as_deref()
            {
                let _ = self
                    .handle_incoming_secret_request(
                        &req.requesting_device_id,
                        &req.request_id,
                        secret_name,
                    )
                    .await;
            }
        }
        for dec in &decrypted_to_device {
            if matches!(
                dec.event_type.as_str(),
                "m.room_key" | "m.forwarded_room_key"
            ) && let (Some(rid), Some(sid)) = (
                dec.content["room_id"].as_str(),
                dec.content["session_id"].as_str(),
            ) {
                arrived_sessions.push((rid.to_string(), sid.to_string()));
            } else if dec.event_type == "m.secret.request"
                && dec.sender == own_uid
                && let Ok(req) =
                    ward_matrix::crypto::verification::parse_secret_request(&dec.content)
                && matches!(
                    req.action,
                    ward_matrix::crypto::verification::SecretRequestAction::Request
                )
                && let Some(secret_name) = req.name.as_deref()
            {
                let _ = self
                    .handle_incoming_secret_request(
                        &req.requesting_device_id,
                        &req.request_id,
                        secret_name,
                    )
                    .await;
            } else if dec.event_type == "m.secret.send" && dec.sender == own_uid {
                let _ = self.handle_incoming_secret_send(dec).await;
            }
        }
        for (rid, sid) in arrived_sessions {
            let _ = self.retry_utd_events_for_session(&rid, &sid).await;
        }
        if self.crypto().is_some() {
            let aid = self.account_id;
            let core_c = Arc::clone(&core);
            core.spawn(async move {
                if let Some(mx) = core_c.backends.get_matrix(aid) {
                    let _ = mx.upload_megolm_backup(64).await;
                }
            });
        }

        // Process global account_data (m.direct, m.ignored_user_list, etc.)
        for ev in &update.account_data {
            let row = MatrixAccountDataRow {
                account_id: self.account_id,
                room_id: String::new(),
                event_type: ev.event_type.clone(),
                content_json: ev.content.to_string(),
            };
            let _ = core
                .db
                .run(move |db| db.upsert_matrix_account_data(&row))
                .await;
            if ev.event_type == "m.direct"
                && let Some(map) = ev.content.as_object()
            {
                let mut direct_rooms = HashSet::new();
                for (_uid, rooms_val) in map {
                    if let Some(arr) = rooms_val.as_array() {
                        for r in arr.iter().filter_map(|v| v.as_str()) {
                            direct_rooms.insert(r.to_string());
                        }
                    }
                }
                let aid = self.account_id;
                let direct_set = direct_rooms.clone();
                let _ = core
                    .db
                    .run(move |db| {
                        for rid in &direct_set {
                            if let Some(mut r) = db.get_matrix_room(aid, rid)?
                                && !r.is_direct
                            {
                                r.is_direct = true;
                                db.upsert_matrix_room(&r)?;
                            }
                        }
                        Ok(())
                    })
                    .await;
                for rid in &direct_rooms {
                    if let Some(chat) = self.find_room_chat(&core, rid)
                        && chat.row.chat_type != "dm"
                        && !core.chats.is_saved_messages(&chat)
                    {
                        let _ = core.chats.set_chat_type(chat.row.id, "dm").await;
                    }
                }
            }
        }

        // Process invited rooms
        for (room_id, inv) in &update.invited_rooms {
            let mut name = room_id.clone();
            let mut inviter = String::new();
            for ev in &inv.invite_state {
                if ev.event_type == "m.room.name"
                    && let Some(n) = ev.content["name"].as_str()
                {
                    name = n.to_string();
                } else if ev.event_type == "m.room.member"
                    && ev.state_key.as_deref() == Some(own_uid.as_str())
                {
                    inviter = ev.sender.clone().unwrap_or_default();
                }
            }
            let chat = core
                .chats
                .get_or_create(self.account_id, room_id, "groupchat", &name, false, true)
                .await?;
            let invite_text = if inviter.is_empty() {
                format!("Invited to {name}")
            } else {
                format!("Invited by {inviter}")
            };
            let _ = core
                .requests
                .add_request(
                    self.account_id,
                    room_id,
                    &invite_text,
                    "message",
                    chat.row.id,
                    "",
                )
                .await;
            core.emit(CoreEvent::MucInvite {
                account_id: self.account_id,
                room: room_id.clone(),
                from: inviter,
                reason: invite_text,
                password: String::new(),
            });
        }

        // Process left rooms
        for room_id in update.left_rooms.keys() {
            if let Some(chat) = self.find_room_chat(&core, room_id) {
                core.chats.update_runtime(chat.row.id, |c| {
                    c.joined = false;
                });
                core.emit(CoreEvent::MucLeft {
                    chat_id: chat.row.id,
                    reason: String::new(),
                });
            }
            let _ = core.requests.remove(self.account_id, room_id).await;
        }

        // Process joined rooms
        let mut total_msgs = 0usize;
        for (room_id, jr) in &update.joined_rooms {
            let was_joined = self.find_room_chat(&core, room_id).is_some_and(|c| c.joined);

            let mut combined_state: Vec<MatrixEvent> = jr.state.clone();
            for ev in &jr.timeline.events {
                if ev.state_key.is_some() {
                    combined_state.push(ev.clone());
                }
            }

            let chat = self
                .apply_room_state_events(
                    room_id,
                    &combined_state,
                    jr.timeline.prev_batch.as_deref(),
                    None,
                )
                .await?;
            if !was_joined {
                core.emit(CoreEvent::MucJoined {
                    chat_id: chat.row.id,
                });
            }

            if jr.timeline.limited {
                let _ = core
                    .chats
                    .set_option(chat.row.id, "history_complete", json!(false))
                    .await;
                // Bridge the gap left by a limited timeline (more than 50 events while offline)
                // by fetching 1 backward page from the sync's prev_batch token.
                if let Some(gap_pb) = jr.timeline.prev_batch.as_deref().filter(|s| !s.is_empty())
                    && let Ok(resp) = ward_matrix::sync::get_room_messages(
                        &client.http,
                        room_id,
                        gap_pb,
                        "b",
                        50,
                    )
                    .await
                {
                    for gap_ev in resp.chunk.iter().rev() {
                        if self.ingest_timeline_event(&chat, gap_ev, false).await? {
                            total_msgs += 1;
                        }
                    }
                }
            }

            for ev in &jr.timeline.events {
                if self.ingest_timeline_event(&chat, ev, true).await? {
                    total_msgs += 1;
                }
            }

            for eph in &jr.ephemeral {
                if eph.event_type == "m.typing"
                    && let Some(arr) = eph.content["user_ids"].as_array()
                {
                    let senders: Vec<String> = arr
                        .iter()
                        .filter_map(|v| v.as_str())
                        .filter(|u| *u != own_uid)
                        .map(ToOwned::to_owned)
                        .collect();
                    core.emit(CoreEvent::TypingChanged {
                        chat_id: chat.row.id,
                        senders,
                    });
                } else if eph.event_type == "m.receipt"
                    && let Some(ev_map) = eph.content.as_object()
                {
                    let mut receipts: Vec<MatrixReadReceiptRow> = Vec::new();
                    for (ev_id, types_val) in ev_map {
                        let Some(types_obj) = types_val.as_object() else {
                            continue;
                        };
                        for rtype in ["m.read", "m.read.private"] {
                            if let Some(users_obj) = types_obj.get(rtype).and_then(|v| v.as_object()) {
                                for (uid, meta) in users_obj {
                                    let ts = meta["ts"]
                                        .as_i64()
                                        .unwrap_or_else(ward_storage::util::now_ms);
                                    let thread_id = meta["thread_id"]
                                        .as_str()
                                        .unwrap_or_default()
                                        .to_string();
                                    receipts.push(MatrixReadReceiptRow {
                                        chat_id: chat.row.id,
                                        user_id: uid.clone(),
                                        event_id: ev_id.clone(),
                                        receipt_type: rtype.to_string(),
                                        thread_id,
                                        timestamp: ts,
                                    });
                                }
                            }
                        }
                    }
                    if !receipts.is_empty() {
                        let _ = core
                            .db
                            .run(move |db| {
                                for r in &receipts {
                                    db.upsert_matrix_read_receipt(r)?;
                                }
                                Ok(())
                            })
                            .await;
                    }
                }
            }

            for ad in &jr.account_data {
                let aid = self.account_id;
                let rid = room_id.clone();
                let row = MatrixAccountDataRow {
                    account_id: aid,
                    room_id: rid.clone(),
                    event_type: ad.event_type.clone(),
                    content_json: ad.content.to_string(),
                };
                let _ = core
                    .db
                    .run(move |db| db.upsert_matrix_account_data(&row))
                    .await;
                match ad.event_type.as_str() {
                    "m.fully_read" => {
                        if let Some(ev_id) = ad.content["event_id"].as_str() {
                            let eid = ev_id.to_string();
                            let _ = core
                                .db
                                .run(move |db| db.set_matrix_room_fully_read(aid, &rid, &eid))
                                .await;
                        }
                    }
                    "m.marked_unread" | "com.famedly.marked_unread" => {
                        let unread = ad.content["unread"].as_bool().unwrap_or(false);
                        let _ = core
                            .db
                            .run(move |db| db.set_matrix_room_marked_unread(aid, &rid, unread))
                            .await;
                    }
                    "m.tag" => {
                        let tags = ad.content["tags"].clone();
                        let is_fav = tags.get("m.favourite").is_some();
                        let mut c_row = chat.row.clone();
                        let mut changed = false;
                        if c_row.pinned != is_fav {
                            c_row.pinned = is_fav;
                            changed = true;
                        }
                        if changed {
                            let _ = core.chats.save(&c_row).await;
                        }
                        let _ = core
                            .chats
                            .set_option(chat.row.id, "matrix_tags", tags)
                            .await;
                    }
                    _ => {}
                }
            }
        }

        Ok(total_msgs)
    }

    async fn fetch_state_event_content(
        http: &ward_matrix::http::MatrixHttp,
        room_id: &str,
        event_type: &str,
    ) -> Option<MatrixEvent> {
        let path = format!(
            "/_matrix/client/v3/rooms/{}/state/{}",
            ward_matrix::http::encode_path_segment(room_id),
            ward_matrix::http::encode_path_segment(event_type),
        );
        match http.get_json::<Value>(&path).await {
            Ok(content) => Some(MatrixEvent {
                event_type: event_type.to_string(),
                content,
                event_id: None,
                sender: None,
                origin_server_ts: None,
                state_key: Some(String::new()),
                room_id: Some(room_id.to_string()),
                unsigned: None,
                redacts: None,
            }),
            Err(e) => {
                tracing::debug!(room_id, event_type, "Matrix state event fetch skipped: {e}");
                None
            }
        }
    }

    pub async fn hydrate_room(&self, room_id: &str) -> Result<ChatRuntime> {
        let client = self.require_client()?;
        let _hydrate_guard = {
            let mut in_flight = self.hydrating_rooms.lock().unwrap();
            if in_flight.contains(room_id)
                && let Some(core) = self.core()
                && let Some(chat) = self.find_room_chat(&core, room_id)
            {
                return Ok(chat);
            }
            if in_flight.insert(room_id.to_string()) {
                Some(FetchingGuard {
                    set: &self.hydrating_rooms,
                    room_id: room_id.to_string(),
                })
            } else {
                None
            }
        };
        tracing::debug!(account_id = self.account_id, room_id, "Matrix hydrating room");

        let cached_members = self.members_for_room(room_id);
        let need_members = !self.has_full_members(room_id);
        let (ev_name, ev_topic, ev_alias, ev_create, ev_enc, ev_avatar, members_res, msgs_resp) =
            tokio::join!(
                Self::fetch_state_event_content(&client.http, room_id, "m.room.name"),
                Self::fetch_state_event_content(&client.http, room_id, "m.room.topic"),
                Self::fetch_state_event_content(&client.http, room_id, "m.room.canonical_alias"),
                Self::fetch_state_event_content(&client.http, room_id, "m.room.create"),
                Self::fetch_state_event_content(&client.http, room_id, "m.room.encryption"),
                Self::fetch_state_event_content(&client.http, room_id, "m.room.avatar"),
                async {
                    if need_members {
                        self.fetch_room_members(room_id).await
                    } else {
                        Ok(cached_members)
                    }
                },
                ward_matrix::sync::get_room_messages(&client.http, room_id, "", "b", 50),
            );

        let state_events: Vec<MatrixEvent> = [
            ev_name, ev_topic, ev_alias, ev_create, ev_enc, ev_avatar,
        ]
        .into_iter()
        .flatten()
        .collect();
        if let Err(ref e) = members_res {
            tracing::debug!(
                account_id = self.account_id,
                room_id,
                error = %e,
                "Matrix hydrate_room members fetch failed"
            );
        }
        let members = members_res.unwrap_or_default();
        let member_count = members.len();
        let prev_batch = msgs_resp.as_ref().ok().and_then(|r| r.end.as_deref());

        let chat = self
            .apply_room_state_events(
                room_id,
                &state_events,
                prev_batch,
                (member_count > 0).then_some(member_count),
            )
            .await?;

        let is_space = state_events.iter().any(|ev| {
            ev.event_type == "m.room.create" && ev.content["type"].as_str() == Some("m.space")
        });
        if is_space {
            let _ = self.get_space_children(room_id).await;
        }

        let mut ingested = 0usize;
        if let Ok(resp) = msgs_resp {
            for ev in resp.chunk.iter().rev() {
                if self.ingest_timeline_event(&chat, ev, false).await.unwrap_or(false) {
                    ingested += 1;
                }
            }
        }

        tracing::info!(
            account_id = self.account_id,
            room_id,
            state_count = state_events.len(),
            member_count,
            ingested,
            "Matrix room hydrated"
        );

        if let Some(core) = self.core() {
            core.emit(CoreEvent::MucJoined {
                chat_id: chat.row.id,
            });
        }
        Ok(chat)
    }

    pub async fn join_room_with_via(
        &self,
        room_id_or_alias: &str,
        via: &[String],
    ) -> Result<(String, ChatRuntime)> {
        let client = self.require_client()?;
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        tracing::info!(
            account_id = self.account_id,
            room = room_id_or_alias,
            via = ?via,
            "Matrix joining room"
        );
        let joined_room_id =
            ward_matrix::rooms::join_room(&client.http, room_id_or_alias, via, None).await?;

        let mut chat = core
            .chats
            .get_or_create(
                self.account_id,
                &joined_room_id,
                "groupchat",
                room_id_or_alias,
                true,
                false,
            )
            .await?;
        if chat.row.is_request || !chat.row.open {
            chat.row.is_request = false;
            chat.row.open = true;
            core.chats.save(&chat.row).await?;
        }
        let updated = core
            .chats
            .update_runtime(chat.row.id, |c| {
                c.joined = true;
                c.join_error.clear();
            })
            .unwrap_or(chat);
        core.emit(CoreEvent::MucJoined {
            chat_id: updated.row.id,
        });
        core.emit(CoreEvent::ChatUpdated(updated.row.clone()));
        tracing::info!(
            account_id = self.account_id,
            room_id = %joined_room_id,
            chat_id = updated.row.id,
            "Matrix room joined"
        );

        let hydrated = match self.hydrate_room(&joined_room_id).await {
            Ok(c) => c,
            Err(e) => {
                tracing::warn!(
                    account_id = self.account_id,
                    room_id = %joined_room_id,
                    "Matrix post-join hydrate_room failed: {e}"
                );
                updated
            }
        };
        self.trigger_sync_now();
        Ok((joined_room_id, hydrated))
    }

    /// Retry decrypting all stored UTD (unable-to-decrypt) events across every chat for this account.
    pub async fn retry_utd_events_for_account(&self) -> usize {
        let Some(core) = self.core() else {
            return 0;
        };
        let mut decrypted = 0usize;
        for chat in core.chats.for_account(self.account_id) {
            decrypted += self
                .retry_utd_events_for_chat(chat.row.id)
                .await
                .unwrap_or(0);
        }
        decrypted
    }

    /// Trigger an immediate `/sync`, restore missing Megolm backup keys, and retroactively
    /// decrypt any stored UTD messages across all rooms for this account.
    /// Returns `(synced_messages, restored_keys)`.
    pub async fn resync_history(&self) -> Result<(usize, usize)> {
        let client = self.require_client()?;
        let Some(core) = self.core() else {
            return Ok((0, 0));
        };
        if client.http.access_token().await.is_none() {
            return Ok((0, 0));
        }

        let mut synced_messages = 0usize;
        // Run an immediate zero-timeout sync tick using the persisted since token so callers
        // receive newly synced events immediately without waiting for the 30s long-poll.
        let since_tok = core
            .accounts
            .get(self.account_id)
            .map(|a| a.row.sync_token)
            .filter(|s| !s.is_empty());
        let mut quick_engine = SyncEngine::new(
            client.http.clone(),
            false,
            SyncFilter {
                lazy_load_members: true,
                timeline_limit: 50,
            },
        )
        .with_tokens(since_tok, None);
        if let Ok(update) = quick_engine.sync_once(0).await {
            if let Ok(n) = self.process_sync_update(&client, &update).await {
                synced_messages += n;
            }
            let aid = self.account_id;
            let v3_tok = quick_engine.since_token().unwrap_or("").to_string();
            if !v3_tok.is_empty() {
                let _ = core
                    .db
                    .run(move |db| db.update_account_sync_tokens(aid, &v3_tok, ""))
                    .await;
            }
        }
        self.trigger_sync_now();

        let mut restored_keys = 0usize;
        if let Some(crypto) = self.crypto() {
            let guard = crypto.lock().await;
            if let Ok(info) = guard.store().load_backup_info()
                && !info.version.is_empty()
                && !info.decryption_key_b64.is_empty()
            {
                restored_keys = guard
                    .backup
                    .restore_all_keys(&client.http, &info.version, &info.decryption_key_b64)
                    .await
                    .unwrap_or(0);
            }
        }
        let redecrypted = self.retry_utd_events_for_account().await;
        Ok((synced_messages + redecrypted, restored_keys))
    }

    /// Re-sync a single Matrix room: re-hydrate room state & members, fetch latest messages
    /// from the room head (`dir=b` without `from`) to fill any missed timeline gap, restore
    /// backup keys if configured, and retroactively decrypt UTD events in this room.
    /// Returns `(synced_or_decrypted_messages, restored_keys)`.
    pub async fn resync_room(&self, room_id: &str, limit: usize) -> Result<(usize, usize)> {
        let client = self.require_client()?;
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let chat = match self.hydrate_room(room_id).await {
            Ok(c) => c,
            Err(_) => self
                .find_room_chat(&core, room_id)
                .ok_or_else(|| CoreError::Other(format!("Matrix room not found: {room_id}")))?,
        };
        let _ = core
            .chats
            .set_option(chat.row.id, "history_complete", json!(false))
            .await;

        let mut synced = 0usize;
        let page_limit = limit.clamp(50, 100) as u32;
        if let Ok(resp) =
            ward_matrix::sync::get_room_messages(&client.http, room_id, "", "b", page_limit).await
        {
            for ev in resp.chunk.iter().rev() {
                if self.ingest_timeline_event(&chat, ev, false).await? {
                    synced += 1;
                }
            }
        }

        let mut restored_keys = 0usize;
        if let Some(crypto) = self.crypto() {
            let guard = crypto.lock().await;
            if let Ok(info) = guard.store().load_backup_info()
                && !info.version.is_empty()
                && !info.decryption_key_b64.is_empty()
            {
                restored_keys = guard
                    .backup
                    .restore_all_keys(&client.http, &info.version, &info.decryption_key_b64)
                    .await
                    .unwrap_or(0);
            }
        }

        synced += self
            .retry_utd_events_for_chat(chat.row.id)
            .await
            .unwrap_or(0);
        Ok((synced, restored_keys))
    }

    /// Unlock Matrix Secret Storage (SSSS) with a Base58 recovery key or PBKDF2 passphrase:
    /// decrypt cross-signing keys (`m.cross_signing.*`), sign our own device with SSK,
    /// decrypt `m.megolm_backup.v1` and restore server-side room key backup.
    /// Returns `(restored_key_count, cross_signing_unlocked)`.
    pub async fn unlock_recovery_key(&self, recovery_key_or_passphrase: &str) -> Result<(usize, bool)> {
        let client = self.require_client()?;
        let core = self
            .core()
            .ok_or_else(|| CoreError::Other("core dropped".into()))?;
        let crypto = self
            .crypto()
            .ok_or_else(|| CoreError::Other("Matrix crypto not initialized".into()))?;

        let unlock_res = {
            let mut guard = crypto.lock().await;
            guard
                .unlock_recovery_key(&client.http, recovery_key_or_passphrase)
                .await?
        };
        let restored_key_count = unlock_res.restored_keys;
        let cross_signing_unlocked = unlock_res.cross_signed;

        let _ = core
            .accounts
            .set_option(self.account_id, "matrix_recovery_unlocked", json!(true))
            .await;
        let _ = core
            .accounts
            .set_option(
                self.account_id,
                "matrix_unverified_session",
                json!(!cross_signing_unlocked),
            )
            .await;
        if let Some(acc) = core.accounts.get(self.account_id) {
            core.emit(CoreEvent::AccountUpdated(acc.row));
        }
        for chat in core.chats.for_account(self.account_id) {
            core.e2e.refresh(chat.row.id);
            core.emit(CoreEvent::ChatUpdated(chat.row));
        }

        let redecrypted = self.retry_utd_events_for_account().await;
        tracing::info!(
            account_id = self.account_id,
            restored_key_count,
            redecrypted,
            cross_signing_unlocked,
            "Matrix recovery key unlock complete"
        );

        Ok((restored_key_count, cross_signing_unlocked))
    }

    /// Generate or rotate this account's SSSS Recovery Key, upload encrypted cross-signing +
    /// room key backup secrets to `m.secret_storage.*`, and return the new Recovery Key only
    /// after the homeserver accepts all uploads.
    pub async fn setup_recovery_key(
        &self,
        passphrase: Option<&str>,
    ) -> Result<ward_matrix::crypto::RecoverySetupResult> {
        let client = self.require_client()?;
        let core = self
            .core()
            .ok_or_else(|| CoreError::Other("core dropped".into()))?;
        let crypto = self
            .crypto()
            .ok_or_else(|| CoreError::Other("Matrix crypto not initialized".into()))?;

        let result = {
            let mut guard = crypto.lock().await;
            guard.setup_recovery_key(&client.http, passphrase).await?
        };

        let _ = core
            .accounts
            .set_option(self.account_id, "matrix_recovery_unlocked", json!(true))
            .await;
        let _ = core
            .accounts
            .set_option(self.account_id, "matrix_unverified_session", json!(false))
            .await;
        if let Some(acc) = core.accounts.get(self.account_id) {
            core.emit(CoreEvent::AccountUpdated(acc.row));
        }
        for chat in core.chats.for_account(self.account_id) {
            core.e2e.refresh(chat.row.id);
            core.emit(CoreEvent::ChatUpdated(chat.row));
        }
        tracing::info!(
            account_id = self.account_id,
            key_id = %result.key_id,
            backup_version = %result.backup_version,
            "Matrix SSSS recovery key created and uploaded"
        );
        Ok(result)
    }

    /// Paginate backward history for a Matrix room (`GET /rooms/{roomId}/messages?dir=b`).
    pub async fn backfill_room(&self, room_id: &str, limit: usize) -> Result<usize> {
        const MAX_BACKFILL_PAGES: usize = 5;
        let client = self.require_client()?;
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let aid = self.account_id;
        let rid = room_id.to_string();
        let mut cur_prev = core
            .db
            .run(move |db| Ok(db.get_matrix_room(aid, &rid)?.map(|r| r.prev_batch).unwrap_or_default()))
            .await?;

        let chat = match self.find_room_chat(&core, room_id) {
            Some(c) => c,
            None => self.hydrate_room(room_id).await?,
        };

        let page_limit = limit.clamp(50, 100) as u32;
        let mut total_inserted = 0usize;

        for _ in 0..MAX_BACKFILL_PAGES {
            let resp = ward_matrix::sync::get_room_messages(
                &client.http,
                room_id,
                &cur_prev,
                "b",
                page_limit,
            )
            .await?;

            for ev in resp.chunk.iter().rev() {
                if self.ingest_timeline_event(&chat, ev, false).await? {
                    total_inserted += 1;
                }
            }

            let next_prev = resp.end.clone().unwrap_or_default();
            let reached_start =
                resp.chunk.is_empty() || next_prev.is_empty() || next_prev == cur_prev;
            if reached_start {
                let _ = core
                    .chats
                    .set_option(chat.row.id, "history_complete", json!(true))
                    .await;
                break;
            }

            let rid2 = room_id.to_string();
            let np = next_prev.clone();
            core.db
                .run(move |db| {
                    if let Some(mut r) = db.get_matrix_room(aid, &rid2)? {
                        r.prev_batch = np;
                        db.upsert_matrix_room(&r)?;
                    }
                    Ok(())
                })
                .await?;
            cur_prev = next_prev;

            if total_inserted > 0 {
                break;
            }
        }
        Ok(total_inserted)
    }

    /// Fail-closed check: returns true if the room has `m.room.encryption` enabled in DB or chat state.
    pub async fn is_room_encrypted(&self, chat: &ChatRuntime) -> bool {
        if chat.row.encryption == "matrix_e2ee" {
            return true;
        }
        let Some(core) = self.core() else {
            return false;
        };
        let aid = self.account_id;
        let room_id = chat.row.jid.clone();
        core.db
            .run(move |db| Ok(db.get_matrix_room(aid, &room_id)?.is_some_and(|r| r.encrypted)))
            .await
            .unwrap_or(false)
    }

    async fn room_member_user_ids(&self, room_id: &str) -> Vec<String> {
        let cached = self.members_for_room(room_id);
        if !cached.is_empty() {
            return cached.into_iter().map(|m| m.real_jid).collect();
        }
        if let Ok(fetched) = self.fetch_room_members(room_id).await
            && !fetched.is_empty()
        {
            return fetched.into_iter().map(|m| m.real_jid).collect();
        }
        self.own_user_id().into_iter().collect()
    }

    async fn send_room_event_with_e2ee(
        &self,
        room_id: &str,
        event_type: &str,
        content: &Value,
        must_encrypt: bool,
    ) -> Result<String> {
        let client = self.require_client()?;
        if must_encrypt {
            if let Some(core) = self.core()
                && (core.settings.get_bool("matrix_verified_only")
                    || core.effective_matrix_block_unverified(self.account_id))
            {
                let own_uid = self.own_user_id().unwrap_or_default();
                for uid in self.room_member_user_ids(room_id).await {
                    if uid != own_uid
                        && let Ok(trust) = self.evaluate_user_trust(&uid).await
                        && trust != ward_matrix::crypto::cross_signing::UserTrustLevel::Verified
                    {
                        return Err(CoreError::EncryptionBlocked(format!(
                            "verified-only policy is enabled and {uid} is not verified ({trust:?})"
                        )));
                    }
                }
            }
            let crypto = self.crypto().ok_or_else(|| {
                CoreError::EncryptionBlocked(
                    "Matrix Megolm crypto account not initialized; refusing plaintext send".into(),
                )
            })?;
            let member_ids = self.room_member_user_ids(room_id).await;
            let guard = crypto.lock().await;
            return Ok(guard
                .send_encrypted_room_event(&client.http, room_id, event_type, content, &member_ids)
                .await?);
        }
        Ok(ward_matrix::messaging::send_room_event(
            &client.http,
            room_id,
            event_type,
            content,
            false,
            None,
        )
        .await?)
    }

    /// Send a text message to a Matrix room. Enforces fail-closed E2EE when `encrypted` is true.
    pub async fn send_text(
        &self,
        chat: &ChatRuntime,
        body: &str,
        reply_to: Option<&str>,
        thread_root_id: Option<&str>,
        encrypted: bool,
    ) -> Result<String> {
        if let Some(troot) = thread_root_id {
            ward_matrix::messaging::validate_event_id(troot)?;
        }
        if let Some(rto) = reply_to {
            ward_matrix::messaging::validate_event_id(rto)?;
        }
        let must_encrypt = encrypted || self.is_room_encrypted(chat).await;
        let html_opt = ward_matrix::html::markdown_to_matrix_html(body);
        let mentions = ward_matrix::html::extract_mentions(body, html_opt.as_deref());
        let mentions_ref = (!mentions.user_ids.is_empty() || mentions.room).then_some(&mentions);
        let content = if let Some(troot) = thread_root_id {
            ward_matrix::messaging::build_thread_reply_content(body, troot, reply_to, mentions_ref)
        } else if let Some(rto) = reply_to {
            ward_matrix::messaging::build_reply_content(body, rto, mentions_ref)
        } else {
            ward_matrix::messaging::build_text_content(body, "m.text", mentions_ref)
        };
        self.send_room_event_with_e2ee(&chat.row.jid, "m.room.message", &content, must_encrypt)
            .await
    }

    pub async fn send_edit(
        &self,
        chat: &ChatRuntime,
        target_event_id: &str,
        new_body: &str,
        encrypted: bool,
    ) -> Result<String> {
        ward_matrix::messaging::validate_event_id(target_event_id)?;
        let must_encrypt = encrypted || self.is_room_encrypted(chat).await;
        let html_opt = ward_matrix::html::markdown_to_matrix_html(new_body);
        let mentions = ward_matrix::html::extract_mentions(new_body, html_opt.as_deref());
        let mentions_ref = (!mentions.user_ids.is_empty() || mentions.room).then_some(&mentions);
        let content = ward_matrix::messaging::build_edit_content_with_options(
            new_body,
            "m.text",
            None,
            target_event_id,
            mentions_ref,
        );
        self.send_room_event_with_e2ee(&chat.row.jid, "m.room.message", &content, must_encrypt)
            .await
    }

    pub async fn redact(
        &self,
        room_id: &str,
        event_id: &str,
        reason: Option<&str>,
    ) -> Result<String> {
        ward_matrix::messaging::validate_event_id(event_id)?;
        let client = self.require_client()?;
        Ok(ward_matrix::messaging::redact_event(&client.http, room_id, event_id, reason).await?)
    }

    pub async fn send_reaction(
        &self,
        room_id: &str,
        event_id: &str,
        emoji: &str,
    ) -> Result<String> {
        ward_matrix::messaging::validate_event_id(event_id)?;
        let must_encrypt = if let Some(core) = self.core() {
            let aid = self.account_id;
            let rid = room_id.to_string();
            core.db
                .run(move |db| Ok(db.get_matrix_room(aid, &rid)?.is_some_and(|r| r.encrypted)))
                .await
                .unwrap_or(false)
        } else {
            false
        };
        let content = ward_matrix::messaging::build_reaction_content(event_id, emoji);
        self.send_room_event_with_e2ee(room_id, "m.reaction", &content, must_encrypt)
            .await
    }

    pub async fn find_own_reaction_event_ids(
        &self,
        room_id: &str,
        target_event_id: &str,
        emoji: &str,
    ) -> Result<Vec<String>> {
        let client = self.require_client()?;
        let own_mxid = self.own_user_id().unwrap_or_default();
        if own_mxid.is_empty() {
            return Ok(Vec::new());
        }
        let mut from: Option<String> = None;
        let mut out = Vec::new();
        for _ in 0..5 {
            let resp = ward_matrix::messaging::get_relations(
                &client.http,
                room_id,
                target_event_id,
                Some("m.annotation"),
                from.as_deref(),
                100,
            )
            .await?;
            for ev in &resp.chunk {
                if ev.sender.as_deref() != Some(own_mxid.as_str()) {
                    continue;
                }
                let Some(eid) = ev.event_id.as_deref().filter(|s| !s.is_empty()) else {
                    continue;
                };
                let (eff_type, eff_content) = if ev.event_type == "m.room.encrypted" {
                    let Some(crypto) = self.crypto() else {
                        continue;
                    };
                    let guard = crypto.lock().await;
                    let Ok(dec) = guard.decrypt_room_event(room_id, ev) else {
                        continue;
                    };
                    (dec.event_type, dec.content)
                } else {
                    (ev.event_type.clone(), ev.content.clone())
                };
                if eff_type == "m.reaction"
                    && eff_content["m.relates_to"]["rel_type"].as_str() == Some("m.annotation")
                    && eff_content["m.relates_to"]["key"].as_str() == Some(emoji)
                    && !out.iter().any(|existing| existing == eid)
                {
                    out.push(eid.to_string());
                }
            }
            match resp.next_batch.filter(|s| !s.is_empty()) {
                Some(nb) => from = Some(nb),
                None => break,
            }
        }
        Ok(out)
    }

    pub async fn retract_reaction(
        &self,
        chat_id: i64,
        message_id: i64,
        room_id: &str,
        target_event_id: &str,
        sender: &str,
        emoji: &str,
    ) -> Result<()> {
        let mut event_ids = if let Some(core) = self.core() {
            let s = sender.to_string();
            let em = emoji.to_string();
            core.db
                .run(move |db| db.find_matrix_reaction_events(message_id, &s, &em))
                .await?
        } else {
            Vec::new()
        };

        if event_ids.is_empty() {
            match self
                .find_own_reaction_event_ids(room_id, target_event_id, emoji)
                .await
            {
                Ok(found) => event_ids = found,
                Err(e) => {
                    tracing::debug!(
                        ?e,
                        room_id,
                        target_event_id,
                        "Matrix relations lookup for reaction retraction failed"
                    );
                }
            }
        }

        for rid in event_ids {
            self.redact(room_id, &rid, None).await?;
            if let Some(core) = self.core() {
                let rid_c = rid.clone();
                let _ = core
                    .db
                    .run(move |db| db.delete_matrix_reaction_event(chat_id, &rid_c))
                    .await;
            }
        }
        Ok(())
    }

    pub async fn mark_read(&self, room_id: &str, event_id: &str) -> Result<()> {
        let client = self.require_client()?;
        let private = self
            .core()
            .is_some_and(|c| c.effective_matrix_private_read_receipts(self.account_id));
        let receipt_type = if private {
            "m.read.private"
        } else {
            "m.read"
        };
        ward_matrix::messaging::send_read_receipt(&client.http, room_id, event_id, receipt_type, None)
            .await?;
        let rr = (!private).then_some(event_id);
        let _ = ward_matrix::messaging::set_fully_read_marker(&client.http, room_id, event_id, rr)
            .await;
        Ok(())
    }

    pub async fn send_typing(&self, room_id: &str, typing: bool) -> Result<()> {
        let client = self.require_client()?;
        let own_uid = self.require_own_user_id()?;
        Ok(
            ward_matrix::messaging::send_typing(&client.http, room_id, &own_uid, typing, 30_000)
                .await?,
        )
    }

    pub async fn set_presence(&self, show: &str, status: &str) -> Result<()> {
        let client = self.require_client()?;
        let own_uid = self.require_own_user_id()?;
        let state = match show {
            "xa" | "away" => PresenceState::Unavailable,
            "offline" => PresenceState::Offline,
            _ => PresenceState::Online,
        };
        let status_msg = (!status.is_empty()).then_some(status);
        Ok(
            ward_matrix::messaging::set_presence(&client.http, &own_uid, state, status_msg)
                .await?,
        )
    }

    pub async fn join_room(&self, room_id_or_alias: &str) -> Result<String> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::join_room(&client.http, room_id_or_alias, &[], None).await?)
    }

    pub async fn leave_room(&self, room_id: &str) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::leave_room(&client.http, room_id, None).await?)
    }

    pub async fn invite_user(&self, room_id: &str, user_id: &str) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::invite_user(&client.http, room_id, user_id, None).await?)
    }

    pub async fn kick_user(
        &self,
        room_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<()> {
        let client = self.require_client()?;
        ward_matrix::rooms::kick_user(&client.http, room_id, user_id, reason).await?;
        if let Some(crypto) = self.crypto() {
            let guard = crypto.lock().await;
            let _ = guard.on_member_left_or_kicked(room_id);
        }
        Ok(())
    }

    pub async fn ban_user(
        &self,
        room_id: &str,
        user_id: &str,
        reason: Option<&str>,
    ) -> Result<()> {
        let client = self.require_client()?;
        ward_matrix::rooms::ban_user(&client.http, room_id, user_id, reason).await?;
        if let Some(crypto) = self.crypto() {
            let guard = crypto.lock().await;
            let _ = guard.on_member_left_or_kicked(room_id);
        }
        Ok(())
    }

    pub async fn set_room_name(&self, room_id: &str, name: &str) -> Result<()> {
        let client = self.require_client()?;
        ward_matrix::rooms::set_room_state(
            &client.http,
            room_id,
            "m.room.name",
            "",
            &json!({ "name": name }),
        )
        .await?;
        Ok(())
    }

    pub async fn set_room_topic(&self, room_id: &str, topic: &str) -> Result<()> {
        let client = self.require_client()?;
        ward_matrix::rooms::set_room_state(
            &client.http,
            room_id,
            "m.room.topic",
            "",
            &json!({ "topic": topic }),
        )
        .await?;
        Ok(())
    }

    pub async fn enable_room_encryption(&self, room_id: &str) -> Result<()> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        if let Some(client) = self.client()
            && client.http.access_token().await.is_some()
        {
            ward_matrix::rooms::set_room_state(
                &client.http,
                room_id,
                "m.room.encryption",
                "",
                &json!({ "algorithm": "m.megolm.v1.aes-sha2" }),
            )
            .await?;
        }
        let aid = self.account_id;
        let rid = room_id.to_string();
        core.db
            .run(move |db| {
                let mut row = db.get_matrix_room(aid, &rid)?.unwrap_or(MatrixRoomRow {
                    account_id: aid,
                    room_id: rid.clone(),
                    canonical_alias: String::new(),
                    room_version: String::new(),
                    room_type: String::new(),
                    is_direct: false,
                    prev_batch: String::new(),
                    encrypted: true,
                    encryption_algo: "m.megolm.v1.aes-sha2".to_string(),
                    rotation_ms: 604_800_000,
                    rotation_msgs: 100,
                    join_rule: "invite".to_string(),
                    history_visibility: "shared".to_string(),
                    power_levels_json: "{}".to_string(),
                    tombstone_room_id: String::new(),
                    ..Default::default()
                });
                row.encrypted = true;
                if row.encryption_algo.is_empty() {
                    row.encryption_algo = "m.megolm.v1.aes-sha2".to_string();
                }
                db.upsert_matrix_room(&row)
            })
            .await?;
        if let Some(mut chat) = self.find_room_chat(&core, room_id) {
            if chat.row.encryption != "matrix_e2ee" {
                chat.row.encryption = "matrix_e2ee".to_string();
                let _ = core.chats.save(&chat.row).await;
            }
            core.e2e.refresh(chat.row.id);
        }
        Ok(())
    }

    pub async fn send_file(
        &self,
        chat: &ChatRuntime,
        path: &Path,
        caption: &str,
        encrypted: bool,
    ) -> Result<String> {
        let must_encrypt = encrypted || self.is_room_encrypted(chat).await;
        let client = self.require_client()?;
        let bytes = tokio::fs::read(path)
            .await
            .map_err(|e| CoreError::Other(e.to_string()))?;
        let size = bytes.len() as u64;
        let filename = path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file")
            .to_string();
        let ext = path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();
        let mime = match ext.as_str() {
            "png" => "image/png",
            "jpg" | "jpeg" => "image/jpeg",
            "gif" => "image/gif",
            "webp" => "image/webp",
            "mp4" => "video/mp4",
            "webm" => "video/webm",
            "ogg" | "oga" => "audio/ogg",
            "mp3" => "audio/mpeg",
            "pdf" => "application/pdf",
            _ => "application/octet-stream",
        };
        let msgtype = if mime.starts_with("image/") {
            "m.image"
        } else if mime.starts_with("video/") {
            "m.video"
        } else if mime.starts_with("audio/") {
            "m.audio"
        } else {
            "m.file"
        };
        let content = if must_encrypt {
            if self.crypto().is_none() {
                return Err(CoreError::EncryptionBlocked(
                    "Matrix Megolm crypto account not initialized; refusing plaintext media".into(),
                ));
            }
            let (ciphertext, mut enc_file) = ward_matrix::media::encrypt_attachment(&bytes)?;
            let mxc_url = ward_matrix::media::upload_media(
                &client.http,
                ciphertext,
                "application/octet-stream",
                None,
            )
            .await?;
            enc_file.url = mxc_url;
            let enc_val = serde_json::to_value(&enc_file)
                .map_err(|e| CoreError::Other(format!("encode encrypted file: {e}")))?;
            ward_matrix::messaging::build_media_content(
                msgtype,
                &filename,
                caption,
                mime,
                size,
                None,
                Some(&enc_val),
                false,
            )
        } else {
            let mxc_url =
                ward_matrix::media::upload_media(&client.http, bytes, mime, Some(&filename))
                    .await?;
            ward_matrix::messaging::build_media_content(
                msgtype,
                &filename,
                caption,
                mime,
                size,
                Some(&mxc_url),
                None,
                false,
            )
        };

        self.send_room_event_with_e2ee(&chat.row.jid, "m.room.message", &content, must_encrypt)
            .await
    }

    pub async fn download_media(
        &self,
        mxc_url: &str,
        dest: &Path,
        encrypted_file_json: Option<&str>,
        max_bytes: u64,
    ) -> Result<()> {
        let client = self.require_client()?;
        let mxc = ward_matrix::types::MxcUri::parse(mxc_url)?;
        let (bytes, _) = ward_matrix::media::download_media(&client.http, &mxc).await?;
        if max_bytes > 0 && bytes.len() as u64 > max_bytes {
            return Err(CoreError::Other(format!(
                "Matrix media size {} exceeds limit {}",
                bytes.len(),
                max_bytes
            )));
        }
        let final_bytes = if let Some(enc_json) = encrypted_file_json
            && !enc_json.is_empty()
        {
            let enc_file: ward_matrix::types::EncryptedFile = serde_json::from_str(enc_json)
                .map_err(|e| CoreError::Other(format!("invalid EncryptedFile JSON: {e}")))?;
            ward_matrix::media::decrypt_attachment(&bytes, &enc_file)?
        } else {
            bytes
        };
        if let Some(parent) = dest.parent() {
            tokio::fs::create_dir_all(parent)
                .await
                .map_err(|e| CoreError::Other(e.to_string()))?;
        }
        tokio::fs::write(dest, final_bytes)
            .await
            .map_err(|e| CoreError::Other(e.to_string()))?;
        Ok(())
    }

    pub async fn diagnostics(&self) -> MatrixDiagnostics {
        let Some(core) = self.core() else {
            return MatrixDiagnostics {
                account_id: self.account_id,
                ..Default::default()
            };
        };
        let acc = core.accounts.get(self.account_id);
        let aid = self.account_id;
        let (crypto, olm_cnt, meg_in_cnt, meg_out_cnt) = core
            .db
            .run(move |db| {
                let crypto = db.get_matrix_crypto_account(aid)?;
                let olm_cnt: usize = db
                    .connection()
                    .query_row(
                        "SELECT COUNT(*) FROM matrix_olm_sessions WHERE account_id = ?1",
                        [aid],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap_or(0) as usize;
                let meg_in_cnt: usize = db
                    .connection()
                    .query_row(
                        "SELECT COUNT(*) FROM matrix_megolm_inbound WHERE account_id = ?1",
                        [aid],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap_or(0) as usize;
                let meg_out_cnt: usize = db
                    .connection()
                    .query_row(
                        "SELECT COUNT(*) FROM matrix_megolm_outbound WHERE account_id = ?1",
                        [aid],
                        |r| r.get::<_, i64>(0),
                    )
                    .unwrap_or(0) as usize;
                Ok((crypto, olm_cnt, meg_in_cnt, meg_out_cnt))
            })
            .await
            .unwrap_or((None, 0, 0, 0));

        let (user_id, homeserver_url, device_id, sync_token, sliding_sync_pos) = acc
            .map(|a| {
                (
                    a.row.jid,
                    a.row.homeserver_url,
                    a.row.matrix_device_id,
                    a.row.sync_token,
                    a.row.sliding_sync_pos,
                )
            })
            .unwrap_or_default();

        MatrixDiagnostics {
            account_id: self.account_id,
            user_id,
            homeserver_url,
            device_id,
            has_crypto_account: crypto.is_some(),
            cross_signing_ready: crypto
                .as_ref()
                .is_some_and(|c| !c.cross_signing_json.is_empty() && c.cross_signing_json != "{}"),
            backup_version: crypto.map(|c| c.backup_version).unwrap_or_default(),
            olm_sessions: olm_cnt,
            megolm_inbound: meg_in_cnt,
            megolm_outbound: meg_out_cnt,
            sync_token,
            sliding_sync_pos,
        }
    }

    // -----------------------------------------------------------------------
    // Server Administration (Synapse Admin / Conduwuit #admins: / CS API)
    // -----------------------------------------------------------------------

    pub async fn detect_admin_capabilities(&self) -> Result<AdminCapabilities> {
        let client = self.require_client()?;
        let own_uid = self.own_user_id();
        let server = own_uid
            .as_deref()
            .and_then(ward_matrix::admin::server_name_from_user_id)
            .map(str::to_string);
        Ok(ward_matrix::admin::detect_admin_capabilities(
            &client.http,
            server.as_deref(),
            own_uid.as_deref(),
        )
        .await)
    }

    pub async fn synapse_list_registration_tokens(
        &self,
        valid_only: Option<bool>,
    ) -> Result<RegistrationTokensResponse> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::list_registration_tokens(&client.http, valid_only).await?)
    }

    pub async fn synapse_create_registration_token(
        &self,
        req: &CreateRegistrationTokenRequest,
    ) -> Result<RegistrationToken> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::create_registration_token(&client.http, req).await?)
    }

    pub async fn synapse_delete_registration_token(&self, token: &str) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::delete_registration_token(&client.http, token).await?)
    }

    pub async fn synapse_list_users(
        &self,
        search: Option<&str>,
        limit: Option<u32>,
        from: Option<&str>,
        guests: Option<bool>,
        deactivated: Option<bool>,
    ) -> Result<SynapseUsersResponse> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::list_users(
            &client.http,
            search,
            limit,
            from,
            guests,
            deactivated,
        )
        .await?)
    }

    pub async fn synapse_get_user(&self, user_id: &str) -> Result<serde_json::Value> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::get_user(&client.http, user_id).await?)
    }

    pub async fn synapse_upsert_user(
        &self,
        user_id: &str,
        req: &UpsertSynapseUserRequest,
    ) -> Result<serde_json::Value> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::upsert_user(&client.http, user_id, req).await?)
    }

    pub async fn synapse_deactivate_user(&self, user_id: &str, erase: bool) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::deactivate_user(&client.http, user_id, erase).await?)
    }

    pub async fn synapse_reset_password(
        &self,
        user_id: &str,
        new_password: &str,
        logout_devices: bool,
    ) -> Result<()> {
        let client = self.require_client()?;
        Ok(
            ward_matrix::admin::reset_password(&client.http, user_id, new_password, logout_devices)
                .await?,
        )
    }

    pub async fn synapse_list_rooms(
        &self,
        search_term: Option<&str>,
        limit: Option<u32>,
        from: Option<&str>,
    ) -> Result<SynapseRoomsResponse> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::list_rooms(&client.http, search_term, limit, from).await?)
    }

    pub async fn synapse_delete_room(
        &self,
        room_id: &str,
        req: &DeleteRoomRequest,
    ) -> Result<serde_json::Value> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::delete_room(&client.http, room_id, req).await?)
    }

    pub async fn synapse_make_room_admin(&self, room_id: &str, user_id: &str) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::make_room_admin(&client.http, room_id, user_id).await?)
    }

    pub async fn synapse_send_server_notice(&self, user_id: &str, body: &str) -> Result<String> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::send_server_notice(&client.http, user_id, body, None).await?)
    }

    pub async fn synapse_list_federation_destinations(
        &self,
        limit: Option<u32>,
        from: Option<&str>,
    ) -> Result<FederationDestinationsResponse> {
        let client = self.require_client()?;
        Ok(
            ward_matrix::admin::list_federation_destinations(&client.http, limit, from).await?,
        )
    }

    pub async fn synapse_purge_media_cache(
        &self,
        before_ts_ms: u64,
    ) -> Result<PurgeMediaCacheResponse> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::purge_media_cache(&client.http, before_ts_ms).await?)
    }

    pub async fn send_admin_room_command(
        &self,
        admin_room_id: &str,
        command: &str,
    ) -> Result<AdminRoomCommandResult> {
        let client = self.require_client()?;
        let own_uid = self.own_user_id();
        Ok(ward_matrix::admin::send_admin_room_command(
            &client.http,
            admin_room_id,
            command,
            own_uid.as_deref(),
            5000,
        )
        .await?)
    }

    pub async fn whois(&self, user_id: &str) -> Result<WhoisResponse> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::whois(&client.http, user_id).await?)
    }

    // -----------------------------------------------------------------------
    // Device Management / Ignored Users / Spaces / Saved Messages / Invites
    // -----------------------------------------------------------------------

    pub async fn list_devices(&self) -> Result<Vec<DeviceInfo>> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::list_devices(&client.http).await?)
    }

    pub async fn rename_device(&self, device_id: &str, display_name: &str) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::rename_device(&client.http, device_id, display_name).await?)
    }

    pub async fn delete_devices(
        &self,
        device_ids: &[String],
        auth_payload: Option<serde_json::Value>,
    ) -> Result<Option<UiaaSession>> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::delete_devices(&client.http, device_ids, auth_payload).await?)
    }

    pub async fn logout_device(&self, all_devices: bool) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::logout_device(&client.http, all_devices).await?)
    }

    pub async fn get_ignored_users(&self) -> Result<Vec<String>> {
        let client = self.require_client()?;
        let own_uid = self.require_own_user_id()?;
        Ok(ward_matrix::admin::get_ignored_users(&client.http, &own_uid).await?)
    }

    pub async fn set_ignored_users(&self, user_ids: &[String]) -> Result<()> {
        let client = self.require_client()?;
        let own_uid = self.require_own_user_id()?;
        Ok(ward_matrix::admin::set_ignored_users(&client.http, &own_uid, user_ids).await?)
    }

    pub async fn add_space_child(
        &self,
        space_id: &str,
        child_room_id: &str,
        via: &[String],
        order: Option<&str>,
        suggested: bool,
    ) -> Result<String> {
        let client = self.require_client()?;
        Ok(ward_matrix::admin::add_space_child(
            &client.http,
            space_id,
            child_room_id,
            via,
            order,
            suggested,
        )
        .await?)
    }

    pub async fn remove_space_child(&self, space_id: &str, child_room_id: &str) -> Result<String> {
        let client = self.require_client()?;
        Ok(
            ward_matrix::admin::remove_space_child(&client.http, space_id, child_room_id)
                .await?,
        )
    }

    pub async fn get_or_create_saved_messages_room(&self) -> Result<String> {
        let client = self.require_client()?;
        let own_uid = self.require_own_user_id()?;
        let encrypted = self
            .core()
            .map(|c| c.effective_matrix_encrypt_new_rooms(self.account_id))
            .unwrap_or(true);
        let room_id = ward_matrix::admin::get_or_create_saved_messages_room(
            &client.http,
            &own_uid,
            encrypted,
        )
        .await?;
        if let Some(core) = self.core() {
            let mut chat = core
                .chats
                .get_or_create(
                    self.account_id,
                    &room_id,
                    "groupchat",
                    "Saved Messages",
                    true,
                    false,
                )
                .await?;
            if chat.row.is_request || !chat.row.open || (encrypted && chat.row.encryption != "matrix_e2ee") {
                chat.row.is_request = false;
                chat.row.open = true;
                if encrypted {
                    chat.row.encryption = "matrix_e2ee".to_string();
                }
                let _ = core.chats.save(&chat.row).await;
            }
        }
        Ok(room_id)
    }

    pub async fn accept_room_invite(&self, room_id: &str) -> Result<String> {
        let joined_id = self.join_room(room_id).await?;
        if let Some(core) = self.core() {
            if let Some(mut chat) = core
                .chats
                .find(self.account_id, room_id, "groupchat")
                .or_else(|| core.chats.find(self.account_id, room_id, "chat"))
            {
                chat.row.is_request = false;
                chat.row.open = true;
                let _ = core.chats.save(&chat.row).await;
            }
            let _ = core.requests.remove(self.account_id, room_id).await;
        }
        Ok(joined_id)
    }

    pub async fn decline_room_invite(&self, room_id: &str) -> Result<()> {
        self.leave_room(room_id).await?;
        if let Some(core) = self.core() {
            if let Some(chat) = self.find_room_chat(&core, room_id) {
                let _ = core.chats.delete_chat(chat.row.id).await;
            }
            let _ = core.requests.remove(self.account_id, room_id).await;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // DB Helpers for Polls & Threads
    // -----------------------------------------------------------------------

    fn compute_poll_tally_from_rows(
        spec: &ward_matrix::messaging::PollSpec,
        votes: &[MatrixPollVoteRow],
    ) -> ward_matrix::messaging::PollTally {
        let events: Vec<MatrixEvent> = votes
            .iter()
            .map(|v| {
                let is_end = v.answers_json.trim() == r#"{"end":true}"#;
                let content = if is_end {
                    json!({
                        "org.matrix.msc3381.poll.end": {},
                        "m.relates_to": {
                            "rel_type": "m.reference",
                            "event_id": v.poll_event_id,
                        }
                    })
                } else {
                    let answers: Value =
                        serde_json::from_str(&v.answers_json).unwrap_or_else(|_| json!([]));
                    json!({
                        "org.matrix.msc3381.poll.response": {
                            "answers": answers,
                        },
                        "m.relates_to": {
                            "rel_type": "m.reference",
                            "event_id": v.poll_event_id,
                        }
                    })
                };
                MatrixEvent {
                    event_type: if is_end {
                        "org.matrix.msc3381.poll.end".to_string()
                    } else {
                        "org.matrix.msc3381.poll.response".to_string()
                    },
                    content,
                    event_id: None,
                    sender: Some(v.sender.clone()),
                    origin_server_ts: Some(v.timestamp.max(0) as u64),
                    state_key: None,
                    room_id: None,
                    unsigned: None,
                    redacts: None,
                }
            })
            .collect();
        ward_matrix::messaging::PollTally::tally(spec, &events)
    }

    fn poll_spec_from_message_extra(
        poll_event_id: &str,
        extra: &Value,
    ) -> Option<ward_matrix::messaging::PollSpec> {
        let poll = extra.get("poll")?;
        if let Some(raw) = poll.get("raw") {
            let ev = MatrixEvent {
                event_type: "org.matrix.msc3381.poll.start".to_string(),
                content: raw.clone(),
                event_id: Some(poll_event_id.to_string()),
                sender: None,
                origin_server_ts: None,
                state_key: None,
                room_id: None,
                unsigned: None,
                redacts: None,
            };
            if let Some(spec) = ward_matrix::messaging::PollSpec::from_event(&ev) {
                return Some(spec);
            }
        }
        let question = poll["question"].as_str().unwrap_or_default().to_string();
        let kind = match poll["kind"].as_str() {
            Some("undisclosed") => ward_matrix::types::PollKind::Undisclosed,
            _ => ward_matrix::types::PollKind::Disclosed,
        };
        let max_selections = poll["max_selections"].as_u64().unwrap_or(1).max(1) as u32;
        let answers = poll["answers"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|a| {
                        Some(ward_matrix::types::PollAnswer {
                            id: a["id"].as_str()?.to_string(),
                            text: a["text"].as_str().unwrap_or_default().to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(ward_matrix::messaging::PollSpec {
            poll_event_id: poll_event_id.to_string(),
            question,
            kind,
            max_selections,
            answers,
        })
    }

    fn refresh_poll_message_extra_in_db(
        db: &ward_storage::Database,
        chat_id: i64,
        poll_event_id: &str,
    ) -> ward_storage::Result<Option<ward_storage::MessageRow>> {
        let Some(msg) = db.find_message_by_ref(chat_id, poll_event_id, None, None)? else {
            return Ok(None);
        };
        let Some(spec) = Self::poll_spec_from_message_extra(poll_event_id, &msg.extra) else {
            return Ok(None);
        };
        let votes = db.list_matrix_poll_votes(chat_id, poll_event_id)?;
        let tally = Self::compute_poll_tally_from_rows(&spec, &votes);
        let mut new_extra = msg.extra.clone();
        if let Some(poll_obj) = new_extra.get_mut("poll").and_then(|v| v.as_object_mut()) {
            poll_obj.insert("closed".to_string(), json!(tally.closed));
            poll_obj.insert(
                "tally".to_string(),
                json!({
                    "closed": tally.closed,
                    "closed_ts": tally.closed_ts,
                    "total_voters": tally.total_voters,
                    "counts": tally.visible_counts(),
                    "voter_selections": tally.voter_selections,
                }),
            );
        }
        let extra_json = new_extra.to_string();
        db.connection().execute(
            "UPDATE messages SET extra = ?1 WHERE id = ?2",
            (&extra_json, msg.id),
        )?;
        db.get_message(msg.id)
    }

    fn refresh_thread_reply_count_in_db(
        db: &ward_storage::Database,
        chat_id: i64,
        thread_root_id: &str,
    ) -> ward_storage::Result<Option<ward_storage::MessageRow>> {
        let Some(msg) = db.find_message_by_ref(chat_id, thread_root_id, None, None)? else {
            return Ok(None);
        };
        let count: i64 = db
            .connection()
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE chat_id = ?1 AND thread_root_id = ?2 AND retracted = 0",
                (chat_id, thread_root_id),
                |r| r.get(0),
            )
            .unwrap_or(0);
        let mut new_extra = msg.extra.clone();
        if !new_extra.is_object() {
            new_extra = json!({});
        }
        new_extra["thread_reply_count"] = json!(count);
        let extra_json = new_extra.to_string();
        db.connection().execute(
            "UPDATE messages SET extra = ?1 WHERE id = ?2",
            (&extra_json, msg.id),
        )?;
        db.get_message(msg.id)
    }

    // -----------------------------------------------------------------------
    // Direct Messaging (`m.direct`)
    // -----------------------------------------------------------------------

    /// Mark or unmark a room as a DM in `m.direct` account data, `matrix_rooms.is_direct`, and `chats.chat_type`.
    pub async fn set_room_is_direct(
        &self,
        room_id: &str,
        peer_user_id: Option<&str>,
        is_direct: bool,
    ) -> Result<()> {
        let client = self.require_client()?;
        let own_uid = self.require_own_user_id()?;
        let core = self
            .core()
            .ok_or_else(|| CoreError::Other("core dropped".into()))?;

        let mut direct_map: Value =
            ward_matrix::rooms::get_account_data(&client.http, &own_uid, "m.direct")
                .await
                .unwrap_or_else(|_| json!({}));
        if !direct_map.is_object() {
            direct_map = json!({});
        }

        let target_peer = peer_user_id
            .map(str::to_string)
            .or_else(|| {
                self.members_for_room(room_id)
                    .into_iter()
                    .find(|m| m.real_jid != own_uid)
                    .map(|m| m.real_jid)
            });

        if let Some(obj) = direct_map.as_object_mut() {
            if is_direct {
                if let Some(peer) = target_peer {
                    let arr = obj.entry(peer).or_insert_with(|| json!([]));
                    if let Some(list) = arr.as_array_mut()
                        && !list.iter().any(|v| v.as_str() == Some(room_id))
                    {
                        list.push(json!(room_id));
                    }
                }
            } else {
                for (_uid, val) in obj.iter_mut() {
                    if let Some(list) = val.as_array_mut() {
                        list.retain(|v| v.as_str() != Some(room_id));
                    }
                }
            }
        }

        ward_matrix::rooms::set_account_data(&client.http, &own_uid, "m.direct", &direct_map)
            .await?;

        let aid = self.account_id;
        let rid = room_id.to_string();
        let row_data = MatrixAccountDataRow {
            account_id: aid,
            room_id: String::new(),
            event_type: "m.direct".to_string(),
            content_json: direct_map.to_string(),
        };
        core.db
            .run(move |db| {
                db.upsert_matrix_account_data(&row_data)?;
                if let Some(mut r) = db.get_matrix_room(aid, &rid)? {
                    r.is_direct = is_direct;
                    db.upsert_matrix_room(&r)?;
                }
                Ok(())
            })
            .await?;

        if let Some(chat) = self.find_room_chat(&core, room_id)
            && !core.chats.is_saved_messages(&chat)
        {
            let target_type = if is_direct { "dm" } else { "groupchat" };
            core.chats.set_chat_type(chat.row.id, target_type).await?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Polls (MSC3381)
    // -----------------------------------------------------------------------

    pub async fn send_poll_start(
        &self,
        chat: &ChatRuntime,
        question: &str,
        answers: &[(String, String)],
        disclosed: bool,
        max_selections: u32,
        encrypted: bool,
    ) -> Result<String> {
        let must_encrypt = encrypted || self.is_room_encrypted(chat).await;
        let poll_answers: Vec<ward_matrix::types::PollAnswer> = answers
            .iter()
            .map(|(id, text)| ward_matrix::types::PollAnswer {
                id: id.clone(),
                text: text.clone(),
            })
            .collect();
        let kind = if disclosed {
            ward_matrix::types::PollKind::Disclosed
        } else {
            ward_matrix::types::PollKind::Undisclosed
        };
        let content = ward_matrix::messaging::build_poll_start_content(
            question,
            &poll_answers,
            kind,
            max_selections.max(1),
        );
        self.send_room_event_with_e2ee(
            &chat.row.jid,
            "org.matrix.msc3381.poll.start",
            &content,
            must_encrypt,
        )
        .await
    }

    pub async fn send_poll_response(
        &self,
        chat: &ChatRuntime,
        poll_event_id: &str,
        answer_ids: &[String],
        encrypted: bool,
    ) -> Result<String> {
        let must_encrypt = encrypted || self.is_room_encrypted(chat).await;
        let content =
            ward_matrix::messaging::build_poll_response_content(poll_event_id, answer_ids);
        let ev_id = self
            .send_room_event_with_e2ee(
                &chat.row.jid,
                "org.matrix.msc3381.poll.response",
                &content,
                must_encrypt,
            )
            .await?;

        if let Some(core) = self.core()
            && let Some(own_uid) = self.own_user_id()
        {
            let vote = MatrixPollVoteRow {
                chat_id: chat.row.id,
                poll_event_id: poll_event_id.to_string(),
                sender: own_uid,
                answers_json: serde_json::to_string(answer_ids).unwrap_or_else(|_| "[]".into()),
                timestamp: ward_storage::util::now_ms(),
            };
            let cid = chat.row.id;
            let pid = poll_event_id.to_string();
            if let Ok(Some(row)) = core
                .db
                .run(move |db| {
                    db.upsert_matrix_poll_vote(&vote)?;
                    Self::refresh_poll_message_extra_in_db(db, cid, &pid)
                })
                .await
            {
                core.emit(CoreEvent::MessageUpdated(row));
            }
        }
        Ok(ev_id)
    }

    pub async fn send_poll_end(
        &self,
        chat: &ChatRuntime,
        poll_event_id: &str,
        text: &str,
        encrypted: bool,
    ) -> Result<String> {
        let must_encrypt = encrypted || self.is_room_encrypted(chat).await;
        let content = ward_matrix::messaging::build_poll_end_content(poll_event_id, text);
        let ev_id = self
            .send_room_event_with_e2ee(
                &chat.row.jid,
                "org.matrix.msc3381.poll.end",
                &content,
                must_encrypt,
            )
            .await?;

        if let Some(core) = self.core()
            && let Some(own_uid) = self.own_user_id()
        {
            let vote = MatrixPollVoteRow {
                chat_id: chat.row.id,
                poll_event_id: poll_event_id.to_string(),
                sender: own_uid,
                answers_json: r#"{"end":true}"#.to_string(),
                timestamp: ward_storage::util::now_ms(),
            };
            let cid = chat.row.id;
            let pid = poll_event_id.to_string();
            if let Ok(Some(row)) = core
                .db
                .run(move |db| {
                    db.upsert_matrix_poll_vote(&vote)?;
                    Self::refresh_poll_message_extra_in_db(db, cid, &pid)
                })
                .await
            {
                core.emit(CoreEvent::MessageUpdated(row));
            }
        }
        Ok(ev_id)
    }

    pub async fn get_poll_tally(
        &self,
        chat_id: i64,
        poll_event_id: &str,
    ) -> Result<Option<ward_matrix::messaging::PollTally>> {
        let core = self
            .core()
            .ok_or_else(|| CoreError::Other("core dropped".into()))?;
        let pid = poll_event_id.to_string();
        core.db
            .run(move |db| {
                let Some(msg) = db.find_message_by_ref(chat_id, &pid, None, None)? else {
                    return Ok(None);
                };
                let Some(spec) = Self::poll_spec_from_message_extra(&pid, &msg.extra) else {
                    return Ok(None);
                };
                let votes = db.list_matrix_poll_votes(chat_id, &pid)?;
                Ok(Some(Self::compute_poll_tally_from_rows(&spec, &votes)))
            })
            .await
            .map_err(CoreError::from)
    }

    // -----------------------------------------------------------------------
    // Threads (MSC3440)
    // -----------------------------------------------------------------------

    pub async fn fetch_room_threads(
        &self,
        room_id: &str,
        from: Option<&str>,
        limit: u32,
    ) -> Result<Vec<MatrixEvent>> {
        let client = self.require_client()?;
        let resp =
            ward_matrix::messaging::get_threads(&client.http, room_id, from, limit).await?;
        if let Some(core) = self.core()
            && let Some(chat) = self.find_room_chat(&core, room_id)
        {
            for ev in &resp.chunk {
                let _ = self.ingest_timeline_event(&chat, ev, false).await;
                if let Some(ev_id) = ev.event_id.as_deref()
                    && let Ok(rels) = ward_matrix::messaging::get_relations(
                        &client.http,
                        room_id,
                        ev_id,
                        Some("m.thread"),
                        None,
                        50,
                    )
                    .await
                {
                    for rel_ev in &rels.chunk {
                        let _ = self.ingest_timeline_event(&chat, rel_ev, false).await;
                    }
                }
            }
        }
        Ok(resp.chunk)
    }

    pub async fn mark_thread_read(
        &self,
        room_id: &str,
        event_id: &str,
        thread_id: Option<&str>,
    ) -> Result<()> {
        let client = self.require_client()?;
        ward_matrix::messaging::send_read_receipt(
            &client.http,
            room_id,
            event_id,
            "m.read",
            thread_id,
        )
        .await?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // Pinned Events & Tombstone / Upgrade
    // -----------------------------------------------------------------------

    pub async fn get_pinned_events(&self, room_id: &str) -> Result<Vec<String>> {
        if let Some(core) = self.core() {
            let aid = self.account_id;
            let rid = room_id.to_string();
            if let Ok(Some(row)) = core
                .db
                .run(move |db| db.get_matrix_room(aid, &rid))
                .await
                && let Ok(list) = serde_json::from_str::<Vec<String>>(&row.pinned_event_ids_json)
                && !list.is_empty()
            {
                return Ok(list);
            }
        }
        let client = self.require_client()?;
        let val = ward_matrix::rooms::get_room_state_event(
            &client.http,
            room_id,
            "m.room.pinned_events",
            "",
        )
        .await
        .unwrap_or_else(|_| json!({ "pinned": [] }));
        let list: Vec<String> = val["pinned"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        Ok(list)
    }

    pub async fn pin_event(&self, room_id: &str, event_id: &str) -> Result<Vec<String>> {
        let client = self.require_client()?;
        let mut pinned = self.get_pinned_events(room_id).await.unwrap_or_default();
        if !pinned.iter().any(|id| id == event_id) {
            pinned.push(event_id.to_string());
        }
        ward_matrix::rooms::set_pinned_events(&client.http, room_id, &pinned).await?;
        if let Some(core) = self.core() {
            let aid = self.account_id;
            let rid = room_id.to_string();
            let pj = serde_json::to_string(&pinned).unwrap_or_else(|_| "[]".into());
            let _ = core
                .db
                .run(move |db| db.set_matrix_room_pinned_events(aid, &rid, &pj))
                .await;
        }
        Ok(pinned)
    }

    pub async fn unpin_event(&self, room_id: &str, event_id: &str) -> Result<Vec<String>> {
        let client = self.require_client()?;
        let mut pinned = self.get_pinned_events(room_id).await.unwrap_or_default();
        pinned.retain(|id| id != event_id);
        ward_matrix::rooms::set_pinned_events(&client.http, room_id, &pinned).await?;
        if let Some(core) = self.core() {
            let aid = self.account_id;
            let rid = room_id.to_string();
            let pj = serde_json::to_string(&pinned).unwrap_or_else(|_| "[]".into());
            let _ = core
                .db
                .run(move |db| db.set_matrix_room_pinned_events(aid, &rid, &pj))
                .await;
        }
        Ok(pinned)
    }

    // -----------------------------------------------------------------------
    // Room Settings & Moderation Parity
    // -----------------------------------------------------------------------

    pub async fn update_power_levels<F>(&self, room_id: &str, f: F) -> Result<String>
    where
        F: FnOnce(&mut Value),
    {
        let client = self.require_client()?;
        let ev_id = ward_matrix::rooms::update_power_levels(&client.http, room_id, f).await?;
        if let Ok(updated_pl) = ward_matrix::rooms::get_room_state_event(
            &client.http,
            room_id,
            "m.room.power_levels",
            "",
        )
        .await
            && let Some(core) = self.core()
        {
            let aid = self.account_id;
            let rid = room_id.to_string();
            let pl_json = updated_pl.to_string();
            let _ = core
                .db
                .run(move |db| {
                    if let Some(mut r) = db.get_matrix_room(aid, &rid)? {
                        r.power_levels_json = pl_json;
                        db.upsert_matrix_room(&r)?;
                    }
                    Ok(())
                })
                .await;
        }
        Ok(ev_id)
    }

    pub async fn set_room_avatar(&self, room_id: &str, mxc_url: Option<&str>) -> Result<String> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::set_room_avatar(&client.http, room_id, mxc_url).await?)
    }

    pub async fn set_join_rules(
        &self,
        room_id: &str,
        rule: ward_matrix::rooms::JoinRule,
        allow: Vec<ward_matrix::rooms::JoinAllowRule>,
    ) -> Result<String> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::set_join_rules(&client.http, room_id, rule, &allow).await?)
    }

    pub async fn set_history_visibility(
        &self,
        room_id: &str,
        visibility: ward_matrix::rooms::HistoryVisibility,
    ) -> Result<String> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::set_history_visibility(&client.http, room_id, visibility).await?)
    }

    pub async fn set_guest_access(
        &self,
        room_id: &str,
        access: ward_matrix::rooms::GuestAccess,
    ) -> Result<String> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::set_guest_access(&client.http, room_id, access).await?)
    }

    pub async fn put_room_alias(&self, room_alias: &str, room_id: &str) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::put_room_alias(&client.http, room_alias, room_id).await?)
    }

    pub async fn delete_room_alias(&self, room_alias: &str) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::delete_room_alias(&client.http, room_alias).await?)
    }

    pub async fn set_canonical_and_alt_aliases(
        &self,
        room_id: &str,
        canonical: Option<&str>,
        alt_aliases: &[String],
    ) -> Result<String> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::set_canonical_and_alt_aliases(
            &client.http,
            room_id,
            canonical,
            alt_aliases,
        )
        .await?)
    }

    pub async fn get_room_directory_visibility(
        &self,
        room_id: &str,
    ) -> Result<ward_matrix::rooms::DirectoryVisibility> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::get_room_directory_visibility(&client.http, room_id).await?)
    }

    pub async fn set_room_directory_visibility(
        &self,
        room_id: &str,
        visibility: ward_matrix::rooms::DirectoryVisibility,
    ) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::set_room_directory_visibility(&client.http, room_id, visibility).await?)
    }

    pub async fn get_banned_members(&self, room_id: &str) -> Result<Vec<MatrixEvent>> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::get_banned_members(&client.http, room_id).await?)
    }

    pub async fn get_knocking_members(&self, room_id: &str) -> Result<Vec<MatrixEvent>> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::get_knocking_members(&client.http, room_id).await?)
    }

    pub async fn set_server_acl(
        &self,
        room_id: &str,
        allow: &[String],
        deny: &[String],
        allow_ip_literals: bool,
    ) -> Result<String> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::set_server_acl(
            &client.http,
            room_id,
            allow,
            deny,
            allow_ip_literals,
        )
        .await?)
    }

    pub async fn set_room_member_profile(
        &self,
        room_id: &str,
        displayname: Option<&str>,
        avatar_url: Option<&str>,
    ) -> Result<String> {
        let client = self.require_client()?;
        let own_uid = self.require_own_user_id()?;
        Ok(ward_matrix::rooms::set_room_member_profile(
            &client.http,
            room_id,
            &own_uid,
            displayname,
            avatar_url,
        )
        .await?)
    }

    pub async fn forget_room(&self, room_id: &str) -> Result<()> {
        let client = self.require_client()?;
        ward_matrix::rooms::forget_room(&client.http, room_id).await?;
        if let Some(core) = self.core()
            && let Some(chat) = self.find_room_chat(&core, room_id)
        {
            let _ = core.chats.delete_chat(chat.row.id).await;
        }
        Ok(())
    }

    pub async fn peek_room_state(&self, room_id: &str) -> Result<Vec<MatrixEvent>> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::peek_room_state(&client.http, room_id).await?)
    }

    pub async fn peek_room_messages(
        &self,
        room_id: &str,
        from: Option<&str>,
        to: Option<&str>,
        dir: &str,
        limit: Option<u32>,
        filter: Option<&str>,
    ) -> Result<ward_matrix::rooms::RoomMessagesResponse> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::peek_room_messages(
            &client.http,
            room_id,
            from,
            to,
            dir,
            limit,
            filter,
        )
        .await?)
    }

    // -----------------------------------------------------------------------
    // Read Receipts, Markers, Tags, Push Rules, Emotes, Widgets
    // -----------------------------------------------------------------------

    pub async fn get_read_receipts(&self, chat_id: i64) -> Result<Vec<MatrixReadReceiptRow>> {
        let core = self
            .core()
            .ok_or_else(|| CoreError::Other("core dropped".into()))?;
        Ok(core
            .db
            .run(move |db| db.list_matrix_read_receipts(chat_id))
            .await?)
    }

    pub async fn send_read_receipt(
        &self,
        room_id: &str,
        event_id: &str,
        private: bool,
        thread_id: Option<&str>,
    ) -> Result<()> {
        let client = self.require_client()?;
        let rtype = if private { "m.read.private" } else { "m.read" };
        ward_matrix::messaging::send_read_receipt(
            &client.http,
            room_id,
            event_id,
            rtype,
            thread_id,
        )
        .await?;
        Ok(())
    }

    pub async fn set_fully_read(
        &self,
        room_id: &str,
        fully_read_event_id: &str,
        read_receipt_event_id: Option<&str>,
    ) -> Result<()> {
        let client = self.require_client()?;
        ward_matrix::messaging::set_fully_read_marker(
            &client.http,
            room_id,
            fully_read_event_id,
            read_receipt_event_id,
        )
        .await?;
        if let Some(core) = self.core() {
            let aid = self.account_id;
            let rid = room_id.to_string();
            let eid = fully_read_event_id.to_string();
            let _ = core
                .db
                .run(move |db| db.set_matrix_room_fully_read(aid, &rid, &eid))
                .await;
        }
        Ok(())
    }

    pub async fn set_marked_unread(&self, room_id: &str, unread: bool) -> Result<()> {
        let client = self.require_client()?;
        let own_uid = self.require_own_user_id()?;
        ward_matrix::rooms::set_marked_unread(&client.http, room_id, &own_uid, unread).await?;
        if let Some(core) = self.core() {
            let aid = self.account_id;
            let rid = room_id.to_string();
            let _ = core
                .db
                .run(move |db| db.set_matrix_room_marked_unread(aid, &rid, unread))
                .await;
        }
        Ok(())
    }

    pub async fn put_room_tag(
        &self,
        room_id: &str,
        tag: &str,
        order: Option<f64>,
    ) -> Result<()> {
        let client = self.require_client()?;
        let own_uid = self.require_own_user_id()?;
        ward_matrix::rooms::put_room_tag(&client.http, &own_uid, room_id, tag, order).await?;
        if tag == "m.favourite"
            && let Some(core) = self.core()
            && let Some(mut chat) = self.find_room_chat(&core, room_id)
            && !chat.row.pinned
        {
            chat.row.pinned = true;
            let _ = core.chats.save(&chat.row).await;
        }
        Ok(())
    }

    pub async fn delete_room_tag(&self, room_id: &str, tag: &str) -> Result<()> {
        let client = self.require_client()?;
        let own_uid = self.require_own_user_id()?;
        ward_matrix::rooms::delete_room_tag(&client.http, &own_uid, room_id, tag).await?;
        if tag == "m.favourite"
            && let Some(core) = self.core()
            && let Some(mut chat) = self.find_room_chat(&core, room_id)
            && chat.row.pinned
        {
            chat.row.pinned = false;
            let _ = core.chats.save(&chat.row).await;
        }
        Ok(())
    }

    pub async fn get_push_rules(&self) -> Result<ward_matrix::push_rules::PushRulesResponse> {
        let client = self.require_client()?;
        Ok(ward_matrix::push_rules::get_push_rules(&client.http).await?)
    }

    pub async fn set_room_notification_level(
        &self,
        room_id: &str,
        level: ward_matrix::push_rules::RoomNotificationLevel,
    ) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::push_rules::set_room_notification_level(
            &client.http,
            room_id,
            level,
        )
        .await?)
    }

    pub async fn set_keyword_push_rule(
        &self,
        keyword: &str,
        notify: bool,
        highlight: bool,
    ) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::push_rules::set_keyword_push_rule(
            &client.http,
            keyword,
            notify,
            highlight,
        )
        .await?)
    }

    pub async fn delete_keyword_push_rule(&self, keyword: &str) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::push_rules::delete_keyword_push_rule(&client.http, keyword).await?)
    }

    pub async fn get_user_emotes(&self) -> Result<ward_matrix::emotes::EmotePackContent> {
        let client = self.require_client()?;
        let own_uid = self.require_own_user_id()?;
        Ok(ward_matrix::emotes::get_user_emotes(&client.http, &own_uid).await?)
    }

    pub async fn set_user_emotes(
        &self,
        pack: &ward_matrix::emotes::EmotePackContent,
    ) -> Result<()> {
        let client = self.require_client()?;
        let own_uid = self.require_own_user_id()?;
        Ok(ward_matrix::emotes::set_user_emotes(&client.http, &own_uid, pack).await?)
    }

    pub async fn get_room_emotes(
        &self,
        room_id: &str,
        state_key: &str,
    ) -> Result<ward_matrix::emotes::EmotePackContent> {
        let client = self.require_client()?;
        Ok(ward_matrix::emotes::get_room_emotes(&client.http, room_id, state_key).await?)
    }

    pub async fn set_room_emotes(
        &self,
        room_id: &str,
        state_key: &str,
        pack: &ward_matrix::emotes::EmotePackContent,
    ) -> Result<String> {
        let client = self.require_client()?;
        Ok(ward_matrix::emotes::set_room_emotes(&client.http, room_id, state_key, pack).await?)
    }

    pub async fn list_room_widgets(&self, chat_id: i64) -> Result<Vec<MatrixWidgetRow>> {
        let core = self
            .core()
            .ok_or_else(|| CoreError::Other("core dropped".into()))?;
        Ok(core
            .db
            .run(move |db| db.list_matrix_widgets(chat_id))
            .await?)
    }

    pub async fn set_room_widget(
        &self,
        room_id: &str,
        widget: &ward_matrix::widgets::WidgetInfo,
        legacy_type: bool,
    ) -> Result<String> {
        let client = self.require_client()?;
        Ok(ward_matrix::widgets::set_room_widget(&client.http, room_id, widget, legacy_type).await?)
    }

    pub async fn remove_room_widget(
        &self,
        room_id: &str,
        widget_id: &str,
        legacy_type: bool,
    ) -> Result<String> {
        let client = self.require_client()?;
        Ok(ward_matrix::widgets::remove_room_widget(
            &client.http,
            room_id,
            widget_id,
            legacy_type,
        )
        .await?)
    }

    // -----------------------------------------------------------------------
    // Event Fetch, Edit History, Search, Context, Previews, Location/Sticker
    // -----------------------------------------------------------------------

    pub async fn fetch_room_event(&self, room_id: &str, event_id: &str) -> Result<MatrixEvent> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::get_room_event(&client.http, room_id, event_id).await?)
    }

    pub async fn fetch_room_event_into_chat(
        &self,
        room_id: &str,
        event_id: &str,
    ) -> Result<Option<MatrixEvent>> {
        let ev = self.fetch_room_event(room_id, event_id).await?;
        if let Some(core) = self.core()
            && let Some(chat) = self.find_room_chat(&core, room_id)
        {
            let _ = Box::pin(self.ingest_timeline_event(&chat, &ev, false)).await;
        }
        Ok(Some(ev))
    }

    pub async fn get_edit_history(
        &self,
        room_id: &str,
        event_id: &str,
        from: Option<&str>,
        limit: u32,
    ) -> Result<ward_matrix::messaging::RelationsResponse> {
        let client = self.require_client()?;
        Ok(ward_matrix::messaging::get_edit_history(
            &client.http,
            room_id,
            event_id,
            from,
            limit,
        )
        .await?)
    }

    pub async fn search_room_events(
        &self,
        req: &ward_matrix::rooms::SearchRoomEventsRequest,
    ) -> Result<Value> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::search_room_events(&client.http, req).await?)
    }

    pub async fn get_event_context(
        &self,
        room_id: &str,
        event_id: &str,
        limit: Option<u32>,
        filter: Option<&str>,
    ) -> Result<ward_matrix::rooms::EventContextResponse> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::get_event_context(
            &client.http,
            room_id,
            event_id,
            limit,
            filter,
        )
        .await?)
    }

    pub async fn timestamp_to_event(
        &self,
        room_id: &str,
        ts: u64,
        dir: &str,
    ) -> Result<ward_matrix::rooms::TimestampToEventResponse> {
        let client = self.require_client()?;
        Ok(ward_matrix::rooms::timestamp_to_event(&client.http, room_id, ts, dir).await?)
    }

    pub async fn preview_url(
        &self,
        url: &str,
        ts: Option<u64>,
    ) -> Result<ward_matrix::media::UrlPreviewResponse> {
        let client = self.require_client()?;
        if let Some(core) = self.core()
            && !core.settings.get_bool("chats.matrix_url_previews")
        {
            return Err(CoreError::Other(
                "Matrix URL previews are disabled in settings (chats.matrix_url_previews)".into(),
            ));
        }
        Ok(ward_matrix::media::preview_url(&client.http, url, ts).await?)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn send_location(
        &self,
        chat: &ChatRuntime,
        body: &str,
        lat: f64,
        lon: f64,
        uncertainty: Option<f64>,
        description: Option<&str>,
        encrypted: bool,
    ) -> Result<String> {
        let must_encrypt = encrypted || self.is_room_encrypted(chat).await;
        let ts = ward_storage::util::now_ms().max(0) as u64;
        let content = ward_matrix::messaging::build_location_content(
            body,
            lat,
            lon,
            uncertainty,
            description,
            Some(ts),
        );
        self.send_room_event_with_e2ee(&chat.row.jid, "m.room.message", &content, must_encrypt)
            .await
    }

    pub async fn send_sticker(
        &self,
        chat: &ChatRuntime,
        body: &str,
        mxc_url: Option<&str>,
        encrypted_file: Option<&Value>,
        info: &ward_matrix::types::MediaInfo,
        encrypted: bool,
    ) -> Result<String> {
        let must_encrypt = encrypted || self.is_room_encrypted(chat).await;
        let content = ward_matrix::messaging::build_sticker_content(
            body,
            mxc_url,
            encrypted_file,
            info,
        );
        self.send_room_event_with_e2ee(&chat.row.jid, "m.sticker", &content, must_encrypt)
            .await
    }

    // -----------------------------------------------------------------------
    // E2EE Parity: Megolm Backup, Secret Gossiping, UTD Retry, Trust, 3PIDs, MSCs
    // -----------------------------------------------------------------------

    pub async fn upload_megolm_backup(&self, batch_size: usize) -> Result<usize> {
        let client = self.require_client()?;
        let crypto = self
            .crypto()
            .ok_or_else(|| CoreError::Other("Matrix crypto not initialized".into()))?;
        let guard = crypto.lock().await;
        match guard
            .upload_backup_keys_auto(&client.http, None, None, batch_size.max(1))
            .await
        {
            Ok((uploaded, _)) => Ok(uploaded),
            Err(MatrixError::Api { status: 404, .. }) => Ok(0),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn request_room_key_rate_limited(
        &self,
        room_id: &str,
        sender_key: &str,
        session_id: &str,
    ) -> Result<bool> {
        let now = ward_storage::util::now_ms();
        {
            let mut times = self.key_request_times.lock().unwrap();
            if let Some(&last) = times.get(session_id)
                && now - last < 60_000
            {
                return Ok(false);
            }
            times.insert(session_id.to_string(), now);
        }
        let client = self.require_client()?;
        let own_uid = self.require_own_user_id()?;
        let device_id = client
            .config
            .device_id
            .clone()
            .unwrap_or_default();
        if device_id.is_empty() {
            return Ok(false);
        }
        let req_id = uuid::Uuid::new_v4().to_string();
        let content = ward_matrix::crypto::verification::build_room_key_request(
            &device_id,
            &req_id,
            room_id,
            sender_key,
            session_id,
        );
        ward_matrix::crypto::olm::send_to_device(
            &client.http,
            "m.room_key_request",
            &own_uid,
            "*",
            &content,
        )
        .await?;
        Ok(true)
    }

    pub async fn retry_utd_events_for_session(
        &self,
        room_id: &str,
        session_id: &str,
    ) -> Result<usize> {
        let Some(core) = self.core() else {
            return Ok(0);
        };
        let Some(chat) = self.find_room_chat(&core, room_id) else {
            return Ok(0);
        };
        let chat_id = chat.row.id;
        let sid = session_id.to_string();
        let utds = core
            .db
            .run(move |db| db.list_matrix_utd_events_by_session(chat_id, &sid))
            .await?;
        self.retry_utd_list(&core, &chat, utds).await
    }

    pub async fn retry_utd_events_for_chat(&self, chat_id: i64) -> Result<usize> {
        let Some(core) = self.core() else {
            return Ok(0);
        };
        let Some(chat) = core.chats.get(chat_id) else {
            return Ok(0);
        };
        let utds = core
            .db
            .run(move |db| db.list_matrix_utd_events_for_chat(chat_id))
            .await?;
        self.retry_utd_list(&core, &chat, utds).await
    }

    async fn retry_utd_list(
        &self,
        core: &Core,
        chat: &ChatRuntime,
        utds: Vec<MatrixUtdEventRow>,
    ) -> Result<usize> {
        if utds.is_empty() {
            return Ok(0);
        }
        let Some(crypto) = self.crypto() else {
            return Ok(0);
        };
        let mut decrypted = 0usize;
        let chat_id = chat.row.id;
        for utd in utds {
            let Ok(ev) = serde_json::from_str::<MatrixEvent>(&utd.raw_event_json) else {
                continue;
            };
            let dec = {
                let guard = crypto.lock().await;
                guard.decrypt_room_event(&chat.row.jid, &ev)
            };
            if let Ok(dec) = dec {
                let new_body = dec.content["body"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string();
                let ev_id = utd.event_id.clone();
                let updated = core
                    .db
                    .run(move |db| {
                        let res = if let Some(msg) =
                            db.find_message_by_ref(chat_id, &ev_id, None, None)?
                        {
                            db.connection().execute(
                                "UPDATE messages SET body = ?1, error = '' WHERE id = ?2",
                                (&new_body, msg.id),
                            )?;
                            db.get_message(msg.id)?
                        } else {
                            None
                        };
                        db.delete_matrix_utd_event(chat_id, &ev_id)?;
                        Ok(res)
                    })
                    .await?;
                if let Some(row) = updated {
                    core.emit(CoreEvent::MessageUpdated(row));
                    decrypted += 1;
                }
            }
        }
        Ok(decrypted)
    }

    async fn handle_incoming_secret_request(
        &self,
        requesting_device_id: &str,
        request_id: &str,
        secret_name: &str,
    ) -> Result<()> {
        let client = self.require_client()?;
        let crypto = self
            .crypto()
            .ok_or_else(|| CoreError::Other("Matrix crypto not initialized".into()))?;
        let guard = crypto.lock().await;
        let _ = guard
            .handle_incoming_secret_request(&client.http, requesting_device_id, request_id, secret_name)
            .await?;
        Ok(())
    }

    async fn handle_incoming_secret_send(
        &self,
        dec: &ward_matrix::crypto::DecryptedToDevice,
    ) -> Result<()> {
        let client = self.require_client()?;
        let crypto = self
            .crypto()
            .ok_or_else(|| CoreError::Other("Matrix crypto not initialized".into()))?;
        let ss = ward_matrix::crypto::verification::parse_secret_send(&dec.content)?;
        let Some(secret_name) = self
            .pending_secret_requests
            .lock()
            .unwrap()
            .remove(&ss.request_id)
        else {
            return Ok(());
        };
        let res = {
            let guard = crypto.lock().await;
            guard
                .handle_incoming_secret_send(&client.http, dec, &secret_name)
                .await?
        };
        if res.signed_own_device
            && let Some(core) = self.core()
        {
            let _ = core
                .accounts
                .set_option(self.account_id, "matrix_recovery_unlocked", json!(true))
                .await;
            let _ = core
                .accounts
                .set_option(self.account_id, "matrix_unverified_session", json!(false))
                .await;
            if let Some(acc) = core.accounts.get(self.account_id) {
                core.emit(CoreEvent::AccountUpdated(acc.row));
            }
        }
        if res.restored_keys > 0 {
            let _ = self.retry_utd_events_for_account().await;
        }
        Ok(())
    }

    fn emit_sas_update(&self, upd: SasEventUpdate) -> crate::MatrixVerificationEvent {
        if !upd.secret_requests.is_empty() {
            let mut pending = self.pending_secret_requests.lock().unwrap();
            for (req_id, name) in upd.secret_requests {
                pending.insert(req_id, name);
            }
        }
        let ev = crate::MatrixVerificationEvent {
            account_id: self.account_id,
            transaction_id: upd.transaction_id,
            user_id: upd.user_id,
            device_id: upd.device_id,
            phase: upd.phase,
            emojis: upd.emojis,
            decimals: upd.decimals,
        };
        if let Some(core) = self.core() {
            core.emit(CoreEvent::MatrixVerificationUpdated(ev.clone()));
        }
        ev
    }

    async fn on_device_verified_ui(&self, peer_user: &str) {
        let our_user = self.own_user_id().unwrap_or_default();
        if let Some(core) = self.core() {
            core.emit(CoreEvent::DevicesChanged {
                account_id: self.account_id,
                jid: peer_user.to_string(),
            });
        }
        if peer_user == our_user {
            self.refresh_unverified_login_alerts().await;
        }
    }

    pub async fn start_sas_verification(
        &self,
        target_user_id: &str,
        target_device_id: &str,
    ) -> Result<crate::MatrixVerificationEvent> {
        let client = self.require_client()?;
        let crypto = self
            .crypto()
            .ok_or_else(|| CoreError::Other("Matrix crypto not initialized".into()))?;
        let upd = self
            .sas_manager
            .start_verification(&client.http, &crypto, target_user_id, target_device_id)
            .await?;
        Ok(self.emit_sas_update(upd))
    }

    pub async fn accept_sas_verification(
        &self,
        transaction_id: &str,
    ) -> Result<crate::MatrixVerificationEvent> {
        let client = self.require_client()?;
        let crypto = self
            .crypto()
            .ok_or_else(|| CoreError::Other("Matrix crypto not initialized".into()))?;
        let upd = self
            .sas_manager
            .accept_request(&client.http, &crypto, transaction_id)
            .await?;
        Ok(self.emit_sas_update(upd))
    }

    pub async fn confirm_sas_verification(
        &self,
        transaction_id: &str,
    ) -> Result<crate::MatrixVerificationEvent> {
        let client = self.require_client()?;
        let crypto = self
            .crypto()
            .ok_or_else(|| CoreError::Other("Matrix crypto not initialized".into()))?;
        let upd = self
            .sas_manager
            .confirm_verification(&client.http, &crypto, transaction_id, false)
            .await?;
        let verified_peer = (upd.phase == "VERIFIED").then(|| upd.user_id.clone());
        let ev = self.emit_sas_update(upd);
        if let Some(peer) = verified_peer {
            self.on_device_verified_ui(&peer).await;
        }
        Ok(ev)
    }

    pub async fn cancel_sas_verification(&self, transaction_id: &str, code: &str) -> Result<()> {
        let client = self.require_client()?;
        if let Some(upd) = self
            .sas_manager
            .cancel_verification(&client.http, transaction_id, code, "Cancelled by user")
            .await
        {
            let _ = self.emit_sas_update(upd);
        }
        Ok(())
    }

    /// Return the current newest unverified own-device login alert (if any).
    pub fn unverified_login_alert(&self) -> Option<crate::MatrixUnverifiedDeviceAlert> {
        self.unverified_login_alert.read().unwrap().clone()
    }

    /// Return whether this device currently holds the account's private Self-Signing Key (`SSK`).
    pub fn has_self_signing_private_key(&self) -> bool {
        self.crypto_store()
            .and_then(|s| s.load_cross_signing().ok())
            .and_then(|cs| cs.self_signing_private_b64)
            .is_some_and(|s| !s.is_empty())
    }

    /// Inspect `GET /_matrix/client/v3/devices` + `/keys/query` trust state to detect any
    /// unverified non-self login on this Matrix account and emit `MatrixUnverifiedLoginChanged`.
    pub async fn refresh_unverified_login_alerts(&self) {
        let Some(client) = self.client() else { return };
        let Some(core) = self.core() else { return };
        let Some(own_uid) = self.own_user_id().filter(|u| !u.is_empty()) else {
            return;
        };
        let Some(crypto) = self.crypto() else { return };
        let our_dev = {
            let guard = crypto.lock().await;
            let _ = guard
                .olm
                .query_device_keys(&client.http, std::slice::from_ref(&own_uid))
                .await;
            guard.olm.device_id.clone()
        };
        let Ok(resp) = ward_matrix::auth::list_devices(&client.http).await else {
            return;
        };
        let dismissed: HashSet<String> = core
            .accounts
            .get(self.account_id)
            .map(|a| a.option_str("matrix_dismissed_login_devices"))
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .unwrap_or_default()
            .into_iter()
            .collect();
        let store = self.crypto_store();
        let trust_map: HashMap<String, TrustLevel> = store
            .as_ref()
            .and_then(|s| s.list_user_devices(&own_uid).ok())
            .unwrap_or_default()
            .into_iter()
            .map(|d| (d.device_id, d.trust))
            .collect();

        let mut unverified: Vec<ward_matrix::auth::DeviceInfo> = resp
            .devices
            .into_iter()
            .filter(|d| {
                d.device_id != our_dev
                    && !dismissed.contains(&d.device_id)
                    && !matches!(
                        trust_map.get(&d.device_id),
                        Some(TrustLevel::CrossSigned | TrustLevel::Verified)
                    )
            })
            .collect();
        unverified.sort_by(|a, b| {
            b.last_seen_ts
                .unwrap_or(0)
                .cmp(&a.last_seen_ts.unwrap_or(0))
        });

        let total_unverified = unverified.len();
        let alert = unverified.into_iter().next().map(|d| {
            crate::MatrixUnverifiedDeviceAlert {
                account_id: self.account_id,
                user_id: own_uid.clone(),
                device_id: d.device_id.clone(),
                display_name: d
                    .display_name
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or_else(|| d.device_id.clone()),
                last_seen_ip: d.last_seen_ip.unwrap_or_default(),
                last_seen_ts: d.last_seen_ts.unwrap_or(0) as i64,
                total_unverified,
            }
        });
        *self.unverified_login_alert.write().unwrap() = alert.clone();
        core.emit(CoreEvent::MatrixUnverifiedLoginChanged {
            account_id: self.account_id,
            alert,
        });
    }

    /// Dismiss the unverified-login warning for a specific device ID (persisted in account options).
    pub async fn dismiss_unverified_login_alert(&self, device_id: &str) -> Result<()> {
        let Some(core) = self.core() else {
            return Err(CoreError::Other("core dropped".into()));
        };
        let mut dismissed: Vec<String> = core
            .accounts
            .get(self.account_id)
            .map(|a| a.option_str("matrix_dismissed_login_devices"))
            .and_then(|s| serde_json::from_str::<Vec<String>>(&s).ok())
            .unwrap_or_default();
        if !dismissed.iter().any(|d| d == device_id) {
            dismissed.push(device_id.to_string());
            let json_str = serde_json::to_string(&dismissed).unwrap_or_else(|_| "[]".into());
            core.accounts
                .set_option(
                    self.account_id,
                    "matrix_dismissed_login_devices",
                    json!(json_str),
                )
                .await?;
        }
        self.refresh_unverified_login_alerts().await;
        Ok(())
    }

    /// Sign out / delete one of our own Matrix devices (`DELETE /_matrix/client/v3/devices/{id}`),
    /// supporting password UIAA when the homeserver requires authentication.
    pub async fn delete_own_device(&self, device_id: &str, password: Option<&str>) -> Result<()> {
        let client = self.require_client()?;
        let uid = self.require_own_user_id()?;
        let first = ward_matrix::auth::delete_device(&client.http, device_id, None).await?;
        if let Some(uiaa) = first {
            let pw = password
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    CoreError::Other(
                        "Homeserver requires your Matrix account password to sign out this device (or open your homeserver's account settings for OIDC/SSO accounts)."
                            .into(),
                    )
                })?;
            let localpart = uid
                .trim_start_matches('@')
                .split(':')
                .next()
                .unwrap_or(&uid);
            let auth = ward_matrix::auth::build_uiaa_password_auth(
                localpart,
                pw,
                uiaa.session.as_deref(),
            );
            if let Some(rem) =
                ward_matrix::auth::delete_device(&client.http, device_id, auth).await?
            {
                return Err(CoreError::Other(
                    rem.error
                        .unwrap_or_else(|| "Homeserver rejected device sign-out authentication".into()),
                ));
            }
        }
        let _ = self.dismiss_unverified_login_alert(device_id).await;
        Ok(())
    }

    async fn process_verification_events(
        &self,
        http: &ward_matrix::http::MatrixHttp,
        update: &SyncUpdate,
        decrypted: &[ward_matrix::crypto::DecryptedToDevice],
    ) {
        let Some(crypto) = self.crypto() else {
            return;
        };
        let events = self
            .sas_manager
            .process_to_device_events(http, &crypto, update, decrypted)
            .await;
        for upd in events {
            let verified_peer = (upd.phase == "VERIFIED").then(|| upd.user_id.clone());
            let _ = self.emit_sas_update(upd);
            if let Some(peer) = verified_peer {
                self.on_device_verified_ui(&peer).await;
            }
        }
    }

    pub async fn request_secrets_from_verified_devices(&self) -> Result<()> {
        let client = self.require_client()?;
        let crypto = self
            .crypto()
            .ok_or_else(|| CoreError::Other("Matrix crypto not initialized".into()))?;
        let sent = {
            let guard = crypto.lock().await;
            guard
                .request_secrets(&client.http, &[], None, Some("*"))
                .await?
        };
        let mut pending = self.pending_secret_requests.lock().unwrap();
        for (req_id, name) in sent {
            pending.insert(req_id, name);
        }
        Ok(())
    }

    pub async fn evaluate_user_trust(
        &self,
        user_id: &str,
    ) -> Result<ward_matrix::crypto::cross_signing::UserTrustLevel> {
        let own_uid = self.require_own_user_id()?;
        let store = self
            .crypto_store()
            .ok_or_else(|| CoreError::Other("core dropped".into()))?;
        let own_cs = store
            .load_cross_signing()
            .map_err(|e| CoreError::Other(e.to_string()))?;
        let devices = store.list_devices(user_id.to_string()).await?;
        let mgr = ward_matrix::crypto::cross_signing::CrossSigningManager::new(
            own_uid.clone(),
            Arc::new(store),
        );
        if user_id == own_uid {
            let mk = own_cs
                .master_public
                .as_deref()
                .filter(|s| !s.is_empty());
            let usk = own_cs
                .user_signing_public
                .as_deref()
                .filter(|s| !s.is_empty());
            return Ok(mgr.evaluate_user_trust(user_id, mk, mk, None, usk));
        }
        if !devices.is_empty()
            && devices
                .iter()
                .all(|d| matches!(d.trust.as_str(), "verified" | "cross_signed"))
        {
            Ok(ward_matrix::crypto::cross_signing::UserTrustLevel::Verified)
        } else {
            Ok(ward_matrix::crypto::cross_signing::UserTrustLevel::Unverified)
        }
    }

    // -----------------------------------------------------------------------
    // 3PIDs, Password/Deactivate UIAA, MSC3814, MSC4108, MSC4140
    // -----------------------------------------------------------------------

    pub async fn list_3pids(&self) -> Result<Vec<ward_matrix::auth::ThirdPartyIdentifier>> {
        let client = self.require_client()?;
        Ok(ward_matrix::auth::list_3pids(&client.http).await?)
    }

    pub async fn request_email_token(
        &self,
        client_secret: &str,
        email: &str,
        send_attempt: u32,
        next_link: Option<&str>,
    ) -> Result<ward_matrix::auth::RequestTokenResponse> {
        let client = self.require_client()?;
        Ok(ward_matrix::auth::request_email_token(
            &client.http,
            client_secret,
            email,
            send_attempt,
            next_link,
        )
        .await?)
    }

    pub async fn add_3pid(
        &self,
        client_secret: &str,
        sid: &str,
        auth: Option<Value>,
    ) -> Result<Option<UiaaSession>> {
        let client = self.require_client()?;
        Ok(ward_matrix::auth::add_3pid(&client.http, client_secret, sid, auth).await?)
    }

    pub async fn delete_3pid(&self, medium: &str, address: &str) -> Result<String> {
        let client = self.require_client()?;
        Ok(ward_matrix::auth::delete_3pid(&client.http, medium, address).await?)
    }

    pub async fn change_password_uiaa(
        &self,
        new_password: &str,
        logout_devices: bool,
        auth: Option<Value>,
    ) -> Result<Option<UiaaSession>> {
        let client = self.require_client()?;
        Ok(ward_matrix::auth::change_password_uiaa(
            &client.http,
            new_password,
            logout_devices,
            auth,
        )
        .await?)
    }

    pub async fn deactivate_account_uiaa(
        &self,
        erase: bool,
        auth: Option<Value>,
    ) -> Result<Option<UiaaSession>> {
        let client = self.require_client()?;
        Ok(ward_matrix::auth::deactivate_account_uiaa(&client.http, erase, auth).await?)
    }

    pub async fn is_dehydrated_device_supported(&self) -> Result<bool> {
        let client = self.require_client()?;
        let caps: Value = client
            .http
            .get_json("/_matrix/client/v3/capabilities")
            .await?;
        Ok(ward_matrix::dehydrated::is_dehydrated_device_supported(&caps))
    }

    pub async fn get_dehydrated_device(
        &self,
    ) -> Result<Option<ward_matrix::dehydrated::DehydratedDeviceResponse>> {
        let client = self.require_client()?;
        match ward_matrix::dehydrated::get_dehydrated_device(&client.http).await {
            Ok(resp) => Ok(Some(resp)),
            Err(MatrixError::Api { status: 404, .. }) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub async fn delete_dehydrated_device(&self) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::dehydrated::delete_dehydrated_device(&client.http).await?)
    }

    pub async fn is_qr_login_supported(&self) -> Result<bool> {
        let client = self.require_client()?;
        let versions: Value = client.http.get_json("/_matrix/client/versions").await?;
        Ok(ward_matrix::qr_login::is_qr_login_supported(&versions))
    }

    pub async fn put_rtc_delayed_event(
        &self,
        room_id: &str,
        event_type: &str,
        state_key: Option<&str>,
        content: &Value,
        delay_ms: u64,
        parent_delay_id: Option<&str>,
    ) -> Result<ward_matrix::calls::DelayedEventResponse> {
        let client = self.require_client()?;
        Ok(ward_matrix::calls::put_delayed_event(
            &client.http,
            room_id,
            event_type,
            state_key,
            content,
            delay_ms,
            parent_delay_id,
        )
        .await?)
    }

    pub async fn update_rtc_delayed_event(&self, delay_id: &str, action: &str) -> Result<()> {
        let client = self.require_client()?;
        Ok(ward_matrix::calls::update_delayed_event(&client.http, delay_id, action).await?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn member_event_strips_mxc_avatar_uri_and_sorts_by_role() {
        let own = "@me:matrix.org";
        let pls = json!({
            "users": {
                "@owner:matrix.org": 100,
                "@mod:matrix.org": 50
            },
            "users_default": 0
        });
        let ev_bob = MatrixEvent {
            event_type: "m.room.member".into(),
            content: json!({
                "membership": "join",
                "displayname": "Bob",
                "avatar_url": "mxc://matrix.org/abc123"
            }),
            event_id: None,
            sender: None,
            origin_server_ts: None,
            state_key: Some("@bob:matrix.org".into()),
            room_id: None,
            unsigned: None,
            redacts: None,
        };
        let ev_alice = MatrixEvent {
            event_type: "m.room.member".into(),
            content: json!({
                "membership": "join",
                "displayname": "alice",
                "avatar_url": "/tmp/local-avatar.png"
            }),
            event_id: None,
            sender: None,
            origin_server_ts: None,
            state_key: Some("@alice:matrix.org".into()),
            room_id: None,
            unsigned: None,
            redacts: None,
        };
        let ev_owner = MatrixEvent {
            event_type: "m.room.member".into(),
            content: json!({
                "membership": "join",
                "displayname": "Zed"
            }),
            event_id: None,
            sender: None,
            origin_server_ts: None,
            state_key: Some("@owner:matrix.org".into()),
            room_id: None,
            unsigned: None,
            redacts: None,
        };
        let mut list: Vec<MucOccupant> = [&ev_bob, &ev_alice, &ev_owner]
            .into_iter()
            .filter_map(|e| MatrixSession::member_event_to_occupant(e, own, Some(&pls)))
            .collect();
        assert_eq!(list[0].avatar, "");
        assert_eq!(list[1].avatar, "/tmp/local-avatar.png");

        MatrixSession::sort_occupants(&mut list);
        assert_eq!(list[0].nick, "Zed");
        assert_eq!(list[1].nick, "alice");
        assert_eq!(list[2].nick, "Bob");

        assert_eq!(
            MatrixSession::role_affiliation_from_power_levels(Some(&pls), "@owner:matrix.org"),
            ("moderator", "owner")
        );
        assert_eq!(
            MatrixSession::role_affiliation_from_power_levels(Some(&pls), "@mod:matrix.org"),
            ("moderator", "admin")
        );
        assert_eq!(
            MatrixSession::role_affiliation_from_power_levels(Some(&pls), "@bob:matrix.org"),
            ("participant", "member")
        );
    }
}
