//! Interactive Verification: SAS Emoji (`m.sas.v1`) and QR Code (`m.qr_code.*`
//! / `m.reciprocate.v1`) for both to-device and in-room verification flows.

use crate::crypto::MatrixCryptoMachine;
use crate::crypto::canonical_json::to_canonical_json;
use crate::crypto::olm::{DecryptedToDevice, send_to_device_batch};
use crate::crypto::store::TrustLevel;
use crate::http::MatrixHttp;
use crate::sync::SyncUpdate;
use crate::{MatrixError, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap};
use tokio::sync::Mutex as AsyncMutex;
use vodozemac::Curve25519PublicKey;
use vodozemac::sas::{EstablishedSas, Mac, Sas};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SasEmoji {
    pub index: u8,
    pub symbol: &'static str,
    pub description: &'static str,
}

/// Official 64-entry Matrix SAS emoji table (CS spec Appendix).
pub const MATRIX_SAS_EMOJIS: [(&str, &str); 64] = [
    ("🐶", "Dog"), ("🐱", "Cat"), ("🦁", "Lion"), ("🐴", "Horse"),
    ("🦄", "Unicorn"), ("🐷", "Pig"), ("🐘", "Elephant"), ("🐰", "Rabbit"),
    ("🐼", "Panda"), ("🐓", "Rooster"), ("🐧", "Penguin"), ("🐢", "Turtle"),
    ("🐟", "Fish"), ("🐙", "Octopus"), ("🦋", "Butterfly"), ("🌷", "Flower"),
    ("🌳", "Tree"), ("🌵", "Cactus"), ("🍄", "Mushroom"), ("🌏", "Globe"),
    ("🌙", "Moon"), ("☁️", "Cloud"), ("🔥", "Fire"), ("🍌", "Banana"),
    ("🍎", "Apple"), ("🍓", "Strawberry"), ("🌽", "Corn"), ("🍕", "Pizza"),
    ("🎂", "Cake"), ("❤️", "Heart"), ("😀", "Smiley"), ("🤖", "Robot"),
    ("🎩", "Hat"), ("👓", "Glasses"), ("🔧", "Spanner"), ("🎅", "Santa"),
    ("👍", "Thumbs Up"), ("☂️", "Umbrella"), ("⌛", "Hourglass"), ("⏰", "Clock"),
    ("🎁", "Gift"), ("💡", "Light Bulb"), ("📕", "Book"), ("✏️", "Pencil"),
    ("📎", "Paperclip"), ("✂️", "Scissors"), ("🔒", "Lock"), ("🔑", "Key"),
    ("🔨", "Hammer"), ("☎️", "Telephone"), ("🏁", "Flag"), ("🚂", "Train"),
    ("🚲", "Bicycle"), ("✈️", "Aeroplane"), ("🚀", "Rocket"), ("🏆", "Trophy"),
    ("⚽", "Ball"), ("🎸", "Guitar"), ("🎺", "Trumpet"), ("🔔", "Bell"),
    ("⚓", "Anchor"), ("🎧", "Headphones"), ("📁", "Folder"), ("📌", "Pin"),
];

pub fn emoji_from_index(idx: u8) -> SasEmoji {
    let i = (idx as usize) % 64;
    let (symbol, description) = MATRIX_SAS_EMOJIS[i];
    SasEmoji {
        index: idx,
        symbol,
        description,
    }
}

/// SAS verification session wrapping `vodozemac::sas::Sas` / `EstablishedSas`.
pub struct SasVerification {
    pub transaction_id: String,
    pub our_user_id: String,
    pub our_device_id: String,
    pub peer_user_id: String,
    pub peer_device_id: String,
    pending: Option<Sas>,
    established: Option<EstablishedSas>,
}

impl SasVerification {
    pub fn new(
        transaction_id: impl Into<String>,
        our_user_id: impl Into<String>,
        our_device_id: impl Into<String>,
        peer_user_id: impl Into<String>,
        peer_device_id: impl Into<String>,
    ) -> Self {
        Self {
            transaction_id: transaction_id.into(),
            our_user_id: our_user_id.into(),
            our_device_id: our_device_id.into(),
            peer_user_id: peer_user_id.into(),
            peer_device_id: peer_device_id.into(),
            pending: Some(Sas::new()),
            established: None,
        }
    }

    pub fn our_public_key_b64(&self) -> Result<String> {
        let sas = self
            .pending
            .as_ref()
            .ok_or_else(|| MatrixError::Crypto("SAS already established".into()))?;
        Ok(sas.public_key().to_base64())
    }

    /// Compute the `m.key.verification.accept` commitment:
    /// `base64_unpadded(SHA256(our_public_key || canonical_json(start_content)))`.
    pub fn compute_commitment(&self, start_content: &Value) -> Result<String> {
        let pk = self.our_public_key_b64()?;
        let canon = to_canonical_json(start_content)?;
        let mut hasher = Sha256::new();
        hasher.update(pk.as_bytes());
        hasher.update(canon.as_bytes());
        Ok(STANDARD_NO_PAD.encode(hasher.finalize()))
    }

    /// Verify a peer's `m.key.verification.accept` commitment against their revealed
    /// `m.key.verification.key` public key and our `m.key.verification.start` content
    /// (Matrix CS spec §11.12.6.2.1).
    pub fn verify_commitment(
        peer_public_key_b64: &str,
        our_start_content: &Value,
        expected_commitment: &str,
    ) -> Result<()> {
        let canon = to_canonical_json(our_start_content)?;
        let mut hasher = Sha256::new();
        hasher.update(peer_public_key_b64.as_bytes());
        hasher.update(canon.as_bytes());
        let computed = STANDARD_NO_PAD.encode(hasher.finalize());
        if computed != expected_commitment.trim().trim_end_matches('=') {
            return Err(MatrixError::Crypto(
                "SAS commitment verification failed (m.mismatched_commitment)".into(),
            ));
        }
        Ok(())
    }

