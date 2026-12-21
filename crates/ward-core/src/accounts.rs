//! Account CRUD, ordering, color assignment, options coercion, and password storage
//! via `SecretStore` (mirrors `ward/core/accounts.py`).

use std::collections::HashMap;
use std::sync::{Arc, RwLock, Weak};

use serde_json::{Map, Value};
use tracing::warn;
use ward_storage::models::Protocol;
use ward_storage::schema::{self, ACCOUNT_SPECS};
use ward_storage::util::{normalize_account_id, valid_account_id};
use ward_storage::{DbHandle, SecretMode, SecretStore};

use crate::Core;
use crate::models::{AccountRuntime, AccountState, CoreEvent};
use crate::util;
use crate::{CoreError, Result};

pub const PALETTE: &[&str] = &[
    "#3584e4", "#2ec27e", "#e66100", "#9141ac", "#e01b24", "#1a5fb4", "#c64600", "#26a269",
    "#865e3c", "#c061cb",
];

pub struct Accounts {
    core: Weak<Core>,
    db: DbHandle,
    secrets: Arc<SecretStore>,
    by_id: RwLock<HashMap<i64, AccountRuntime>>,
    order: RwLock<Vec<i64>>,
}

impl Accounts {
    pub fn new(core: Weak<Core>, db: DbHandle, secrets: Arc<SecretStore>) -> Self {
        Self {
            core,
            db,
            secrets,
            by_id: RwLock::new(HashMap::new()),
            order: RwLock::new(Vec::new()),
        }
    }

    fn emit(&self, event: CoreEvent) {
        if let Some(c) = self.core.upgrade() {
            c.emit(event);
        }
    }

    pub fn list(&self) -> Vec<AccountRuntime> {
        let ord = self.order.read().unwrap();
        let map = self.by_id.read().unwrap();
        ord.iter().filter_map(|id| map.get(id).cloned()).collect()
    }

    pub fn get(&self, account_id: i64) -> Option<AccountRuntime> {
        self.by_id.read().unwrap().get(&account_id).cloned()
    }

    pub fn set_state(
        &self,
        account_id: i64,
        state: AccountState,
        step: &str,
        error: &str,
        error_kind: &str,
    ) {
        if let Some(acc) = self.by_id.write().unwrap().get_mut(&account_id) {
            acc.state = state;
            acc.step = step.to_string();
            acc.error = error.to_string();
            acc.error_kind = error_kind.to_string();
        }
    }

    pub fn find(&self, jid: &str) -> Option<AccountRuntime> {
        let key = if jid.trim().starts_with('@') {
            normalize_account_id(Protocol::Matrix, jid)
        } else {
            util::bare_jid(jid)
        };
        self.by_id
            .read()
            .unwrap()
            .values()
            .find(|a| a.row.jid == key)
            .cloned()
    }

    pub async fn load(&self) -> Result<()> {
        let rows = self.db.run(|db| db.list_accounts()).await?;
        let mut by_id = HashMap::with_capacity(rows.len());
        let mut order = Vec::with_capacity(rows.len());
        for mut r in rows {
            if let Some(obj) = r.options.as_object_mut() {
                if let Some(legacy) = obj.remove("autodownload_files_mb")
                    && !obj.contains_key("autodownload_mb")
                {
                    obj.insert("autodownload_mb".to_string(), legacy);
                }
                if !r.resource.is_empty() && !obj.contains_key("resource") {
                    obj.insert("resource".to_string(), Value::String(r.resource.clone()));
                }
            }
            order.push(r.id);
            by_id.insert(r.id, AccountRuntime::from_row(r));
        }
        *self.by_id.write().unwrap() = by_id;
        *self.order.write().unwrap() = order;
        Ok(())
    }

    pub async fn add(
        &self,
        jid: &str,
        password: Option<&str>,
        store_mode: &str,
        options: Option<Map<String, Value>>,
    ) -> Result<AccountRuntime> {
        let bare = util::bare_jid(jid);
        if !util::valid_bare_jid(&bare) || !bare.contains('@') {
            return Err(CoreError::Other(format!("not a valid address: {bare}")));
        }
        if self.find(&bare).is_some() {
            return Err(CoreError::Other(format!("{bare} is already added")));
        }

        let mut opts = options.unwrap_or_default();
        let resource = opts
            .get("resource")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| util::random_resource("ward"));
        opts.insert("resource".to_string(), Value::String(resource.clone()));
        if store_mode != "keyring" {
            opts.insert(
                "store_password".to_string(),
                Value::String(store_mode.to_string()),
            );
        }

        let count = self.by_id.read().unwrap().len();
        let color = PALETTE[count % PALETTE.len()].to_string();
        let position = count as i64;
        let cleaned = clean_options(&opts);

        let bare_clone = bare.clone();
        let res_clone = resource.clone();
        let color_clone = color.clone();
        let row = self
            .db
            .run(move |db| {
                db.insert_account(&bare_clone, &res_clone, true, &color_clone, "", position, &cleaned)
            })
            .await?;

