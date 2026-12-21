//! Matrix rooms, DMs, Spaces hierarchy, moderation, directory search,
//! account data, profiles, and pushers.

use crate::http::{MatrixHttp, encode_path_segment};
use crate::types::{MatrixEvent, SpaceChildInfo, UserProfile};
use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

#[derive(Debug, Clone, Default, Serialize)]
pub struct CreateRoomRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_alias_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preset: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub visibility: Option<String>,
    #[serde(default)]
    pub is_direct: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub invite: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub initial_state: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub creation_content: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub room_version: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RoomIdResponse {
    pub room_id: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SpaceHierarchyResponse {
    pub rooms: Vec<SpaceChildInfo>,
    #[serde(default)]
    pub next_batch: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UserDirectoryResponse {
    pub results: Vec<UserDirectoryEntry>,
    #[serde(default)]
    pub limited: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct UserDirectoryEntry {
    pub user_id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PublicRoomsResponse {
    pub chunk: Vec<PublicRoomEntry>,
    #[serde(default)]
    pub next_batch: Option<String>,
    #[serde(default)]
    pub total_room_count_estimate: Option<u64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PublicRoomEntry {
    pub room_id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub canonical_alias: Option<String>,
    #[serde(default)]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub num_joined_members: u64,
    #[serde(default)]
    pub world_readable: bool,
    #[serde(default)]
    pub guest_can_join: bool,
    #[serde(default)]
    pub room_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RoomAliasResponse {
    pub room_id: String,
    #[serde(default)]
    pub servers: Vec<String>,
}

pub async fn create_room(http: &MatrixHttp, req: &CreateRoomRequest) -> Result<String> {
    let resp: RoomIdResponse = http.post_json("/_matrix/client/v3/createRoom", req).await?;
    Ok(resp.room_id)
}

/// Create a 1:1 Direct Message room (optionally encrypted at creation time)
/// and update `m.direct` account data.
pub async fn create_dm(
    http: &MatrixHttp,
    own_user_id: &str,
    peer_user_id: &str,
    encrypted: bool,
) -> Result<String> {
    let mut initial_state = Vec::new();
    if encrypted {
        initial_state.push(json!({
            "type": "m.room.encryption",
            "state_key": "",
            "content": { "algorithm": "m.megolm.v1.aes-sha2" }
        }));
    }
    let req = CreateRoomRequest {
        preset: Some("trusted_private_chat".to_string()),
        visibility: Some("private".to_string()),
        is_direct: true,
        invite: vec![peer_user_id.to_string()],
        initial_state,
        ..Default::default()
    };
    let room_id = create_room(http, &req).await?;

    // Update m.direct account data
    let mut direct_map: BTreeMap<String, Vec<String>> =
        get_account_data(http, own_user_id, "m.direct")
            .await
            .and_then(|v| serde_json::from_value(v).map_err(|e| crate::MatrixError::Serialization(e.to_string())))
            .unwrap_or_default();
    let entry = direct_map.entry(peer_user_id.to_string()).or_default();
    if !entry.contains(&room_id) {
        entry.push(room_id.clone());
    }
    let _ = set_account_data(http, own_user_id, "m.direct", &json!(direct_map)).await;

    Ok(room_id)
}

pub async fn create_space(
    http: &MatrixHttp,
    name: &str,
    topic: Option<&str>,
    is_public: bool,
) -> Result<String> {
    let req = CreateRoomRequest {
        name: Some(name.to_string()),
        topic: topic.map(ToOwned::to_owned),
        preset: Some(if is_public {
            "public_chat".to_string()
        } else {
            "private_chat".to_string()
        }),
        visibility: Some(if is_public {
            "public".to_string()
        } else {
            "private".to_string()
        }),
        creation_content: Some(json!({ "type": "m.space" })),
        ..Default::default()
    };
    create_room(http, &req).await
}

pub fn build_join_room_path(room_id_or_alias: &str, via: &[String]) -> String {
    let mut path = format!(
        "/_matrix/client/v3/join/{}",
        encode_path_segment(room_id_or_alias)
    );
    if !via.is_empty() {
        let qs: Vec<String> = via
            .iter()
            .filter(|s| !s.is_empty())
            .map(|s| format!("server_name={}", encode_path_segment(s)))
            .collect();
        if !qs.is_empty() {
            path.push('?');
            path.push_str(&qs.join("&"));
        }
    }
    path
}

pub async fn join_room(
    http: &MatrixHttp,
    room_id_or_alias: &str,
    via: &[String],
    reason: Option<&str>,
) -> Result<String> {
    let path = build_join_room_path(room_id_or_alias, via);
    let body = match reason {
        Some(r) => json!({ "reason": r }),
        None => json!({}),
    };
    let resp: RoomIdResponse = http.post_json(&path, &body).await?;
    Ok(resp.room_id)
}

pub async fn knock_room(
    http: &MatrixHttp,
    room_id_or_alias: &str,
    via: &[String],
    reason: Option<&str>,
) -> Result<String> {
    let mut path = format!(
        "/_matrix/client/v3/knock/{}",
        encode_path_segment(room_id_or_alias)
    );
    if !via.is_empty() {
        let qs: Vec<String> = via
            .iter()
            .map(|s| format!("server_name={}", encode_path_segment(s)))
            .collect();
        path.push('?');
        path.push_str(&qs.join("&"));
    }
    let body = match reason {
        Some(r) => json!({ "reason": r }),
        None => json!({}),
    };
    let resp: RoomIdResponse = http.post_json(&path, &body).await?;
    Ok(resp.room_id)
}

pub async fn invite_user(
    http: &MatrixHttp,
    room_id: &str,
    user_id: &str,
    reason: Option<&str>,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/invite",
        encode_path_segment(room_id)
    );
    let mut body = json!({ "user_id": user_id });
    if let Some(r) = reason {
        body["reason"] = json!(r);
    }
    let _: Value = http.post_json(&path, &body).await?;
    Ok(())
}

pub async fn leave_room(http: &MatrixHttp, room_id: &str, reason: Option<&str>) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/leave",
        encode_path_segment(room_id)
    );
    let body = match reason {
        Some(r) => json!({ "reason": r }),
        None => json!({}),
    };
    let _: Value = http.post_json(&path, &body).await?;
    Ok(())
}

pub async fn forget_room(http: &MatrixHttp, room_id: &str) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/forget",
        encode_path_segment(room_id)
    );
    let _: Value = http.post_json(&path, &json!({})).await?;
    Ok(())
}

pub async fn kick_user(
    http: &MatrixHttp,
    room_id: &str,
    user_id: &str,
    reason: Option<&str>,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/kick",
        encode_path_segment(room_id)
    );
    let mut body = json!({ "user_id": user_id });
    if let Some(r) = reason {
        body["reason"] = json!(r);
    }
    let _: Value = http.post_json(&path, &body).await?;
    Ok(())
}

