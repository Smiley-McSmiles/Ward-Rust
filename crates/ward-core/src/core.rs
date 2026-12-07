//! Top-level headless `Core` engine coordinating accounts, sessions, messaging,
//! MUC, history, E2EE, files, calls, notifications, portals, and storage retention.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock, Weak};
use std::time::Duration;

use tokio::sync::broadcast;
use tokio::task::JoinHandle;
use ward_storage::util::bare_jid;
use ward_storage::{Database, DbHandle, SecretMode, SecretStore, Settings, WardPaths};

use crate::accounts::Accounts;
use crate::admin::AdminService;
use crate::calls::CallService;
use crate::chat::ChatService;
use crate::chats::Chats;
use crate::disco::DiscoService;
use crate::e2e::E2E;
use crate::files::Files;
use crate::history::HistoryService;
use crate::http::HttpClient;
use crate::models::{AccountState, CoreEvent, Result};
use crate::muc::MucService;
use crate::notify::Notifier;
use crate::omemo::OmemoService;
use crate::pep::Pep;
use crate::pgp::PgpService;
use crate::portal::PortalService;
use crate::pq::PqService;
use crate::requests::Requests;
use crate::roster::Roster;
use crate::search::SearchService;
use crate::session::{AccountSession, SessionManager};

/// Headless Ward XMPP Core Engine.
pub struct Core {
    pub paths: WardPaths,
    pub db: DbHandle,
    pub settings: Settings,
    pub secrets: Arc<SecretStore>,
    pub http: HttpClient,
    pub pep: Pep,
    pub accounts: Accounts,
    pub sessions: SessionManager,
    pub disco: DiscoService,
    pub admin: AdminService,
    pub roster: Roster,
    pub chats: Chats,
    pub muc: MucService,
    pub requests: Requests,
    pub messaging: ChatService,
    pub history: HistoryService,
    pub search: SearchService,
    pub files: Files,
    pub calls: CallService,
    pub notifier: Notifier,
    pub portal: PortalService,
    pub e2e: E2E,
    pub pq: PqService,
    pub omemo: OmemoService,
    pub pgp: PgpService,
    events: broadcast::Sender<CoreEvent>,
    warned_pre_quantum: RwLock<HashSet<String>>,
    bg_tasks: RwLock<Vec<JoinHandle<()>>>,
    rt_handle: RwLock<Option<tokio::runtime::Handle>>,
    viewing_chat: RwLock<Option<i64>>,
    focused: AtomicBool,
}

impl Core {
    /// Open SQLite storage under `paths` and construct the `Arc<Core>` graph.
    pub fn new(paths: WardPaths) -> Result<Arc<Self>> {
        let db_raw = Database::open(&paths.db_path())?;
        Self::from_database(paths, db_raw)
    }

    /// Construct an isolated in-memory `Core` backed by an ephemeral temp directory (useful for tests).
    pub fn new_in_memory(paths: WardPaths) -> Result<Arc<Self>> {
        let db_raw = Database::open_in_memory()?;
        Self::from_database(paths, db_raw)
    }

    fn from_database(paths: WardPaths, db_raw: Database) -> Result<Arc<Self>> {
        let db = DbHandle::new(db_raw);
        let settings = Settings::load(paths.settings_path());
        let secrets = Arc::new(SecretStore::new(&paths));
        let (events, _) = broadcast::channel(2048);
        let scheduled_path = paths.scheduled_path();

        let core = Arc::new_cyclic(|weak: &Weak<Core>| Self {
            paths: paths.clone(),
            db: db.clone(),
            settings,
            secrets: secrets.clone(),
            http: HttpClient::new(),
            pep: Pep::new(),
            accounts: Accounts::new(weak.clone(), db.clone(), secrets.clone()),
            sessions: SessionManager::new(weak.clone()),
            disco: DiscoService::new(weak.clone(), db.clone()),
            admin: AdminService::new(weak.clone()),
            roster: Roster::new(weak.clone(), db.clone(), paths.clone()),
            chats: Chats::new(weak.clone(), db.clone()),
            muc: MucService::new(weak.clone()),
            requests: Requests::new(weak.clone(), db.clone()),
            messaging: ChatService::new(weak.clone(), db.clone(), scheduled_path),
            history: HistoryService::new(weak.clone(), db.clone()),
            search: SearchService::new(db.clone()),
            files: Files::new(weak.clone()),
            calls: CallService::new(weak.clone()),
            notifier: Notifier::new(weak.clone()),
            portal: PortalService::new(weak.clone()),
            e2e: E2E::new(weak.clone()),
            pq: PqService::new(weak.clone(), db.clone()),
            omemo: OmemoService::new(weak.clone(), db.clone()),
            pgp: PgpService::new(weak.clone(), db.clone()),
            events,
            warned_pre_quantum: RwLock::new(HashSet::new()),
            bg_tasks: RwLock::new(Vec::new()),
            rt_handle: RwLock::new(tokio::runtime::Handle::try_current().ok()),
            viewing_chat: RwLock::new(None),
            focused: AtomicBool::new(false),
        });

        Roster::register_pep_handlers(&core);
        MucService::register_pep_handlers(&core);
        ChatService::register_pep_handlers(&core);
        PqService::register_pep_handlers(&core);
        OmemoService::register_pep_handlers(&core);
        PgpService::register_pep_handlers(&core);

        Ok(core)
    }