    /// Complete Diffie-Hellman with the peer's Curve25519 ephemeral public key.
    pub fn accept_peer_key(&mut self, peer_public_key_b64: &str) -> Result<()> {
        let sas = self
            .pending
            .take()
            .ok_or_else(|| MatrixError::Crypto("SAS already established".into()))?;
        let peer_pk = Curve25519PublicKey::from_base64(peer_public_key_b64)
            .map_err(|e| MatrixError::Crypto(format!("invalid SAS peer key: {e}")))?;
        let est = sas
            .diffie_hellman(peer_pk)
            .map_err(|e| MatrixError::Crypto(format!("SAS DH failed: {e}")))?;
        self.established = Some(est);
        Ok(())
    }

    /// Derive the 7 canonical Matrix SAS emojis and 3 decimal numbers.
    pub fn sas_emojis_and_decimals(&self, we_started: bool) -> Result<(Vec<SasEmoji>, (u16, u16, u16))> {
        let est = self
            .established
            .as_ref()
            .ok_or_else(|| MatrixError::Crypto("SAS not yet established".into()))?;
        let our_pk = est.our_public_key().to_base64();
        let their_pk = est.their_public_key().to_base64();

        let (first, second) = if we_started {
            (
                format!("{}|{}|{}", self.our_user_id, self.our_device_id, our_pk),
                format!("{}|{}|{}", self.peer_user_id, self.peer_device_id, their_pk),
            )
        } else {
            (
                format!("{}|{}|{}", self.peer_user_id, self.peer_device_id, their_pk),
                format!("{}|{}|{}", self.our_user_id, self.our_device_id, our_pk),
            )
        };
        let info = format!(
            "MATRIX_KEY_VERIFICATION_SAS|{first}|{second}|{}",
            self.transaction_id
        );
        let bytes = est.bytes(&info);
        let emojis = bytes
            .emoji_indices()
            .into_iter()
            .map(emoji_from_index)
            .collect();
        let decimals = bytes.decimals();
        Ok((emojis, decimals))
    }

    /// Compute MACs for our verified key IDs (`ed25519:...` -> `key_b64`).
    pub fn calculate_macs(&self, keys: &BTreeMap<String, String>) -> Result<(BTreeMap<String, String>, String)> {
        let est = self
            .established
            .as_ref()
            .ok_or_else(|| MatrixError::Crypto("SAS not yet established".into()))?;
        let base_info = format!(
            "MATRIX_KEY_VERIFICATION_MAC{}{}{}{}{}",
            self.our_user_id,
            self.our_device_id,
            self.peer_user_id,
            self.peer_device_id,
            self.transaction_id
        );

        let mut macs = BTreeMap::new();
        let mut key_ids: Vec<String> = keys.keys().cloned().collect();
        key_ids.sort();

        for (key_id, key_val) in keys {
            let info = format!("{base_info}{key_id}");
            let mac = est.calculate_mac(key_val, &info);
            macs.insert(key_id.clone(), mac.to_base64());
        }
        let keys_mac = est
            .calculate_mac(&key_ids.join(","), &format!("{base_info}KEY_IDS"))
            .to_base64();
        Ok((macs, keys_mac))
    }

    /// Verify the peer's MACs against their expected public keys.
    pub fn verify_peer_macs(
        &self,
        expected_keys: &BTreeMap<String, String>,
        received_macs: &BTreeMap<String, String>,
        received_keys_mac: &str,
    ) -> Result<()> {
        if received_macs.is_empty() {
            return Err(MatrixError::Crypto(
                "peer sent empty verification MAC map".into(),
            ));
        }
        let est = self
            .established
            .as_ref()
            .ok_or_else(|| MatrixError::Crypto("SAS not yet established".into()))?;
        let base_info = format!(
            "MATRIX_KEY_VERIFICATION_MAC{}{}{}{}{}",
            self.peer_user_id,
            self.peer_device_id,
            self.our_user_id,
            self.our_device_id,
            self.transaction_id
        );

        let mut key_ids: Vec<String> = received_macs.keys().cloned().collect();
        key_ids.sort();
        let keys_mac = Mac::from_base64(received_keys_mac.trim().trim_end_matches('='))
            .map_err(|e| MatrixError::Crypto(format!("invalid keys MAC: {e}")))?;
        est.verify_mac(&key_ids.join(","), &format!("{base_info}KEY_IDS"), &keys_mac)
            .map_err(|e| MatrixError::Crypto(format!("KEY_IDS MAC mismatch: {e}")))?;

        for (key_id, mac_b64) in received_macs {
            let key_val = expected_keys.get(key_id).ok_or_else(|| {
                MatrixError::Crypto(format!("unexpected verified key_id: {key_id}"))
            })?;
            let mac = Mac::from_base64(mac_b64.trim().trim_end_matches('='))
                .map_err(|e| MatrixError::Crypto(format!("invalid MAC base64: {e}")))?;
            let info = format!("{base_info}{key_id}");
            est.verify_mac(key_val, &info, &mac)
                .map_err(|e| MatrixError::Crypto(format!("MAC mismatch for {key_id}: {e}")))?;
        }
        Ok(())
    }
}