pub async fn ban_user(
    http: &MatrixHttp,
    room_id: &str,
    user_id: &str,
    reason: Option<&str>,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/ban",
        encode_path_segment(room_id)
    );
    let mut body = json!({ "user_id": user_id });
    if let Some(r) = reason {
        body["reason"] = json!(r);
    }
    let _: Value = http.post_json(&path, &body).await?;
    Ok(())
}

pub async fn unban_user(http: &MatrixHttp, room_id: &str, user_id: &str) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/unban",
        encode_path_segment(room_id)
    );
    let _: Value = http
        .post_json(&path, &json!({ "user_id": user_id }))
        .await?;
    Ok(())
}

pub async fn report_event(
    http: &MatrixHttp,
    room_id: &str,
    event_id: &str,
    score: i32,
    reason: &str,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/report/{}",
        encode_path_segment(room_id),
        encode_path_segment(event_id)
    );
    let _: Value = http
        .post_json(&path, &json!({ "score": score, "reason": reason }))
        .await?;
    Ok(())
}

pub async fn set_room_state(
    http: &MatrixHttp,
    room_id: &str,
    event_type: &str,
    state_key: &str,
    content: &Value,
) -> Result<String> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/state/{}/{}",
        encode_path_segment(room_id),
        encode_path_segment(event_type),
        encode_path_segment(state_key),
    );
    #[derive(Deserialize)]
    struct EventIdResp {
        event_id: String,
    }
    let resp: EventIdResp = http.put_json(&path, content).await?;
    Ok(resp.event_id)
}

