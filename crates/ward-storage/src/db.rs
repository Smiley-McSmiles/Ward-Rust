//! SQLite database layer (`rusqlite` bundled + WAL + FTS5) with schema migrations 1..7
//! and typed repositories matching `ward/core/storage/db.py` and the core services.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};
use serde_json::Value;
use tracing::info;

use crate::models::{
    AccountRow, AttachmentRow, CapsRow, ChatPreview, ChatRow, ContactRow, MamStateRow,
    MatrixAccountDataRow, MatrixCryptoAccountRow, MatrixDeviceRow, MatrixMegolmInboundRow,
    MatrixMegolmOutboundRow, MatrixOlmSessionRow, MatrixPollVoteRow, MatrixReadReceiptRow,
    MatrixRoomRow, MatrixSpaceChildRow, MatrixUtdEventRow, MatrixWidgetRow, MessageEditRow,
    MessageRow, NewAttachment, NewMessage, OccupantRow, OmemoDeviceRow, PendingOpRow, PgpKeyRow,
    PqDeviceRow, Protocol, ReactionRow, ReceiptRow, RequestRow, ScheduledRow, SearchHit, status,
};
use crate::search::{SearchQuery, build_search_sql, parse_search_query};
use crate::util::{
    bare_jid, normalize_account_id, now_ms, read_json_or_default, set_permissions,
    write_json_atomic,
};
use crate::{Result, StorageError};

pub const MIGRATIONS: &[(u32, &str)] = &[
    (1, include_str!("../migrations/0001_init.sql")),
    (2, include_str!("../migrations/0002_remove_empty_omemo_errors.sql")),
    (3, include_str!("../migrations/0003_indexes.sql")),
    (4, include_str!("../migrations/0004_pq.sql")),
    (5, include_str!("../migrations/0005_matrix.sql")),
    (6, include_str!("../migrations/0006_matrix_reactions.sql")),
    (7, include_str!("../migrations/0007_matrix_parity.sql")),
];

pub type RetentionResult = (usize, Vec<String>, Vec<(i64, i64)>);

pub fn latest_schema_version() -> u32 {
    MIGRATIONS.last().map(|&(v, _)| v).unwrap_or(0)
}

/// Handle to the SQLite database with WAL mode, foreign keys, and schema migrations 1..7.
pub struct Database {
    conn: Connection,
    path: Option<PathBuf>,
    pub migrated_from: Option<u32>,
}

/// Thread-safe, cheaply cloneable handle around `Database` for async services (`ward-core`, `ward-bridge`).
#[derive(Clone)]
pub struct DbHandle {
    inner: Arc<Mutex<Database>>,
}

impl DbHandle {
    pub fn new(db: Database) -> Self {
        Self {
            inner: Arc::new(Mutex::new(db)),
        }
    }

    pub fn open(path: &Path) -> Result<Self> {
        Ok(Self::new(Database::open(path)?))
    }

    pub fn open_in_memory() -> Result<Self> {
        Ok(Self::new(Database::open_in_memory()?))
    }

    pub fn with_db<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Database) -> Result<T>,
    {
        let guard = self
            .inner
            .lock()
            .map_err(|_| StorageError::Other("database mutex poisoned".into()))?;
        f(&guard)
    }

    pub fn with_db_mut<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&mut Database) -> Result<T>,
    {
        let mut guard = self
            .inner
            .lock()
            .map_err(|_| StorageError::Other("database mutex poisoned".into()))?;
        f(&mut guard)
    }

    pub async fn run<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Database) -> Result<T> + Send + 'static,
        T: Send + 'static,
    {
        let handle = self.clone();
        tokio::task::spawn_blocking(move || handle.with_db(f))
            .await
            .map_err(|e| StorageError::Other(format!("db task join error: {e}")))?
    }
}