/// Matrix QR Code Verification Mode (CS spec).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum QrVerificationMode {
    VerifyOtherUser = 0x00,
    SelfVerifyWithMasterKey = 0x01,
    SelfVerifyWithoutMasterKey = 0x02,
}

/// Binary QR Code payload (`MATRIX` + `0x02` + mode + txn_id + key1 + key2 + secret).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrCodeData {
    pub mode: QrVerificationMode,
    pub transaction_id: String,
    pub first_key: [u8; 32],
    pub second_key: [u8; 32],
    pub shared_secret: Vec<u8>,
}

impl QrCodeData {
    pub fn encode(&self) -> Vec<u8> {
        let txn_bytes = self.transaction_id.as_bytes();
        let mut out = Vec::with_capacity(6 + 1 + 1 + 2 + txn_bytes.len() + 32 + 32 + self.shared_secret.len());
        out.extend_from_slice(b"MATRIX");
        out.push(0x02);
        out.push(self.mode as u8);
        out.extend_from_slice(&(txn_bytes.len() as u16).to_be_bytes());
        out.extend_from_slice(txn_bytes);
        out.extend_from_slice(&self.first_key);
        out.extend_from_slice(&self.second_key);
        out.extend_from_slice(&self.shared_secret);
        out
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 6 + 1 + 1 + 2 + 64 + 8 {
            return Err(MatrixError::Crypto("QR code payload too short".into()));
        }
        if &bytes[0..6] != b"MATRIX" || bytes[6] != 0x02 {
            return Err(MatrixError::Crypto("invalid Matrix QR header/version".into()));
        }
        let mode = match bytes[7] {
            0x00 => QrVerificationMode::VerifyOtherUser,
            0x01 => QrVerificationMode::SelfVerifyWithMasterKey,
            0x02 => QrVerificationMode::SelfVerifyWithoutMasterKey,
            m => return Err(MatrixError::Crypto(format!("unknown QR mode: {m}"))),
        };
        let txn_len = u16::from_be_bytes([bytes[8], bytes[9]]) as usize;
        let txn_end = 10 + txn_len;
        if bytes.len() < txn_end + 64 + 8 {
            return Err(MatrixError::Crypto("truncated QR code payload".into()));
        }
        let transaction_id = String::from_utf8(bytes[10..txn_end].to_vec())
            .map_err(|_| MatrixError::Crypto("non-UTF8 QR transaction_id".into()))?;
        let mut first_key = [0u8; 32];
        let mut second_key = [0u8; 32];
        first_key.copy_from_slice(&bytes[txn_end..txn_end + 32]);
        second_key.copy_from_slice(&bytes[txn_end + 32..txn_end + 64]);
        let shared_secret = bytes[txn_end + 64..].to_vec();

        Ok(Self {
            mode,
            transaction_id,
            first_key,
            second_key,
            shared_secret,
        })
    }

