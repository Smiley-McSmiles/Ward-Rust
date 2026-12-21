//! MSC2545 custom emoji / sticker packs (`im.ponies.user_emotes`,
//! `im.ponies.room_emotes`, and `im.ponies.emote_rooms`).

use crate::http::MatrixHttp;
use crate::rooms::{get_account_data, get_room_state_event, set_account_data, set_room_state};
use crate::{MatrixError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

pub const EVENT_USER_EMOTES: &str = "im.ponies.user_emotes";
pub const EVENT_ROOM_EMOTES: &str = "im.ponies.room_emotes";
pub const EVENT_EMOTE_ROOMS: &str = "im.ponies.emote_rooms";

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmotePackMeta {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attribution: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmoteImageInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub w: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub h: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mimetype: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmoteImage {
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub info: Option<EmoteImageInfo>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub usage: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmotePackContent {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pack: Option<EmotePackMeta>,
    #[serde(default)]
    pub images: BTreeMap<String, EmoteImage>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EmoteRoomsContent {
    #[serde(default)]
    pub rooms: BTreeMap<String, BTreeMap<String, Value>>,
}

pub fn parse_emote_pack(content: &Value) -> Result<EmotePackContent> {
    serde_json::from_value(content.clone())
        .map_err(|e| MatrixError::Serialization(format!("invalid MSC2545 emote pack: {e}")))
}

pub async fn get_user_emotes(http: &MatrixHttp, user_id: &str) -> Result<EmotePackContent> {
    let val = get_account_data(http, user_id, EVENT_USER_EMOTES).await?;
    parse_emote_pack(&val)
}

pub async fn set_user_emotes(
    http: &MatrixHttp,
    user_id: &str,
    pack: &EmotePackContent,
) -> Result<()> {
    let val =
        serde_json::to_value(pack).map_err(|e| MatrixError::Serialization(e.to_string()))?;
    set_account_data(http, user_id, EVENT_USER_EMOTES, &val).await
}

pub async fn get_room_emotes(
    http: &MatrixHttp,
    room_id: &str,
    state_key: &str,
) -> Result<EmotePackContent> {
    let val = get_room_state_event(http, room_id, EVENT_ROOM_EMOTES, state_key).await?;
    parse_emote_pack(&val)
}

pub async fn set_room_emotes(
    http: &MatrixHttp,
    room_id: &str,
    state_key: &str,
    pack: &EmotePackContent,
) -> Result<String> {
    let val =
        serde_json::to_value(pack).map_err(|e| MatrixError::Serialization(e.to_string()))?;
    set_room_state(http, room_id, EVENT_ROOM_EMOTES, state_key, &val).await
}

pub async fn get_emote_rooms(http: &MatrixHttp, user_id: &str) -> Result<EmoteRoomsContent> {
    let val = get_account_data(http, user_id, EVENT_EMOTE_ROOMS).await?;
    serde_json::from_value(val)
        .map_err(|e| MatrixError::Serialization(format!("invalid MSC2545 emote rooms: {e}")))
}

pub async fn set_emote_rooms(
    http: &MatrixHttp,
    user_id: &str,
    rooms: &EmoteRoomsContent,
) -> Result<()> {
    let val =
        serde_json::to_value(rooms).map_err(|e| MatrixError::Serialization(e.to_string()))?;
    set_account_data(http, user_id, EVENT_EMOTE_ROOMS, &val).await
}
