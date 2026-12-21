//! Matrix server discovery (`.well-known`, `/versions`, `/capabilities`,
//! `/auth_metadata`, `/voip/turnServer`) and `matrix.to` URI parser/builder.

use crate::http::MatrixHttp;
use crate::{MatrixError, Result};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WellKnownClient {
    #[serde(rename = "m.homeserver")]
    pub homeserver: WellKnownServerRef,
    #[serde(rename = "m.identity_server", default)]
    pub identity_server: Option<WellKnownServerRef>,
    #[serde(rename = "org.matrix.msc4143.rtc_foci", default)]
    pub rtc_foci: Vec<RtcFocus>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WellKnownServerRef {
    pub base_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RtcFocus {
    #[serde(rename = "type")]
    pub focus_type: String,
    #[serde(default)]
    pub livekit_service_url: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VersionsResponse {
    pub versions: Vec<String>,
    #[serde(default)]
    pub unstable_features: BTreeMap<String, bool>,
}

impl VersionsResponse {
    pub fn supports_version(&self, v: &str) -> bool {
        self.versions.iter().any(|ver| ver == v)
    }

    pub fn supports_authenticated_media(&self) -> bool {
        self.supports_version("v1.11")
            || self.supports_version("v1.12")
            || self.supports_version("v1.13")
            || self.supports_version("v1.14")
            || self.supports_version("v1.15")
            || self.supports_version("v1.16")
            || self
                .unstable_features
                .get("org.matrix.msc3916.stable")
                .copied()
                .unwrap_or(false)
    }

    pub fn supports_sliding_sync(&self) -> bool {
        self.unstable_features
            .get("org.matrix.simplified_msc3575")
            .copied()
            .unwrap_or(false)
            || self.supports_version("v1.16")
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CapabilitiesResponse {
    #[serde(default)]
    pub capabilities: BTreeMap<String, Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthMetadata {
    pub issuer: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub registration_endpoint: Option<String>,
    #[serde(default)]
    pub revocation_endpoint: Option<String>,
    #[serde(default)]
    pub account_management_uri: Option<String>,
    #[serde(default)]
    pub code_challenge_methods_supported: Vec<String>,
    #[serde(default)]
    pub grant_types_supported: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnServerResponse {
    pub username: String,
    pub password: String,
    pub uris: Vec<String>,
    pub ttl: u64,
}

#[derive(Debug, Clone)]
pub struct ServerDiscovery {
    pub homeserver_url: String,
    pub identity_server_url: Option<String>,
    pub rtc_foci: Vec<RtcFocus>,
}

/// Discover a homeserver from a Matrix server name (e.g., `matrix.org` or `example.org:8448`)
/// via `https://{server}/.well-known/matrix/client`, falling back to `https://{server}`.
pub async fn discover_server(http: &MatrixHttp, server_name: &str) -> Result<ServerDiscovery> {
    let trimmed = server_name
        .trim()
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_end_matches('/');

    let wk_url = format!("https://{trimmed}/.well-known/matrix/client");
    match http.get_json_unauth::<WellKnownClient>(&wk_url).await {
        Ok(wk) if !wk.homeserver.base_url.is_empty() => Ok(ServerDiscovery {
            homeserver_url: wk.homeserver.base_url.trim_end_matches('/').to_string(),
            identity_server_url: wk
                .identity_server
                .map(|i| i.base_url.trim_end_matches('/').to_string()),
            rtc_foci: wk.rtc_foci,
        }),
        _ => Ok(ServerDiscovery {
            homeserver_url: format!("https://{trimmed}"),
            identity_server_url: None,
            rtc_foci: Vec::new(),
        }),
    }
}

pub async fn get_versions(http: &MatrixHttp) -> Result<VersionsResponse> {
    http.get_json("/_matrix/client/versions").await
}

pub async fn get_capabilities(http: &MatrixHttp) -> Result<CapabilitiesResponse> {
    http.get_json("/_matrix/client/v3/capabilities").await
}

/// MSC3861 / CS v1.15 OAuth 2.0 Authorization Server Metadata (with MSC2965 unstable fallback).
pub async fn get_auth_metadata(http: &MatrixHttp) -> Result<AuthMetadata> {
    match http.get_json("/_matrix/client/v1/auth_metadata").await {
        Ok(meta) => Ok(meta),
        Err(MatrixError::Api {
            status, errcode, ..
        }) if status == 404 || errcode == "M_UNRECOGNIZED" => {
            http.get_json("/_matrix/client/unstable/org.matrix.msc2965/auth_metadata")
                .await
        }
        Err(e) => Err(e),
    }
}

pub async fn get_turn_server(http: &MatrixHttp) -> Result<TurnServerResponse> {
    http.get_json("/_matrix/client/v3/voip/turnServer").await
}

/// Parsed `matrix.to` URI target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MatrixTarget {
    User(String),
    RoomAlias(String),
    RoomId(String),
    Event {
        room: String,
        event_id: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MatrixUri {
    pub target: MatrixTarget,
    pub via: Vec<String>,
}

impl MatrixUri {
    /// Parse either a `https://matrix.to/#/...` URL or an RFC-style `matrix:` URI (CS v1.2+ / MSC2312).
    pub fn parse(input: &str) -> Result<Self> {
        let trimmed = input.trim();
        if trimmed.starts_with("matrix:") {
            Self::parse_matrix_scheme(trimmed)
        } else {
            Self::parse_matrix_to(trimmed)
        }
    }

    /// Parse a `matrix:` URI per Matrix CS v1.2+ / MSC2312:
    /// - `matrix:u/alice:example.org`
    /// - `matrix:r/room:example.org`
    /// - `matrix:roomid/abc:example.org?via=example.org`
    /// - `matrix:roomid/abc:example.org/e/eventid?via=example.org`
    /// - `matrix:r/room:example.org/e/eventid`
    pub fn parse_matrix_scheme(input: &str) -> Result<Self> {
        let rest = input
            .trim()
            .strip_prefix("matrix:")
            .ok_or_else(|| MatrixError::InvalidIdentifier(format!("expected matrix: URI: {input}")))?;
        let rest = rest.trim_start_matches('/');
        let (path_part, query_part) = rest.split_once('?').unwrap_or((rest, ""));

        let mut via = Vec::new();
        for (k, v) in url::form_urlencoded::parse(query_part.as_bytes()) {
            if k == "via" && !v.is_empty() {
                via.push(v.into_owned());
            }
        }

        let decode_seg = |seg: &str| -> String {
            url::form_urlencoded::parse(format!("s={seg}").as_bytes())
                .find(|(k, _)| k == "s")
                .map(|(_, v)| v.into_owned())
                .unwrap_or_else(|| seg.to_string())
        };

        let segs: Vec<&str> = path_part.split('/').filter(|s| !s.is_empty()).collect();
        let target = match segs.as_slice() {
            ["u", user] => MatrixTarget::User(format!("@{}", decode_seg(user).trim_start_matches('@'))),
            ["r", alias] => MatrixTarget::RoomAlias(format!("#{}", decode_seg(alias).trim_start_matches('#'))),
            ["roomid", rid] => MatrixTarget::RoomId(format!("!{}", decode_seg(rid).trim_start_matches('!'))),
            ["roomid", rid, "e", ev] => MatrixTarget::Event {
                room: format!("!{}", decode_seg(rid).trim_start_matches('!')),
                event_id: format!("${}", decode_seg(ev).trim_start_matches('$')),
            },
            ["r", alias, "e", ev] => MatrixTarget::Event {
                room: format!("#{}", decode_seg(alias).trim_start_matches('#')),
                event_id: format!("${}", decode_seg(ev).trim_start_matches('$')),
            },
            _ => {
                return Err(MatrixError::InvalidIdentifier(format!(
                    "unrecognized matrix: URI path: {path_part}"
                )));
            }
        };

        Ok(Self { target, via })
    }

    /// Parse `https://matrix.to/#/@user:server`, `#alias:server`, `!room:server/$event?via=...`.
    pub fn parse_matrix_to(input: &str) -> Result<Self> {
        let parsed = url::Url::parse(input)
            .map_err(|e| MatrixError::InvalidIdentifier(format!("invalid URL: {e}")))?;
        let host = parsed.host_str().unwrap_or("");
        if host != "matrix.to" {
            return Err(MatrixError::InvalidIdentifier(format!(
                "expected matrix.to host, got {host}"
            )));
        }
        let frag = parsed.fragment().ok_or_else(|| {
            MatrixError::InvalidIdentifier("missing fragment in matrix.to URI".into())
        })?;
        let frag = frag.trim_start_matches('/');
        let (path_part, query_part) = frag.split_once('?').unwrap_or((frag, ""));

        let mut via = Vec::new();
        for (k, v) in url::form_urlencoded::parse(query_part.as_bytes()) {
            if k == "via" && !v.is_empty() {
                via.push(v.into_owned());
            }
        }

        let decoded_path = url::form_urlencoded::parse(
            format!("p={path_part}").as_bytes(),
        )
        .find(|(k, _)| k == "p")
        .map(|(_, v)| v.into_owned())
        .unwrap_or_else(|| path_part.to_string());

        let target = if let Some((room, ev)) = decoded_path.split_once('/') {
            if !ev.starts_with('$') {
                return Err(MatrixError::InvalidIdentifier(format!(
                    "invalid event ID in matrix.to URI: {ev}"
                )));
            }
            MatrixTarget::Event {
                room: room.to_string(),
                event_id: ev.to_string(),
            }
        } else if decoded_path.starts_with('@') {
            MatrixTarget::User(decoded_path)
        } else if decoded_path.starts_with('#') {
            MatrixTarget::RoomAlias(decoded_path)
        } else if decoded_path.starts_with('!') {
            MatrixTarget::RoomId(decoded_path)
        } else {
            return Err(MatrixError::InvalidIdentifier(format!(
                "unrecognized matrix.to target: {decoded_path}"
            )));
        };

        Ok(Self { target, via })
    }

    pub fn to_matrix_to(&self) -> String {
        let base = match &self.target {
            MatrixTarget::User(u) => format!("https://matrix.to/#/{u}"),
            MatrixTarget::RoomAlias(a) => {
                let enc: String = url::form_urlencoded::byte_serialize(a.as_bytes()).collect();
                format!("https://matrix.to/#/{enc}")
            }
            MatrixTarget::RoomId(r) => format!("https://matrix.to/#/{r}"),
            MatrixTarget::Event { room, event_id } => {
                format!("https://matrix.to/#/{room}/{event_id}")
            }
        };
        if self.via.is_empty() {
            base
        } else {
            let qs: Vec<String> = self
                .via
                .iter()
                .map(|v| {
                    let enc: String =
                        url::form_urlencoded::byte_serialize(v.as_bytes()).collect();
                    format!("via={enc}")
                })
                .collect();
            format!("{base}?{}", qs.join("&"))
        }
    }
}
