//! Configuration loader, model aliases, and thinking modes for Ward's harness bridge.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use ward_storage::WardPaths;

pub const DEFAULT_ALIASES: &[(&str, &str)] = &[
    ("hydrogen", "gemini-4-hydrogen-medium"),
    ("neon", "gemini-4-neon-medium"),
    ("carbon", "gemini-4-carbon-medium"),
    ("argon", "gemini-4-argon-medium"),
    ("flash", "gemini-3.8-flash-medium"),
    ("pro", "pro"),
    ("flash_lite", "flash_lite"),
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HarnessConfig {
    pub name: String,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub binary: String,
    #[serde(default)]
    pub model: String,
    #[serde(default = "default_workspace")]
    pub workspace: String,
    #[serde(default = "default_timeout_s")]
    pub timeout_s: f64,
    #[serde(default)]
    pub attach_url: String,
    #[serde(default)]
    pub webhook_url: String,
    #[serde(default)]
    pub command: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
}

fn default_workspace() -> String {
    "~".to_string()
}

fn default_timeout_s() -> f64 {
    600.0
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            name: String::new(),
            kind: String::new(),
            binary: String::new(),
            model: String::new(),
            workspace: default_workspace(),
            timeout_s: default_timeout_s(),
            attach_url: String::new(),
            webhook_url: String::new(),
            command: Vec::new(),
            env: HashMap::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BridgeConfig {
    #[serde(default)]
    pub owners: Vec<String>,
    #[serde(default)]
    pub admin_jid: String,
    #[serde(default = "default_true")]
    pub allow_guests: bool,
    #[serde(default = "default_true")]
    pub auto_accept_owners: bool,
    #[serde(default = "default_room_respond")]
    pub room_respond: String,
    #[serde(default = "default_harness")]
    pub default_harness: String,
    #[serde(default)]
    pub default_model: String,
    #[serde(default = "default_harness")]
    pub guest_harness: String,
    #[serde(default)]
    pub guest_model: String,
    #[serde(default = "default_debounce")]
    pub debounce_ms: u64,
    #[serde(default = "default_session_version")]
    pub session_version: String,
    #[serde(default = "default_true")]
    pub fallback_stdout: bool,
    #[serde(default)]
    pub workdir: String,
    #[serde(default)]
    pub cards_dir: String,
    #[serde(default)]
    pub admin_agent: String,
    #[serde(default)]
    pub guest_agent: String,
    #[serde(default = "default_aliases_map")]
    pub aliases: HashMap<String, String>,
    #[serde(default = "default_harnesses")]
    pub harnesses: HashMap<String, HarnessConfig>,
}

fn default_true() -> bool {
    true
}
fn default_room_respond() -> String {
    "always".to_string()
}
fn default_harness() -> String {
    "opencode".to_string()
}
fn default_debounce() -> u64 {
    1200
}
fn default_session_version() -> String {
    "1".to_string()
}

pub fn default_aliases_map() -> HashMap<String, String> {
    DEFAULT_ALIASES
        .iter()
        .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
        .collect()
}

pub fn default_harnesses() -> HashMap<String, HarnessConfig> {
    let entries = [
        ("opencode", "opencode", "opencode"),
        ("agy", "antigravity", "agy"),
        ("antigravity", "antigravity", "agy"),
        ("claude", "claude", "claude"),
        ("codex", "codex", "codex"),
        ("openclaw", "openclaw", "openclaw"),
        ("hermes", "hermes", "hermes"),
    ];
    entries
        .into_iter()
        .map(|(name, kind, binary)| {
            (
                name.to_string(),
                HarnessConfig {
                    name: name.to_string(),
                    kind: kind.to_string(),
                    binary: binary.to_string(),
                    ..Default::default()
                },
            )
        })
        .collect()
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            owners: Vec::new(),
            admin_jid: String::new(),
            allow_guests: true,
            auto_accept_owners: true,
            room_respond: default_room_respond(),
            default_harness: default_harness(),
            default_model: String::new(),
            guest_harness: default_harness(),
            guest_model: String::new(),
            debounce_ms: default_debounce(),
            session_version: default_session_version(),
            fallback_stdout: true,
            workdir: String::new(),
            cards_dir: String::new(),
            admin_agent: String::new(),
            guest_agent: String::new(),
            aliases: default_aliases_map(),
            harnesses: default_harnesses(),
        }
    }
}