        let mut acc = AccountRuntime::from_row(row);
        if let Some(pw) = password.filter(|p| !p.is_empty()) {
            let mode = SecretMode::from_str_lossy(&acc.option_str("store_password"));
            if let Err(e) = self.secrets.store(&bare, pw, mode, "password").await {
                warn!("{bare}: password kept for this session only: {e}");
                self.secrets.remember_for_session(&bare, pw, "password");
                if let Some(obj) = acc.row.options.as_object_mut() {
                    obj.insert("_keyring_failed".to_string(), Value::Bool(true));
                }
            }
        }

        {
            self.by_id.write().unwrap().insert(acc.row.id, acc.clone());
            self.order.write().unwrap().push(acc.row.id);
        }
        self.emit(CoreEvent::AccountUpdated(acc.row.clone()));
        Ok(acc)
    }

    pub async fn add_matrix(
        &self,
        mxid: &str,
        homeserver_url: &str,
        device_id: &str,
        access_token: Option<&str>,
        store_mode: &str,
        options: Option<Map<String, Value>>,
    ) -> Result<AccountRuntime> {
        let norm = normalize_account_id(Protocol::Matrix, mxid);
        if !valid_account_id(Protocol::Matrix, &norm) {
            return Err(CoreError::Other(format!("not a valid Matrix ID: {norm}")));
        }
        if self.find(&norm).is_some() {
            return Err(CoreError::Other(format!("{norm} is already added")));
        }

        let mut opts = options.unwrap_or_default();
        if store_mode != "keyring" {
            opts.insert(
                "store_password".to_string(),
                Value::String(store_mode.to_string()),
            );
        }

        let count = self.by_id.read().unwrap().len();
        let color = PALETTE[count % PALETTE.len()].to_string();
        let position = count as i64;
        let cleaned = clean_options(&opts);

        let norm_clone = norm.clone();
        let hs_clone = homeserver_url.trim_end_matches('/').to_string();
        let dev_clone = device_id.to_string();
        let color_clone = color.clone();
        let row = self
            .db
            .run(move |db| {
                db.insert_matrix_account(
                    &norm_clone,
                    &hs_clone,
                    &dev_clone,
                    true,
                    &color_clone,
                    "",
                    position,
                    &cleaned,
                )
            })
            .await?;

        let mut acc = AccountRuntime::from_row(row);
        if let Some(tok) = access_token.filter(|t| !t.is_empty()) {
            let mode = SecretMode::from_str_lossy(&acc.option_str("store_password"));
            if let Err(e) = self
                .secrets
                .store(&norm, tok, mode, "matrix_access_token")
                .await
            {
                warn!("{norm}: access token kept for this session only: {e}");
                self.secrets
                    .remember_for_session(&norm, tok, "matrix_access_token");
                if let Some(obj) = acc.row.options.as_object_mut() {
                    obj.insert("_keyring_failed".to_string(), Value::Bool(true));
                }
            }
        }

        {
            self.by_id.write().unwrap().insert(acc.row.id, acc.clone());
            self.order.write().unwrap().push(acc.row.id);
        }
        self.emit(CoreEvent::AccountUpdated(acc.row.clone()));
        Ok(acc)
    }

    pub async fn remove(&self, account_id: i64) -> Result<bool> {
        self.remove_with_options(account_id, false).await
    }

    pub async fn remove_with_options(
        &self,
        account_id: i64,
        logout_matrix_device: bool,
    ) -> Result<bool> {
        if let Some(core) = self.core.upgrade() {
            if logout_matrix_device
                && let Some(mx) = core.backends.get_matrix(account_id)
                && mx.online()
            {
                let _ = mx.logout_device(false).await;
            }
            if let Some(b) = core.backends.remove(account_id) {
                b.stop(true).await;
            }
            core.sessions.remove(account_id).await;
        }
        let removed_acc = self.get(account_id);
        let existed = self
            .db
            .run(move |db| db.delete_account(account_id))
            .await?;
        if let Some(acc) = removed_acc {
            match acc.row.protocol {
                Protocol::Xmpp => {
                    let _ = self.secrets.clear(&acc.row.jid, "password").await;
                }
                Protocol::Matrix => {
                    let _ = self.secrets.clear(&acc.row.jid, "matrix_access_token").await;
                }
            }
        }
        self.by_id.write().unwrap().remove(&account_id);
        self.order.write().unwrap().retain(|&id| id != account_id);
        self.emit(CoreEvent::AccountRemoved(account_id));
        Ok(existed)
    }

    pub async fn save_options(&self, account_id: i64) -> Result<()> {
        let Some(acc) = self.get(account_id) else {
            return Err(CoreError::AccountNotFound(account_id));
        };
        let cleaned = acc
            .row
            .options
            .as_object()
            .map(clean_options)
            .unwrap_or_else(|| Value::Object(Map::new()));
        let resource = acc.row.resource.clone();
        let enabled = acc.row.enabled;
        let color = acc.row.color.clone();
        let label = acc.row.label.clone();
        self.db
            .run(move |db| db.update_account(account_id, &resource, enabled, &color, &label, &cleaned))
            .await?;
        self.emit(CoreEvent::AccountUpdated(acc.row));
        Ok(())
    }

    pub async fn set_option(&self, account_id: i64, key: &str, value: Value) -> Result<()> {
        let coerced = if !key.starts_with('_') {
            if let Some(spec) = ACCOUNT_SPECS.iter().find(|s| s.key == key) {
                schema::coerce(spec, &value)?
            } else {
                value
            }
        } else {
            value
        };

        let changed = {
            let mut map = self.by_id.write().unwrap();
            let Some(acc) = map.get_mut(&account_id) else {
                return Err(CoreError::AccountNotFound(account_id));
            };
            let prev = acc.row.options.get(key);
            if prev == Some(&coerced) {
                false
            } else {
                if let Some(obj) = acc.row.options.as_object_mut() {
                    obj.insert(key.to_string(), coerced.clone());
                }
                if key == "nickname"
                    && let Some(s) = coerced.as_str()
                {
                    acc.nickname = s.to_string();
                } else if key == "resource"
                    && let Some(s) = coerced.as_str()
                {
                    acc.row.resource = s.to_string();
                } else if key == "_show"
                    && let Some(s) = coerced.as_str()
                {
                    acc.show = s.to_string();
                } else if key == "_status"
                    && let Some(s) = coerced.as_str()
                {
                    acc.status = s.to_string();
                } else if key == "_avatar_path"
                    && let Some(s) = coerced.as_str()
                {
                    acc.avatar = s.to_string();
                }
                true
            }
        };

        if changed {
            self.save_options(account_id).await?;
        }
        Ok(())
    }

    pub async fn set_enabled(&self, account_id: i64, enabled: bool) -> Result<()> {
        {
            let mut map = self.by_id.write().unwrap();
            let Some(acc) = map.get_mut(&account_id) else {
                return Err(CoreError::AccountNotFound(account_id));
            };
            acc.row.enabled = enabled;
            if !enabled {
                acc.state = AccountState::Disabled;
            } else if acc.state == AccountState::Disabled {
                acc.state = AccountState::Offline;
            }
        }
        self.save_options(account_id).await
    }

    pub async fn set_label(&self, account_id: i64, label: &str) -> Result<()> {
        {
            let mut map = self.by_id.write().unwrap();
            let Some(acc) = map.get_mut(&account_id) else {
                return Err(CoreError::AccountNotFound(account_id));
            };
            acc.row.label = label.to_string();
        }
        self.save_options(account_id).await
    }

    pub async fn set_color(&self, account_id: i64, color: &str) -> Result<()> {
        {
            let mut map = self.by_id.write().unwrap();
            let Some(acc) = map.get_mut(&account_id) else {
                return Err(CoreError::AccountNotFound(account_id));
            };
            acc.row.color = color.to_string();
        }
        self.save_options(account_id).await
    }

    pub async fn set_matrix_access_token(&self, account_id: i64, token: &str) -> Result<()> {
        let Some(acc) = self.get(account_id) else {
            return Err(CoreError::AccountNotFound(account_id));
        };
        let mode = SecretMode::from_str_lossy(&acc.option_str("store_password"));
        self.secrets
            .store(&acc.row.jid, token, mode, "matrix_access_token")
            .await?;
        Ok(())
    }

    pub async fn set_password(&self, account_id: i64, password: &str) -> Result<()> {
        let Some(acc) = self.get(account_id) else {
            return Err(CoreError::AccountNotFound(account_id));
        };
        let mode = SecretMode::from_str_lossy(&acc.option_str("store_password"));
        let key = match acc.row.protocol {
            Protocol::Matrix => "matrix_access_token",
            Protocol::Xmpp => "password",
        };
        self.secrets
            .store(&acc.row.jid, password, mode, key)
            .await?;
        Ok(())
    }

    pub async fn reorder(&self, account_id: i64, position: usize) -> Result<()> {
        let ordered = {
            let mut ord = self.order.write().unwrap();
            let Some(idx) = ord.iter().position(|&id| id == account_id) else {
                return Err(CoreError::AccountNotFound(account_id));
            };
            ord.remove(idx);
            let target = position.min(ord.len());
            ord.insert(target, account_id);
            ord.clone()
        };
        let ord_clone = ordered.clone();
        self.db
            .run(move |db| db.update_account_positions(&ord_clone))
            .await?;
        Ok(())
    }

    pub fn update_runtime<F>(&self, account_id: i64, f: F)
    where
        F: FnOnce(&mut AccountRuntime),
    {
        let mut map = self.by_id.write().unwrap();
        if let Some(acc) = map.get_mut(&account_id) {
            f(acc);
        }
    }
}

fn clean_options(opts: &Map<String, Value>) -> Value {
    let mut out = Map::new();
    for (k, v) in opts {
        if k.starts_with('_') {
            out.insert(k.clone(), v.clone());
            continue;
        }
        match schema::account_default(k) {
            Some(def) if &def == v => {}
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}
