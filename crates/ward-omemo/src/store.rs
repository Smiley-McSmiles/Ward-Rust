//! Key-value persistence trait and in-memory store matching Ward's `omemo_store` layout.
//!
//! Key layout (matching `WardStorage` in `ward/core/omemo/storage.py`):
//! - `/devices/<bare_jid>/list` -> JSON array of known `u32` device IDs
//! - `/devices/<bare_jid>/<device_id>/active` -> JSON bool
//! - `/devices/<bare_jid>/<device_id>/trust` -> JSON string (`"VERIFIED"`, `"TRUSTED"`, `"BLIND"`, `"UNDECIDED"`, `"DISTRUSTED"`)
//! - `/devices/<bare_jid>/<device_id>/identity_key` -> JSON base64 string
//! - `/devices/<bare_jid>/<device_id>/label` -> JSON optional string
//! - `/devices/<bare_jid>/<device_id>/namespaces` -> JSON array of namespace strings
//! - `/omemo2/own/...` -> Own OMEMO 2 identity, device_id, SPK, OPKs, label
//! - `/omemo2/<bare_jid>/device_ids` -> JSON array of `u32` device IDs with sessions
//! - `/omemo2/<bare_jid>/<device_id>/double_ratchet` -> JSON Double Ratchet session (version = 4)
//! - `/omemo2/<bare_jid>/<device_id>/bundle` -> JSON cached peer PreKeyBundle
//! - `/omemo/own/...` -> Own Legacy OMEMO (0.3) identity, device_id, SPK, OPKs
//! - `/omemo/<bare_jid>/device_ids` -> JSON array of `u32` device IDs with sessions
//! - `/omemo/<bare_jid>/<device_id>/double_ratchet` -> JSON Double Ratchet session (version = 3)
//! - `/omemo/<bare_jid>/<device_id>/bundle` -> JSON cached peer PreKeyBundle

use std::collections::BTreeMap;
use std::sync::RwLock;

use crate::{OmemoError, OmemoVersion, Result};

/// Key-value persistence backend implemented by `ward-storage` / `ward-core`.
pub trait OmemoStore: Send + Sync {
    fn get(&self, key: &str) -> Result<Option<String>>;
    fn set(&self, key: &str, value: &str) -> Result<()>;
    fn delete(&self, key: &str) -> Result<()>;

    /// Return all stored key-value pairs for backup export, repair, or inspection.
    fn dump(&self) -> Result<BTreeMap<String, String>> {
        Err(OmemoError::Storage("dump not implemented by this store".into()))
    }

    /// Atomically replace all keys for this account (used on backup restore or purge).
    fn replace_all(&self, _data: &BTreeMap<String, String>) -> Result<()> {
        Err(OmemoError::Storage("replace_all not implemented by this store".into()))
    }

    /// Delete every key in this account's namespace.
    fn wipe(&self) -> Result<()> {
        self.replace_all(&BTreeMap::new())
    }
}

/// Thread-safe in-memory `OmemoStore` implementation (ideal for tests and ephemeral sessions).
#[derive(Debug, Default)]
pub struct MemoryStore {
    inner: RwLock<BTreeMap<String, String>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl OmemoStore for MemoryStore {
    fn get(&self, key: &str) -> Result<Option<String>> {
        let guard = self
            .inner
            .read()
            .map_err(|e| OmemoError::Storage(format!("lock poisoned: {e}")))?;
        Ok(guard.get(key).cloned())
    }

    fn set(&self, key: &str, value: &str) -> Result<()> {
        let mut guard = self
            .inner
            .write()
            .map_err(|e| OmemoError::Storage(format!("lock poisoned: {e}")))?;
        guard.insert(key.to_owned(), value.to_owned());
        Ok(())
    }

    fn delete(&self, key: &str) -> Result<()> {
        let mut guard = self
            .inner
            .write()
            .map_err(|e| OmemoError::Storage(format!("lock poisoned: {e}")))?;
        guard.remove(key);
        Ok(())
    }

    fn dump(&self) -> Result<BTreeMap<String, String>> {
        let guard = self
            .inner
            .read()
            .map_err(|e| OmemoError::Storage(format!("lock poisoned: {e}")))?;
        Ok(guard.clone())
    }

    fn replace_all(&self, data: &BTreeMap<String, String>) -> Result<()> {
        let mut guard = self
            .inner
            .write()
            .map_err(|e| OmemoError::Storage(format!("lock poisoned: {e}")))?;
        *guard = data.clone();
        Ok(())
    }
}

/// Normalize a JID to bare lowercase (`local@domain`).
pub fn bare_jid(jid: &str) -> String {
    jid.split('/').next().unwrap_or(jid).trim().to_ascii_lowercase()
}

pub fn version_prefix(version: OmemoVersion) -> &'static str {
    match version {
        OmemoVersion::Omemo2 => "/omemo2",
        OmemoVersion::Legacy => "/omemo",
    }
}

