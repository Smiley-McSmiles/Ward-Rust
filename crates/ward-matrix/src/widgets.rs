//! Matrix room widgets (`m.widget` and `im.vector.modular.widgets`).

use crate::http::MatrixHttp;
use crate::rooms::set_room_state;
use crate::types::MatrixEvent;
use crate::Result;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub const EVENT_WIDGET: &str = "m.widget";
pub const EVENT_LEGACY_WIDGET: &str = "im.vector.modular.widgets";

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WidgetInfo {
    pub id: String,
    #[serde(rename = "type")]
    pub widget_type: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(
        default,
        rename = "creatorUserId",
        skip_serializing_if = "Option::is_none"
    )]
    pub creator_user_id: Option<String>,
    #[serde(
        default,
        rename = "waitForIframeLoad",
        skip_serializing_if = "Option::is_none"
    )]
    pub wait_for_iframe_load: Option<bool>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub data: BTreeMap<String, Value>,
}

pub fn parse_widget_event(event: &MatrixEvent) -> Option<WidgetInfo> {
    if event.event_type != EVENT_WIDGET && event.event_type != EVENT_LEGACY_WIDGET {
        return None;
    }
    let state_key = event.state_key.as_deref()?;
    let url = event.content.get("url")?.as_str()?.to_string();
    let widget_type = event.content.get("type")?.as_str()?.to_string();
    let id = event
        .content
        .get("id")
        .and_then(|v| v.as_str())
        .unwrap_or(state_key)
        .to_string();
    let name = event
        .content
        .get("name")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    let title = event
        .content
        .get("title")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    let creator_user_id = event
        .content
        .get("creatorUserId")
        .and_then(|v| v.as_str())
        .map(ToOwned::to_owned);
    let wait_for_iframe_load = event
        .content
        .get("waitForIframeLoad")
        .and_then(|v| v.as_bool());
    let data = event
        .content
        .get("data")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    Some(WidgetInfo {
        id,
        widget_type,
        url,
        name,
        title,
        creator_user_id,
        wait_for_iframe_load,
        data,
    })
}

pub fn build_widget_content(widget: &WidgetInfo) -> Value {
    let mut content = json!({
        "id": widget.id,
        "type": widget.widget_type,
        "url": widget.url,
    });
    if let Some(ref name) = widget.name {
        content["name"] = json!(name);
    }
    if let Some(ref title) = widget.title {
        content["title"] = json!(title);
    }
    if let Some(ref creator) = widget.creator_user_id {
        content["creatorUserId"] = json!(creator);
    }
    if let Some(wait) = widget.wait_for_iframe_load {
        content["waitForIframeLoad"] = json!(wait);
    }
    if !widget.data.is_empty() {
        content["data"] = json!(widget.data);
    }
    content
}

pub async fn set_room_widget(
    http: &MatrixHttp,
    room_id: &str,
    widget: &WidgetInfo,
    legacy_type: bool,
) -> Result<String> {
    let ev_type = if legacy_type {
        EVENT_LEGACY_WIDGET
    } else {
        EVENT_WIDGET
    };
    let content = build_widget_content(widget);
    set_room_state(http, room_id, ev_type, &widget.id, &content).await
}

pub async fn remove_room_widget(
    http: &MatrixHttp,
    room_id: &str,
    widget_id: &str,
    legacy_type: bool,
) -> Result<String> {
    let ev_type = if legacy_type {
        EVENT_LEGACY_WIDGET
    } else {
        EVENT_WIDGET
    };
    set_room_state(http, room_id, ev_type, widget_id, &json!({})).await
}
