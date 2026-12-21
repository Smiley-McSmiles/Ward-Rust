//! Ward headless daemon, Unix-socket JSON-RPC 2.0 API, MCP stdio server,
//! and AI harness bridge (`opencode`, `agy`/`antigravity`, `claude`, `codex`,
//! `openclaw`, `hermes`, `command`, `webhook`).

pub mod adapters;
pub mod api;
pub mod cards;
pub mod commands;
pub mod config;
pub mod headless;
pub mod mcp;
pub mod menu;
pub mod runner;

use thiserror::Error;

pub use api::{ApiClient, ApiHandler, ApiServer};
pub use cards::Card;
pub use config::{BridgeConfig, HarnessConfig};
pub use runner::BridgeRunner;

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

#[derive(Debug, Error)]
pub enum BridgeError {
    #[error("core error: {0}")]
    Core(#[from] ward_core::CoreError),
    #[error("matrix error: {0}")]
    Matrix(#[from] ward_matrix::MatrixError),
    #[error("storage error: {0}")]
    Storage(#[from] ward_storage::StorageError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("TOML config error: {0}")]
    Toml(#[from] toml::de::Error),
    #[error("RPC error ({code}): {message}")]
    Rpc { code: i32, message: String },
    #[error("cancelled")]
    Cancelled,
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, BridgeError>;