impl Database {
    /// Open (or create) a SQLite database at `path`, configuring WAL pragmas and applying migrations.
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            crate::util::ensure_private_dir(parent, 0o700)?;
        }
        let conn = Connection::open(path)?;
        let _ = set_permissions(path, 0o600);
        let mut db = Self {
            conn,
            path: Some(path.to_path_buf()),
            migrated_from: None,
        };
        db.init_pragmas(true)?;
        db.migrate()?;
        Ok(db)
    }

    /// Open an in-memory SQLite database with full schema migrations applied.
    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let mut db = Self {
            conn,
            path: None,
            migrated_from: None,
        };
        db.init_pragmas(false)?;
        db.migrate()?;
        Ok(db)
    }

    fn init_pragmas(&self, file_backed: bool) -> Result<()> {
        if file_backed {
            self.conn.execute_batch(
                "PRAGMA journal_mode = WAL;
                 PRAGMA cache_size = -8192;",
            )?;
        }
        self.conn.execute_batch(
            "PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;
             PRAGMA temp_store = MEMORY;",
        )?;
        Ok(())
    }

    fn migrate(&mut self) -> Result<()> {
        self.conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS schema_version (
                version INTEGER NOT NULL,
                applied_at INTEGER NOT NULL
             );",
        )?;

        let sv_version: u32 = self.conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |row| row.get(0),
        )?;
        let pragma_version: u32 = self
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        let current = sv_version.max(pragma_version);

        let latest = latest_schema_version();
        if current > latest {
            return Err(StorageError::SchemaTooNew { current, latest });
        }

        let todo: Vec<(u32, &str)> = MIGRATIONS
            .iter()
            .copied()
            .filter(|&(v, _)| v > current)
            .collect();

        if todo.is_empty() {
            self.cleanup_migration_backups();
            if pragma_version < current {
                self.conn.pragma_update(None, "user_version", current)?;
            }
            return Ok(());
        }

        if current > 0 {
            self.backup_before_migration(current)?;
        }
        self.migrated_from = Some(current);

        for (version, sql) in todo {
            info!(version, "applying database migration");
            let tx = self.conn.unchecked_transaction()?;
            tx.execute_batch(sql)?;
            tx.execute(
                "INSERT INTO schema_version (version, applied_at) VALUES (?1, ?2)",
                params![version, now_ms()],
            )?;
            tx.commit()?;
            self.conn.pragma_update(None, "user_version", version)?;
        }

        Ok(())
    }

    fn backups_dir(&self) -> Option<(PathBuf, String)> {
        let p = self.path.as_ref()?;
        let parent = p.parent()?;
        let name = p.file_name()?.to_str()?.to_string();
        Some((parent.join("backups"), name))
    }

    fn backup_before_migration(&self, from_version: u32) -> Result<()> {
        let Some((bdir, name)) = self.backups_dir() else {
            return Ok(());
        };
        crate::util::ensure_private_dir(&bdir, 0o700)?;
        let dest = bdir.join(format!("{name}.before-v{}", latest_schema_version()));
        let _ = fs::remove_file(&dest);
        let dest_str = dest
            .to_str()
            .ok_or_else(|| StorageError::Other("non-UTF-8 backup path".into()))?;
        self.conn.execute("VACUUM INTO ?1", [dest_str])?;
        let _ = set_permissions(&dest, 0o600);
        info!(from_version, path = %dest.display(), "backed up database before migration");
        Ok(())
    }

    fn cleanup_migration_backups(&self) {
        let Some((bdir, name)) = self.backups_dir() else {
            return;
        };
        let prefix = format!("{name}.before-v");
        let Ok(entries) = fs::read_dir(&bdir) else {
            return;
        };
        for entry in entries.flatten() {
            if let Some(fname) = entry.file_name().to_str()
                && fname.starts_with(&prefix)
            {
                let _ = fs::remove_file(entry.path());
            }
        }
    }

    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Run an arbitrary closure inside an explicit transaction.
    pub fn transaction<F, T>(&self, f: F) -> Result<T>
    where
        F: FnOnce(&Connection) -> Result<T>,
    {
        let tx = self.conn.unchecked_transaction()?;
        let res = f(&tx)?;
        tx.commit()?;
        Ok(res)
    }

    pub fn schema_version(&self) -> Result<u32> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_version",
            [],
            |r| r.get(0),
        )?)
    }

    pub fn size_bytes(&self) -> Result<u64> {
        let pages: i64 = self.conn.pragma_query_value(None, "page_count", |r| r.get(0))?;
        let psize: i64 = self.conn.pragma_query_value(None, "page_size", |r| r.get(0))?;
        Ok((pages.max(0) as u64) * (psize.max(0) as u64))
    }

    pub fn compact(&self) -> Result<()> {
        self.conn.execute_batch(
            "VACUUM;
             INSERT INTO messages_fts(messages_fts) VALUES ('optimize');",
        )?;
        Ok(())
    }

    pub fn backup_to(&self, dest: &Path) -> Result<()> {
        if let Some(parent) = dest.parent()
            && !parent.as_os_str().is_empty()
        {
            crate::util::ensure_private_dir(parent, 0o700)?;
        }
        let _ = fs::remove_file(dest);
        let dest_str = dest
            .to_str()
            .ok_or_else(|| StorageError::Other("non-UTF-8 backup path".into()))?;
        self.conn.execute("VACUUM INTO ?1", [dest_str])?;
        let _ = set_permissions(dest, 0o600);
        Ok(())
    }

    // ------------------------------------------------------------------ kv
    pub fn kv_get(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row("SELECT value FROM kv WHERE key = ?1", [key], |r| r.get(0))
            .optional()?)
    }

    pub fn kv_set(&self, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO kv (key, value) VALUES (?1, ?2) \
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn kv_delete(&self, key: &str) -> Result<bool> {
        let n = self.conn.execute("DELETE FROM kv WHERE key = ?1", [key])?;
        Ok(n > 0)
    }

    pub fn kv_list_prefix(&self, prefix: &str) -> Result<Vec<(String, String)>> {
        let pat = format!("{prefix}%");
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM kv WHERE key LIKE ?1 ORDER BY key")?;
        let rows = stmt.query_map([pat], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    // ------------------------------------------------------------------ accounts
    pub fn list_accounts(&self) -> Result<Vec<AccountRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM accounts ORDER BY position, id")?;
        let rows = stmt.query_map([], row_to_account)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn get_account(&self, id: i64) -> Result<Option<AccountRow>> {
        Ok(self
            .conn
            .query_row("SELECT * FROM accounts WHERE id = ?1", [id], row_to_account)
            .optional()?)
    }

    pub fn get_account_by_jid(&self, jid: &str) -> Result<Option<AccountRow>> {
        let key = if jid.starts_with('@') {
            normalize_account_id(Protocol::Matrix, jid)
        } else {
            bare_jid(jid)
        };
        Ok(self
            .conn
            .query_row("SELECT * FROM accounts WHERE jid = ?1", [&key], row_to_account)
            .optional()?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_account(
        &self,
        jid: &str,
        resource: &str,
        enabled: bool,
        color: &str,
        label: &str,
        position: i64,
        options: &Value,
    ) -> Result<AccountRow> {
        let bare = bare_jid(jid);
        let opts_json = serde_json::to_string(options)?;
        let created = now_ms();
        self.conn.execute(
            "INSERT INTO accounts (jid, resource, enabled, color, label, position, options, created_at, protocol) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'xmpp')",
            params![
                bare,
                resource,
                i32::from(enabled),
                color,
                label,
                position,
                opts_json,
                created
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.get_account(id)?
            .ok_or_else(|| StorageError::NotFound(format!("account {id} after insert")))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn insert_matrix_account(
        &self,
        mxid: &str,
        homeserver_url: &str,
        matrix_device_id: &str,
        enabled: bool,
        color: &str,
        label: &str,
        position: i64,
        options: &Value,
    ) -> Result<AccountRow> {
        let norm = normalize_account_id(Protocol::Matrix, mxid);
        let opts_json = serde_json::to_string(options)?;
        let created = now_ms();
        self.conn.execute(
            "INSERT INTO accounts (jid, resource, enabled, color, label, position, options, created_at, \
             protocol, homeserver_url, matrix_device_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, 'matrix', ?9, ?10)",
            params![
                norm,
                matrix_device_id,
                i32::from(enabled),
                color,
                label,
                position,
                opts_json,
                created,
                homeserver_url,
                matrix_device_id,
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.get_account(id)?
            .ok_or_else(|| StorageError::NotFound(format!("matrix account {id} after insert")))
    }

    pub fn update_account_sync_tokens(
        &self,
        account_id: i64,
        sync_token: &str,
        sliding_sync_pos: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE accounts SET sync_token = ?1, sliding_sync_pos = ?2 WHERE id = ?3",
            params![sync_token, sliding_sync_pos, account_id],
        )?;
        Ok(())
    }

    pub fn update_account_matrix_device(
        &self,
        account_id: i64,
        homeserver_url: &str,
        matrix_device_id: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE accounts SET homeserver_url = ?1, matrix_device_id = ?2, resource = ?2 WHERE id = ?3",
            params![homeserver_url, matrix_device_id, account_id],
        )?;
        Ok(())
    }

    pub fn update_account(
        &self,
        id: i64,
        resource: &str,
        enabled: bool,
        color: &str,
        label: &str,
        options: &Value,
    ) -> Result<()> {
        let opts_json = serde_json::to_string(options)?;
        self.conn.execute(
            "UPDATE accounts SET resource = ?1, enabled = ?2, color = ?3, label = ?4, options = ?5 WHERE id = ?6",
            params![resource, i32::from(enabled), color, label, opts_json, id],
        )?;
        Ok(())
    }

    pub fn update_account_positions(&self, ordered_ids: &[i64]) -> Result<()> {
        self.transaction(|conn| {
            let mut stmt = conn.prepare("UPDATE accounts SET position = ?1 WHERE id = ?2")?;
            for (pos, &id) in ordered_ids.iter().enumerate() {
                stmt.execute(params![pos as i64, id])?;
            }
            Ok(())
        })
    }

    pub fn delete_account(&self, id: i64) -> Result<bool> {
        let paths_to_forget: Vec<String> = self.transaction(|conn| {
            let mut stmt = conn.prepare(
                "SELECT a.local_path, a.thumbnail FROM attachments a \
                 JOIN messages m ON m.id = a.message_id \
                 JOIN chats c ON c.id = m.chat_id \
                 WHERE c.account_id = ?1",
            )?;
            let mut paths = Vec::new();
            let rows = stmt.query_map([id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for r in rows {
                let (lp, th) = r?;
                if !lp.is_empty() {
                    paths.push(lp);
                }
                if !th.is_empty() {
                    paths.push(th);
                }
            }
            conn.execute(
                "DELETE FROM messages_fts WHERE rowid IN (\
                 SELECT m.id FROM messages m JOIN chats c ON c.id = m.chat_id WHERE c.account_id = ?1)",
                [id],
            )?;
            let n = conn.execute("DELETE FROM accounts WHERE id = ?1", [id])?;
            if n > 0 {
                let req_key = format!("requests:{id}");
                conn.execute("DELETE FROM kv WHERE key = ?1", [req_key])?;
            }
            Ok(if n > 0 { paths } else { Vec::new() })
        })?;
        let _ = paths_to_forget;
        Ok(self.get_account(id)?.is_none())
    }

    // ------------------------------------------------------------------ contacts
    pub fn list_contacts(&self, account_id: Option<i64>) -> Result<Vec<ContactRow>> {
        if let Some(aid) = account_id {
            let mut stmt = self
                .conn
                .prepare("SELECT * FROM contacts WHERE account_id = ?1 ORDER BY jid")?;
            let rows = stmt.query_map([aid], row_to_contact)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        } else {
            let mut stmt = self
                .conn
                .prepare("SELECT * FROM contacts ORDER BY account_id, jid")?;
            let rows = stmt.query_map([], row_to_contact)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        }
    }

    pub fn get_contact(&self, account_id: i64, jid: &str) -> Result<Option<ContactRow>> {
        let bare = bare_jid(jid);
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM contacts WHERE account_id = ?1 AND jid = ?2",
                params![account_id, bare],
                row_to_contact,
            )
            .optional()?)
    }

    pub fn upsert_contact(&self, contact: &ContactRow) -> Result<ContactRow> {
        let bare = bare_jid(&contact.jid);
        let groups_json = serde_json::to_string(&contact.groups)?;
        self.conn.execute(
            "INSERT INTO contacts (account_id, jid, name, nickname, pep_nick, groups, subscription, ask, \
             in_roster, avatar_hash, blocked, is_gateway, last_seen) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13) \
             ON CONFLICT(account_id, jid) DO UPDATE SET \
             name = excluded.name, nickname = excluded.nickname, pep_nick = excluded.pep_nick, \
             groups = excluded.groups, subscription = excluded.subscription, ask = excluded.ask, \
             in_roster = excluded.in_roster, avatar_hash = excluded.avatar_hash, blocked = excluded.blocked, \
             is_gateway = excluded.is_gateway, last_seen = excluded.last_seen",
            params![
                contact.account_id,
                bare,
                contact.name,
                contact.nickname,
                contact.pep_nick,
                groups_json,
                contact.subscription,
                contact.ask,
                i32::from(contact.in_roster),
                contact.avatar_hash,
                i32::from(contact.blocked),
                i32::from(contact.is_gateway),
                contact.last_seen
            ],
        )?;
        self.get_contact(contact.account_id, &bare)?
            .ok_or_else(|| StorageError::NotFound("contact after upsert".into()))
    }

    pub fn set_contact_blocked(&self, account_id: i64, jid: &str, blocked: bool) -> Result<()> {
        let bare = bare_jid(jid);
        self.conn.execute(
            "UPDATE contacts SET blocked = ?1 WHERE account_id = ?2 AND jid = ?3",
            params![i32::from(blocked), account_id, bare],
        )?;
        Ok(())
    }

    pub fn delete_contact(&self, account_id: i64, jid: &str) -> Result<bool> {
        let bare = bare_jid(jid);
        let n = self.conn.execute(
            "DELETE FROM contacts WHERE account_id = ?1 AND jid = ?2",
            params![account_id, bare],
        )?;
        Ok(n > 0)
    }

    // ------------------------------------------------------------------ chats
    pub fn list_chats(&self) -> Result<Vec<ChatRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM chats ORDER BY last_activity DESC")?;
        let rows = stmt.query_map([], row_to_chat)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn get_chat(&self, chat_id: i64) -> Result<Option<ChatRow>> {
        Ok(self
            .conn
            .query_row("SELECT * FROM chats WHERE id = ?1", [chat_id], row_to_chat)
            .optional()?)
    }

    pub fn find_chat(&self, account_id: i64, jid: &str, chat_type: &str) -> Result<Option<ChatRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM chats WHERE account_id = ?1 AND jid = ?2 AND type = ?3",
                params![account_id, jid, chat_type],
                row_to_chat,
            )
            .optional()?)
    }

    pub fn get_or_create_chat(
        &self,
        account_id: i64,
        jid: &str,
        chat_type: &str,
        name: &str,
        open: bool,
        is_request: bool,
    ) -> Result<ChatRow> {
        if let Some(mut existing) = self.find_chat(account_id, jid, chat_type)? {
            if open && !existing.open {
                existing.open = true;
                self.conn.execute(
                    "UPDATE chats SET open = 1 WHERE id = ?1",
                    [existing.id],
                )?;
            }
            return Ok(existing);
        }
        let ts = now_ms();
        self.conn.execute(
            "INSERT OR IGNORE INTO chats (account_id, jid, type, name, open, is_request, last_activity) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                account_id,
                jid,
                chat_type,
                name,
                i32::from(open),
                i32::from(is_request),
                ts
            ],
        )?;
        self.find_chat(account_id, jid, chat_type)?
            .ok_or_else(|| StorageError::NotFound("chat after insert".into()))
    }

    pub fn save_chat(&self, chat: &ChatRow) -> Result<()> {
        let opts_json = serde_json::to_string(&chat.options)?;
        self.conn.execute(
            "UPDATE chats SET name = ?1, pinned = ?2, muted_until = ?3, archived = ?4, open = ?5, \
             is_request = ?6, draft = ?7, last_read_id = ?8, last_activity = ?9, unread = ?10, \
             mentions = ?11, folder = ?12, encryption = ?13, notify = ?14, options = ?15 \
             WHERE id = ?16",
            params![
                chat.name,
                i32::from(chat.pinned),
                chat.muted_until,
                i32::from(chat.archived),
                i32::from(chat.open),
                i32::from(chat.is_request),
                chat.draft,
                chat.last_read_id,
                chat.last_activity,
                chat.unread,
                chat.mentions,
                chat.folder,
                chat.encryption,
                chat.notify,
                opts_json,
                chat.id
            ],
        )?;
        Ok(())
    }

    /// Delete a chat and its FTS5 entries, returning any cached attachment/thumbnail paths to unlink.
    pub fn delete_chat(&self, chat_id: i64) -> Result<Vec<String>> {
        self.transaction(|conn| {
            let paths = chat_attachment_paths(conn, chat_id)?;
            conn.execute(
                "DELETE FROM messages_fts WHERE rowid IN (SELECT id FROM messages WHERE chat_id = ?1)",
                [chat_id],
            )?;
            conn.execute("DELETE FROM chats WHERE id = ?1", [chat_id])?;
            Ok(paths)
        })
    }

    pub fn load_chat_previews(&self) -> Result<Vec<ChatPreview>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.* FROM chats c JOIN messages m ON m.id = (\
             SELECT id FROM messages WHERE chat_id = c.id AND retracted = 0 \
             AND kind IN ('text', 'me', 'file') ORDER BY id DESC LIMIT 1)",
        )?;
        let rows = stmt.query_map([], |r| {
            let msg = row_to_message(r)?;
            Ok(ChatPreview {
                chat_id: msg.chat_id,
                message: msg,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    // ------------------------------------------------------------------ messages & pagination
    /// Insert a message with optional attachments and FTS5 indexing.
    /// When `msg.timestamp % 1000 == 0`, bumps timestamp past existing same-second messages in `msg.chat_id`
    /// so offline/archive whole-second timestamps preserve arrival order.
    pub fn insert_message(
        &self,
        msg: &NewMessage,
        attachments: &[NewAttachment],
        fts_plain_text: Option<&str>,
    ) -> Result<MessageRow> {
        let mid = self.transaction(|conn| {
            let mut ts = msg.timestamp;
            if ts % 1000 == 0 {
                let latest: Option<i64> = conn.query_row(
                    "SELECT MAX(timestamp) FROM messages WHERE chat_id = ?1 AND timestamp >= ?2 AND timestamp < ?3",
                    params![msg.chat_id, ts, ts + 1000],
                    |r| r.get(0),
                )?;
                if let Some(l) = latest {
                    ts = l + 1;
                }
            }
            let extra_json = serde_json::to_string(&msg.extra)?;
            conn.execute(
                "INSERT INTO messages (chat_id, stanza_id, origin_id, msg_id, sender, sender_jid, \
                 occupant_id, direction, timestamp, body, is_markdown, kind, encryption, sender_device, \
                 trust_at_receipt, edited, retracted, reply_to, reply_to_jid, status, error, extra, thread_root_id) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23)",
                params![
                    msg.chat_id,
                    msg.stanza_id,
                    msg.origin_id,
                    msg.msg_id,
                    msg.sender,
                    msg.sender_jid,
                    msg.occupant_id,
                    msg.direction,
                    ts,
                    msg.body,
                    i32::from(msg.is_markdown),
                    msg.kind,
                    msg.encryption,
                    msg.sender_device,
                    msg.trust_at_receipt,
                    i32::from(msg.edited),
                    msg.retracted,
                    msg.reply_to,
                    msg.reply_to_jid,
                    msg.status,
                    msg.error,
                    extra_json,
                    msg.thread_root_id,
                ],
            )?;
            let mid = conn.last_insert_rowid();

            for att in attachments {
                conn.execute(
                    "INSERT INTO attachments (message_id, url, aes_key, aes_iv, name, mime, size, \
                     width, height, duration, sha256, local_path, thumbnail, state) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
                    params![
                        mid,
                        att.url,
                        att.aes_key,
                        att.aes_iv,
                        att.name,
                        att.mime,
                        att.size,
                        att.width,
                        att.height,
                        att.duration,
                        att.sha256,
                        att.local_path,
                        att.thumbnail,
                        att.state
                    ],
                )?;
            }

            if !msg.body.is_empty() && (msg.kind == "text" || msg.kind == "me") {
                let text_to_index = fts_plain_text.unwrap_or(&msg.body);
                conn.execute(
                    "INSERT OR REPLACE INTO messages_fts (rowid, text) VALUES (?1, ?2)",
                    params![mid, text_to_index],
                )?;
            }

            Ok(mid)
        })?;

        self.get_message(mid)?
            .ok_or_else(|| StorageError::NotFound(format!("message {mid} after insert")))
    }

    pub fn index_message_fts(&self, message_id: i64, plain_text: &str) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO messages_fts (rowid, text) VALUES (?1, ?2)",
            params![message_id, plain_text],
        )?;
        Ok(())
    }

    pub fn get_message(&self, id: i64) -> Result<Option<MessageRow>> {
        Ok(self
            .conn
            .query_row("SELECT * FROM messages WHERE id = ?1", [id], row_to_message)
            .optional()?)
    }

    /// Find the newest message in `chat_id` matching `stanza_id`, `origin_id`, or `msg_id`,
    /// optionally filtered by `sender` and/or `direction`.
    pub fn find_message_by_ref(
        &self,
        chat_id: i64,
        reference: &str,
        sender: Option<&str>,
        direction: Option<i32>,
    ) -> Result<Option<MessageRow>> {
        if reference.is_empty() {
            return Ok(None);
        }
        let mut extra = String::new();
        if sender.is_some() {
            extra.push_str(" AND sender = ?");
        }
        if direction.is_some() {
            extra.push_str(" AND direction = ?");
        }
        let sql = format!(
            "SELECT * FROM messages WHERE id = (\
             SELECT MAX(id) FROM (\
             SELECT id FROM messages WHERE chat_id = ? AND stanza_id = ?{extra} \
             UNION ALL \
             SELECT id FROM messages WHERE chat_id = ? AND origin_id = ?{extra} \
             UNION ALL \
             SELECT id FROM messages WHERE chat_id = ? AND msg_id = ?{extra}\
             ))"
        );
        let mut params: Vec<rusqlite::types::Value> = Vec::new();
        for _ in 0..3 {
            params.push(chat_id.into());
            params.push(reference.to_string().into());
            if let Some(s) = sender {
                params.push(s.to_string().into());
            }
            if let Some(d) = direction {
                params.push(d.into());
            }
        }
        Ok(self
            .conn
            .query_row(&sql, params_from_iter(params), row_to_message)
            .optional()?)
    }

    pub fn latest_message_id(&self, chat_id: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COALESCE(MAX(id), 0) FROM messages WHERE chat_id = ?1",
            [chat_id],
            |r| r.get(0),
        )?)
    }

    /// Keyset/cursor pagination: returns up to `limit` messages strictly older than `before` `(timestamp, id)`
    /// (or the newest `limit` messages when `before` is `None`), ordered **oldest first**.
    pub fn load_messages_page(
        &self,
        chat_id: i64,
        before: Option<(i64, i64)>,
        limit: usize,
    ) -> Result<Vec<MessageRow>> {
        let mut rows = if let Some((before_ts, before_id)) = before {
            let mut stmt = self.conn.prepare(
                "SELECT * FROM messages WHERE chat_id = ?1 AND (timestamp, id) < (?2, ?3) \
                 ORDER BY timestamp DESC, id DESC LIMIT ?4",
            )?;
            let mapped = stmt.query_map(
                params![chat_id, before_ts, before_id, limit as i64],
                row_to_message,
            )?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT * FROM messages WHERE chat_id = ?1 \
                 ORDER BY timestamp DESC, id DESC LIMIT ?2",
            )?;
            let mapped = stmt.query_map(params![chat_id, limit as i64], row_to_message)?;
            mapped.collect::<std::result::Result<Vec<_>, _>>()?
        };
        rows.reverse();
        Ok(rows)
    }

    pub fn update_message_status(&self, msg_id: i64, status_val: i32, error: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET status = ?1, error = ?2 WHERE id = ?3",
            params![status_val, error, msg_id],
        )?;
        Ok(())
    }

    pub fn update_message_delivery(
        &self,
        msg_id: i64,
        encryption: &str,
        status_val: i32,
        error: &str,
        extra: &Value,
    ) -> Result<()> {
        let extra_json = serde_json::to_string(extra)?;
        self.conn.execute(
            "UPDATE messages SET encryption = ?1, status = ?2, error = ?3, extra = ?4 WHERE id = ?5",
            params![encryption, status_val, error, extra_json, msg_id],
        )?;
        Ok(())
    }

    pub fn update_message_stanza_id(&self, msg_id: i64, stanza_id: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET stanza_id = ?1 WHERE id = ?2",
            params![stanza_id, msg_id],
        )?;
        Ok(())
    }

    pub fn mark_outgoing_read_up_to(&self, chat_id: i64, timestamp: i64) -> Result<Vec<i64>> {
        self.transaction(|conn| {
            let mut stmt = conn.prepare(
                "SELECT id FROM messages WHERE chat_id = ?1 AND direction = 1 AND status >= 0 \
                 AND status < ?2 AND timestamp <= ?3",
            )?;
            let ids: Vec<i64> = stmt
                .query_map(params![chat_id, status::READ, timestamp], |r| r.get(0))?
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if !ids.is_empty() {
                let mut upd = conn.prepare("UPDATE messages SET status = ?1 WHERE id = ?2")?;
                for &id in &ids {
                    upd.execute(params![status::READ, id])?;
                }
            }
            Ok(ids)
        })
    }

    /// Apply a XEP-0308 message correction: archive the prior body in `message_edits`, update `messages`,
    /// and update `messages_fts`.
    pub fn apply_correction(
        &self,
        message_id: i64,
        new_body: &str,
        is_markdown: bool,
        fts_plain_text: Option<&str>,
    ) -> Result<()> {
        self.transaction(|conn| {
            let (old_body, old_ts): (String, i64) = conn.query_row(
                "SELECT body, timestamp FROM messages WHERE id = ?1",
                [message_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            conn.execute(
                "INSERT INTO message_edits (message_id, body, timestamp) VALUES (?1, ?2, ?3)",
                params![message_id, old_body, old_ts],
            )?;
            conn.execute(
                "UPDATE messages SET body = ?1, edited = 1, is_markdown = ?2 WHERE id = ?3",
                params![new_body, i32::from(is_markdown), message_id],
            )?;
            let indexed = fts_plain_text.unwrap_or(new_body);
            conn.execute(
                "INSERT OR REPLACE INTO messages_fts (rowid, text) VALUES (?1, ?2)",
                params![message_id, indexed],
            )?;
            Ok(())
        })
    }

    pub fn list_message_edits(&self, message_id: i64) -> Result<Vec<MessageEditRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM message_edits WHERE message_id = ?1 ORDER BY timestamp ASC, id ASC",
        )?;
        let rows = stmt.query_map([message_id], |r| {
            Ok(MessageEditRow {
                id: r.get("id")?,
                message_id: r.get("message_id")?,
                body: r.get("body")?,
                timestamp: r.get("timestamp")?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    /// Retract a message (`how`: 1 for everyone, 2 for me, 3 by moderator), clearing body/FTS/edits/reactions
    /// and returning any cached attachment/thumbnail paths.
    pub fn retract_message(
        &self,
        message_id: i64,
        how: i32,
        extra_patch: Option<&serde_json::Map<String, Value>>,
    ) -> Result<Vec<String>> {
        self.transaction(|conn| {
            conn.execute(
                "UPDATE messages SET retracted = ?1, body = '' WHERE id = ?2",
                params![how, message_id],
            )?;
            conn.execute("DELETE FROM messages_fts WHERE rowid = ?1", [message_id])?;
            conn.execute("DELETE FROM message_edits WHERE message_id = ?1", [message_id])?;
            conn.execute("DELETE FROM reactions WHERE message_id = ?1", [message_id])?;
            if let Some(patch) = extra_patch {
                let cur_raw: String = conn.query_row(
                    "SELECT extra FROM messages WHERE id = ?1",
                    [message_id],
                    |r| r.get(0),
                )?;
                let mut cur: serde_json::Map<String, Value> = serde_json::from_str(&cur_raw)
                    .unwrap_or_default();
                for (k, v) in patch {
                    cur.insert(k.clone(), v.clone());
                }
                let updated = serde_json::to_string(&Value::Object(cur))?;
                conn.execute(
                    "UPDATE messages SET extra = ?1 WHERE id = ?2",
                    params![updated, message_id],
                )?;
            }
            message_attachment_paths(conn, message_id)
        })
    }

    pub fn clear_chat_history(&self, chat_id: i64) -> Result<Vec<String>> {
        self.transaction(|conn| {
            let paths = chat_attachment_paths(conn, chat_id)?;
            conn.execute(
                "DELETE FROM messages_fts WHERE rowid IN (SELECT id FROM messages WHERE chat_id = ?1)",
                [chat_id],
            )?;
            conn.execute("DELETE FROM messages WHERE chat_id = ?1", [chat_id])?;
            conn.execute(
                "UPDATE chats SET unread = 0, mentions = 0 WHERE id = ?1",
                [chat_id],
            )?;
            Ok(paths)
        })
    }

    /// Delete messages older than `cutoff_ms` (optionally scoped to `chat_id` or `account_id`).
    /// Returns `(deleted_count, attachment_paths, expired_(chat_id, message_id))`.
    pub fn apply_retention(
        &self,
        chat_id: Option<i64>,
        account_id: Option<i64>,
        cutoff_ms: i64,
    ) -> Result<RetentionResult> {
        self.transaction(|conn| {
            let (where_sql, params): (String, Vec<rusqlite::types::Value>) = match (chat_id, account_id) {
                (Some(cid), _) => (
                    "timestamp < ?1 AND chat_id = ?2".to_string(),
                    vec![cutoff_ms.into(), cid.into()],
                ),
                (None, Some(aid)) => (
                    "timestamp < ?1 AND chat_id IN (SELECT id FROM chats WHERE account_id = ?2)"
                        .to_string(),
                    vec![cutoff_ms.into(), aid.into()],
                ),
                (None, None) => ("timestamp < ?1".to_string(), vec![cutoff_ms.into()]),
            };

            let exp_sql = format!("SELECT id, chat_id FROM messages WHERE {where_sql}");
            let mut exp_stmt = conn.prepare(&exp_sql)?;
            let expired: Vec<(i64, i64)> = exp_stmt
                .query_map(params_from_iter(params.clone()), |r| {
                    Ok((r.get::<_, i64>(1)?, r.get::<_, i64>(0)?))
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            let path_sql = format!(
                "SELECT a.local_path, a.thumbnail FROM attachments a \
                 WHERE a.message_id IN (SELECT id FROM messages WHERE {where_sql})"
            );
            let mut path_stmt = conn.prepare(&path_sql)?;
            let mut paths = Vec::new();
            let path_rows = path_stmt.query_map(params_from_iter(params.clone()), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            for row in path_rows {
                let (lp, th) = row?;
                if !lp.is_empty() {
                    paths.push(lp);
                }
                if !th.is_empty() {
                    paths.push(th);
                }
            }

            let fts_sql = format!(
                "DELETE FROM messages_fts WHERE rowid IN (SELECT id FROM messages WHERE {where_sql})"
            );
            conn.execute(&fts_sql, params_from_iter(params.clone()))?;

            let del_sql = format!("DELETE FROM messages WHERE {where_sql}");
            let deleted = conn.execute(&del_sql, params_from_iter(params))?;
            Ok((deleted, paths, expired))
        })
    }

    pub fn list_outbox_messages(&self, account_id: i64) -> Result<Vec<MessageRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT m.* FROM messages m JOIN chats c ON c.id = m.chat_id \
             WHERE c.account_id = ?1 AND m.direction = 1 AND m.status = ?2 \
             AND m.extra LIKE '%\"outbox\": true%' ORDER BY m.id",
        )?;
        let rows = stmt.query_map(params![account_id, status::PENDING], row_to_message)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    // ------------------------------------------------------------------ attachments
    pub fn insert_attachment(&self, message_id: i64, att: &NewAttachment) -> Result<AttachmentRow> {
        self.conn.execute(
            "INSERT INTO attachments (message_id, url, aes_key, aes_iv, name, mime, size, \
             width, height, duration, sha256, local_path, thumbnail, state) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            params![
                message_id,
                att.url,
                att.aes_key,
                att.aes_iv,
                att.name,
                att.mime,
                att.size,
                att.width,
                att.height,
                att.duration,
                att.sha256,
                att.local_path,
                att.thumbnail,
                att.state
            ],
        )?;
        let id = self.conn.last_insert_rowid();
        self.conn
            .query_row("SELECT * FROM attachments WHERE id = ?1", [id], row_to_attachment)
            .map_err(Into::into)
    }

    pub fn load_attachments_for_messages(
        &self,
        message_ids: &[i64],
    ) -> Result<HashMap<i64, Vec<AttachmentRow>>> {
        let mut out: HashMap<i64, Vec<AttachmentRow>> = HashMap::new();
        if message_ids.is_empty() {
            return Ok(out);
        }
        let placeholders = vec!["?"; message_ids.len()].join(",");
        let sql = format!(
            "SELECT * FROM attachments WHERE message_id IN ({placeholders}) ORDER BY id"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(message_ids.iter().copied()), row_to_attachment)?;
        for r in rows {
            let att = r?;
            out.entry(att.message_id).or_default().push(att);
        }
        Ok(out)
    }

    pub fn update_attachment_thumbnail(&self, attachment_id: i64, thumbnail: &str) -> Result<()> {
        self.conn.execute(
            "UPDATE attachments SET thumbnail = ?1 WHERE id = ?2",
            params![thumbnail, attachment_id],
        )?;
        Ok(())
    }

    pub fn update_attachment_state(
        &self,
        attachment_id: i64,
        state: &str,
        local_path: Option<&str>,
    ) -> Result<()> {
        if let Some(lp) = local_path {
            self.conn.execute(
                "UPDATE attachments SET state = ?1, local_path = ?2 WHERE id = ?3",
                params![state, lp, attachment_id],
            )?;
        } else {
            self.conn.execute(
                "UPDATE attachments SET state = ?1 WHERE id = ?2",
                params![state, attachment_id],
            )?;
        }
        Ok(())
    }

    pub fn update_attachment_uploaded(
        &self,
        attachment_id: i64,
        url: &str,
        aes_key: &str,
        aes_iv: &str,
        state: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE attachments SET url = ?1, aes_key = ?2, aes_iv = ?3, state = ?4 WHERE id = ?5",
            params![url, aes_key, aes_iv, state, attachment_id],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------ reactions & receipts
    pub fn set_reactions(
        &self,
        message_id: i64,
        sender: &str,
        emojis: &[String],
        timestamp: i64,
    ) -> Result<()> {
        if emojis.is_empty() {
            self.conn.execute(
                "DELETE FROM reactions WHERE message_id = ?1 AND sender = ?2",
                params![message_id, sender],
            )?;
        } else {
            let json_emojis = serde_json::to_string(emojis)?;
            self.conn.execute(
                "INSERT INTO reactions (message_id, sender, emojis, timestamp) VALUES (?1, ?2, ?3, ?4) \
                 ON CONFLICT(message_id, sender) DO UPDATE SET emojis = excluded.emojis, timestamp = excluded.timestamp",
                params![message_id, sender, json_emojis, timestamp],
            )?;
        }
        Ok(())
    }

    pub fn load_reactions_for_messages(
        &self,
        message_ids: &[i64],
    ) -> Result<HashMap<i64, Vec<ReactionRow>>> {
        let mut out: HashMap<i64, Vec<ReactionRow>> = HashMap::new();
        if message_ids.is_empty() {
            return Ok(out);
        }
        let placeholders = vec!["?"; message_ids.len()].join(",");
        let sql = format!(
            "SELECT message_id, sender, emojis, timestamp FROM reactions \
             WHERE message_id IN ({placeholders}) ORDER BY timestamp"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(message_ids.iter().copied()), |r| {
            let raw_emojis: String = r.get("emojis")?;
            let emojis: Vec<String> = serde_json::from_str(&raw_emojis).unwrap_or_default();
            Ok(ReactionRow {
                message_id: r.get("message_id")?,
                sender: r.get("sender")?,
                emojis,
                timestamp: r.get("timestamp")?,
            })
        })?;
        for r in rows {
            let rx = r?;
            out.entry(rx.message_id).or_default().push(rx);
        }
        Ok(out)
    }

    pub fn record_matrix_reaction_event(
        &self,
        chat_id: i64,
        message_id: i64,
        reaction_event_id: &str,
        sender: &str,
        emoji: &str,
        timestamp: i64,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO matrix_reaction_events \
             (chat_id, message_id, reaction_event_id, sender, emoji, timestamp) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![chat_id, message_id, reaction_event_id, sender, emoji, timestamp],
        )?;
        Ok(())
    }

    pub fn find_matrix_reaction_events(
        &self,
        message_id: i64,
        sender: &str,
        emoji: &str,
    ) -> Result<Vec<String>> {
        let mut stmt = self.conn.prepare(
            "SELECT reaction_event_id FROM matrix_reaction_events \
             WHERE message_id = ?1 AND sender = ?2 AND emoji = ?3 \
             ORDER BY timestamp",
        )?;
        let rows = stmt.query_map(params![message_id, sender, emoji], |r| r.get(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn delete_matrix_reaction_event(
        &self,
        chat_id: i64,
        reaction_event_id: &str,
    ) -> Result<Option<(i64, String, String)>> {
        let row: Option<(i64, String, String)> = self
            .conn
            .query_row(
                "SELECT message_id, sender, emoji FROM matrix_reaction_events \
                 WHERE chat_id = ?1 AND reaction_event_id = ?2",
                params![chat_id, reaction_event_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if row.is_some() {
            self.conn.execute(
                "DELETE FROM matrix_reaction_events WHERE chat_id = ?1 AND reaction_event_id = ?2",
                params![chat_id, reaction_event_id],
            )?;
        }
        Ok(row)
    }

    pub fn has_matrix_reaction_event(
        &self,
        message_id: i64,
        sender: &str,
        emoji: &str,
    ) -> Result<bool> {
        let count: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM matrix_reaction_events \
             WHERE message_id = ?1 AND sender = ?2 AND emoji = ?3",
            params![message_id, sender, emoji],
            |r| r.get(0),
        )?;
        Ok(count > 0)
    }

    pub fn upsert_receipt(
        &self,
        message_id: i64,
        recipient: &str,
        delivered_at: Option<i64>,
        displayed_at: Option<i64>,
    ) -> Result<()> {
        self.conn.execute(
            "INSERT INTO receipts (message_id, recipient, delivered_at, displayed_at) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(message_id, recipient) DO UPDATE SET \
             delivered_at = COALESCE(receipts.delivered_at, excluded.delivered_at), \
             displayed_at = COALESCE(excluded.displayed_at, receipts.displayed_at)",
            params![message_id, recipient, delivered_at, displayed_at],
        )?;
        Ok(())
    }

    pub fn list_receipts(&self, message_id: i64) -> Result<Vec<ReceiptRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM receipts WHERE message_id = ?1 ORDER BY recipient")?;
        let rows = stmt.query_map([message_id], |r| {
            Ok(ReceiptRow {
                message_id: r.get("message_id")?,
                recipient: r.get("recipient")?,
                delivered_at: r.get("delivered_at")?,
                displayed_at: r.get("displayed_at")?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    // ------------------------------------------------------------------ mam_state & pending_ops
    pub fn get_mam_state(&self, account_id: i64, archive: &str) -> Result<Option<MamStateRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM mam_state WHERE account_id = ?1 AND archive = ?2",
                params![account_id, archive],
                |r| {
                    Ok(MamStateRow {
                        account_id: r.get("account_id")?,
                        archive: r.get("archive")?,
                        last_id: r.get("last_id")?,
                        last_ts: r.get("last_ts")?,
                        oldest_id: r.get("oldest_id")?,
                        complete: r.get::<_, i64>("complete")? != 0,
                    })
                },
            )
            .optional()?)
    }

    pub fn upsert_mam_state(&self, state: &MamStateRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO mam_state (account_id, archive, last_id, last_ts, oldest_id, complete) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(account_id, archive) DO UPDATE SET \
             last_id = excluded.last_id, last_ts = excluded.last_ts, \
             oldest_id = excluded.oldest_id, complete = excluded.complete",
            params![
                state.account_id,
                state.archive,
                state.last_id,
                state.last_ts,
                state.oldest_id,
                i32::from(state.complete)
            ],
        )?;
        Ok(())
    }

    pub fn insert_pending_op(
        &self,
        chat_id: i64,
        target: &str,
        kind: &str,
        payload: &Value,
    ) -> Result<i64> {
        let payload_json = serde_json::to_string(payload)?;
        self.conn.execute(
            "INSERT INTO pending_ops (chat_id, target, kind, payload, timestamp) VALUES (?1, ?2, ?3, ?4, ?5)",
            params![chat_id, target, kind, payload_json, now_ms()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn take_pending_ops(&self, chat_id: i64, refs: &[&str]) -> Result<Vec<PendingOpRow>> {
        if refs.is_empty() {
            return Ok(Vec::new());
        }
        self.transaction(|conn| {
            let placeholders = vec!["?"; refs.len()].join(",");
            let sql = format!(
                "SELECT * FROM pending_ops WHERE chat_id = ? AND target IN ({placeholders}) ORDER BY id"
            );
            let mut params: Vec<rusqlite::types::Value> = Vec::with_capacity(refs.len() + 1);
            params.push(chat_id.into());
            for &r in refs {
                params.push(r.to_string().into());
            }
            let mut stmt = conn.prepare(&sql)?;
            let ops = stmt
                .query_map(params_from_iter(params), |r| {
                    let raw_payload: String = r.get("payload")?;
                    let payload = serde_json::from_str(&raw_payload).unwrap_or(Value::Null);
                    Ok(PendingOpRow {
                        id: r.get("id")?,
                        chat_id: r.get("chat_id")?,
                        target: r.get("target")?,
                        kind: r.get("kind")?,
                        payload,
                        timestamp: r.get("timestamp")?,
                    })
                })?
                .collect::<std::result::Result<Vec<_>, _>>()?;

            if !ops.is_empty() {
                let del_ph = vec!["?"; ops.len()].join(",");
                let del_sql = format!("DELETE FROM pending_ops WHERE id IN ({del_ph})");
                conn.execute(&del_sql, params_from_iter(ops.iter().map(|o| o.id)))?;
            }
            Ok(ops)
        })
    }

    // ------------------------------------------------------------------ omemo_store & omemo_devices
    pub fn omemo_get(&self, account_id: i64, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM omemo_store WHERE account_id = ?1 AND key = ?2",
                params![account_id, key],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn omemo_set(&self, account_id: i64, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO omemo_store (account_id, key, value) VALUES (?1, ?2, ?3) \
             ON CONFLICT(account_id, key) DO UPDATE SET value = excluded.value",
            params![account_id, key, value],
        )?;
        Ok(())
    }

    pub fn omemo_delete(&self, account_id: i64, key: &str) -> Result<bool> {
        let n = self.conn.execute(
            "DELETE FROM omemo_store WHERE account_id = ?1 AND key = ?2",
            params![account_id, key],
        )?;
        Ok(n > 0)
    }

    pub fn omemo_dump(&self, account_id: i64) -> Result<HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM omemo_store WHERE account_id = ?1")?;
        let rows = stmt.query_map([account_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut map = HashMap::new();
        for r in rows {
            let (k, v) = r?;
            map.insert(k, v);
        }
        Ok(map)
    }

    pub fn omemo_replace_all(&self, account_id: i64, data: &HashMap<String, String>) -> Result<()> {
        self.transaction(|conn| {
            conn.execute("DELETE FROM omemo_store WHERE account_id = ?1", [account_id])?;
            let mut stmt = conn.prepare(
                "INSERT INTO omemo_store (account_id, key, value) VALUES (?1, ?2, ?3)",
            )?;
            for (k, v) in data {
                stmt.execute(params![account_id, k, v])?;
            }
            Ok(())
        })
    }

    pub fn omemo_wipe(&self, account_id: i64) -> Result<()> {
        self.transaction(|conn| {
            conn.execute("DELETE FROM omemo_store WHERE account_id = ?1", [account_id])?;
            conn.execute("DELETE FROM omemo_devices WHERE account_id = ?1", [account_id])?;
            Ok(())
        })
    }

    pub fn omemo_upsert_device(
        &self,
        account_id: i64,
        jid: &str,
        device_id: i64,
        first_seen: i64,
        last_message: Option<i64>,
        verified_at: Option<i64>,
    ) -> Result<()> {
        let bare = bare_jid(jid);
        self.conn.execute(
            "INSERT INTO omemo_devices (account_id, jid, device_id, first_seen, last_message, verified_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(account_id, jid, device_id) DO UPDATE SET \
             last_message = COALESCE(excluded.last_message, omemo_devices.last_message), \
             verified_at = COALESCE(excluded.verified_at, omemo_devices.verified_at)",
            params![account_id, bare, device_id, first_seen, last_message, verified_at],
        )?;
        Ok(())
    }

    pub fn omemo_list_devices(&self, account_id: i64, jid: Option<&str>) -> Result<Vec<OmemoDeviceRow>> {
        if let Some(j) = jid {
            let bare = bare_jid(j);
            let mut stmt = self.conn.prepare(
                "SELECT * FROM omemo_devices WHERE account_id = ?1 AND jid = ?2 ORDER BY device_id",
            )?;
            let rows = stmt.query_map(params![account_id, bare], row_to_omemo_device)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT * FROM omemo_devices WHERE account_id = ?1 ORDER BY jid, device_id",
            )?;
            let rows = stmt.query_map([account_id], row_to_omemo_device)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        }
    }

    pub fn omemo_set_verified(
        &self,
        account_id: i64,
        jid: &str,
        device_id: i64,
        verified_at: Option<i64>,
    ) -> Result<()> {
        let bare = bare_jid(jid);
        self.conn.execute(
            "UPDATE omemo_devices SET verified_at = ?1 WHERE account_id = ?2 AND jid = ?3 AND device_id = ?4",
            params![verified_at, account_id, bare, device_id],
        )?;
        Ok(())
    }

    pub fn omemo_delete_devices_for_jid(&self, account_id: i64, jid: &str) -> Result<usize> {
        let bare = bare_jid(jid);
        Ok(self.conn.execute(
            "DELETE FROM omemo_devices WHERE account_id = ?1 AND jid = ?2",
            params![account_id, bare],
        )?)
    }

    pub fn omemo_distinct_jids(&self, account_id: i64) -> Result<HashSet<String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT DISTINCT jid FROM omemo_devices WHERE account_id = ?1")?;
        let rows = stmt.query_map([account_id], |r| r.get::<_, String>(0))?;
        let mut out = HashSet::new();
        for r in rows {
            out.insert(r?);
        }
        Ok(out)
    }

    // ------------------------------------------------------------------ pq_store & pq_devices
    pub fn pq_get(&self, account_id: i64, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM pq_store WHERE account_id = ?1 AND key = ?2",
                params![account_id, key],
                |r| r.get(0),
            )
            .optional()?)
    }

    pub fn pq_set(&self, account_id: i64, key: &str, value: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO pq_store (account_id, key, value) VALUES (?1, ?2, ?3) \
             ON CONFLICT(account_id, key) DO UPDATE SET value = excluded.value",
            params![account_id, key, value],
        )?;
        Ok(())
    }

    pub fn pq_delete(&self, account_id: i64, key: &str) -> Result<bool> {
        let n = self.conn.execute(
            "DELETE FROM pq_store WHERE account_id = ?1 AND key = ?2",
            params![account_id, key],
        )?;
        Ok(n > 0)
    }

    pub fn pq_clear_sessions(&self, account_id: i64) -> Result<usize> {
        Ok(self.conn.execute(
            "DELETE FROM pq_store WHERE account_id = ?1 AND key LIKE 'session:%'",
            [account_id],
        )?)
    }

    pub fn pq_count_sessions(&self, account_id: i64) -> Result<i64> {
        Ok(self.conn.query_row(
            "SELECT COUNT(*) FROM pq_store WHERE account_id = ?1 AND key LIKE 'session:%'",
            [account_id],
            |r| r.get(0),
        )?)
    }

    pub fn pq_load_sessions_for(
        &self,
        account_id: i64,
        targets: &[(&str, i64)],
    ) -> Result<HashMap<String, String>> {
        if targets.is_empty() {
            return Ok(HashMap::new());
        }
        let mut wanted = Vec::with_capacity(targets.len());
        let mut store_to_target = HashMap::with_capacity(targets.len());
        for &(jid, dev_id) in targets {
            let bare = bare_jid(jid);
            let target_key = format!("{bare}:{dev_id}");
            let store_key = format!("session:{bare}:{dev_id}");
            wanted.push(store_key.clone());
            store_to_target.insert(store_key, target_key);
        }
        let placeholders = vec!["?"; wanted.len()].join(",");
        let sql = format!(
            "SELECT key, value FROM pq_store WHERE account_id = ? AND key IN ({placeholders})"
        );
        let mut params: Vec<rusqlite::types::Value> = Vec::with_capacity(wanted.len() + 1);
        params.push(account_id.into());
        for k in wanted {
            params.push(k.into());
        }
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        let mut out = HashMap::new();
        for r in rows {
            let (sk, val) = r?;
            if let Some(tk) = store_to_target.get(&sk) {
                out.insert(tk.clone(), val);
            }
        }
        Ok(out)
    }

    pub fn pq_save_encrypted_state(
        &self,
        account_id: i64,
        updated_sessions: &HashMap<String, String>,
        identity_json: Option<&str>,
    ) -> Result<()> {
        if updated_sessions.is_empty() && identity_json.is_none() {
            return Ok(());
        }
        self.transaction(|conn| {
            let mut stmt = conn.prepare(
                "INSERT INTO pq_store (account_id, key, value) VALUES (?1, ?2, ?3) \
                 ON CONFLICT(account_id, key) DO UPDATE SET value = excluded.value",
            )?;
            if let Some(id_val) = identity_json {
                stmt.execute(params![account_id, "identity", id_val])?;
            }
            for (k, v) in updated_sessions {
                if let Some((jid, dev_str)) = k.rsplit_once(':')
                    && !jid.is_empty()
                    && let Ok(dev_id) = dev_str.parse::<i64>()
                {
                    let skey = format!("session:{}:{dev_id}", bare_jid(jid));
                    stmt.execute(params![account_id, skey, v])?;
                }
            }
            Ok(())
        })
    }

    pub fn pq_dump(&self, account_id: i64) -> Result<HashMap<String, String>> {
        let mut stmt = self
            .conn
            .prepare("SELECT key, value FROM pq_store WHERE account_id = ?1")?;
        let rows = stmt.query_map([account_id], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        let mut map = HashMap::new();
        for r in rows {
            let (k, v) = r?;
            map.insert(k, v);
        }
        Ok(map)
    }

    pub fn pq_replace_all(&self, account_id: i64, data: &HashMap<String, String>) -> Result<()> {
        self.transaction(|conn| {
            conn.execute("DELETE FROM pq_store WHERE account_id = ?1", [account_id])?;
            let mut stmt = conn.prepare(
                "INSERT INTO pq_store (account_id, key, value) VALUES (?1, ?2, ?3)",
            )?;
            for (k, v) in data {
                stmt.execute(params![account_id, k, v])?;
            }
            Ok(())
        })
    }

    pub fn pq_wipe(&self, account_id: i64) -> Result<()> {
        self.transaction(|conn| {
            conn.execute("DELETE FROM pq_store WHERE account_id = ?1", [account_id])?;
            conn.execute("DELETE FROM pq_devices WHERE account_id = ?1", [account_id])?;
            Ok(())
        })
    }

    pub fn pq_get_device(
        &self,
        account_id: i64,
        jid: &str,
        device_id: i64,
    ) -> Result<Option<PqDeviceRow>> {
        let bare = bare_jid(jid);
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM pq_devices WHERE account_id = ?1 AND jid = ?2 AND device_id = ?3",
                params![account_id, bare, device_id],
                row_to_pq_device,
            )
            .optional()?)
    }

    pub fn pq_list_devices(&self, account_id: i64, jid: Option<&str>) -> Result<Vec<PqDeviceRow>> {
        if let Some(j) = jid {
            let bare = bare_jid(j);
            let mut stmt = self.conn.prepare(
                "SELECT * FROM pq_devices WHERE account_id = ?1 AND jid = ?2 ORDER BY device_id",
            )?;
            let rows = stmt.query_map(params![account_id, bare], row_to_pq_device)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT * FROM pq_devices WHERE account_id = ?1 ORDER BY jid, device_id",
            )?;
            let rows = stmt.query_map([account_id], row_to_pq_device)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn pq_upsert_device(
        &self,
        account_id: i64,
        jid: &str,
        device_id: i64,
        label: Option<&str>,
        trust: Option<&str>,
        fingerprint: Option<&str>,
        active: Option<bool>,
        first_seen: Option<i64>,
        last_message: Option<i64>,
        verified_at: Option<i64>,
    ) -> Result<()> {
        let bare = bare_jid(jid);
        self.transaction(|conn| {
            let existing: Option<PqDeviceRow> = conn
                .query_row(
                    "SELECT * FROM pq_devices WHERE account_id = ?1 AND jid = ?2 AND device_id = ?3",
                    params![account_id, bare, device_id],
                    row_to_pq_device,
                )
                .optional()?;
            if let Some(cur) = existing {
                let new_label = label.unwrap_or(&cur.label);
                let new_trust = trust.unwrap_or(&cur.trust);
                let new_fp = fingerprint
                    .map(str::to_lowercase)
                    .unwrap_or(cur.fingerprint);
                let new_active = active.unwrap_or(cur.active);
                let new_first = match first_seen {
                    Some(fs) if cur.first_seen == 0 => fs,
                    _ => cur.first_seen,
                };
                let new_last = last_message.or(cur.last_message);
                let new_ver = verified_at.or(cur.verified_at);
                conn.execute(
                    "UPDATE pq_devices SET label = ?1, trust = ?2, fingerprint = ?3, active = ?4, \
                     first_seen = ?5, last_message = ?6, verified_at = ?7 \
                     WHERE account_id = ?8 AND jid = ?9 AND device_id = ?10",
                    params![
                        new_label,
                        new_trust,
                        new_fp,
                        i32::from(new_active),
                        new_first,
                        new_last,
                        new_ver,
                        account_id,
                        bare,
                        device_id
                    ],
                )?;
            } else {
                conn.execute(
                    "INSERT INTO pq_devices (account_id, jid, device_id, label, trust, fingerprint, \
                     active, first_seen, last_message, verified_at) \
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        account_id,
                        bare,
                        device_id,
                        label.unwrap_or(""),
                        trust.unwrap_or("undecided"),
                        fingerprint.map(str::to_lowercase).unwrap_or_default(),
                        i32::from(active.unwrap_or(true)),
                        first_seen.unwrap_or(0),
                        last_message,
                        verified_at
                    ],
                )?;
            }
            Ok(())
        })
    }

    pub fn pq_sync_active_devices(
        &self,
        account_id: i64,
        jid: &str,
        listed: &HashMap<i64, String>,
        now_ms_val: i64,
    ) -> Result<()> {
        let bare = bare_jid(jid);
        self.transaction(|conn| {
            let mut stmt = conn.prepare(
                "SELECT * FROM pq_devices WHERE account_id = ?1 AND jid = ?2",
            )?;
            let existing: HashMap<i64, PqDeviceRow> = stmt
                .query_map(params![account_id, bare], row_to_pq_device)?
                .collect::<std::result::Result<Vec<_>, _>>()?
                .into_iter()
                .map(|r| (r.device_id, r))
                .collect();

            for (&dev_id, label) in listed {
                if let Some(row) = existing.get(&dev_id) {
                    let new_label = if label.is_empty() { &row.label } else { label };
                    conn.execute(
                        "UPDATE pq_devices SET active = 1, label = ?1 WHERE account_id = ?2 AND jid = ?3 AND device_id = ?4",
                        params![new_label, account_id, bare, dev_id],
                    )?;
                } else {
                    conn.execute(
                        "INSERT INTO pq_devices (account_id, jid, device_id, label, trust, fingerprint, active, first_seen) \
                         VALUES (?1, ?2, ?3, ?4, 'undecided', '', 1, ?5)",
                        params![account_id, bare, dev_id, label, now_ms_val],
                    )?;
                }
            }
            for &dev_id in existing.keys() {
                if !listed.contains_key(&dev_id) {
                    conn.execute(
                        "UPDATE pq_devices SET active = 0 WHERE account_id = ?1 AND jid = ?2 AND device_id = ?3",
                        params![account_id, bare, dev_id],
                    )?;
                }
            }
            Ok(())
        })
    }

    pub fn pq_set_trust(
        &self,
        account_id: i64,
        jid: &str,
        device_id: i64,
        trust: &str,
        verified_at: Option<i64>,
    ) -> Result<()> {
        let bare = bare_jid(jid);
        if let Some(ver) = verified_at {
            self.conn.execute(
                "UPDATE pq_devices SET trust = ?1, verified_at = ?2 WHERE account_id = ?3 AND jid = ?4 AND device_id = ?5",
                params![trust, ver, account_id, bare, device_id],
            )?;
        } else {
            self.conn.execute(
                "UPDATE pq_devices SET trust = ?1 WHERE account_id = ?2 AND jid = ?3 AND device_id = ?4",
                params![trust, account_id, bare, device_id],
            )?;
        }
        Ok(())
    }

    pub fn pq_forget_contact(&self, account_id: i64, jid: &str) -> Result<usize> {
        let bare = bare_jid(jid);
        let sess_prefix = format!("session:{bare}:%");
        let bundle_prefix = format!("bundle:{bare}:%");
        let dlist_key = format!("device_list:{bare}");
        self.transaction(|conn| {
            let c1 = conn.execute(
                "DELETE FROM pq_store WHERE account_id = ?1 AND (key LIKE ?2 OR key LIKE ?3 OR key = ?4)",
                params![account_id, sess_prefix, bundle_prefix, dlist_key],
            )?;
            let c2 = conn.execute(
                "DELETE FROM pq_devices WHERE account_id = ?1 AND jid = ?2",
                params![account_id, bare],
            )?;
            Ok(c1 + c2)
        })
    }

    // ------------------------------------------------------------------ pgp_keys
    pub fn pgp_upsert_key(&self, key: &PgpKeyRow) -> Result<()> {
        let bare = bare_jid(&key.jid);
        self.conn.execute(
            "INSERT INTO pgp_keys (account_id, jid, fingerprint, trust, announced, first_seen, last_seen) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(account_id, jid, fingerprint) DO UPDATE SET \
             trust = excluded.trust, announced = excluded.announced, last_seen = excluded.last_seen",
            params![
                key.account_id,
                bare,
                key.fingerprint,
                key.trust,
                i32::from(key.announced),
                key.first_seen,
                key.last_seen
            ],
        )?;
        Ok(())
    }

    pub fn pgp_list_keys(&self, account_id: i64, jid: Option<&str>) -> Result<Vec<PgpKeyRow>> {
        if let Some(j) = jid {
            let bare = bare_jid(j);
            let mut stmt = self.conn.prepare(
                "SELECT * FROM pgp_keys WHERE account_id = ?1 AND jid = ?2 ORDER BY first_seen",
            )?;
            let rows = stmt.query_map(params![account_id, bare], row_to_pgp_key)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        } else {
            let mut stmt = self.conn.prepare(
                "SELECT * FROM pgp_keys WHERE account_id = ?1 ORDER BY jid, first_seen",
            )?;
            let rows = stmt.query_map([account_id], row_to_pgp_key)?;
            rows.collect::<std::result::Result<Vec<_>, _>>()
                .map_err(Into::into)
        }
    }

    pub fn pgp_set_trust(
        &self,
        account_id: i64,
        jid: &str,
        fingerprint: &str,
        trust: &str,
    ) -> Result<()> {
        let bare = bare_jid(jid);
        self.conn.execute(
            "UPDATE pgp_keys SET trust = ?1 WHERE account_id = ?2 AND jid = ?3 AND fingerprint = ?4",
            params![trust, account_id, bare, fingerprint],
        )?;
        Ok(())
    }

    pub fn pgp_delete_keys_for_jid(&self, account_id: i64, jid: &str) -> Result<usize> {
        let bare = bare_jid(jid);
        Ok(self.conn.execute(
            "DELETE FROM pgp_keys WHERE account_id = ?1 AND jid = ?2",
            params![account_id, bare],
        )?)
    }

    // ------------------------------------------------------------------ occupants & caps
    pub fn upsert_occupant(&self, occ: &OccupantRow) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO occupants (chat_id, occupant_id, nick, real_jid, last_seen) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![occ.chat_id, occ.occupant_id, occ.nick, occ.real_jid, occ.last_seen],
        )?;
        Ok(())
    }

    pub fn get_occupant(&self, chat_id: i64, occupant_id: &str) -> Result<Option<OccupantRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM occupants WHERE chat_id = ?1 AND occupant_id = ?2",
                params![chat_id, occupant_id],
                |r| {
                    Ok(OccupantRow {
                        chat_id: r.get("chat_id")?,
                        occupant_id: r.get("occupant_id")?,
                        nick: r.get("nick")?,
                        real_jid: r.get("real_jid")?,
                        last_seen: r.get("last_seen")?,
                    })
                },
            )
            .optional()?)
    }

    pub fn list_occupants(&self, chat_id: i64) -> Result<Vec<OccupantRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM occupants WHERE chat_id = ?1 ORDER BY nick")?;
        let rows = stmt.query_map([chat_id], |r| {
            Ok(OccupantRow {
                chat_id: r.get("chat_id")?,
                occupant_id: r.get("occupant_id")?,
                nick: r.get("nick")?,
                real_jid: r.get("real_jid")?,
                last_seen: r.get("last_seen")?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn get_caps(&self, node: &str) -> Result<Option<CapsRow>> {
        Ok(self
            .conn
            .query_row("SELECT * FROM caps WHERE node = ?1", [node], |r| {
                let id_raw: String = r.get("identities")?;
                let feat_raw: String = r.get("features")?;
                let forms_raw: String = r.get("forms")?;
                Ok(CapsRow {
                    node: r.get("node")?,
                    identities: serde_json::from_str(&id_raw).unwrap_or(Value::Array(Vec::new())),
                    features: serde_json::from_str(&feat_raw).unwrap_or_default(),
                    forms: serde_json::from_str(&forms_raw).unwrap_or(Value::Array(Vec::new())),
                    fetched_at: r.get("fetched_at")?,
                })
            })
            .optional()?)
    }

    pub fn upsert_caps(&self, caps: &CapsRow) -> Result<()> {
        let id_json = serde_json::to_string(&caps.identities)?;
        let feat_json = serde_json::to_string(&caps.features)?;
        let forms_json = serde_json::to_string(&caps.forms)?;
        self.conn.execute(
            "INSERT OR REPLACE INTO caps (node, identities, features, forms, fetched_at) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![caps.node, id_json, feat_json, forms_json, caps.fetched_at],
        )?;
        Ok(())
    }

    // ------------------------------------------------------------------ FTS5 search
    pub fn search_messages_text(
        &self,
        query_text: &str,
        chat_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let q = parse_search_query(query_text);
        self.search_messages(&q, chat_id, limit)
    }

    pub fn search_messages(
        &self,
        q: &SearchQuery,
        chat_id: Option<i64>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        if q.is_empty() {
            return Ok(Vec::new());
        }
        let (sql, params) = build_search_sql(q, chat_id, limit);
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(params_from_iter(params), |r| {
            Ok(SearchHit {
                message_id: r.get("id")?,
                chat_id: r.get("chat_id")?,
                sender: r.get("sender")?,
                direction: r.get("direction")?,
                timestamp: r.get("timestamp")?,
                body: r.get("body")?,
                is_markdown: r.get::<_, i64>("is_markdown")? != 0,
                snippet: r.get("snippet")?,
                chat_name: r.get("chat_name")?,
                chat_jid: r.get("chat_jid")?,
                chat_type: r.get("chat_type")?,
                account_id: r.get("account_id")?,
            })
        })?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    // ------------------------------------------------------------------ requests (kv)
    pub fn load_requests(&self, account_id: Option<i64>) -> Result<Vec<RequestRow>> {
        let mut out = Vec::new();
        if let Some(aid) = account_id {
            if let Some(raw) = self.kv_get(&format!("requests:{aid}"))?
                && let Ok(items) = serde_json::from_str::<Vec<RequestRow>>(&raw)
            {
                out.extend(items);
            }
        } else {
            for (_k, raw) in self.kv_list_prefix("requests:")? {
                if let Ok(items) = serde_json::from_str::<Vec<RequestRow>>(&raw) {
                    out.extend(items);
                }
            }
        }
        Ok(out)
    }

    pub fn save_requests(&self, account_id: i64, requests: &[RequestRow]) -> Result<()> {
        let filtered: Vec<&RequestRow> = requests
            .iter()
            .filter(|r| r.account_id == account_id)
            .collect();
        let json = serde_json::to_string(&filtered)?;
        self.kv_set(&format!("requests:{account_id}"), &json)
    }

    pub fn delete_requests_for_account(&self, account_id: i64) -> Result<bool> {
        self.kv_delete(&format!("requests:{account_id}"))
    }

    // ------------------------------------------------------------------ matrix
    pub fn list_messages_in_thread(
        &self,
        chat_id: i64,
        thread_root_id: &str,
        limit: usize,
    ) -> Result<Vec<MessageRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM messages WHERE chat_id = ?1 AND (thread_root_id = ?2 OR stanza_id = ?2 OR msg_id = ?2) \
             ORDER BY timestamp ASC, id ASC LIMIT ?3",
        )?;
        let rows = stmt.query_map(params![chat_id, thread_root_id, limit as i64], row_to_message)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn update_message_sent_ids(
        &self,
        message_id: i64,
        stanza_id: &str,
        encryption: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE messages SET stanza_id = ?1, msg_id = ?1, encryption = ?2 WHERE id = ?3",
            params![stanza_id, encryption, message_id],
        )?;
        Ok(())
    }

    pub fn upsert_matrix_room(&self, room: &MatrixRoomRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO matrix_rooms (account_id, room_id, canonical_alias, room_version, room_type, \
             is_direct, prev_batch, encrypted, encryption_algo, rotation_ms, rotation_msgs, join_rule, \
             history_visibility, power_levels_json, tombstone_room_id, \
             pinned_event_ids_json, fully_read_event_id, marked_unread, guest_access, \
             server_acl_json, alt_aliases_json, predecessor_room_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22) \
             ON CONFLICT(account_id, room_id) DO UPDATE SET \
             canonical_alias = excluded.canonical_alias, \
             room_version = excluded.room_version, \
             room_type = excluded.room_type, \
             is_direct = excluded.is_direct, \
             prev_batch = CASE WHEN excluded.prev_batch != '' THEN excluded.prev_batch ELSE matrix_rooms.prev_batch END, \
             encrypted = MAX(matrix_rooms.encrypted, excluded.encrypted), \
             encryption_algo = CASE WHEN matrix_rooms.encrypted = 1 AND matrix_rooms.encryption_algo != '' THEN matrix_rooms.encryption_algo ELSE excluded.encryption_algo END, \
             rotation_ms = excluded.rotation_ms, \
             rotation_msgs = excluded.rotation_msgs, \
             join_rule = excluded.join_rule, \
             history_visibility = excluded.history_visibility, \
             power_levels_json = excluded.power_levels_json, \
             tombstone_room_id = excluded.tombstone_room_id, \
             pinned_event_ids_json = excluded.pinned_event_ids_json, \
             fully_read_event_id = excluded.fully_read_event_id, \
             marked_unread = excluded.marked_unread, \
             guest_access = excluded.guest_access, \
             server_acl_json = excluded.server_acl_json, \
             alt_aliases_json = excluded.alt_aliases_json, \
             predecessor_room_id = excluded.predecessor_room_id",
            params![
                room.account_id,
                room.room_id,
                room.canonical_alias,
                room.room_version,
                room.room_type,
                i32::from(room.is_direct),
                room.prev_batch,
                i32::from(room.encrypted),
                room.encryption_algo,
                room.rotation_ms,
                room.rotation_msgs,
                room.join_rule,
                room.history_visibility,
                room.power_levels_json,
                room.tombstone_room_id,
                room.pinned_event_ids_json,
                room.fully_read_event_id,
                i32::from(room.marked_unread),
                room.guest_access,
                room.server_acl_json,
                room.alt_aliases_json,
                room.predecessor_room_id,
            ],
        )?;
        Ok(())
    }

    pub fn get_matrix_room(&self, account_id: i64, room_id: &str) -> Result<Option<MatrixRoomRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM matrix_rooms WHERE account_id = ?1 AND room_id = ?2",
                params![account_id, room_id],
                row_to_matrix_room,
            )
            .optional()?)
    }

    pub fn list_matrix_rooms(&self, account_id: i64) -> Result<Vec<MatrixRoomRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM matrix_rooms WHERE account_id = ?1 ORDER BY room_id")?;
        let rows = stmt.query_map([account_id], row_to_matrix_room)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn delete_matrix_room(&self, account_id: i64, room_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM matrix_rooms WHERE account_id = ?1 AND room_id = ?2",
            params![account_id, room_id],
        )?;
        Ok(())
    }

    pub fn upsert_matrix_space_child(&self, child: &MatrixSpaceChildRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO matrix_space_children (account_id, space_id, child_room_id, order_key, suggested) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(account_id, space_id, child_room_id) DO UPDATE SET \
             order_key = excluded.order_key, suggested = excluded.suggested",
            params![
                child.account_id,
                child.space_id,
                child.child_room_id,
                child.order_key,
                i32::from(child.suggested),
            ],
        )?;
        Ok(())
    }

    pub fn list_matrix_space_children(
        &self,
        account_id: i64,
        space_id: &str,
    ) -> Result<Vec<MatrixSpaceChildRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM matrix_space_children WHERE account_id = ?1 AND space_id = ?2 \
             ORDER BY order_key, child_room_id",
        )?;
        let rows = stmt.query_map(params![account_id, space_id], row_to_matrix_space_child)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn delete_matrix_space_children(&self, account_id: i64, space_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM matrix_space_children WHERE account_id = ?1 AND space_id = ?2",
            params![account_id, space_id],
        )?;
        Ok(())
    }

    pub fn get_matrix_crypto_account(
        &self,
        account_id: i64,
    ) -> Result<Option<MatrixCryptoAccountRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM matrix_crypto_account WHERE account_id = ?1",
                [account_id],
                row_to_matrix_crypto_account,
            )
            .optional()?)
    }

    pub fn upsert_matrix_crypto_account(&self, row: &MatrixCryptoAccountRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO matrix_crypto_account (account_id, device_id, olm_account_pickle, \
             cross_signing_json, backup_version, backup_key_b64, ssss_default_key_id) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(account_id) DO UPDATE SET \
             device_id = excluded.device_id, \
             olm_account_pickle = excluded.olm_account_pickle, \
             cross_signing_json = excluded.cross_signing_json, \
             backup_version = excluded.backup_version, \
             backup_key_b64 = excluded.backup_key_b64, \
             ssss_default_key_id = excluded.ssss_default_key_id",
            params![
                row.account_id,
                row.device_id,
                row.olm_account_pickle,
                row.cross_signing_json,
                row.backup_version,
                row.backup_key_b64,
                row.ssss_default_key_id,
            ],
        )?;
        Ok(())
    }

    pub fn upsert_matrix_device(&self, row: &MatrixDeviceRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO matrix_devices (account_id, user_id, device_id, display_name, curve25519_key, \
             ed25519_key, trust, algorithms_json, signatures_json, deleted) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10) \
             ON CONFLICT(account_id, user_id, device_id) DO UPDATE SET \
             display_name = excluded.display_name, \
             curve25519_key = excluded.curve25519_key, \
             ed25519_key = excluded.ed25519_key, \
             trust = excluded.trust, \
             algorithms_json = excluded.algorithms_json, \
             signatures_json = excluded.signatures_json, \
             deleted = excluded.deleted",
            params![
                row.account_id,
                row.user_id,
                row.device_id,
                row.display_name,
                row.curve25519_key,
                row.ed25519_key,
                row.trust,
                row.algorithms_json,
                row.signatures_json,
                i32::from(row.deleted),
            ],
        )?;
        Ok(())
    }

    pub fn get_matrix_device(
        &self,
        account_id: i64,
        user_id: &str,
        device_id: &str,
    ) -> Result<Option<MatrixDeviceRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM matrix_devices WHERE account_id = ?1 AND user_id = ?2 AND device_id = ?3",
                params![account_id, user_id, device_id],
                row_to_matrix_device,
            )
            .optional()?)
    }

    pub fn list_matrix_devices(
        &self,
        account_id: i64,
        user_id: &str,
    ) -> Result<Vec<MatrixDeviceRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM matrix_devices WHERE account_id = ?1 AND user_id = ?2 AND deleted = 0 \
             ORDER BY device_id",
        )?;
        let rows = stmt.query_map(params![account_id, user_id], row_to_matrix_device)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn mark_matrix_device_deleted(
        &self,
        account_id: i64,
        user_id: &str,
        device_id: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE matrix_devices SET deleted = 1 WHERE account_id = ?1 AND user_id = ?2 AND device_id = ?3",
            params![account_id, user_id, device_id],
        )?;
        Ok(())
    }

    pub fn upsert_matrix_olm_session(&self, row: &MatrixOlmSessionRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO matrix_olm_sessions (account_id, sender_key, session_id, pickle, created_at, last_used) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(account_id, sender_key, session_id) DO UPDATE SET \
             pickle = excluded.pickle, last_used = excluded.last_used",
            params![
                row.account_id,
                row.sender_key,
                row.session_id,
                row.pickle,
                row.created_at,
                row.last_used,
            ],
        )?;
        Ok(())
    }

    pub fn list_matrix_olm_sessions(
        &self,
        account_id: i64,
        sender_key: &str,
    ) -> Result<Vec<MatrixOlmSessionRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM matrix_olm_sessions WHERE account_id = ?1 AND sender_key = ?2 \
             ORDER BY last_used DESC",
        )?;
        let rows = stmt.query_map(params![account_id, sender_key], row_to_matrix_olm_session)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn upsert_matrix_megolm_inbound(&self, row: &MatrixMegolmInboundRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO matrix_megolm_inbound (account_id, room_id, sender_key, session_id, pickle, \
             forwarding_chain_json, backed_up) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(account_id, room_id, sender_key, session_id) DO UPDATE SET \
             pickle = excluded.pickle, \
             forwarding_chain_json = excluded.forwarding_chain_json, \
             backed_up = MAX(matrix_megolm_inbound.backed_up, excluded.backed_up)",
            params![
                row.account_id,
                row.room_id,
                row.sender_key,
                row.session_id,
                row.pickle,
                row.forwarding_chain_json,
                i32::from(row.backed_up),
            ],
        )?;
        Ok(())
    }

    pub fn get_matrix_megolm_inbound(
        &self,
        account_id: i64,
        room_id: &str,
        sender_key: &str,
        session_id: &str,
    ) -> Result<Option<MatrixMegolmInboundRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM matrix_megolm_inbound \
                 WHERE account_id = ?1 AND room_id = ?2 AND sender_key = ?3 AND session_id = ?4",
                params![account_id, room_id, sender_key, session_id],
                row_to_matrix_megolm_inbound,
            )
            .optional()?)
    }

    pub fn list_unbacked_up_megolm_inbound(
        &self,
        account_id: i64,
    ) -> Result<Vec<MatrixMegolmInboundRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM matrix_megolm_inbound WHERE account_id = ?1 AND backed_up = 0",
        )?;
        let rows = stmt.query_map([account_id], row_to_matrix_megolm_inbound)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn mark_megolm_inbound_backed_up(
        &self,
        account_id: i64,
        room_id: &str,
        sender_key: &str,
        session_id: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE matrix_megolm_inbound SET backed_up = 1 \
             WHERE account_id = ?1 AND room_id = ?2 AND sender_key = ?3 AND session_id = ?4",
            params![account_id, room_id, sender_key, session_id],
        )?;
        Ok(())
    }

    pub fn upsert_matrix_megolm_outbound(&self, row: &MatrixMegolmOutboundRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO matrix_megolm_outbound (account_id, room_id, session_id, pickle, \
             created_at, message_count, shared_devices_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7) \
             ON CONFLICT(account_id, room_id) DO UPDATE SET \
             session_id = excluded.session_id, \
             pickle = excluded.pickle, \
             created_at = excluded.created_at, \
             message_count = excluded.message_count, \
             shared_devices_json = excluded.shared_devices_json",
            params![
                row.account_id,
                row.room_id,
                row.session_id,
                row.pickle,
                row.created_at,
                row.message_count,
                row.shared_devices_json,
            ],
        )?;
        Ok(())
    }

    pub fn get_matrix_megolm_outbound(
        &self,
        account_id: i64,
        room_id: &str,
    ) -> Result<Option<MatrixMegolmOutboundRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM matrix_megolm_outbound WHERE account_id = ?1 AND room_id = ?2",
                params![account_id, room_id],
                row_to_matrix_megolm_outbound,
            )
            .optional()?)
    }

    pub fn delete_matrix_megolm_outbound(&self, account_id: i64, room_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM matrix_megolm_outbound WHERE account_id = ?1 AND room_id = ?2",
            params![account_id, room_id],
        )?;
        Ok(())
    }

    pub fn upsert_matrix_account_data(&self, row: &MatrixAccountDataRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO matrix_account_data (account_id, room_id, event_type, content_json) \
             VALUES (?1, ?2, ?3, ?4) \
             ON CONFLICT(account_id, room_id, event_type) DO UPDATE SET \
             content_json = excluded.content_json",
            params![row.account_id, row.room_id, row.event_type, row.content_json],
        )?;
        Ok(())
    }

    pub fn get_matrix_account_data(
        &self,
        account_id: i64,
        room_id: &str,
        event_type: &str,
    ) -> Result<Option<MatrixAccountDataRow>> {
        Ok(self
            .conn
            .query_row(
                "SELECT * FROM matrix_account_data WHERE account_id = ?1 AND room_id = ?2 AND event_type = ?3",
                params![account_id, room_id, event_type],
                row_to_matrix_account_data,
            )
            .optional()?)
    }

    pub fn set_matrix_room_pinned_events(
        &self,
        account_id: i64,
        room_id: &str,
        pinned_event_ids_json: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE matrix_rooms SET pinned_event_ids_json = ?3 \
             WHERE account_id = ?1 AND room_id = ?2",
            params![account_id, room_id, pinned_event_ids_json],
        )?;
        Ok(())
    }

    pub fn set_matrix_room_fully_read(
        &self,
        account_id: i64,
        room_id: &str,
        fully_read_event_id: &str,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE matrix_rooms SET fully_read_event_id = ?3 \
             WHERE account_id = ?1 AND room_id = ?2",
            params![account_id, room_id, fully_read_event_id],
        )?;
        Ok(())
    }

    pub fn set_matrix_room_marked_unread(
        &self,
        account_id: i64,
        room_id: &str,
        marked_unread: bool,
    ) -> Result<()> {
        self.conn.execute(
            "UPDATE matrix_rooms SET marked_unread = ?3 \
             WHERE account_id = ?1 AND room_id = ?2",
            params![account_id, room_id, i32::from(marked_unread)],
        )?;
        Ok(())
    }

    pub fn upsert_matrix_read_receipt(&self, receipt: &MatrixReadReceiptRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO matrix_read_receipts \
             (chat_id, user_id, thread_id, event_id, receipt_type, timestamp) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT(chat_id, user_id, thread_id) DO UPDATE SET \
             event_id = excluded.event_id, \
             receipt_type = excluded.receipt_type, \
             timestamp = excluded.timestamp",
            params![
                receipt.chat_id,
                receipt.user_id,
                receipt.thread_id,
                receipt.event_id,
                receipt.receipt_type,
                receipt.timestamp,
            ],
        )?;
        Ok(())
    }

    pub fn list_matrix_read_receipts(&self, chat_id: i64) -> Result<Vec<MatrixReadReceiptRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM matrix_read_receipts WHERE chat_id = ?1 ORDER BY timestamp DESC",
        )?;
        let rows = stmt.query_map([chat_id], row_to_matrix_read_receipt)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn list_matrix_read_receipts_for_event(
        &self,
        chat_id: i64,
        event_id: &str,
    ) -> Result<Vec<MatrixReadReceiptRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM matrix_read_receipts WHERE chat_id = ?1 AND event_id = ?2 ORDER BY timestamp DESC",
        )?;
        let rows = stmt.query_map(params![chat_id, event_id], row_to_matrix_read_receipt)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn delete_matrix_read_receipt(
        &self,
        chat_id: i64,
        user_id: &str,
        thread_id: &str,
    ) -> Result<()> {
        self.conn.execute(
            "DELETE FROM matrix_read_receipts WHERE chat_id = ?1 AND user_id = ?2 AND thread_id = ?3",
            params![chat_id, user_id, thread_id],
        )?;
        Ok(())
    }

    pub fn upsert_matrix_poll_vote(&self, vote: &MatrixPollVoteRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO matrix_poll_votes \
             (chat_id, poll_event_id, sender, answers_json, timestamp) \
             VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT(chat_id, poll_event_id, sender) DO UPDATE SET \
             answers_json = excluded.answers_json, \
             timestamp = excluded.timestamp",
            params![
                vote.chat_id,
                vote.poll_event_id,
                vote.sender,
                vote.answers_json,
                vote.timestamp,
            ],
        )?;
        Ok(())
    }

    pub fn list_matrix_poll_votes(
        &self,
        chat_id: i64,
        poll_event_id: &str,
    ) -> Result<Vec<MatrixPollVoteRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM matrix_poll_votes WHERE chat_id = ?1 AND poll_event_id = ?2 ORDER BY timestamp",
        )?;
        let rows = stmt.query_map(params![chat_id, poll_event_id], row_to_matrix_poll_vote)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn delete_matrix_poll_votes(&self, chat_id: i64, poll_event_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM matrix_poll_votes WHERE chat_id = ?1 AND poll_event_id = ?2",
            params![chat_id, poll_event_id],
        )?;
        Ok(())
    }

    pub fn insert_matrix_utd_event(&self, event: &MatrixUtdEventRow) -> Result<()> {
        self.conn.execute(
            "INSERT OR REPLACE INTO matrix_utd_events \
             (chat_id, event_id, session_id, sender_key, raw_event_json) \
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                event.chat_id,
                event.event_id,
                event.session_id,
                event.sender_key,
                event.raw_event_json,
            ],
        )?;
        Ok(())
    }

    pub fn list_matrix_utd_events_by_session(
        &self,
        chat_id: i64,
        session_id: &str,
    ) -> Result<Vec<MatrixUtdEventRow>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM matrix_utd_events WHERE chat_id = ?1 AND session_id = ?2",
        )?;
        let rows = stmt.query_map(params![chat_id, session_id], row_to_matrix_utd_event)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn list_matrix_utd_events_for_chat(&self, chat_id: i64) -> Result<Vec<MatrixUtdEventRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM matrix_utd_events WHERE chat_id = ?1")?;
        let rows = stmt.query_map([chat_id], row_to_matrix_utd_event)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn delete_matrix_utd_event(&self, chat_id: i64, event_id: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM matrix_utd_events WHERE chat_id = ?1 AND event_id = ?2",
            params![chat_id, event_id],
        )?;
        Ok(())
    }

    pub fn upsert_matrix_widget(&self, widget: &MatrixWidgetRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO matrix_widgets \
             (chat_id, state_key, widget_id, widget_type, name, url, creator, raw_json) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) \
             ON CONFLICT(chat_id, state_key) DO UPDATE SET \
             widget_id = excluded.widget_id, \
             widget_type = excluded.widget_type, \
             name = excluded.name, \
             url = excluded.url, \
             creator = excluded.creator, \
             raw_json = excluded.raw_json",
            params![
                widget.chat_id,
                widget.state_key,
                widget.widget_id,
                widget.widget_type,
                widget.name,
                widget.url,
                widget.creator,
                widget.raw_json,
            ],
        )?;
        Ok(())
    }

    pub fn list_matrix_widgets(&self, chat_id: i64) -> Result<Vec<MatrixWidgetRow>> {
        let mut stmt = self
            .conn
            .prepare("SELECT * FROM matrix_widgets WHERE chat_id = ?1 ORDER BY state_key")?;
        let rows = stmt.query_map([chat_id], row_to_matrix_widget)?;
        rows.collect::<std::result::Result<Vec<_>, _>>()
            .map_err(Into::into)
    }

    pub fn delete_matrix_widget(&self, chat_id: i64, state_key: &str) -> Result<()> {
        self.conn.execute(
            "DELETE FROM matrix_widgets WHERE chat_id = ?1 AND state_key = ?2",
            params![chat_id, state_key],
        )?;
        Ok(())
    }
}

