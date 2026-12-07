//! Message and presence subscription requests (mirrors `ward/core/requests.py`).

use std::sync::{Arc, RwLock, Weak};

use ward_storage::DbHandle;

use crate::Core;
use crate::models::{CoreEvent, RequestRow};
use crate::util;
use crate::Result;

pub struct Requests {
    core: Weak<Core>,
    db: DbHandle,
    items: RwLock<Vec<RequestRow>>,
}

impl Requests {
    pub fn new(core: Weak<Core>, db: DbHandle) -> Self {
        Self {
            core,
            db,
            items: RwLock::new(Vec::new()),
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    fn emit_changed(&self) {
        if let Some(c) = self.core() {
            c.emit(CoreEvent::RequestsChanged);
        }
    }

    pub fn list(&self) -> Vec<RequestRow> {
        self.items.read().unwrap().clone()
    }

    pub fn for_account(&self, account_id: i64) -> Vec<RequestRow> {
        self.items
            .read()
            .unwrap()
            .iter()
            .filter(|r| r.account_id == account_id)
            .cloned()
            .collect()
    }

    pub fn find(&self, account_id: i64, jid: &str) -> Option<RequestRow> {
        let bare = util::bare_jid(jid);
        self.items
            .read()
            .unwrap()
            .iter()
            .find(|r| r.account_id == account_id && r.jid == bare)
            .cloned()
    }

    pub async fn load(&self) -> Result<()> {
        let rows = self.db.run(|db| db.load_requests(None)).await?;
        *self.items.write().unwrap() = rows;
        Ok(())
    }

    async fn save_account(&self, account_id: i64) -> Result<()> {
        let filtered: Vec<RequestRow> = self.for_account(account_id);
        self.db
            .run(move |db| db.save_requests(account_id, &filtered))
            .await?;
        self.emit_changed();
        Ok(())
    }

    pub async fn add_request(
        &self,
        account_id: i64,
        jid: &str,
        text: &str,
        kind: &str,
        chat_id: i64,
        encryption: &str,
    ) -> Result<RequestRow> {
        let bare = util::bare_jid(jid);
        let row = {
            let mut guard = self.items.write().unwrap();
            if let Some(existing) = guard
                .iter_mut()
                .find(|r| r.account_id == account_id && r.jid == bare)
            {
                if kind == "subscription" && existing.kind == "message" {
                    existing.kind = "subscription".to_string();
                }
                if !text.is_empty() {
                    existing.text = text.to_string();
                }
                if chat_id != 0 {
                    existing.chat_id = chat_id;
                }
                if !encryption.is_empty() {
                    existing.encryption = encryption.to_string();
                }
                existing.clone()
            } else {
                let req = RequestRow {
                    account_id,
                    jid: bare,
                    kind: kind.to_string(),
                    text: text.to_string(),
                    timestamp: util::now_ms(),
                    chat_id,
                    encryption: encryption.to_string(),
                };
                guard.insert(0, req.clone());
                req
            }
        };
        self.save_account(account_id).await?;
        Ok(row)
    }

    pub async fn remove(&self, account_id: i64, jid: &str) -> Result<()> {
        let bare = util::bare_jid(jid);
        let removed = {
            let mut guard = self.items.write().unwrap();
            let before = guard.len();
            guard.retain(|r| !(r.account_id == account_id && r.jid == bare));
            guard.len() != before
        };
        if removed {
            self.save_account(account_id).await?;
        }
        Ok(())
    }

    pub async fn drop_account(&self, account_id: i64) -> Result<()> {
        let removed = {
            let mut guard = self.items.write().unwrap();
            let before = guard.len();
            guard.retain(|r| r.account_id != account_id);
            guard.len() != before
        };
        self.db
            .run(move |db| db.delete_requests_for_account(account_id))
            .await?;
        if removed {
            self.emit_changed();
        }
        Ok(())
    }
}
