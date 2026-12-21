use crate::sqlite_store::SqliteCryptoStore;
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, OnceLock, RwLock};
use tokio::runtime::Runtime;
use tokio::sync::Mutex as AsyncMutex;
use ward_matrix::admin::{
    self, CreateRegistrationTokenRequest, DeleteRoomRequest, UpsertSynapseUserRequest,
};
use ward_matrix::auth::{self, OidcPkceFlow};
use ward_matrix::calls::matrix_rtc;
use ward_matrix::crypto::backup::BackupManager;
use ward_matrix::crypto::olm::{DecryptedToDevice, send_to_device_batch};
use ward_matrix::crypto::verification::{
    SasSessionManager, SecretRequestAction, parse_secret_request, parse_secret_send,
};
use ward_matrix::crypto::{CryptoStore, MatrixCryptoMachine, TrustLevel};
use ward_matrix::discovery;
use ward_matrix::emotes;
use ward_matrix::http::MatrixHttp;
use ward_matrix::media;
use ward_matrix::messaging;
use ward_matrix::push_rules::{self, RoomNotificationLevel};
use ward_matrix::rooms::{
    self, CreateRoomRequest, DirectoryVisibility, GuestAccess, HistoryVisibility, JoinAllowRule,
    JoinRule, SearchRoomEventsRequest,
};
use ward_matrix::sync::{self, SyncEngine, SyncFilter, SyncUpdate};
use ward_matrix::types::{EncryptedFile, MatrixEvent, MediaInfo, MxcUri, PollAnswer, PollKind};
use ward_matrix::widgets::{self, WidgetInfo};
use ward_matrix::{MatrixClient, MatrixConfig, MatrixError, Result};

const ANDROID_OIDC_CLIENT_ID: &str = "https://ward.chat/android/client-metadata.json";

static RUNTIME: OnceLock<Arc<Runtime>> = OnceLock::new();
static CLIENTS: OnceLock<RwLock<HashMap<i64, Arc<JniMatrixClient>>>> = OnceLock::new();
static NEXT_HANDLE: AtomicI64 = AtomicI64::new(1);

pub fn ensure_rustls_provider() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        #[allow(deprecated)]
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[derive(Debug, Clone)]
struct RefreshedTokens {
    access_token: String,
    refresh_token: String,
    expires_in_ms: Option<u64>,
}

async fn refresh_tokens_with_fallback(
    http: &MatrixHttp,
    rt: &str,
    oidc_token_endpoint: &str,
    oidc_client_id: &str,
) -> Result<(String, Option<String>, Option<u64>)> {
    // Sessions authenticated via OIDC/MAS store their token_endpoint + client_id explicitly.
    // Try OIDC refresh first for those, falling back to legacy `/v3/refresh` if needed.
    if !oidc_token_endpoint.is_empty() && !oidc_client_id.is_empty() && !rt.starts_with("mcr_") {
        match OidcPkceFlow::refresh_access_token(http, oidc_token_endpoint, oidc_client_id, rt)
            .await
        {
            Ok(tok) => {
                return Ok((
                    tok.access_token,
                    tok.refresh_token,
                    tok.expires_in.map(|s| s.saturating_mul(1000)),
                ));
            }
            Err(oidc_err) => {
                tracing::warn!("OIDC token refresh failed; trying legacy /v3/refresh: {oidc_err}");
                if let Ok(resp) = auth::refresh_legacy_token(http, rt).await {
                    return Ok((resp.access_token, resp.refresh_token, resp.expires_in_ms));
                }
                return Err(oidc_err);
            }
        }
    }

    // Password / legacy SSO / MAS compatibility sessions use `/_matrix/client/v3/refresh`.
    match auth::refresh_legacy_token(http, rt).await {
        Ok(resp) => Ok((resp.access_token, resp.refresh_token, resp.expires_in_ms)),
        Err(legacy_err) => {
            // Fallback for older OIDC logins that did not persist oidc_token_endpoint/client_id.
            if !rt.starts_with("mcr_")
                && let Ok(meta) = discovery::get_auth_metadata(http).await
                && !meta.token_endpoint.is_empty()
            {
                let cid = if oidc_client_id.is_empty() {
                    ANDROID_OIDC_CLIENT_ID
                } else {
                    oidc_client_id
                };
                if let Ok(tok) =
                    OidcPkceFlow::refresh_access_token(http, &meta.token_endpoint, cid, rt).await
                {
                    return Ok((
                        tok.access_token,
                        tok.refresh_token,
                        tok.expires_in.map(|s| s.saturating_mul(1000)),
                    ));
                }
            }
            Err(legacy_err)
        }
    }
}

pub fn runtime() -> &'static Arc<Runtime> {
    ensure_rustls_provider();
    RUNTIME.get_or_init(|| {
        Arc::new(
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("failed to create tokio runtime"),
        )
    })
}

fn clients_map() -> &'static RwLock<HashMap<i64, Arc<JniMatrixClient>>> {
    CLIENTS.get_or_init(|| RwLock::new(HashMap::new()))
}

pub fn get_client(handle: i64) -> Option<Arc<JniMatrixClient>> {
    if handle <= 0 {
        return None;
    }
    clients_map().read().unwrap().get(&handle).cloned()
}

pub fn destroy_client(handle: i64) {
    if handle > 0 {
        clients_map().write().unwrap().remove(&handle);
    }
}

pub fn err_json(msg: impl std::fmt::Display) -> String {
    json!({ "error": msg.to_string() }).to_string()
}

#[derive(Debug, Deserialize, Default)]
pub struct ClientConfigInput {
    #[serde(default)]
    pub homeserver_url: String,
    #[serde(default)]
    pub user_id: String,
    #[serde(default)]
    pub device_id: String,
    #[serde(default)]
    pub access_token: String,
    #[serde(default)]
    pub refresh_token: String,
    #[serde(default)]
    pub oidc_token_endpoint: String,
    #[serde(default)]
    pub oidc_client_id: String,
    #[serde(default)]
    pub data_dir: String,
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default = "default_true")]
    pub prefer_sliding_sync: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default)]
pub(crate) struct RoomMeta {
    pub(crate) name: String,
    topic: String,
    pub(crate) avatar_url: String,
    pub(crate) canonical_alias: String,
    pub(crate) alt_aliases: Vec<String>,
    room_version: String,
    pub(crate) room_type: String,
    pub(crate) join_rule: String,
    history_visibility: String,
    guest_access: String,
    tombstone_room_id: String,
    tombstone_body: String,
    encrypted: bool,
    pub(crate) is_direct: bool,
    member_count: usize,
    pub(crate) members: HashSet<String>,
    pub(crate) invited_members: HashSet<String>,
    pub(crate) member_names: HashMap<String, String>,
    pub(crate) member_avatars: HashMap<String, String>,
    pub(crate) power_levels: Option<Value>,
    pub(crate) pinned_events: Vec<String>,
    space_children: Vec<Value>,
    prev_batch: String,
    rtc_members: HashSet<String>,
}

impl RoomMeta {
    pub(crate) fn distinct_peers<'a>(&'a self, own_uid: &str) -> Vec<&'a String> {
        let mut peers: Vec<&String> = self
            .members
            .iter()
            .chain(self.invited_members.iter())
            .filter(|u| !u.is_empty() && u.as_str() != own_uid)
            .collect();
        peers.sort();
        peers.dedup();
        peers
    }

    pub(crate) fn effective_is_direct(&self, own_uid: &str) -> bool {
        if self.room_type == "m.space" {
            return false;
        }
        if self.is_direct {
            return true;
        }
        let peers = self.distinct_peers(own_uid);
        let total = self.member_count.max(self.members.len() + self.invited_members.len());
        self.room_type.is_empty()
            && self.name.trim().is_empty()
            && self.canonical_alias.trim().is_empty()
            && self.join_rule != "public"
            && peers.len() == 1
            && total <= 2
    }

    pub(crate) fn direct_peer(
        &self,
        room_id: &str,
        own_uid: &str,
        direct_peers: &HashMap<String, String>,
    ) -> String {
        if let Some(p) = direct_peers.get(room_id)
            && !p.is_empty()
            && p != own_uid
        {
            return p.clone();
        }
        if self.effective_is_direct(own_uid)
            && let Some(first) = self.distinct_peers(own_uid).first()
        {
            return (*first).clone();
        }
        String::new()
    }

    pub(crate) fn resolved_avatar(&self, own_uid: &str, direct_peer: &str) -> String {
        if !self.avatar_url.trim().is_empty() {
            return self.avatar_url.clone();
        }
        if !direct_peer.is_empty()
            && let Some(av) = self.member_avatars.get(direct_peer)
            && !av.trim().is_empty()
        {
            return av.clone();
        }
        if self.effective_is_direct(own_uid)
            && let Some(p) = self.distinct_peers(own_uid).first()
            && let Some(av) = self.member_avatars.get(*p)
            && !av.trim().is_empty()
        {
            return av.clone();
        }
        String::new()
    }

    pub(crate) fn resolved_name(&self, room_id: &str, own_uid: &str) -> String {
        if !self.name.trim().is_empty() {
            return self.name.clone();
        }
        if !self.canonical_alias.trim().is_empty() {
            return self.canonical_alias.clone();
        }
        let peers = self.distinct_peers(own_uid);
        if peers.is_empty() {
            return room_id.to_string();
        }
        let display = |mxid: &str| -> String {
            if let Some(dn) = self.member_names.get(mxid)
                && !dn.trim().is_empty()
            {
                return dn.trim().to_string();
            }
            mxid.trim_start_matches('@')
                .split(':')
                .next()
                .filter(|s| !s.is_empty())
                .unwrap_or(mxid)
                .to_string()
        };
        match peers.len() {
            1 => display(peers[0]),
            2 => format!("{} and {}", display(peers[0]), display(peers[1])),
            n => format!("{} and {} others", display(peers[0]), n - 1),
        }
    }
}

pub struct JniMatrixClient {
    pub data_dir: Option<PathBuf>,
    pub store: Arc<SqliteCryptoStore>,
    pub pickle_key: [u8; 32],
    pub client: RwLock<MatrixClient>,
    pub sync_engine: AsyncMutex<SyncEngine>,
    room_meta: RwLock<HashMap<String, RoomMeta>>,
    direct_rooms: RwLock<HashSet<String>>,
    direct_peers: RwLock<HashMap<String, String>>,
    direct_loaded: AtomicBool,
    keys_bootstrapped: AtomicBool,
    tried_member_lookup: RwLock<HashSet<(String, String)>>,
    pending_secret_requests: RwLock<HashMap<String, String>>,
    pending_oidc: AsyncMutex<Option<OidcPkceFlow>>,
    sas_manager: SasSessionManager,
    oidc_token_endpoint: String,
    oidc_client_id: String,
    refreshed_tokens: Arc<std::sync::Mutex<Option<RefreshedTokens>>>,
}

pub fn create_client(config_json: &str) -> i64 {
    ensure_rustls_provider();
    let cfg_in: ClientConfigInput = match serde_json::from_str(config_json) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("create_client invalid config JSON: {e}");
            return 0;
        }
    };

    let data_dir = if cfg_in.data_dir.trim().is_empty() {
        None
    } else {
        Some(PathBuf::from(cfg_in.data_dir.trim()))
    };
    let db_path = data_dir.as_ref().map(|d| d.join("matrix_crypto.db"));
    let store = match SqliteCryptoStore::open(db_path.as_deref()) {
        Ok(s) => Arc::new(s),
        Err(e) => {
            tracing::error!("create_client failed to open SQLite store: {e}");
            return 0;
        }
    };
    let pickle_key = match store.get_or_create_pickle_key() {
        Ok(k) => k,
        Err(e) => {
            tracing::error!("create_client pickle key error: {e}");
            return 0;
        }
    };

    let user_id_opt = (!cfg_in.user_id.trim().is_empty()).then(|| cfg_in.user_id.trim().to_string());
    let device_id_opt = if cfg_in.device_id.trim().is_empty() {
        user_id_opt.as_ref().map(|_| "WARDANDROID".to_string())
    } else {
        Some(cfg_in.device_id.trim().to_string())
    };
    let mut access_token_opt =
        (!cfg_in.access_token.trim().is_empty()).then(|| cfg_in.access_token.trim().to_string());
    let mut refresh_token_opt =
        (!cfg_in.refresh_token.trim().is_empty()).then(|| cfg_in.refresh_token.trim().to_string());
    let oidc_token_endpoint = cfg_in.oidc_token_endpoint.trim().to_string();
    let oidc_client_id = cfg_in.oidc_client_id.trim().to_string();
    let refreshed_tokens: Arc<std::sync::Mutex<Option<RefreshedTokens>>> =
        Arc::new(std::sync::Mutex::new(None));

    // Recover tokens rotated in a prior run if Android exited or reinstalled before Room DB
    // persisted the rotated credentials.
    if let Some(upgraded) =
        store.resolve_rotated_tokens(access_token_opt.as_deref(), refresh_token_opt.as_deref())
    {
        tracing::info!(
            "Recovered newer rotated Matrix tokens from SQLite store (Room DB held stale token)"
        );
        access_token_opt = Some(upgraded.access_token.clone());
        if !upgraded.refresh_token.is_empty() {
            refresh_token_opt = Some(upgraded.refresh_token.clone());
        }
        *refreshed_tokens.lock().unwrap() = Some(RefreshedTokens {
            access_token: upgraded.access_token,
            refresh_token: upgraded.refresh_token,
            expires_in_ms: upgraded.expires_in_ms,
        });
    }

    let proxy_opt =
        (!cfg_in.proxy_url.trim().is_empty()).then(|| cfg_in.proxy_url.trim().to_string());

    let mut mc = MatrixConfig {
        homeserver_url: ward_matrix::http::normalize_homeserver_url(&cfg_in.homeserver_url),
        user_id: user_id_opt.clone(),
        device_id: device_id_opt.clone(),
        access_token: access_token_opt,
        refresh_token: refresh_token_opt,
        proxy_url: proxy_opt,
        prefer_sliding_sync: cfg_in.prefer_sliding_sync,
        ..MatrixConfig::default()
    };
    if mc.homeserver_url.is_empty() {
        mc.homeserver_url = "https://matrix.org".to_string();
    }

    let mut client = match MatrixClient::new(mc) {
        Ok(c) => c,
        Err(e) => {
            tracing::error!("MatrixClient::new failed: {e}");
            return 0;
        }
    };

    if client.config.refresh_token.is_some() {
        let http_for_refresh = client.http.clone();
        let store_for_refresh = Arc::clone(&store);
        let refreshed_slot = Arc::clone(&refreshed_tokens);
        let ep_for_refresh = oidc_token_endpoint.clone();
        let cid_for_refresh = oidc_client_id.clone();
        runtime().block_on(client.http.set_refresh_hook(Some(Arc::new(move |rt: String| {
            let http = http_for_refresh.clone();
            let store = Arc::clone(&store_for_refresh);
            let slot = Arc::clone(&refreshed_slot);
            let ep = ep_for_refresh.clone();
            let cid = cid_for_refresh.clone();
            Box::pin(async move {
                let old_access = http.access_token().await;
                let (access, refresh, expires_in_ms) =
                    refresh_tokens_with_fallback(&http, &rt, &ep, &cid).await?;
                let next_rt = refresh
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or(&rt)
                    .to_string();
                if let Err(e) = store.record_token_rotation(
                    old_access.as_deref(),
                    &rt,
                    &access,
                    &next_rt,
                    expires_in_ms,
                ) {
                    tracing::warn!("Failed to persist rotated Matrix tokens to SQLite store: {e}");
                }
                *slot.lock().unwrap() = Some(RefreshedTokens {
                    access_token: access.clone(),
                    refresh_token: next_rt,
                    expires_in_ms,
                });
                Ok((access, refresh))
            })
        }))));
    }

    if let (Some(uid), Some(did)) = (&user_id_opt, &device_id_opt) {
        match client.with_crypto(uid, did, pickle_key, Arc::clone(&store) as Arc<dyn CryptoStore>) {
            Ok(c) => client = c,
            Err(e) => {
                tracing::error!("MatrixClient::with_crypto failed: {e}");
                return 0;
            }
        }
    }

    let sync_engine = SyncEngine::new(
        client.http.clone(),
        client.config.prefer_sliding_sync,
        SyncFilter::default(),
    );

    let jni_client = Arc::new(JniMatrixClient {
        data_dir,
        store,
        pickle_key,
        client: RwLock::new(client),
        sync_engine: AsyncMutex::new(sync_engine),
        room_meta: RwLock::new(HashMap::new()),
        direct_rooms: RwLock::new(HashSet::new()),
        direct_peers: RwLock::new(HashMap::new()),
        direct_loaded: AtomicBool::new(false),
        keys_bootstrapped: AtomicBool::new(false),
        tried_member_lookup: RwLock::new(HashSet::new()),
        pending_secret_requests: RwLock::new(HashMap::new()),
        pending_oidc: AsyncMutex::new(None),
        sas_manager: SasSessionManager::new(),
        oidc_token_endpoint,
        oidc_client_id,
        refreshed_tokens,
    });

    let handle = NEXT_HANDLE.fetch_add(1, Ordering::SeqCst);
    clients_map().write().unwrap().insert(handle, jni_client);
    handle
}