/// Load scheduled messages from `scheduled.json`.
pub fn load_scheduled(path: &Path) -> Vec<ScheduledRow> {
    let list: Vec<ScheduledRow> = read_json_or_default(path, Vec::new());
    list.into_iter()
        .filter(|s| !s.id.is_empty() && !s.text.is_empty())
        .collect()
}

/// Persist scheduled messages to `scheduled.json` atomically with `0o600` permissions.
pub fn save_scheduled(path: &Path, items: &[ScheduledRow]) -> Result<()> {
    write_json_atomic(path, items, 0o600)
}

fn collect_attachment_paths(
    conn: &Connection,
    sql: &str,
    id: i64,
) -> Result<Vec<String>> {
    let mut stmt = conn.prepare(sql)?;
    let mut out = Vec::new();
    let rows = stmt.query_map([id], |r| {
        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
    })?;
    for r in rows {
        let (lp, th) = r?;
        if !lp.is_empty() {
            out.push(lp);
        }
        if !th.is_empty() {
            out.push(th);
        }
    }
    Ok(out)
}

fn message_attachment_paths(conn: &Connection, message_id: i64) -> Result<Vec<String>> {
    collect_attachment_paths(
        conn,
        "SELECT local_path, thumbnail FROM attachments WHERE message_id = ?1",
        message_id,
    )
}