pub async fn upgrade_room(
    http: &MatrixHttp,
    room_id: &str,
    new_version: &str,
) -> Result<String> {
    #[derive(Deserialize)]
    struct UpgradeResp {
        replacement_room: String,
    }
    let path = format!(
        "/_matrix/client/v3/rooms/{}/upgrade",
        encode_path_segment(room_id)
    );
    let resp: UpgradeResp = http
        .post_json(&path, &json!({ "new_version": new_version }))
        .await?;
    Ok(resp.replacement_room)
}

pub async fn get_space_hierarchy(
    http: &MatrixHttp,
    space_id: &str,
    max_depth: Option<u32>,
    limit: Option<u32>,
    from: Option<&str>,
) -> Result<SpaceHierarchyResponse> {
    let mut path = format!(
        "/_matrix/client/v1/rooms/{}/hierarchy",
        encode_path_segment(space_id)
    );
    let mut params = Vec::new();
    if let Some(d) = max_depth {
        params.push(format!("max_depth={d}"));
    }
    if let Some(l) = limit {
        params.push(format!("limit={l}"));
    }
    if let Some(f) = from {
        params.push(format!("from={}", encode_path_segment(f)));
    }
    if !params.is_empty() {
        path.push('?');
        path.push_str(&params.join("&"));
    }
    http.get_json(&path).await
}

pub async fn search_user_directory(
    http: &MatrixHttp,
    search_term: &str,
    limit: u32,
) -> Result<UserDirectoryResponse> {
    http.post_json(
        "/_matrix/client/v3/user_directory/search",
        &json!({ "search_term": search_term, "limit": limit }),
    )
    .await
}

pub async fn get_public_rooms(
    http: &MatrixHttp,
    server: Option<&str>,
    search_term: Option<&str>,
    limit: u32,
    since: Option<&str>,
) -> Result<PublicRoomsResponse> {
    let mut path = "/_matrix/client/v3/publicRooms".to_string();
    if let Some(srv) = server {
        path.push_str(&format!("?server={}", encode_path_segment(srv)));
    }
    let mut body = json!({ "limit": limit });
    if let Some(q) = search_term
        && !q.is_empty()
    {
        body["filter"] = json!({ "generic_search_term": q });
    }
    if let Some(s) = since {
        body["since"] = json!(s);
    }
    http.post_json(&path, &body).await
}

pub async fn resolve_room_alias(http: &MatrixHttp, alias: &str) -> Result<RoomAliasResponse> {
    let path = format!(
        "/_matrix/client/v3/directory/room/{}",
        encode_path_segment(alias)
    );
    http.get_json(&path).await
}

pub async fn get_account_data(
    http: &MatrixHttp,
    user_id: &str,
    event_type: &str,
) -> Result<Value> {
    let path = format!(
        "/_matrix/client/v3/user/{}/account_data/{}",
        encode_path_segment(user_id),
        encode_path_segment(event_type)
    );
    http.get_json(&path).await
}

pub async fn set_account_data(
    http: &MatrixHttp,
    user_id: &str,
    event_type: &str,
    content: &Value,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/user/{}/account_data/{}",
        encode_path_segment(user_id),
        encode_path_segment(event_type)
    );
    let _: Value = http.put_json(&path, content).await?;
    Ok(())
}

pub async fn set_room_account_data(
    http: &MatrixHttp,
    user_id: &str,
    room_id: &str,
    event_type: &str,
    content: &Value,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/user/{}/rooms/{}/account_data/{}",
        encode_path_segment(user_id),
        encode_path_segment(room_id),
        encode_path_segment(event_type)
    );
    let _: Value = http.put_json(&path, content).await?;
    Ok(())
}

pub async fn get_profile(http: &MatrixHttp, user_id: &str) -> Result<UserProfile> {
    let path = format!(
        "/_matrix/client/v3/profile/{}",
        encode_path_segment(user_id)
    );
    http.get_json(&path).await
}

pub async fn set_displayname(
    http: &MatrixHttp,
    user_id: &str,
    displayname: &str,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/profile/{}/displayname",
        encode_path_segment(user_id)
    );
    let _: Value = http
        .put_json(&path, &json!({ "displayname": displayname }))
        .await?;
    Ok(())
}

pub async fn set_avatar_url(http: &MatrixHttp, user_id: &str, avatar_url: &str) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/profile/{}/avatar_url",
        encode_path_segment(user_id)
    );
    let _: Value = http
        .put_json(&path, &json!({ "avatar_url": avatar_url }))
        .await?;
    Ok(())
}

