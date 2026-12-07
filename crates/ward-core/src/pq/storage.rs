//! SQLite storage adapter for Ward PQ identities, sessions, devices, and trust decisions.

use std::collections::{BTreeMap, HashMap};

use serde_json::Value;
use ward_pq::types::{IdentityState, SessionState};
use ward_storage::util::bare_jid;
use ward_storage::{DbHandle, PqDeviceRow};

use crate::models::{CoreError, Result};
use crate::util::timestamp_ms;

/// Per-account persistence wrapper for `pq_store` and `pq_devices` tables.
#[derive(Clone)]
pub struct PqStorage {
    db: DbHandle,
    pub account_id: i64,
}

impl PqStorage {
    pub fn new(db: DbHandle, account_id: i64) -> Self {
        Self { db, account_id }
    }

    pub async fn get_kv(&self, key: &str) -> Result<Option<String>> {
        let aid = self.account_id;
        let k = key.to_string();
        Ok(self.db.run(move |db| db.pq_get(aid, &k)).await?)
    }

    pub async fn put_kv(&self, key: &str, val: &str) -> Result<()> {
        let aid = self.account_id;
        let k = key.to_string();
        let v = val.to_string();
        self.db.run(move |db| db.pq_set(aid, &k, &v)).await?;
        Ok(())
    }

    pub async fn get_json<T: serde::de::DeserializeOwned>(&self, key: &str) -> Result<Option<T>> {
        let Some(raw) = self.get_kv(key).await? else {
            return Ok(None);
        };
        let v = serde_json::from_str(&raw).map_err(|e| CoreError::Other(e.to_string()))?;
        Ok(Some(v))
    }

    pub async fn put_json<T: serde::Serialize>(&self, key: &str, val: &T) -> Result<()> {
        let raw = serde_json::to_string(val).map_err(|e| CoreError::Other(e.to_string()))?;
        self.put_kv(key, &raw).await
    }

    pub async fn load_identity(&self) -> Result<Option<IdentityState>> {
        if let Some(id) = self.get_json("identity").await? {
            return Ok(Some(id));
        }
        self.get_json("identity_state").await
    }

    pub async fn save_identity(&self, state: &IdentityState) -> Result<()> {
        self.put_json("identity", state).await?;
        let aid = self.account_id;
        let _ = self
            .db
            .run(move |db| db.pq_delete(aid, "identity_state"))
            .await;
        Ok(())
    }

    pub async fn load_session(&self, peer_jid: &str, device_id: u32) -> Result<Option<SessionState>> {
        let k = format!("session:{}:{device_id}", bare_jid(peer_jid));
        self.get_json(&k).await
    }

    pub async fn save_session(
        &self,
        peer_jid: &str,
        device_id: u32,
        session: &SessionState,
    ) -> Result<()> {
        let k = format!("session:{}:{device_id}", bare_jid(peer_jid));
        self.put_json(&k, session).await
    }

    pub async fn delete_session(&self, peer_jid: &str, device_id: u32) -> Result<()> {
        let aid = self.account_id;
        let k = format!("session:{}:{device_id}", bare_jid(peer_jid));
        self.db.run(move |db| db.pq_delete(aid, &k)).await?;
        Ok(())
    }

    pub async fn load_sessions_for(&self, targets: &[(String, u32)]) -> Result<BTreeMap<String, SessionState>> {
        let aid = self.account_id;
        let pairs: Vec<(String, i64)> = targets
            .iter()
            .map(|(j, d)| (bare_jid(j), *d as i64))
            .collect();
        let raw_map = self
            .db
            .run(move |db| {
                let refs: Vec<(&str, i64)> = pairs.iter().map(|(j, d)| (j.as_str(), *d)).collect();
                db.pq_load_sessions_for(aid, &refs)
            })
            .await?;
        let mut out = BTreeMap::new();
        for (k, v) in raw_map {
            if let Ok(sess) = serde_json::from_str::<SessionState>(&v) {
                out.insert(k, sess);
            }
        }
        Ok(out)
    }

