//! Matrix push rules (`/_matrix/client/v3/pushrules/`):
//! fetching rulesets, per-room notification overrides (All/Mentions/Mute), and keyword rules.

use crate::http::{MatrixHttp, encode_path_segment};
use crate::{MatrixError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoomNotificationLevel {
    All,
    Mentions,
    Mute,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushRuleKind {
    Override,
    Content,
    Room,
    Sender,
    Underride,
}

impl PushRuleKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Override => "override",
            Self::Content => "content",
            Self::Room => "room",
            Self::Sender => "sender",
            Self::Underride => "underride",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushCondition {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PushRule {
    pub rule_id: String,
    #[serde(default)]
    pub default: bool,
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default)]
    pub conditions: Vec<PushCondition>,
    #[serde(default)]
    pub actions: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PushRuleset {
    #[serde(default, rename = "override")]
    pub override_rules: Vec<PushRule>,
    #[serde(default)]
    pub content: Vec<PushRule>,
    #[serde(default)]
    pub room: Vec<PushRule>,
    #[serde(default)]
    pub sender: Vec<PushRule>,
    #[serde(default)]
    pub underride: Vec<PushRule>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PushRulesResponse {
    #[serde(default)]
    pub global: PushRuleset,
}

pub async fn get_push_rules(http: &MatrixHttp) -> Result<PushRulesResponse> {
    http.get_json("/_matrix/client/v3/pushrules/").await
}

pub async fn set_push_rule(
    http: &MatrixHttp,
    scope: &str,
    kind: PushRuleKind,
    rule_id: &str,
    actions: &[Value],
    conditions: &[PushCondition],
    pattern: Option<&str>,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/pushrules/{}/{}/{}",
        encode_path_segment(scope),
        kind.as_str(),
        encode_path_segment(rule_id),
    );
    let mut body = json!({ "actions": actions });
    if !conditions.is_empty() {
        body["conditions"] = json!(conditions);
    }
    if let Some(p) = pattern {
        body["pattern"] = json!(p);
    }
    let _: Value = http.put_json(&path, &body).await?;
    Ok(())
}

pub async fn delete_push_rule(
    http: &MatrixHttp,
    scope: &str,
    kind: PushRuleKind,
    rule_id: &str,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/pushrules/{}/{}/{}",
        encode_path_segment(scope),
        kind.as_str(),
        encode_path_segment(rule_id),
    );
    let _: Value = http.delete_json(&path, Option::<&Value>::None).await?;
    Ok(())
}

pub async fn set_push_rule_enabled(
    http: &MatrixHttp,
    scope: &str,
    kind: PushRuleKind,
    rule_id: &str,
    enabled: bool,
) -> Result<()> {
    let path = format!(
        "/_matrix/client/v3/pushrules/{}/{}/{}/enabled",
        encode_path_segment(scope),
        kind.as_str(),
        encode_path_segment(rule_id),
    );
    let _: Value = http.put_json(&path, &json!({ "enabled": enabled })).await?;
    Ok(())
}

async fn delete_push_rule_ignore_not_found(
    http: &MatrixHttp,
    scope: &str,
    kind: PushRuleKind,
    rule_id: &str,
) -> Result<()> {
    match delete_push_rule(http, scope, kind, rule_id).await {
        Ok(()) => Ok(()),
        Err(MatrixError::Api { status: 404, .. }) => Ok(()),
        Err(e) => Err(e),
    }
}

/// Set Element-compatible per-room notification level (`All`, `Mentions`, `Mute`).
pub async fn set_room_notification_level(
    http: &MatrixHttp,
    room_id: &str,
    level: RoomNotificationLevel,
) -> Result<()> {
    match level {
        RoomNotificationLevel::All => {
            delete_push_rule_ignore_not_found(http, "global", PushRuleKind::Override, room_id)
                .await?;
            set_push_rule(
                http,
                "global",
                PushRuleKind::Room,
                room_id,
                &[json!("notify")],
                &[],
                None,
            )
            .await
        }
        RoomNotificationLevel::Mentions => {
            delete_push_rule_ignore_not_found(http, "global", PushRuleKind::Override, room_id)
                .await?;
            set_push_rule(
                http,
                "global",
                PushRuleKind::Room,
                room_id,
                &[json!("dont_notify")],
                &[],
                None,
            )
            .await
        }
        RoomNotificationLevel::Mute => {
            delete_push_rule_ignore_not_found(http, "global", PushRuleKind::Room, room_id)
                .await?;
            let cond = PushCondition {
                kind: "event_match".to_string(),
                key: Some("room_id".to_string()),
                pattern: Some(room_id.to_string()),
                is: None,
            };
            set_push_rule(
                http,
                "global",
                PushRuleKind::Override,
                room_id,
                &[json!("dont_notify")],
                &[cond],
                None,
            )
            .await
        }
    }
}

pub async fn set_keyword_push_rule(
    http: &MatrixHttp,
    keyword: &str,
    notify: bool,
    highlight: bool,
) -> Result<()> {
    let mut actions = Vec::new();
    if notify {
        actions.push(json!("notify"));
        if highlight {
            actions.push(json!({ "set_tweak": "highlight" }));
        }
    } else {
        actions.push(json!("dont_notify"));
    }
    set_push_rule(
        http,
        "global",
        PushRuleKind::Content,
        keyword,
        &actions,
        &[],
        Some(keyword),
    )
    .await
}

pub async fn delete_keyword_push_rule(http: &MatrixHttp, keyword: &str) -> Result<()> {
    delete_push_rule(http, "global", PushRuleKind::Content, keyword).await
}
