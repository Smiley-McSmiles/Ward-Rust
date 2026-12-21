//! Matrix Cross-Signing (MSK / SSK / USK): keypair generation,
//! `/keys/device_signing/upload`, `/keys/signatures/upload`, and trust evaluation.

use crate::crypto::canonical_json::{sign_json_with_vodozemac, verify_json_signature};
use crate::crypto::olm::OlmMachine;
use crate::crypto::store::{CryptoStore, StoredCrossSigning, TrustLevel};
use crate::http::MatrixHttp;
use crate::{MatrixError, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use vodozemac::Ed25519SecretKey;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrossSigningBundle {
    pub user_id: String,
    pub master_public: String,
    pub self_signing_public: String,
    pub user_signing_public: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SignatureUploadResponse {
    #[serde(default)]
    pub failures: BTreeMap<String, Value>,
}

pub struct CrossSigningManager {
    pub user_id: String,
    store: Arc<dyn CryptoStore>,
}

impl CrossSigningManager {
    pub fn new(user_id: impl Into<String>, store: Arc<dyn CryptoStore>) -> Self {
        Self {
            user_id: user_id.into(),
            store,
        }
    }

    /// Generate fresh Ed25519 Master, Self-Signing, and User-Signing keys,
    /// sign SSK and USK with MSK, and persist them in `CryptoStore`.
    pub fn generate_keys(&self) -> Result<CrossSigningBundle> {
        let mut msk_bytes = [0u8; 32];
        let mut ssk_bytes = [0u8; 32];
        let mut usk_bytes = [0u8; 32];
        getrandom::fill(&mut msk_bytes).map_err(|e| MatrixError::Crypto(e.to_string()))?;
        getrandom::fill(&mut ssk_bytes).map_err(|e| MatrixError::Crypto(e.to_string()))?;
        getrandom::fill(&mut usk_bytes).map_err(|e| MatrixError::Crypto(e.to_string()))?;

        let msk = Ed25519SecretKey::from_slice(&msk_bytes);
        let ssk = Ed25519SecretKey::from_slice(&ssk_bytes);
        let usk = Ed25519SecretKey::from_slice(&usk_bytes);

        let master_public = msk.public_key().to_base64();
        let self_signing_public = ssk.public_key().to_base64();
        let user_signing_public = usk.public_key().to_base64();

        self.store.save_cross_signing(&StoredCrossSigning {
            master_public: Some(master_public.clone()),
            master_private_b64: Some(STANDARD_NO_PAD.encode(msk_bytes)),
            self_signing_public: Some(self_signing_public.clone()),
            self_signing_private_b64: Some(STANDARD_NO_PAD.encode(ssk_bytes)),
            user_signing_public: Some(user_signing_public.clone()),
            user_signing_private_b64: Some(STANDARD_NO_PAD.encode(usk_bytes)),
        })?;

        Ok(CrossSigningBundle {
            user_id: self.user_id.clone(),
            master_public,
            self_signing_public,
            user_signing_public,
        })
    }

    /// Upload MSK, SSK, and USK to `/_matrix/client/v3/keys/device_signing/upload`.
    pub async fn upload_keys(&self, http: &MatrixHttp, auth: Option<Value>) -> Result<()> {
        let stored = self.store.load_cross_signing()?;
        let msk = secret_from_b64(stored.master_private_b64.as_deref())?;
        let msk_pub = msk.public_key().to_base64();
        let ssk_pub = stored
            .self_signing_public
            .clone()
            .ok_or_else(|| MatrixError::Crypto("missing SSK".into()))?;
        let usk_pub = stored
            .user_signing_public
            .clone()
            .ok_or_else(|| MatrixError::Crypto("missing USK".into()))?;

        let master_key_obj = json!({
            "user_id": self.user_id,
            "usage": ["master"],
            "keys": { format!("ed25519:{msk_pub}"): msk_pub },
        });

        let mut self_signing_obj = json!({
            "user_id": self.user_id,
            "usage": ["self_signing"],
            "keys": { format!("ed25519:{ssk_pub}"): ssk_pub },
        });
        sign_json_with_vodozemac(
            &mut self_signing_obj,
            &msk,
            &self.user_id,
            &format!("ed25519:{msk_pub}"),
        )?;

        let mut user_signing_obj = json!({
            "user_id": self.user_id,
            "usage": ["user_signing"],
            "keys": { format!("ed25519:{usk_pub}"): usk_pub },
        });
        sign_json_with_vodozemac(
            &mut user_signing_obj,
            &msk,
            &self.user_id,
            &format!("ed25519:{msk_pub}"),
        )?;

        let mut body = json!({
            "master_key": master_key_obj,
            "self_signing_key": self_signing_obj,
            "user_signing_key": user_signing_obj,
        });
        if let Some(a) = auth {
            body["auth"] = a;
        }

        let _: Value = http
            .post_json("/_matrix/client/v3/keys/device_signing/upload", &body)
            .await?;
        Ok(())
    }

    /// Sign our own device with the Self-Signing Key (SSK) and upload to `/keys/signatures/upload`.
    pub async fn sign_own_device(&self, http: &MatrixHttp, olm: &OlmMachine) -> Result<()> {
        let stored = self.store.load_cross_signing()?;
        let ssk = secret_from_b64(stored.self_signing_private_b64.as_deref())?;
        let ssk_pub = ssk.public_key().to_base64();

        // Query authoritative device keys + server SSK so we sign the exact server-side
        // device_keys object and fail fast if our local SSK does not match the homeserver.
        let query_resp: Value = http
            .post_json(
                "/_matrix/client/v3/keys/query",
                &json!({ "device_keys": { self.user_id.clone(): [] } }),
            )
            .await
            .unwrap_or(Value::Null);

        if let Some(server_ssk_pub) = query_resp["self_signing_keys"][&self.user_id]["keys"]
            .as_object()
            .and_then(|m| m.values().next())
            .and_then(|v| v.as_str())
            && server_ssk_pub != ssk_pub
        {
            return Err(MatrixError::Crypto(format!(
                "local self-signing key ({ssk_pub}) does not match homeserver self-signing key ({server_ssk_pub}); unlock your account's Recovery Key to sync cross-signing keys"
            )));
        }

        let mut dk = query_resp["device_keys"][&self.user_id][&olm.device_id].clone();
        if dk.is_object() {
            if let Some(obj) = dk.as_object_mut() {
                obj.remove("unsigned");
            }
        } else {
            dk = olm.build_device_keys_json()?;
        }

        sign_json_with_vodozemac(
            &mut dk,
            &ssk,
            &self.user_id,
            &format!("ed25519:{ssk_pub}"),
        )?;

        let body = json!({
            self.user_id.clone(): {
                olm.device_id.clone(): dk
            }
        });
        let resp: SignatureUploadResponse = http
            .post_json("/_matrix/client/v3/keys/signatures/upload", &body)
            .await?;
        if !resp.failures.is_empty() {
            return Err(MatrixError::Crypto(format!(
                "homeserver rejected own-device signature upload: {}",
                serde_json::to_string(&resp.failures).unwrap_or_default()
            )));
        }
        // Re-query own devices immediately so local CryptoStore records the SSK signature
        // and updates our own device's TrustLevel to CrossSigned.
        let _ = olm
            .query_device_keys(http, std::slice::from_ref(&self.user_id))
            .await;
        Ok(())
    }

    /// Sign another one of our own devices (e.g. Element X after interactive verification)
    /// with our Self-Signing Key (SSK) and upload the signature to `/keys/signatures/upload`.
    pub async fn sign_own_other_device(
        &self,
        http: &MatrixHttp,
        target_device_id: &str,
    ) -> Result<()> {
        let stored = self.store.load_cross_signing()?;
        let ssk = secret_from_b64(stored.self_signing_private_b64.as_deref())?;
        let ssk_pub = ssk.public_key().to_base64();

        let query_resp: Value = http
            .post_json(
                "/_matrix/client/v3/keys/query",
                &json!({ "device_keys": { self.user_id.clone(): [] } }),
            )
            .await?;
        let mut dk = query_resp["device_keys"][&self.user_id][target_device_id].clone();
        if !dk.is_object() {
            return Err(MatrixError::Crypto(format!(
                "device keys not found on homeserver for {}/{}",
                self.user_id, target_device_id
            )));
        }
        if let Some(obj) = dk.as_object_mut() {
            obj.remove("unsigned");
        }
        sign_json_with_vodozemac(
            &mut dk,
            &ssk,
            &self.user_id,
            &format!("ed25519:{ssk_pub}"),
        )?;

        let body = json!({
            self.user_id.clone(): {
                target_device_id: dk
            }
        });
        let resp: SignatureUploadResponse = http
            .post_json("/_matrix/client/v3/keys/signatures/upload", &body)
            .await?;
        if !resp.failures.is_empty() {
            return Err(MatrixError::Crypto(format!(
                "homeserver rejected device signature upload for {target_device_id}: {}",
                serde_json::to_string(&resp.failures).unwrap_or_default()
            )));
        }
        Ok(())
    }

    /// Sign another user's Master Key with our User-Signing Key (USK) after verification.
    pub async fn sign_user_master_key(
        &self,
        http: &MatrixHttp,
        target_user_id: &str,
        target_master_key_obj: &Value,
    ) -> Result<()> {
        let stored = self.store.load_cross_signing()?;
        let usk = secret_from_b64(stored.user_signing_private_b64.as_deref())?;
        let usk_pub = usk.public_key().to_base64();

        let mut signed = target_master_key_obj.clone();
        sign_json_with_vodozemac(
            &mut signed,
            &usk,
            &self.user_id,
            &format!("ed25519:{usk_pub}"),
        )?;

        let master_pub = signed["keys"]
            .as_object()
            .and_then(|m| m.values().next())
            .and_then(|v| v.as_str())
            .ok_or_else(|| MatrixError::Crypto("target master key missing key value".into()))?
            .to_string();

        let body = json!({
            target_user_id: {
                master_pub: signed
            }
        });
        let resp: SignatureUploadResponse = http
            .post_json("/_matrix/client/v3/keys/signatures/upload", &body)
            .await?;
        if !resp.failures.is_empty() {
            return Err(MatrixError::Crypto(format!(
                "homeserver rejected master-key signature upload for {target_user_id}: {}",
                serde_json::to_string(&resp.failures).unwrap_or_default()
            )));
        }
        Ok(())
    }

    /// Evaluate the trust level of a user's device given their SSK public key and
    /// whether their MSK is signed by our USK.
    pub fn evaluate_device_trust(
        &self,
        device_keys_obj: &Value,
        user_id: &str,
        device_id: &str,
        device_ed25519: &str,
        user_ssk_pub: Option<&str>,
        user_msk_verified_by_us: bool,
    ) -> TrustLevel {
        if verify_json_signature(
            device_keys_obj,
            user_id,
            &format!("ed25519:{device_id}"),
            device_ed25519,
        )
        .is_err()
        {
            return TrustLevel::IdentityChanged;
        }

        if let Some(ssk_pub) = user_ssk_pub
            && verify_json_signature(
                device_keys_obj,
                user_id,
                &format!("ed25519:{ssk_pub}"),
                ssk_pub,
            )
            .is_ok()
        {
            return if user_msk_verified_by_us {
                TrustLevel::Verified
            } else {
                TrustLevel::CrossSigned
            };
        }

        TrustLevel::Unverified
    }

    /// Evaluate a user's cross-signing identity trust level (`Verified`, `Unverified`, `IdentityChanged`).
    pub fn evaluate_user_trust(
        &self,
        user_id: &str,
        current_master_key: Option<&str>,
        pinned_master_key: Option<&str>,
        master_key_obj: Option<&Value>,
        our_usk_pub: Option<&str>,
    ) -> UserTrustLevel {
        if let (Some(curr), Some(pinned)) = (current_master_key, pinned_master_key)
            && curr != pinned
        {
            return UserTrustLevel::IdentityChanged;
        }
        if let (Some(obj), Some(usk_pub)) = (master_key_obj, our_usk_pub)
            && verify_json_signature(obj, &self.user_id, &format!("ed25519:{usk_pub}"), usk_pub)
                .is_ok()
        {
            let _ = user_id;
            return UserTrustLevel::Verified;
        }
        UserTrustLevel::Unverified
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum UserTrustLevel {
    Verified,
    Unverified,
    IdentityChanged,
}

/// Derive the unpadded base64 Ed25519 public key from a 32-byte base64 private key.
pub fn derive_ed25519_public_b64(priv_b64: &str) -> Result<String> {
    let sk = secret_from_b64(Some(priv_b64))?;
    Ok(sk.public_key().to_base64())
}

fn secret_from_b64(b64: Option<&str>) -> Result<Ed25519SecretKey> {
    let s = b64.ok_or_else(|| MatrixError::Crypto("missing cross-signing private key".into()))?;
    let bytes = STANDARD_NO_PAD
        .decode(s.trim_end_matches('='))
        .map_err(|e| MatrixError::Crypto(format!("invalid cross-signing key base64: {e}")))?;
    if bytes.len() != 32 {
        return Err(MatrixError::Crypto(
            "invalid cross-signing private key length".into(),
        ));
    }
    let arr: [u8; 32] = bytes.try_into().unwrap();
    Ok(Ed25519SecretKey::from_slice(&arr))
}