fn chat_attachment_paths(conn: &Connection, chat_id: i64) -> Result<Vec<String>> {
    collect_attachment_paths(
        conn,
        "SELECT a.local_path, a.thumbnail FROM attachments a \
         JOIN messages m ON m.id = a.message_id WHERE m.chat_id = ?1",
        chat_id,
    )
}

fn row_to_account(r: &Row<'_>) -> rusqlite::Result<AccountRow> {
    let raw_opts: String = r.get("options")?;
    let options = serde_json::from_str(&raw_opts).unwrap_or_else(|_| Value::Object(Default::default()));
    let proto_str: String = r.get("protocol").unwrap_or_else(|_| "xmpp".to_string());
    Ok(AccountRow {
        id: r.get("id")?,
        jid: r.get("jid")?,
        resource: r.get("resource")?,
        enabled: r.get::<_, i64>("enabled")? != 0,
        color: r.get("color")?,
        label: r.get("label")?,
        position: r.get("position")?,
        options,
        created_at: r.get("created_at")?,
        protocol: Protocol::from_db(&proto_str),
        homeserver_url: r.get("homeserver_url").unwrap_or_default(),
        matrix_device_id: r.get("matrix_device_id").unwrap_or_default(),
        sync_token: r.get("sync_token").unwrap_or_default(),
        sliding_sync_pos: r.get("sliding_sync_pos").unwrap_or_default(),
    })
}