pub fn key_device_list(bare: &str) -> String {
    format!("/devices/{bare}/list")
}

pub fn key_device_field(bare: &str, device_id: u32, field: &str) -> String {
    format!("/devices/{bare}/{device_id}/{field}")
}

pub fn key_own(version: OmemoVersion, field: &str) -> String {
    format!("{}/own/{field}", version_prefix(version))
}

pub fn key_session_device_ids(version: OmemoVersion, bare: &str) -> String {
    format!("{}/{bare}/device_ids", version_prefix(version))
}

pub fn key_double_ratchet(version: OmemoVersion, bare: &str, device_id: u32) -> String {
    format!("{}/{bare}/{device_id}/double_ratchet", version_prefix(version))
}

pub fn key_peer_bundle(version: OmemoVersion, bare: &str, device_id: u32) -> String {
    format!("{}/{bare}/{device_id}/bundle", version_prefix(version))
}

/// Repair `/devices/<jid>/list` and `/<ns>/<jid>/device_ids` so every listed ID has its backing row,
/// and normalize `/devices/<jid>/<id>/active` (dict `{namespace: bool}`), `/label` (default `null`),
/// and `/identity_key` (URL-safe base64) for full compatibility with Python Ward (`python-omemo`).
pub fn repair_device_lists<S: OmemoStore>(store: &S) -> Result<bool> {
    use base64::{
        Engine as _,
        engine::general_purpose::{STANDARD as B64_STD, URL_SAFE as B64_URL},
    };

    let mut dump = store.dump()?;
    let mut changed = false;
    let keys: Vec<String> = dump.keys().cloned().collect();
    for k in keys {
        if k.starts_with("/devices/") && k.ends_with("/active") {
            if let Some(raw) = dump.get(&k).cloned()
                && let Ok(active_bool) = serde_json::from_str::<bool>(&raw)
            {
                let prefix = &k[..k.len() - "/active".len()];
                let ns_list: Vec<String> = dump
                    .get(&format!("{prefix}/namespaces"))
                    .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                    .unwrap_or_default();
                let mut map: BTreeMap<String, bool> = BTreeMap::new();
                for ns in ns_list {
                    map.insert(ns, active_bool);
                }
                dump.insert(
                    k.clone(),
                    serde_json::to_string(&map).map_err(|e| OmemoError::Storage(e.to_string()))?,
                );
                changed = true;
            }
            let prefix = &k[..k.len() - "/active".len()];
            let label_key = format!("{prefix}/label");
            if !dump.contains_key(&label_key) {
                dump.insert(label_key, "null".to_string());
                changed = true;
            }
            continue;
        }
        if k.starts_with("/devices/") && k.ends_with("/identity_key") {
            if let Some(raw) = dump.get(&k).cloned()
                && let Ok(b64) = serde_json::from_str::<String>(&raw)
                && (b64.contains('+') || b64.contains('/'))
                && let Ok(bytes) = B64_STD.decode(&b64)
            {
                let url_b64 = B64_URL.encode(bytes);
                dump.insert(
                    k.clone(),
                    serde_json::to_string(&url_b64)
                        .map_err(|e| OmemoError::Storage(e.to_string()))?,
                );
                changed = true;
            }
            continue;
        }
        if !(k.starts_with("/devices/") && k.ends_with("/list")) && !k.ends_with("/device_ids") {
            continue;
        }
        let Some(raw) = dump.get(&k) else { continue };
        let Ok(ids) = serde_json::from_str::<Vec<u32>>(raw) else {
            continue;
        };
        let cleaned: Vec<u32> = if k.starts_with("/devices/") && k.ends_with("/list") {
            let prefix = &k[..k.len() - "/list".len()];
            ids.iter()
                .copied()
                .filter(|did| dump.contains_key(&format!("{prefix}/{did}/active")))
                .collect()
        } else {
            let prefix = &k[..k.len() - "/device_ids".len()];
            ids.iter()
                .copied()
                .filter(|did| dump.contains_key(&format!("{prefix}/{did}/double_ratchet")))
                .collect()
        };
        if cleaned.len() != ids.len() {
            dump.insert(
                k,
                serde_json::to_string(&cleaned).map_err(|e| OmemoError::Storage(e.to_string()))?,
            );
            changed = true;
        }
    }
    if changed {
        store.replace_all(&dump)?;
    }
    Ok(changed)
}
