//! SQLite storage layer (bundled sqlite3 + FTS5), XDG paths, settings, schema,
//! keyring/file secrets, XEP-0392 colors, and display name helpers for Ward.
//!
//! Uses the exact 4 schema migrations from Python Ward (`0001_init.sql`..`0004_pq.sql`)
//! so existing `ward.db` profiles are 100% binary-compatible.

pub mod colors;
pub mod db;
pub mod models;
pub mod names;
pub mod paths;
pub mod schema;
pub mod search;
pub mod secrets;
pub mod settings;
pub mod util;

use thiserror::Error;

pub use db::{Database, DbHandle, MIGRATIONS, latest_schema_version, load_scheduled, save_scheduled};
pub use models::{
    AccountRow, AttachmentRow, CapsRow, ChatPreview, ChatRow, ContactRow, MamStateRow,
    MatrixAccountDataRow, MatrixCryptoAccountRow, MatrixDeviceRow, MatrixMegolmInboundRow,
    MatrixMegolmOutboundRow, MatrixOlmSessionRow, MatrixPollVoteRow, MatrixReadReceiptRow,
    MatrixRoomRow, MatrixSpaceChildRow, MatrixUtdEventRow, MatrixWidgetRow, MessageEditRow,
    MessageRow, NewAttachment, NewMessage, OccupantRow, OmemoDeviceRow, PendingOpRow, PgpKeyRow,
    PqDeviceRow, Protocol, ReactionRow, ReceiptRow, RequestRow, ScheduledRow, SearchHit,
    status as message_status,
};
pub use paths::{APP_ID, APP_NAME, WardPaths};
pub use schema::{
    ACCENT_COLORS, ACCENTS, ACCOUNT_SPECS, Choice, ChoiceValue, DEFAULT_REACTIONS, MB, PAGES,
    PROXY_CHOICES, PageMeta, SPECS, Spec, SpecType,
};
pub use search::{SearchQuery, fts_expression, parse_search_query};
pub use secrets::{SecretMode, SecretStore};
pub use settings::{SettingChange, Settings};

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("validation error: {0}")]
    Validation(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("keyring unavailable: {0}")]
    KeyringUnavailable(String),
    #[error("crypto error: {0}")]
    Crypto(String),
    #[error("database schema version {current} is newer than supported version {latest}")]
    SchemaTooNew { current: u32, latest: u32 },
    #[error("{0}")]
    Other(String),
}

pub type Result<T> = std::result::Result<T, StorageError>;