fn row_to_contact(r: &Row<'_>) -> rusqlite::Result<ContactRow> {
    let raw_groups: String = r.get("groups")?;
    let groups: Vec<String> = serde_json::from_str(&raw_groups).unwrap_or_default();
    Ok(ContactRow {
        id: r.get("id")?,
        account_id: r.get("account_id")?,
        jid: r.get("jid")?,
        name: r.get("name")?,
        nickname: r.get("nickname")?,
        pep_nick: r.get("pep_nick")?,
        groups,
        subscription: r.get("subscription")?,
        ask: r.get("ask")?,
        in_roster: r.get::<_, i64>("in_roster")? != 0,
        avatar_hash: r.get("avatar_hash")?,
        blocked: r.get::<_, i64>("blocked")? != 0,
        is_gateway: r.get::<_, i64>("is_gateway")? != 0,
        last_seen: r.get("last_seen")?,
    })
}

fn row_to_chat(r: &Row<'_>) -> rusqlite::Result<ChatRow> {
    let raw_opts: String = r.get("options")?;
    let options = serde_json::from_str(&raw_opts).unwrap_or_else(|_| Value::Object(Default::default()));
    Ok(ChatRow {
        id: r.get("id")?,
        account_id: r.get("account_id")?,
        jid: r.get("jid")?,
        chat_type: r.get("type")?,
        name: r.get("name")?,
        pinned: r.get::<_, i64>("pinned")? != 0,
        muted_until: r.get("muted_until")?,
        archived: r.get::<_, i64>("archived")? != 0,
        open: r.get::<_, i64>("open")? != 0,
        is_request: r.get::<_, i64>("is_request")? != 0,
        draft: r.get("draft")?,
        last_read_id: r.get("last_read_id")?,
        last_activity: r.get("last_activity")?,
        unread: r.get("unread")?,
        mentions: r.get("mentions")?,
        folder: r.get("folder")?,
        encryption: r.get("encryption")?,
        notify: r.get("notify")?,
        options,
    })
}