pub fn discover_server_json(server_name: &str) -> String {
    runtime().block_on(async {
        let http = match MatrixHttp::new(&MatrixConfig {
            homeserver_url: "https://matrix.org".to_string(),
            ..MatrixConfig::default()
        }) {
            Ok(h) => h,
            Err(e) => return err_json(e),
        };
        let disc = match discovery::discover_server(&http, server_name).await {
            Ok(d) => d,
            Err(e) => return err_json(e),
        };
        let hs_http = match MatrixHttp::new(&MatrixConfig {
            homeserver_url: disc.homeserver_url.clone(),
            ..MatrixConfig::default()
        }) {
            Ok(h) => h,
            Err(e) => return err_json(e),
        };
        let auth_metadata = discovery::get_auth_metadata(&hs_http).await.ok();
        let rtc_foci: Vec<String> = disc
            .rtc_foci
            .iter()
            .filter_map(|f| f.livekit_service_url.clone())
            .collect();
        json!({
            "homeserver_url": disc.homeserver_url,
            "identity_server_url": disc.identity_server_url,
            "auth_metadata": auth_metadata,
            "rtc_foci": rtc_foci,
        })
        .to_string()
    })
}

impl JniMatrixClient {
    fn http(&self) -> MatrixHttp {
        self.client.read().unwrap().http.clone()
    }

    fn crypto(&self) -> Option<Arc<AsyncMutex<MatrixCryptoMachine>>> {
        self.client.read().unwrap().crypto.clone()
    }

    async fn attach_crypto_after_auth(&self, user_id: &str, device_id: &str) -> Result<()> {
        let mut machine = MatrixCryptoMachine::load_or_create(
            user_id,
            device_id,
            self.pickle_key,
            Arc::clone(&self.store) as Arc<dyn CryptoStore>,
        )?;
        let http = self.http();
        let _ = machine.olm.upload_keys_if_needed(&http, Some(0), true, false).await;
        let mut guard = self.client.write().unwrap();
        guard.config.user_id = Some(user_id.to_string());
        guard.config.device_id = Some(device_id.to_string());
        guard.crypto = Some(Arc::new(AsyncMutex::new(machine)));
        Ok(())
    }