impl BridgeConfig {
    pub fn assigned_admin(&self) -> String {
        if !self.admin_jid.is_empty() {
            self.admin_jid.clone()
        } else {
            self.owners.first().cloned().unwrap_or_default()
        }
    }

    pub fn is_admin(&self, jid: &str) -> bool {
        let bare = normalize_bare_jid(jid);
        !bare.is_empty() && self.owners.iter().any(|o| o == &bare)
    }
}

pub fn normalize_bare_jid(jid: &str) -> String {
    jid.trim()
        .to_ascii_lowercase()
        .split('/')
        .next()
        .unwrap_or("")
        .to_string()
}

pub fn resolve_model_alias(cfg: &BridgeConfig, raw: &str) -> String {
    let val = raw.trim();
    if val.is_empty() {
        return String::new();
    }
    cfg.aliases
        .get(&val.to_ascii_lowercase())
        .cloned()
        .unwrap_or_else(|| val.to_string())
}

pub fn thinking_modes_for(harness_kind: &str, _model: &str) -> Vec<String> {
    let list: &[&str] = match harness_kind {
        "opencode" | "claude" | "codex" | "hermes" => &["none", "low", "medium", "high"],
        "antigravity" | "agy" => &["low", "medium", "high", "xhigh", "max"],
        "openclaw" => &["off", "minimal", "low", "medium", "high", "xhigh"],
        _ => &["none", "low", "medium", "high"],
    };
    list.iter().map(|s| (*s).to_string()).collect()
}

pub fn config_path() -> PathBuf {
    WardPaths::resolve(None).config_dir.join("bridge.toml")
}

pub fn load_config(path: Option<&Path>) -> BridgeConfig {
    let p = path.map(PathBuf::from).unwrap_or_else(config_path);
    if !p.is_file() {
        return BridgeConfig::default();
    }
    match std::fs::read_to_string(&p) {
        Ok(content) => load_config_from_str(&content).unwrap_or_default(),
        Err(_) => BridgeConfig::default(),
    }
}

