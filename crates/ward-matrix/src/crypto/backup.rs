//! Server-Side Room Key Backup (`m.megolm_backup.v1.curve25519-aes-sha2` via
//! `vodozemac::pk_encryption`) and Element-compatible encrypted key export/import.

use crate::crypto::megolm::MegolmMachine;
use crate::crypto::store::{CryptoStore, StoredInboundMegolm};
use crate::http::{MatrixHttp, encode_path_segment};
use crate::media::aes_256_ctr_xor;
use crate::{MatrixError, Result};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD};
use hmac::{Hmac, KeyInit, Mac};
use pbkdf2::pbkdf2_hmac;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Sha256, Sha512};
use std::collections::BTreeMap;
use std::sync::Arc;
use vodozemac::megolm::{
    ExportedSessionKey, InboundGroupSession, InboundGroupSessionPickle, SessionConfig,
};
use vodozemac::pk_encryption::{Message as PkMessage, PkDecryption, PkEncryption};
use vodozemac::{Curve25519PublicKey, Curve25519SecretKey};
use zeroize::Zeroize;

type HmacSha256 = Hmac<Sha256>;

const EXPORT_HEADER: &str = "-----BEGIN MEGOLM SESSION DATA-----";
const EXPORT_FOOTER: &str = "-----END MEGOLM SESSION DATA-----";