/// Register/update an HTTP pusher (e.g., UnifiedPush for Android).
pub async fn set_pusher(http: &MatrixHttp, pusher: &Value) -> Result<()> {
    let _: Value = http
        .post_json("/_matrix/client/v3/pushers/set", pusher)
        .await?;
    Ok(())
}

#[derive(Debug, Deserialize)]
pub struct RoomStateChunk {
    pub events: Vec<MatrixEvent>,
}

#[derive(Debug, Deserialize)]
struct RoomMembersResponse {
    #[serde(default)]
    pub chunk: Vec<MatrixEvent>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum JoinRule {
    Public,
    Invite,
    Knock,
    Restricted,
    KnockRestricted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JoinAllowRule {
    #[serde(rename = "type")]
    pub rule_type: String,
    pub room_id: String,
}

impl JoinAllowRule {
    pub fn room_membership(room_id: impl Into<String>) -> Self {
        Self {
            rule_type: "m.room_membership".to_string(),
            room_id: room_id.into(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HistoryVisibility {
    WorldReadable,
    Shared,
    Invited,
    Joined,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuestAccess {
    CanJoin,
    Forbidden,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectoryVisibility {
    Public,
    Private,
}

#[derive(Debug, Clone, Deserialize)]
struct DirectoryVisibilityResp {
    pub visibility: DirectoryVisibility,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RoomMessagesResponse {
    #[serde(default)]
    pub start: String,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub chunk: Vec<MatrixEvent>,
    #[serde(default)]
    pub state: Vec<MatrixEvent>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct EventContextResponse {
    #[serde(default)]
    pub start: Option<String>,
    #[serde(default)]
    pub end: Option<String>,
    #[serde(default)]
    pub event: Option<MatrixEvent>,
    #[serde(default)]
    pub events_before: Vec<MatrixEvent>,
    #[serde(default)]
    pub events_after: Vec<MatrixEvent>,
    #[serde(default)]
    pub state: Vec<MatrixEvent>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct TimestampToEventResponse {
    pub event_id: String,
    pub origin_server_ts: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SearchRoomEventsRequest {
    pub search_term: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub keys: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub filter: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_batch: Option<String>,
}

pub async fn get_room_state_event(
    http: &MatrixHttp,
    room_id: &str,
    event_type: &str,
    state_key: &str,
) -> Result<Value> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/state/{}/{}",
        encode_path_segment(room_id),
        encode_path_segment(event_type),
        encode_path_segment(state_key),
    );
    http.get_json(&path).await
}

/// Strict read-modify-write on `m.room.power_levels`: fetches the current state event,
/// applies `mutator`, and PUTs the merged full JSON back (never partial JSON).
pub async fn update_power_levels<F>(
    http: &MatrixHttp,
    room_id: &str,
    mutator: F,
) -> Result<String>
where
    F: FnOnce(&mut Value),
{
    let mut current = get_room_state_event(http, room_id, "m.room.power_levels", "").await?;
    mutator(&mut current);
    set_room_state(http, room_id, "m.room.power_levels", "", &current).await
}

pub async fn set_room_avatar(
    http: &MatrixHttp,
    room_id: &str,
    mxc_url: Option<&str>,
) -> Result<String> {
    let content = match mxc_url {
        Some(url) => json!({ "url": url }),
        None => json!({}),
    };
    set_room_state(http, room_id, "m.room.avatar", "", &content).await
}

pub async fn set_join_rules(
    http: &MatrixHttp,
    room_id: &str,
    join_rule: JoinRule,
    allow: &[JoinAllowRule],
) -> Result<String> {
    let mut content = json!({ "join_rule": join_rule });
    if !allow.is_empty() {
        content["allow"] = json!(allow);
    }
    set_room_state(http, room_id, "m.room.join_rules", "", &content).await
}

pub async fn set_history_visibility(
    http: &MatrixHttp,
    room_id: &str,
    visibility: HistoryVisibility,
) -> Result<String> {
    let content = json!({ "history_visibility": visibility });
    set_room_state(http, room_id, "m.room.history_visibility", "", &content).await
}

pub async fn set_guest_access(
    http: &MatrixHttp,
    room_id: &str,
    guest_access: GuestAccess,
) -> Result<String> {
    let content = json!({ "guest_access": guest_access });
    set_room_state(http, room_id, "m.room.guest_access", "", &content).await
}

pub async fn put_room_alias(
    http: &MatrixHttp,
    room_alias: &str,
    room_id: &str,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/directory/room/{}",
        encode_path_segment(room_alias)
    );
    let _: Value = http
        .put_json(&path, &json!({ "room_id": room_id }))
        .await?;
    Ok(())
}

pub async fn delete_room_alias(http: &MatrixHttp, room_alias: &str) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/directory/room/{}",
        encode_path_segment(room_alias)
    );
    let _: Value = http.delete_json(&path, Option::<&Value>::None).await?;
    Ok(())
}

pub async fn set_canonical_and_alt_aliases(
    http: &MatrixHttp,
    room_id: &str,
    alias: Option<&str>,
    alt_aliases: &[String],
) -> Result<String> {
    let mut content = json!({});
    if let Some(a) = alias {
        content["alias"] = json!(a);
    }
    if !alt_aliases.is_empty() {
        content["alt_aliases"] = json!(alt_aliases);
    }
    set_room_state(http, room_id, "m.room.canonical_alias", "", &content).await
}

pub async fn get_room_directory_visibility(
    http: &MatrixHttp,
    room_id: &str,
) -> Result<DirectoryVisibility> {
    let path = format!(
        "/_matrix/client/v3/directory/list/room/{}",
        encode_path_segment(room_id)
    );
    let resp: DirectoryVisibilityResp = http.get_json(&path).await?;
    Ok(resp.visibility)
}

pub async fn set_room_directory_visibility(
    http: &MatrixHttp,
    room_id: &str,
    visibility: DirectoryVisibility,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/directory/list/room/{}",
        encode_path_segment(room_id)
    );
    let _: Value = http
        .put_json(&path, &json!({ "visibility": visibility }))
        .await?;
    Ok(())
}

pub async fn get_banned_members(http: &MatrixHttp, room_id: &str) -> Result<Vec<MatrixEvent>> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/members?membership=ban",
        encode_path_segment(room_id)
    );
    let resp: RoomMembersResponse = http.get_json(&path).await?;
    Ok(resp.chunk)
}

pub async fn get_knocking_members(http: &MatrixHttp, room_id: &str) -> Result<Vec<MatrixEvent>> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/members?membership=knock",
        encode_path_segment(room_id)
    );
    let resp: RoomMembersResponse = http.get_json(&path).await?;
    Ok(resp.chunk)
}

pub async fn set_server_acl(
    http: &MatrixHttp,
    room_id: &str,
    allow: &[String],
    deny: &[String],
    allow_ip_literals: bool,
) -> Result<String> {
    let content = json!({
        "allow": allow,
        "deny": deny,
        "allow_ip_literals": allow_ip_literals,
    });
    set_room_state(http, room_id, "m.room.server_acl", "", &content).await
}

pub async fn set_pinned_events(
    http: &MatrixHttp,
    room_id: &str,
    pinned: &[String],
) -> Result<String> {
    let content = json!({ "pinned": pinned });
    set_room_state(http, room_id, "m.room.pinned_events", "", &content).await
}

/// Per-room displayname/avatar override via `m.room.member` (read-modify-write preserving membership).
pub async fn set_room_member_profile(
    http: &MatrixHttp,
    room_id: &str,
    user_id: &str,
    displayname: Option<&str>,
    avatar_url: Option<&str>,
) -> Result<String> {
    let mut content = get_room_state_event(http, room_id, "m.room.member", user_id)
        .await
        .unwrap_or_else(|_| json!({ "membership": "join" }));
    if !content.is_object() {
        content = json!({ "membership": "join" });
    }
    if content.get("membership").is_none() {
        content["membership"] = json!("join");
    }
    if let Some(obj) = content.as_object_mut() {
        match displayname {
            Some(name) => {
                obj.insert("displayname".to_string(), json!(name));
            }
            None => {
                obj.remove("displayname");
            }
        }
        match avatar_url {
            Some(url) => {
                obj.insert("avatar_url".to_string(), json!(url));
            }
            None => {
                obj.remove("avatar_url");
            }
        }
    }
    set_room_state(http, room_id, "m.room.member", user_id, &content).await
}

pub async fn peek_room_state(http: &MatrixHttp, room_id: &str) -> Result<Vec<MatrixEvent>> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/state",
        encode_path_segment(room_id)
    );
    http.get_json(&path).await
}

