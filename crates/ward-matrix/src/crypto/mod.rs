//! Matrix E2EE Engine (`MatrixCryptoMachine`) built on `vodozemac 0.12`.
//! All `vodozemac` types are kept private inside this module tree.

pub mod backup;
pub mod canonical_json;
pub mod cross_signing;
pub mod megolm;
pub mod olm;
pub mod ssss;
pub mod store;
pub mod verification;

pub use backup::{BackupManager, BackupVersionResponse, ExportedRoomKeyJson};
pub use canonical_json::{to_canonical_json, verify_json_signature};
pub use cross_signing::{CrossSigningBundle, CrossSigningManager, derive_ed25519_public_b64};
pub use megolm::{DecryptedRoomEvent, MegolmMachine};
pub use olm::{DecryptedToDevice, OlmMachine, send_to_device, send_to_device_batch};
pub use ssss::{RecoveryKey, SsssEncryptedSecret};
pub use store::{
    CryptoStore, InMemoryCryptoStore, StoredBackupInfo, StoredCrossSigning, StoredDevice,
    StoredInboundMegolm, StoredOlmSession, StoredOutboundMegolm, StoredRoomEncryption, TrustLevel,
};
pub use verification::{
    QrCodeData, QrVerificationMode, SasEmoji, SasEventUpdate, SasSessionManager, SasVerification,
};