    pub fn build_reciprocate_start(&self, from_device: &str) -> Value {
        json!({
            "from_device": from_device,
            "transaction_id": self.transaction_id,
            "method": "m.reciprocate.v1",
            "secret": STANDARD_NO_PAD.encode(&self.shared_secret),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretRequestAction {
    Request,
    RequestCancellation,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SecretRequest {
    pub action: SecretRequestAction,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub requesting_device_id: String,
    pub request_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SecretSend {
    pub request_id: String,
    pub secret: String,
}

pub fn build_secret_request(
    requesting_device_id: &str,
    request_id: &str,
    secret_name: &str,
) -> Value {
    json!({
        "action": "request",
        "name": secret_name,
        "requesting_device_id": requesting_device_id,
        "request_id": request_id,
    })
}

pub fn build_secret_request_cancellation(
    requesting_device_id: &str,
    request_id: &str,
) -> Value {
    json!({
        "action": "request_cancellation",
        "requesting_device_id": requesting_device_id,
        "request_id": request_id,
    })
}

pub fn parse_secret_request(content: &Value) -> Result<SecretRequest> {
    serde_json::from_value(content.clone())
        .map_err(|e| MatrixError::Crypto(format!("invalid m.secret.request: {e}")))
}

pub fn build_secret_send(request_id: &str, secret: &str) -> Value {
    json!({
        "request_id": request_id,
        "secret": secret,
    })
}

pub fn parse_secret_send(content: &Value) -> Result<SecretSend> {
    serde_json::from_value(content.clone())
        .map_err(|e| MatrixError::Crypto(format!("invalid m.secret.send: {e}")))
}

pub fn build_room_key_request(
    requesting_device_id: &str,
    request_id: &str,
    room_id: &str,
    sender_key: &str,
    session_id: &str,
) -> Value {
    json!({
        "action": "request",
        "body": {
            "algorithm": "m.megolm.v1.aes-sha2",
            "room_id": room_id,
            "sender_key": sender_key,
            "session_id": session_id,
        },
        "requesting_device_id": requesting_device_id,
        "request_id": request_id,
    })
}

pub fn build_room_key_request_cancellation(
    requesting_device_id: &str,
    request_id: &str,
) -> Value {
    json!({
        "action": "request_cancellation",
        "requesting_device_id": requesting_device_id,
        "request_id": request_id,
    })
}

/// High-level state update emitted by [`SasSessionManager`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SasEventUpdate {
    pub transaction_id: String,
    pub user_id: String,
    pub device_id: String,
    pub phase: String,
    pub emojis: Vec<(String, String)>,
    pub decimals: Option<(u16, u16, u16)>,
    #[serde(skip)]
    pub secret_requests: Vec<(String, String)>,
}

struct SasSessionState {
    user_id: String,
    device_id: String,
    requested_devices: Vec<String>,
    we_requested: bool,
    we_started: bool,
    accepted: bool,
    start_sent: bool,
    our_start_content: Option<Value>,
    commitment: Option<String>,
    our_mac_sent: bool,
    peer_mac_verified: bool,
    sas: SasVerification,
}

fn now_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn build_sas_start_body(our_dev: &str, tx_id: &str) -> Value {
    json!({
        "from_device": our_dev,
        "transaction_id": tx_id,
        "method": "m.sas.v1",
        "key_agreement_protocols": ["curve25519-hkdf-sha256", "curve25519"],
        "hashes": ["sha256"],
        "message_authentication_codes": ["hkdf-hmac-sha256.v2", "hkdf-hmac-sha256"],
        "short_authentication_string": ["emoji", "decimal"],
    })
}

async fn send_verification_to_device(
    http: &MatrixHttp,
    event_type: &str,
    user_id: &str,
    device_id: &str,
    body: Value,
) -> Result<()> {
    let mut per_dev = BTreeMap::new();
    per_dev.insert(device_id.to_string(), body);
    let mut per_user = BTreeMap::new();
    per_user.insert(user_id.to_string(), per_dev);
    send_to_device_batch(http, event_type, &per_user).await
}

/// Shared Matrix `m.sas.v1` interactive verification state machine used by both
/// `ward-core` (Desktop) and `ward-matrix-jni` (Android).
#[derive(Default)]
pub struct SasSessionManager {
    sessions: AsyncMutex<HashMap<String, SasSessionState>>,
}

impl SasSessionManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Initiate a new `m.key.verification.request` to one or all devices of `target_user_id`.
    pub async fn start_verification(
        &self,
        http: &MatrixHttp,
        crypto: &AsyncMutex<MatrixCryptoMachine>,
        target_user_id: &str,
        target_device_id: &str,
    ) -> Result<SasEventUpdate> {
        let (our_user, our_dev, target_devices) = {
            let guard = crypto.lock().await;
            let _ = guard
                .olm
                .query_device_keys(http, &[target_user_id.to_string()])
                .await;
            let our_u = guard.olm.user_id.clone();
            let our_d = guard.olm.device_id.clone();
            let req_dev = target_device_id.trim();
            let devs: Vec<String> = if req_dev.is_empty()
                || req_dev == "*"
                || (target_user_id == our_u && req_dev == our_d)
            {
                guard
                    .store()
                    .list_user_devices(target_user_id)
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|d| !(target_user_id == our_u && d.device_id == our_d))
                    .map(|d| d.device_id)
                    .collect()
            } else {
                vec![req_dev.to_string()]
            };
            (our_u, our_d, devs)
        };

        if target_devices.is_empty() {
            return Err(MatrixError::Crypto(
                "No other devices found to verify with".into(),
            ));
        }

        let tx_id = uuid::Uuid::new_v4().to_string();
        let primary_dev = if target_devices.len() == 1 {
            target_devices[0].clone()
        } else {
            "*".to_string()
        };
        let sas = SasVerification::new(&tx_id, &our_user, &our_dev, target_user_id, &primary_dev);
        let req_body = json!({
            "from_device": our_dev,
            "transaction_id": tx_id,
            "methods": ["m.sas.v1"],
            "timestamp": now_unix_ms(),
        });
        let mut per_dev = BTreeMap::new();
        for did in &target_devices {
            per_dev.insert(did.clone(), req_body.clone());
        }
        let mut per_user = BTreeMap::new();
        per_user.insert(target_user_id.to_string(), per_dev);
        send_to_device_batch(http, "m.key.verification.request", &per_user).await?;

        self.sessions.lock().await.insert(
            tx_id.clone(),
            SasSessionState {
                user_id: target_user_id.to_string(),
                device_id: primary_dev.clone(),
                requested_devices: target_devices,
                we_requested: true,
                we_started: false,
                accepted: true,
                start_sent: false,
                our_start_content: None,
                commitment: None,
                our_mac_sent: false,
                peer_mac_verified: false,
                sas,
            },
        );

        Ok(SasEventUpdate {
            transaction_id: tx_id,
            user_id: target_user_id.to_string(),
            device_id: primary_dev,
            phase: "REQUESTED".to_string(),
            emojis: Vec::new(),
            decimals: None,
            secret_requests: Vec::new(),
        })
    }

    /// Accept an incoming `m.key.verification.request`, sending `ready` + `start`.
    pub async fn accept_request(
        &self,
        http: &MatrixHttp,
        crypto: &AsyncMutex<MatrixCryptoMachine>,
        transaction_id: &str,
    ) -> Result<SasEventUpdate> {
        let our_dev = {
            let guard = crypto.lock().await;
            guard.olm.device_id.clone()
        };
        let start_body = build_sas_start_body(&our_dev, transaction_id);
        let (peer_user, peer_dev) = {
            let mut sessions = self.sessions.lock().await;
            let st = sessions.get_mut(transaction_id).ok_or_else(|| {
                MatrixError::Crypto("Unknown SAS verification transaction_id".into())
            })?;
            st.accepted = true;
            st.we_started = true;
            st.start_sent = true;
            st.our_start_content = Some(start_body.clone());
            (st.user_id.clone(), st.device_id.clone())
        };

        send_verification_to_device(
            http,
            "m.key.verification.ready",
            &peer_user,
            &peer_dev,
            json!({
                "from_device": our_dev,
                "methods": ["m.sas.v1"],
                "transaction_id": transaction_id,
            }),
        )
        .await?;
        send_verification_to_device(
            http,
            "m.key.verification.start",
            &peer_user,
            &peer_dev,
            start_body,
        )
        .await?;

        Ok(SasEventUpdate {
            transaction_id: transaction_id.to_string(),
            user_id: peer_user,
            device_id: peer_dev,
            phase: "STARTED".to_string(),
            emojis: Vec::new(),
            decimals: None,
            secret_requests: Vec::new(),
        })
    }

    /// Confirm that the SAS emojis match, sending `m.key.verification.mac` and finalizing
    /// immediately if the peer's MAC was already verified.
    /// If `accept_if_pending` is true and the session is still an unaccepted incoming request,
    /// accepts the request instead.
    pub async fn confirm_verification(
        &self,
        http: &MatrixHttp,
        crypto: &AsyncMutex<MatrixCryptoMachine>,
        transaction_id: &str,
        accept_if_pending: bool,
    ) -> Result<SasEventUpdate> {
        if accept_if_pending {
            let needs_accept = {
                let sessions = self.sessions.lock().await;
                let st = sessions.get(transaction_id).ok_or_else(|| {
                    MatrixError::Crypto("Unknown SAS verification transaction_id".into())
                })?;
                !st.accepted
            };
            if needs_accept {
                return self.accept_request(http, crypto, transaction_id).await;
            }
        }

        let (our_user, our_dev, our_ed_key, own_cross_signed, own_msk) = {
            let guard = crypto.lock().await;
            let u = guard.olm.user_id.clone();
            let d = guard.olm.device_id.clone();
            let ed = guard.olm.ed25519_key_b64();
            let cs_ok = guard
                .store()
                .get_device(&u, &d)
                .ok()
                .flatten()
                .is_some_and(|dev| {
                    matches!(dev.trust, TrustLevel::CrossSigned | TrustLevel::Verified)
                });
            let msk = guard
                .store()
                .load_cross_signing()
                .ok()
                .and_then(|cs| cs.master_public)
                .filter(|s| !s.is_empty());
            (u, d, ed, cs_ok, msk)
        };

        let (peer_user, peer_dev, macs, keys_mac, done_now) = {
            let mut sessions = self.sessions.lock().await;
            let st = sessions.get_mut(transaction_id).ok_or_else(|| {
                MatrixError::Crypto("Unknown SAS verification transaction_id".into())
            })?;
            let mut keys = BTreeMap::new();
            keys.insert(format!("ed25519:{our_dev}"), our_ed_key);
            if st.user_id == our_user
                && own_cross_signed
                && let Some(msk) = own_msk
            {
                keys.insert(format!("ed25519:{msk}"), msk);
            }
            let (macs, keys_mac) = st.sas.calculate_macs(&keys)?;
            st.our_mac_sent = true;
            let pu = st.user_id.clone();
            let pd = st.device_id.clone();
            let dn = st.peer_mac_verified;
            if dn {
                sessions.remove(transaction_id);
            }
            (pu, pd, macs, keys_mac, dn)
        };

        send_verification_to_device(
            http,
            "m.key.verification.mac",
            &peer_user,
            &peer_dev,
            json!({
                "transaction_id": transaction_id,
                "mac": macs,
                "keys": keys_mac,
            }),
        )
        .await?;

        if done_now {
            let secret_requests = {
                let guard = crypto.lock().await;
                guard
                    .finalize_verified_device(http, &peer_user, &peer_dev, transaction_id)
                    .await
            };
            Ok(SasEventUpdate {
                transaction_id: transaction_id.to_string(),
                user_id: peer_user,
                device_id: peer_dev,
                phase: "VERIFIED".to_string(),
                emojis: Vec::new(),
                decimals: None,
                secret_requests,
            })
        } else {
            Ok(SasEventUpdate {
                transaction_id: transaction_id.to_string(),
                user_id: peer_user,
                device_id: peer_dev,
                phase: "CONFIRMED".to_string(),
                emojis: Vec::new(),
                decimals: None,
                secret_requests: Vec::new(),
            })
        }
    }

    /// Cancel an active verification session and notify the peer device(s).
    pub async fn cancel_verification(
        &self,
        http: &MatrixHttp,
        transaction_id: &str,
        code: &str,
        reason: &str,
    ) -> Option<SasEventUpdate> {
        let st = self.sessions.lock().await.remove(transaction_id)?;
        let body = json!({
            "transaction_id": transaction_id,
            "code": if code.is_empty() { "m.user" } else { code },
            "reason": if reason.is_empty() { "Cancelled by user" } else { reason },
        });
        let mut per_dev = BTreeMap::new();
        if st.device_id == "*" && !st.requested_devices.is_empty() {
            for did in st.requested_devices {
                per_dev.insert(did, body.clone());
            }
        } else {
            per_dev.insert(st.device_id.clone(), body);
        }
        let mut per_user = BTreeMap::new();
        per_user.insert(st.user_id.clone(), per_dev);
        let _ = send_to_device_batch(http, "m.key.verification.cancel", &per_user).await;

        Some(SasEventUpdate {
            transaction_id: transaction_id.to_string(),
            user_id: st.user_id,
            device_id: st.device_id,
            phase: "CANCELLED".to_string(),
            emojis: Vec::new(),
            decimals: None,
            secret_requests: Vec::new(),
        })
    }

    /// Process all incoming `m.key.verification.*` to-device events (both plaintext and
    /// Olm-decrypted), advancing the SAS handshake, enforcing commitment & MAC verification,
    /// and returning any state updates.
    pub async fn process_to_device_events(
        &self,
        http: &MatrixHttp,
        crypto: &AsyncMutex<MatrixCryptoMachine>,
        update: &SyncUpdate,
        decrypted: &[DecryptedToDevice],
    ) -> Vec<SasEventUpdate> {
        let mut raw_events: Vec<(String, String, Value)> = Vec::new();
        for ev in &update.to_device {
            if ev.event_type.starts_with("m.key.verification.") {
                raw_events.push((ev.sender.clone(), ev.event_type.clone(), ev.content.clone()));
            }
        }
        for dec in decrypted {
            if dec.event_type.starts_with("m.key.verification.") {
                raw_events.push((dec.sender.clone(), dec.event_type.clone(), dec.content.clone()));
            }
        }
        if raw_events.is_empty() {
            return Vec::new();
        }

        let (our_user, our_dev) = {
            let guard = crypto.lock().await;
            (guard.olm.user_id.clone(), guard.olm.device_id.clone())
        };

        let mut updates = Vec::new();
        for (sender, ev_type, content) in raw_events {
            let tx_id = content["transaction_id"].as_str().unwrap_or("").to_string();
            if tx_id.is_empty() {
                continue;
            }
            match ev_type.as_str() {
                "m.key.verification.request" => {
                    let from_dev = content["from_device"].as_str().unwrap_or("").to_string();
                    if from_dev.is_empty() || (sender == our_user && from_dev == our_dev) {
                        continue;
                    }
                    let req_ts = content["timestamp"].as_u64().unwrap_or(0);
                    let now_ms = now_unix_ms();
                    if req_ts > 0 && now_ms.saturating_sub(req_ts) > 10 * 60 * 1000 {
                        continue;
                    }
                    let sas = SasVerification::new(&tx_id, &our_user, &our_dev, &sender, &from_dev);
                    self.sessions.lock().await.insert(
                        tx_id.clone(),
                        SasSessionState {
                            user_id: sender.clone(),
                            device_id: from_dev.clone(),
                            requested_devices: vec![from_dev.clone()],
                            we_requested: false,
                            we_started: false,
                            accepted: false,
                            start_sent: false,
                            our_start_content: None,
                            commitment: None,
                            our_mac_sent: false,
                            peer_mac_verified: false,
                            sas,
                        },
                    );
                    updates.push(SasEventUpdate {
                        transaction_id: tx_id,
                        user_id: sender,
                        device_id: from_dev,
                        phase: "INCOMING_REQUEST".to_string(),
                        emojis: Vec::new(),
                        decimals: None,
                        secret_requests: Vec::new(),
                    });
                }
                "m.key.verification.ready" => {
                    let from_dev = content["from_device"].as_str().unwrap_or("").to_string();
                    let (cancel_info, start_info) = {
                        let mut sessions = self.sessions.lock().await;
                        let Some(st) = sessions.get_mut(&tx_id) else {
                            continue;
                        };
                        let mut cancel_info = None;
                        if !from_dev.is_empty() && st.device_id != from_dev {
                            let others: Vec<String> = st
                                .requested_devices
                                .iter()
                                .filter(|d| d.as_str() != from_dev.as_str())
                                .cloned()
                                .collect();
                            st.device_id = from_dev.clone();
                            st.sas = SasVerification::new(
                                &tx_id,
                                &our_user,
                                &our_dev,
                                &st.user_id,
                                &from_dev,
                            );
                            if !others.is_empty() {
                                cancel_info = Some((st.user_id.clone(), others));
                            }
                        }
                        let mut start_info = None;
                        if st.we_requested && !st.start_sent {
                            let start_body = build_sas_start_body(&our_dev, &tx_id);
                            st.we_started = true;
                            st.start_sent = true;
                            st.our_start_content = Some(start_body.clone());
                            start_info = Some((st.user_id.clone(), st.device_id.clone(), start_body));
                        }
                        (cancel_info, start_info)
                    };

                    if let Some((cancel_user, others)) = cancel_info {
                        let mut cancel_devs = BTreeMap::new();
                        for o in others {
                            cancel_devs.insert(
                                o,
                                json!({
                                    "transaction_id": tx_id,
                                    "code": "m.accepted",
                                    "reason": "Accepted by another device",
                                }),
                            );
                        }
                        let mut cancel_outer = BTreeMap::new();
                        cancel_outer.insert(cancel_user, cancel_devs);
                        let _ = send_to_device_batch(
                            http,
                            "m.key.verification.cancel",
                            &cancel_outer,
                        )
                        .await;
                    }
                    if let Some((peer_user, peer_dev, start_body)) = start_info {
                        let _ = send_verification_to_device(
                            http,
                            "m.key.verification.start",
                            &peer_user,
                            &peer_dev,
                            start_body,
                        )
                        .await;
                        updates.push(SasEventUpdate {
                            transaction_id: tx_id,
                            user_id: peer_user,
                            device_id: peer_dev,
                            phase: "STARTED".to_string(),
                            emojis: Vec::new(),
                            decimals: None,
                            secret_requests: Vec::new(),
                        });
                    }
                }
                "m.key.verification.start" => {
                    let from_dev = content["from_device"].as_str().unwrap_or("").to_string();
                    let method = content["method"].as_str().unwrap_or("");
                    if from_dev.is_empty() || method != "m.sas.v1" {
                        continue;
                    }
                    let accept_info = {
                        let mut sessions = self.sessions.lock().await;
                        let entry =
                            sessions
                                .entry(tx_id.clone())
                                .or_insert_with(|| SasSessionState {
                                    user_id: sender.clone(),
                                    device_id: from_dev.clone(),
                                    requested_devices: vec![from_dev.clone()],
                                    we_requested: false,
                                    we_started: false,
                                    accepted: true,
                                    start_sent: false,
                                    our_start_content: None,
                                    commitment: None,
                                    our_mac_sent: false,
                                    peer_mac_verified: false,
                                    sas: SasVerification::new(
                                        &tx_id, &our_user, &our_dev, &sender, &from_dev,
                                    ),
                                });
                        // Matrix CS spec tie-breaker: lexicographically smaller (user_id, device_id) wins.
                        if entry.start_sent
                            && entry.we_started
                            && (our_user.as_str(), our_dev.as_str())
                                < (sender.as_str(), from_dev.as_str())
                        {
                            None
                        } else {
                            entry.device_id = from_dev.clone();
                            entry.accepted = true;
                            entry.we_started = false;
                            entry.our_start_content = None;
                            entry.sas = SasVerification::new(
                                &tx_id, &our_user, &our_dev, &sender, &from_dev,
                            );
                            entry
                                .sas
                                .compute_commitment(&content)
                                .ok()
                                .map(|c| (entry.user_id.clone(), entry.device_id.clone(), c))
                        }
                    };
                    if let Some((peer_user, peer_dev, commitment)) = accept_info {
                        let accept_body = json!({
                            "transaction_id": tx_id,
                            "method": "m.sas.v1",
                            "key_agreement_protocol": "curve25519-hkdf-sha256",
                            "hash": "sha256",
                            "message_authentication_code": "hkdf-hmac-sha256.v2",
                            "short_authentication_string": ["emoji", "decimal"],
                            "commitment": commitment,
                        });
                        let _ = send_verification_to_device(
                            http,
                            "m.key.verification.accept",
                            &peer_user,
                            &peer_dev,
                            accept_body,
                        )
                        .await;
                        updates.push(SasEventUpdate {
                            transaction_id: tx_id,
                            user_id: peer_user,
                            device_id: peer_dev,
                            phase: "STARTED".to_string(),
                            emojis: Vec::new(),
                            decimals: None,
                            secret_requests: Vec::new(),
                        });
                    }
                }
                "m.key.verification.accept" => {
                    let commitment = content["commitment"].as_str().unwrap_or("").to_string();
                    let key_info = {
                        let mut sessions = self.sessions.lock().await;
                        sessions.get_mut(&tx_id).and_then(|st| {
                            st.commitment = (!commitment.is_empty()).then_some(commitment);
                            st.sas
                                .our_public_key_b64()
                                .ok()
                                .map(|pk| (st.user_id.clone(), st.device_id.clone(), pk))
                        })
                    };
                    if let Some((peer_user, peer_dev, our_pk)) = key_info {
                        let _ = send_verification_to_device(
                            http,
                            "m.key.verification.key",
                            &peer_user,
                            &peer_dev,
                            json!({
                                "transaction_id": tx_id,
                                "key": our_pk,
                            }),
                        )
                        .await;
                    }
                }
                "m.key.verification.key" => {
                    let peer_key = content["key"].as_str().unwrap_or("");
                    if peer_key.is_empty() {
                        continue;
                    }
                    enum KeyOutcome {
                        None,
                        CommitmentMismatch(String, String),
                        Ready {
                            peer_user: String,
                            peer_dev: String,
                            our_pk_reply: Option<String>,
                            emojis: Vec<(String, String)>,
                            decimals: (u16, u16, u16),
                        },
                    }
                    let outcome = {
                        let mut sessions = self.sessions.lock().await;
                        if let Some(st) = sessions.get_mut(&tx_id) {
                            // Verify commitment per CS spec §11.12.6.2.1 when we sent start.
                            let commitment_failed = st.we_started
                                && match (st.commitment.as_deref(), st.our_start_content.as_ref()) {
                                    (Some(expected), Some(start_c)) => {
                                        SasVerification::verify_commitment(peer_key, start_c, expected)
                                            .is_err()
                                    }
                                    (None, Some(_)) => true,
                                    _ => false,
                                };
                            if commitment_failed {
                                let removed = sessions.remove(&tx_id).unwrap();
                                KeyOutcome::CommitmentMismatch(removed.user_id, removed.device_id)
                            } else {
                                let our_pk_before = if !st.we_started {
                                    st.sas.our_public_key_b64().ok()
                                } else {
                                    None
                                };
                                if st.sas.accept_peer_key(peer_key).is_ok()
                                    && let Ok((emojis, decimals)) =
                                        st.sas.sas_emojis_and_decimals(st.we_started)
                                {
                                    KeyOutcome::Ready {
                                        peer_user: st.user_id.clone(),
                                        peer_dev: st.device_id.clone(),
                                        our_pk_reply: our_pk_before,
                                        emojis: emojis
                                            .into_iter()
                                            .map(|e| {
                                                (e.symbol.to_string(), e.description.to_string())
                                            })
                                            .collect(),
                                        decimals,
                                    }
                                } else {
                                    KeyOutcome::None
                                }
                            }
                        } else {
                            KeyOutcome::None
                        }
                    };
                    match outcome {
                        KeyOutcome::CommitmentMismatch(peer_user, peer_dev) => {
                            let _ = send_verification_to_device(
                                http,
                                "m.key.verification.cancel",
                                &peer_user,
                                &peer_dev,
                                json!({
                                    "transaction_id": tx_id,
                                    "code": "m.mismatched_commitment",
                                    "reason": "SAS commitment did not match peer key",
                                }),
                            )
                            .await;
                            updates.push(SasEventUpdate {
                                transaction_id: tx_id,
                                user_id: peer_user,
                                device_id: peer_dev,
                                phase: "CANCELLED".to_string(),
                                emojis: Vec::new(),
                                decimals: None,
                                secret_requests: Vec::new(),
                            });
                        }
                        KeyOutcome::Ready {
                            peer_user,
                            peer_dev,
                            our_pk_reply,
                            emojis,
                            decimals,
                        } => {
                            if let Some(our_pk) = our_pk_reply {
                                let _ = send_verification_to_device(
                                    http,
                                    "m.key.verification.key",
                                    &peer_user,
                                    &peer_dev,
                                    json!({
                                        "transaction_id": tx_id,
                                        "key": our_pk,
                                    }),
                                )
                                .await;
                            }
                            updates.push(SasEventUpdate {
                                transaction_id: tx_id,
                                user_id: peer_user,
                                device_id: peer_dev,
                                phase: "EMOJIS_READY".to_string(),
                                emojis,
                                decimals: Some(decimals),
                                secret_requests: Vec::new(),
                            });
                        }
                        KeyOutcome::None => {}
                    }
                }
                "m.key.verification.mac" => {
                    let keys_mac = content["keys"].as_str().unwrap_or("");
                    let Some(mac_obj) = content["mac"].as_object() else {
                        continue;
                    };
                    let received_macs: BTreeMap<String, String> = mac_obj
                        .iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect();

                    let (peer_user, peer_dev) = {
                        let sessions = self.sessions.lock().await;
                        let Some(st) = sessions.get(&tx_id) else {
                            continue;
                        };
                        (st.user_id.clone(), st.device_id.clone())
                    };

                    let expected_keys = {
                        let guard = crypto.lock().await;
                        guard
                            .query_peer_verification_keys(http, &peer_user, &peer_dev)
                            .await
                    };

                    enum MacOutcome {
                        None,
                        VerifiedAndDone,
                        Mismatch,
                    }
                    let outcome = {
                        let mut sessions = self.sessions.lock().await;
                        if let Some(st) = sessions.get_mut(&tx_id) {
                            match st
                                .sas
                                .verify_peer_macs(&expected_keys, &received_macs, keys_mac)
                            {
                                Ok(()) => {
                                    st.peer_mac_verified = true;
                                    if st.our_mac_sent {
                                        sessions.remove(&tx_id);
                                        MacOutcome::VerifiedAndDone
                                    } else {
                                        MacOutcome::None
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!(
                                        tx_id = %tx_id,
                                        "Peer SAS MAC verification failed: {e}"
                                    );
                                    sessions.remove(&tx_id);
                                    MacOutcome::Mismatch
                                }
                            }
                        } else {
                            MacOutcome::None
                        }
                    };

                    match outcome {
                        MacOutcome::VerifiedAndDone => {
                            let secret_requests = {
                                let guard = crypto.lock().await;
                                guard
                                    .finalize_verified_device(http, &peer_user, &peer_dev, &tx_id)
                                    .await
                            };
                            updates.push(SasEventUpdate {
                                transaction_id: tx_id,
                                user_id: peer_user,
                                device_id: peer_dev,
                                phase: "VERIFIED".to_string(),
                                emojis: Vec::new(),
                                decimals: None,
                                secret_requests,
                            });
                        }
                        MacOutcome::Mismatch => {
                            let _ = send_verification_to_device(
                                http,
                                "m.key.verification.cancel",
                                &peer_user,
                                &peer_dev,
                                json!({
                                    "transaction_id": tx_id,
                                    "code": "m.key_mismatch",
                                    "reason": "Key MAC verification failed",
                                }),
                            )
                            .await;
                            updates.push(SasEventUpdate {
                                transaction_id: tx_id,
                                user_id: peer_user,
                                device_id: peer_dev,
                                phase: "CANCELLED".to_string(),
                                emojis: Vec::new(),
                                decimals: None,
                                secret_requests: Vec::new(),
                            });
                        }
                        MacOutcome::None => {}
                    }
                }
                "m.key.verification.done" => {
                    let finalize_info = {
                        let mut sessions = self.sessions.lock().await;
                        if let Some(st) = sessions.get(&tx_id)
                            && st.our_mac_sent
                            && st.peer_mac_verified
                        {
                            let removed = sessions.remove(&tx_id).unwrap();
                            Some((removed.user_id, removed.device_id))
                        } else {
                            None
                        }
                    };
                    if let Some((peer_user, peer_dev)) = finalize_info {
                        let secret_requests = {
                            let guard = crypto.lock().await;
                            guard
                                .finalize_verified_device(http, &peer_user, &peer_dev, &tx_id)
                                .await
                        };
                        updates.push(SasEventUpdate {
                            transaction_id: tx_id,
                            user_id: peer_user,
                            device_id: peer_dev,
                            phase: "VERIFIED".to_string(),
                            emojis: Vec::new(),
                            decimals: None,
                            secret_requests,
                        });
                    }
                }
                "m.key.verification.cancel" => {
                    if let Some(st) = self.sessions.lock().await.remove(&tx_id) {
                        updates.push(SasEventUpdate {
                            transaction_id: tx_id,
                            user_id: st.user_id,
                            device_id: st.device_id,
                            phase: "CANCELLED".to_string(),
                            emojis: Vec::new(),
                            decimals: None,
                            secret_requests: Vec::new(),
                        });
                    }
                }
                _ => {}
            }
        }
        updates
    }
}
