//! Unified multi-protocol backend abstraction (`AccountBackend::Xmpp | AccountBackend::Matrix`),
//! `SessionRegistry` for concurrent XMPP + Matrix sessions, and `ResyncReport`.

use std::collections::HashMap;
use std::sync::{Arc, RwLock, Weak};

use serde::{Deserialize, Serialize};
use ward_storage::models::Protocol;

use crate::core::Core;
use crate::matrix_session::MatrixSession;
use crate::models::{AccountState, Result};
use crate::session::AccountSession;

/// Unified protocol session handle.
#[derive(Clone)]
pub enum AccountBackend {
    Xmpp(Arc<AccountSession>),
    Matrix(Arc<MatrixSession>),
}

impl AccountBackend {
    pub fn protocol(&self) -> Protocol {
        match self {
            Self::Xmpp(_) => Protocol::Xmpp,
            Self::Matrix(_) => Protocol::Matrix,
        }
    }

    pub fn account_id(&self) -> i64 {
        match self {
            Self::Xmpp(s) => s.account_id,
            Self::Matrix(s) => s.account_id,
        }
    }

    pub fn online(&self) -> bool {
        match self {
            Self::Xmpp(s) => s.online(),
            Self::Matrix(s) => s.online(),
        }
    }

    pub fn state(&self) -> AccountState {
        match self {
            Self::Xmpp(s) => {
                if s.online() {
                    AccountState::Online
                } else {
                    AccountState::Offline
                }
            }
            Self::Matrix(s) => s.state(),
        }
    }

    pub fn as_xmpp(&self) -> Option<&Arc<AccountSession>> {
        match self {
            Self::Xmpp(s) => Some(s),
            Self::Matrix(_) => None,
        }
    }

    pub fn as_matrix(&self) -> Option<&Arc<MatrixSession>> {
        match self {
            Self::Matrix(s) => Some(s),
            Self::Xmpp(_) => None,
        }
    }

    pub async fn start(&self, secret: Option<&str>) -> Result<()> {
        match self {
            Self::Xmpp(s) => s.start(secret).await,
            Self::Matrix(s) => s.start(secret).await,
        }
    }

    pub async fn stop(&self, unavailable: bool) {
        match self {
            Self::Xmpp(s) => s.stop(unavailable).await,
            Self::Matrix(s) => s.stop(unavailable).await,
        }
    }
}

/// Combined summary returned by `Core::resync_history`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResyncReport {
    pub xmpp_messages: usize,
    pub matrix_messages: usize,
    pub restored_keys: usize,
    pub errors: Vec<String>,
}

impl ResyncReport {
    pub fn total_messages(&self) -> usize {
        self.xmpp_messages + self.matrix_messages
    }
}

/// Thread-safe registry of active `AccountBackend` sessions across XMPP and Matrix.
pub struct SessionRegistry {
    core: Weak<Core>,
    backends: RwLock<HashMap<i64, AccountBackend>>,
}

impl SessionRegistry {
    pub fn new(core: Weak<Core>) -> Self {
        Self {
            core,
            backends: RwLock::new(HashMap::new()),
        }
    }

    pub fn get(&self, account_id: i64) -> Option<AccountBackend> {
        self.backends.read().unwrap().get(&account_id).cloned()
    }

    pub fn get_xmpp(&self, account_id: i64) -> Option<Arc<AccountSession>> {
        self.get(account_id).and_then(|b| b.as_xmpp().cloned())
    }

    pub fn get_matrix(&self, account_id: i64) -> Option<Arc<MatrixSession>> {
        self.get(account_id).and_then(|b| b.as_matrix().cloned())
    }

    pub fn insert(&self, account_id: i64, backend: AccountBackend) {
        self.backends.write().unwrap().insert(account_id, backend);
    }

    pub fn matrix_session_for(&self, account_id: i64) -> Arc<MatrixSession> {
        if let Some(existing) = self.get_matrix(account_id) {
            return existing;
        }
        let mut map = self.backends.write().unwrap();
        if let Some(AccountBackend::Matrix(existing)) = map.get(&account_id) {
            return existing.clone();
        }
        let mx = Arc::new(MatrixSession::new(self.core.clone(), account_id));
        map.insert(account_id, AccountBackend::Matrix(mx.clone()));
        mx
    }

    pub fn remove(&self, account_id: i64) -> Option<AccountBackend> {
        self.backends.write().unwrap().remove(&account_id)
    }

    pub fn all(&self) -> Vec<AccountBackend> {
        self.backends.read().unwrap().values().cloned().collect()
    }

    pub fn online_accounts(&self) -> Vec<AccountBackend> {
        self.backends
            .read()
            .unwrap()
            .values()
            .filter(|b| b.online())
            .cloned()
            .collect()
    }

    pub async fn stop_all(&self) {
        let list: Vec<AccountBackend> = self
            .backends
            .write()
            .unwrap()
            .drain()
            .map(|(_, b)| b)
            .collect();
        for b in list {
            b.stop(true).await;
        }
    }

    pub fn retry_all(&self) {
        for b in self.all() {
            if let AccountBackend::Matrix(mx) = b {
                mx.trigger_sync_now();
            }
        }
    }
}
