//! MSC3814 dehydrated devices endpoints and server capability check.

use crate::http::{MatrixHttp, encode_path_segment};
use crate::types::ToDeviceEvent;
use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const DEHYDRATED_DEVICE_PATH: &str =
    "/_matrix/client/unstable/org.matrix.msc3814.v2/dehydrated_device";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PutDehydratedDeviceRequest {
    pub device_id: String,
    pub device_data: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_device_display_name: Option<String>,
    pub device_keys: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub one_time_keys: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fallback_keys: Option<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PutDehydratedDeviceResponse {
    pub device_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DehydratedDeviceResponse {
    pub device_id: String,
    pub device_data: Value,
}

#[derive(Debug, Clone, Deserialize)]
pub struct DehydratedEventsResponse {
    #[serde(default)]
    pub events: Vec<ToDeviceEvent>,
    #[serde(default)]
    pub next_batch: Option<String>,
}

/// Check `/_matrix/client/v3/capabilities` response for MSC3814 dehydrated device support.
pub fn is_dehydrated_device_supported(capabilities: &Value) -> bool {
    let caps = capabilities.get("capabilities").unwrap_or(capabilities);
    for key in [
        "m.dehydrated_device",
        "org.matrix.msc3814.dehydrated_device",
    ] {
        if let Some(entry) = caps.get(key)
            && entry.get("enabled").and_then(|v| v.as_bool()).unwrap_or(true)
        {
            return true;
        }
    }
    false
}

pub async fn get_dehydrated_device(http: &MatrixHttp) -> Result<DehydratedDeviceResponse> {
    http.get_json(DEHYDRATED_DEVICE_PATH).await
}

pub async fn put_dehydrated_device(
    http: &MatrixHttp,
    req: &PutDehydratedDeviceRequest,
) -> Result<String> {
    let resp: PutDehydratedDeviceResponse = http.put_json(DEHYDRATED_DEVICE_PATH, req).await?;
    Ok(resp.device_id)
}

pub async fn delete_dehydrated_device(http: &MatrixHttp) -> Result<()> {
    let _: Value = http
        .delete_json(DEHYDRATED_DEVICE_PATH, Option::<&Value>::None)
        .await?;
    Ok(())
}

pub async fn get_dehydrated_device_events(
    http: &MatrixHttp,
    device_id: &str,
    next_batch: Option<&str>,
) -> Result<DehydratedEventsResponse> {
    let path = format!(
        "{DEHYDRATED_DEVICE_PATH}/{}/events",
        encode_path_segment(device_id)
    );
    let body = match next_batch {
        Some(nb) => serde_json::json!({ "next_batch": nb }),
        None => serde_json::json!({}),
    };
    http.post_json(&path, &body).await
}
