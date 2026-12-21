use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as B64;
use rusqlite::{Connection, OptionalExtension, params};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;
use ward_matrix::crypto::{
    CryptoStore, StoredBackupInfo, StoredCrossSigning, StoredDevice, StoredInboundMegolm,
    StoredOlmSession, StoredOutboundMegolm, StoredRoomEncryption, TrustLevel,
};
use ward_matrix::{MatrixError, Result};

fn db_err(e: rusqlite::Error) -> MatrixError {
    MatrixError::Storage(e.to_string())
}

fn ser_err(e: serde_json::Error) -> MatrixError {
    MatrixError::Serialization(e.to_string())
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

fn str_to_trust(s: &str) -> TrustLevel {
    match s {
        "verified" => TrustLevel::Verified,
        "cross_signed" => TrustLevel::CrossSigned,
        "blacklisted" => TrustLevel::Blacklisted,
        "identity_changed" => TrustLevel::IdentityChanged,
        _ => TrustLevel::Unverified,
    }
}

fn row_to_inbound_megolm(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredInboundMegolm> {
    let chain_json: String = row.get(4)?;
    let chain: Vec<String> = serde_json::from_str(&chain_json).unwrap_or_default();
    let backed_up: i64 = row.get(5)?;
    Ok(StoredInboundMegolm {
        room_id: row.get(0)?,
        sender_key: row.get(1)?,
        session_id: row.get(2)?,
        pickle: row.get(3)?,
        forwarding_chain: chain,
        backed_up: backed_up != 0,
    })
}

fn row_to_device(row: &rusqlite::Row<'_>) -> rusqlite::Result<StoredDevice> {
    let trust_str: String = row.get(5)?;
    let alg_json: String = row.get(6)?;
    let algorithms: Vec<String> = serde_json::from_str(&alg_json).unwrap_or_default();
    let deleted: i64 = row.get(8)?;
    Ok(StoredDevice {
        user_id: row.get(0)?,
        device_id: row.get(1)?,
        display_name: row.get(2)?,
        curve25519_key: row.get(3)?,
        ed25519_key: row.get(4)?,
        trust: str_to_trust(&trust_str),
        algorithms,
        signatures_json: row.get(7)?,
        deleted: deleted != 0,
    })
}

/// Durable record of tokens rotated inside Rust's `MatrixHttp` refresh hook so an app
/// restart or reinstall before Kotlin persists the update cannot lose a single-use
/// Matrix/MAS refresh token.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PersistedTokenRotation {
    #[serde(default)]
    pub known_old_refresh_tokens: Vec<String>,
    #[serde(default)]
    pub known_old_access_tokens: Vec<String>,
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub expires_in_ms: Option<u64>,
}

/// Counts for E2EE diagnostics reporting.
#[derive(Debug, Clone, Default)]
pub struct CryptoCounts {
    pub has_olm_account: bool,
    pub olm_sessions: usize,
    pub inbound_megolm: usize,
    pub outbound_megolm: usize,
    pub devices: usize,
}

/// Standalone SQLite-backed `CryptoStore` for Android JNI sessions.
pub struct SqliteCryptoStore {
    conn: Mutex<Connection>,
}

impl SqliteCryptoStore {
    pub fn open(db_path: Option<&Path>) -> Result<Self> {
        let conn = match db_path {
            Some(p) => {
                if let Some(parent) = p.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                Connection::open(p).map_err(db_err)?
            }
            None => Connection::open_in_memory().map_err(db_err)?,
        };
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=NORMAL;
             CREATE TABLE IF NOT EXISTS olm_account (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 pickle TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS olm_sessions (
                 sender_key TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 pickle TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 last_used INTEGER NOT NULL,
                 PRIMARY KEY (sender_key, session_id)
             );
             CREATE TABLE IF NOT EXISTS inbound_megolm (
                 room_id TEXT NOT NULL,
                 sender_key TEXT NOT NULL,
                 session_id TEXT NOT NULL,
                 pickle TEXT NOT NULL,
                 forwarding_chain_json TEXT NOT NULL,
                 backed_up INTEGER NOT NULL,
                 PRIMARY KEY (room_id, sender_key, session_id)
             );
             CREATE TABLE IF NOT EXISTS outbound_megolm (
                 room_id TEXT PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 pickle TEXT NOT NULL,
                 created_at INTEGER NOT NULL,
                 message_count INTEGER NOT NULL,
                 shared_devices_json TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS devices (
                 user_id TEXT NOT NULL,
                 device_id TEXT NOT NULL,
                 display_name TEXT NOT NULL,
                 curve25519_key TEXT NOT NULL,
                 ed25519_key TEXT NOT NULL,
                 trust TEXT NOT NULL,
                 algorithms_json TEXT NOT NULL,
                 signatures_json TEXT NOT NULL,
                 deleted INTEGER NOT NULL,
                 PRIMARY KEY (user_id, device_id)
             );
             CREATE TABLE IF NOT EXISTS room_encryption (
                 room_id TEXT PRIMARY KEY,
                 encrypted INTEGER NOT NULL,
                 algorithm TEXT NOT NULL,
                 rotation_ms INTEGER NOT NULL,
                 rotation_msgs INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS cross_signing (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 json TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS backup_info (
                 id INTEGER PRIMARY KEY CHECK (id = 1),
                 json TEXT NOT NULL
             );
             CREATE TABLE IF NOT EXISTS kv_meta (
                 key TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );",
        )
        .map_err(db_err)?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Loads or generates a persistent 32-byte pickle key stored in `kv_meta`.
    pub fn get_or_create_pickle_key(&self) -> Result<[u8; 32]> {
        let conn = self.conn.lock().unwrap();
        let existing: Option<String> = conn
            .query_row(
                "SELECT value FROM kv_meta WHERE key = 'pickle_key_b64'",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;

        if let Some(b64) = existing {
            let bytes = B64
                .decode(b64.trim())
                .map_err(|e| MatrixError::Storage(format!("invalid stored pickle key: {e}")))?;
            if bytes.len() == 32 {
                let mut key = [0u8; 32];
                key.copy_from_slice(&bytes);
                return Ok(key);
            }
        }

        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| MatrixError::Crypto(format!("RNG failed: {e}")))?;
        let b64 = B64.encode(key);
        conn.execute(
            "INSERT INTO kv_meta (key, value) VALUES ('pickle_key_b64', ?1)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![b64],
        )
        .map_err(db_err)?;
        Ok(key)
    }

    pub fn get_meta(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row("SELECT value FROM kv_meta WHERE key = ?1", params![key], |r| {
            r.get(0)
        })
        .optional()
        .map_err(db_err)
    }

    pub fn set_meta(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO kv_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )
        .map_err(db_err)?;
        Ok(())
    }

    pub fn delete_meta(&self, key: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM kv_meta WHERE key = ?1", params![key])
            .map_err(db_err)?;
        Ok(())
    }

    /// Record a token rotation produced by `MatrixHttp`'s refresh hook or explicit refresh.
    pub fn record_token_rotation(
        &self,
        old_access_token: Option<&str>,
        old_refresh_token: &str,
        new_access_token: &str,
        new_refresh_token: &str,
        expires_in_ms: Option<u64>,
    ) -> Result<()> {
        const MAX_HISTORY: usize = 16;
        let mut rec = self
            .get_meta("session_tokens")?
            .and_then(|s| serde_json::from_str::<PersistedTokenRotation>(&s).ok())
            .unwrap_or_else(|| PersistedTokenRotation {
                known_old_refresh_tokens: Vec::new(),
                known_old_access_tokens: Vec::new(),
                access_token: String::new(),
                refresh_token: String::new(),
                expires_in_ms: None,
            });
        if !old_refresh_token.is_empty()
            && old_refresh_token != new_refresh_token
            && !rec.known_old_refresh_tokens.iter().any(|t| t == old_refresh_token)
        {
            rec.known_old_refresh_tokens.push(old_refresh_token.to_string());
            if rec.known_old_refresh_tokens.len() > MAX_HISTORY {
                let drop_n = rec.known_old_refresh_tokens.len() - MAX_HISTORY;
                rec.known_old_refresh_tokens.drain(0..drop_n);
            }
        }
        if let Some(old_at) = old_access_token
            && !old_at.is_empty()
            && old_at != new_access_token
            && !rec.known_old_access_tokens.iter().any(|t| t == old_at)
        {
            rec.known_old_access_tokens.push(old_at.to_string());
            if rec.known_old_access_tokens.len() > MAX_HISTORY {
                let drop_n = rec.known_old_access_tokens.len() - MAX_HISTORY;
                rec.known_old_access_tokens.drain(0..drop_n);
            }
        }
        rec.access_token = new_access_token.to_string();
        rec.refresh_token = new_refresh_token.to_string();
        rec.expires_in_ms = expires_in_ms;
        let json_str = serde_json::to_string(&rec).map_err(ser_err)?;
        self.set_meta("session_tokens", &json_str)
    }

    /// On startup, check whether `cfg_access`/`cfg_refresh` from Room DB are stale copies
    /// of tokens already rotated on disk. Returns `Some(PersistedTokenRotation)` when the
    /// persisted tokens are strictly newer, or clears the persisted rotation if the caller
    /// supplied brand-new re-authenticated tokens.
    pub fn resolve_rotated_tokens(
        &self,
        cfg_access: Option<&str>,
        cfg_refresh: Option<&str>,
    ) -> Option<PersistedTokenRotation> {
        let raw = self.get_meta("session_tokens").ok().flatten()?;
        let rec: PersistedTokenRotation = serde_json::from_str(&raw).ok()?;
        if rec.access_token.is_empty() {
            return None;
        }
        let cfg_at = cfg_access.unwrap_or("").trim();
        let cfg_rt = cfg_refresh.unwrap_or("").trim();

        // Already up-to-date in Room DB: nothing to upgrade.
        if cfg_at == rec.access_token && (cfg_rt.is_empty() || cfg_rt == rec.refresh_token) {
            return None;
        }

        let is_stale_refresh = !cfg_rt.is_empty()
            && rec.known_old_refresh_tokens.iter().any(|t| t == cfg_rt);
        let is_stale_access = !cfg_at.is_empty()
            && rec.known_old_access_tokens.iter().any(|t| t == cfg_at)
            && (cfg_rt.is_empty() || cfg_rt == rec.refresh_token);

        if is_stale_refresh || is_stale_access {
            Some(rec)
        } else {
            // Fresh credentials from an explicit re-login; discard old rotation state.
            let _ = self.delete_meta("session_tokens");
            None
        }
    }

    pub fn list_all_inbound_megolm(&self) -> Result<Vec<StoredInboundMegolm>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT room_id, sender_key, session_id, pickle, forwarding_chain_json, backed_up
                 FROM inbound_megolm",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], row_to_inbound_megolm)
            .map_err(db_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err)?);
        }
        Ok(out)
    }

    pub fn diagnostics_counts(&self) -> Result<CryptoCounts> {
        let conn = self.conn.lock().unwrap();
        let has_olm_account: i64 = conn
            .query_row("SELECT COUNT(*) FROM olm_account", [], |r| r.get(0))
            .map_err(db_err)?;
        let olm_sessions: i64 = conn
            .query_row("SELECT COUNT(*) FROM olm_sessions", [], |r| r.get(0))
            .map_err(db_err)?;
        let inbound_megolm: i64 = conn
            .query_row("SELECT COUNT(*) FROM inbound_megolm", [], |r| r.get(0))
            .map_err(db_err)?;
        let outbound_megolm: i64 = conn
            .query_row("SELECT COUNT(*) FROM outbound_megolm", [], |r| r.get(0))
            .map_err(db_err)?;
        let devices: i64 = conn
            .query_row("SELECT COUNT(*) FROM devices WHERE deleted = 0", [], |r| {
                r.get(0)
            })
            .map_err(db_err)?;
        Ok(CryptoCounts {
            has_olm_account: has_olm_account > 0,
            olm_sessions: olm_sessions as usize,
            inbound_megolm: inbound_megolm as usize,
            outbound_megolm: outbound_megolm as usize,
            devices: devices as usize,
        })
    }
}

impl CryptoStore for SqliteCryptoStore {
    fn load_olm_account(&self) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT pickle FROM olm_account WHERE id = 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(db_err)
    }

    fn save_olm_account(&self, pickle: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO olm_account (id, pickle) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET pickle = excluded.pickle",
            params![pickle],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn get_olm_sessions(&self, sender_key: &str) -> Result<Vec<StoredOlmSession>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT sender_key, session_id, pickle, created_at, last_used
                 FROM olm_sessions WHERE sender_key = ?1 ORDER BY last_used DESC",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![sender_key], |row| {
                Ok(StoredOlmSession {
                    sender_key: row.get(0)?,
                    session_id: row.get(1)?,
                    pickle: row.get(2)?,
                    created_at: row.get(3)?,
                    last_used: row.get(4)?,
                })
            })
            .map_err(db_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err)?);
        }
        Ok(out)
    }

    fn save_olm_session(&self, session: &StoredOlmSession) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO olm_sessions (sender_key, session_id, pickle, created_at, last_used)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(sender_key, session_id) DO UPDATE SET
               pickle = excluded.pickle,
               created_at = excluded.created_at,
               last_used = excluded.last_used",
            params![
                session.sender_key,
                session.session_id,
                session.pickle,
                session.created_at,
                session.last_used
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn get_inbound_megolm(
        &self,
        room_id: &str,
        sender_key: &str,
        session_id: &str,
    ) -> Result<Option<StoredInboundMegolm>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT room_id, sender_key, session_id, pickle, forwarding_chain_json, backed_up
             FROM inbound_megolm
             WHERE room_id = ?1 AND sender_key = ?2 AND session_id = ?3",
            params![room_id, sender_key, session_id],
            row_to_inbound_megolm,
        )
        .optional()
        .map_err(db_err)
    }

    fn save_inbound_megolm(&self, session: &StoredInboundMegolm) -> Result<()> {
        let chain_json = serde_json::to_string(&session.forwarding_chain).map_err(ser_err)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO inbound_megolm
                (room_id, sender_key, session_id, pickle, forwarding_chain_json, backed_up)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(room_id, sender_key, session_id) DO UPDATE SET
               pickle = excluded.pickle,
               forwarding_chain_json = excluded.forwarding_chain_json,
               backed_up = excluded.backed_up",
            params![
                session.room_id,
                session.sender_key,
                session.session_id,
                session.pickle,
                chain_json,
                if session.backed_up { 1 } else { 0 }
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn list_unbacked_up_megolm(&self) -> Result<Vec<StoredInboundMegolm>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT room_id, sender_key, session_id, pickle, forwarding_chain_json, backed_up
                 FROM inbound_megolm WHERE backed_up = 0",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map([], row_to_inbound_megolm)
            .map_err(db_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err)?);
        }
        Ok(out)
    }

    fn mark_megolm_backed_up(
        &self,
        room_id: &str,
        sender_key: &str,
        session_id: &str,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE inbound_megolm SET backed_up = 1
             WHERE room_id = ?1 AND sender_key = ?2 AND session_id = ?3",
            params![room_id, sender_key, session_id],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn get_outbound_megolm(&self, room_id: &str) -> Result<Option<StoredOutboundMegolm>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT room_id, session_id, pickle, created_at, message_count, shared_devices_json
             FROM outbound_megolm WHERE room_id = ?1",
            params![room_id],
            |row| {
                let shared_json: String = row.get(5)?;
                let shared: BTreeMap<String, Vec<String>> =
                    serde_json::from_str(&shared_json).unwrap_or_default();
                let msg_count: i64 = row.get(4)?;
                Ok(StoredOutboundMegolm {
                    room_id: row.get(0)?,
                    session_id: row.get(1)?,
                    pickle: row.get(2)?,
                    created_at: row.get(3)?,
                    message_count: msg_count.max(0) as u64,
                    shared_devices: shared,
                })
            },
        )
        .optional()
        .map_err(db_err)
    }

    fn save_outbound_megolm(&self, session: &StoredOutboundMegolm) -> Result<()> {
        let shared_json = serde_json::to_string(&session.shared_devices).map_err(ser_err)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO outbound_megolm
                (room_id, session_id, pickle, created_at, message_count, shared_devices_json)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(room_id) DO UPDATE SET
               session_id = excluded.session_id,
               pickle = excluded.pickle,
               created_at = excluded.created_at,
               message_count = excluded.message_count,
               shared_devices_json = excluded.shared_devices_json",
            params![
                session.room_id,
                session.session_id,
                session.pickle,
                session.created_at,
                session.message_count as i64,
                shared_json
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn delete_outbound_megolm(&self, room_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "DELETE FROM outbound_megolm WHERE room_id = ?1",
            params![room_id],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn get_device(&self, user_id: &str, device_id: &str) -> Result<Option<StoredDevice>> {
        let conn = self.conn.lock().unwrap();
        conn.query_row(
            "SELECT user_id, device_id, display_name, curve25519_key, ed25519_key, trust,
                    algorithms_json, signatures_json, deleted
             FROM devices WHERE user_id = ?1 AND device_id = ?2",
            params![user_id, device_id],
            row_to_device,
        )
        .optional()
        .map_err(db_err)
    }

    fn list_user_devices(&self, user_id: &str) -> Result<Vec<StoredDevice>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT user_id, device_id, display_name, curve25519_key, ed25519_key, trust,
                        algorithms_json, signatures_json, deleted
                 FROM devices WHERE user_id = ?1 AND deleted = 0",
            )
            .map_err(db_err)?;
        let rows = stmt
            .query_map(params![user_id], row_to_device)
            .map_err(db_err)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r.map_err(db_err)?);
        }
        Ok(out)
    }

    fn save_device(&self, device: &StoredDevice) -> Result<()> {
        let alg_json = serde_json::to_string(&device.algorithms).map_err(ser_err)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO devices
                (user_id, device_id, display_name, curve25519_key, ed25519_key, trust,
                 algorithms_json, signatures_json, deleted)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(user_id, device_id) DO UPDATE SET
               display_name = excluded.display_name,
               curve25519_key = excluded.curve25519_key,
               ed25519_key = excluded.ed25519_key,
               trust = excluded.trust,
               algorithms_json = excluded.algorithms_json,
               signatures_json = excluded.signatures_json,
               deleted = excluded.deleted",
            params![
                device.user_id,
                device.device_id,
                device.display_name,
                device.curve25519_key,
                device.ed25519_key,
                trust_to_str(device.trust),
                alg_json,
                device.signatures_json,
                if device.deleted { 1 } else { 0 }
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn mark_user_devices_deleted(&self, user_id: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE devices SET deleted = 1 WHERE user_id = ?1",
            params![user_id],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn get_room_encryption(&self, room_id: &str) -> Result<StoredRoomEncryption> {
        let conn = self.conn.lock().unwrap();
        let res = conn
            .query_row(
                "SELECT encrypted, algorithm, rotation_ms, rotation_msgs
                 FROM room_encryption WHERE room_id = ?1",
                params![room_id],
                |row| {
                    let enc: i64 = row.get(0)?;
                    let rot_ms: i64 = row.get(2)?;
                    let rot_msgs: i64 = row.get(3)?;
                    Ok(StoredRoomEncryption {
                        encrypted: enc != 0,
                        algorithm: row.get(1)?,
                        rotation_ms: rot_ms.max(0) as u64,
                        rotation_msgs: rot_msgs.max(0) as u64,
                    })
                },
            )
            .optional()
            .map_err(db_err)?;
        Ok(res.unwrap_or_default())
    }

    fn set_room_encryption(&self, room_id: &str, cfg: &StoredRoomEncryption) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        // Matrix spec invariant: encryption on a room is permanent and irreversible.
        let existing_enc: Option<i64> = conn
            .query_row(
                "SELECT encrypted FROM room_encryption WHERE room_id = ?1",
                params![room_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        if existing_enc == Some(1) && !cfg.encrypted {
            return Err(MatrixError::EncryptedRoomFailClosed(format!(
                "cannot disable encryption on room {room_id}"
            )));
        }
        conn.execute(
            "INSERT INTO room_encryption (room_id, encrypted, algorithm, rotation_ms, rotation_msgs)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(room_id) DO UPDATE SET
               encrypted = excluded.encrypted,
               algorithm = excluded.algorithm,
               rotation_ms = excluded.rotation_ms,
               rotation_msgs = excluded.rotation_msgs",
            params![
                room_id,
                if cfg.encrypted { 1 } else { 0 },
                cfg.algorithm,
                cfg.rotation_ms as i64,
                cfg.rotation_msgs as i64
            ],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn load_cross_signing(&self) -> Result<StoredCrossSigning> {
        let conn = self.conn.lock().unwrap();
        let json_opt: Option<String> = conn
            .query_row(
                "SELECT json FROM cross_signing WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        match json_opt {
            Some(j) => serde_json::from_str(&j).map_err(ser_err),
            None => Ok(StoredCrossSigning::default()),
        }
    }

    fn save_cross_signing(&self, cs: &StoredCrossSigning) -> Result<()> {
        let json = serde_json::to_string(cs).map_err(ser_err)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO cross_signing (id, json) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET json = excluded.json",
            params![json],
        )
        .map_err(db_err)?;
        Ok(())
    }

    fn load_backup_info(&self) -> Result<StoredBackupInfo> {
        let conn = self.conn.lock().unwrap();
        let json_opt: Option<String> = conn
            .query_row(
                "SELECT json FROM backup_info WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(db_err)?;
        match json_opt {
            Some(j) => serde_json::from_str(&j).map_err(ser_err),
            None => Ok(StoredBackupInfo::default()),
        }
    }

    fn save_backup_info(&self, info: &StoredBackupInfo) -> Result<()> {
        let json = serde_json::to_string(info).map_err(ser_err)?;
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO backup_info (id, json) VALUES (1, ?1)
             ON CONFLICT(id) DO UPDATE SET json = excluded.json",
            params![json],
        )
        .map_err(db_err)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_rotation_recovers_stale_room_tokens_across_multiple_rotations() {
        let store = SqliteCryptoStore::open(None).expect("in-memory store");

        // Rotate twice without Room DB catching up: (a0, r0) -> (a1, r1) -> (a2, r2)
        store
            .record_token_rotation(Some("a0"), "r0", "a1", "r1", Some(300_000))
            .unwrap();
        store
            .record_token_rotation(Some("a1"), "r1", "a2", "r2", Some(300_000))
            .unwrap();

        // Startup with original stale (a0, r0) recovers (a2, r2)
        let recovered = store
            .resolve_rotated_tokens(Some("a0"), Some("r0"))
            .expect("should recover stale tokens");
        assert_eq!(recovered.access_token, "a2");
        assert_eq!(recovered.refresh_token, "r2");
        assert_eq!(recovered.expires_in_ms, Some(300_000));

        // Startup when Room DB already caught up returns None without wiping record
        assert!(store.resolve_rotated_tokens(Some("a2"), Some("r2")).is_none());

        // Startup with brand-new re-authenticated tokens clears old rotation state
        assert!(
            store
                .resolve_rotated_tokens(Some("fresh_a"), Some("fresh_r"))
                .is_none()
        );
        assert!(store.get_meta("session_tokens").unwrap().is_none());
    }

    #[test]
    fn token_rotation_recovers_non_rotating_refresh_token_when_access_changed() {
        let store = SqliteCryptoStore::open(None).expect("in-memory store");
        store
            .record_token_rotation(Some("a0"), "r0", "a1", "r0", Some(300_000))
            .unwrap();

        let recovered = store
            .resolve_rotated_tokens(Some("a0"), Some("r0"))
            .expect("should recover newer access token");
        assert_eq!(recovered.access_token, "a1");
        assert_eq!(recovered.refresh_token, "r0");
    }
}