#[derive(Debug, Clone, Deserialize)]
pub struct BackupVersionResponse {
    pub version: String,
    pub algorithm: String,
    pub auth_data: Value,
    #[serde(default)]
    pub count: u64,
    #[serde(default)]
    pub etag: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportedRoomKeyJson {
    pub algorithm: String,
    pub sender_key: String,
    pub sender_claimed_keys: BTreeMap<String, String>,
    pub forwarding_curve25519_key_chain: Vec<String>,
    pub room_id: String,
    pub session_id: String,
    pub session_key: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct BackupSessionPayload {
    pub algorithm: String,
    pub sender_key: String,
    #[serde(default)]
    pub sender_claimed_keys: BTreeMap<String, String>,
    #[serde(default)]
    pub forwarding_curve25519_key_chain: Vec<String>,
    pub session_key: String,
}

pub struct BackupManager {
    pickle_key: [u8; 32],
    store: Arc<dyn CryptoStore>,
}

impl BackupManager {
    pub fn new(pickle_key: [u8; 32], store: Arc<dyn CryptoStore>) -> Self {
        Self { pickle_key, store }
    }

    /// Generate a fresh Curve25519 backup keypair, returning `(private_key_b64, public_key_b64)`.
    pub fn generate_backup_keypair() -> (String, String) {
        let dec = PkDecryption::new();
        let priv_b64 = STANDARD_NO_PAD.encode(*dec.secret_key().to_bytes());
        let pub_b64 = dec.public_key().to_base64();
        (priv_b64, pub_b64)
    }

    pub async fn get_backup_version(http: &MatrixHttp) -> Result<BackupVersionResponse> {
        http.get_json("/_matrix/client/v3/room_keys/version").await
    }

    pub async fn create_backup_version(
        &self,
        http: &MatrixHttp,
        public_key_b64: &str,
        private_key_b64: &str,
    ) -> Result<String> {
        self.create_backup_version_signed(http, None, public_key_b64, private_key_b64)
            .await
    }

    /// Create a new `m.megolm_backup.v1.curve25519-aes-sha2` room key backup version on the
    /// homeserver, optionally signing `auth_data` with our account's cross-signing Master Key
    /// so Element / Element X automatically trusts the backup.
    pub async fn create_backup_version_signed(
        &self,
        http: &MatrixHttp,
        user_id: Option<&str>,
        public_key_b64: &str,
        private_key_b64: &str,
    ) -> Result<String> {
        #[derive(Deserialize)]
        struct CreateResp {
            version: String,
        }
        let mut auth_data = json!({
            "public_key": public_key_b64,
        });
        if let Some(uid) = user_id
            && let Ok(cs) = self.store.load_cross_signing()
            && let Some(msk_b64) = cs.master_private_b64.as_deref()
            && let Ok(raw) = STANDARD_NO_PAD.decode(msk_b64.trim_end_matches('='))
            && let Ok(arr) = <[u8; 32]>::try_from(raw.as_slice())
        {
            let msk = vodozemac::Ed25519SecretKey::from_slice(&arr);
            let msk_pub = msk.public_key().to_base64();
            let _ = crate::crypto::canonical_json::sign_json_with_vodozemac(
                &mut auth_data,
                &msk,
                uid,
                &format!("ed25519:{msk_pub}"),
            );
        }
        let body = json!({
            "algorithm": "m.megolm_backup.v1.curve25519-aes-sha2",
            "auth_data": auth_data,
        });
        let resp: CreateResp = http
            .post_json("/_matrix/client/v3/room_keys/version", &body)
            .await?;

        let mut info = self.store.load_backup_info()?;
        info.version = resp.version.clone();
        info.decryption_key_b64 = private_key_b64.to_string();
        self.store.save_backup_info(&info)?;
        Ok(resp.version)
    }

    /// Encrypt and upload all unbacked-up inbound Megolm sessions in batches of `batch_size`.
    pub async fn upload_room_keys(
        &self,
        http: &MatrixHttp,
        version: &str,
        public_key_b64: &str,
        batch_size: usize,
    ) -> Result<usize> {
        let pending = self.store.list_unbacked_up_megolm()?;
        if pending.is_empty() {
            return Ok(0);
        }
        let pub_key = Curve25519PublicKey::from_base64(public_key_b64)
            .map_err(|e| MatrixError::Crypto(format!("invalid backup public key: {e}")))?;
        let enc = PkEncryption::from_key(pub_key);
        let chunk_len = batch_size.max(1);
        let path = format!(
            "/_matrix/client/v3/room_keys/keys?version={}",
            encode_path_segment(version)
        );
        let mut total = 0usize;

        for chunk in pending.chunks(chunk_len) {
            let mut rooms_map: BTreeMap<String, BTreeMap<String, Value>> = BTreeMap::new();
            let mut uploaded = Vec::with_capacity(chunk.len());

            for stored in chunk {
                let igp =
                    InboundGroupSessionPickle::from_encrypted(&stored.pickle, &self.pickle_key)
                        .map_err(|e| {
                            MatrixError::Crypto(format!("unpickle Megolm for backup failed: {e}"))
                        })?;
                let inbound = InboundGroupSession::from_pickle(igp);
                let exported = inbound.export_at_first_known_index();
                let payload = BackupSessionPayload {
                    algorithm: "m.megolm.v1.aes-sha2".to_string(),
                    sender_key: stored.sender_key.clone(),
                    sender_claimed_keys: BTreeMap::new(),
                    forwarding_curve25519_key_chain: stored.forwarding_chain.clone(),
                    session_key: exported.to_base64(),
                };
                let pt = serde_json::to_string(&payload)
                    .map_err(|e| MatrixError::Serialization(e.to_string()))?;
                let pk_msg = enc
                    .encrypt(pt.as_bytes())
                    .map_err(|e| MatrixError::Crypto(format!("PkEncryption failed: {e}")))?;

                let session_data = json!({
                    "first_message_index": inbound.first_known_index(),
                    "forwarded_count": stored.forwarding_chain.len(),
                    "is_verified": false,
                    "session_data": {
                        "ephemeral": pk_msg.ephemeral_key.to_base64(),
                        "ciphertext": STANDARD_NO_PAD.encode(&pk_msg.ciphertext),
                        "mac": STANDARD_NO_PAD.encode(&pk_msg.mac),
                    }
                });

                rooms_map
                    .entry(stored.room_id.clone())
                    .or_default()
                    .insert(stored.session_id.clone(), session_data);
                uploaded.push((
                    stored.room_id.clone(),
                    stored.sender_key.clone(),
                    stored.session_id.clone(),
                ));
            }

            let _: Value = http.put_json(&path, &json!({ "rooms": rooms_map })).await?;
            for (r, sk, sid) in &uploaded {
                self.store.mark_megolm_backed_up(r, sk, sid)?;
            }
            total += uploaded.len();
        }

        Ok(total)
    }

    /// Encrypt and upload all unbacked-up inbound Megolm sessions to the server backup.
    pub async fn backup_pending_sessions(
        &self,
        http: &MatrixHttp,
        version: &str,
        public_key_b64: &str,
    ) -> Result<usize> {
        self.upload_room_keys(http, version, public_key_b64, usize::MAX)
            .await
    }

    /// Restore all Megolm sessions from server-side key backup using the Curve25519
    /// backup decryption key.
    pub async fn restore_all_keys(
        &self,
        http: &MatrixHttp,
        version: &str,
        private_key_b64: &str,
    ) -> Result<usize> {
        let sk_bytes = STANDARD_NO_PAD
            .decode(private_key_b64.trim_end_matches('='))
            .map_err(|e| MatrixError::Crypto(format!("invalid backup private key base64: {e}")))?;
        let sk_arr: [u8; 32] = sk_bytes
            .try_into()
            .map_err(|_| MatrixError::Crypto("invalid backup private key length".into()))?;
        let sk = Curve25519SecretKey::from_slice(&sk_arr);
        let dec = PkDecryption::from_key(sk);

        let path = format!(
            "/_matrix/client/v3/room_keys/keys?version={}",
            encode_path_segment(version)
        );
        let resp: Value = http.get_json(&path).await?;
        let mut restored = 0usize;

        if let Some(rooms) = resp["rooms"].as_object() {
            for (room_id, room_val) in rooms {
                if let Some(sessions) = room_val["sessions"].as_object() {
                    for (session_id, sess_val) in sessions {
                        let sd = &sess_val["session_data"];
                        let Some(ephem_b64) = sd["ephemeral"].as_str() else {
                            continue;
                        };
                        let Some(ct_b64) = sd["ciphertext"].as_str() else {
                            continue;
                        };
                        let Some(mac_b64) = sd["mac"].as_str() else {
                            continue;
                        };
                        let Ok(ephem) = Curve25519PublicKey::from_base64(ephem_b64) else {
                            continue;
                        };
                        let Ok(ciphertext) = STANDARD_NO_PAD.decode(ct_b64.trim_end_matches('='))
                        else {
                            continue;
                        };
                        let Ok(mac) = STANDARD_NO_PAD.decode(mac_b64.trim_end_matches('=')) else {
                            continue;
                        };
                        let msg = PkMessage {
                            ephemeral_key: ephem,
                            ciphertext,
                            mac,
                        };
                        let Ok(pt) = dec.decrypt(&msg) else {
                            continue;
                        };
                        let Ok(payload) = serde_json::from_slice::<BackupSessionPayload>(&pt)
                        else {
                            continue;
                        };
                        let Ok(exp) = ExportedSessionKey::from_base64(&payload.session_key) else {
                            continue;
                        };
                        let inbound = InboundGroupSession::import(&exp, SessionConfig::version_1());
                        if inbound.session_id() != *session_id {
                            continue;
                        }
                        MegolmMachine::save_or_merge_inbound(
                            self.store.as_ref(),
                            &self.pickle_key,
                            room_id,
                            &payload.sender_key,
                            session_id,
                            inbound,
                            payload.forwarding_curve25519_key_chain,
                            true,
                        )?;
                        restored += 1;
                    }
                }
            }
        }
        Ok(restored)
    }

    /// Unpickle `StoredInboundMegolm` records and convert them into Element-compatible
    /// `ExportedRoomKeyJson` entries (`export_at_first_known_index().to_base64()`).
    pub fn export_stored_sessions(
        &self,
        sessions: &[StoredInboundMegolm],
    ) -> Result<Vec<ExportedRoomKeyJson>> {
        let mut out = Vec::with_capacity(sessions.len());
        for s in sessions {
            let Ok(igp) = InboundGroupSessionPickle::from_encrypted(&s.pickle, &self.pickle_key)
            else {
                continue;
            };
            let inbound = InboundGroupSession::from_pickle(igp);
            let exported = inbound.export_at_first_known_index();
            out.push(ExportedRoomKeyJson {
                algorithm: "m.megolm.v1.aes-sha2".to_string(),
                sender_key: s.sender_key.clone(),
                sender_claimed_keys: BTreeMap::new(),
                forwarding_curve25519_key_chain: s.forwarding_chain.clone(),
                room_id: s.room_id.clone(),
                session_id: s.session_id.clone(),
                session_key: exported.to_base64(),
            });
        }
        Ok(out)
    }

    /// Export Megolm sessions into an Element-compatible encrypted key file (`BEGIN MEGOLM SESSION DATA`).
    pub fn export_encrypted_key_file(
        sessions: &[ExportedRoomKeyJson],
        passphrase: &str,
        rounds: u32,
    ) -> Result<String> {
        let json_bytes = serde_json::to_vec(sessions)
            .map_err(|e| MatrixError::Serialization(e.to_string()))?;

        let mut salt = [0u8; 16];
        let mut iv = [0u8; 16];
        getrandom::fill(&mut salt).map_err(|e| MatrixError::Crypto(e.to_string()))?;
        getrandom::fill(&mut iv).map_err(|e| MatrixError::Crypto(e.to_string()))?;
        iv[8] &= 0x7F;

        let mut derived = [0u8; 64];
        pbkdf2_hmac::<Sha512>(passphrase.as_bytes(), &salt, rounds.max(1), &mut derived);
        let mut aes_key: [u8; 32] = derived[..32].try_into().unwrap();
        let mut hmac_key: [u8; 32] = derived[32..].try_into().unwrap();
        derived.zeroize();

        let ciphertext = aes_256_ctr_xor(&aes_key, &iv, &json_bytes);
        aes_key.zeroize();

        let mut payload = Vec::with_capacity(1 + 16 + 16 + 4 + ciphertext.len() + 32);
        payload.push(0x01); // version 1
        payload.extend_from_slice(&salt);
        payload.extend_from_slice(&iv);
        payload.extend_from_slice(&rounds.max(1).to_be_bytes());
        payload.extend_from_slice(&ciphertext);

        let mut mac = <HmacSha256 as KeyInit>::new_from_slice(&hmac_key)
            .map_err(|e| MatrixError::Crypto(e.to_string()))?;
        hmac_key.zeroize();
        mac.update(&payload);
        payload.extend_from_slice(&mac.finalize().into_bytes());

        let b64 = STANDARD.encode(&payload);
        let wrapped = b64
            .as_bytes()
            .chunks(72)
            .map(|c| std::str::from_utf8(c).unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");

        Ok(format!("{EXPORT_HEADER}\n{wrapped}\n{EXPORT_FOOTER}"))
    }

    /// Import an Element-compatible encrypted key file into `CryptoStore`.
    pub fn import_encrypted_key_file(
        &self,
        _megolm: &MegolmMachine,
        file_text: &str,
        passphrase: &str,
    ) -> Result<usize> {
        let body: String = file_text
            .lines()
            .filter(|l| {
                let t = l.trim();
                !t.is_empty() && t != EXPORT_HEADER && t != EXPORT_FOOTER
            })
            .collect();
        let raw = STANDARD
            .decode(body.trim())
            .map_err(|e| MatrixError::Crypto(format!("invalid key export base64: {e}")))?;
        if raw.len() < 1 + 16 + 16 + 4 + 32 || raw[0] != 0x01 {
            return Err(MatrixError::Crypto("invalid key export header/length".into()));
        }

        let salt = &raw[1..17];
        let iv: [u8; 16] = raw[17..33].try_into().unwrap();
        let rounds = u32::from_be_bytes(raw[33..37].try_into().unwrap());
        let ct = &raw[37..raw.len() - 32];
        let tag = &raw[raw.len() - 32..];

        let mut derived = [0u8; 64];
        pbkdf2_hmac::<Sha512>(passphrase.as_bytes(), salt, rounds.max(1), &mut derived);
        let mut aes_key: [u8; 32] = derived[..32].try_into().unwrap();
        let mut hmac_key: [u8; 32] = derived[32..].try_into().unwrap();
        derived.zeroize();

        let mut mac = <HmacSha256 as KeyInit>::new_from_slice(&hmac_key)
            .map_err(|e| MatrixError::Crypto(e.to_string()))?;
        hmac_key.zeroize();
        mac.update(&raw[..raw.len() - 32]);
        if mac.verify_slice(tag).is_err() {
            aes_key.zeroize();
            return Err(MatrixError::Crypto(
                "key export passphrase/HMAC check failed".into(),
            ));
        }

        let pt = aes_256_ctr_xor(&aes_key, &iv, ct);
        aes_key.zeroize();
        let entries: Vec<ExportedRoomKeyJson> = serde_json::from_slice(&pt)
            .map_err(|e| MatrixError::Serialization(e.to_string()))?;

        let mut count = 0usize;
        for entry in entries {
            if let Ok(exp) = ExportedSessionKey::from_base64(&entry.session_key) {
                let inbound = InboundGroupSession::import(&exp, SessionConfig::version_1());
                if !entry.session_id.is_empty() && inbound.session_id() != entry.session_id {
                    continue;
                }
                let sid = if entry.session_id.is_empty() {
                    inbound.session_id()
                } else {
                    entry.session_id
                };
                MegolmMachine::save_or_merge_inbound(
                    self.store.as_ref(),
                    &self.pickle_key,
                    &entry.room_id,
                    &entry.sender_key,
                    &sid,
                    inbound,
                    entry.forwarding_curve25519_key_chain,
                    false,
                )?;
                count += 1;
            }
        }
        Ok(count)
    }
}
