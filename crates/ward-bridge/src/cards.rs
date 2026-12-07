//! Model cards: TOML/JSON personas and Ollama parameter injection for the bridge.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use ward_storage::util::write_bytes_atomic;

pub const DEFAULT_NAMES: &[&str] = &["default.toml", "default.json"];
pub const PROVIDERS: &[&str] = &["ollama", "openrouter", "venice"];

#[derive(Debug, Clone, Copy)]
enum OptKind {
    Float,
    Int,
}

const OPTIONS: &[(&str, OptKind)] = &[
    ("temperature", OptKind::Float),
    ("top_p", OptKind::Float),
    ("top_k", OptKind::Int),
    ("min_p", OptKind::Float),
    ("typical_p", OptKind::Float),
    ("tfs_z", OptKind::Float),
    ("repeat_last_n", OptKind::Int),
    ("repeat_penalty", OptKind::Float),
    ("presence_penalty", OptKind::Float),
    ("frequency_penalty", OptKind::Float),
    ("mirostat", OptKind::Int),
    ("mirostat_tau", OptKind::Float),
    ("mirostat_eta", OptKind::Float),
    ("num_keep", OptKind::Int),
    ("num_predict", OptKind::Int),
    ("num_batch", OptKind::Int),
    ("seed", OptKind::Int),
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Card {
    pub id: String,
    pub name: String,
    pub model: String,
    pub system: String,
    pub source: String,
    pub think: Option<bool>,
    pub num_ctx: Option<i64>,
    pub options: Map<String, Value>,
}

fn json_text(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        Some(Value::Bool(b)) => b.to_string(),
        _ => String::new(),
    }
}

fn as_i64(value: Option<&Value>) -> Option<i64> {
    let v = value?;
    if v.is_boolean() {
        return None;
    }
    if let Some(i) = v.as_i64() {
        return Some(i);
    }
    if let Some(u) = v.as_u64() {
        return i64::try_from(u).ok();
    }
    if let Some(f) = v.as_f64() {
        return Some(f as i64);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<i64>().ok();
    }
    None
}

fn as_f64(value: Option<&Value>) -> Option<f64> {
    let v = value?;
    if v.is_boolean() {
        return None;
    }
    if let Some(f) = v.as_f64() {
        return Some(f);
    }
    if let Some(s) = v.as_str() {
        return s.trim().parse::<f64>().ok();
    }
    None
}

fn options_from(params: &Map<String, Value>) -> Map<String, Value> {
    let mut options = Map::new();
    for &(key, kind) in OPTIONS {
        let Some(value) = params.get(key) else {
            continue;
        };
        if value.is_null() || value.is_boolean() {
            continue;
        }
        match kind {
            OptKind::Float => {
                if let Some(f) = as_f64(Some(value))
                    && let Some(num) = serde_json::Number::from_f64(f)
                {
                    options.insert(key.to_string(), Value::Number(num));
                }
            }
            OptKind::Int => {
                if let Some(i) = as_i64(Some(value)) {
                    options.insert(key.to_string(), Value::Number(i.into()));
                }
            }
        }
    }
    if !options.contains_key("num_predict")
        && let Some(max_tok) = as_i64(params.get("max_tokens"))
    {
        options.insert("num_predict".to_string(), Value::Number(max_tok.into()));
    }
    if let Some(stop) = params.get("stop") {
        if let Some(s) = stop.as_str() {
            if !s.is_empty() {
                options.insert("stop".to_string(), Value::Array(vec![Value::String(s.to_string())]));
            }
        } else if let Some(arr) = stop.as_array()
            && !arr.is_empty()
            && arr.iter().all(|item| item.is_string())
        {
            options.insert("stop".to_string(), Value::Array(arr.clone()));
        }
    }
    options
}

