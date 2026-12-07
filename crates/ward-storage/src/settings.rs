//! App-wide JSON settings store with schema validation and `tokio::sync::broadcast` change notifications
//! (mirrors `ward/settings.py`).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use serde_json::{Map, Value};
use tokio::sync::broadcast;
use tracing::{error, warn};

use crate::schema::{self, SPECS};
use crate::util::{read_json_or_default, write_json_atomic};
use crate::{Result, StorageError};

pub const FORMAT_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettingChange {
    pub key: String,
    pub value: Value,
}

/// Thread-safe application settings store backed by `settings.json` (storing only non-default overrides).
pub struct Settings {
    path: Option<PathBuf>,
    values: RwLock<HashMap<String, Value>>,
    tx: broadcast::Sender<SettingChange>,
}

impl Settings {
    /// Load settings from `path` (creating defaults for missing/invalid keys).
    pub fn load(path: impl Into<PathBuf>) -> Self {
        let path = path.into();
        let raw: Value = read_json_or_default(&path, Value::Object(Map::new()));
        let mut values = HashMap::with_capacity(SPECS.len());

        let raw_obj = raw.as_object();
        for spec in SPECS.iter() {
            if let Some(obj) = raw_obj
                && let Some(raw_val) = obj.get(spec.key)
            {
                match schema::coerce(spec, raw_val) {
                    Ok(coerced) => {
                        values.insert(spec.key.to_string(), coerced);
                        continue;
                    }
                    Err(e) => {
                        warn!(key = spec.key, %e, "ignoring invalid setting");
                    }
                }
            }
            values.insert(spec.key.to_string(), spec.default.clone());
        }

        let (tx, _) = broadcast::channel(128);
        Self {
            path: Some(path),
            values: RwLock::new(values),
            tx,
        }
    }

    /// Create an in-memory settings instance with all defaults (useful for tests).
    pub fn in_memory() -> Self {
        let mut values = HashMap::with_capacity(SPECS.len());
        for spec in SPECS.iter() {
            values.insert(spec.key.to_string(), spec.default.clone());
        }
        let (tx, _) = broadcast::channel(128);
        Self {
            path: None,
            values: RwLock::new(values),
            tx,
        }
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn exists_on_disk(&self) -> bool {
        self.path.as_ref().is_some_and(|p| p.exists())
    }

    pub fn subscribe(&self) -> broadcast::Receiver<SettingChange> {
        self.tx.subscribe()
    }

    pub fn get(&self, key: &str) -> Option<Value> {
        self.values.read().ok()?.get(key).cloned()
    }

    pub fn get_bool(&self, key: &str) -> bool {
        self.get(key)
            .and_then(|v| v.as_bool())
            .unwrap_or_else(|| schema::default(key).and_then(|v| v.as_bool()).unwrap_or(false))
    }

    pub fn get_i64(&self, key: &str) -> i64 {
        self.get(key)
            .and_then(|v| v.as_i64())
            .unwrap_or_else(|| schema::default(key).and_then(|v| v.as_i64()).unwrap_or(0))
    }

    pub fn get_str(&self, key: &str) -> String {
        self.get(key)
            .and_then(|v| v.as_str().map(ToOwned::to_owned))
            .unwrap_or_else(|| {
                schema::default(key)
                    .and_then(|v| v.as_str().map(ToOwned::to_owned))
                    .unwrap_or_default()
            })
    }

    pub fn get_string_list(&self, key: &str) -> Vec<String> {
        self.get(key)
            .and_then(|v| {
                v.as_array().map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str().map(ToOwned::to_owned))
                        .collect()
                })
            })
            .unwrap_or_default()
    }

    pub fn is_default(&self, key: &str) -> bool {
        let Some(def) = schema::default(key) else {
            return false;
        };
        self.get(key).is_some_and(|v| v == def)
    }

    pub fn snapshot(&self) -> HashMap<String, Value> {
        self.values
            .read()
            .map(|g| g.clone())
            .unwrap_or_default()
    }

    /// Validate and store `value` for `key`. Returns `Ok(true)` if changed, `Ok(false)` if unchanged.
    /// Automatically persists non-default overrides to disk and notifies subscribers on change.
    pub fn set(&self, key: &str, value: Value) -> Result<bool> {
        let spec = schema::spec(key)
            .ok_or_else(|| StorageError::NotFound(format!("unknown setting key: {key}")))?;
        let coerced = schema::coerce(spec, &value)?;

        let changed = {
            let mut guard = self
                .values
                .write()
                .map_err(|_| StorageError::Other("settings lock poisoned".into()))?;
            if guard.get(key) == Some(&coerced) {
                return Ok(false);
            }
            guard.insert(key.to_string(), coerced.clone());
            true
        };

        if changed {
            if let Err(e) = self.flush() {
                error!(%e, "could not save settings");
            }
            let _ = self.tx.send(SettingChange {
                key: key.to_string(),
                value: coerced,
            });
        }
        Ok(changed)
    }

    /// Reset either the specified keys, or all user-visible settings (`page.is_some()`), to their defaults.
    pub fn reset(&self, keys: Option<&[&str]>) -> Result<Vec<String>> {
        let targets: Vec<&'static str> = match keys {
            Some(ks) => ks
                .iter()
                .filter_map(|k| schema::spec(k).map(|s| s.key))
                .collect(),
            None => SPECS
                .iter()
                .filter(|s| s.page.is_some())
                .map(|s| s.key)
                .collect(),
        };
        let mut changed = Vec::new();
        for key in targets {
            if let Some(def) = schema::default(key)
                && self.set(key, def)?
            {
                changed.push(key.to_string());
            }
        }
        Ok(changed)
    }

    /// Write non-default settings to disk atomically with `_version`.
    pub fn flush(&self) -> Result<()> {
        let Some(ref path) = self.path else {
            return Ok(());
        };
        let guard = self
            .values
            .read()
            .map_err(|_| StorageError::Other("settings lock poisoned".into()))?;
        let mut data = Map::new();
        data.insert("_version".into(), Value::from(FORMAT_VERSION));

        let mut keys: Vec<&String> = guard.keys().collect();
        keys.sort();
        for k in keys {
            if let Some(v) = guard.get(k)
                && schema::default(k).as_ref() != Some(v)
            {
                data.insert(k.clone(), v.clone());
            }
        }
        write_json_atomic(path, &Value::Object(data), 0o600)
    }
}