    pub fn set_runtime_handle(&self, handle: tokio::runtime::Handle) {
        *self.rt_handle.write().unwrap() = Some(handle);
    }

    pub fn spawn<F>(&self, fut: F)
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        let _ = self.spawn_handle(fut);
    }

    pub fn spawn_handle<F>(&self, fut: F) -> Option<JoinHandle<()>>
    where
        F: std::future::Future<Output = ()> + Send + 'static,
    {
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            Some(h.spawn(fut))
        } else if let Some(h) = self.rt_handle.read().unwrap().as_ref() {
            Some(h.spawn(fut))
        } else {
            tracing::warn!("Core::spawn called without an active Tokio runtime handle");
            None
        }
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CoreEvent> {
        self.events.subscribe()
    }

    pub fn emit(&self, event: CoreEvent) {
        let _ = self.events.send(event);
    }

    pub fn set_viewing(&self, chat_id: Option<i64>) {
        *self.viewing_chat.write().unwrap() = chat_id;
    }

    pub fn is_viewing(&self, chat_id: i64) -> bool {
        *self.viewing_chat.read().unwrap() == Some(chat_id)
    }

    pub fn set_window_focused(&self, focused: bool) {
        self.focused.store(focused, Ordering::SeqCst);
    }

    pub fn window_focused(&self) -> bool {
        self.focused.load(Ordering::SeqCst)
    }

    pub fn proxy_for_account(&self, account_id: i64) -> Option<String> {
        let acc = self.accounts.get(account_id)?;
        let mode = acc.option_str("proxy");
        if mode == "tor" {
            return Some("socks5h://127.0.0.1:9050".to_string());
        }
        if mode == "custom" {
            let h = acc.option_str("proxy_host");
            let p = acc.option_i64("proxy_port");
            let t = acc.option_str("proxy_type");
            if !h.is_empty() && p > 0 {
                let scheme = if t == "http" { "http" } else { "socks5h" };
                return Some(format!("{scheme}://{h}:{p}"));
            }
        }
        None
    }

    /// Initialize persisted state, launch schedulers & DBUS monitors, and connect enabled accounts.
    pub async fn start(self: &Arc<Self>) -> Result<()> {
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            self.set_runtime_handle(h);
        }
        self.accounts.load().await?;
        self.roster.contacts.load().await?;
        self.chats.load().await?;
        self.requests.load().await?;
        self.pq.load_cache().await?;
        self.omemo.load_cache().await?;

        let call_pump = self.calls.start_event_pump().await;
        let sched_task = ChatService::spawn_scheduler(self);
        let retention_task = Self::spawn_retention_loop(self);
        let mut portal_tasks = self.portal.spawn_monitors(self.clone());
        {
            let mut tasks = self.bg_tasks.write().unwrap();
            tasks.push(call_pump);
            tasks.push(sched_task);
            tasks.push(retention_task);
            tasks.append(&mut portal_tasks);
        }

        for acc in self.accounts.list() {
            if acc.row.enabled {
                let _ = self.connect_account(acc.row.id).await;
            }
        }
        Ok(())
    }

    pub async fn connect_account(self: &Arc<Self>, account_id: i64) -> Result<()> {
        let Some(acc) = self.accounts.get(account_id) else {
            return Err(crate::models::CoreError::AccountNotFound(account_id));
        };
        let mode = SecretMode::from_str_lossy(&acc.option_str("store_password"));
        let pw = self
            .secrets
            .lookup(&acc.row.jid, mode, "password")
            .await
            .ok()
            .flatten();
        let sess = self.sessions.session_for(account_id);
        sess.start(pw.as_deref()).await
    }

    pub async fn disconnect_account(&self, account_id: i64, unavailable: bool) {
        if let Some(sess) = self.sessions.get(account_id) {
            sess.stop(unavailable).await;
        }
    }

    pub async fn on_account_online(&self, session: Arc<AccountSession>, resumed: bool) {
        let _ = self.disco.on_online(&session, resumed).await;
        let _ = self.admin.on_online(&session, resumed).await;
        let _ = self.pq.on_online(&session, resumed).await;
        let _ = self.omemo.on_online(&session, resumed).await;
        let _ = self.pgp.publish_own_key(&session).await;
        let _ = self.roster.on_online(&session, resumed).await;
        let _ = self.muc.on_online(&session, resumed).await;
        let _ = self.history.on_online(&session, resumed).await;
        self.messaging.flush_outbox(&session).await;
    }

    pub fn on_account_offline(&self, account_id: i64) {
        self.muc.on_offline(account_id);
        if let Some(c) = self.sessions.get(account_id).and_then(|s| s.core()) {
            self.spawn(async move {
                c.calls.account_offline(account_id).await;
            });
        }
    }

    pub async fn accept_request(&self, account_id: i64, jid: &str) -> Result<()> {
        let bare = bare_jid(jid);
        if let Some(req) = self.requests.find(account_id, &bare) {
            if req.kind == "muc_invite" {
                if let Some(sess) = self.sessions.get(account_id) {
                    let _ = self.muc.join(&sess, &bare, "", "", true).await;
                }
            } else {
                if let Some(sess) = self.sessions.get(account_id) {
                    self.roster.accept_subscription(&sess, &bare, true).await;
                }
                if let Some(mut chat) = self.chats.find(account_id, &bare, "chat") {
                    chat.row.is_request = false;
                    chat.row.open = true;
                    let _ = self.chats.save(&chat.row).await;
                }
            }
            let _ = self.requests.remove(account_id, &bare).await;
        }
        Ok(())
    }

    pub async fn decline_request(&self, account_id: i64, jid: &str, block: bool) -> Result<()> {
        let bare = bare_jid(jid);
        if let Some(sess) = self.sessions.get(account_id) {
            if block {
                let _ = self.roster.block(&sess, &bare, false).await;
            } else {
                self.roster.decline_subscription(&sess, &bare).await;
            }
        }
        if let Some(chat) = self.chats.find(account_id, &bare, "chat") {
            let _ = self.chats.delete_chat(chat.row.id).await;
        }
        let _ = self.requests.remove(account_id, &bare).await;
        Ok(())
    }

    pub fn notify_pre_quantum(&self, chat_id: Option<i64>, jid: &str, protocol: &str) {
        let key = format!("{}:{protocol}", bare_jid(jid));
        if self.warned_pre_quantum.write().unwrap().insert(key) {
            self.emit(CoreEvent::PreQuantumWarning {
                chat_id,
                jid: bare_jid(jid),
                protocol: protocol.to_string(),
            });
        }
    }

    pub async fn run_retention(&self) -> usize {
        let targets = self.chats.chat_ids_for_retention();
        let mut total = 0usize;
        for (chat_id, account_id, cutoff) in targets {
            total += self
                .chats
                .apply_retention(chat_id, account_id, cutoff)
                .await
                .unwrap_or(0);
        }
        let _ = self.files.enforce_cache_limit();
        total
    }

    fn spawn_retention_loop(core: &Arc<Core>) -> JoinHandle<()> {
        let weak = Arc::downgrade(core);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(3600));
            loop {
                tick.tick().await;
                let Some(c) = weak.upgrade() else {
                    break;
                };
                let _ = c.run_retention().await;
            }
        })
    }

    pub async fn shutdown(&self) {
        self.sessions.stop_all().await;
        self.messaging.shutdown();
        let handles = std::mem::take(&mut *self.bg_tasks.write().unwrap());
        for h in handles {
            h.abort();
        }
        let _ = self.settings.flush();
        let _ = AccountState::Offline;
    }
}