fn row_to_message(r: &Row<'_>) -> rusqlite::Result<MessageRow> {
    let raw_extra: String = r.get("extra")?;
    let extra = serde_json::from_str(&raw_extra).unwrap_or_else(|_| Value::Object(Default::default()));
    Ok(MessageRow {
        id: r.get("id")?,
        chat_id: r.get("chat_id")?,
        stanza_id: r.get("stanza_id")?,
        origin_id: r.get("origin_id")?,
        msg_id: r.get("msg_id")?,
        sender: r.get("sender")?,
        sender_jid: r.get("sender_jid")?,
        occupant_id: r.get("occupant_id")?,
        direction: r.get("direction")?,
        timestamp: r.get("timestamp")?,
        body: r.get("body")?,
        is_markdown: r.get::<_, i64>("is_markdown")? != 0,
        kind: r.get("kind")?,
        encryption: r.get("encryption")?,
        sender_device: r.get("sender_device")?,
        trust_at_receipt: r.get("trust_at_receipt")?,
        edited: r.get::<_, i64>("edited")? != 0,
        retracted: r.get("retracted")?,
        reply_to: r.get("reply_to")?,
        reply_to_jid: r.get("reply_to_jid")?,
        status: r.get("status")?,
        error: r.get("error")?,
        extra,
        thread_root_id: r.get("thread_root_id").unwrap_or_default(),
    })
}

