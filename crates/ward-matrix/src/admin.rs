//! Matrix server administration (Synapse Admin API, Conduwuit/Tuwunel/Conduit
//! `#admins:` room, standard CS API `/admin/whois`), plus account, device,
//! ignored-user, Space child, and Saved Messages utilities.

use crate::auth::{
    self, DeviceInfo, DevicesListResponse, UiaaSession, whoami,
};
use crate::discovery::{
    CapabilitiesResponse, VersionsResponse, get_capabilities, get_versions,
};
use crate::http::{MatrixHttp, encode_path_segment};
use crate::media::{MediaConfigResponse, get_media_config};
use crate::messaging::send_room_event;
use crate::rooms::{
    CreateRoomRequest, create_room, get_account_data, resolve_room_alias,
    set_account_data, set_room_state,
};
use crate::types::MatrixEvent;
use crate::{MatrixError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::time::Duration;

// ---------------------------------------------------------------------------
// Capability / Admin backend detection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AdminCapabilities {
    pub synapse_admin: bool,
    pub synapse_server_version: Option<String>,
    pub synapse_python_version: Option<String>,
    pub conduwuit_admin_room: Option<String>,
    pub cs_admin_whois: bool,
    pub versions: Option<VersionsResponse>,
    pub capabilities: Option<CapabilitiesResponse>,
    pub media_config: Option<MediaConfigResponse>,
}

#[derive(Debug, Clone, Deserialize)]
struct JoinedRoomsResponse {
    #[serde(default)]
    pub joined_rooms: Vec<String>,
}

pub async fn get_joined_rooms(http: &MatrixHttp) -> Result<Vec<String>> {
    let resp: JoinedRoomsResponse = http.get_json("/_matrix/client/v3/joined_rooms").await?;
    Ok(resp.joined_rooms)
}

/// Extract server_name from a Matrix user ID (`@local:server`).
pub fn server_name_from_user_id(user_id: &str) -> Option<&str> {
    user_id.split_once(':').map(|(_, srv)| srv)
}

/// Detect whether the user is joined to `#admins:<server_name>` (Conduwuit/Tuwunel/Conduit).
pub async fn detect_admin_room(http: &MatrixHttp, server_name: &str) -> Result<Option<String>> {
    let alias = format!("#admins:{server_name}");
    let resolved = match resolve_room_alias(http, &alias).await {
        Ok(r) => r,
        Err(_) => return Ok(None),
    };
    let joined = get_joined_rooms(http).await.unwrap_or_default();
    if joined.iter().any(|r| r == &resolved.room_id) {
        Ok(Some(resolved.room_id))
    } else {
        Ok(None)
    }
}

/// Probe Synapse Admin API, `#admins:<server>` room, CS `/admin/whois`, and server metadata.
pub async fn detect_admin_capabilities(
    http: &MatrixHttp,
    server_name: Option<&str>,
    own_user_id: Option<&str>,
) -> AdminCapabilities {
    let mut caps = AdminCapabilities {
        versions: get_versions(http).await.ok(),
        capabilities: get_capabilities(http).await.ok(),
        media_config: get_media_config(http).await.ok(),
        ..Default::default()
    };

    if let Ok(sv) = server_version(http).await {
        caps.synapse_admin = true;
        caps.synapse_server_version = Some(sv.server_version);
        caps.synapse_python_version = sv.python_version;
    }

    let resolved_server = server_name
        .map(str::to_string)
        .or_else(|| own_user_id.and_then(server_name_from_user_id).map(str::to_string));

    if let Some(srv) = resolved_server
        && let Ok(Some(room_id)) = detect_admin_room(http, &srv).await
    {
        caps.conduwuit_admin_room = Some(room_id);
    }

    if let Some(uid) = own_user_id {
        caps.cs_admin_whois = whois(http, uid).await.is_ok();
    } else if let Ok(me) = whoami(http).await {
        caps.cs_admin_whois = whois(http, &me.user_id).await.is_ok();
    }

    caps
}

// ---------------------------------------------------------------------------
// Synapse Admin API
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynapseServerVersion {
    pub server_version: String,
    #[serde(default)]
    pub python_version: Option<String>,
}