pub async fn peek_room_messages(
    http: &MatrixHttp,
    room_id: &str,
    from: Option<&str>,
    to: Option<&str>,
    dir: &str,
    limit: Option<u32>,
    filter: Option<&str>,
) -> Result<RoomMessagesResponse> {
    let mut path = format!(
        "/_matrix/client/v3/rooms/{}/messages?dir={}",
        encode_path_segment(room_id),
        encode_path_segment(dir),
    );
    if let Some(f) = from {
        path.push_str(&format!("&from={}", encode_path_segment(f)));
    }
    if let Some(t) = to {
        path.push_str(&format!("&to={}", encode_path_segment(t)));
    }
    if let Some(l) = limit {
        path.push_str(&format!("&limit={l}"));
    }
    if let Some(flt) = filter {
        path.push_str(&format!("&filter={}", encode_path_segment(flt)));
    }
    http.get_json(&path).await
}

pub async fn get_room_event(
    http: &MatrixHttp,
    room_id: &str,
    event_id: &str,
) -> Result<MatrixEvent> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/event/{}",
        encode_path_segment(room_id),
        encode_path_segment(event_id),
    );
    http.get_json(&path).await
}

pub async fn get_event_context(
    http: &MatrixHttp,
    room_id: &str,
    event_id: &str,
    limit: Option<u32>,
    filter: Option<&str>,
) -> Result<EventContextResponse> {
    let mut path = format!(
        "/_matrix/client/v3/rooms/{}/context/{}",
        encode_path_segment(room_id),
        encode_path_segment(event_id),
    );
    let mut params = Vec::new();
    if let Some(l) = limit {
        params.push(format!("limit={l}"));
    }
    if let Some(flt) = filter {
        params.push(format!("filter={}", encode_path_segment(flt)));
    }
    if !params.is_empty() {
        path.push('?');
        path.push_str(&params.join("&"));
    }
    http.get_json(&path).await
}

