//! Matrix media (CS v1.11+ authenticated media with legacy v3 fallback,
//! upload, and AES-256-CTR + SHA-256 encrypted `m.file` attachments).

use crate::http::{MatrixHttp, encode_path_segment};
use crate::types::{EncryptedFile, JsonWebKey, MxcUri};
use crate::{MatrixError, Result};
use aes::Aes256;
use aes::cipher::{BlockCipherEncrypt, KeyInit};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use zeroize::Zeroize;

#[derive(Debug, Clone, serde::Serialize, Deserialize)]
pub struct MediaConfigResponse {
    #[serde(rename = "m.upload.size", default)]
    pub upload_size: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MediaUploadResponse {
    pub content_uri: String,
}

pub async fn get_media_config(http: &MatrixHttp) -> Result<MediaConfigResponse> {
    match http.get_json("/_matrix/client/v1/media/config").await {
        Ok(cfg) => Ok(cfg),
        Err(MatrixError::Api {
            status, errcode, ..
        }) if status == 404 || errcode == "M_UNRECOGNIZED" => {
            http.get_json("/_matrix/media/v3/config").await
        }
        Err(e) => Err(e),
    }
}

pub async fn upload_media(
    http: &MatrixHttp,
    bytes: Vec<u8>,
    content_type: &str,
    filename: Option<&str>,
) -> Result<String> {
    let path = match filename {
        Some(name) if !name.is_empty() => format!(
            "/_matrix/media/v3/upload?filename={}",
            encode_path_segment(name)
        ),
        _ => "/_matrix/media/v3/upload".to_string(),
    };
    let resp: MediaUploadResponse = http.post_bytes(&path, content_type, bytes).await?;
    Ok(resp.content_uri)
}

/// Download media using CS v1.11+ authenticated endpoints, falling back to
/// legacy `/_matrix/media/v3/download` only on pre-v1.11 servers.
pub async fn download_media(http: &MatrixHttp, mxc: &MxcUri) -> Result<(Vec<u8>, Option<String>)> {
    let (server, media_id) = mxc.parts();
    let auth_path = format!(
        "/_matrix/client/v1/media/download/{}/{}",
        encode_path_segment(server),
        encode_path_segment(media_id)
    );
    match http.get_bytes(&auth_path, true).await {
        Ok(res) => Ok(res),
        Err(MatrixError::Api {
            status, errcode, ..
        }) if status == 404 || errcode == "M_UNRECOGNIZED" => {
            let legacy_path = format!(
                "/_matrix/media/v3/download/{}/{}",
                encode_path_segment(server),
                encode_path_segment(media_id)
            );
            http.get_bytes(&legacy_path, false).await
        }
        Err(e) => Err(e),
    }
}

/// Download a media thumbnail using CS v1.11+ authenticated endpoints with v3 fallback.
pub async fn download_thumbnail(
    http: &MatrixHttp,
    mxc: &MxcUri,
    width: u32,
    height: u32,
    method: &str,
) -> Result<(Vec<u8>, Option<String>)> {
    let (server, media_id) = mxc.parts();
    let auth_path = format!(
        "/_matrix/client/v1/media/thumbnail/{}/{}?width={width}&height={height}&method={method}",
        encode_path_segment(server),
        encode_path_segment(media_id)
    );
    match http.get_bytes(&auth_path, true).await {
        Ok(res) => Ok(res),
        Err(MatrixError::Api {
            status, errcode, ..
        }) if status == 404 || errcode == "M_UNRECOGNIZED" => {
            let legacy_path = format!(
                "/_matrix/media/v3/thumbnail/{}/{}?width={width}&height={height}&method={method}",
                encode_path_segment(server),
                encode_path_segment(media_id)
            );
            http.get_bytes(&legacy_path, false).await
        }
        Err(e) => Err(e),
    }
}

/// Encrypt attachment bytes using Matrix `EncryptedFile` v2 (AES-256-CTR + SHA-256).
/// Returns `(ciphertext, EncryptedFile metadata with placeholder url="")`.
pub fn encrypt_attachment(plaintext: &[u8]) -> Result<(Vec<u8>, EncryptedFile)> {
    let mut key = [0u8; 32];
    getrandom::fill(&mut key).map_err(|e| MatrixError::Crypto(format!("RNG failed: {e}")))?;

    // Matrix spec: 64-bit random IV in upper 8 bytes + 64-bit zero counter in lower 8 bytes.
    let mut iv = [0u8; 16];
    getrandom::fill(&mut iv[..8]).map_err(|e| MatrixError::Crypto(format!("RNG failed: {e}")))?;

    let ciphertext = aes_256_ctr_xor(&key, &iv, plaintext);
    let digest = Sha256::digest(&ciphertext);

    let mut hashes = BTreeMap::new();
    hashes.insert("sha256".to_string(), STANDARD_NO_PAD.encode(digest));

    let k_b64 = URL_SAFE_NO_PAD.encode(key);
    key.zeroize();

    let meta = EncryptedFile {
        url: String::new(),
        key: JsonWebKey {
            kty: "oct".to_string(),
            key_ops: vec!["encrypt".to_string(), "decrypt".to_string()],
            alg: "A256CTR".to_string(),
            k: k_b64,
            ext: true,
        },
        iv: STANDARD_NO_PAD.encode(iv),
        hashes,
        v: "v2".to_string(),
    };

    Ok((ciphertext, meta))
}

/// Decrypt a Matrix `EncryptedFile` v2 attachment, verifying its SHA-256 hash first.
pub fn decrypt_attachment(ciphertext: &[u8], file: &EncryptedFile) -> Result<Vec<u8>> {
    if file.v != "v2" {
        return Err(MatrixError::Crypto(format!(
            "unsupported EncryptedFile version: {}",
            file.v
        )));
    }
    if file.key.alg != "A256CTR" {
        return Err(MatrixError::Crypto(format!(
            "unsupported EncryptedFile alg: {}",
            file.key.alg
        )));
    }

    let expected_hash_b64 = file
        .hashes
        .get("sha256")
        .ok_or_else(|| MatrixError::Crypto("EncryptedFile missing sha256 hash".into()))?;
    let expected_hash = STANDARD_NO_PAD
        .decode(expected_hash_b64.trim_end_matches('='))
        .map_err(|e| MatrixError::Crypto(format!("invalid sha256 base64: {e}")))?;
    let actual_hash = Sha256::digest(ciphertext);
    if actual_hash.as_slice() != expected_hash.as_slice() {
        return Err(MatrixError::Crypto(
            "EncryptedFile SHA-256 integrity check failed".into(),
        ));
    }

    let mut key_bytes = URL_SAFE_NO_PAD
        .decode(file.key.k.trim_end_matches('='))
        .map_err(|e| MatrixError::Crypto(format!("invalid JWK key base64url: {e}")))?;
    if key_bytes.len() != 32 {
        key_bytes.zeroize();
        return Err(MatrixError::Crypto(format!(
            "invalid AES-256 key length: {}",
            key_bytes.len()
        )));
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&key_bytes);
    key_bytes.zeroize();

    let iv_bytes = STANDARD_NO_PAD
        .decode(file.iv.trim_end_matches('='))
        .map_err(|e| MatrixError::Crypto(format!("invalid IV base64: {e}")))?;
    if iv_bytes.len() != 16 {
        key.zeroize();
        return Err(MatrixError::Crypto(format!(
            "invalid AES-CTR IV length: {}",
            iv_bytes.len()
        )));
    }
    let iv: [u8; 16] = iv_bytes.try_into().unwrap();

    let plaintext = aes_256_ctr_xor(&key, &iv, ciphertext);
    key.zeroize();
    Ok(plaintext)
}

/// Pure-Rust AES-256-CTR keystream XOR using `aes::Aes256` (big-endian 128-bit counter increment).
pub(crate) fn aes_256_ctr_xor(key: &[u8; 32], iv: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let cipher = Aes256::new_from_slice(key).expect("32-byte key");
    let mut counter = *iv;
    let mut out = Vec::with_capacity(data.len());

    for chunk in data.chunks(16) {
        let mut block = aes::Block::from(counter);
        cipher.encrypt_block(&mut block);
        for (b, k) in chunk.iter().zip(block.iter()) {
            out.push(b ^ k);
        }
        // Increment 128-bit big-endian counter
        for byte in counter.iter_mut().rev() {
            let (next, overflow) = byte.overflowing_add(1);
            *byte = next;
            if !overflow {
                break;
            }
        }
    }

    out
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UrlPreviewResponse {
    #[serde(default, rename = "og:title")]
    pub title: Option<String>,
    #[serde(default, rename = "og:description")]
    pub description: Option<String>,
    #[serde(default, rename = "og:image")]
    pub image: Option<String>,
    #[serde(default, rename = "og:image:width")]
    pub image_width: Option<u64>,
    #[serde(default, rename = "og:image:height")]
    pub image_height: Option<u64>,
    #[serde(default, rename = "matrix:image:size")]
    pub image_size: Option<u64>,
    #[serde(default, rename = "og:image:type")]
    pub image_type: Option<String>,
    #[serde(default, rename = "og:site_name")]
    pub site_name: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Fetch OpenGraph URL preview metadata via Matrix v1.11 authenticated media endpoint
/// (`GET /_matrix/client/v1/media/preview_url`), falling back to legacy `/_matrix/media/v3/preview_url`.
pub async fn preview_url(
    http: &MatrixHttp,
    url: &str,
    ts: Option<u64>,
) -> Result<UrlPreviewResponse> {
    let mut query = format!("url={}", encode_path_segment(url));
    if let Some(t) = ts {
        query.push_str(&format!("&ts={t}"));
    }
    let auth_path = format!("/_matrix/client/v1/media/preview_url?{query}");
    match http.get_json(&auth_path).await {
        Ok(res) => Ok(res),
        Err(MatrixError::Api {
            status, errcode, ..
        }) if status == 404 || errcode == "M_UNRECOGNIZED" => {
            let legacy_path = format!("/_matrix/media/v3/preview_url?{query}");
            http.get_json(&legacy_path).await
        }
        Err(e) => Err(e),
    }
}
