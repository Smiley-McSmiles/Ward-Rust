//! Matrix Sync v3 + MSC4186 Simplified Sliding Sync (`/v4/sync` with automatic
//! fallback to v3), manual `force_sync_now()`, `/rooms/{id}/messages` pagination,
//! `/rooms/{id}/context/{eventId}`, and state/member queries.

use crate::http::{MatrixHttp, encode_path_segment};
use crate::types::{MatrixEvent, ToDeviceEvent};
use crate::{MatrixError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::Notify;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SyncMode {
    SyncV3,
    SlidingSyncV4,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SyncFilter {
    pub lazy_load_members: bool,
    pub timeline_limit: u32,
}

impl Default for SyncFilter {
    fn default() -> Self {
        Self {
            lazy_load_members: true,
            timeline_limit: 50,
        }
    }
}

/// Unified sync delta produced by both Sync v3 and MSC4186 Sliding Sync v4.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SyncUpdate {
    pub mode: Option<SyncMode>,
    pub next_batch: String,
    pub joined_rooms: BTreeMap<String, JoinedRoomUpdate>,
    pub invited_rooms: BTreeMap<String, InvitedRoomUpdate>,
    pub left_rooms: BTreeMap<String, LeftRoomUpdate>,
    pub to_device: Vec<ToDeviceEvent>,
    pub account_data: Vec<MatrixEvent>,
    pub presence: Vec<MatrixEvent>,
    pub device_lists_changed: Vec<String>,
    pub device_lists_left: Vec<String>,
    pub one_time_keys_count: BTreeMap<String, u64>,
    pub unused_fallback_key_types: Option<Vec<String>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JoinedRoomUpdate {
    pub state: Vec<MatrixEvent>,
    pub timeline: RoomTimelineBatch,
    pub ephemeral: Vec<MatrixEvent>,
    pub account_data: Vec<MatrixEvent>,
    pub unread_notifications: Option<UnreadNotifications>,
    pub is_initial: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InvitedRoomUpdate {
    pub invite_state: Vec<MatrixEvent>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LeftRoomUpdate {
    pub state: Vec<MatrixEvent>,
    pub timeline: RoomTimelineBatch,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RoomTimelineBatch {
    pub events: Vec<MatrixEvent>,
    pub limited: bool,
    pub prev_batch: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UnreadNotifications {
    #[serde(default)]
    pub highlight_count: u64,
    #[serde(default)]
    pub notification_count: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct MessagesResponse {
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
    pub start: String,
    pub end: String,
    pub event: MatrixEvent,
    #[serde(default)]
    pub events_before: Vec<MatrixEvent>,
    #[serde(default)]
    pub events_after: Vec<MatrixEvent>,
    #[serde(default)]
    pub state: Vec<MatrixEvent>,
}

/// Sync engine managing Sync v3 and MSC4186 Simplified Sliding Sync v4.
pub struct SyncEngine {
    http: MatrixHttp,
    mode: SyncMode,
    since_v3: Option<String>,
    pos_v4: Option<String>,
    sliding_sync_path: &'static str,
    conn_id: String,
    filter: SyncFilter,
    force_notify: Arc<Notify>,
}

const SLIDING_SYNC_MSC4186_PATH: &str =
    "/_matrix/client/unstable/org.matrix.simplified_msc3575/sync";
const SLIDING_SYNC_V4_PATH: &str = "/_matrix/client/v4/sync";

impl SyncEngine {
    pub fn new(http: MatrixHttp, prefer_sliding_sync: bool, filter: SyncFilter) -> Self {
        Self {
            http,
            mode: if prefer_sliding_sync {
                SyncMode::SlidingSyncV4
            } else {
                SyncMode::SyncV3
            },
            since_v3: None,
            pos_v4: None,
            sliding_sync_path: SLIDING_SYNC_MSC4186_PATH,
            conn_id: "ward-main".to_string(),
            filter,
            force_notify: Arc::new(Notify::new()),
        }
    }

    pub fn with_tokens(mut self, since_v3: Option<String>, pos_v4: Option<String>) -> Self {
        self.since_v3 = since_v3.filter(|s| !s.is_empty());
        self.pos_v4 = pos_v4.filter(|s| !s.is_empty());
        self
    }

    pub fn mode(&self) -> SyncMode {
        self.mode
    }

    pub fn since_token(&self) -> Option<&str> {
        self.since_v3.as_deref()
    }

    pub fn sliding_pos(&self) -> Option<&str> {
        self.pos_v4.as_deref()
    }

    pub fn force_sync_handle(&self) -> Arc<Notify> {
        Arc::clone(&self.force_notify)
    }

    /// Wake any sleeping sync wait loop to trigger an immediate sync tick.
    pub fn force_sync_now(&self) {
        self.force_notify.notify_one();
    }

    /// Perform one sync tick. If in `SlidingSyncV4` mode and the server returns
    /// 404 / `M_UNRECOGNIZED`, automatically falls back to `SyncV3`.
    /// Also recovers cleanly from expired `pos` (`M_UNKNOWN_POS`) or invalid `since`.
    pub async fn sync_once(&mut self, timeout_ms: u64) -> Result<SyncUpdate> {
        if self.mode == SyncMode::SlidingSyncV4 {
            match self.sync_v4_once(timeout_ms).await {
                Ok(update) => return Ok(update),
                Err(MatrixError::Api {
                    status, errcode, ..
                }) if status == 404 || errcode == "M_UNRECOGNIZED" => {
                    tracing::info!("Sliding Sync v4 unsupported; falling back to Sync v3");
                    self.mode = SyncMode::SyncV3;
                }
                Err(MatrixError::Api {
                    ref errcode, ..
                }) if errcode == "M_UNKNOWN_POS" && self.pos_v4.is_some() => {
                    tracing::info!("Sliding Sync v4 pos expired (M_UNKNOWN_POS); resetting pos");
                    self.pos_v4 = None;
                    match self.sync_v4_once(timeout_ms).await {
                        Ok(update) => return Ok(update),
                        Err(MatrixError::Api {
                            status, errcode, ..
                        }) if status == 404 || errcode == "M_UNRECOGNIZED" => {
                            self.mode = SyncMode::SyncV3;
                        }
                        Err(e) => return Err(e),
                    }
                }
                Err(e) => return Err(e),
            }
        }
        match self.sync_v3_once(timeout_ms).await {
            Ok(update) => Ok(update),
            Err(MatrixError::Api {
                status: 400,
                ref errcode,
                ..
            }) if self.since_v3.is_some()
                && (errcode == "M_UNKNOWN" || errcode == "M_INVALID_PARAM") =>
            {
                tracing::info!("Sync v3 since token rejected ({errcode}); retrying initial sync");
                self.since_v3 = None;
                self.sync_v3_once(timeout_ms).await
            }
            Err(e) => Err(e),
        }
    }

    async fn sync_v3_once(&mut self, timeout_ms: u64) -> Result<SyncUpdate> {
        let filter_json = serde_json::to_string(&json!({
            "room": {
                "state": {
                    "lazy_load_members": self.filter.lazy_load_members
                },
                "timeline": {
                    "limit": self.filter.timeline_limit,
                    "lazy_load_members": self.filter.lazy_load_members
                }
            }
        }))
        .map_err(|e| MatrixError::Serialization(e.to_string()))?;

        let enc_filter: String =
            url::form_urlencoded::byte_serialize(filter_json.as_bytes()).collect();
        let mut path = format!("/_matrix/client/v3/sync?timeout={timeout_ms}&filter={enc_filter}");
        if let Some(ref since) = self.since_v3 {
            let enc_since: String =
                url::form_urlencoded::byte_serialize(since.as_bytes()).collect();
            path.push_str(&format!("&since={enc_since}"));
        }

        let raw: Value = self.http.get_json(&path).await?;
        let update = parse_sync_v3_response(&raw)?;
        self.since_v3 = Some(update.next_batch.clone());
        Ok(update)
    }

    async fn sync_v4_once(&mut self, timeout_ms: u64) -> Result<SyncUpdate> {
        let mut req = json!({
            "conn_id": self.conn_id,
            "lists": {
                "all_rooms": {
                    "ranges": [[0, 100]],
                    "required_state": [
                        ["m.room.name", ""],
                        ["m.room.avatar", ""],
                        ["m.room.topic", ""],
                        ["m.room.encryption", ""],
                        ["m.room.tombstone", ""],
                        ["m.room.create", ""],
                        ["m.room.join_rules", ""],
                        ["m.room.canonical_alias", ""],
                        ["m.room.power_levels", ""],
                        ["org.matrix.msc3401.call.member", "*"],
                        ["m.rtc.member", "*"]
                    ],
                    "timeline_limit": self.filter.timeline_limit
                }
            },
            "extensions": {
                "e2ee": { "enabled": true },
                "to_device": { "enabled": true },
                "account_data": { "enabled": true, "lists": ["*"] },
                "receipts": { "enabled": true, "lists": ["*"] },
                "typing": { "enabled": true, "lists": ["*"] }
            }
        });
        if let Some(ref pos) = self.pos_v4 {
            req["pos"] = json!(pos);
        }
        let path = format!("{}?timeout={timeout_ms}", self.sliding_sync_path);
        let raw: Value = match self.http.post_json(&path, &req).await {
            Ok(v) => v,
            Err(MatrixError::Api {
                status, errcode, ..
            }) if (status == 404 || errcode == "M_UNRECOGNIZED")
                && self.sliding_sync_path == SLIDING_SYNC_MSC4186_PATH =>
            {
                let fallback = format!("{SLIDING_SYNC_V4_PATH}?timeout={timeout_ms}");
                let v = self.http.post_json(&fallback, &req).await?;
                self.sliding_sync_path = SLIDING_SYNC_V4_PATH;
                v
            }
            Err(e) => return Err(e),
        };
        let update = parse_sliding_sync_v4_response(&raw)?;
        self.pos_v4 = Some(update.next_batch.clone());
        Ok(update)
    }
}

/// Parse a standard `/_matrix/client/v3/sync` JSON response into `SyncUpdate`.
pub fn parse_sync_v3_response(raw: &Value) -> Result<SyncUpdate> {
    let next_batch = raw["next_batch"]
        .as_str()
        .ok_or_else(|| MatrixError::Serialization("sync v3 missing next_batch".into()))?
        .to_string();

    let mut update = SyncUpdate {
        mode: Some(SyncMode::SyncV3),
        next_batch,
        ..Default::default()
    };

    if let Some(arr) = raw["to_device"]["events"].as_array() {
        for item in arr {
            if let Ok(ev) = serde_json::from_value::<ToDeviceEvent>(item.clone()) {
                update.to_device.push(ev);
            }
        }
    }
    if let Some(arr) = raw["account_data"]["events"].as_array() {
        for item in arr {
            if let Ok(ev) = serde_json::from_value::<MatrixEvent>(item.clone()) {
                update.account_data.push(ev);
            }
        }
    }
    if let Some(arr) = raw["presence"]["events"].as_array() {
        for item in arr {
            if let Ok(ev) = serde_json::from_value::<MatrixEvent>(item.clone()) {
                update.presence.push(ev);
            }
        }
    }
    if let Some(arr) = raw["device_lists"]["changed"].as_array() {
        update.device_lists_changed = arr
            .iter()
            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
            .collect();
    }
    if let Some(arr) = raw["device_lists"]["left"].as_array() {
        update.device_lists_left = arr
            .iter()
            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
            .collect();
    }
    if let Some(obj) = raw["device_one_time_keys_count"].as_object() {
        for (k, v) in obj {
            if let Some(n) = v.as_u64() {
                update.one_time_keys_count.insert(k.clone(), n);
            }
        }
    }
    if let Some(arr) = raw["device_unused_fallback_key_types"].as_array() {
        update.unused_fallback_key_types = Some(
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect(),
        );
    }

    if let Some(joined) = raw["rooms"]["join"].as_object() {
        for (room_id, room_val) in joined {
            let mut jr = JoinedRoomUpdate::default();
            if let Some(arr) = room_val["state"]["events"].as_array() {
                jr.state = arr
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect();
            }
            if let Some(arr) = room_val["timeline"]["events"].as_array() {
                jr.timeline.events = arr
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect();
            }
            jr.timeline.limited = room_val["timeline"]["limited"].as_bool().unwrap_or(false);
            jr.timeline.prev_batch = room_val["timeline"]["prev_batch"]
                .as_str()
                .map(ToOwned::to_owned);
            if let Some(arr) = room_val["ephemeral"]["events"].as_array() {
                jr.ephemeral = arr
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect();
            }
            if let Some(arr) = room_val["account_data"]["events"].as_array() {
                jr.account_data = arr
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect();
            }
            if let Ok(un) =
                serde_json::from_value::<UnreadNotifications>(room_val["unread_notifications"].clone())
            {
                jr.unread_notifications = Some(un);
            }
            update.joined_rooms.insert(room_id.clone(), jr);
        }
    }

    if let Some(invited) = raw["rooms"]["invite"].as_object() {
        for (room_id, room_val) in invited {
            let invite_state = room_val["invite_state"]["events"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| serde_json::from_value(v.clone()).ok())
                        .collect()
                })
                .unwrap_or_default();
            update
                .invited_rooms
                .insert(room_id.clone(), InvitedRoomUpdate { invite_state });
        }
    }

    if let Some(left) = raw["rooms"]["leave"].as_object() {
        for (room_id, room_val) in left {
            let mut lr = LeftRoomUpdate::default();
            if let Some(arr) = room_val["state"]["events"].as_array() {
                lr.state = arr
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect();
            }
            if let Some(arr) = room_val["timeline"]["events"].as_array() {
                lr.timeline.events = arr
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect();
            }
            lr.timeline.prev_batch = room_val["timeline"]["prev_batch"]
                .as_str()
                .map(ToOwned::to_owned);
            update.left_rooms.insert(room_id.clone(), lr);
        }
    }

    Ok(update)
}

/// Parse an MSC4186 Simplified Sliding Sync (`/v4/sync`) response into `SyncUpdate`.
pub fn parse_sliding_sync_v4_response(raw: &Value) -> Result<SyncUpdate> {
    let pos = raw["pos"]
        .as_str()
        .ok_or_else(|| MatrixError::Serialization("sliding sync v4 missing pos".into()))?
        .to_string();

    let mut update = SyncUpdate {
        mode: Some(SyncMode::SlidingSyncV4),
        next_batch: pos,
        ..Default::default()
    };

    let ext = &raw["extensions"];
    if let Some(arr) = ext["to_device"]["events"].as_array() {
        update.to_device = arr
            .iter()
            .filter_map(|v| serde_json::from_value(v.clone()).ok())
            .collect();
    }
    if let Some(arr) = ext["account_data"]["global"].as_array() {
        update.account_data = arr
            .iter()
            .filter_map(|v| serde_json::from_value(v.clone()).ok())
            .collect();
    }
    if let Some(arr) = ext["e2ee"]["device_lists"]["changed"].as_array() {
        update.device_lists_changed = arr
            .iter()
            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
            .collect();
    }
    if let Some(arr) = ext["e2ee"]["device_lists"]["left"].as_array() {
        update.device_lists_left = arr
            .iter()
            .filter_map(|v| v.as_str().map(ToOwned::to_owned))
            .collect();
    }
    if let Some(obj) = ext["e2ee"]["device_one_time_keys_count"].as_object() {
        for (k, v) in obj {
            if let Some(n) = v.as_u64() {
                update.one_time_keys_count.insert(k.clone(), n);
            }
        }
    }
    if let Some(arr) = ext["e2ee"]["device_unused_fallback_key_types"].as_array() {
        update.unused_fallback_key_types = Some(
            arr.iter()
                .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                .collect(),
        );
    }

    if let Some(rooms) = raw["rooms"].as_object() {
        for (room_id, room_val) in rooms {
            if let Some(invite_state) = room_val["invite_state"].as_array() {
                let events = invite_state
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect();
                update
                    .invited_rooms
                    .insert(room_id.clone(), InvitedRoomUpdate { invite_state: events });
                continue;
            }
            let mut jr = JoinedRoomUpdate {
                is_initial: room_val["initial"].as_bool().unwrap_or(false),
                ..Default::default()
            };
            if let Some(arr) = room_val["required_state"].as_array() {
                jr.state = arr
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect();
            }
            if let Some(arr) = room_val["timeline"].as_array() {
                jr.timeline.events = arr
                    .iter()
                    .filter_map(|v| serde_json::from_value(v.clone()).ok())
                    .collect();
            }
            jr.timeline.limited = room_val["limited"].as_bool().unwrap_or(false);
            jr.timeline.prev_batch = room_val["prev_batch"].as_str().map(ToOwned::to_owned);
            jr.unread_notifications = Some(UnreadNotifications {
                highlight_count: room_val["highlight_count"].as_u64().unwrap_or(0),
                notification_count: room_val["notification_count"].as_u64().unwrap_or(0),
            });
            update.joined_rooms.insert(room_id.clone(), jr);
        }
    }

    if let Some(rooms_ad) = ext["account_data"]["rooms"].as_object() {
        for (room_id, arr_val) in rooms_ad {
            if let Some(arr) = arr_val.as_array() {
                let jr = update.joined_rooms.entry(room_id.clone()).or_default();
                for item in arr {
                    if let Ok(parsed) = serde_json::from_value::<MatrixEvent>(item.clone()) {
                        jr.account_data.push(parsed);
                    }
                }
            }
        }
    }
    if let Some(rooms_ephem) = ext["typing"]["rooms"].as_object() {
        for (room_id, ev) in rooms_ephem {
            if let Ok(parsed) = serde_json::from_value::<MatrixEvent>(ev.clone()) {
                update
                    .joined_rooms
                    .entry(room_id.clone())
                    .or_default()
                    .ephemeral
                    .push(parsed);
            }
        }
    }
    if let Some(rooms_rcpt) = ext["receipts"]["rooms"].as_object() {
        for (room_id, ev) in rooms_rcpt {
            if let Ok(parsed) = serde_json::from_value::<MatrixEvent>(ev.clone()) {
                update
                    .joined_rooms
                    .entry(room_id.clone())
                    .or_default()
                    .ephemeral
                    .push(parsed);
            }
        }
    }

    Ok(update)
}

pub async fn get_room_messages(
    http: &MatrixHttp,
    room_id: &str,
    from: &str,
    dir: &str,
    limit: u32,
) -> Result<MessagesResponse> {
    let enc_room = encode_path_segment(room_id);
    let path = if from.is_empty() {
        format!("/_matrix/client/v3/rooms/{enc_room}/messages?dir={dir}&limit={limit}")
    } else {
        let enc_from: String = url::form_urlencoded::byte_serialize(from.as_bytes()).collect();
        format!(
            "/_matrix/client/v3/rooms/{enc_room}/messages?from={enc_from}&dir={dir}&limit={limit}"
        )
    };
    http.get_json(&path).await
}

pub async fn get_event_context(
    http: &MatrixHttp,
    room_id: &str,
    event_id: &str,
    limit: u32,
) -> Result<EventContextResponse> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/context/{}?limit={limit}",
        encode_path_segment(room_id),
        encode_path_segment(event_id)
    );
    http.get_json(&path).await
}

pub async fn get_room_state(http: &MatrixHttp, room_id: &str) -> Result<Vec<MatrixEvent>> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/state",
        encode_path_segment(room_id)
    );
    http.get_json(&path).await
}

#[derive(Debug, Deserialize)]
struct MembersChunk {
    chunk: Vec<MatrixEvent>,
}

pub async fn get_room_members(
    http: &MatrixHttp,
    room_id: &str,
    not_membership: Option<&str>,
) -> Result<Vec<MatrixEvent>> {
    let mut path = format!(
        "/_matrix/client/v3/rooms/{}/members",
        encode_path_segment(room_id)
    );
    if let Some(nm) = not_membership {
        path.push_str(&format!("?not_membership={nm}"));
    }
    let resp: MembersChunk = http.get_json(&path).await?;
    Ok(resp.chunk)
}

pub async fn get_joined_room_members(
    http: &MatrixHttp,
    room_id: &str,
) -> Result<Vec<MatrixEvent>> {
    let path = format!(
        "/_matrix/client/v3/rooms/{}/members?membership=join",
        encode_path_segment(room_id)
    );
    let resp: MembersChunk = http.get_json(&path).await?;
    Ok(resp.chunk)
}