fn row_to_attachment(r: &Row<'_>) -> rusqlite::Result<AttachmentRow> {
    Ok(AttachmentRow {
        id: r.get("id")?,
        message_id: r.get("message_id")?,
        url: r.get("url")?,
        aes_key: r.get("aes_key")?,
        aes_iv: r.get("aes_iv")?,
        name: r.get("name")?,
        mime: r.get("mime")?,
        size: r.get("size")?,
        width: r.get("width")?,
        height: r.get("height")?,
        duration: r.get("duration")?,
        sha256: r.get("sha256")?,
        local_path: r.get("local_path")?,
        thumbnail: r.get("thumbnail")?,
        state: r.get("state")?,
    })
}

fn row_to_omemo_device(r: &Row<'_>) -> rusqlite::Result<OmemoDeviceRow> {
    Ok(OmemoDeviceRow {
        account_id: r.get("account_id")?,
        jid: r.get("jid")?,
        device_id: r.get("device_id")?,
        first_seen: r.get("first_seen")?,
        last_message: r.get("last_message")?,
        verified_at: r.get("verified_at")?,
    })
}

fn row_to_pq_device(r: &Row<'_>) -> rusqlite::Result<PqDeviceRow> {
    Ok(PqDeviceRow {
        account_id: r.get("account_id")?,
        jid: r.get("jid")?,
        device_id: r.get("device_id")?,
        label: r.get("label")?,
        trust: r.get("trust")?,
        fingerprint: r.get("fingerprint")?,
        active: r.get::<_, i64>("active")? != 0,
        first_seen: r.get("first_seen")?,
        last_message: r.get("last_message")?,
        verified_at: r.get("verified_at")?,
    })
}