pub fn load_config_from_str(content: &str) -> std::result::Result<BridgeConfig, toml::de::Error> {
    let raw: toml::Value = toml::from_str(content)?;
    let root = raw.as_table();

    let pol = root
        .and_then(|t| t.get("bridge").or_else(|| t.get("policy")))
        .and_then(|v| v.as_table());
    let rooms = root.and_then(|t| t.get("rooms")).and_then(|v| v.as_table());

    let owners: Vec<String> = pol
        .and_then(|t| t.get("owners"))
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(toml_str)
                .map(|s| normalize_bare_jid(&s))
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default();

    let mut aliases = default_aliases_map();
    if let Some(alias_tbl) = root.and_then(|t| t.get("aliases")).and_then(|v| v.as_table()) {
        for (k, v) in alias_tbl {
            if let Some(val) = toml_str(v) {
                aliases.insert(k.trim().to_ascii_lowercase(), val.trim().to_string());
            }
        }
    }

    let mut harnesses = default_harnesses();
    if let Some(h_tbl) = root.and_then(|t| t.get("harnesses")).and_then(|v| v.as_table()) {
        for (name, val) in h_tbl {
            let Some(cfg) = val.as_table() else {
                continue;
            };
            let base = harnesses.get(name).cloned().unwrap_or_else(|| HarnessConfig {
                name: name.clone(),
                kind: cfg
                    .get("kind")
                    .and_then(toml_str)
                    .unwrap_or_else(|| "command".to_string()),
                ..Default::default()
            });
            let kind = cfg
                .get("kind")
                .and_then(toml_str)
                .unwrap_or_else(|| {
                    if base.kind.is_empty() {
                        name.clone()
                    } else {
                        base.kind.clone()
                    }
                });
            let binary = cfg.get("binary").and_then(toml_str).unwrap_or(base.binary);
            let model = cfg.get("model").and_then(toml_str).unwrap_or(base.model);
            let workspace = cfg
                .get("workspace")
                .and_then(toml_str)
                .unwrap_or(base.workspace);
            let timeout_s = cfg
                .get("timeout_s")
                .and_then(toml_f64)
                .unwrap_or(base.timeout_s);
            let attach_url = cfg
                .get("attach_url")
                .and_then(toml_str)
                .unwrap_or(base.attach_url);
            let webhook_url = cfg
                .get("webhook_url")
                .and_then(toml_str)
                .unwrap_or(base.webhook_url);
            let command = cfg
                .get("command")
                .and_then(|v| v.as_array())
                .map(|arr| arr.iter().filter_map(toml_str).collect())
                .unwrap_or(base.command);
            let env = cfg
                .get("env")
                .and_then(|v| v.as_table())
                .map(|tbl| {
                    tbl.iter()
                        .filter_map(|(k, v)| toml_str(v).map(|s| (k.clone(), s)))
                        .collect()
                })
                .unwrap_or_default();
            harnesses.insert(
                name.clone(),
                HarnessConfig {
                    name: name.clone(),
                    kind,
                    binary,
                    model,
                    workspace,
                    timeout_s,
                    attach_url,
                    webhook_url,
                    command,
                    env,
                },
            );
        }
    }

    let default_harness = pol
        .and_then(|t| t.get("default_harness"))
        .and_then(toml_str)
        .unwrap_or_else(default_harness);
    let default_model = pol
        .and_then(|t| t.get("default_model"))
        .and_then(toml_str)
        .unwrap_or_default();
    let guest_harness = pol
        .and_then(|t| t.get("guest_harness"))
        .and_then(toml_str)
        .unwrap_or_else(|| default_harness.clone());
    let guest_model = pol
        .and_then(|t| t.get("guest_model"))
        .and_then(toml_str)
        .unwrap_or_else(|| default_model.clone());

    let admin_jid = pol
        .and_then(|t| t.get("admin_jid"))
        .and_then(toml_str)
        .map(|s| normalize_bare_jid(&s))
        .unwrap_or_default();
    let allow_guests = pol
        .and_then(|t| t.get("allow_guests"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let auto_accept_owners = pol
        .and_then(|t| t.get("auto_accept_owners"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let room_respond = rooms
        .and_then(|t| t.get("respond"))
        .and_then(toml_str)
        .or_else(|| pol.and_then(|t| t.get("room_respond")).and_then(toml_str))
        .unwrap_or_else(default_room_respond)
        .to_ascii_lowercase();
    let debounce_ms = pol
        .and_then(|t| t.get("debounce_ms"))
        .and_then(|v| v.as_integer())
        .map(|n| n.max(0) as u64)
        .unwrap_or_else(default_debounce);
    let session_version = pol
        .and_then(|t| t.get("session_version"))
        .and_then(toml_str)
        .unwrap_or_else(default_session_version);
    let fallback_stdout = pol
        .and_then(|t| t.get("fallback_stdout"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);
    let workdir = pol
        .and_then(|t| t.get("workdir"))
        .and_then(toml_str)
        .unwrap_or_default();
    let cards_dir = pol
        .and_then(|t| t.get("cards_dir"))
        .and_then(toml_str)
        .unwrap_or_default();
    let admin_agent = pol
        .and_then(|t| t.get("admin_agent"))
        .and_then(toml_str)
        .unwrap_or_default();
    let guest_agent = pol
        .and_then(|t| t.get("guest_agent"))
        .and_then(toml_str)
        .unwrap_or_default();

    Ok(BridgeConfig {
        owners,
        admin_jid,
        allow_guests,
        auto_accept_owners,
        room_respond,
        default_harness,
        default_model,
        guest_harness,
        guest_model,
        debounce_ms,
        session_version,
        fallback_stdout,
        workdir,
        cards_dir,
        admin_agent,
        guest_agent,
        aliases,
        harnesses,
    })
}

fn toml_str(v: &toml::Value) -> Option<String> {
    match v {
        toml::Value::String(s) => Some(s.clone()),
        toml::Value::Integer(n) => Some(n.to_string()),
        toml::Value::Float(f) => Some(f.to_string()),
        toml::Value::Boolean(b) => Some(b.to_string()),
        _ => None,
    }
}

fn toml_f64(v: &toml::Value) -> Option<f64> {
    match v {
        toml::Value::Float(f) => Some(*f),
        toml::Value::Integer(n) => Some(*n as f64),
        toml::Value::String(s) => s.parse().ok(),
        _ => None,
    }
}