pub async fn server_version(http: &MatrixHttp) -> Result<SynapseServerVersion> {
    http.get_json("/_synapse/admin/v1/server_version").await
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistrationToken {
    pub token: String,
    #[serde(default)]
    pub uses_allowed: Option<u64>,
    #[serde(default)]
    pub pending: u64,
    #[serde(default)]
    pub completed: u64,
    #[serde(default)]
    pub expiry_time: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RegistrationTokensResponse {
    #[serde(default)]
    pub registration_tokens: Vec<RegistrationToken>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CreateRegistrationTokenRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uses_allowed: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expiry_time: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub length: Option<u32>,
}

pub async fn list_registration_tokens(
    http: &MatrixHttp,
    valid_only: Option<bool>,
) -> Result<RegistrationTokensResponse> {
    let path = match valid_only {
        Some(v) => format!("/_synapse/admin/v1/registration_tokens?valid={v}"),
        None => "/_synapse/admin/v1/registration_tokens".to_string(),
    };
    http.get_json(&path).await
}

pub async fn create_registration_token(
    http: &MatrixHttp,
    req: &CreateRegistrationTokenRequest,
) -> Result<RegistrationToken> {
    http.post_json("/_synapse/admin/v1/registration_tokens/new", req)
        .await
}

pub async fn delete_registration_token(http: &MatrixHttp, token: &str) -> Result<()> {
    let path = format!(
        "/_synapse/admin/v1/registration_tokens/{}",
        encode_path_segment(token)
    );
    let _: Value = http.delete_json::<Value, Value>(&path, None).await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynapseUserSummary {
    pub name: String,
    #[serde(default)]
    pub user_type: Option<String>,
    #[serde(default)]
    pub is_guest: i64,
    #[serde(default)]
    pub admin: i64,
    #[serde(default)]
    pub deactivated: i64,
    #[serde(default)]
    pub displayname: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub creation_ts: Option<u64>,
    #[serde(default)]
    pub erased: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynapseUsersResponse {
    #[serde(default)]
    pub users: Vec<SynapseUserSummary>,
    #[serde(default)]
    pub next_token: Option<String>,
    #[serde(default)]
    pub total: Option<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpsertSynapseUserRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub displayname: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub admin: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deactivated: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub threepids: Option<Vec<Value>>,
}

pub async fn list_users(
    http: &MatrixHttp,
    search: Option<&str>,
    limit: Option<u32>,
    from: Option<&str>,
    guests: Option<bool>,
    deactivated: Option<bool>,
) -> Result<SynapseUsersResponse> {
    let mut params = Vec::new();
    if let Some(s) = search.filter(|s| !s.is_empty()) {
        params.push(format!("name={}", encode_path_segment(s)));
    }
    if let Some(l) = limit {
        params.push(format!("limit={l}"));
    }
    if let Some(f) = from.filter(|f| !f.is_empty()) {
        params.push(format!("from={}", encode_path_segment(f)));
    }
    if let Some(g) = guests {
        params.push(format!("guests={g}"));
    }
    if let Some(d) = deactivated {
        params.push(format!("deactivated={d}"));
    }
    let path = if params.is_empty() {
        "/_synapse/admin/v2/users".to_string()
    } else {
        format!("/_synapse/admin/v2/users?{}", params.join("&"))
    };
    http.get_json(&path).await
}

pub async fn get_user(http: &MatrixHttp, user_id: &str) -> Result<Value> {
    let path = format!(
        "/_synapse/admin/v2/users/{}",
        encode_path_segment(user_id)
    );
    http.get_json(&path).await
}

pub async fn upsert_user(
    http: &MatrixHttp,
    user_id: &str,
    req: &UpsertSynapseUserRequest,
) -> Result<Value> {
    let path = format!(
        "/_synapse/admin/v2/users/{}",
        encode_path_segment(user_id)
    );
    http.put_json(&path, req).await
}

pub async fn deactivate_user(http: &MatrixHttp, user_id: &str, erase: bool) -> Result<()> {
    let path = format!(
        "/_synapse/admin/v1/deactivate/{}",
        encode_path_segment(user_id)
    );
    let _: Value = http.post_json(&path, &json!({ "erase": erase })).await?;
    Ok(())
}

pub async fn reset_password(
    http: &MatrixHttp,
    user_id: &str,
    new_password: &str,
    logout_devices: bool,
) -> Result<()> {
    let path = format!(
        "/_synapse/admin/v1/reset_password/{}",
        encode_path_segment(user_id)
    );
    let _: Value = http
        .post_json(
            &path,
            &json!({
                "new_password": new_password,
                "logout_devices": logout_devices,
            }),
        )
        .await?;
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynapseRoomSummary {
    pub room_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub canonical_alias: Option<String>,
    #[serde(default)]
    pub joined_members: u64,
    #[serde(default)]
    pub joined_local_members: u64,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub creator: Option<String>,
    #[serde(default)]
    pub encryption: Option<String>,
    #[serde(default)]
    pub federatable: bool,
    #[serde(default)]
    pub public: bool,
    #[serde(default)]
    pub join_rules: Option<String>,
    #[serde(default)]
    pub guest_access: Option<String>,
    #[serde(default)]
    pub history_visibility: Option<String>,
    #[serde(default)]
    pub state_events: u64,
    #[serde(default)]
    pub room_type: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynapseRoomsResponse {
    #[serde(default)]
    pub rooms: Vec<SynapseRoomSummary>,
    #[serde(default)]
    pub offset: Option<u64>,
    #[serde(default)]
    pub total_rooms: Option<u64>,
    #[serde(default)]
    pub next_batch: Option<String>,
    #[serde(default)]
    pub prev_batch: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DeleteRoomRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub new_room_user_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
    #[serde(default)]
    pub block: bool,
    #[serde(default = "default_true")]
    pub purge: bool,
}

fn default_true() -> bool {
    true
}

pub async fn list_rooms(
    http: &MatrixHttp,
    search_term: Option<&str>,
    limit: Option<u32>,
    from: Option<&str>,
) -> Result<SynapseRoomsResponse> {
    let mut params = Vec::new();
    if let Some(s) = search_term.filter(|s| !s.is_empty()) {
        params.push(format!("search_term={}", encode_path_segment(s)));
    }
    if let Some(l) = limit {
        params.push(format!("limit={l}"));
    }
    if let Some(f) = from.filter(|f| !f.is_empty()) {
        params.push(format!("from={}", encode_path_segment(f)));
    }
    let path = if params.is_empty() {
        "/_synapse/admin/v1/rooms".to_string()
    } else {
        format!("/_synapse/admin/v1/rooms?{}", params.join("&"))
    };
    http.get_json(&path).await
}

pub async fn delete_room(
    http: &MatrixHttp,
    room_id: &str,
    req: &DeleteRoomRequest,
) -> Result<Value> {
    let path = format!(
        "/_synapse/admin/v1/rooms/{}",
        encode_path_segment(room_id)
    );
    http.delete_json(&path, Some(req)).await
}

pub async fn make_room_admin(http: &MatrixHttp, room_id: &str, user_id: &str) -> Result<()> {
    let path = format!(
        "/_synapse/admin/v1/rooms/{}/make_room_admin",
        encode_path_segment(room_id)
    );
    let _: Value = http.post_json(&path, &json!({ "user_id": user_id })).await?;
    Ok(())
}

pub async fn send_server_notice(
    http: &MatrixHttp,
    user_id: &str,
    body: &str,
    msgtype: Option<&str>,
) -> Result<String> {
    #[derive(Deserialize)]
    struct NoticeResp {
        event_id: String,
    }
    let payload = json!({
        "user_id": user_id,
        "content": {
            "msgtype": msgtype.unwrap_or("m.text"),
            "body": body,
        }
    });
    let resp: NoticeResp = http
        .post_json("/_synapse/admin/v1/send_server_notice", &payload)
        .await?;
    Ok(resp.event_id)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederationDestination {
    pub destination: String,
    #[serde(default)]
    pub retry_last_ts: Option<u64>,
    #[serde(default)]
    pub retry_interval: Option<u64>,
    #[serde(default)]
    pub failure_ts: Option<u64>,
    #[serde(default)]
    pub last_successful_stream_ordering: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FederationDestinationsResponse {
    #[serde(default)]
    pub destinations: Vec<FederationDestination>,
    #[serde(default)]
    pub total: Option<u64>,
    #[serde(default)]
    pub next_token: Option<String>,
}

pub async fn list_federation_destinations(
    http: &MatrixHttp,
    limit: Option<u32>,
    from: Option<&str>,
) -> Result<FederationDestinationsResponse> {
    let mut params = Vec::new();
    if let Some(l) = limit {
        params.push(format!("limit={l}"));
    }
    if let Some(f) = from.filter(|f| !f.is_empty()) {
        params.push(format!("from={}", encode_path_segment(f)));
    }
    let path = if params.is_empty() {
        "/_synapse/admin/v1/federation/destinations".to_string()
    } else {
        format!(
            "/_synapse/admin/v1/federation/destinations?{}",
            params.join("&")
        )
    };
    http.get_json(&path).await
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PurgeMediaCacheResponse {
    #[serde(default)]
    pub deleted: u64,
}

pub async fn purge_media_cache(
    http: &MatrixHttp,
    before_ts_ms: u64,
) -> Result<PurgeMediaCacheResponse> {
    let path = format!("/_synapse/admin/v1/purge_media_cache?before_ts={before_ts_ms}");
    http.post_json(&path, &json!({})).await
}

// ---------------------------------------------------------------------------
// Conduwuit / Tuwunel / Conduit Admin Room
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AdminRoomCommandResult {
    pub request_event_id: String,
    pub response_event_id: Option<String>,
    pub response_sender: Option<String>,
    pub response_body: Option<String>,
    pub response_formatted_body: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RoomMessagesChunk {
    #[serde(default)]
    chunk: Vec<MatrixEvent>,
}

/// Normalize an admin room command so it starts with `!admin `.
pub fn format_admin_command(command: &str) -> String {
    let trimmed = command.trim();
    if trimmed.starts_with("!admin") {
        trimmed.to_string()
    } else if trimmed.is_empty() {
        "!admin help".to_string()
    } else {
        format!("!admin {trimmed}")
    }
}

/// Send an `!admin <cmd>` message to `#admins:<server>` and poll briefly for the server bot's response.
pub async fn send_admin_room_command(
    http: &MatrixHttp,
    admin_room_id: &str,
    command: &str,
    own_user_id: Option<&str>,
    timeout_ms: u64,
) -> Result<AdminRoomCommandResult> {
    let text = format_admin_command(command);
    let content = json!({
        "msgtype": "m.text",
        "body": text,
    });
    let request_event_id = send_room_event(
        http,
        admin_room_id,
        "m.room.message",
        &content,
        false,
        None,
    )
    .await?;

    let messages_path = format!(
        "/_matrix/client/v3/rooms/{}/messages?dir=b&limit=10",
        encode_path_segment(admin_room_id)
    );
    let deadline = std::time::Instant::now() + Duration::from_millis(timeout_ms.max(250));
    while std::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(250)).await;
        if let Ok(resp) = http.get_json::<RoomMessagesChunk>(&messages_path).await {
            // `dir=b` returns newest first; find events before our request_event_id in the slice
            // (i.e. newer than our request).
            for ev in &resp.chunk {
                if ev.event_id.as_deref() == Some(request_event_id.as_str()) {
                    break;
                }
                let is_self = own_user_id.is_some_and(|me| ev.sender.as_deref() == Some(me));
                if !is_self && ev.event_type == "m.room.message" {
                    let body = ev
                        .content
                        .get("body")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    let formatted = ev
                        .content
                        .get("formatted_body")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    return Ok(AdminRoomCommandResult {
                        request_event_id,
                        response_event_id: ev.event_id.clone(),
                        response_sender: ev.sender.clone(),
                        response_body: body,
                        response_formatted_body: formatted,
                    });
                }
            }
        }
    }

    Ok(AdminRoomCommandResult {
        request_event_id,
        response_event_id: None,
        response_sender: None,
        response_body: None,
        response_formatted_body: None,
    })
}

// ---------------------------------------------------------------------------
// Standard Matrix CS API Admin & Metadata
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhoisConnectionInfo {
    #[serde(default)]
    pub ip: Option<String>,
    #[serde(default)]
    pub last_seen: Option<u64>,
    #[serde(default)]
    pub user_agent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhoisSessionInfo {
    #[serde(default)]
    pub connections: Vec<WhoisConnectionInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhoisDeviceInfo {
    #[serde(default)]
    pub sessions: Vec<WhoisSessionInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhoisResponse {
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub devices: BTreeMap<String, WhoisDeviceInfo>,
}

pub async fn whois(http: &MatrixHttp, user_id: &str) -> Result<WhoisResponse> {
    let path = format!(
        "/_matrix/client/v3/admin/whois/{}",
        encode_path_segment(user_id)
    );
    http.get_json(&path).await
}

pub async fn server_versions(http: &MatrixHttp) -> Result<VersionsResponse> {
    get_versions(http).await
}

pub async fn server_capabilities(http: &MatrixHttp) -> Result<CapabilitiesResponse> {
    get_capabilities(http).await
}

pub async fn server_media_config(http: &MatrixHttp) -> Result<MediaConfigResponse> {
    get_media_config(http).await
}

// ---------------------------------------------------------------------------
// Account / Session / Space / Saved Messages Utilities
// ---------------------------------------------------------------------------

pub async fn list_devices(http: &MatrixHttp) -> Result<Vec<DeviceInfo>> {
    let resp: DevicesListResponse = auth::list_devices(http).await?;
    Ok(resp.devices)
}

pub async fn rename_device(
    http: &MatrixHttp,
    device_id: &str,
    display_name: &str,
) -> Result<()> {
    auth::update_device_display_name(http, device_id, display_name).await
}

/// Delete multiple devices via `POST /_matrix/client/v3/delete_devices` (supports UIAA).
/// Returns `Ok(None)` on success, or `Ok(Some(UiaaSession))` when UIAA authentication is required.
pub async fn delete_devices(
    http: &MatrixHttp,
    device_ids: &[String],
    auth_payload: Option<Value>,
) -> Result<Option<UiaaSession>> {
    let mut body = json!({ "devices": device_ids });
    if let Some(a) = auth_payload {
        body["auth"] = a;
    }
    auth::request_uiaa_json(
        http,
        reqwest::Method::POST,
        "/_matrix/client/v3/delete_devices",
        &body,
    )
    .await
}

pub async fn get_ignored_users(http: &MatrixHttp, user_id: &str) -> Result<Vec<String>> {
    match get_account_data(http, user_id, "m.ignored_user_list").await {
        Ok(val) => {
            let users = val
                .get("ignored_users")
                .and_then(|v| v.as_object())
                .map(|obj| obj.keys().cloned().collect())
                .unwrap_or_default();
            Ok(users)
        }
        Err(MatrixError::Api { status: 404, .. }) => Ok(Vec::new()),
        Err(e) => Err(e),
    }
}

pub async fn set_ignored_users(
    http: &MatrixHttp,
    user_id: &str,
    user_ids: &[String],
) -> Result<()> {
    let mut map = serde_json::Map::new();
    for uid in user_ids {
        let trimmed = uid.trim();
        if !trimmed.is_empty() {
            map.insert(trimmed.to_string(), json!({}));
        }
    }
    set_account_data(
        http,
        user_id,
        "m.ignored_user_list",
        &json!({ "ignored_users": map }),
    )
    .await
}

pub async fn add_space_child(
    http: &MatrixHttp,
    space_id: &str,
    child_room_id: &str,
    via: &[String],
    order: Option<&str>,
    suggested: bool,
) -> Result<String> {
    let mut content = json!({
        "via": via,
        "suggested": suggested,
    });
    if let Some(ord) = order.filter(|o| !o.is_empty()) {
        content["order"] = json!(ord);
    }
    set_room_state(http, space_id, "m.space.child", child_room_id, &content).await
}

pub async fn remove_space_child(
    http: &MatrixHttp,
    space_id: &str,
    child_room_id: &str,
) -> Result<String> {
    set_room_state(http, space_id, "m.space.child", child_room_id, &json!({})).await
}

pub const SAVED_MESSAGES_ACCOUNT_DATA_TYPE: &str = "org.ward.saved_messages";

/// Get or create the user's private Saved Messages self-room (`org.ward.saved_messages` account data).
pub async fn get_or_create_saved_messages_room(
    http: &MatrixHttp,
    own_user_id: &str,
    encrypted: bool,
) -> Result<String> {
    if let Ok(val) = get_account_data(http, own_user_id, SAVED_MESSAGES_ACCOUNT_DATA_TYPE).await
        && let Some(room_id) = val.get("room_id").and_then(|v| v.as_str())
        && !room_id.is_empty()
    {
        return Ok(room_id.to_string());
    }

    let mut initial_state = Vec::new();
    if encrypted {
        initial_state.push(json!({
            "type": "m.room.encryption",
            "state_key": "",
            "content": { "algorithm": "m.megolm.v1.aes-sha2" }
        }));
    }
    let req = CreateRoomRequest {
        name: Some("Saved Messages".to_string()),
        topic: Some("Private personal notes and saved messages".to_string()),
        preset: Some("trusted_private_chat".to_string()),
        visibility: Some("private".to_string()),
        initial_state,
        ..Default::default()
    };
    let room_id = create_room(http, &req).await?;
    set_account_data(
        http,
        own_user_id,
        SAVED_MESSAGES_ACCOUNT_DATA_TYPE,
        &json!({ "room_id": room_id }),
    )
    .await?;
    Ok(room_id)
}

pub async fn logout_device(http: &MatrixHttp, all_devices: bool) -> Result<()> {
    if all_devices {
        auth::logout_all(http).await
    } else {
        auth::logout(http).await
    }
}
