//! Matrix Secret Storage & Sharing (SSSS):
//! - Base58 Recovery Key (`0x8B, 0x01` + 32-byte key + XOR parity)
//! - PBKDF2-HMAC-SHA512 passphrase derivation
//! - `m.secret_storage.v1.aes-hmac-sha2` (HKDF-SHA-256 + AES-256-CTR + HMAC-SHA-256)
//! - Secret gossiping (`m.secret.request` / `m.secret.send`)

use crate::media::aes_256_ctr_xor;
use crate::{MatrixError, Result};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use hkdf::Hkdf;
use hmac::{Hmac, KeyInit, Mac};
use pbkdf2::pbkdf2_hmac;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Sha256, Sha512};
use zeroize::Zeroize;

type HmacSha256 = Hmac<Sha256>;

const RECOVERY_KEY_PREFIX: [u8; 2] = [0x8B, 0x01];

/// 32-byte SSSS master key with Matrix Base58 Recovery Key encoding/decoding.
#[derive(Clone, Zeroize)]
#[zeroize(drop)]
pub struct RecoveryKey(pub [u8; 32]);

impl RecoveryKey {
    pub fn generate() -> Result<Self> {
        let mut key = [0u8; 32];
        getrandom::fill(&mut key).map_err(|e| MatrixError::Crypto(e.to_string()))?;
        Ok(Self(key))
    }