pub async fn timestamp_to_event(
    http: &MatrixHttp,
    room_id: &str,
    ts: u64,
    dir: &str,
) -> Result<TimestampToEventResponse> {
    let path = format!(
        "/_matrix/client/v1/rooms/{}/timestamp_to_event?ts={ts}&dir={}",
        encode_path_segment(room_id),
        encode_path_segment(dir),
    );
    http.get_json(&path).await
}

pub async fn search_room_events(
    http: &MatrixHttp,
    req: &SearchRoomEventsRequest,
) -> Result<Value> {
    let mut path = "/_matrix/client/v3/search".to_string();
    if let Some(ref nb) = req.next_batch {
        path.push_str(&format!("?next_batch={}", encode_path_segment(nb)));
    }
    let mut room_events = json!({
        "search_term": req.search_term,
    });
    if !req.keys.is_empty() {
        room_events["keys"] = json!(req.keys);
    }
    if let Some(ref f) = req.filter {
        room_events["filter"] = f.clone();
    }
    if let Some(ref o) = req.order_by {
        room_events["order_by"] = json!(o);
    }
    let body = json!({
        "search_categories": {
            "room_events": room_events,
        }
    });
    http.post_json(&path, &body).await
}

pub async fn put_room_tag(
    http: &MatrixHttp,
    user_id: &str,
    room_id: &str,
    tag: &str,
    order: Option<f64>,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/user/{}/rooms/{}/tags/{}",
        encode_path_segment(user_id),
        encode_path_segment(room_id),
        encode_path_segment(tag),
    );
    let body = match order {
        Some(o) => json!({ "order": o }),
        None => json!({}),
    };
    let _: Value = http.put_json(&path, &body).await?;
    Ok(())
}

pub async fn delete_room_tag(
    http: &MatrixHttp,
    user_id: &str,
    room_id: &str,
    tag: &str,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/user/{}/rooms/{}/tags/{}",
        encode_path_segment(user_id),
        encode_path_segment(room_id),
        encode_path_segment(tag),
    );
    let _: Value = http.delete_json(&path, Option::<&Value>::None).await?;
    Ok(())
}

pub async fn set_marked_unread(
    http: &MatrixHttp,
    user_id: &str,
    room_id: &str,
    unread: bool,
) -> Result<()> {
    set_room_account_data(
        http,
        user_id,
        room_id,
        "m.marked_unread",
        &json!({ "unread": unread }),
    )
    .await
}
