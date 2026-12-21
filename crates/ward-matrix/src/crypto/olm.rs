//! Olm v3 (`m.olm.v1.curve25519-aes-sha2`) 1:1 Double Ratchet, device key
//! upload, OTK replenishment, `/keys/query`, `/keys/claim`, and `m.dummy` unwedging.

use crate::crypto::canonical_json::{sign_json_with_vodozemac, verify_json_signature};
use crate::crypto::store::{CryptoStore, StoredDevice, StoredOlmSession, TrustLevel};
use crate::http::{MatrixHttp, encode_path_segment};
use crate::types::ToDeviceEvent;
use crate::{MatrixError, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use vodozemac::olm::{Account, AccountPickle, OlmMessage, Session, SessionConfig, SessionPickle};
use vodozemac::{Curve25519PublicKey, Ed25519PublicKey};

const TARGET_OTK_COUNT: usize = 50;

#[derive(Debug, Clone, Deserialize)]
pub struct KeysUploadResponse {
    #[serde(default)]
    pub one_time_key_counts: BTreeMap<String, u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct KeysQueryResponse {
    #[serde(default)]
    pub device_keys: BTreeMap<String, BTreeMap<String, Value>>,
    #[serde(default)]
    pub master_keys: BTreeMap<String, Value>,
    #[serde(default)]
    pub self_signing_keys: BTreeMap<String, Value>,
    #[serde(default)]
    pub user_signing_keys: BTreeMap<String, Value>,
    #[serde(default)]
    pub failures: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct KeysClaimResponse {
    #[serde(default)]
    pub one_time_keys: BTreeMap<String, BTreeMap<String, BTreeMap<String, Value>>>,
    #[serde(default)]
    pub failures: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DecryptedToDevice {
    pub event_type: String,
    pub sender: String,
    pub sender_device: Option<String>,
    pub sender_curve25519_key: String,
    pub sender_ed25519_key: String,
    pub content: Value,
}

pub struct OlmMachine {
    pub user_id: String,
    pub device_id: String,
    account: Account,
    pickle_key: [u8; 32],
    store: Arc<dyn CryptoStore>,
}

impl OlmMachine {
    pub fn load_or_create(
        user_id: impl Into<String>,
        device_id: impl Into<String>,
        pickle_key: [u8; 32],
        store: Arc<dyn CryptoStore>,
    ) -> Result<Self> {
        let account = match store.load_olm_account()? {
            Some(enc) => {
                let pickle = AccountPickle::from_encrypted(&enc, &pickle_key).map_err(|e| {
                    MatrixError::Crypto(format!("failed to unpickle Olm account: {e}"))
                })?;
                Account::from_pickle(pickle)
            }
            None => {
                let acc = Account::new();
                let enc = acc.pickle().encrypt(&pickle_key);
                store.save_olm_account(&enc)?;
                acc
            }
        };

        Ok(Self {
            user_id: user_id.into(),
            device_id: device_id.into(),
            account,
            pickle_key,
            store,
        })
    }

    pub fn curve25519_key_b64(&self) -> String {
        self.account.curve25519_key().to_base64()
    }

    pub fn ed25519_key_b64(&self) -> String {
        self.account.ed25519_key().to_base64()
    }

    pub fn sign_bytes(&self, data: &[u8]) -> String {
        self.account.sign(data).to_base64()
    }

    /// Sign a JSON object in-place using this device's Ed25519 identity key.
    pub fn sign_json(&self, obj: &mut Value) -> Result<()> {
        let key_id = format!("ed25519:{}", self.device_id);
        let bytes = crate::crypto::canonical_json::signable_canonical_bytes(obj)?;
        let sig_b64 = self.account.sign(&bytes).to_base64();
        let map = obj
            .as_object_mut()
            .ok_or_else(|| MatrixError::Crypto("sign_json expects object".into()))?;
        let sigs = map
            .entry("signatures")
            .or_insert_with(|| Value::Object(Default::default()))
            .as_object_mut()
            .ok_or_else(|| MatrixError::Crypto("signatures not an object".into()))?;
        let user_sigs = sigs
            .entry(self.user_id.clone())
            .or_insert_with(|| Value::Object(Default::default()))
            .as_object_mut()
            .ok_or_else(|| MatrixError::Crypto("user signatures not an object".into()))?;
        user_sigs.insert(key_id, Value::String(sig_b64));
        Ok(())
    }

    pub(crate) fn save_account(&self) -> Result<()> {
        let enc = self.account.pickle().encrypt(&self.pickle_key);
        self.store.save_olm_account(&enc)
    }

    /// Build signed `device_keys` JSON for `/_matrix/client/v3/keys/upload`.
    pub fn build_device_keys_json(&self) -> Result<Value> {
        let mut dk = json!({
            "user_id": self.user_id,
            "device_id": self.device_id,
            "algorithms": ["m.olm.v1.curve25519-aes-sha2", "m.megolm.v1.aes-sha2"],
            "keys": {
                format!("curve25519:{}", self.device_id): self.curve25519_key_b64(),
                format!("ed25519:{}", self.device_id): self.ed25519_key_b64(),
            }
        });
        self.sign_json(&mut dk)?;
        Ok(dk)
    }

    /// Generate OTKs if server count < 50, build signed OTKs + optional fallback key,
    /// upload via `/_matrix/client/v3/keys/upload`, and mark keys published.
    pub async fn upload_keys_if_needed(
        &mut self,
        http: &MatrixHttp,
        server_otk_count: Option<u64>,
        include_device_keys: bool,
        need_fallback: bool,
    ) -> Result<KeysUploadResponse> {
        let current = server_otk_count.unwrap_or(0) as usize;
        let to_generate = TARGET_OTK_COUNT.saturating_sub(current);
        if to_generate > 0 {
            self.account.generate_one_time_keys(to_generate);
        }
        if need_fallback && self.account.fallback_key().is_empty() {
            self.account.generate_fallback_key();
        }

        let mut payload = json!({});
        if include_device_keys {
            payload["device_keys"] = self.build_device_keys_json()?;
        }

        let otks = self.account.one_time_keys();
        if !otks.is_empty() {
            let mut otk_map = serde_json::Map::new();
            for (key_id, pub_key) in &otks {
                let mut entry = json!({ "key": pub_key.to_base64() });
                self.sign_json(&mut entry)?;
                otk_map.insert(format!("signed_curve25519:{}", key_id.to_base64()), entry);
            }
            payload["one_time_keys"] = Value::Object(otk_map);
        }

        let fbs = self.account.fallback_key();
        if !fbs.is_empty() {
            let mut fb_map = serde_json::Map::new();
            for (key_id, pub_key) in &fbs {
                let mut entry = json!({ "key": pub_key.to_base64(), "fallback": true });
                self.sign_json(&mut entry)?;
                fb_map.insert(format!("signed_curve25519:{}", key_id.to_base64()), entry);
            }
            payload["fallback_keys"] = Value::Object(fb_map);
        }

        let resp: KeysUploadResponse = http
            .post_json("/_matrix/client/v3/keys/upload", &payload)
            .await?;
        self.account.mark_keys_as_published();
        self.save_account()?;
        Ok(resp)
    }

    /// Query device keys for a set of users and persist verified device records.
    pub async fn query_device_keys(
        &self,
        http: &MatrixHttp,
        user_ids: &[String],
    ) -> Result<KeysQueryResponse> {
        let mut req_map = serde_json::Map::new();
        for uid in user_ids {
            req_map.insert(uid.clone(), json!([]));
        }
        let resp: KeysQueryResponse = http
            .post_json(
                "/_matrix/client/v3/keys/query",
                &json!({ "device_keys": req_map }),
            )
            .await?;

        for (uid, devices_map) in &resp.device_keys {
            self.store.mark_user_devices_deleted(uid)?;
            let extract_pub = |obj: Option<&Value>| -> Option<String> {
                obj?["keys"]
                    .as_object()?
                    .values()
                    .next()?
                    .as_str()
                    .map(ToOwned::to_owned)
            };
            let msk_pub = extract_pub(resp.master_keys.get(uid));
            let verify_subkey = |val: Option<&Value>, label: &str| -> Option<String> {
                let obj = val?;
                let key_pub = extract_pub(Some(obj))?;
                if let Some(ref mk) = msk_pub
                    && verify_json_signature(obj, uid, &format!("ed25519:{mk}"), mk).is_err()
                {
                    tracing::warn!("Invalid {label} signature from MSK for {uid}; ignoring {label}");
                    return None;
                }
                Some(key_pub)
            };
            let ssk_pub = verify_subkey(resp.self_signing_keys.get(uid), "SSK");
            let usk_pub = verify_subkey(resp.user_signing_keys.get(uid), "USK");

            // Reconcile our own local cross-signing store against the homeserver's
            // authoritative master / self-signing / user-signing public keys. If stale
            // locally generated private keys no longer match the homeserver, clear them
            // so we never send a bogus MSK in SAS MACs or skip m.secret.request gossip.
            if uid == &self.user_id
                && (msk_pub.is_some() || ssk_pub.is_some() || usk_pub.is_some())
                && let Ok(mut cs) = self.store.load_cross_signing()
            {
                let mut changed = false;
                changed |= reconcile_cs_key(
                    &mut cs.master_public,
                    &mut cs.master_private_b64,
                    msk_pub.as_deref(),
                    "master",
                );
                changed |= reconcile_cs_key(
                    &mut cs.self_signing_public,
                    &mut cs.self_signing_private_b64,
                    ssk_pub.as_deref(),
                    "SSK",
                );
                changed |= reconcile_cs_key(
                    &mut cs.user_signing_public,
                    &mut cs.user_signing_private_b64,
                    usk_pub.as_deref(),
                    "USK",
                );
                if changed {
                    let _ = self.store.save_cross_signing(&cs);
                }
            }

            for (did, dk_val) in devices_map {
                let curve_key = dk_val["keys"][format!("curve25519:{did}")]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let ed_key = dk_val["keys"][format!("ed25519:{did}")]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                if curve_key.is_empty() || ed_key.is_empty() {
                    continue;
                }
                // Verify self-signature
                let key_id = format!("ed25519:{did}");
                if verify_json_signature(dk_val, uid, &key_id, &ed_key).is_err() {
                    tracing::warn!("Invalid device_keys signature for {uid}/{did}; skipping");
                    continue;
                }

                let is_cross_signed = ssk_pub.as_deref().is_some_and(|ssk| {
                    verify_json_signature(dk_val, uid, &format!("ed25519:{ssk}"), ssk).is_ok()
                });

                let existing = self.store.get_device(uid, did)?;
                let trust = match existing {
                    Some(prev) if prev.ed25519_key != ed_key => TrustLevel::IdentityChanged,
                    Some(prev) => match prev.trust {
                        TrustLevel::Unverified if is_cross_signed => TrustLevel::CrossSigned,
                        TrustLevel::CrossSigned if !is_cross_signed => TrustLevel::Unverified,
                        other => other,
                    },
                    None => {
                        if is_cross_signed {
                            TrustLevel::CrossSigned
                        } else {
                            TrustLevel::Unverified
                        }
                    }
                };

                let algorithms = dk_val["algorithms"]
                    .as_array()
                    .map(|a| {
                        a.iter()
                            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                            .collect()
                    })
                    .unwrap_or_default();
                let display_name = dk_val["unsigned"]["device_display_name"]
                    .as_str()
                    .unwrap_or("")
                    .to_string();
                let signatures_json = dk_val["signatures"].to_string();

                self.store.save_device(&StoredDevice {
                    user_id: uid.clone(),
                    device_id: did.clone(),
                    display_name,
                    curve25519_key: curve_key,
                    ed25519_key: ed_key,
                    trust,
                    algorithms,
                    signatures_json,
                    deleted: false,
                })?;
            }
        }
        Ok(resp)
    }

    /// Claim OTKs for `(user_id, device_id)` pairs that lack an Olm session,
    /// verify the OTK signature, and create outbound Olm sessions.
    pub async fn ensure_olm_sessions(
        &self,
        http: &MatrixHttp,
        targets: &[(String, String)],
    ) -> Result<()> {
        let mut to_claim: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        for (uid, did) in targets {
            let Some(dev) = self.store.get_device(uid, did)? else {
                continue;
            };
            if self.store.get_olm_sessions(&dev.curve25519_key)?.is_empty() {
                to_claim
                    .entry(uid.clone())
                    .or_default()
                    .insert(did.clone(), "signed_curve25519".to_string());
            }
        }
        if to_claim.is_empty() {
            return Ok(());
        }

        let resp: KeysClaimResponse = http
            .post_json(
                "/_matrix/client/v3/keys/claim",
                &json!({ "one_time_keys": to_claim }),
            )
            .await?;

        let now = chrono::Utc::now().timestamp();
        for (uid, dev_map) in &resp.one_time_keys {
            for (did, otk_map) in dev_map {
                let Some(dev) = self.store.get_device(uid, did)? else {
                    continue;
                };
                for (key_id, otk_val) in otk_map {
                    let Some(otk_b64) = otk_val["key"].as_str() else {
                        continue;
                    };
                    if verify_json_signature(
                        otk_val,
                        uid,
                        &format!("ed25519:{did}"),
                        &dev.ed25519_key,
                    )
                    .is_err()
                    {
                        tracing::warn!("Invalid OTK signature for {uid}/{did} ({key_id})");
                        continue;
                    }
                    let id_key = Curve25519PublicKey::from_base64(&dev.curve25519_key)
                        .map_err(|e| MatrixError::Crypto(e.to_string()))?;
                    let otk = Curve25519PublicKey::from_base64(otk_b64)
                        .map_err(|e| MatrixError::Crypto(e.to_string()))?;
                    let session = self
                        .account
                        .create_outbound_session(SessionConfig::version_1(), id_key, otk)
                        .map_err(|e| MatrixError::Crypto(format!("outbound Olm session failed: {e}")))?;
                    let sid = session.session_id();
                    let pickle = session.pickle().encrypt(&self.pickle_key);
                    self.store.save_olm_session(&StoredOlmSession {
                        sender_key: dev.curve25519_key.clone(),
                        session_id: sid,
                        pickle,
                        created_at: now,
                        last_used: now,
                    })?;
                    break;
                }
            }
        }
        Ok(())
    }

    /// Encrypt a plaintext to-device payload for a target device using Olm v3.
    pub fn encrypt_to_device(
        &self,
        recipient_user_id: &str,
        recipient_device: &StoredDevice,
        event_type: &str,
        content: &Value,
    ) -> Result<Value> {
        let sessions = self.store.get_olm_sessions(&recipient_device.curve25519_key)?;
        let stored = sessions.into_iter().next().ok_or_else(|| {
            MatrixError::Crypto(format!(
                "no Olm session for {recipient_user_id}/{}",
                recipient_device.device_id
            ))
        })?;

        let sp = SessionPickle::from_encrypted(&stored.pickle, &self.pickle_key)
            .map_err(|e| MatrixError::Crypto(format!("unpickle Olm session failed: {e}")))?;
        let mut session = Session::from_pickle(sp);

        let payload = json!({
            "type": event_type,
            "content": content,
            "sender": self.user_id,
            "sender_device": self.device_id,
            "recipient": recipient_user_id,
            "recipient_keys": {
                "ed25519": recipient_device.ed25519_key,
            },
            "keys": {
                "ed25519": self.ed25519_key_b64(),
            }
        });

        let msg = session
            .encrypt(payload.to_string())
            .map_err(|e| MatrixError::Crypto(format!("Olm encrypt failed: {e}")))?;
        let (msg_type, ciphertext) = match msg {
            OlmMessage::PreKey(m) => (0u8, m.to_base64()),
            OlmMessage::Normal(m) => (1u8, m.to_base64()),
        };

        let now = chrono::Utc::now().timestamp();
        self.store.save_olm_session(&StoredOlmSession {
            sender_key: stored.sender_key,
            session_id: stored.session_id,
            pickle: session.pickle().encrypt(&self.pickle_key),
            created_at: stored.created_at,
            last_used: now,
        })?;

        Ok(json!({
            "algorithm": "m.olm.v1.curve25519-aes-sha2",
            "sender_key": self.curve25519_key_b64(),
            "ciphertext": {
                recipient_device.curve25519_key.clone(): {
                    "type": msg_type,
                    "body": ciphertext,
                }
            }
        }))
    }

    /// Decrypt an incoming `m.room.encrypted` to-device event.
    pub fn decrypt_to_device(&mut self, ev: &ToDeviceEvent) -> Result<DecryptedToDevice> {
        let sender_key_str = ev.content["sender_key"]
            .as_str()
            .ok_or_else(|| MatrixError::Crypto("missing sender_key in Olm event".into()))?;
        let my_curve = self.curve25519_key_b64();
        let ct_obj = &ev.content["ciphertext"][&my_curve];
        let msg_type = ct_obj["type"]
            .as_u64()
            .ok_or_else(|| MatrixError::Crypto("missing ciphertext type".into()))?;
        let body = ct_obj["body"]
            .as_str()
            .ok_or_else(|| MatrixError::Crypto("missing ciphertext body".into()))?;

        let ct_bytes = STANDARD_NO_PAD
            .decode(body.trim().trim_end_matches('='))
            .map_err(|e| MatrixError::Crypto(format!("invalid Olm ciphertext base64: {e}")))?;
        let olm_msg = OlmMessage::from_parts(msg_type as usize, &ct_bytes)
            .map_err(|e| MatrixError::Crypto(format!("invalid OlmMessage: {e}")))?;

        let mut plaintext_bytes: Option<Vec<u8>> = None;
        let now = chrono::Utc::now().timestamp();

        // Try existing sessions first
        for stored in self.store.get_olm_sessions(sender_key_str)? {
            if let Ok(sp) = SessionPickle::from_encrypted(&stored.pickle, &self.pickle_key) {
                let mut session = Session::from_pickle(sp);
                if let Ok(pt) = session.decrypt(&olm_msg) {
                    self.store.save_olm_session(&StoredOlmSession {
                        sender_key: stored.sender_key,
                        session_id: stored.session_id,
                        pickle: session.pickle().encrypt(&self.pickle_key),
                        created_at: stored.created_at,
                        last_used: now,
                    })?;
                    plaintext_bytes = Some(pt);
                    break;
                }
            }
        }

        // If PreKey message and no existing session decrypted it, create inbound session
        if plaintext_bytes.is_none()
            && let OlmMessage::PreKey(prekey) = &olm_msg
        {
            let sender_curve = Curve25519PublicKey::from_base64(sender_key_str)
                .map_err(|e| MatrixError::Crypto(e.to_string()))?;
            let res = self
                .account
                .create_inbound_session(SessionConfig::version_1(), sender_curve, prekey)
                .map_err(|e| MatrixError::Crypto(format!("inbound Olm session failed: {e}")))?;
            self.save_account()?;
            let sid = res.session.session_id();
            self.store.save_olm_session(&StoredOlmSession {
                sender_key: sender_key_str.to_string(),
                session_id: sid,
                pickle: res.session.pickle().encrypt(&self.pickle_key),
                created_at: now,
                last_used: now,
            })?;
            plaintext_bytes = Some(res.plaintext);
        }

        let pt = plaintext_bytes.ok_or_else(|| {
            MatrixError::Crypto(format!(
                "unable to decrypt Olm message from {sender_key_str} (may need m.dummy unwedge)"
            ))
        })?;
        let payload: Value = serde_json::from_slice(&pt)
            .map_err(|e| MatrixError::Serialization(format!("invalid decrypted Olm JSON: {e}")))?;

        // Matrix E2EE spec §11.12.2.2: verify sender, recipient, and recipient Ed25519 key
        // inside the encrypted Olm payload match the envelope and our own device identity.
        if let Some(inner_sender) = payload["sender"].as_str()
            && !ev.sender.is_empty()
            && inner_sender != ev.sender
        {
            return Err(MatrixError::Crypto(format!(
                "Olm payload sender mismatch: outer={}, inner={inner_sender}",
                ev.sender
            )));
        }
        if let Some(inner_recipient) = payload["recipient"].as_str()
            && !self.user_id.is_empty()
            && inner_recipient != self.user_id
        {
            return Err(MatrixError::Crypto(format!(
                "Olm payload recipient mismatch: expected={}, got={inner_recipient}",
                self.user_id
            )));
        }
        let own_ed = self.ed25519_key_b64();
        if let Some(recip_ed) = payload["recipient_keys"]["ed25519"].as_str()
            && recip_ed != own_ed
        {
            return Err(MatrixError::Crypto(
                "Olm payload recipient Ed25519 key mismatch".into(),
            ));
        }

        let sender = payload["sender"]
            .as_str()
            .unwrap_or(&ev.sender)
            .to_string();
        let sender_ed = payload["keys"]["ed25519"]
            .as_str()
            .unwrap_or("")
            .to_string();

        Ok(DecryptedToDevice {
            event_type: payload["type"].as_str().unwrap_or("").to_string(),
            sender,
            sender_device: payload["sender_device"].as_str().map(ToOwned::to_owned),
            sender_curve25519_key: sender_key_str.to_string(),
            sender_ed25519_key: sender_ed,
            content: payload["content"].clone(),
        })
    }

    /// Send an `m.dummy` Olm-encrypted to-device event to unwedge a wedged session.
    pub async fn send_dummy_unwedge(
        &self,
        http: &MatrixHttp,
        recipient_user_id: &str,
        recipient_device: &StoredDevice,
    ) -> Result<()> {
        let encrypted = self.encrypt_to_device(
            recipient_user_id,
            recipient_device,
            "m.dummy",
            &json!({}),
        )?;
        send_to_device(
            http,
            "m.room.encrypted",
            recipient_user_id,
            &recipient_device.device_id,
            &encrypted,
        )
        .await
    }

    pub fn verify_ed25519_key(key_b64: &str) -> Result<()> {
        Ed25519PublicKey::from_base64(key_b64)
            .map_err(|e| MatrixError::Crypto(format!("invalid Ed25519 key: {e}")))?;
        Ok(())
    }

    pub fn sign_json_with_secret(
        obj: &mut Value,
        secret: &vodozemac::Ed25519SecretKey,
        signer_id: &str,
        key_id: &str,
    ) -> Result<()> {
        sign_json_with_vodozemac(obj, secret, signer_id, key_id)
    }
}

fn reconcile_cs_key(
    pub_slot: &mut Option<String>,
    priv_slot: &mut Option<String>,
    srv_pub: Option<&str>,
    label: &str,
) -> bool {
    let Some(srv) = srv_pub else {
        return false;
    };
    let mut changed = false;
    let priv_matches = priv_slot
        .as_deref()
        .and_then(|p| crate::crypto::derive_ed25519_public_b64(p).ok())
        .as_deref()
        == Some(srv);
    if priv_slot.is_some() && !priv_matches {
        tracing::warn!(
            "Clearing stale local Matrix {label} private key (does not match server {label} {srv})"
        );
        *priv_slot = None;
        changed = true;
    }
    if pub_slot.as_deref() != Some(srv) {
        *pub_slot = Some(srv.to_string());
        changed = true;
    }
    changed
}

pub async fn send_to_device(
    http: &MatrixHttp,
    event_type: &str,
    user_id: &str,
    device_id: &str,
    content: &Value,
) -> Result<()> {
    let txn = uuid::Uuid::new_v4().to_string();
    let path = format!(
        "/_matrix/client/v3/sendToDevice/{}/{}",
        encode_path_segment(event_type),
        encode_path_segment(&txn),
    );
    let body = json!({
        "messages": {
            user_id: {
                device_id: content
            }
        }
    });
    let _: Value = http.put_json(&path, &body).await?;
    Ok(())
}

pub async fn send_to_device_batch(
    http: &MatrixHttp,
    event_type: &str,
    messages: &BTreeMap<String, BTreeMap<String, Value>>,
) -> Result<()> {
    let txn = uuid::Uuid::new_v4().to_string();
    let path = format!(
        "/_matrix/client/v3/sendToDevice/{}/{}",
        encode_path_segment(event_type),
        encode_path_segment(&txn),
    );
    let _: Value = http.put_json(&path, &json!({ "messages": messages })).await?;
    Ok(())
}