fn parse_card_value(entry: &Value, source: &str, providers: &[&str]) -> Option<Card> {
    let obj = entry.as_object()?;
    let cid = {
        let s = json_text(obj.get("id").or_else(|| obj.get("slug")).or_else(|| obj.get("name")));
        if s.is_empty() { return None; }
        s
    };
    let name = {
        let s = json_text(obj.get("name"));
        if s.is_empty() { cid.clone() } else { s }
    };
    let mut base = json_text(obj.get("base_model_id").or_else(|| obj.get("baseModelId")));
    if base.is_empty() {
        base = cid.clone();
    }
    if cid.is_empty() || name.is_empty() || base.is_empty() {
        return None;
    }

    let mut known: HashSet<String> = providers
        .iter()
        .map(|p| p.trim().to_ascii_lowercase())
        .collect();
    known.insert("ollama".to_string());

    let needs_prefix = match base.split_once('/') {
        Some((prov, _)) => !known.contains(&prov.trim().to_ascii_lowercase()),
        None => true,
    };
    if needs_prefix {
        base = format!("ollama/{base}");
    }

    let empty_map = Map::new();
    let params = obj
        .get("params")
        .and_then(|v| v.as_object())
        .unwrap_or(&empty_map);
    let think = params.get("think").and_then(|v| v.as_bool());
    let num_ctx = as_i64(params.get("num_ctx"));
    let system = json_text(params.get("system"));
    let options = options_from(params);

    Some(Card {
        id: cid,
        name,
        model: base,
        system,
        source: source.to_string(),
        think,
        num_ctx,
        options,
    })
}

fn read_card_file(path: &Path, providers: &[&str]) -> Option<Card> {
    let content = fs::read_to_string(path).ok()?;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let val: Value = if ext == "json" {
        serde_json::from_str(&content).ok()?
    } else {
        let toml_val: toml::Value = toml::from_str(&content).ok()?;
        serde_json::to_value(toml_val).ok()?
    };
    parse_card_value(&val, &path.to_string_lossy(), providers)
}

/// Read every card (`*.toml` and `*.json`) in one folder, sorted by filename.
pub fn read_cards(folder: &Path, providers: &[&str]) -> Vec<Card> {
    if !folder.is_dir() {
        return Vec::new();
    }
    let Ok(rd) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut names: Vec<String> = rd
        .filter_map(|e| e.ok())
        .filter_map(|e| e.file_name().into_string().ok())
        .filter(|name| name.ends_with(".toml") || name.ends_with(".json"))
        .collect();
    names.sort();

    let mut cards = Vec::new();
    for name in names {
        if let Some(card) = read_card_file(&folder.join(&name), providers) {
            cards.push(card);
        }
    }
    cards
}

/// Cards one tier may select: guests get `guest/`; owners get root, `admin/`, and `guest/`.
pub fn cards_for_role(root: &Path, role: &str, providers: &[&str]) -> Vec<Card> {
    let folders: Vec<PathBuf> = if role == "guest" {
        vec![root.join("guest")]
    } else {
        vec![root.to_path_buf(), root.join("admin"), root.join("guest")]
    };
    let mut cards = Vec::new();
    let mut seen: HashSet<(String, String)> = HashSet::new();
    for folder in folders {
        for card in read_cards(&folder, providers) {
            let key = (card.id.to_lowercase(), card.model.to_lowercase());
            if seen.insert(key) {
                cards.push(card);
            }
        }
    }
    cards
}

/// `<role>/default.{toml,json}`, falling back to root `default.{toml,json}`.
pub fn default_card(root: &Path, role: &str, providers: &[&str]) -> Option<Card> {
    for dir in [root.join(role), root.to_path_buf()] {
        for name in DEFAULT_NAMES {
            let p = dir.join(name);
            if p.is_file()
                && let Some(card) = read_card_file(&p, providers)
            {
                return Some(card);
            }
        }
    }
    None
}

/// Exact id or name first, then case-insensitive substring of either.
pub fn find_card(cards: &[Card], query: &str) -> Option<Card> {
    let wanted = query.trim().to_lowercase();
    if wanted.is_empty() {
        return None;
    }
    for card in cards {
        if wanted == card.id.to_lowercase() || wanted == card.name.to_lowercase() {
            return Some(card.clone());
        }
    }
    for card in cards {
        if card.id.to_lowercase().contains(&wanted) || card.name.to_lowercase().contains(&wanted) {
            return Some(card.clone());
        }
    }
    None
}

