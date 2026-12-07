//! Headless Ward XMPP core engine.
//!
//! Coordinates accounts, contacts/roster, chats, MUC, messaging, history (MAM),
//! end-to-end encryption (Ward PQ, OMEMO 2 / Legacy OMEMO, OpenPGP XEP-0373),
//! HTTP file upload & AES-GCM encrypted attachments, Jingle calls, and desktop
//! notifications — with zero GTK dependency.

pub mod accounts;
pub mod admin;
pub mod calls;
pub mod chat;
pub mod chats;
pub mod core;
pub mod disco;
pub mod e2e;
pub mod files;
pub mod history;
pub mod http;
pub mod i18n;
pub mod images;
pub mod models;
pub mod muc;
pub mod notify;
pub mod omemo;
pub mod pep;
pub mod pgp;
pub mod portal;
pub mod pq;
pub mod qr;
pub mod register;
pub mod requests;
pub mod roster;
pub mod search;
pub mod session;
pub mod util;

pub use crate::core::Core;
pub use crate::models::{
    AccountRow, AccountRuntime, AccountState, AttachmentRow, CallEndReason, CallInfo, CallState,
    CapsRow, ChatPreview, ChatRow, ChatRuntime, ContactRow, ContactRuntime, CoreError, CoreEvent,
    DeviceItem, EncryptionPolicy, IncomingMessage, MamStateRow, MessageEditRow, MessageRow,
    MessageView, MucOccupant, NewAttachment, NewMessage, Notification, OccupantRow,
    OmemoDeviceRow, PendingOpRow, PgpKeyRow, PqDeviceRow, ReactionRow, ReactionSummary,
    ReceiptRow, RequestRow, ResourcePresence, Result, ScheduledRow, SearchHit, message_status,
};
pub use ward_storage::{SecretMode, SecretStore, Settings, WardPaths};

pub const APP_NAME: &str = "Ward";
pub const APP_ID: &str = "io.github.smiley_mcsmiles.Ward";
pub const NS_MARKDOWN: &str = "urn:xmpp:ward:markdown:0";
pub const NS_PQ: &str = "urn:ward:pq:0";