    pub async fn save_encrypted_state(
        &self,
        sessions: &BTreeMap<String, SessionState>,
        identity: Option<&IdentityState>,
    ) -> Result<()> {
        let mut sess_map = HashMap::with_capacity(sessions.len());
        for (k, s) in sessions {
            let short = k.strip_prefix("session:").unwrap_or(k).to_string();
            let raw = serde_json::to_string(s).map_err(|e| CoreError::Other(e.to_string()))?;
            sess_map.insert(short, raw);
        }
        let id_raw = identity
            .map(serde_json::to_string)
            .transpose()
            .map_err(|e| CoreError::Other(e.to_string()))?;
        let aid = self.account_id;
        self.db
            .run(move |db| db.pq_save_encrypted_state(aid, &sess_map, id_raw.as_deref()))
            .await?;
        Ok(())
    }

    pub async fn clear_sessions(&self) -> Result<usize> {
        let aid = self.account_id;
        Ok(self.db.run(move |db| db.pq_clear_sessions(aid)).await?)
    }

    pub async fn count_sessions(&self) -> Result<usize> {
        let aid = self.account_id;
        let cnt = self.db.run(move |db| db.pq_count_sessions(aid)).await?;
        Ok(cnt.max(0) as usize)
    }

    pub async fn get_device(&self, jid: &str, device_id: u32) -> Result<Option<PqDeviceRow>> {
        let aid = self.account_id;
        let bare = bare_jid(jid);
        Ok(self
            .db
            .run(move |db| db.pq_get_device(aid, &bare, device_id as i64))
            .await?)
    }

    pub async fn list_devices(&self, jid: Option<&str>) -> Result<Vec<PqDeviceRow>> {
        let aid = self.account_id;
        let bare = jid.map(bare_jid);
        Ok(self
            .db
            .run(move |db| db.pq_list_devices(aid, bare.as_deref()))
            .await?)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn upsert_device(
        &self,
        jid: &str,
        device_id: u32,
        label: Option<&str>,
        fingerprint: Option<&str>,
        trust: Option<&str>,
        active: Option<bool>,
        last_message: Option<i64>,
    ) -> Result<()> {
        let aid = self.account_id;
        let bare = bare_jid(jid);
        let lbl = label.map(str::to_string);
        let fp = fingerprint.map(str::to_string);
        let tr_opt = trust.map(str::to_string);
        let now = timestamp_ms();
        let ver_at = if trust == Some("VERIFIED") {
            Some(now)
        } else {
            None
        };
        self.db
            .run(move |db| {
                db.pq_upsert_device(
                    aid,
                    &bare,
                    device_id as i64,
                    lbl.as_deref(),
                    tr_opt.as_deref(),
                    fp.as_deref(),
                    active,
                    Some(now),
                    last_message,
                    ver_at,
                )
            })
            .await?;
        Ok(())
    }

    pub async fn sync_active_devices(
        &self,
        jid: &str,
        active_devices: &BTreeMap<u32, String>,
    ) -> Result<()> {
        let aid = self.account_id;
        let bare = bare_jid(jid);
        let listed: HashMap<i64, String> = active_devices
            .iter()
            .map(|(&did, lbl)| (did as i64, lbl.clone()))
            .collect();
        let now = timestamp_ms();
        self.db
            .run(move |db| db.pq_sync_active_devices(aid, &bare, &listed, now))
            .await?;
        Ok(())
    }

    pub async fn set_trust(&self, jid: &str, device_id: u32, level: &str) -> Result<()> {
        let aid = self.account_id;
        let bare = bare_jid(jid);
        let lvl = level.to_string();
        let ts = (level == "VERIFIED").then_some(timestamp_ms());
        self.db
            .run(move |db| db.pq_set_trust(aid, &bare, device_id as i64, &lvl, ts))
            .await?;
        Ok(())
    }

    pub async fn forget_contact(&self, jid: &str) -> Result<usize> {
        let aid = self.account_id;
        let bare = bare_jid(jid);
        Ok(self
            .db
            .run(move |db| db.pq_forget_contact(aid, &bare))
            .await?)
    }

    pub async fn dump(&self) -> Result<Value> {
        let aid = self.account_id;
        let map = self.db.run(move |db| db.pq_dump(aid)).await?;
        serde_json::to_value(map).map_err(|e| CoreError::Other(e.to_string()))
    }

    pub async fn wipe(&self) -> Result<()> {
        let aid = self.account_id;
        self.db.run(move |db| db.pq_wipe(aid)).await?;
        Ok(())
    }
}