fn char_name(card: &Card) -> String {
    let re = Regex::new(r"\s*\([^)]*\)\s*$").expect("valid regex");
    let stripped = re.replace(&card.name, "").trim().to_string();
    if stripped.is_empty() {
        card.name.clone()
    } else {
        stripped
    }
}

/// Persona with Open WebUI `{{char}}` / `{{user}}` placeholders filled in.
pub fn render_system(card: &Card, user: &str) -> String {
    if card.system.is_empty() {
        return String::new();
    }
    let sender = {
        let local = user.split('@').next().unwrap_or("").trim();
        if local.is_empty() { "the user" } else { local }
    };
    let ch = char_name(card);
    card.system
        .replace("{{char}}", &ch)
        .replace("{{user}}", sender)
        .replace("{char}", &ch)
        .replace("{user}", sender)
}

/// `gemma4:26b` for `ollama/gemma4:26b[#variant]`, else `None`.
pub fn ollama_model_id(model: &str) -> Option<String> {
    let (provider, rest) = model.trim().split_once('/')?;
    if !provider.trim().eq_ignore_ascii_case("ollama") {
        return None;
    }
    let id = rest.split('#').next().unwrap_or("").trim();
    if id.is_empty() {
        None
    } else {
        Some(id.to_string())
    }
}

/// Write a card's Ollama settings into an opencode config JSON object.
pub fn apply_params(config: &mut Value, card: &Card) -> bool {
    let Some(model_id) = ollama_model_id(&card.model) else {
        return false;
    };
    if card.think.is_none() && card.num_ctx.is_none() && card.options.is_empty() {
        return false;
    }
    let Some(root) = config.as_object_mut() else {
        return false;
    };
    let providers = ensure_object(root, "providers");
    let ollama = ensure_object(providers, "ollama");
    let models = ensure_object(ollama, "models");
    let entry = ensure_object(models, &model_id);

    if let Some(think) = card.think {
        let caps = ensure_object(entry, "capabilities");
        let reasoning = ensure_object(caps, "reasoning");
        reasoning.insert("supported".to_string(), Value::Bool(think));

        let body = ensure_object(entry, "body");
        if think {
            body.remove("think");
        } else {
            body.insert("think".to_string(), Value::Bool(false));
        }
    }
    if let Some(num_ctx) = card.num_ctx {
        let limit = ensure_object(entry, "limit");
        limit.insert("context".to_string(), Value::Number(num_ctx.into()));
    }
    if !card.options.is_empty() {
        let body = ensure_object(entry, "body");
        let options = ensure_object(body, "options");
        for (k, v) in &card.options {
            options.insert(k.clone(), v.clone());
        }
    }
    true
}

fn ensure_object<'a>(map: &'a mut Map<String, Value>, key: &str) -> &'a mut Map<String, Value> {
    let needs_init = !matches!(map.get(key), Some(Value::Object(_)));
    if needs_init {
        map.insert(key.to_string(), Value::Object(Map::new()));
    }
    map.get_mut(key)
        .and_then(|v| v.as_object_mut())
        .expect("object was just inserted")
}

pub fn opencode_config_path() -> PathBuf {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join(".config")
        });
    base.join("opencode").join("opencode.json")
}

/// Apply a card's Ollama settings to opencode's config file, creating it when missing.
pub fn write_opencode_config(card: &Card, path: Option<&Path>) -> std::result::Result<bool, String> {
    let p = path.map(PathBuf::from).unwrap_or_else(opencode_config_path);
    let mut data: Value = if p.is_file() {
        let raw = fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
        let parsed: Value = serde_json::from_str(&raw)
            .map_err(|e| format!("{} is not plain JSON ({e}); fix it by hand", p.display()))?;
        if !parsed.is_object() {
            return Err(format!("{} does not hold a JSON object", p.display()));
        }
        parsed
    } else {
        Value::Object(Map::new())
    };

    if !apply_params(&mut data, card) {
        return Ok(false);
    }

    let mut formatted = serde_json::to_string_pretty(&data).map_err(|e| e.to_string())?;
    formatted.push('\n');
    write_bytes_atomic(&p, formatted.as_bytes(), 0o600).map_err(|e| e.to_string())?;
    Ok(true)
}
