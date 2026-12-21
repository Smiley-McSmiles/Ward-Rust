//! Lean, pure-Rust Matrix Client-Server (v1.1–v1.16 + MSC4186/3861/3401),
//! E2EE (`vodozemac`), VoIP v1 (`m.call.*`), and MatrixRTC/LiveKit SFU crate.
//!
//! All `vodozemac` types are kept private inside `ward-matrix` so major semver
//! dependencies never leak across public crate boundaries.

pub mod admin;
pub mod auth;
pub mod blurhash;
pub mod calls;
pub mod crypto;
pub mod dehydrated;
pub mod discovery;
pub mod emotes;
pub mod html;
pub mod http;
pub mod media;
pub mod messaging;
pub mod push_rules;
pub mod qr_login;
pub mod rooms;
pub mod sync;
pub mod types;
pub mod widgets;

use crate::crypto::{CryptoStore, MatrixCryptoMachine};
use crate::http::MatrixHttp;
use std::sync::Arc;
use thiserror::Error;
use tokio::sync::Mutex;

#[derive(Debug, Error)]
pub enum MatrixError {
    #[error("HTTP error: {0}")]
    Http(String),
    #[error("Matrix API error ({status} {errcode}): {error}")]
    Api {
        status: u16,
        errcode: String,
        error: String,
        retry_after_ms: Option<u64>,
        soft_logout: bool,
    },
    #[error("Authentication error: {0}")]
    Auth(String),
    #[error("Cryptography error: {0}")]
    Crypto(String),
    #[error("Storage error: {0}")]
    Storage(String),
    #[error("Fail-closed encrypted room violation: {0}")]
    EncryptedRoomFailClosed(String),
    #[error("Invalid Matrix identifier or URI: {0}")]
    InvalidIdentifier(String),
    #[error("Serialization error: {0}")]
    Serialization(String),
    #[error("Call signaling error: {0}")]
    Call(String),
    #[error("WebSocket error: {0}")]
    WebSocket(String),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, MatrixError>;

#[derive(Debug, Clone)]
pub struct MatrixConfig {
    pub homeserver_url: String,
    pub user_id: Option<String>,
    pub device_id: Option<String>,
    pub access_token: Option<String>,
    pub refresh_token: Option<String>,
    pub proxy_url: Option<String>,
    pub user_agent: String,
    pub timeout_secs: u64,
    pub prefer_sliding_sync: bool,
}

impl Default for MatrixConfig {
    fn default() -> Self {
        Self {
            homeserver_url: String::new(),
            user_id: None,
            device_id: None,
            access_token: None,
            refresh_token: None,
            proxy_url: None,
            user_agent: format!("Ward/{}", env!("CARGO_PKG_VERSION")),
            timeout_secs: 60,
            prefer_sliding_sync: true,
        }
    }
}

/// High-level Matrix client combining HTTP transport and optional E2EE crypto machine.
pub struct MatrixClient {
    pub config: MatrixConfig,
    pub http: MatrixHttp,
    pub crypto: Option<Arc<Mutex<MatrixCryptoMachine>>>,
}

impl MatrixClient {
    pub fn new(config: MatrixConfig) -> Result<Self> {
        let http = MatrixHttp::new(&config)?;
        Ok(Self {
            config,
            http,
            crypto: None,
        })
    }

    pub fn with_crypto(
        mut self,
        user_id: &str,
        device_id: &str,
        pickle_key: [u8; 32],
        store: Arc<dyn CryptoStore>,
    ) -> Result<Self> {
        let machine = MatrixCryptoMachine::load_or_create(user_id, device_id, pickle_key, store)?;
        self.crypto = Some(Arc::new(Mutex::new(machine)));
        Ok(self)
    }
}