    pub fn login_password(&self, username: &str, password: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            let device_id = self.client.read().unwrap().config.device_id.clone();
            match auth::login_password(
                &http,
                username,
                password,
                device_id.as_deref(),
                Some("Ward Android"),
                true,
            )
            .await
            {
                Ok(resp) => {
                    let did = if resp.device_id.is_empty() {
                        "WARDANDROID".to_string()
                    } else {
                        resp.device_id.clone()
                    };
                    let _ = self.attach_crypto_after_auth(&resp.user_id, &did).await;
                    json!({
                        "user_id": resp.user_id,
                        "device_id": did,
                        "access_token": resp.access_token,
                        "refresh_token": resp.refresh_token.unwrap_or_default(),
                        "expires_in_ms": resp.expires_in_ms.unwrap_or(0),
                    })
                    .to_string()
                }
                Err(e) => err_json(e),
            }
        })
    }

    pub fn start_oidc_auth(&self, redirect_uri: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            let meta = match discovery::get_auth_metadata(&http).await {
                Ok(m) => m,
                Err(e) => return err_json(e),
            };
            let device_id = self
                .client
                .read()
                .unwrap()
                .config
                .device_id
                .clone()
                .unwrap_or_else(|| "WARDANDROID".to_string());
            let flow = match OidcPkceFlow::new(meta, ANDROID_OIDC_CLIENT_ID, redirect_uri, device_id) {
                Ok(f) => f,
                Err(e) => return err_json(e),
            };
            let auth_url = match flow.authorization_url() {
                Ok(u) => u,
                Err(e) => return err_json(e),
            };
            let state = flow.state.clone();
            let code_verifier = flow.code_verifier.clone();
            *self.pending_oidc.lock().await = Some(flow);
            json!({
                "auth_url": auth_url,
                "state": state,
                "code_verifier": code_verifier,
            })
            .to_string()
        })
    }

    pub fn finish_oidc_auth(
        &self,
        callback_url: &str,
        expected_state: &str,
        _code_verifier: &str,
    ) -> String {
        runtime().block_on(async {
            let parsed = match url::Url::parse(callback_url) {
                Ok(u) => u,
                Err(e) => return err_json(format!("Invalid callback URL: {e}")),
            };
            let mut code = None;
            let mut state = None;
            for (k, v) in parsed.query_pairs() {
                if k == "code" {
                    code = Some(v.into_owned());
                } else if k == "state" {
                    state = Some(v.into_owned());
                }
            }
            let Some(code) = code else {
                return err_json("Missing authorization code in callback URL");
            };
            if !expected_state.is_empty() && state.as_deref() != Some(expected_state) {
                return err_json("OIDC state mismatch");
            }
            let flow = match self.pending_oidc.lock().await.take() {
                Some(f) => f,
                None => return err_json("No pending OIDC flow"),
            };
            let http = self.http();
            let tok = match flow.exchange_code(&http, &code).await {
                Ok(t) => t,
                Err(e) => return err_json(e),
            };
            http.set_tokens(Some(tok.access_token.clone()), tok.refresh_token.clone())
                .await;
            #[derive(Deserialize)]
            struct WhoamiResp {
                user_id: String,
                device_id: Option<String>,
            }
            let whoami: WhoamiResp = match http.get_json("/_matrix/client/v3/account/whoami").await {
                Ok(w) => w,
                Err(e) => return err_json(e),
            };
            let did = whoami.device_id.unwrap_or_else(|| flow.device_id.clone());
            let _ = self.attach_crypto_after_auth(&whoami.user_id, &did).await;
            json!({
                "user_id": whoami.user_id,
                "device_id": did,
                "access_token": tok.access_token,
                "refresh_token": tok.refresh_token.unwrap_or_default(),
                "expires_in_ms": tok.expires_in.map(|s| s.saturating_mul(1000)).unwrap_or(0),
                "oidc_token_endpoint": flow.metadata.token_endpoint,
                "oidc_client_id": flow.client_id,
            })
            .to_string()
        })
    }

    pub fn sync_once(&self, since_token: &str, timeout_ms: i64) -> String {
        runtime().block_on(async {
            let mut engine = self.sync_engine.lock().await;
            if !since_token.is_empty() && engine.since_token().is_none() {
                let taken = std::mem::replace(
                    &mut *engine,
                    SyncEngine::new(
                        self.http(),
                        self.client.read().unwrap().config.prefer_sliding_sync,
                        SyncFilter::default(),
                    ),
                );
                *engine = taken.with_tokens(Some(since_token.to_string()), None);
            }
            let timeout = timeout_ms.max(0) as u64;
            let update = match engine.sync_once(timeout).await {
                Ok(u) => u,
                Err(e) => return err_json(e),
            };
            drop(engine);

            let http = self.http();
            let crypto_arc = self.crypto();
            let own_uid = self
                .client
                .read()
                .unwrap()
                .config
                .user_id
                .clone()
                .unwrap_or_default();

            // Ensure our own device keys + OTKs are uploaded on startup (including OIDC logins),
            // query our own devices for server-authoritative CrossSigned trust, auto-sign
            // with SSK if locally held, and gossip-request any missing secrets.
            if !own_uid.is_empty()
                && let Some(ref c) = crypto_arc
                && !self.keys_bootstrapped.swap(true, Ordering::SeqCst)
            {
                let mut guard = c.lock().await;
                if let Ok(boot) = guard.bootstrap_device_keys_and_secrets(&http).await
                    && !boot.secret_requests.is_empty()
                {
                    let mut pending = self.pending_secret_requests.write().unwrap();
                    for (req_id, name) in boot.secret_requests {
                        pending.insert(req_id, name);
                    }
                }
            }

            let decrypted_to_device = if let Some(ref c) = crypto_arc {
                let mut guard = c.lock().await;
                guard
                    .process_sync_crypto(&http, &update)
                    .await
                    .unwrap_or_default()
            } else {
                Vec::new()
            };

            // Hydrate m.direct account data once on startup so incremental syncs after app
            // restart preserve 1-on-1 DM classification and peer user IDs.
            if !own_uid.is_empty()
                && !self.direct_loaded.swap(true, Ordering::SeqCst)
                && let Ok(direct_val) = rooms::get_account_data(&http, &own_uid, "m.direct").await
            {
                self.ingest_m_direct(&direct_val);
            }

            // Update m.direct account data from sync delta
            for ev in &update.account_data {
                if ev.event_type == "m.direct" {
                    self.ingest_m_direct(&ev.content);
                }
            }

            let new_key_rooms: Vec<String> = {
                let mut rooms_set = HashSet::new();
                for td in &decrypted_to_device {
                    if matches!(td.event_type.as_str(), "m.room_key" | "m.forwarded_room_key")
                        && let Some(rid) = td.content["room_id"].as_str()
                        && !rid.is_empty()
                    {
                        rooms_set.insert(rid.to_string());
                    }
                }
                rooms_set.into_iter().collect()
            };
            let sas_updates = self
                .process_verification_events(&http, &update, &decrypted_to_device)
                .await;
            self.process_secret_gossip_events(&http, &update, &decrypted_to_device)
                .await;
            let rooms_json = self.build_sync_rooms(&update, crypto_arc.as_ref()).await;
            let mut out = json!({
                "next_batch": update.next_batch,
                "rooms": rooms_json,
                "sas_updates": sas_updates,
                "device_lists_changed": update.device_lists_changed,
                "new_room_keys": new_key_rooms,
            });
            if let Some(rtok) = self.refreshed_tokens.lock().unwrap().take() {
                {
                    let mut guard = self.client.write().unwrap();
                    guard.config.access_token = Some(rtok.access_token.clone());
                    if !rtok.refresh_token.is_empty() {
                        guard.config.refresh_token = Some(rtok.refresh_token.clone());
                    }
                }
                out["refreshed_tokens"] = json!({
                    "access_token": rtok.access_token,
                    "refresh_token": rtok.refresh_token,
                    "expires_in_ms": rtok.expires_in_ms.unwrap_or(0),
                });
            }
            out.to_string()
        })
    }

    fn ingest_m_direct(&self, content: &Value) {
        if let Some(obj) = content.as_object() {
            let mut dirs = self.direct_rooms.write().unwrap();
            let mut peers = self.direct_peers.write().unwrap();
            dirs.clear();
            peers.clear();
            for (user, rooms_val) in obj {
                if let Some(arr) = rooms_val.as_array() {
                    for r in arr {
                        if let Some(rid) = r.as_str() {
                            dirs.insert(rid.to_string());
                            if user.starts_with('@') {
                                peers.insert(rid.to_string(), user.clone());
                            }
                        }
                    }
                }
            }
        }
    }

    async fn build_sync_rooms(
        &self,
        update: &SyncUpdate,
        crypto_arc: Option<&Arc<AsyncMutex<MatrixCryptoMachine>>>,
    ) -> Vec<Value> {
        let direct_set = self.direct_rooms.read().unwrap().clone();
        let direct_peers = self.direct_peers.read().unwrap().clone();
        let own_uid = self
            .client
            .read()
            .unwrap()
            .config
            .user_id
            .clone()
            .unwrap_or_default();
        let mut out = Vec::new();

        for (room_id, jr) in &update.joined_rooms {
            let mut meta = self
                .room_meta
                .read()
                .unwrap()
                .get(room_id)
                .cloned()
                .unwrap_or_default();
            if direct_set.contains(room_id) {
                meta.is_direct = true;
            }
            if let Some(peer) = direct_peers.get(room_id)
                && !peer.is_empty()
            {
                meta.members.insert(peer.clone());
            }
            if let Some(pb) = &jr.timeline.prev_batch
                && meta.prev_batch.is_empty()
            {
                meta.prev_batch = pb.clone();
            }

            // Process state + timeline state events
            for ev in jr.state.iter().chain(jr.timeline.events.iter()) {
                if ev.state_key.is_some() {
                    self.apply_state_to_meta(room_id, &mut meta, ev, crypto_arc).await;
                }
            }
            for ev in &jr.timeline.events {
                if let Some(sender) = ev.sender.as_deref()
                    && !sender.is_empty()
                    && sender != own_uid
                    && meta.members.len() <= 1
                {
                    meta.members.insert(sender.to_string());
                }
            }

            // Ephemeral typing + read receipts
            let mut typing_users: Vec<String> = Vec::new();
            let mut receipts: Vec<Value> = Vec::new();
            for eph in &jr.ephemeral {
                match eph.event_type.as_str() {
                    "m.typing" => {
                        if let Some(arr) = eph.content["user_ids"].as_array() {
                            for u in arr {
                                if let Some(uid) = u.as_str()
                                    && uid != own_uid
                                {
                                    let label = meta
                                        .member_names
                                        .get(uid)
                                        .cloned()
                                        .unwrap_or_else(|| uid.to_string());
                                    typing_users.push(label);
                                }
                            }
                        }
                    }
                    "m.receipt" => {
                        if let Some(ev_map) = eph.content.as_object() {
                            for (ev_id, rtypes) in ev_map {
                                if let Some(rt_map) = rtypes.as_object() {
                                    for (rtype, users) in rt_map {
                                        if let Some(u_map) = users.as_object() {
                                            for (uid, data) in u_map {
                                                let ts = data["ts"].as_i64().unwrap_or(0);
                                                let thread_id =
                                                    data["thread_id"].as_str().unwrap_or("");
                                                receipts.push(json!({
                                                    "event_id": ev_id,
                                                    "user_id": uid,
                                                    "receipt_type": rtype,
                                                    "thread_id": thread_id,
                                                    "ts": ts,
                                                }));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }

            // Per-room account_data (m.tag, m.marked_unread)
            let mut tags_opt: Option<Value> = None;
            let mut marked_unread_opt: Option<bool> = None;
            for ad in &jr.account_data {
                match ad.event_type.as_str() {
                    "m.tag" => {
                        tags_opt = ad.content.get("tags").cloned();
                    }
                    "m.marked_unread" | "org.matrix.msc2867.marked_unread" => {
                        marked_unread_opt = ad.content["unread"].as_bool();
                    }
                    _ => {}
                }
            }

            // Hydrate missing member profiles for timeline senders before serializing events
            let timeline_senders: Vec<String> = jr
                .timeline
                .events
                .iter()
                .filter_map(|e| e.sender.clone())
                .collect();
            self.hydrate_missing_senders(room_id, &mut meta, &timeline_senders)
                .await;

            // Decrypt timeline events if needed
            let mut timeline_events = Vec::with_capacity(jr.timeline.events.len());
            for ev in &jr.timeline.events {
                let mut val = self.decrypt_or_pass_event(room_id, ev, crypto_arc).await;
                if let Some(sender) = ev.sender.as_deref()
                    && let Some(obj) = val.as_object_mut()
                {
                    if let Some(dn) = meta.member_names.get(sender)
                        && !dn.is_empty()
                    {
                        obj.insert("sender_name".to_string(), json!(dn));
                    }
                    if let Some(av) = meta.member_avatars.get(sender)
                        && !av.is_empty()
                    {
                        obj.insert("sender_avatar".to_string(), json!(av));
                    }
                }
                timeline_events.push(val);
            }

            let is_direct = meta.effective_is_direct(&own_uid);
            let direct_peer = meta.direct_peer(room_id, &own_uid, &direct_peers);
            let resolved = meta.resolved_name(room_id, &own_uid);
            let resolved_avatar = meta.resolved_avatar(&own_uid, &direct_peer);
            let mut room_val = json!({
                "room_id": room_id,
                "membership": "join",
                "name": resolved,
                "topic": meta.topic,
                "avatar_url": resolved_avatar,
                "canonical_alias": meta.canonical_alias,
                "alt_aliases": meta.alt_aliases,
                "room_version": meta.room_version,
                "room_type": meta.room_type,
                "join_rule": if meta.join_rule.is_empty() { "invite" } else { &meta.join_rule },
                "history_visibility": if meta.history_visibility.is_empty() { "shared" } else { &meta.history_visibility },
                "guest_access": if meta.guest_access.is_empty() { "forbidden" } else { &meta.guest_access },
                "tombstone_room_id": meta.tombstone_room_id,
                "tombstone_body": meta.tombstone_body,
                "encrypted": meta.encrypted,
                "is_direct": is_direct,
                "direct_peer": direct_peer,
                "member_count": meta.member_count.max(meta.members.len()),
                "prev_batch": meta.prev_batch,
                "limited": jr.timeline.limited,
                "timeline_prev_batch": jr.timeline.prev_batch.as_deref().unwrap_or(""),
                "has_active_rtc_call": !meta.rtc_members.is_empty(),
                "space_children": meta.space_children,
                "pinned_events": meta.pinned_events,
                "typing_users": typing_users,
                "receipts": receipts,
                "events": timeline_events,
            });
            if let Some(ref pl) = meta.power_levels {
                room_val["power_levels"] = pl.clone();
            }
            if let Some(t) = tags_opt {
                room_val["tags"] = t;
            }
            if let Some(mu) = marked_unread_opt {
                room_val["marked_unread"] = json!(mu);
            }
            self.room_meta.write().unwrap().insert(room_id.clone(), meta);
            out.push(room_val);
        }

        // Process invited rooms so incoming DM and room invites appear on Android
        for (room_id, inv) in &update.invited_rooms {
            let mut meta = self
                .room_meta
                .read()
                .unwrap()
                .get(room_id)
                .cloned()
                .unwrap_or_default();
            if direct_set.contains(room_id) {
                meta.is_direct = true;
            }
            let mut inviter = String::new();
            for ev in &inv.invite_state {
                self.apply_state_to_meta(room_id, &mut meta, ev, crypto_arc).await;
                if ev.event_type == "m.room.member"
                    && ev.state_key.as_deref() == Some(own_uid.as_str())
                {
                    if let Some(s) = ev.sender.as_deref() {
                        inviter = s.to_string();
                        meta.members.insert(s.to_string());
                    }
                    if ev.content["is_direct"].as_bool() == Some(true) {
                        meta.is_direct = true;
                    }
                }
            }
            let is_direct = meta.effective_is_direct(&own_uid);
            let mut direct_peer = meta.direct_peer(room_id, &own_uid, &direct_peers);
            if direct_peer.is_empty() && is_direct && !inviter.is_empty() {
                direct_peer = inviter.clone();
            }
            let resolved = meta.resolved_name(room_id, &own_uid);
            let resolved_avatar = meta.resolved_avatar(&own_uid, &direct_peer);
            let room_val = json!({
                "room_id": room_id,
                "membership": "invite",
                "inviter": inviter,
                "name": resolved,
                "topic": meta.topic,
                "avatar_url": resolved_avatar,
                "canonical_alias": meta.canonical_alias,
                "room_version": meta.room_version,
                "room_type": meta.room_type,
                "encrypted": meta.encrypted,
                "is_direct": is_direct,
                "direct_peer": direct_peer,
                "member_count": meta.member_count.max(meta.members.len() + meta.invited_members.len()),
                "events": [],
            });
            self.room_meta.write().unwrap().insert(room_id.clone(), meta);
            out.push(room_val);
        }

        out
    }

    async fn apply_state_to_meta(
        &self,
        room_id: &str,
        meta: &mut RoomMeta,
        ev: &MatrixEvent,
        crypto_arc: Option<&Arc<AsyncMutex<MatrixCryptoMachine>>>,
    ) {
        let sk = ev.state_key.as_deref().unwrap_or("");
        match ev.event_type.as_str() {
            "m.room.name" => {
                if let Some(n) = ev.content["name"].as_str() {
                    meta.name = n.to_string();
                }
            }
            "m.room.topic" => {
                if let Some(t) = ev.content["topic"].as_str() {
                    meta.topic = t.to_string();
                }
            }
            "m.room.avatar" => {
                if let Some(u) = ev.content["url"].as_str() {
                    meta.avatar_url = u.to_string();
                }
            }
            "m.room.canonical_alias" => {
                if let Some(a) = ev.content["alias"].as_str() {
                    meta.canonical_alias = a.to_string();
                }
                if let Some(alts) = ev.content["alt_aliases"].as_array() {
                    meta.alt_aliases = alts
                        .iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect();
                }
            }
            "m.room.create" => {
                if let Some(v) = ev.content["room_version"].as_str() {
                    meta.room_version = v.to_string();
                }
                if let Some(rt) = ev.content["type"].as_str() {
                    meta.room_type = rt.to_string();
                }
            }
            "m.room.join_rules" => {
                if let Some(r) = ev.content["join_rule"].as_str() {
                    meta.join_rule = r.to_string();
                }
            }
            "m.room.history_visibility" => {
                if let Some(h) = ev.content["history_visibility"].as_str() {
                    meta.history_visibility = h.to_string();
                }
            }
            "m.room.guest_access" => {
                if let Some(g) = ev.content["guest_access"].as_str() {
                    meta.guest_access = g.to_string();
                }
            }
            "m.room.power_levels" => {
                meta.power_levels = Some(ev.content.clone());
            }
            "m.room.pinned_events" => {
                if let Some(arr) = ev.content["pinned"].as_array() {
                    meta.pinned_events = arr
                        .iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect();
                }
            }
            "m.room.tombstone" => {
                if let Some(r) = ev.content["replacement_room"].as_str() {
                    meta.tombstone_room_id = r.to_string();
                }
                if let Some(b) = ev.content["body"].as_str() {
                    meta.tombstone_body = b.to_string();
                }
            }
            "m.room.encryption" => {
                meta.encrypted = true;
                let algo = ev.content["algorithm"]
                    .as_str()
                    .unwrap_or("m.megolm.v1.aes-sha2")
                    .to_string();
                let rot_ms = ev.content["rotation_period_ms"].as_u64().unwrap_or(604_800_000);
                let rot_msgs = ev.content["rotation_period_msgs"].as_u64().unwrap_or(100);
                let _ = self.store.set_room_encryption(
                    room_id,
                    &ward_matrix::crypto::StoredRoomEncryption {
                        encrypted: true,
                        algorithm: algo,
                        rotation_ms: rot_ms,
                        rotation_msgs: rot_msgs,
                    },
                );
            }
            "m.room.member" => {
                let membership = ev.content["membership"].as_str().unwrap_or("");
                if ev.content["is_direct"].as_bool() == Some(true) {
                    meta.is_direct = true;
                }
                if !sk.is_empty() {
                    if let Some(dn) = ev.content["displayname"].as_str()
                        && !dn.trim().is_empty()
                    {
                        meta.member_names
                            .insert(sk.to_string(), dn.trim().to_string());
                    }
                    if let Some(av) = ev.content["avatar_url"].as_str()
                        && !av.trim().is_empty()
                    {
                        meta.member_avatars
                            .insert(sk.to_string(), av.trim().to_string());
                    }
                    if membership == "join" {
                        meta.members.insert(sk.to_string());
                        meta.invited_members.remove(sk);
                    } else if membership == "invite" {
                        meta.invited_members.insert(sk.to_string());
                    } else if membership == "leave" || membership == "ban" {
                        meta.members.remove(sk);
                        meta.invited_members.remove(sk);
                        if let Some(c) = crypto_arc {
                            let _ = c.lock().await.on_member_left_or_kicked(room_id);
                        }
                    }
                }
            }
            "m.space.child" => {
                if !sk.is_empty() {
                    let via = ev.content["via"].as_array().map(|a| !a.is_empty()).unwrap_or(false);
                    meta.space_children.retain(|c| c["room_id"].as_str() != Some(sk));
                    if via {
                        meta.space_children.push(json!({
                            "room_id": sk,
                            "order": ev.content["order"].as_str().unwrap_or(""),
                            "suggested": ev.content["suggested"].as_bool().unwrap_or(false),
                        }));
                    }
                }
            }
            "org.matrix.msc3401.call.member" if !sk.is_empty() => {
                let has_foci = ev.content["foci_preferred"]
                    .as_array()
                    .map(|a| !a.is_empty())
                    .unwrap_or(false)
                    || ev.content["application"].as_str().is_some();
                if has_foci {
                    meta.rtc_members.insert(sk.to_string());
                } else {
                    meta.rtc_members.remove(sk);
                }
            }
            _ => {}
        }
    }

    async fn decrypt_or_pass_event(
        &self,
        room_id: &str,
        ev: &MatrixEvent,
        crypto_arc: Option<&Arc<AsyncMutex<MatrixCryptoMachine>>>,
    ) -> Value {
        if ev.event_type == "m.room.encrypted"
            && let Some(c) = crypto_arc
        {
            let guard = c.lock().await;
            if let Ok(dec) = guard.decrypt_room_event(room_id, ev) {
                return json!({
                    "event_id": ev.event_id,
                    "type": dec.event_type,
                    "sender": ev.sender,
                    "origin_server_ts": ev.origin_server_ts,
                    "content": dec.content,
                    "unsigned": ev.unsigned,
                    "decrypted": true,
                    "sender_key": dec.sender_key,
                    "session_id": dec.session_id,
                });
            }
        }
        serde_json::to_value(ev).unwrap_or_else(|_| json!({}))
    }

    async fn hydrate_missing_senders(
        &self,
        room_id: &str,
        meta: &mut RoomMeta,
        senders: &[String],
    ) {
        let mut targets: Vec<String> = Vec::new();
        {
            let mut tried = self.tried_member_lookup.write().unwrap();
            for s in senders {
                if !s.starts_with('@') || meta.member_names.contains_key(s) {
                    continue;
                }
                let key = (room_id.to_string(), s.clone());
                if tried.insert(key) {
                    targets.push(s.clone());
                    if targets.len() >= 12 {
                        break;
                    }
                }
            }
        }
        if targets.is_empty() {
            return;
        }
        let http = self.http();
        let mut set = tokio::task::JoinSet::new();
        for uid in targets {
            let h = http.clone();
            let rid = room_id.to_string();
            set.spawn(async move {
                let res = rooms::get_room_state_event(&h, &rid, "m.room.member", &uid).await;
                (uid, res)
            });
        }
        while let Some(Ok((uid, Ok(content)))) = set.join_next().await {
            if let Some(dn) = content["displayname"].as_str()
                && !dn.trim().is_empty()
            {
                meta.member_names.insert(uid.clone(), dn.trim().to_string());
            }
            if let Some(av) = content["avatar_url"].as_str()
                && !av.trim().is_empty()
            {
                meta.member_avatars.insert(uid, av.trim().to_string());
            }
        }
    }

    pub fn backfill_room(&self, room_id: &str, from_token: &str, limit: i32) -> String {
        runtime().block_on(async {
            let http = self.http();
            let lim = limit.clamp(1, 200) as u32;
            let resp = match sync::get_room_messages(&http, room_id, from_token, "b", lim).await {
                Ok(r) => r,
                Err(e) => return err_json(e),
            };
            let crypto_arc = self.crypto();
            let mut meta = self
                .room_meta
                .read()
                .unwrap()
                .get(room_id)
                .cloned()
                .unwrap_or_default();
            for ev in &resp.chunk {
                if ev.state_key.is_some() {
                    self.apply_state_to_meta(room_id, &mut meta, ev, crypto_arc.as_ref())
                        .await;
                }
            }
            let chunk_senders: Vec<String> = resp
                .chunk
                .iter()
                .filter_map(|e| e.sender.clone())
                .collect();
            self.hydrate_missing_senders(room_id, &mut meta, &chunk_senders)
                .await;
            let member_names = meta.member_names.clone();
            let member_avatars = meta.member_avatars.clone();
            self.room_meta
                .write()
                .unwrap()
                .insert(room_id.to_string(), meta);
            let mut chunk = Vec::with_capacity(resp.chunk.len());
            for ev in &resp.chunk {
                let mut val = self.decrypt_or_pass_event(room_id, ev, crypto_arc.as_ref()).await;
                if let Some(sender) = ev.sender.as_deref()
                    && let Some(obj) = val.as_object_mut()
                {
                    if let Some(dn) = member_names.get(sender)
                        && !dn.is_empty()
                    {
                        obj.insert("sender_name".to_string(), json!(dn));
                    }
                    if let Some(av) = member_avatars.get(sender)
                        && !av.is_empty()
                    {
                        obj.insert("sender_avatar".to_string(), json!(av));
                    }
                }
                chunk.push(val);
            }
            json!({
                "start": resp.start,
                "end": resp.end.unwrap_or_default(),
                "chunk": chunk,
            })
            .to_string()
        })
    }

    async fn send_room_payload(&self, room_id: &str, event_type: &str, content: Value) -> Result<String> {
        let http = self.http();
        let room_enc = self.store.get_room_encryption(room_id)?.encrypted
            || self
                .room_meta
                .read()
                .unwrap()
                .get(room_id)
                .map(|m| m.encrypted)
                .unwrap_or(false);

        if room_enc {
            let crypto_arc = self.crypto().ok_or_else(|| {
                MatrixError::EncryptedRoomFailClosed(
                    "Refused to send plaintext into encrypted room without crypto machine".into(),
                )
            })?;
            let mut members: Vec<String> = self
                .room_meta
                .read()
                .unwrap()
                .get(room_id)
                .map(|m| m.members.iter().cloned().collect())
                .unwrap_or_default();
            if members.is_empty()
                && let Ok(evs) = sync::get_room_members(&http, room_id, Some("leave")).await
            {
                members = evs.into_iter().filter_map(|e| e.state_key).collect();
            }
            let guard = crypto_arc.lock().await;
            guard
                .send_encrypted_room_event(&http, room_id, event_type, &content, &members)
                .await
        } else {
            messaging::send_room_event(&http, room_id, event_type, &content, false, None).await
        }
    }

    pub fn send_message(
        &self,
        room_id: &str,
        body: &str,
        html_body: &str,
        reply_to_event_id: &str,
        thread_root_id: &str,
        msg_type: &str,
    ) -> String {
        runtime().block_on(async {
            let clean_thread = thread_root_id.trim();
            let clean_reply = reply_to_event_id.trim();
            if !clean_thread.is_empty()
                && let Err(e) = messaging::validate_event_id(clean_thread)
            {
                return err_json(e);
            }
            if !clean_reply.is_empty()
                && let Err(e) = messaging::validate_event_id(clean_reply)
            {
                return err_json(e);
            }
            let custom_html = (!html_body.trim().is_empty()).then_some(html_body.trim());
            let eff_type = if msg_type.trim().is_empty() {
                "m.text"
            } else {
                msg_type.trim()
            };
            let mentions = ward_matrix::html::extract_mentions(body, custom_html);
            let mentions_ref = (!mentions.user_ids.is_empty() || mentions.room).then_some(&mentions);
            let content = if !clean_thread.is_empty() {
                messaging::build_thread_reply_content_with_options(
                    body,
                    eff_type,
                    custom_html,
                    clean_thread,
                    (!clean_reply.is_empty()).then_some(clean_reply),
                    mentions_ref,
                )
            } else if !clean_reply.is_empty() {
                messaging::build_reply_content_with_options(
                    body,
                    eff_type,
                    custom_html,
                    clean_reply,
                    mentions_ref,
                )
            } else {
                messaging::build_text_content_with_html(body, eff_type, custom_html, mentions_ref)
            };
            match self.send_room_payload(room_id, "m.room.message", content).await {
                Ok(event_id) => json!({ "event_id": event_id }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn send_edit(
        &self,
        room_id: &str,
        target_event_id: &str,
        new_body: &str,
        new_html_body: &str,
    ) -> String {
        runtime().block_on(async {
            if let Err(e) = messaging::validate_event_id(target_event_id) {
                return err_json(e);
            }
            let custom_html = (!new_html_body.trim().is_empty()).then_some(new_html_body.trim());
            let mentions = ward_matrix::html::extract_mentions(new_body, custom_html);
            let mentions_ref = (!mentions.user_ids.is_empty() || mentions.room).then_some(&mentions);
            let content = messaging::build_edit_content_with_options(
                new_body,
                "m.text",
                custom_html,
                target_event_id.trim(),
                mentions_ref,
            );
            match self.send_room_payload(room_id, "m.room.message", content).await {
                Ok(event_id) => json!({ "event_id": event_id }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn send_reaction(&self, room_id: &str, target_event_id: &str, emoji: &str) -> String {
        runtime().block_on(async {
            if let Err(e) = messaging::validate_event_id(target_event_id) {
                return err_json(e);
            }
            let content = messaging::build_reaction_content(target_event_id.trim(), emoji);
            match self.send_room_payload(room_id, "m.reaction", content).await {
                Ok(event_id) => json!({ "event_id": event_id }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn redact_event(&self, room_id: &str, target_event_id: &str, reason: &str) -> String {
        runtime().block_on(async {
            if let Err(e) = messaging::validate_event_id(target_event_id) {
                return err_json(e);
            }
            let http = self.http();
            let r = (!reason.is_empty()).then_some(reason);
            match messaging::redact_event(&http, room_id, target_event_id.trim(), r).await {
                Ok(event_id) => json!({ "event_id": event_id }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn send_typing(&self, room_id: &str, typing: bool, timeout_ms: i64) -> String {
        runtime().block_on(async {
            let http = self.http();
            let uid = self
                .client
                .read()
                .unwrap()
                .config
                .user_id
                .clone()
                .unwrap_or_default();
            if uid.is_empty() {
                return err_json("Not logged in");
            }
            match messaging::send_typing(&http, room_id, &uid, typing, timeout_ms.max(0) as u64)
                .await
            {
                Ok(()) => "{}".to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn send_read_receipt(&self, room_id: &str, event_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            match messaging::send_read_receipt(&http, room_id, event_id, "m.read", None).await {
                Ok(()) => "{}".to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn upload_media(
        &self,
        file_path: &str,
        mime_type: &str,
        filename: &str,
        encrypt: bool,
    ) -> String {
        runtime().block_on(async {
            let bytes = match std::fs::read(file_path) {
                Ok(b) => b,
                Err(e) => return err_json(e),
            };
            let http = self.http();
            let fname = (!filename.is_empty()).then_some(filename);
            if encrypt {
                let (ct, mut ef) = match media::encrypt_attachment(&bytes) {
                    Ok(v) => v,
                    Err(e) => return err_json(e),
                };
                match media::upload_media(&http, ct, "application/octet-stream", None).await {
                    Ok(uri) => {
                        ef.url = uri.clone();
                        json!({
                            "content_uri": uri,
                            "encrypted": true,
                            "file": ef,
                        })
                        .to_string()
                    }
                    Err(e) => err_json(e),
                }
            } else {
                match media::upload_media(&http, bytes, mime_type, fname).await {
                    Ok(uri) => json!({
                        "content_uri": uri,
                        "encrypted": false,
                    })
                    .to_string(),
                    Err(e) => err_json(e),
                }
            }
        })
    }

    pub fn download_media(
        &self,
        mxc_url: &str,
        dest_path: &str,
        encrypted_file_json: &str,
    ) -> String {
        runtime().block_on(async {
            let mxc = match MxcUri::parse(mxc_url) {
                Ok(m) => m,
                Err(e) => return err_json(e),
            };
            let http = self.http();
            let (raw, mime) = match media::download_media(&http, &mxc).await {
                Ok(v) => v,
                Err(e) => return err_json(e),
            };
            let final_bytes = if !encrypted_file_json.trim().is_empty() {
                let ef: EncryptedFile = match serde_json::from_str(encrypted_file_json) {
                    Ok(f) => f,
                    Err(e) => return err_json(e),
                };
                match media::decrypt_attachment(&raw, &ef) {
                    Ok(pt) => pt,
                    Err(e) => return err_json(e),
                }
            } else {
                raw
            };
            if let Some(parent) = Path::new(dest_path).parent() {
                let _ = std::fs::create_dir_all(parent);
            }
            if let Err(e) = std::fs::write(dest_path, &final_bytes) {
                return err_json(e);
            }
            json!({
                "path": dest_path,
                "mime_type": mime.unwrap_or_default(),
                "bytes": final_bytes.len(),
            })
            .to_string()
        })
    }

    pub fn join_room(&self, room_id_or_alias: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            match rooms::join_room(&http, room_id_or_alias, &[], None).await {
                Ok(room_id) => json!({ "room_id": room_id }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn leave_room(&self, room_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            match rooms::leave_room(&http, room_id, None).await {
                Ok(()) => "{}".to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn create_room(&self, request_json: &str) -> String {
        runtime().block_on(async {
            let val: Value = match serde_json::from_str(request_json) {
                Ok(v) => v,
                Err(e) => return err_json(e),
            };
            let encrypt = val["encrypt"].as_bool().unwrap_or(false);
            let invite: Vec<String> = val["invite"]
                .as_array()
                .map(|arr| {
                    arr.iter()
                        .filter_map(|v| v.as_str().map(ToOwned::to_owned))
                        .collect()
                })
                .unwrap_or_default();
            let mut initial_state: Vec<Value> = val["initial_state"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            if encrypt
                && !initial_state
                    .iter()
                    .any(|ev| ev["type"] == "m.room.encryption")
            {
                initial_state.push(json!({
                    "type": "m.room.encryption",
                    "state_key": "",
                    "content": { "algorithm": "m.megolm.v1.aes-sha2" }
                }));
            }
            let req = CreateRoomRequest {
                name: val["name"].as_str().map(ToOwned::to_owned),
                topic: val["topic"].as_str().map(ToOwned::to_owned),
                room_alias_name: val["room_alias_name"].as_str().map(ToOwned::to_owned),
                preset: val["preset"].as_str().map(ToOwned::to_owned),
                visibility: val["visibility"].as_str().map(ToOwned::to_owned),
                is_direct: val["is_direct"].as_bool().unwrap_or(false),
                invite,
                initial_state,
                creation_content: val.get("creation_content").cloned(),
                room_version: val["room_version"].as_str().map(ToOwned::to_owned),
            };
            let http = self.http();
            match rooms::create_room(&http, &req).await {
                Ok(room_id) => json!({ "room_id": room_id }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn invite_user(&self, room_id: &str, user_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            match rooms::invite_user(&http, room_id, user_id, None).await {
                Ok(()) => "{}".to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn query_devices(&self, user_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            if let Some(c) = self.crypto() {
                let guard = c.lock().await;
                let _ = guard.olm.query_device_keys(&http, &[user_id.to_string()]).await;
            }
            let devs = self.store.list_user_devices(user_id).unwrap_or_default();
            let list: Vec<Value> = devs
                .into_iter()
                .map(|d| {
                    let trust = match d.trust {
                        TrustLevel::Verified => "verified",
                        TrustLevel::CrossSigned => "cross_signed",
                        TrustLevel::Blacklisted => "blacklisted",
                        TrustLevel::IdentityChanged => "identity_changed",
                        TrustLevel::Unverified => "unverified",
                    };
                    json!({
                        "device_id": d.device_id,
                        "display_name": d.display_name,
                        "curve25519_key": d.curve25519_key,
                        "ed25519_key": d.ed25519_key,
                        "trust": trust,
                    })
                })
                .collect();
            json!({ "devices": list }).to_string()
        })
    }

    pub fn start_sas_verification(&self, user_id: &str, device_id: &str) -> String {
        runtime().block_on(async {
            let Some(c) = self.crypto() else {
                return err_json("Crypto machine not initialized");
            };
            let http = self.http();
            match self
                .sas_manager
                .start_verification(&http, &c, user_id, device_id)
                .await
            {
                Ok(upd) => json!({
                    "transaction_id": upd.transaction_id,
                    "user_id": upd.user_id,
                    "device_id": upd.device_id,
                    "phase": upd.phase,
                })
                .to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn confirm_sas_verification(&self, transaction_id: &str) -> String {
        runtime().block_on(async {
            let Some(c) = self.crypto() else {
                return err_json("Crypto machine not initialized");
            };
            let http = self.http();
            match self
                .sas_manager
                .confirm_verification(&http, &c, transaction_id, true)
                .await
            {
                Ok(upd) => {
                    if !upd.secret_requests.is_empty() {
                        let mut pending = self.pending_secret_requests.write().unwrap();
                        for (req_id, name) in upd.secret_requests {
                            pending.insert(req_id, name);
                        }
                    }
                    let verified = upd.phase == "VERIFIED";
                    let phase = if upd.phase == "CONFIRMED" {
                        "MAC_SENT"
                    } else {
                        upd.phase.as_str()
                    };
                    json!({
                        "verified": verified,
                        "phase": phase,
                        "transaction_id": upd.transaction_id,
                    })
                    .to_string()
                }
                Err(e) => err_json(e),
            }
        })
    }

    async fn process_verification_events(
        &self,
        http: &MatrixHttp,
        update: &SyncUpdate,
        decrypted: &[DecryptedToDevice],
    ) -> Vec<Value> {
        let Some(c) = self.crypto() else {
            return Vec::new();
        };
        let events = self
            .sas_manager
            .process_to_device_events(http, &c, update, decrypted)
            .await;
        let mut updates = Vec::with_capacity(events.len());
        for ev in events {
            if !ev.secret_requests.is_empty() {
                let mut pending = self.pending_secret_requests.write().unwrap();
                for (req_id, name) in ev.secret_requests {
                    pending.insert(req_id, name);
                }
            }
            let mut obj = json!({
                "transaction_id": ev.transaction_id,
                "user_id": ev.user_id,
                "device_id": ev.device_id,
                "phase": ev.phase,
            });
            if !ev.emojis.is_empty() {
                let emoji_json: Vec<Value> = ev
                    .emojis
                    .into_iter()
                    .map(|(symbol, description)| json!({ "symbol": symbol, "description": description }))
                    .collect();
                obj["emojis"] = Value::Array(emoji_json);
            }
            if let Some(d) = ev.decimals {
                obj["decimals"] = json!([d.0, d.1, d.2]);
            }
            updates.push(obj);
        }
        updates
    }

    async fn process_secret_gossip_events(
        &self,
        http: &MatrixHttp,
        update: &SyncUpdate,
        decrypted: &[DecryptedToDevice],
    ) {
        let Some(c) = self.crypto() else {
            return;
        };
        let our_user = {
            let guard = c.lock().await;
            guard.olm.user_id.clone()
        };
        if our_user.is_empty() {
            return;
        }

        // 1. Answer incoming m.secret.request from our own VERIFIED devices
        let mut req_contents: Vec<Value> = Vec::new();
        for ev in &update.to_device {
            if ev.event_type == "m.secret.request" && ev.sender == our_user {
                req_contents.push(ev.content.clone());
            }
        }
        for dec in decrypted {
            if dec.event_type == "m.secret.request" && dec.sender == our_user {
                req_contents.push(dec.content.clone());
            }
        }
        for content in req_contents {
            let Ok(req) = parse_secret_request(&content) else {
                continue;
            };
            if !matches!(req.action, SecretRequestAction::Request) {
                continue;
            }
            let Some(secret_name) = req.name.as_deref() else {
                continue;
            };
            let guard = c.lock().await;
            let _ = guard
                .handle_incoming_secret_request(
                    http,
                    &req.requesting_device_id,
                    &req.request_id,
                    secret_name,
                )
                .await;
        }

        // 2. Accept Olm-encrypted m.secret.send from our own VERIFIED devices
        for dec in decrypted {
            if dec.event_type != "m.secret.send" || dec.sender != our_user {
                continue;
            }
            let Ok(ss) = parse_secret_send(&dec.content) else {
                continue;
            };
            let Some(secret_name) = self
                .pending_secret_requests
                .write()
                .unwrap()
                .remove(&ss.request_id)
            else {
                continue;
            };
            let guard = c.lock().await;
            let _ = guard
                .handle_incoming_secret_send(http, dec, &secret_name)
                .await;
        }
    }

    pub fn cancel_verification(&self, transaction_id: &str, reason: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            let _ = self
                .sas_manager
                .cancel_verification(&http, transaction_id, reason, "Cancelled by user")
                .await;
            "{}".to_string()
        })
    }

    pub fn unlock_recovery_key(&self, recovery_key_or_passphrase: &str) -> String {
        runtime().block_on(async {
            let Some(c) = self.crypto() else {
                return err_json("Crypto machine not initialized");
            };
            let http = self.http();
            let mut guard = c.lock().await;
            match guard
                .unlock_recovery_key(&http, recovery_key_or_passphrase)
                .await
            {
                Ok(res) => json!({
                    "unlocked": true,
                    "cross_signed": res.cross_signed,
                    "restored": res.restored_keys,
                })
                .to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn setup_recovery_key(&self, passphrase: &str) -> String {
        runtime().block_on(async {
            let Some(c) = self.crypto() else {
                return err_json("Crypto machine not initialized");
            };
            let http = self.http();
            let pp_opt = (!passphrase.trim().is_empty()).then_some(passphrase.trim());
            let mut guard = c.lock().await;
            match guard.setup_recovery_key(&http, pp_opt).await {
                Ok(res) => json!({
                    "recovery_key": res.recovery_key,
                    "key_id": res.key_id,
                    "backup_version": res.backup_version,
                })
                .to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn restore_key_backup(&self) -> String {
        runtime().block_on(async {
            let info = match self.store.load_backup_info() {
                Ok(i) => i,
                Err(e) => return err_json(e),
            };
            if info.version.is_empty() || info.decryption_key_b64.is_empty() {
                return json!({ "restored": 0 }).to_string();
            }
            let http = self.http();
            let mgr = BackupManager::new(self.pickle_key, Arc::clone(&self.store) as Arc<dyn CryptoStore>);
            match mgr.restore_all_keys(&http, &info.version, &info.decryption_key_b64).await {
                Ok(restored) => json!({ "restored": restored }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn export_room_keys(&self, passphrase: &str, dest_path: &str) -> String {
        let sessions = match self.store.list_all_inbound_megolm() {
            Ok(s) => s,
            Err(e) => return err_json(e),
        };
        let mgr = BackupManager::new(
            self.pickle_key,
            Arc::clone(&self.store) as Arc<dyn CryptoStore>,
        );
        let exported = match mgr.export_stored_sessions(&sessions) {
            Ok(list) => list,
            Err(e) => return err_json(e),
        };
        let count = exported.len();
        match BackupManager::export_encrypted_key_file(&exported, passphrase, 100_000) {
            Ok(text) => {
                if let Err(e) = std::fs::write(dest_path, text) {
                    return err_json(e);
                }
                json!({ "exported": count, "path": dest_path }).to_string()
            }
            Err(e) => err_json(e),
        }
    }

    pub fn import_room_keys(&self, passphrase: &str, src_path: &str) -> String {
        runtime().block_on(async {
            let text = match std::fs::read_to_string(src_path) {
                Ok(t) => t,
                Err(e) => return err_json(e),
            };
            let Some(c) = self.crypto() else {
                return err_json("Crypto machine not initialized");
            };
            let guard = c.lock().await;
            match guard.backup.import_encrypted_key_file(&guard.megolm, &text, passphrase) {
                Ok(imported) => json!({ "imported": imported }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn set_pusher(&self, pusher_json: &str) -> String {
        runtime().block_on(async {
            let val: Value = match serde_json::from_str(pusher_json) {
                Ok(v) => v,
                Err(e) => return err_json(e),
            };
            let http = self.http();
            match rooms::set_pusher(&http, &val).await {
                Ok(()) => "{}".to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn get_turn_server(&self) -> String {
        runtime().block_on(async {
            let http = self.http();
            match discovery::get_turn_server(&http).await {
                Ok(t) => serde_json::to_string(&t).unwrap_or_else(|_| r#"{"uris":[]}"#.to_string()),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn send_to_device(&self, event_type: &str, messages_json: &str) -> String {
        runtime().block_on(async {
            let msgs: BTreeMap<String, BTreeMap<String, Value>> = match serde_json::from_str(messages_json) {
                Ok(m) => m,
                Err(e) => return err_json(e),
            };
            let http = self.http();
            match send_to_device_batch(&http, event_type, &msgs).await {
                Ok(()) => "{}".to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn send_state_event(
        &self,
        room_id: &str,
        event_type: &str,
        state_key: &str,
        content_json: &str,
    ) -> String {
        runtime().block_on(async {
            let content: Value = match serde_json::from_str(content_json) {
                Ok(v) => v,
                Err(e) => return err_json(e),
            };
            let http = self.http();
            match rooms::set_room_state(&http, room_id, event_type, state_key, &content).await {
                Ok(event_id) => json!({ "event_id": event_id }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn get_livekit_token(&self, room_id: &str, service_url: &str) -> String {
        runtime().block_on(async {
            let uid = self
                .client
                .read()
                .unwrap()
                .config
                .user_id
                .clone()
                .unwrap_or_default();
            let did = self
                .client
                .read()
                .unwrap()
                .config
                .device_id
                .clone()
                .unwrap_or_else(|| "WARDANDROID".to_string());
            if uid.is_empty() {
                return err_json("Not logged in");
            }
            let http = self.http();
            let openid = match matrix_rtc::request_openid_token(&http, &uid).await {
                Ok(t) => t,
                Err(e) => return err_json(e),
            };
            match matrix_rtc::exchange_livekit_jwt(&http, service_url, room_id, &did, &openid).await {
                Ok(tok) => json!({
                    "url": tok.url,
                    "jwt": tok.jwt,
                })
                .to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn encryption_diagnostics(&self) -> String {
        let counts = self.store.diagnostics_counts().unwrap_or_default();
        let backup = self.store.load_backup_info().unwrap_or_default();
        let cs = self.store.load_cross_signing().unwrap_or_default();
        let cfg = self.client.read().unwrap().config.clone();
        let mut lines = vec![
            format!("User: {}", cfg.user_id.as_deref().unwrap_or("(none)")),
            format!("Device: {}", cfg.device_id.as_deref().unwrap_or("(none)")),
            format!("Homeserver: {}", cfg.homeserver_url),
            format!("Olm Account: {}", if counts.has_olm_account { "present" } else { "missing" }),
            format!("Olm Sessions: {}", counts.olm_sessions),
            format!("Megolm Inbound: {}", counts.inbound_megolm),
            format!("Megolm Outbound: {}", counts.outbound_megolm),
            format!("Tracked Devices: {}", counts.devices),
            format!(
                "Cross-Signing: {}",
                if cs.master_public.is_some() { "configured" } else { "not configured" }
            ),
            format!(
                "Key Backup: {}",
                if backup.version.is_empty() {
                    "none".to_string()
                } else {
                    format!("v{}", backup.version)
                }
            ),
        ];
        if let Some(ref d) = self.data_dir {
            lines.push(format!("Data Dir: {}", d.display()));
        }
        lines.join("\n")
    }

    fn own_user_id(&self) -> String {
        self.client
            .read()
            .unwrap()
            .config
            .user_id
            .clone()
            .unwrap_or_default()
    }

    pub fn admin_detect_capabilities(&self) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            if uid.is_empty() {
                return err_json("Not logged in");
            }
            let server_name = admin::server_name_from_user_id(&uid).unwrap_or_default();
            let http = self.http();
            let server_opt = (!server_name.is_empty()).then_some(server_name);
            let caps = admin::detect_admin_capabilities(&http, server_opt, Some(&uid)).await;
            let versions = admin::server_versions(&http).await.ok();
            let cs_caps = admin::server_capabilities(&http).await.ok();
            let media_cfg = admin::server_media_config(&http).await.ok();
            let synapse_ver = if caps.synapse_admin {
                admin::server_version(&http).await.ok()
            } else {
                None
            };
            json!({
                "capabilities": caps,
                "synapse_version": synapse_ver,
                "versions": versions,
                "cs_capabilities": cs_caps,
                "media_config": media_cfg,
            })
            .to_string()
        })
    }

    pub fn admin_list_registration_tokens(&self, valid_only: bool) -> String {
        runtime().block_on(async {
            let http = self.http();
            json_result(admin::list_registration_tokens(&http, Some(valid_only)).await)
        })
    }

    pub fn admin_create_registration_token(&self, request_json: &str) -> String {
        runtime().block_on(async {
            let req: CreateRegistrationTokenRequest = if request_json.trim().is_empty() {
                CreateRegistrationTokenRequest::default()
            } else {
                match serde_json::from_str(request_json) {
                    Ok(r) => r,
                    Err(e) => return err_json(e),
                }
            };
            let http = self.http();
            json_result(admin::create_registration_token(&http, &req).await)
        })
    }

    pub fn admin_delete_registration_token(&self, token: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            ok_or_err(admin::delete_registration_token(&http, token).await)
        })
    }

    pub fn admin_list_users(&self, search: &str, limit: i32, from: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            let search_opt = (!search.trim().is_empty()).then_some(search.trim());
            let limit_opt = (limit > 0).then_some(limit as u32);
            let from_opt = (!from.trim().is_empty()).then_some(from.trim());
            json_result(admin::list_users(&http, search_opt, limit_opt, from_opt, None, None).await)
        })
    }

    pub fn admin_whois_user(&self, user_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            let whois_res = admin::whois(&http, user_id).await;
            let synapse_res = admin::get_user(&http, user_id).await;
            match (whois_res, synapse_res) {
                (Ok(w), Ok(s)) => json!({ "whois": w, "synapse_user": s }).to_string(),
                (Ok(w), Err(_)) => json!({ "whois": w }).to_string(),
                (Err(_), Ok(s)) => json!({ "synapse_user": s }).to_string(),
                (Err(e), Err(_)) => err_json(e),
            }
        })
    }

    pub fn admin_upsert_user(&self, user_id: &str, request_json: &str) -> String {
        runtime().block_on(async {
            let req: UpsertSynapseUserRequest = match serde_json::from_str(request_json) {
                Ok(r) => r,
                Err(e) => return err_json(e),
            };
            let http = self.http();
            json_result(admin::upsert_user(&http, user_id, &req).await)
        })
    }

    pub fn admin_deactivate_user(&self, user_id: &str, erase: bool) -> String {
        runtime().block_on(async {
            let http = self.http();
            ok_or_err(admin::deactivate_user(&http, user_id, erase).await)
        })
    }

    pub fn admin_reset_password(
        &self,
        user_id: &str,
        new_password: &str,
        logout_devices: bool,
    ) -> String {
        runtime().block_on(async {
            let http = self.http();
            ok_or_err(admin::reset_password(&http, user_id, new_password, logout_devices).await)
        })
    }

    pub fn admin_list_rooms(&self, search: &str, limit: i32, from: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            let search_opt = (!search.trim().is_empty()).then_some(search.trim());
            let limit_opt = (limit > 0).then_some(limit as u32);
            let from_opt = (!from.trim().is_empty()).then_some(from.trim());
            json_result(admin::list_rooms(&http, search_opt, limit_opt, from_opt).await)
        })
    }

    pub fn admin_delete_room(&self, room_id: &str, request_json: &str) -> String {
        runtime().block_on(async {
            let req: DeleteRoomRequest = if request_json.trim().is_empty() {
                DeleteRoomRequest::default()
            } else {
                match serde_json::from_str(request_json) {
                    Ok(r) => r,
                    Err(e) => return err_json(e),
                }
            };
            let http = self.http();
            json_result(admin::delete_room(&http, room_id, &req).await)
        })
    }

    pub fn admin_make_room_admin(&self, room_id: &str, user_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            ok_or_err(admin::make_room_admin(&http, room_id, user_id).await)
        })
    }

    pub fn admin_send_server_notice(&self, user_id: &str, body: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            match admin::send_server_notice(&http, user_id, body, None).await {
                Ok(event_id) => json!({ "event_id": event_id }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn admin_purge_media_cache(&self, before_ts_ms: i64) -> String {
        runtime().block_on(async {
            let ts = if before_ts_ms > 0 {
                before_ts_ms as u64
            } else {
                chrono_now_ms()
            };
            let http = self.http();
            json_result(admin::purge_media_cache(&http, ts).await)
        })
    }

    pub fn admin_list_federation_destinations(&self, limit: i32, from: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            let limit_opt = (limit > 0).then_some(limit as u32);
            let from_opt = (!from.trim().is_empty()).then_some(from.trim());
            json_result(admin::list_federation_destinations(&http, limit_opt, from_opt).await)
        })
    }

    pub fn admin_send_room_command(&self, admin_room_id: &str, command: &str) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            if uid.is_empty() {
                return err_json("Not logged in");
            }
            let http = self.http();
            json_result(
                admin::send_admin_room_command(&http, admin_room_id, command, Some(&uid), 5_000)
                    .await,
            )
        })
    }

    pub fn list_devices(&self) -> String {
        runtime().block_on(async {
            let http = self.http();
            match admin::list_devices(&http).await {
                Ok(devices) => json!({ "devices": devices }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn rename_device(&self, device_id: &str, display_name: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            ok_or_err(admin::rename_device(&http, device_id, display_name).await)
        })
    }

    pub fn delete_devices(&self, device_ids_json: &str, password: &str) -> String {
        runtime().block_on(async {
            let ids: Vec<String> = match serde_json::from_str(device_ids_json) {
                Ok(v) => v,
                Err(e) => return err_json(e),
            };
            let uid = self.own_user_id();
            let http = self.http();
            let first_auth = auth::build_uiaa_password_auth(&uid, password, None);
            match admin::delete_devices(&http, &ids, first_auth).await {
                Ok(None) => "{}".to_string(),
                Ok(Some(uiaa)) => {
                    if let Some(ref sess) = uiaa.session
                        && let Some(retry_auth) =
                            auth::build_uiaa_password_auth(&uid, password, Some(sess))
                    {
                        match admin::delete_devices(&http, &ids, Some(retry_auth)).await {
                            Ok(None) => return "{}".to_string(),
                            Ok(Some(uiaa2)) => return json!({ "uiaa": uiaa2 }).to_string(),
                            Err(e) => return err_json(e),
                        }
                    }
                    json!({ "uiaa": uiaa }).to_string()
                }
                Err(e) => err_json(e),
            }
        })
    }

    pub fn get_ignored_users(&self) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            if uid.is_empty() {
                return err_json("Not logged in");
            }
            let http = self.http();
            match admin::get_ignored_users(&http, &uid).await {
                Ok(users) => json!({ "users": users }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn set_ignored_users(&self, user_ids_json: &str) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            if uid.is_empty() {
                return err_json("Not logged in");
            }
            let users: Vec<String> = match serde_json::from_str(user_ids_json) {
                Ok(v) => v,
                Err(e) => return err_json(e),
            };
            let http = self.http();
            ok_or_err(admin::set_ignored_users(&http, &uid, &users).await)
        })
    }

    pub fn add_space_child(
        &self,
        space_id: &str,
        child_room_id: &str,
        via_json: &str,
        suggested: bool,
    ) -> String {
        runtime().block_on(async {
            let via: Vec<String> = if via_json.trim().is_empty() {
                Vec::new()
            } else {
                match serde_json::from_str(via_json) {
                    Ok(v) => v,
                    Err(e) => return err_json(e),
                }
            };
            let http = self.http();
            match admin::add_space_child(&http, space_id, child_room_id, &via, None, suggested)
                .await
            {
                Ok(event_id) => json!({ "event_id": event_id }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn remove_space_child(&self, space_id: &str, child_room_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            match admin::remove_space_child(&http, space_id, child_room_id).await {
                Ok(event_id) => json!({ "event_id": event_id }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn change_password(
        &self,
        old_password: &str,
        new_password: &str,
        logout_devices: bool,
    ) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            let auth_payload = build_uiaa_password_auth(&uid, old_password);
            let http = self.http();
            ok_or_err(auth::change_password(&http, new_password, logout_devices, auth_payload).await)
        })
    }

    pub fn update_profile(
        &self,
        display_name: &str,
        avatar_file_path: &str,
        avatar_mime_type: &str,
    ) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            if uid.is_empty() {
                return err_json("Not logged in");
            }
            let http = self.http();
            if !display_name.is_empty()
                && let Err(e) = rooms::set_displayname(&http, &uid, display_name).await
            {
                return err_json(e);
            }
            let mut uploaded_mxc: Option<String> = None;
            if !avatar_file_path.trim().is_empty() {
                let bytes = match std::fs::read(avatar_file_path) {
                    Ok(b) => b,
                    Err(e) => return err_json(e),
                };
                let mime = if avatar_mime_type.trim().is_empty() {
                    "image/png"
                } else {
                    avatar_mime_type.trim()
                };
                let fname = Path::new(avatar_file_path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or("avatar.png");
                let uri = match media::upload_media(&http, bytes, mime, Some(fname)).await {
                    Ok(u) => u,
                    Err(e) => return err_json(e),
                };
                if let Err(e) = rooms::set_avatar_url(&http, &uid, uri.as_str()).await {
                    return err_json(e);
                }
                uploaded_mxc = Some(uri.as_str().to_string());
            }
            json!({
                "displayname": display_name,
                "avatar_url": uploaded_mxc,
            })
            .to_string()
        })
    }

    pub fn get_or_create_saved_messages_room(&self) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            if uid.is_empty() {
                return err_json("Not logged in");
            }
            let http = self.http();
            match admin::get_or_create_saved_messages_room(&http, &uid, true).await {
                Ok(room_id) => json!({ "room_id": room_id }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn logout_device(&self, all_devices: bool) -> String {
        runtime().block_on(async {
            let http = self.http();
            ok_or_err(admin::logout_device(&http, all_devices).await)
        })
    }

    pub fn search_user_directory(&self, query: &str, limit: i32) -> String {
        runtime().block_on(async {
            let http = self.http();
            let lim = if limit > 0 { limit as u32 } else { 20 };
            match rooms::search_user_directory(&http, query, lim).await {
                Ok(resp) => {
                    let results: Vec<Value> = resp
                        .results
                        .into_iter()
                        .map(|u| {
                            json!({
                                "user_id": u.user_id,
                                "display_name": u.display_name,
                                "avatar_url": u.avatar_url,
                            })
                        })
                        .collect();
                    json!({
                        "results": results,
                        "limited": resp.limited,
                    })
                    .to_string()
                }
                Err(e) => err_json(e),
            }
        })
    }

    pub fn list_public_rooms(&self, server: &str, search: &str, limit: i32) -> String {
        runtime().block_on(async {
            let http = self.http();
            let srv = (!server.trim().is_empty()).then_some(server.trim());
            let q = (!search.trim().is_empty()).then_some(search.trim());
            let lim = if limit > 0 { limit as u32 } else { 25 };
            match rooms::get_public_rooms(&http, srv, q, lim, None).await {
                Ok(resp) => {
                    let chunk: Vec<Value> = resp
                        .chunk
                        .into_iter()
                        .map(|r| {
                            json!({
                                "room_id": r.room_id,
                                "name": r.name,
                                "topic": r.topic,
                                "canonical_alias": r.canonical_alias,
                                "avatar_url": r.avatar_url,
                                "num_joined_members": r.num_joined_members,
                                "world_readable": r.world_readable,
                                "guest_can_join": r.guest_can_join,
                                "room_type": r.room_type,
                            })
                        })
                        .collect();
                    json!({
                        "chunk": chunk,
                        "next_batch": resp.next_batch,
                        "total_room_count_estimate": resp.total_room_count_estimate,
                    })
                    .to_string()
                }
                Err(e) => err_json(e),
            }
        })
    }

    pub fn create_dm(&self, user_id: &str) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            if uid.is_empty() {
                return err_json("Not logged in");
            }
            let http = self.http();
            match rooms::create_dm(&http, &uid, user_id, true).await {
                Ok(room_id) => json!({ "room_id": room_id }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    // ---- Wave 1 Element Matrix Parity: Polls, Threads, Pinned ----

    pub fn send_poll_start(
        &self,
        room_id: &str,
        question: &str,
        answers_json: &str,
        kind: &str,
        max_selections: i32,
    ) -> String {
        runtime().block_on(async {
            let answers = match parse_poll_answers(answers_json) {
                Ok(a) if !a.is_empty() => a,
                Ok(_) => return err_json("Poll answers cannot be empty"),
                Err(e) => return err_json(e),
            };
            let poll_kind = match kind.trim().to_ascii_lowercase().as_str() {
                "" | "disclosed" | "m.poll.disclosed" | "org.matrix.msc3381.poll.disclosed" => {
                    PollKind::Disclosed
                }
                "undisclosed" | "m.poll.undisclosed" | "org.matrix.msc3381.poll.undisclosed" => {
                    PollKind::Undisclosed
                }
                other => return err_json(format!("Unsupported poll kind: {other}")),
            };
            let content = messaging::build_poll_start_content(
                question,
                &answers,
                poll_kind,
                max_selections.max(1) as u32,
            );
            event_id_result(
                self.send_room_payload(room_id, "org.matrix.msc3381.poll.start", content)
                    .await,
            )
        })
    }

    pub fn send_poll_response(
        &self,
        room_id: &str,
        poll_event_id: &str,
        answer_ids_json: &str,
    ) -> String {
        runtime().block_on(async {
            if let Err(e) = messaging::validate_event_id(poll_event_id) {
                return err_json(e);
            }
            let answer_ids: Vec<String> = match serde_json::from_str(answer_ids_json) {
                Ok(v) => v,
                Err(e) => return err_json(format!("Invalid answer_ids JSON: {e}")),
            };
            let content = messaging::build_poll_response_content(poll_event_id.trim(), &answer_ids);
            event_id_result(
                self.send_room_payload(room_id, "org.matrix.msc3381.poll.response", content)
                    .await,
            )
        })
    }

    pub fn send_poll_end(&self, room_id: &str, poll_event_id: &str, text: &str) -> String {
        runtime().block_on(async {
            if let Err(e) = messaging::validate_event_id(poll_event_id) {
                return err_json(e);
            }
            let msg = if text.trim().is_empty() {
                "Poll ended"
            } else {
                text
            };
            let content = messaging::build_poll_end_content(poll_event_id.trim(), msg);
            event_id_result(
                self.send_room_payload(room_id, "org.matrix.msc3381.poll.end", content)
                    .await,
            )
        })
    }

    pub fn get_threads(&self, room_id: &str, from_token: &str, limit: i32) -> String {
        runtime().block_on(async {
            let http = self.http();
            match messaging::get_threads(&http, room_id, opt_str(from_token), limit.max(1) as u32)
                .await
            {
                Ok(resp) => json!({
                    "chunk": resp.chunk,
                    "next_batch": resp.next_batch,
                })
                .to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn send_thread_reply(
        &self,
        room_id: &str,
        thread_root_id: &str,
        body: &str,
        html_body: &str,
        reply_to_event_id: &str,
    ) -> String {
        runtime().block_on(async {
            if let Err(e) = messaging::validate_event_id(thread_root_id) {
                return err_json(e);
            }
            let clean_reply = reply_to_event_id.trim();
            if !clean_reply.is_empty()
                && let Err(e) = messaging::validate_event_id(clean_reply)
            {
                return err_json(e);
            }
            let custom_html = (!html_body.trim().is_empty()).then_some(html_body.trim());
            let mentions = ward_matrix::html::extract_mentions(body, custom_html);
            let mentions_ref = (!mentions.user_ids.is_empty() || mentions.room).then_some(&mentions);
            let content = messaging::build_thread_reply_content_with_options(
                body,
                "m.text",
                custom_html,
                thread_root_id.trim(),
                (!clean_reply.is_empty()).then_some(clean_reply),
                mentions_ref,
            );
            event_id_result(
                self.send_room_payload(room_id, "m.room.message", content)
                    .await,
            )
        })
    }

    pub fn send_thread_read_receipt(
        &self,
        room_id: &str,
        thread_id: &str,
        event_id: &str,
        receipt_type: &str,
    ) -> String {
        runtime().block_on(async {
            let http = self.http();
            let rt = if receipt_type.trim().is_empty() {
                "m.read"
            } else {
                receipt_type.trim()
            };
            ok_or_err(
                messaging::send_read_receipt(&http, room_id, event_id, rt, opt_str(thread_id))
                    .await,
            )
        })
    }

    pub fn set_pinned_events(&self, room_id: &str, event_ids_json: &str) -> String {
        runtime().block_on(async {
            let pinned: Vec<String> = match serde_json::from_str(event_ids_json) {
                Ok(v) => v,
                Err(e) => return err_json(format!("Invalid pinned event IDs JSON: {e}")),
            };
            let http = self.http();
            event_id_result(rooms::set_pinned_events(&http, room_id, &pinned).await)
        })
    }

    // ---- Wave 1 Element Matrix Parity: Room Settings & Moderation ----

    pub fn update_power_levels(&self, room_id: &str, patch_json: &str) -> String {
        runtime().block_on(async {
            let patch: Value = match serde_json::from_str::<Value>(patch_json) {
                Ok(v) if v.is_object() => v,
                Ok(_) => return err_json("Power levels patch must be a JSON object"),
                Err(e) => return err_json(format!("Invalid power levels JSON: {e}")),
            };
            let http = self.http();
            event_id_result(
                rooms::update_power_levels(&http, room_id, |current| {
                    merge_json_patch(current, &patch);
                })
                .await,
            )
        })
    }

    pub fn set_room_avatar(&self, room_id: &str, mxc_url: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            event_id_result(rooms::set_room_avatar(&http, room_id, opt_str(mxc_url)).await)
        })
    }

    pub fn set_join_rules(&self, room_id: &str, join_rule: &str, allow_json: &str) -> String {
        runtime().block_on(async {
            let rule = match join_rule.trim().to_ascii_lowercase().as_str() {
                "public" => JoinRule::Public,
                "invite" => JoinRule::Invite,
                "knock" => JoinRule::Knock,
                "restricted" => JoinRule::Restricted,
                "knock_restricted" => JoinRule::KnockRestricted,
                other => return err_json(format!("Unsupported join rule: {other}")),
            };
            let allow: Vec<JoinAllowRule> = if allow_json.trim().is_empty() {
                Vec::new()
            } else {
                match serde_json::from_str(allow_json) {
                    Ok(v) => v,
                    Err(e) => return err_json(format!("Invalid join allow rules JSON: {e}")),
                }
            };
            let http = self.http();
            event_id_result(rooms::set_join_rules(&http, room_id, rule, &allow).await)
        })
    }

    pub fn set_history_visibility(&self, room_id: &str, visibility: &str) -> String {
        runtime().block_on(async {
            let vis = match visibility.trim().to_ascii_lowercase().as_str() {
                "world_readable" => HistoryVisibility::WorldReadable,
                "shared" => HistoryVisibility::Shared,
                "invited" => HistoryVisibility::Invited,
                "joined" => HistoryVisibility::Joined,
                other => return err_json(format!("Unsupported history visibility: {other}")),
            };
            let http = self.http();
            event_id_result(rooms::set_history_visibility(&http, room_id, vis).await)
        })
    }

    pub fn set_guest_access(&self, room_id: &str, guest_access: &str) -> String {
        runtime().block_on(async {
            let ga = match guest_access.trim().to_ascii_lowercase().as_str() {
                "can_join" => GuestAccess::CanJoin,
                "forbidden" => GuestAccess::Forbidden,
                other => return err_json(format!("Unsupported guest access: {other}")),
            };
            let http = self.http();
            event_id_result(rooms::set_guest_access(&http, room_id, ga).await)
        })
    }

    pub fn put_room_alias(&self, room_alias: &str, room_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            ok_or_err(rooms::put_room_alias(&http, room_alias, room_id).await)
        })
    }

    pub fn delete_room_alias(&self, room_alias: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            ok_or_err(rooms::delete_room_alias(&http, room_alias).await)
        })
    }

    pub fn set_canonical_and_alt_aliases(
        &self,
        room_id: &str,
        alias: &str,
        alt_aliases_json: &str,
    ) -> String {
        runtime().block_on(async {
            let alt_aliases: Vec<String> = if alt_aliases_json.trim().is_empty() {
                Vec::new()
            } else {
                match serde_json::from_str(alt_aliases_json) {
                    Ok(v) => v,
                    Err(e) => return err_json(format!("Invalid alt_aliases JSON: {e}")),
                }
            };
            let http = self.http();
            event_id_result(
                rooms::set_canonical_and_alt_aliases(&http, room_id, opt_str(alias), &alt_aliases)
                    .await,
            )
        })
    }

    pub fn set_room_directory_visibility(&self, room_id: &str, visibility: &str) -> String {
        runtime().block_on(async {
            let vis = match visibility.trim().to_ascii_lowercase().as_str() {
                "public" => DirectoryVisibility::Public,
                "private" => DirectoryVisibility::Private,
                other => return err_json(format!("Unsupported directory visibility: {other}")),
            };
            let http = self.http();
            ok_or_err(rooms::set_room_directory_visibility(&http, room_id, vis).await)
        })
    }

    pub fn get_banned_members(&self, room_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            match rooms::get_banned_members(&http, room_id).await {
                Ok(members) => json!({ "members": members }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn get_knocking_members(&self, room_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            match rooms::get_knocking_members(&http, room_id).await {
                Ok(members) => json!({ "members": members }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn set_server_acl(
        &self,
        room_id: &str,
        allow_json: &str,
        deny_json: &str,
        allow_ip_literals: bool,
    ) -> String {
        runtime().block_on(async {
            let allow: Vec<String> = if allow_json.trim().is_empty() {
                Vec::new()
            } else {
                match serde_json::from_str(allow_json) {
                    Ok(v) => v,
                    Err(e) => return err_json(format!("Invalid ACL allow JSON: {e}")),
                }
            };
            let deny: Vec<String> = if deny_json.trim().is_empty() {
                Vec::new()
            } else {
                match serde_json::from_str(deny_json) {
                    Ok(v) => v,
                    Err(e) => return err_json(format!("Invalid ACL deny JSON: {e}")),
                }
            };
            let http = self.http();
            event_id_result(
                rooms::set_server_acl(&http, room_id, &allow, &deny, allow_ip_literals).await,
            )
        })
    }

    pub fn set_room_member_profile(
        &self,
        room_id: &str,
        user_id: &str,
        display_name: &str,
        avatar_url: &str,
    ) -> String {
        runtime().block_on(async {
            let http = self.http();
            event_id_result(
                rooms::set_room_member_profile(
                    &http,
                    room_id,
                    user_id,
                    opt_str(display_name),
                    opt_str(avatar_url),
                )
                .await,
            )
        })
    }

    pub fn forget_room(&self, room_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            ok_or_err(rooms::forget_room(&http, room_id).await)
        })
    }

    pub fn peek_room_state(&self, room_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            match rooms::peek_room_state(&http, room_id).await {
                Ok(state) => json!({ "state": state }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn peek_room_messages(
        &self,
        room_id: &str,
        from_token: &str,
        to_token: &str,
        dir: &str,
        limit: i32,
        filter_json: &str,
    ) -> String {
        runtime().block_on(async {
            let http = self.http();
            let d = if dir.trim().is_empty() { "b" } else { dir.trim() };
            match rooms::peek_room_messages(
                &http,
                room_id,
                opt_str(from_token),
                opt_str(to_token),
                d,
                Some(limit.max(1) as u32),
                opt_str(filter_json),
            )
            .await
            {
                Ok(resp) => json!({
                    "start": resp.start,
                    "end": resp.end,
                    "chunk": resp.chunk,
                    "state": resp.state,
                })
                .to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    // ---- Wave 1 Element Matrix Parity: Messaging & Discovery ----

    pub fn get_relations(
        &self,
        room_id: &str,
        event_id: &str,
        rel_type: &str,
        from_token: &str,
        limit: i32,
    ) -> String {
        runtime().block_on(async {
            let http = self.http();
            match messaging::get_relations(
                &http,
                room_id,
                event_id,
                opt_str(rel_type),
                opt_str(from_token),
                limit.max(1) as u32,
            )
            .await
            {
                Ok(resp) => json!({
                    "chunk": resp.chunk,
                    "next_batch": resp.next_batch,
                    "prev_batch": resp.prev_batch,
                })
                .to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn get_room_event(&self, room_id: &str, event_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            json_result(rooms::get_room_event(&http, room_id, event_id).await)
        })
    }

    pub fn get_event_context(
        &self,
        room_id: &str,
        event_id: &str,
        limit: i32,
        filter_json: &str,
    ) -> String {
        runtime().block_on(async {
            let http = self.http();
            match rooms::get_event_context(
                &http,
                room_id,
                event_id,
                Some(limit.max(1) as u32),
                opt_str(filter_json),
            )
            .await
            {
                Ok(resp) => json!({
                    "start": resp.start,
                    "end": resp.end,
                    "event": resp.event,
                    "events_before": resp.events_before,
                    "events_after": resp.events_after,
                    "state": resp.state,
                })
                .to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn timestamp_to_event(&self, room_id: &str, ts_ms: i64, dir: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            let d = if dir.trim().is_empty() { "f" } else { dir.trim() };
            match rooms::timestamp_to_event(&http, room_id, ts_ms.max(0) as u64, d).await {
                Ok(resp) => json!({
                    "event_id": resp.event_id,
                    "origin_server_ts": resp.origin_server_ts,
                })
                .to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn search_room_events(
        &self,
        search_term: &str,
        keys_json: &str,
        filter_json: &str,
        order_by: &str,
        next_batch: &str,
    ) -> String {
        runtime().block_on(async {
            let keys: Vec<String> = if keys_json.trim().is_empty() {
                Vec::new()
            } else {
                match serde_json::from_str(keys_json) {
                    Ok(v) => v,
                    Err(e) => return err_json(format!("Invalid keys JSON: {e}")),
                }
            };
            let filter: Option<Value> = if filter_json.trim().is_empty() {
                None
            } else {
                match serde_json::from_str(filter_json) {
                    Ok(v) => Some(v),
                    Err(e) => return err_json(format!("Invalid filter JSON: {e}")),
                }
            };
            let req = SearchRoomEventsRequest {
                search_term: search_term.to_string(),
                keys,
                filter,
                order_by: opt_str(order_by).map(str::to_string),
                next_batch: opt_str(next_batch).map(str::to_string),
            };
            let http = self.http();
            json_result(rooms::search_room_events(&http, &req).await)
        })
    }

    pub fn report_event(&self, room_id: &str, event_id: &str, score: i32, reason: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            ok_or_err(rooms::report_event(&http, room_id, event_id, score, reason).await)
        })
    }

    pub fn send_sticker(
        &self,
        room_id: &str,
        body: &str,
        mxc_url: &str,
        encrypted_file_json: &str,
        info_json: &str,
    ) -> String {
        runtime().block_on(async {
            let enc_file: Option<Value> = if encrypted_file_json.trim().is_empty() {
                None
            } else {
                match serde_json::from_str(encrypted_file_json) {
                    Ok(v) => Some(v),
                    Err(e) => return err_json(format!("Invalid encrypted_file JSON: {e}")),
                }
            };
            let info: MediaInfo = if info_json.trim().is_empty() {
                MediaInfo::default()
            } else {
                match serde_json::from_str(info_json) {
                    Ok(v) => v,
                    Err(e) => return err_json(format!("Invalid sticker info JSON: {e}")),
                }
            };
            let content = messaging::build_sticker_content(
                body,
                opt_str(mxc_url),
                enc_file.as_ref(),
                &info,
            );
            event_id_result(self.send_room_payload(room_id, "m.sticker", content).await)
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn send_location(
        &self,
        room_id: &str,
        body: &str,
        lat: f64,
        lon: f64,
        uncertainty: f64,
        description: &str,
        ts_ms: i64,
    ) -> String {
        runtime().block_on(async {
            let content = messaging::build_location_content(
                body,
                lat,
                lon,
                (uncertainty >= 0.0).then_some(uncertainty),
                opt_str(description),
                (ts_ms > 0).then_some(ts_ms as u64),
            );
            event_id_result(
                self.send_room_payload(room_id, "m.room.message", content)
                    .await,
            )
        })
    }

    pub fn preview_url(&self, url: &str, ts_ms: i64) -> String {
        runtime().block_on(async {
            let http = self.http();
            json_result(media::preview_url(&http, url, (ts_ms > 0).then_some(ts_ms as u64)).await)
        })
    }

    // ---- Wave 1 Element Matrix Parity: Account Data, Push, Emotes, Widgets ----

    pub fn put_room_tag(&self, room_id: &str, tag: &str, order: f64) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            if uid.is_empty() {
                return err_json("Not logged in");
            }
            let http = self.http();
            ok_or_err(
                rooms::put_room_tag(&http, &uid, room_id, tag, (order >= 0.0).then_some(order))
                    .await,
            )
        })
    }

    pub fn delete_room_tag(&self, room_id: &str, tag: &str) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            if uid.is_empty() {
                return err_json("Not logged in");
            }
            let http = self.http();
            ok_or_err(rooms::delete_room_tag(&http, &uid, room_id, tag).await)
        })
    }

    pub fn set_marked_unread(&self, room_id: &str, unread: bool) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            if uid.is_empty() {
                return err_json("Not logged in");
            }
            let http = self.http();
            ok_or_err(rooms::set_marked_unread(&http, &uid, room_id, unread).await)
        })
    }

    pub fn get_push_rules(&self) -> String {
        runtime().block_on(async {
            let http = self.http();
            json_result(push_rules::get_push_rules(&http).await)
        })
    }

    pub fn set_room_notification_level(&self, room_id: &str, level: &str) -> String {
        runtime().block_on(async {
            let lvl = match level.trim().to_ascii_lowercase().as_str() {
                "all" => RoomNotificationLevel::All,
                "mentions" => RoomNotificationLevel::Mentions,
                "mute" => RoomNotificationLevel::Mute,
                other => return err_json(format!("Unsupported notification level: {other}")),
            };
            let http = self.http();
            ok_or_err(push_rules::set_room_notification_level(&http, room_id, lvl).await)
        })
    }

    pub fn set_keyword_push_rule(&self, keyword: &str, notify: bool, highlight: bool) -> String {
        runtime().block_on(async {
            let http = self.http();
            ok_or_err(push_rules::set_keyword_push_rule(&http, keyword, notify, highlight).await)
        })
    }

    pub fn delete_keyword_push_rule(&self, keyword: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            ok_or_err(push_rules::delete_keyword_push_rule(&http, keyword).await)
        })
    }

    pub fn get_user_emotes(&self) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            if uid.is_empty() {
                return err_json("Not logged in");
            }
            let http = self.http();
            json_result(emotes::get_user_emotes(&http, &uid).await)
        })
    }

    pub fn get_room_emotes(&self, room_id: &str, state_key: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            json_result(emotes::get_room_emotes(&http, room_id, state_key).await)
        })
    }

    pub fn set_room_widget(&self, room_id: &str, widget_json: &str, legacy_type: bool) -> String {
        runtime().block_on(async {
            let widget: WidgetInfo = match serde_json::from_str(widget_json) {
                Ok(w) => w,
                Err(e) => return err_json(format!("Invalid widget JSON: {e}")),
            };
            let http = self.http();
            event_id_result(widgets::set_room_widget(&http, room_id, &widget, legacy_type).await)
        })
    }

    pub fn remove_room_widget(
        &self,
        room_id: &str,
        widget_id: &str,
        legacy_type: bool,
    ) -> String {
        runtime().block_on(async {
            let http = self.http();
            event_id_result(widgets::remove_room_widget(&http, room_id, widget_id, legacy_type).await)
        })
    }

    // ---- Wave 1 Element Matrix Parity: Auth & E2EE ----

    pub fn list_3pids(&self) -> String {
        runtime().block_on(async {
            let http = self.http();
            match auth::list_3pids(&http).await {
                Ok(threepids) => json!({ "threepids": threepids }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn request_email_token(
        &self,
        client_secret: &str,
        email: &str,
        send_attempt: i32,
        next_link: &str,
    ) -> String {
        runtime().block_on(async {
            let http = self.http();
            match auth::request_email_token(
                &http,
                client_secret,
                email,
                send_attempt.max(1) as u32,
                opt_str(next_link),
            )
            .await
            {
                Ok(resp) => json!({
                    "sid": resp.sid,
                    "submit_url": resp.submit_url,
                })
                .to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn add_3pid(&self, client_secret: &str, sid: &str, auth_json: &str) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            let auth_val = if auth_json.trim().is_empty() {
                None
            } else {
                build_uiaa_password_auth(&uid, auth_json)
            };
            let http = self.http();
            match auth::add_3pid(&http, client_secret, sid, auth_val).await {
                Ok(None) => json!({ "completed": true }).to_string(),
                Ok(Some(uiaa)) => json!({ "completed": false, "uiaa": uiaa }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn delete_3pid(&self, medium: &str, address: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            match auth::delete_3pid(&http, medium, address).await {
                Ok(res) => json!({ "id_server_unbind_result": res }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn deactivate_account(&self, erase: bool, auth_json: &str) -> String {
        runtime().block_on(async {
            let uid = self.own_user_id();
            let auth_val = if auth_json.trim().is_empty() {
                None
            } else {
                build_uiaa_password_auth(&uid, auth_json)
            };
            let http = self.http();
            match auth::deactivate_account_uiaa(&http, erase, auth_val).await {
                Ok(None) => json!({ "completed": true }).to_string(),
                Ok(Some(uiaa)) => json!({ "completed": false, "uiaa": uiaa }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn refresh_access_token(&self, refresh_token: &str) -> String {
        runtime().block_on(async {
            let rt = if !refresh_token.trim().is_empty() {
                refresh_token.trim().to_string()
            } else {
                self.client
                    .read()
                    .unwrap()
                    .config
                    .refresh_token
                    .clone()
                    .unwrap_or_default()
            };
            if rt.is_empty() {
                return err_json("No refresh_token available");
            }
            let http = self.http();
            let old_access = http.access_token().await;
            let (access_token, next_refresh_opt, expires_in_ms) = match refresh_tokens_with_fallback(
                &http,
                &rt,
                &self.oidc_token_endpoint,
                &self.oidc_client_id,
            )
            .await
            {
                Ok(v) => v,
                Err(e) => return err_json(e),
            };
            let next_refresh = next_refresh_opt
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| rt.clone());

            if let Err(e) = self.store.record_token_rotation(
                old_access.as_deref(),
                &rt,
                &access_token,
                &next_refresh,
                expires_in_ms,
            ) {
                tracing::warn!("Failed to persist refreshed Matrix tokens to SQLite store: {e}");
            }
            *self.refreshed_tokens.lock().unwrap() = None;

            {
                let mut guard = self.client.write().unwrap();
                guard.config.access_token = Some(access_token.clone());
                guard.config.refresh_token = Some(next_refresh.clone());
            }

            json!({
                "access_token": access_token,
                "refresh_token": next_refresh,
                "expires_in_ms": expires_in_ms.unwrap_or(0),
            })
            .to_string()
        })
    }

    pub fn upload_room_keys_to_backup(
        &self,
        version: &str,
        public_key_b64: &str,
        batch_size: i32,
    ) -> String {
        runtime().block_on(async {
            let Some(c) = self.crypto() else {
                return err_json("Crypto machine not initialized");
            };
            let http = self.http();
            let guard = c.lock().await;
            match guard
                .upload_backup_keys_auto(
                    &http,
                    opt_str(version),
                    opt_str(public_key_b64),
                    batch_size.max(1) as usize,
                )
                .await
            {
                Ok((uploaded, ver)) => json!({ "uploaded": uploaded, "version": ver }).to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn request_missing_secrets(
        &self,
        secret_names_json: &str,
        target_user_id: &str,
        target_device_id: &str,
    ) -> String {
        runtime().block_on(async {
            let Some(c) = self.crypto() else {
                return err_json("Crypto machine not initialized");
            };
            let names: Vec<String> = if secret_names_json.trim().is_empty() {
                Vec::new()
            } else {
                match serde_json::from_str(secret_names_json) {
                    Ok(v) => v,
                    Err(e) => return err_json(format!("Invalid secret_names JSON: {e}")),
                }
            };
            let http = self.http();
            let guard = c.lock().await;
            match guard
                .request_secrets(
                    &http,
                    &names,
                    opt_str(target_user_id),
                    opt_str(target_device_id),
                )
                .await
            {
                Ok(sent) => {
                    let mut pending = self.pending_secret_requests.write().unwrap();
                    let mut requested = Vec::with_capacity(sent.len());
                    let mut request_ids = Vec::with_capacity(sent.len());
                    for (req_id, name) in sent {
                        pending.insert(req_id.clone(), name.clone());
                        request_ids.push(req_id);
                        requested.push(name);
                    }
                    json!({
                        "requested": requested,
                        "request_ids": request_ids,
                    })
                    .to_string()
                }
                Err(e) => err_json(e),
            }
        })
    }

    pub fn evaluate_user_trust(
        &self,
        user_id: &str,
        current_master_key: &str,
        pinned_master_key: &str,
        master_key_json: &str,
        our_usk_pub: &str,
    ) -> String {
        runtime().block_on(async {
            let Some(c) = self.crypto() else {
                return err_json("Crypto machine not initialized");
            };
            let mk_val: Option<Value> = if master_key_json.trim().is_empty() {
                None
            } else {
                match serde_json::from_str(master_key_json) {
                    Ok(v) => Some(v),
                    Err(e) => return err_json(format!("Invalid master_key JSON: {e}")),
                }
            };
            let guard = c.lock().await;
            let level = guard.cross_signing.evaluate_user_trust(
                user_id,
                opt_str(current_master_key),
                opt_str(pinned_master_key),
                mk_val.as_ref(),
                opt_str(our_usk_pub),
            );
            json!({ "trust_level": level }).to_string()
        })
    }

    pub fn send_timeline_event(&self, room_id: &str, event_type: &str, content_json: &str) -> String {
        runtime().block_on(async {
            let content: Value = match serde_json::from_str(content_json) {
                Ok(v) => v,
                Err(e) => return err_json(format!("Invalid content JSON: {e}")),
            };
            event_id_result(self.send_room_payload(room_id, event_type, content).await)
        })
    }

    pub fn send_media_message(
        &self,
        room_id: &str,
        file_path: &str,
        mime_type: &str,
        filename: &str,
        caption: &str,
        encrypt: bool,
    ) -> String {
        runtime().block_on(async {
            let bytes = match std::fs::read(file_path) {
                Ok(b) => b,
                Err(e) => return err_json(e),
            };
            let size = bytes.len();
            let room_enc = self
                .store
                .get_room_encryption(room_id)
                .map(|r| r.encrypted)
                .unwrap_or(false)
                || self
                    .room_meta
                    .read()
                    .unwrap()
                    .get(room_id)
                    .map(|m| m.encrypted)
                    .unwrap_or(false);
            let actual_enc = encrypt || room_enc;
            let http = self.http();
            let fname = (!filename.is_empty()).then_some(filename);

            let (uri, enc_file_opt) = if actual_enc {
                let (ct, mut ef) = match media::encrypt_attachment(&bytes) {
                    Ok(v) => v,
                    Err(e) => return err_json(e),
                };
                match media::upload_media(&http, ct, "application/octet-stream", None).await {
                    Ok(u) => {
                        ef.url = u.clone();
                        (u, Some(ef))
                    }
                    Err(e) => return err_json(e),
                }
            } else {
                match media::upload_media(&http, bytes, mime_type, fname).await {
                    Ok(u) => (u, None),
                    Err(e) => return err_json(e),
                }
            };

            let msgtype = if mime_type.starts_with("image/") {
                "m.image"
            } else if mime_type.starts_with("video/") {
                "m.video"
            } else if mime_type.starts_with("audio/") {
                "m.audio"
            } else {
                "m.file"
            };
            let enc_val = enc_file_opt
                .as_ref()
                .and_then(|ef| serde_json::to_value(ef).ok());
            let content = messaging::build_media_content(
                msgtype,
                filename,
                caption,
                mime_type,
                size as u64,
                if enc_val.is_some() { None } else { Some(&uri) },
                enc_val.as_ref(),
                msgtype == "m.audio" && filename.starts_with("voice-"),
            );

            match self.send_room_payload(room_id, "m.room.message", content).await {
                Ok(event_id) => json!({
                    "event_id": event_id,
                    "content_uri": uri,
                    "encrypted": actual_enc,
                    "file": enc_file_opt,
                    "size": size,
                })
                .to_string(),
                Err(e) => err_json(e),
            }
        })
    }

    pub fn send_read_receipt_with_type(
        &self,
        room_id: &str,
        event_id: &str,
        receipt_type: &str,
    ) -> String {
        runtime().block_on(async {
            let http = self.http();
            let rtype = if receipt_type.trim().is_empty() {
                "m.read"
            } else {
                receipt_type.trim()
            };
            ok_or_err(messaging::send_read_receipt(&http, room_id, event_id, rtype, None).await)
        })
    }

    pub fn get_room_members(&self, room_id: &str) -> String {
        runtime().block_on(async {
            let http = self.http();
            let crypto_arc = self.crypto();
            let own_uid = self.own_user_id();
            let mut meta = self
                .room_meta
                .read()
                .unwrap()
                .get(room_id)
                .cloned()
                .unwrap_or_default();
            if self.direct_rooms.read().unwrap().contains(room_id) {
                meta.is_direct = true;
            }

            // Use /members?not_membership=leave + targeted single-key state lookups instead of
            // /state so large public rooms (10k+ historical leave events) resolve in milliseconds
            // rather than downloading tens of megabytes of departed member state.
            let need_pl = meta.power_levels.is_none();
            let need_name = meta.name.trim().is_empty();
            let need_av = meta.avatar_url.trim().is_empty();
            let need_alias = meta.canonical_alias.trim().is_empty();
            let need_enc = !meta.encrypted;

            let (members_res, pl_res, name_res, av_res, alias_res, enc_res) = tokio::join!(
                sync::get_room_members(&http, room_id, Some("leave")),
                async {
                    if need_pl {
                        rooms::get_room_state_event(&http, room_id, "m.room.power_levels", "")
                            .await
                            .ok()
                    } else {
                        None
                    }
                },
                async {
                    if need_name {
                        rooms::get_room_state_event(&http, room_id, "m.room.name", "")
                            .await
                            .ok()
                    } else {
                        None
                    }
                },
                async {
                    if need_av {
                        rooms::get_room_state_event(&http, room_id, "m.room.avatar", "")
                            .await
                            .ok()
                    } else {
                        None
                    }
                },
                async {
                    if need_alias {
                        rooms::get_room_state_event(&http, room_id, "m.room.canonical_alias", "")
                            .await
                            .ok()
                    } else {
                        None
                    }
                },
                async {
                    if need_enc {
                        rooms::get_room_state_event(&http, room_id, "m.room.encryption", "")
                            .await
                            .ok()
                    } else {
                        None
                    }
                },
            );

            if let Some(pl) = pl_res {
                meta.power_levels = Some(pl);
            }
            if let Some(nm) = name_res
                && let Some(n) = nm["name"].as_str()
                && !n.trim().is_empty()
            {
                meta.name = n.to_string();
            }
            if let Some(av) = av_res
                && let Some(u) = av["url"].as_str()
                && !u.trim().is_empty()
            {
                meta.avatar_url = u.to_string();
            }
            if let Some(ca) = alias_res
                && let Some(a) = ca["alias"].as_str()
                && !a.trim().is_empty()
            {
                meta.canonical_alias = a.to_string();
            }
            if let Some(enc) = enc_res {
                meta.encrypted = true;
                let algo = enc["algorithm"]
                    .as_str()
                    .unwrap_or("m.megolm.v1.aes-sha2")
                    .to_string();
                let rot_ms = enc["rotation_period_ms"].as_u64().unwrap_or(604_800_000);
                let rot_msgs = enc["rotation_period_msgs"].as_u64().unwrap_or(100);
                let _ = self.store.set_room_encryption(
                    room_id,
                    &ward_matrix::crypto::StoredRoomEncryption {
                        encrypted: true,
                        algorithm: algo,
                        rotation_ms: rot_ms,
                        rotation_msgs: rot_msgs,
                    },
                );
            }

            let state_evs = match members_res {
                Ok(evs) => evs,
                Err(_) => match rooms::peek_room_state(&http, room_id).await {
                    Ok(evs) => evs,
                    Err(e) => return err_json(e),
                },
            };

            let mut pl_users: HashMap<String, i64> = HashMap::new();
            let mut users_default: i64 = 0;
            let mut kick_level: i64 = 50;
            let mut ban_level: i64 = 50;
            let mut redact_level: i64 = 50;
            if let Some(ref pl_content) = meta.power_levels {
                users_default = pl_content["users_default"].as_i64().unwrap_or(0);
                kick_level = pl_content["kick"].as_i64().unwrap_or(50);
                ban_level = pl_content["ban"].as_i64().unwrap_or(50);
                redact_level = pl_content["redact"].as_i64().unwrap_or(50);
                if let Some(u_obj) = pl_content["users"].as_object() {
                    for (u, lvl) in u_obj {
                        if let Some(l) = lvl.as_i64() {
                            pl_users.insert(u.clone(), l);
                        }
                    }
                }
            }
            let mut members_raw: Vec<(String, String, String, String)> = Vec::new();

            for ev in &state_evs {
                self.apply_state_to_meta(room_id, &mut meta, ev, crypto_arc.as_ref())
                    .await;
                match ev.event_type.as_str() {
                    "m.room.power_levels" => {
                        users_default = ev.content["users_default"].as_i64().unwrap_or(0);
                        kick_level = ev.content["kick"].as_i64().unwrap_or(50);
                        ban_level = ev.content["ban"].as_i64().unwrap_or(50);
                        redact_level = ev.content["redact"].as_i64().unwrap_or(50);
                        if let Some(u_obj) = ev.content["users"].as_object() {
                            for (u, lvl) in u_obj {
                                if let Some(l) = lvl.as_i64() {
                                    pl_users.insert(u.clone(), l);
                                }
                            }
                        }
                    }
                    "m.room.member" => {
                        let uid = ev.state_key.as_deref().unwrap_or("").to_string();
                        let membership = ev.content["membership"]
                            .as_str()
                            .unwrap_or("")
                            .to_string();
                        if !uid.is_empty() && (membership == "join" || membership == "invite") {
                            let dn = ev.content["displayname"]
                                .as_str()
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            let av = ev.content["avatar_url"]
                                .as_str()
                                .unwrap_or("")
                                .trim()
                                .to_string();
                            members_raw.push((uid, dn, av, membership));
                        }
                    }
                    _ => {}
                }
            }

            let own_level = pl_users
                .get(&own_uid)
                .copied()
                .unwrap_or(users_default);
            let mut members_json: Vec<Value> = members_raw
                .into_iter()
                .map(|(uid, dn, av, membership)| {
                    let lvl = pl_users.get(&uid).copied().unwrap_or(users_default);
                    json!({
                        "user_id": uid,
                        "display_name": dn,
                        "avatar_url": av,
                        "membership": membership,
                        "power_level": lvl,
                    })
                })
                .collect();
            members_json.sort_by(|a, b| {
                let pa = a["power_level"].as_i64().unwrap_or(0);
                let pb = b["power_level"].as_i64().unwrap_or(0);
                pb.cmp(&pa).then_with(|| {
                    let na = a["display_name"].as_str().unwrap_or("");
                    let nb = b["display_name"].as_str().unwrap_or("");
                    na.cmp(nb)
                })
            });

            let direct_peers = self.direct_peers.read().unwrap().clone();
            let is_direct = meta.effective_is_direct(&own_uid);
            let direct_peer = meta.direct_peer(room_id, &own_uid, &direct_peers);
            let resolved_name = meta.resolved_name(room_id, &own_uid);
            let resolved_avatar = meta.resolved_avatar(&own_uid, &direct_peer);
            self.room_meta
                .write()
                .unwrap()
                .insert(room_id.to_string(), meta);

            json!({
                "members": members_json,
                "own_level": own_level,
                "kick_level": kick_level,
                "ban_level": ban_level,
                "redact_level": redact_level,
                "is_direct": is_direct,
                "direct_peer": direct_peer,
                "name": resolved_name,
                "avatar_url": resolved_avatar,
            })
            .to_string()
        })
    }

    pub fn moderate_member(
        &self,
        room_id: &str,
        user_id: &str,
        action: &str,
        reason: &str,
    ) -> String {
        runtime().block_on(async {
            let http = self.http();
            let r = opt_str(reason);
            let trimmed = action.trim();
            let res = match trimmed {
                "kick" => rooms::kick_user(&http, room_id, user_id, r).await,
                "ban" => rooms::ban_user(&http, room_id, user_id, r).await,
                "unban" => rooms::unban_user(&http, room_id, user_id).await,
                other => return err_json(format!("Unsupported moderation action: {other}")),
            };
            if res.is_ok()
                && matches!(trimmed, "kick" | "ban")
                && let Some(c) = self.crypto()
            {
                let guard = c.lock().await;
                let _ = guard.on_member_left_or_kicked(room_id);
            }
            ok_or_err(res)
        })
    }
}

fn opt_str(s: &str) -> Option<&str> {
    let t = s.trim();
    if t.is_empty() { None } else { Some(t) }
}

fn event_id_result(res: Result<String>) -> String {
    match res {
        Ok(event_id) => json!({ "event_id": event_id }).to_string(),
        Err(e) => err_json(e),
    }
}

fn parse_poll_answers(answers_json: &str) -> std::result::Result<Vec<PollAnswer>, String> {
    let val: Value = serde_json::from_str(answers_json)
        .map_err(|e| format!("Invalid poll answers JSON: {e}"))?;
    let arr = val
        .as_array()
        .ok_or_else(|| "Poll answers must be a JSON array".to_string())?;
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        if let Some(text) = item.as_str() {
            out.push(PollAnswer {
                id: format!("ans_{}", idx + 1),
                text: text.to_string(),
            });
        } else if let Ok(ans) = serde_json::from_value::<PollAnswer>(item.clone()) {
            out.push(ans);
        } else {
            return Err("Poll answer items must be strings or {\"id\", \"text\"} objects".into());
        }
    }
    Ok(out)
}

fn merge_json_patch(target: &mut Value, patch: &Value) {
    let (Some(t_obj), Some(p_obj)) = (target.as_object_mut(), patch.as_object()) else {
        *target = patch.clone();
        return;
    };
    for (k, v) in p_obj {
        if v.is_null() {
            t_obj.remove(k);
        } else if v.is_object()
            && let Some(existing) = t_obj.get_mut(k)
            && existing.is_object()
        {
            merge_json_patch(existing, v);
        } else {
            t_obj.insert(k.clone(), v.clone());
        }
    }
}

fn json_result<T: serde::Serialize>(res: Result<T>) -> String {
    match res {
        Ok(v) => serde_json::to_string(&v).unwrap_or_else(err_json),
        Err(e) => err_json(e),
    }
}

fn ok_or_err(res: Result<()>) -> String {
    match res {
        Ok(()) => "{}".to_string(),
        Err(e) => err_json(e),
    }
}

fn build_uiaa_password_auth(user_id: &str, password: &str) -> Option<Value> {
    auth::build_uiaa_password_auth(user_id, password, None)
}

fn chrono_now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