use crate::crypto::verification::{build_secret_request, build_secret_send, parse_secret_send};
use crate::http::{MatrixHttp, encode_path_segment};
use crate::messaging::new_txn_id;
use crate::sync::SyncUpdate;
use crate::types::MatrixEvent;
use crate::{MatrixError, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;

/// Standard Matrix SSSS / secret-gossiping secret names.
pub const STANDARD_SECRET_NAMES: [&str; 4] = [
    "m.cross_signing.master",
    "m.cross_signing.self_signing",
    "m.cross_signing.user_signing",
    "m.megolm_backup.v1",
];

pub struct RecoverySetupResult {
    pub recovery_key: String,
    pub key_id: String,
    pub backup_version: String,
}

#[derive(Debug, Clone)]
pub struct RecoveryUnlockResult {
    pub restored_keys: usize,
    pub cross_signed: bool,
}

#[derive(Debug, Clone, Default)]
pub struct BootstrapCryptoResult {
    pub own_verified: bool,
    pub secret_requests: Vec<(String, String)>,
}

#[derive(Debug, Clone, Default)]
pub struct SecretApplyResult {
    pub applied: bool,
    pub signed_own_device: bool,
    pub restored_keys: usize,
}

fn random_alnum_id(len: usize) -> Result<String> {
    const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    let mut bytes = vec![0u8; len];
    getrandom::fill(&mut bytes).map_err(|e| crate::MatrixError::Crypto(e.to_string()))?;
    Ok(bytes
        .into_iter()
        .map(|b| ALPHABET[(b as usize) % ALPHABET.len()] as char)
        .collect())
}

/// High-level coordinator for Matrix E2EE (Olm, Megolm, Cross-Signing, SSSS, Backup, Verification).
pub struct MatrixCryptoMachine {
    pub olm: OlmMachine,
    pub megolm: MegolmMachine,
    pub cross_signing: CrossSigningManager,
    pub backup: BackupManager,
    store: Arc<dyn CryptoStore>,
}

impl MatrixCryptoMachine {
    pub fn load_or_create(
        user_id: impl Into<String>,
        device_id: impl Into<String>,
        pickle_key: [u8; 32],
        store: Arc<dyn CryptoStore>,
    ) -> Result<Self> {
        let uid = user_id.into();
        let did = device_id.into();
        let olm = OlmMachine::load_or_create(uid.clone(), did, pickle_key, Arc::clone(&store))?;
        let megolm = MegolmMachine::new(pickle_key, Arc::clone(&store));
        let cross_signing = CrossSigningManager::new(uid, Arc::clone(&store));
        let backup = BackupManager::new(pickle_key, Arc::clone(&store));
        Ok(Self {
            olm,
            megolm,
            cross_signing,
            backup,
            store,
        })
    }

    pub fn store(&self) -> &Arc<dyn CryptoStore> {
        &self.store
    }

    /// Process E2EE-relevant parts of a `/sync` response:
    /// 1. Decrypt `to_device` Olm messages and import `m.room_key` / `m.forwarded_room_key`.
    /// 2. Re-query device keys for `device_lists.changed`.
    /// 3. Replenish OTKs if server `signed_curve25519` count < 50.
    ///
    /// Returns all decrypted to-device events (for verification / call-key / secret handling).
    pub async fn process_sync_crypto(
        &mut self,
        http: &MatrixHttp,
        update: &SyncUpdate,
    ) -> Result<Vec<DecryptedToDevice>> {
        let mut decrypted = Vec::new();
        for ev in &update.to_device {
            if ev.event_type == "m.room.encrypted" {
                match self.olm.decrypt_to_device(ev) {
                    Ok(dec) => {
                        if dec.event_type == "m.room_key"
                            || dec.event_type == "m.forwarded_room_key"
                        {
                            let room_id = dec.content["room_id"].as_str().unwrap_or("");
                            let session_id = dec.content["session_id"].as_str().unwrap_or("");
                            let session_key = dec.content["session_key"].as_str().unwrap_or("");
                            let sender_key = if dec.event_type == "m.forwarded_room_key" {
                                dec.content["sender_key"]
                                    .as_str()
                                    .unwrap_or(&dec.sender_curve25519_key)
                            } else {
                                &dec.sender_curve25519_key
                            };
                            let mut chain: Vec<String> = dec.content["forwarding_curve25519_key_chain"]
                                .as_array()
                                .map(|a| {
                                    a.iter()
                                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                                        .collect()
                                })
                                .unwrap_or_default();
                            if dec.event_type == "m.forwarded_room_key"
                                && chain.last().map(String::as_str)
                                    != Some(dec.sender_curve25519_key.as_str())
                            {
                                chain.push(dec.sender_curve25519_key.clone());
                            }
                            if !room_id.is_empty() && !session_id.is_empty() && !session_key.is_empty()
                            {
                                let _ = self.megolm.import_room_key(
                                    room_id,
                                    sender_key,
                                    session_id,
                                    session_key,
                                    chain,
                                );
                            }
                        }
                        decrypted.push(dec);
                    }
                    Err(e) => {
                        tracing::debug!("Failed to decrypt to-device from {}: {e}", ev.sender);
                    }
                }
            }
        }

        if !update.device_lists_changed.is_empty() {
            let _ = self
                .olm
                .query_device_keys(http, &update.device_lists_changed)
                .await;
        }

        let otk_count = update
            .one_time_keys_count
            .get("signed_curve25519")
            .copied();
        let need_fallback = update
            .unused_fallback_key_types
            .as_ref()
            .map(|v| !v.iter().any(|t| t == "signed_curve25519"))
            .unwrap_or(false);
        if otk_count.map(|c| c < 50).unwrap_or(false) || need_fallback {
            let _ = self
                .olm
                .upload_keys_if_needed(http, otk_count, false, need_fallback)
                .await;
        }

        Ok(decrypted)
    }

    /// Share room keys as needed and send an encrypted `m.room.encrypted` event.
    pub async fn send_encrypted_room_event(
        &self,
        http: &MatrixHttp,
        room_id: &str,
        event_type: &str,
        content: &Value,
        member_user_ids: &[String],
    ) -> Result<String> {
        let mut missing_users = Vec::new();
        for uid in member_user_ids {
            if self.store.list_user_devices(uid)?.is_empty() {
                missing_users.push(uid.clone());
            }
        }
        if !missing_users.is_empty() {
            let _ = self.olm.query_device_keys(http, &missing_users).await;
        }

        let mut claim_targets = Vec::new();
        for uid in member_user_ids {
            for dev in self.store.list_user_devices(uid)? {
                if (dev.user_id == self.olm.user_id && dev.device_id == self.olm.device_id)
                    || dev.trust == TrustLevel::Blacklisted
                {
                    continue;
                }
                claim_targets.push((dev.user_id, dev.device_id));
            }
        }
        let _ = self.olm.ensure_olm_sessions(http, &claim_targets).await;

        let shares = self
            .megolm
            .prepare_room_key_shares(&self.olm, room_id, member_user_ids)?;
        if !shares.is_empty() {
            send_to_device_batch(http, "m.room.encrypted", &shares).await?;
        }

        let encrypted_content =
            self.megolm
                .encrypt_room_event(&self.olm, room_id, event_type, content)?;
        let txn = new_txn_id();
        let path = format!(
            "/_matrix/client/v3/rooms/{}/send/m.room.encrypted/{}",
            encode_path_segment(room_id),
            encode_path_segment(&txn),
        );
        #[derive(serde::Deserialize)]
        struct SendResp {
            event_id: String,
        }
        let resp: SendResp = http.put_json(&path, &encrypted_content).await?;
        Ok(resp.event_id)
    }

    /// Encrypt and send a single Olm-encrypted to-device event (e.g. `m.secret.send`).
    pub async fn send_encrypted_to_device_event(
        &self,
        http: &MatrixHttp,
        recipient_user_id: &str,
        recipient_device_id: &str,
        event_type: &str,
        content: &Value,
    ) -> Result<()> {
        if self
            .store
            .get_device(recipient_user_id, recipient_device_id)?
            .is_none()
        {
            let _ = self
                .olm
                .query_device_keys(http, &[recipient_user_id.to_string()])
                .await;
        }
        let dev = self
            .store
            .get_device(recipient_user_id, recipient_device_id)?
            .ok_or_else(|| {
                crate::MatrixError::Crypto(format!(
                    "device not found for encrypted to-device: {recipient_user_id}/{recipient_device_id}"
                ))
            })?;
        self.olm
            .ensure_olm_sessions(
                http,
                &[(recipient_user_id.to_string(), recipient_device_id.to_string())],
            )
            .await?;
        let encrypted = self
            .olm
            .encrypt_to_device(recipient_user_id, &dev, event_type, content)?;
        send_to_device(
            http,
            "m.room.encrypted",
            recipient_user_id,
            recipient_device_id,
            &encrypted,
        )
        .await
    }

    pub fn decrypt_room_event(&self, room_id: &str, ev: &MatrixEvent) -> Result<DecryptedRoomEvent> {
        self.megolm.decrypt_room_event(room_id, ev)
    }

    /// Rotate outbound Megolm session immediately when a member leaves, is kicked, or is banned.
    pub fn on_member_left_or_kicked(&self, room_id: &str) -> Result<()> {
        self.megolm.rotate_room_session(room_id)
    }

    /// Set up or rotate SSSS Recovery Key, cross-signing secrets, and server-side room key backup.
    ///
    /// - If the homeserver already has cross-signing keys and this device holds the matching
    ///   private MSK/SSK/USK keys, preserves the existing cross-signing identity (no UIAA/reset)
    ///   and re-encrypts all 4 secrets under the newly generated Recovery Key.
    /// - If the homeserver has no cross-signing keys yet, generates and uploads fresh MSK/SSK/USK,
    ///   signs our own device, and stores all 4 secrets in SSSS.
    /// - If the homeserver already has cross-signing keys that this device does NOT hold yet,
    ///   returns an explicit error rather than silently overwriting or displaying an unusable key.
    pub async fn setup_recovery_key(
        &mut self,
        http: &MatrixHttp,
        passphrase: Option<&str>,
    ) -> Result<RecoverySetupResult> {
        let uid = self.olm.user_id.clone();
        if uid.is_empty() {
            return Err(crate::MatrixError::Crypto("missing Matrix user_id".into()));
        }

        // 1. Inspect authoritative server cross-signing keys.
        let query_resp: Value = http
            .post_json(
                "/_matrix/client/v3/keys/query",
                &serde_json::json!({ "device_keys": { uid.clone(): [] } }),
            )
            .await?;

        let server_msk_pub = query_resp["master_keys"][&uid]["keys"]
            .as_object()
            .and_then(|m| m.values().next())
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);
        let server_ssk_pub = query_resp["self_signing_keys"][&uid]["keys"]
            .as_object()
            .and_then(|m| m.values().next())
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned);

        let prev_cs = self.store.load_cross_signing()?;
        let local_msk_pub = prev_cs
            .master_private_b64
            .as_deref()
            .and_then(|p| derive_ed25519_public_b64(p).ok());
        let local_ssk_pub = prev_cs
            .self_signing_private_b64
            .as_deref()
            .and_then(|p| derive_ed25519_public_b64(p).ok());

        let cs = if let Some(ref srv_msk) = server_msk_pub {
            let matches_server = local_msk_pub.as_deref() == Some(srv_msk.as_str())
                && server_ssk_pub
                    .as_deref()
                    .map(|s| local_ssk_pub.as_deref() == Some(s))
                    .unwrap_or(true)
                && prev_cs.user_signing_private_b64.is_some();
            if !matches_server {
                return Err(crate::MatrixError::Crypto(
                    "This account already has cross-signing set up on the homeserver, and this device does not hold the cross-signing keys yet. Verify this device with an existing verified device (or unlock with your existing Recovery Key) first before generating a new Recovery Key.".into(),
                ));
            }
            let _ = self.olm.upload_keys_if_needed(http, None, true, false).await;
            self.cross_signing.sign_own_device(http, &self.olm).await?;
            prev_cs
        } else {
            // Fresh account with no cross-signing on the homeserver yet.
            self.cross_signing.generate_keys()?;
            if let Err(e) = self.cross_signing.upload_keys(http, None).await {
                let _ = self.store.save_cross_signing(&prev_cs);
                return Err(crate::MatrixError::Crypto(format!(
                    "Homeserver rejected cross-signing key upload (account authentication may be required): {e}"
                )));
            }
            let _ = self.olm.upload_keys_if_needed(http, None, true, false).await;
            self.cross_signing.sign_own_device(http, &self.olm).await?;
            self.store.load_cross_signing()?
        };

        let msk_b64 = cs
            .master_private_b64
            .clone()
            .ok_or_else(|| crate::MatrixError::Crypto("missing master cross-signing private key".into()))?;
        let ssk_b64 = cs
            .self_signing_private_b64
            .clone()
            .ok_or_else(|| crate::MatrixError::Crypto("missing self-signing private key".into()))?;
        let usk_b64 = cs
            .user_signing_private_b64
            .clone()
            .ok_or_else(|| crate::MatrixError::Crypto("missing user-signing private key".into()))?;

        // 2. Generate the SSSS key (either random or PBKDF2-derived from optional passphrase).
        let trimmed_pp = passphrase.map(str::trim).filter(|s| !s.is_empty());
        let (rk, passphrase_meta) = if let Some(pp) = trimmed_pp {
            let salt = random_alnum_id(32)?;
            let iterations: u32 = 500_000;
            let derived = RecoveryKey::from_passphrase(pp, &salt, iterations)?;
            (
                derived,
                Some(serde_json::json!({
                    "algorithm": "m.pbkdf2",
                    "salt": salt,
                    "iterations": iterations,
                    "bits": 256,
                })),
            )
        } else {
            (RecoveryKey::generate()?, None)
        };
        let recovery_key = rk.to_base58_string();

        // 3. Ensure server-side room key backup exists and we hold its decryption key.
        let mut backup_info = self.store.load_backup_info()?;
        let (backup_version, backup_priv_b64) = if !backup_info.version.is_empty()
            && !backup_info.decryption_key_b64.is_empty()
            && BackupManager::get_backup_version(http)
                .await
                .ok()
                .is_some_and(|v| v.version == backup_info.version)
        {
            (
                backup_info.version.clone(),
                backup_info.decryption_key_b64.clone(),
            )
        } else {
            let (priv_b64, pub_b64) = BackupManager::generate_backup_keypair();
            let ver = self
                .backup
                .create_backup_version_signed(http, Some(&uid), &pub_b64, &priv_b64)
                .await?;
            (ver, priv_b64)
        };

        // 4. Upload SSSS key metadata (`m.secret_storage.key.<key_id>`), all 4 encrypted
        //    secrets, and finally `m.secret_storage.default_key`.
        let key_id = random_alnum_id(32)?;
        let zero_check = ssss::encrypt_secret(&rk.0, "", &[0u8; 32])?;
        let mut key_meta = serde_json::json!({
            "algorithm": "m.secret_storage.v1.aes-hmac-sha2",
            "iv": zero_check.iv,
            "mac": zero_check.mac,
        });
        if let Some(pp_obj) = passphrase_meta {
            key_meta["passphrase"] = pp_obj;
        }
        crate::rooms::set_account_data(
            http,
            &uid,
            &format!("m.secret_storage.key.{key_id}"),
            &key_meta,
        )
        .await?;

        for (secret_name, secret_b64) in [
            ("m.cross_signing.master", msk_b64.as_str()),
            ("m.cross_signing.self_signing", ssk_b64.as_str()),
            ("m.cross_signing.user_signing", usk_b64.as_str()),
            ("m.megolm_backup.v1", backup_priv_b64.as_str()),
        ] {
            let enc = ssss::encrypt_secret(&rk.0, secret_name, secret_b64.as_bytes())?;
            crate::rooms::set_account_data(
                http,
                &uid,
                secret_name,
                &serde_json::json!({ "encrypted": { &key_id: enc } }),
            )
            .await?;
        }

        crate::rooms::set_account_data(
            http,
            &uid,
            "m.secret_storage.default_key",
            &serde_json::json!({ "key": &key_id }),
        )
        .await?;

        backup_info.version = backup_version.clone();
        backup_info.decryption_key_b64 = backup_priv_b64;
        backup_info.ssss_default_key_id = key_id.clone();
        self.store.save_backup_info(&backup_info)?;

        Ok(RecoverySetupResult {
            recovery_key,
            key_id,
            backup_version,
        })
    }

    /// Startup crypto bootstrap:
    /// 1. Upload device keys + OTKs.
    /// 2. Query own device keys to reconcile cross-signing trust.
    /// 3. Auto-sign own device with SSK if locally held.
    /// 4. If verified but missing any private cross-signing or backup secrets, request them
    ///    from our other verified/cross-signed devices via `m.secret.request`.
    pub async fn bootstrap_device_keys_and_secrets(
        &mut self,
        http: &MatrixHttp,
    ) -> Result<BootstrapCryptoResult> {
        let uid = self.olm.user_id.clone();
        if uid.is_empty() {
            return Ok(BootstrapCryptoResult::default());
        }
        let _ = self.olm.upload_keys_if_needed(http, None, true, false).await;
        if self
            .olm
            .query_device_keys(http, std::slice::from_ref(&uid))
            .await
            .is_err()
        {
            return Ok(BootstrapCryptoResult::default());
        }

        let own_verified = self
            .store
            .get_device(&uid, &self.olm.device_id)?
            .is_some_and(|d| matches!(d.trust, TrustLevel::CrossSigned | TrustLevel::Verified));
        let mut now_verified = own_verified;
        if !own_verified
            && self
                .store
                .load_cross_signing()
                .ok()
                .and_then(|cs| cs.self_signing_private_b64)
                .is_some()
        {
            match self.cross_signing.sign_own_device(http, &self.olm).await {
                Ok(()) => now_verified = true,
                Err(e) => {
                    tracing::warn!(
                        device_id = %self.olm.device_id,
                        "Auto-sign own Matrix device on startup failed: {e}"
                    );
                }
            }
        }

        let mut secret_requests = Vec::new();
        if now_verified {
            let cs_cur = self.store.load_cross_signing().unwrap_or_default();
            let bk_cur = self.store.load_backup_info().unwrap_or_default();
            let mut missing_secrets: Vec<&'static str> = Vec::new();
            if cs_cur.master_private_b64.is_none() {
                missing_secrets.push("m.cross_signing.master");
            }
            if cs_cur.self_signing_private_b64.is_none() {
                missing_secrets.push("m.cross_signing.self_signing");
            }
            if cs_cur.user_signing_private_b64.is_none() {
                missing_secrets.push("m.cross_signing.user_signing");
            }
            if bk_cur.decryption_key_b64.is_empty() {
                missing_secrets.push("m.megolm_backup.v1");
            }
            if !missing_secrets.is_empty() {
                let peer_verified_devs: Vec<String> = self
                    .store
                    .list_user_devices(&uid)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|d| {
                        d.device_id != self.olm.device_id
                            && matches!(d.trust, TrustLevel::CrossSigned | TrustLevel::Verified)
                    })
                    .map(|d| d.device_id)
                    .collect();
                if !peer_verified_devs.is_empty() {
                    let our_dev = self.olm.device_id.clone();
                    for secret_name in missing_secrets {
                        let req_id = uuid::Uuid::new_v4().to_string();
                        let body = build_secret_request(&our_dev, &req_id, secret_name);
                        let mut per_dev = BTreeMap::new();
                        for pd in &peer_verified_devs {
                            per_dev.insert(pd.clone(), body.clone());
                        }
                        let mut per_user = BTreeMap::new();
                        per_user.insert(uid.clone(), per_dev);
                        if send_to_device_batch(http, "m.secret.request", &per_user)
                            .await
                            .is_ok()
                        {
                            secret_requests.push((req_id, secret_name.to_string()));
                        }
                    }
                }
            }
        }

        Ok(BootstrapCryptoResult {
            own_verified: now_verified,
            secret_requests,
        })
    }

    /// Fetch and decrypt an SSSS account-data secret.
    /// Returns `(existed_on_server, decrypted_secret_b64)`.
    async fn fetch_and_decrypt_ssss_secret(
        http: &MatrixHttp,
        uid: &str,
        master_key: &[u8; 32],
        default_key_id: Option<&str>,
        secret_name: &str,
    ) -> (bool, Option<String>) {
        let Ok(val) = crate::rooms::get_account_data(http, uid, secret_name).await else {
            return (false, None);
        };
        let Some(enc_map) = val.get("encrypted").and_then(|v| v.as_object()) else {
            return (false, None);
        };
        if enc_map.is_empty() {
            return (false, None);
        }
        let mut candidates: Vec<(&str, &Value)> = Vec::new();
        if let Some(kid) = default_key_id
            && let Some(v) = enc_map.get(kid)
        {
            candidates.push((kid, v));
        }
        for (k, v) in enc_map {
            if default_key_id != Some(k.as_str()) {
                candidates.push((k.as_str(), v));
            }
        }
        for (_kid, enc_val) in candidates {
            let Ok(enc) = serde_json::from_value::<SsssEncryptedSecret>(enc_val.clone()) else {
                continue;
            };
            if let Ok(pt) = ssss::decrypt_secret(master_key, secret_name, &enc) {
                let s = if pt.len() == 32 {
                    STANDARD_NO_PAD.encode(&pt)
                } else if let Ok(txt) = std::str::from_utf8(&pt) {
                    let trimmed = txt.trim().trim_end_matches('=');
                    if !trimmed.is_empty() {
                        trimmed.to_string()
                    } else {
                        STANDARD_NO_PAD.encode(&pt)
                    }
                } else {
                    STANDARD_NO_PAD.encode(&pt)
                };
                if !s.is_empty() {
                    return (true, Some(s));
                }
            }
        }
        (true, None)
    }

    /// Unlock Matrix Secret Storage (SSSS) with a Base58 recovery key or PBKDF2 passphrase:
    /// decrypts cross-signing keys (`m.cross_signing.*`), signs our own device with SSK,
    /// decrypts `m.megolm_backup.v1`, and restores server-side room key backup.
    pub async fn unlock_recovery_key(
        &mut self,
        http: &MatrixHttp,
        recovery_key_or_passphrase: &str,
    ) -> Result<RecoveryUnlockResult> {
        let uid = self.olm.user_id.clone();
        if uid.is_empty() {
            return Err(MatrixError::Crypto("missing Matrix user_id".into()));
        }

        let default_key_id =
            crate::rooms::get_account_data(http, &uid, "m.secret_storage.default_key")
                .await
                .ok()
                .and_then(|v| v.get("key").and_then(|k| k.as_str()).map(ToOwned::to_owned));

        let key_meta_opt = if let Some(ref kid) = default_key_id {
            let key_type = format!("m.secret_storage.key.{kid}");
            crate::rooms::get_account_data(http, &uid, &key_type)
                .await
                .ok()
        } else {
            None
        };

        let rk = match RecoveryKey::from_base58_string(recovery_key_or_passphrase) {
            Ok(k) => k,
            Err(b58_err) => {
                if let Some(pp) = key_meta_opt.as_ref().and_then(|m| m.get("passphrase"))
                    && pp.get("algorithm").and_then(|v| v.as_str()) == Some("m.pbkdf2")
                    && let Some(salt) = pp.get("salt").and_then(|v| v.as_str())
                    && let Some(iterations) = pp.get("iterations").and_then(|v| v.as_u64())
                {
                    RecoveryKey::from_passphrase(
                        recovery_key_or_passphrase,
                        salt,
                        iterations as u32,
                    )?
                } else {
                    return Err(b58_err);
                }
            }
        };

        let (
            (msk_found, msk_opt),
            (ssk_found, ssk_opt),
            (usk_found, usk_opt),
            (bk_found, backup_opt),
        ) = tokio::join!(
            Self::fetch_and_decrypt_ssss_secret(
                http,
                &uid,
                &rk.0,
                default_key_id.as_deref(),
                "m.cross_signing.master",
            ),
            Self::fetch_and_decrypt_ssss_secret(
                http,
                &uid,
                &rk.0,
                default_key_id.as_deref(),
                "m.cross_signing.self_signing",
            ),
            Self::fetch_and_decrypt_ssss_secret(
                http,
                &uid,
                &rk.0,
                default_key_id.as_deref(),
                "m.cross_signing.user_signing",
            ),
            Self::fetch_and_decrypt_ssss_secret(
                http,
                &uid,
                &rk.0,
                default_key_id.as_deref(),
                "m.megolm_backup.v1",
            ),
        );

        let any_found = msk_found || ssk_found || usk_found || bk_found;
        let any_decrypted =
            msk_opt.is_some() || ssk_opt.is_some() || usk_opt.is_some() || backup_opt.is_some();
        if any_found && !any_decrypted {
            return Err(MatrixError::Crypto(
                "Recovery key or passphrase did not match Secret Storage (HMAC verification failed). Please double-check your key.".into(),
            ));
        }

        let mut cs = self.store.load_cross_signing().unwrap_or_default();
        let mut cs_changed = false;
        let decrypted_ssk = ssk_opt.is_some();
        if let Some(msk) = msk_opt {
            if let Ok(pub_k) = derive_ed25519_public_b64(&msk) {
                cs.master_public = Some(pub_k);
            }
            cs.master_private_b64 = Some(msk);
            cs_changed = true;
        }
        if let Some(ssk) = ssk_opt {
            if let Ok(pub_k) = derive_ed25519_public_b64(&ssk) {
                cs.self_signing_public = Some(pub_k);
            }
            cs.self_signing_private_b64 = Some(ssk);
            cs_changed = true;
        }
        if let Some(usk) = usk_opt {
            if let Ok(pub_k) = derive_ed25519_public_b64(&usk) {
                cs.user_signing_public = Some(pub_k);
            }
            cs.user_signing_private_b64 = Some(usk);
            cs_changed = true;
        }
        if cs_changed {
            self.store.save_cross_signing(&cs)?;
        }

        let mut cross_signed = false;
        if cs.self_signing_private_b64.is_some() {
            let _ = self.olm.upload_keys_if_needed(http, None, true, false).await;
            match self.cross_signing.sign_own_device(http, &self.olm).await {
                Ok(()) => cross_signed = true,
                Err(e) => {
                    if decrypted_ssk {
                        return Err(MatrixError::Crypto(format!(
                            "Recovery key decrypted SSK, but cross-signing this device failed: {e}"
                        )));
                    }
                    tracing::warn!("sign_own_device during unlock_recovery_key failed: {e}");
                }
            }
        }

        let backup_key_b64 = backup_opt.unwrap_or_else(|| STANDARD_NO_PAD.encode(rk.0));
        let mut restored_keys = 0usize;
        if let Ok(ver) = BackupManager::get_backup_version(http).await {
            let info = StoredBackupInfo {
                version: ver.version.clone(),
                decryption_key_b64: backup_key_b64.clone(),
                ssss_default_key_id: default_key_id.unwrap_or_default(),
            };
            let _ = self.store.save_backup_info(&info);
            if let Ok(n) = self
                .backup
                .restore_all_keys(http, &ver.version, &backup_key_b64)
                .await
            {
                restored_keys = n;
            }
        }

        Ok(RecoveryUnlockResult {
            restored_keys,
            cross_signed,
        })
    }

    /// Resolve the backup version & public key (from optional overrides, local store, or server)
    /// and upload all unbacked-up inbound Megolm sessions in batches.
    pub async fn upload_backup_keys_auto(
        &self,
        http: &MatrixHttp,
        version_override: Option<&str>,
        public_key_override: Option<&str>,
        batch_size: usize,
    ) -> Result<(usize, String)> {
        let (ver, pub_key) = match (
            version_override.map(str::trim).filter(|s| !s.is_empty()),
            public_key_override.map(str::trim).filter(|s| !s.is_empty()),
        ) {
            (Some(v), Some(pk)) => (v.to_string(), pk.to_string()),
            (ver_opt, _) => {
                let stored_ver = self
                    .store
                    .load_backup_info()
                    .ok()
                    .map(|b| b.version)
                    .filter(|s| !s.is_empty());
                let target_ver = ver_opt.map(ToOwned::to_owned).or(stored_ver);
                let resp: BackupVersionResponse = if let Some(ref v) = target_ver {
                    let path = format!(
                        "/_matrix/client/v3/room_keys/version/{}",
                        encode_path_segment(v)
                    );
                    http.get_json(&path).await?
                } else {
                    BackupManager::get_backup_version(http).await?
                };
                let pk = resp
                    .auth_data
                    .get("public_key")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| {
                        MatrixError::Crypto(
                            "Server backup version missing auth_data.public_key".into(),
                        )
                    })?
                    .to_string();
                (resp.version, pk)
            }
        };

        let uploaded = self
            .backup
            .upload_room_keys(http, &ver, &pub_key, batch_size.max(1))
            .await?;
        Ok((uploaded, ver))
    }

    /// Query authoritative Ed25519 keys (device key + master cross-signing key) for SAS MAC
    /// verification of `peer_user`/`peer_dev`.
    pub async fn query_peer_verification_keys(
        &self,
        http: &MatrixHttp,
        peer_user: &str,
        peer_dev: &str,
    ) -> BTreeMap<String, String> {
        let mut expected_keys = BTreeMap::new();
        if let Ok(q) = http
            .post_json::<_, Value>(
                "/_matrix/client/v3/keys/query",
                &json!({ "device_keys": { peer_user: [] } }),
            )
            .await
        {
            if let Some(mk_keys) = q["master_keys"][peer_user]["keys"].as_object() {
                for (kid, kval) in mk_keys {
                    if let Some(s) = kval.as_str() {
                        expected_keys.insert(kid.clone(), s.to_string());
                    }
                }
            }
            if let Some(dk_ed) = q["device_keys"][peer_user][peer_dev]["keys"]
                [format!("ed25519:{peer_dev}")]
                .as_str()
            {
                expected_keys.insert(format!("ed25519:{peer_dev}"), dk_ed.to_string());
            }
        }
        if self.store.get_device(peer_user, peer_dev).ok().flatten().is_none() {
            let _ = self
                .olm
                .query_device_keys(http, &[peer_user.to_string()])
                .await;
        }
        if let Ok(Some(dev)) = self.store.get_device(peer_user, peer_dev) {
            expected_keys
                .entry(format!("ed25519:{peer_dev}"))
                .or_insert(dev.ed25519_key);
        }
        if peer_user == self.olm.user_id
            && let Ok(cs) = self.store.load_cross_signing()
        {
            let msk_pub = cs.master_public.clone().or_else(|| {
                cs.master_private_b64
                    .as_deref()
                    .and_then(|p| derive_ed25519_public_b64(p).ok())
            });
            if let Some(msk) = msk_pub {
                expected_keys.entry(format!("ed25519:{msk}")).or_insert(msk);
            }
        }
        expected_keys
    }

    /// Finalize a verified peer device after mutual SAS MAC verification:
    /// marks the device `Verified`, cross-signs it (SSK for own device / USK for peer master key)
    /// or requests missing SSSS secrets if this device doesn't hold SSK yet, and sends
    /// `m.key.verification.done`.
    /// Returns any `(request_id, secret_name)` pairs dispatched so callers can track them.
    pub async fn finalize_verified_device(
        &self,
        http: &MatrixHttp,
        peer_user: &str,
        peer_dev: &str,
        transaction_id: &str,
    ) -> Vec<(String, String)> {
        let our_user = self.olm.user_id.clone();
        if self.store.get_device(peer_user, peer_dev).ok().flatten().is_none() {
            let _ = self
                .olm
                .query_device_keys(http, &[peer_user.to_string()])
                .await;
        }
        if let Ok(Some(mut dev)) = self.store.get_device(peer_user, peer_dev) {
            dev.trust = TrustLevel::Verified;
            let _ = self.store.save_device(&dev);
        }

        let mut sent_secret_requests = Vec::new();
        // Cross-sign BEFORE sending m.key.verification.done so Element X immediately
        // sees its SSK signature on /keys/query when it receives done.
        let cs = self.store.load_cross_signing().unwrap_or_default();
        if peer_user == our_user {
            if cs.self_signing_private_b64.is_some() {
                match self
                    .cross_signing
                    .sign_own_other_device(http, peer_dev)
                    .await
                {
                    Ok(()) => {
                        let _ = self
                            .olm
                            .query_device_keys(http, std::slice::from_ref(&our_user))
                            .await;
                    }
                    Err(e) => {
                        tracing::warn!("Failed to cross-sign verified device {peer_dev}: {e}");
                    }
                }
            } else if let Ok(reqs) = self
                .request_secrets(http, &[], Some(&our_user), Some(peer_dev))
                .await
            {
                sent_secret_requests = reqs;
            }
        } else if cs.user_signing_private_b64.is_some()
            && let Ok(q) = http
                .post_json::<_, Value>(
                    "/_matrix/client/v3/keys/query",
                    &json!({ "device_keys": { peer_user: [] } }),
                )
                .await
        {
            let mk = q["master_keys"][peer_user].clone();
            if mk.is_object() {
                let _ = self
                    .cross_signing
                    .sign_user_master_key(http, peer_user, &mk)
                    .await;
            }
        }

        let mut done_user = BTreeMap::new();
        let mut done_dev = BTreeMap::new();
        done_dev.insert(
            peer_dev.to_string(),
            json!({ "transaction_id": transaction_id }),
        );
        done_user.insert(peer_user.to_string(), done_dev);
        let _ = send_to_device_batch(http, "m.key.verification.done", &done_user).await;
        sent_secret_requests
    }

    /// Send `m.secret.request` to-device events for the requested secrets (or all 4 standard
    /// secrets if `secret_names` is empty) and return `(request_id, secret_name)` pairs.
    pub async fn request_secrets(
        &self,
        http: &MatrixHttp,
        secret_names: &[String],
        target_user_id: Option<&str>,
        target_device_id: Option<&str>,
    ) -> Result<Vec<(String, String)>> {
        let own_uid = &self.olm.user_id;
        if own_uid.is_empty() {
            return Err(MatrixError::Crypto("missing Matrix user_id".into()));
        }
        let names: Vec<String> = if secret_names.is_empty() {
            STANDARD_SECRET_NAMES
                .iter()
                .map(|s| (*s).to_string())
                .collect()
        } else {
            secret_names.to_vec()
        };
        let target_user = target_user_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(own_uid.as_str());
        let target_dev = target_device_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("*");

        let mut sent = Vec::with_capacity(names.len());
        for name in names {
            let req_id = uuid::Uuid::new_v4().to_string();
            let content = build_secret_request(&self.olm.device_id, &req_id, &name);
            send_to_device(http, "m.secret.request", target_user, target_dev, &content).await?;
            sent.push((req_id, name));
        }
        Ok(sent)
    }

    /// Answer an incoming `m.secret.request` from one of our own verified/cross-signed devices
    /// with an Olm-encrypted `m.secret.send`. Returns `Ok(true)` if a secret was sent.
    pub async fn handle_incoming_secret_request(
        &self,
        http: &MatrixHttp,
        requesting_device_id: &str,
        request_id: &str,
        secret_name: &str,
    ) -> Result<bool> {
        let our_user = &self.olm.user_id;
        if our_user.is_empty() {
            return Ok(false);
        }
        let is_verified = self
            .store
            .get_device(our_user, requesting_device_id)?
            .is_some_and(|d| matches!(d.trust, TrustLevel::Verified | TrustLevel::CrossSigned));
        if !is_verified {
            return Ok(false);
        }

        let secret_opt = match secret_name {
            "m.cross_signing.master" => self
                .store
                .load_cross_signing()
                .ok()
                .and_then(|cs| cs.master_private_b64)
                .filter(|s| !s.is_empty()),
            "m.cross_signing.self_signing" => self
                .store
                .load_cross_signing()
                .ok()
                .and_then(|cs| cs.self_signing_private_b64)
                .filter(|s| !s.is_empty()),
            "m.cross_signing.user_signing" => self
                .store
                .load_cross_signing()
                .ok()
                .and_then(|cs| cs.user_signing_private_b64)
                .filter(|s| !s.is_empty()),
            "m.megolm_backup.v1" => self
                .store
                .load_backup_info()
                .ok()
                .map(|b| b.decryption_key_b64)
                .filter(|s| !s.is_empty()),
            _ => None,
        };

        if let Some(secret) = secret_opt {
            let content = build_secret_send(request_id, &secret);
            self.send_encrypted_to_device_event(
                http,
                our_user,
                requesting_device_id,
                "m.secret.send",
                &content,
            )
            .await?;
            return Ok(true);
        }
        Ok(false)
    }

    /// Apply an Olm-encrypted `m.secret.send` received from one of our own verified/cross-signed
    /// devices for a previously requested `secret_name`.
    pub async fn handle_incoming_secret_send(
        &self,
        http: &MatrixHttp,
        dec: &DecryptedToDevice,
        secret_name: &str,
    ) -> Result<SecretApplyResult> {
        let our_user = &self.olm.user_id;
        if our_user.is_empty() || dec.sender != *our_user {
            return Ok(SecretApplyResult::default());
        }
        let ss = parse_secret_send(&dec.content)?;
        let sender_verified = self
            .store
            .list_user_devices(our_user)?
            .into_iter()
            .any(|d| {
                d.curve25519_key == dec.sender_curve25519_key
                    && matches!(d.trust, TrustLevel::Verified | TrustLevel::CrossSigned)
            });
        if !sender_verified {
            return Ok(SecretApplyResult::default());
        }

        let mut res = SecretApplyResult {
            applied: true,
            ..Default::default()
        };
        match secret_name {
            "m.cross_signing.master" => {
                let mut cs = self.store.load_cross_signing().unwrap_or_default();
                if let Ok(pub_k) = derive_ed25519_public_b64(&ss.secret) {
                    cs.master_public = Some(pub_k);
                }
                cs.master_private_b64 = Some(ss.secret);
                self.store.save_cross_signing(&cs)?;
            }
            "m.cross_signing.self_signing" => {
                let mut cs = self.store.load_cross_signing().unwrap_or_default();
                if let Ok(pub_k) = derive_ed25519_public_b64(&ss.secret) {
                    cs.self_signing_public = Some(pub_k);
                }
                cs.self_signing_private_b64 = Some(ss.secret);
                self.store.save_cross_signing(&cs)?;
                res.signed_own_device = self
                    .cross_signing
                    .sign_own_device(http, &self.olm)
                    .await
                    .is_ok();
            }
            "m.cross_signing.user_signing" => {
                let mut cs = self.store.load_cross_signing().unwrap_or_default();
                if let Ok(pub_k) = derive_ed25519_public_b64(&ss.secret) {
                    cs.user_signing_public = Some(pub_k);
                }
                cs.user_signing_private_b64 = Some(ss.secret);
                self.store.save_cross_signing(&cs)?;
            }
            "m.megolm_backup.v1" => {
                let mut info = self.store.load_backup_info().unwrap_or_default();
                info.decryption_key_b64 = ss.secret;
                if info.version.is_empty()
                    && let Ok(latest) = BackupManager::get_backup_version(http).await
                {
                    info.version = latest.version;
                }
                self.store.save_backup_info(&info)?;
                if !info.version.is_empty()
                    && let Ok(n) = self
                        .backup
                        .restore_all_keys(http, &info.version, &info.decryption_key_b64)
                        .await
                {
                    res.restored_keys = n;
                }
            }
            _ => {
                res.applied = false;
            }
        }
        Ok(res)
    }
}