fn row_to_pgp_key(r: &Row<'_>) -> rusqlite::Result<PgpKeyRow> {
    Ok(PgpKeyRow {
        account_id: r.get("account_id")?,
        jid: r.get("jid")?,
        fingerprint: r.get("fingerprint")?,
        trust: r.get("trust")?,
        announced: r.get::<_, i64>("announced")? != 0,
        first_seen: r.get("first_seen")?,
        last_seen: r.get("last_seen")?,
    })
}

fn row_to_matrix_room(r: &Row<'_>) -> rusqlite::Result<MatrixRoomRow> {
    Ok(MatrixRoomRow {
        account_id: r.get("account_id")?,
        room_id: r.get("room_id")?,
        canonical_alias: r.get("canonical_alias")?,
        room_version: r.get("room_version")?,
        room_type: r.get("room_type")?,
        is_direct: r.get::<_, i64>("is_direct")? != 0,
        prev_batch: r.get("prev_batch")?,
        encrypted: r.get::<_, i64>("encrypted")? != 0,
        encryption_algo: r.get("encryption_algo")?,
        rotation_ms: r.get("rotation_ms")?,
        rotation_msgs: r.get("rotation_msgs")?,
        join_rule: r.get("join_rule")?,
        history_visibility: r.get("history_visibility")?,
        power_levels_json: r.get("power_levels_json")?,
        tombstone_room_id: r.get("tombstone_room_id")?,
        pinned_event_ids_json: r.get("pinned_event_ids_json")?,
        fully_read_event_id: r.get("fully_read_event_id")?,
        marked_unread: r.get::<_, i64>("marked_unread")? != 0,
        guest_access: r.get("guest_access")?,
        server_acl_json: r.get("server_acl_json")?,
        alt_aliases_json: r.get("alt_aliases_json")?,
        predecessor_room_id: r.get("predecessor_room_id")?,
    })
}

fn row_to_matrix_space_child(r: &Row<'_>) -> rusqlite::Result<MatrixSpaceChildRow> {
    Ok(MatrixSpaceChildRow {
        account_id: r.get("account_id")?,
        space_id: r.get("space_id")?,
        child_room_id: r.get("child_room_id")?,
        order_key: r.get("order_key")?,
        suggested: r.get::<_, i64>("suggested")? != 0,
    })
}

fn row_to_matrix_crypto_account(r: &Row<'_>) -> rusqlite::Result<MatrixCryptoAccountRow> {
    Ok(MatrixCryptoAccountRow {
        account_id: r.get("account_id")?,
        device_id: r.get("device_id")?,
        olm_account_pickle: r.get("olm_account_pickle")?,
        cross_signing_json: r.get("cross_signing_json")?,
        backup_version: r.get("backup_version")?,
        backup_key_b64: r.get("backup_key_b64")?,
        ssss_default_key_id: r.get("ssss_default_key_id")?,
    })
}

fn row_to_matrix_device(r: &Row<'_>) -> rusqlite::Result<MatrixDeviceRow> {
    Ok(MatrixDeviceRow {
        account_id: r.get("account_id")?,
        user_id: r.get("user_id")?,
        device_id: r.get("device_id")?,
        display_name: r.get("display_name")?,
        curve25519_key: r.get("curve25519_key")?,
        ed25519_key: r.get("ed25519_key")?,
        trust: r.get("trust")?,
        algorithms_json: r.get("algorithms_json")?,
        signatures_json: r.get("signatures_json")?,
        deleted: r.get::<_, i64>("deleted")? != 0,
    })
}

fn row_to_matrix_olm_session(r: &Row<'_>) -> rusqlite::Result<MatrixOlmSessionRow> {
    Ok(MatrixOlmSessionRow {
        account_id: r.get("account_id")?,
        sender_key: r.get("sender_key")?,
        session_id: r.get("session_id")?,
        pickle: r.get("pickle")?,
        created_at: r.get("created_at")?,
        last_used: r.get("last_used")?,
    })
}

fn row_to_matrix_megolm_inbound(r: &Row<'_>) -> rusqlite::Result<MatrixMegolmInboundRow> {
    Ok(MatrixMegolmInboundRow {
        account_id: r.get("account_id")?,
        room_id: r.get("room_id")?,
        sender_key: r.get("sender_key")?,
        session_id: r.get("session_id")?,
        pickle: r.get("pickle")?,
        forwarding_chain_json: r.get("forwarding_chain_json")?,
        backed_up: r.get::<_, i64>("backed_up")? != 0,
    })
}

fn row_to_matrix_megolm_outbound(r: &Row<'_>) -> rusqlite::Result<MatrixMegolmOutboundRow> {
    Ok(MatrixMegolmOutboundRow {
        account_id: r.get("account_id")?,
        room_id: r.get("room_id")?,
        session_id: r.get("session_id")?,
        pickle: r.get("pickle")?,
        created_at: r.get("created_at")?,
        message_count: r.get("message_count")?,
        shared_devices_json: r.get("shared_devices_json")?,
    })
}

fn row_to_matrix_account_data(r: &Row<'_>) -> rusqlite::Result<MatrixAccountDataRow> {
    Ok(MatrixAccountDataRow {
        account_id: r.get("account_id")?,
        room_id: r.get("room_id")?,
        event_type: r.get("event_type")?,
        content_json: r.get("content_json")?,
    })
}

fn row_to_matrix_read_receipt(r: &Row<'_>) -> rusqlite::Result<MatrixReadReceiptRow> {
    Ok(MatrixReadReceiptRow {
        chat_id: r.get("chat_id")?,
        user_id: r.get("user_id")?,
        thread_id: r.get("thread_id")?,
        event_id: r.get("event_id")?,
        receipt_type: r.get("receipt_type")?,
        timestamp: r.get("timestamp")?,
    })
}

fn row_to_matrix_poll_vote(r: &Row<'_>) -> rusqlite::Result<MatrixPollVoteRow> {
    Ok(MatrixPollVoteRow {
        chat_id: r.get("chat_id")?,
        poll_event_id: r.get("poll_event_id")?,
        sender: r.get("sender")?,
        answers_json: r.get("answers_json")?,
        timestamp: r.get("timestamp")?,
    })
}

fn row_to_matrix_utd_event(r: &Row<'_>) -> rusqlite::Result<MatrixUtdEventRow> {
    Ok(MatrixUtdEventRow {
        chat_id: r.get("chat_id")?,
        event_id: r.get("event_id")?,
        session_id: r.get("session_id")?,
        sender_key: r.get("sender_key")?,
        raw_event_json: r.get("raw_event_json")?,
    })
}

fn row_to_matrix_widget(r: &Row<'_>) -> rusqlite::Result<MatrixWidgetRow> {
    Ok(MatrixWidgetRow {
        chat_id: r.get("chat_id")?,
        state_key: r.get("state_key")?,
        widget_id: r.get("widget_id")?,
        widget_type: r.get("widget_type")?,
        name: r.get("name")?,
        url: r.get("url")?,
        creator: r.get("creator")?,
        raw_json: r.get("raw_json")?,
    })
}