    /// Encode as Matrix Base58 Recovery Key (`Es...`, space-separated 4-char groups).
    pub fn to_base58_string(&self) -> String {
        let mut buf = [0u8; 35];
        buf[0..2].copy_from_slice(&RECOVERY_KEY_PREFIX);
        buf[2..34].copy_from_slice(&self.0);
        let parity = buf[0..34].iter().fold(0u8, |acc, &b| acc ^ b);
        buf[34] = parity;
        let encoded = bs58::encode(&buf).into_string();
        buf.zeroize();

        encoded
            .as_bytes()
            .chunks(4)
            .map(|c| std::str::from_utf8(c).unwrap_or(""))
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// Decode and verify parity of a Matrix Base58 Recovery Key.
    pub fn from_base58_string(input: &str) -> Result<Self> {
        let compact: String = input.chars().filter(|c| !c.is_whitespace()).collect();
        let mut decoded = bs58::decode(&compact)
            .into_vec()
            .map_err(|e| MatrixError::Crypto(format!("invalid Base58 recovery key: {e}")))?;
        if decoded.len() != 35 {
            return Err(MatrixError::Crypto(format!(
                "invalid recovery key length: expected 35, got {}",
                decoded.len()
            )));
        }
        if decoded[0..2] != RECOVERY_KEY_PREFIX {
            return Err(MatrixError::Crypto("invalid recovery key prefix".into()));
        }
        let parity = decoded[0..34].iter().fold(0u8, |acc, &b| acc ^ b);
        if decoded[34] != parity {
            return Err(MatrixError::Crypto(
                "recovery key parity check failed".into(),
            ));
        }
        let mut key = [0u8; 32];
        key.copy_from_slice(&decoded[2..34]);
        decoded.zeroize();
        Ok(Self(key))
    }

    /// Derive a 32-byte SSSS key from a passphrase using PBKDF2-HMAC-SHA512.
    pub fn from_passphrase(passphrase: &str, salt: &str, iterations: u32) -> Result<Self> {
        if iterations == 0 {
            return Err(MatrixError::Crypto(
                "PBKDF2 iterations must be > 0".into(),
            ));
        }
        let mut out = [0u8; 32];
        pbkdf2_hmac::<Sha512>(passphrase.as_bytes(), salt.as_bytes(), iterations, &mut out);
        Ok(Self(out))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SsssEncryptedSecret {
    pub iv: String,
    pub ciphertext: String,
    pub mac: String,
}

fn derive_ssss_subkeys(master_key: &[u8; 32], secret_name: &str) -> Result<([u8; 32], [u8; 32])> {
    let salt = [0u8; 32];
    let hk = Hkdf::<Sha256>::new(Some(&salt), master_key);
    let mut okm = [0u8; 64];
    hk.expand(secret_name.as_bytes(), &mut okm)
        .map_err(|e| MatrixError::Crypto(format!("HKDF expand failed: {e}")))?;
    let mut aes_key = [0u8; 32];
    let mut hmac_key = [0u8; 32];
    aes_key.copy_from_slice(&okm[..32]);
    hmac_key.copy_from_slice(&okm[32..]);
    okm.zeroize();
    Ok((aes_key, hmac_key))
}

/// Encrypt a secret using `m.secret_storage.v1.aes-hmac-sha2`.
pub fn encrypt_secret(
    master_key: &[u8; 32],
    secret_name: &str,
    plaintext: &[u8],
) -> Result<SsssEncryptedSecret> {
    let (mut aes_key, mut hmac_key) = derive_ssss_subkeys(master_key, secret_name)?;

    let mut iv = [0u8; 16];
    getrandom::fill(&mut iv).map_err(|e| MatrixError::Crypto(e.to_string()))?;
    // Per Matrix spec: clear bit 63 (byte 8, MSB) so counter never overflows
    iv[8] &= 0x7F;

    let ciphertext = aes_256_ctr_xor(&aes_key, &iv, plaintext);
    let mut mac = <HmacSha256 as KeyInit>::new_from_slice(&hmac_key)
        .map_err(|e| MatrixError::Crypto(e.to_string()))?;
    mac.update(&ciphertext);
    let tag = mac.finalize().into_bytes();

    aes_key.zeroize();
    hmac_key.zeroize();

    Ok(SsssEncryptedSecret {
        iv: STANDARD_NO_PAD.encode(iv),
        ciphertext: STANDARD_NO_PAD.encode(&ciphertext),
        mac: STANDARD_NO_PAD.encode(tag),
    })
}

/// Decrypt a secret encrypted with `m.secret_storage.v1.aes-hmac-sha2`.
pub fn decrypt_secret(
    master_key: &[u8; 32],
    secret_name: &str,
    encrypted: &SsssEncryptedSecret,
) -> Result<Vec<u8>> {
    let (mut aes_key, mut hmac_key) = derive_ssss_subkeys(master_key, secret_name)?;

    let iv_bytes = STANDARD_NO_PAD
        .decode(encrypted.iv.trim_end_matches('='))
        .map_err(|e| MatrixError::Crypto(format!("invalid SSSS IV: {e}")))?;
    if iv_bytes.len() != 16 {
        return Err(MatrixError::Crypto("invalid SSSS IV length".into()));
    }
    let iv: [u8; 16] = iv_bytes.try_into().unwrap();

    let ciphertext = STANDARD_NO_PAD
        .decode(encrypted.ciphertext.trim_end_matches('='))
        .map_err(|e| MatrixError::Crypto(format!("invalid SSSS ciphertext: {e}")))?;

    let expected_mac = STANDARD_NO_PAD
        .decode(encrypted.mac.trim_end_matches('='))
        .map_err(|e| MatrixError::Crypto(format!("invalid SSSS mac: {e}")))?;

    let mut mac = <HmacSha256 as KeyInit>::new_from_slice(&hmac_key)
        .map_err(|e| MatrixError::Crypto(e.to_string()))?;
    mac.update(&ciphertext);
    mac.verify_slice(&expected_mac)
        .map_err(|_| MatrixError::Crypto("SSSS HMAC verification failed".into()))?;

    let plaintext = aes_256_ctr_xor(&aes_key, &iv, &ciphertext);
    aes_key.zeroize();
    hmac_key.zeroize();
    Ok(plaintext)
}

pub fn build_secret_request(
    secret_name: &str,
    request_id: &str,
    requesting_device_id: &str,
) -> Value {
    json!({
        "action": "request",
        "name": secret_name,
        "request_id": request_id,
        "requesting_device_id": requesting_device_id,
    })
}

pub fn build_secret_send(request_id: &str, secret: &str) -> Value {
    json!({
        "request_id": request_id,
        "secret": secret,
    })
}
