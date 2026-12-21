//! MatrixRTC / Element Call (MSC3401 + MSC4143 + MSC4195):
//! - RTC focus discovery (`.well-known` & `/_matrix/client/v1/rtc/transports`)
//! - Room call membership state (`org.matrix.msc3401.call.member` / `m.rtc.member`)
//! - OpenID token -> LiveKit SFU JWT exchange
//! - Per-participant E2EE media keys (`m.call.encryption_keys`) + SFrame AES-128-GCM cipher

use crate::discovery::{RtcFocus, discover_server};
use crate::http::{MatrixHttp, encode_path_segment};
use crate::rooms::set_room_state;
use crate::{MatrixError, Result};
use aes_gcm::aead::{Aead, KeyInit, Payload};
use aes_gcm::{Aes128Gcm, Nonce};
use base64::Engine;
use base64::engine::general_purpose::STANDARD_NO_PAD;
use hkdf::Hkdf;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use std::sync::atomic::{AtomicU64, Ordering};
use zeroize::Zeroize;

#[derive(Debug, Clone, Deserialize)]
pub struct OpenIdTokenResponse {
    pub access_token: String,
    pub token_type: String,
    pub matrix_server_name: String,
    pub expires_in: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LiveKitJwtResponse {
    pub url: String,
    pub jwt: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtcMemberState {
    pub application: String,
    pub call_id: String,
    pub device_id: String,
    pub expires_ts: u64,
    pub foci_preferred: Vec<RtcFocus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus_active: Option<Value>,
}

/// Discover MatrixRTC foci via `/_matrix/client/v1/rtc/transports` or `.well-known`.
pub async fn discover_rtc_foci(http: &MatrixHttp, server_name: &str) -> Result<Vec<RtcFocus>> {
    #[derive(Deserialize)]
    struct TransportsResp {
        #[serde(default)]
        rtc_foci: Vec<RtcFocus>,
    }
    if let Ok(resp) = http
        .get_json::<TransportsResp>("/_matrix/client/v1/rtc/transports")
        .await
        && !resp.rtc_foci.is_empty()
    {
        return Ok(resp.rtc_foci);
    }
    let disc = discover_server(http, server_name).await?;
    Ok(disc.rtc_foci)
}

/// Publish or refresh MatrixRTC call membership state (`org.matrix.msc3401.call.member`).
pub async fn publish_call_member(
    http: &MatrixHttp,
    room_id: &str,
    user_id: &str,
    device_id: &str,
    call_id: &str,
    foci_preferred: Vec<RtcFocus>,
    ttl_ms: u64,
) -> Result<String> {
    let now_ms = chrono::Utc::now().timestamp_millis().max(0) as u64;
    let state_key = format!("_{user_id}_{device_id}_m.call");
    let content = json!({
        "application": "m.call",
        "call_id": call_id,
        "device_id": device_id,
        "scope": "m.room",
        "expires_ts": now_ms + ttl_ms,
        "foci_preferred": foci_preferred,
        "focus_active": {
            "type": "livekit",
            "focus_selection": "oldest_membership",
        }
    });
    set_room_state(
        http,
        room_id,
        "org.matrix.msc3401.call.member",
        &state_key,
        &content,
    )
    .await
}

/// Clear MatrixRTC call membership state on leave.
pub async fn leave_call_member(
    http: &MatrixHttp,
    room_id: &str,
    user_id: &str,
    device_id: &str,
) -> Result<String> {
    let state_key = format!("_{user_id}_{device_id}_m.call");
    set_room_state(
        http,
        room_id,
        "org.matrix.msc3401.call.member",
        &state_key,
        &json!({}),
    )
    .await
}

/// Request a Matrix OpenID token (`POST /user/{userId}/openid/request_token`).
pub async fn request_openid_token(
    http: &MatrixHttp,
    user_id: &str,
) -> Result<OpenIdTokenResponse> {
    let path = format!(
        "/_matrix/client/v3/user/{}/openid/request_token",
        encode_path_segment(user_id)
    );
    http.post_json(&path, &json!({})).await
}

/// Exchange a Matrix OpenID token at `livekit_service_url/sfu/get` for a LiveKit SFU JWT.
pub async fn exchange_livekit_jwt(
    http: &MatrixHttp,
    livekit_service_url: &str,
    room_id: &str,
    device_id: &str,
    openid_token: &OpenIdTokenResponse,
) -> Result<LiveKitJwtResponse> {
    let url = format!("{}/sfu/get", livekit_service_url.trim_end_matches('/'));
    let body = json!({
        "room": room_id,
        "device_id": device_id,
        "openid_token": {
            "access_token": openid_token.access_token,
            "token_type": openid_token.token_type,
            "matrix_server_name": openid_token.matrix_server_name,
            "expires_in": openid_token.expires_in,
        }
    });
    let resp = http
        .raw_client()
        .post(&url)
        .json(&body)
        .send()
        .await
        .map_err(|e| MatrixError::Call(format!("LiveKit JWT request failed: {e}")))?;
    let status = resp.status();
    let text = resp
        .text()
        .await
        .map_err(|e| MatrixError::Call(e.to_string()))?;
    if !status.is_success() {
        return Err(MatrixError::Call(format!(
            "LiveKit JWT exchange failed ({}): {text}",
            status.as_u16()
        )));
    }
    serde_json::from_str(&text).map_err(|e| MatrixError::Serialization(e.to_string()))
}

/// Build an `m.call.encryption_keys` to-device payload for MatrixRTC E2EE.
pub fn build_encryption_keys_event(
    call_id: &str,
    device_id: &str,
    key_index: u8,
    raw_key: &[u8],
) -> Value {
    json!({
        "call_id": call_id,
        "device_id": device_id,
        "keys": [{
            "index": key_index,
            "key": STANDARD_NO_PAD.encode(raw_key),
        }]
    })
}

/// Pure-Rust SFrame AES-128-GCM cipher (RFC 9605) for MatrixRTC E2EE media frames.
pub struct SframeCipher {
    key_id: u8,
    aes_key: [u8; 16],
    salt: [u8; 12],
    counter: AtomicU64,
}

impl Drop for SframeCipher {
    fn drop(&mut self) {
        self.aes_key.zeroize();
        self.salt.zeroize();
    }
}

impl SframeCipher {
    /// Derive SFrame AES-128-GCM key and 12-byte salt from a shared media key using HKDF-SHA-256.
    pub fn from_media_key(key_id: u8, media_key: &[u8]) -> Result<Self> {
        let hk = Hkdf::<Sha256>::new(None, media_key);
        let mut aes_key = [0u8; 16];
        let mut salt = [0u8; 12];
        hk.expand(b"SFrame 1.0 Secret key AES-128-GCM", &mut aes_key)
            .map_err(|e| MatrixError::Crypto(format!("SFrame HKDF key failed: {e}")))?;
        hk.expand(b"SFrame 1.0 Secret salt AES-128-GCM", &mut salt)
            .map_err(|e| MatrixError::Crypto(format!("SFrame HKDF salt failed: {e}")))?;
        Ok(Self {
            key_id: key_id & 0x07,
            aes_key,
            salt,
            counter: AtomicU64::new(1),
        })
    }

    fn nonce_for_counter(&self, ctr: u64) -> [u8; 12] {
        let mut ctr_bytes = [0u8; 12];
        ctr_bytes[4..12].copy_from_slice(&ctr.to_be_bytes());
        let mut nonce = self.salt;
        for i in 0..12 {
            nonce[i] ^= ctr_bytes[i];
        }
        nonce
    }

    /// Encrypt a plaintext media frame into `[SFrame header | AES-128-GCM ciphertext+tag]`.
    pub fn encrypt_frame(&self, plaintext: &[u8]) -> Result<Vec<u8>> {
        let ctr = self.counter.fetch_add(1, Ordering::Relaxed);
        let header = encode_sframe_header(self.key_id, ctr);
        let nonce_bytes = self.nonce_for_counter(ctr);
        let cipher = Aes128Gcm::new_from_slice(&self.aes_key)
            .map_err(|e| MatrixError::Crypto(e.to_string()))?;

        let ct = cipher
            .encrypt(
                &Nonce::from(nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: &header,
                },
            )
            .map_err(|e| MatrixError::Crypto(format!("SFrame encrypt failed: {e}")))?;

        let mut out = Vec::with_capacity(header.len() + ct.len());
        out.extend_from_slice(&header);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    /// Decrypt an SFrame-encrypted media frame, verifying key_id and AES-GCM tag.
    pub fn decrypt_frame(&self, frame: &[u8]) -> Result<Vec<u8>> {
        let (key_id, ctr, header_len) = decode_sframe_header(frame)?;
        if key_id != self.key_id {
            return Err(MatrixError::Crypto(format!(
                "SFrame key_id mismatch: expected {}, got {key_id}",
                self.key_id
            )));
        }
        let header = &frame[..header_len];
        let ct = &frame[header_len..];
        let nonce_bytes = self.nonce_for_counter(ctr);
        let cipher = Aes128Gcm::new_from_slice(&self.aes_key)
            .map_err(|e| MatrixError::Crypto(e.to_string()))?;

        cipher
            .decrypt(
                &Nonce::from(nonce_bytes),
                Payload {
                    msg: ct,
                    aad: header,
                },
            )
            .map_err(|_| MatrixError::Crypto("SFrame decrypt/auth failed".into()))
    }
}

fn encode_sframe_header(key_id: u8, ctr: u64) -> Vec<u8> {
    let ctr_bytes = ctr.to_be_bytes();
    let first_nonzero = ctr_bytes.iter().position(|&b| b != 0).unwrap_or(7);
    let len_bytes = 8 - first_nonzero; // 1..=8
    let config = ((len_bytes as u8 - 1) << 4) | (key_id & 0x07);
    let mut header = Vec::with_capacity(1 + len_bytes);
    header.push(config);
    header.extend_from_slice(&ctr_bytes[first_nonzero..]);
    header
}

fn decode_sframe_header(frame: &[u8]) -> Result<(u8, u64, usize)> {
    if frame.is_empty() {
        return Err(MatrixError::Crypto("empty SFrame packet".into()));
    }
    let config = frame[0];
    let key_id = config & 0x07;
    let ctr_len = ((config >> 4) & 0x07) as usize + 1;
    if frame.len() < 1 + ctr_len {
        return Err(MatrixError::Crypto("truncated SFrame header".into()));
    }
    let mut ctr_buf = [0u8; 8];
    ctr_buf[8 - ctr_len..].copy_from_slice(&frame[1..1 + ctr_len]);
    let ctr = u64::from_be_bytes(ctr_buf);
    Ok((key_id, ctr, 1 + ctr_len))
}

#[derive(Debug, Clone, Deserialize)]
pub struct DelayedEventResponse {
    pub delay_id: String,
}

/// MSC4140: schedule a delayed room event (used as MatrixRTC disconnect/heartbeat safety net).
pub async fn put_delayed_event(
    http: &MatrixHttp,
    room_id: &str,
    event_type: &str,
    state_key: Option<&str>,
    content: &Value,
    delay_ms: u64,
    parent_delay_id: Option<&str>,
) -> Result<DelayedEventResponse> {
    let mut path = match state_key {
        Some(sk) => format!(
            "/_matrix/client/unstable/org.matrix.msc4140/rooms/{}/state/{}/{}?delay={delay_ms}",
            encode_path_segment(room_id),
            encode_path_segment(event_type),
            encode_path_segment(sk),
        ),
        None => format!(
            "/_matrix/client/unstable/org.matrix.msc4140/rooms/{}/send/{}?delay={delay_ms}",
            encode_path_segment(room_id),
            encode_path_segment(event_type),
        ),
    };
    if let Some(pid) = parent_delay_id {
        path.push_str(&format!("&parent_delay_id={}", encode_path_segment(pid)));
    }
    http.post_json(&path, content).await
}

/// MSC4140: update a scheduled delayed event (`action`: `"restart"`, `"send"`, or `"cancel"`).
pub async fn update_delayed_event(
    http: &MatrixHttp,
    delay_id: &str,
    action: &str,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/unstable/org.matrix.msc4140/delayed_events/{}",
        encode_path_segment(delay_id)
    );
    let _: Value = http.post_json(&path, &json!({ "action": action })).await?;
    Ok(())
}
