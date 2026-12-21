//! MSC4108 QR login rendezvous/channel helpers, binary QR payload encoding, and capability check.

use crate::http::MatrixHttp;
use crate::{MatrixError, Result};
use reqwest::Method;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub const QR_MAGIC_PREFIX: &[u8; 6] = b"MATRIX";
pub const QR_VERSION_2: u8 = 0x02;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum QrLoginMode {
    Login = 0x03,
    Reciprocate = 0x04,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QrLoginPayload {
    pub mode: QrLoginMode,
    pub public_key: [u8; 32],
    pub rendezvous_url: String,
}

impl QrLoginPayload {
    pub fn encode(&self) -> Result<Vec<u8>> {
        let url_bytes = self.rendezvous_url.as_bytes();
        let len: u16 = url_bytes
            .len()
            .try_into()
            .map_err(|_| MatrixError::Serialization("rendezvous URL too long".to_string()))?;
        let mut out = Vec::with_capacity(6 + 1 + 1 + 32 + 2 + url_bytes.len());
        out.extend_from_slice(QR_MAGIC_PREFIX);
        out.push(QR_VERSION_2);
        out.push(self.mode as u8);
        out.extend_from_slice(&self.public_key);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(url_bytes);
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self> {
        if bytes.len() < 42 || &bytes[0..6] != QR_MAGIC_PREFIX {
            return Err(MatrixError::Serialization(
                "invalid MSC4108 QR login header".to_string(),
            ));
        }
        if bytes[6] != QR_VERSION_2 {
            return Err(MatrixError::Serialization(format!(
                "unsupported MSC4108 QR version: {}",
                bytes[6]
            )));
        }
        let mode = match bytes[7] {
            0x03 => QrLoginMode::Login,
            0x04 => QrLoginMode::Reciprocate,
            other => {
                return Err(MatrixError::Serialization(format!(
                    "unsupported MSC4108 QR mode: {other}"
                )));
            }
        };
        let mut public_key = [0u8; 32];
        public_key.copy_from_slice(&bytes[8..40]);
        let url_len = u16::from_be_bytes([bytes[40], bytes[41]]) as usize;
        if bytes.len() != 42 + url_len {
            return Err(MatrixError::Serialization(
                "truncated or trailing bytes in MSC4108 QR payload".to_string(),
            ));
        }
        let rendezvous_url = String::from_utf8(bytes[42..].to_vec())
            .map_err(|e| MatrixError::Serialization(format!("invalid UTF-8 in QR URL: {e}")))?;
        Ok(Self {
            mode,
            public_key,
            rendezvous_url,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RendezvousCreated {
    pub url: String,
    #[serde(default)]
    pub expires_at_ts: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RendezvousPollResponse {
    #[serde(default)]
    pub data: Option<String>,
    #[serde(default)]
    pub etag: Option<String>,
}

/// Check `/_matrix/client/v3/capabilities` or `/_matrix/client/v1/login/get_token` /
/// server discovery metadata for MSC4108 QR login support.
pub fn is_qr_login_supported(metadata: &Value) -> bool {
    let caps = metadata.get("capabilities").unwrap_or(metadata);
    for key in ["org.matrix.msc4108", "m.login.qr", "m.get_login_token"] {
        if let Some(v) = caps.get(key)
            && v.get("enabled").and_then(|b| b.as_bool()).unwrap_or(true)
        {
            return true;
        }
    }
    if let Some(flows) = metadata.get("flows").and_then(|v| v.as_array()) {
        return flows.iter().any(|f| {
            f.get("type")
                .and_then(|t| t.as_str())
                .is_some_and(|t| t == "m.login.token" || t == "org.matrix.msc4108")
        });
    }
    false
}

pub async fn create_rendezvous(
    http: &MatrixHttp,
    unstable_path: Option<&str>,
) -> Result<RendezvousCreated> {
    let path = unstable_path.unwrap_or("/_matrix/client/unstable/org.matrix.msc4108/rendezvous");
    http.post_json(path, &json!({})).await
}

pub async fn send_rendezvous(
    http: &MatrixHttp,
    rendezvous_url: &str,
    payload: &Value,
) -> Result<()> {
    let _: Value = http
        .request_json(Method::PUT, rendezvous_url, Some(payload), false)
        .await?;
    Ok(())
}

pub async fn receive_rendezvous(
    http: &MatrixHttp,
    rendezvous_url: &str,
) -> Result<Value> {
    http.get_json_unauth(rendezvous_url).await
}
