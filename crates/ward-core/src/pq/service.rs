//! Ward PQ service: device/bundle management, PQXDH+SPQR encryption/decryption,
//! BTBV trust, prekey rotation, PEP republish on OPK consumption, diagnostics,
//! repair, and rate-limited self-healing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock, Weak};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD as B64, Engine as _};
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::sync::Mutex;
use ward_omemo::sce;
use ward_omemo::trust::{export_trust, import_trust, seal, unseal, TrustEntry};
use ward_omemo::TrustLevel;
use ward_pq::types::{IdentityState, PublicBundle};
use ward_pq::{keys, pqxdh, ratchet};
use ward_storage::util::bare_jid;
use ward_storage::DbHandle;
use ward_xmpp::stanzas::{self, NS_CLIENT, NS_EME, NS_HINTS};
use ward_xmpp::{pep, uri, Element};

use crate::core::Core;
use crate::models::{ChatRuntime, CoreError, CoreEvent, DeviceItem, IncomingMessage, Result};
use crate::pep::{open_publish_options, Pep};
use crate::pq::stanzas::{
    self as pq_stanzas, PqKeyEnvelope, EME_NAME, FALLBACK_BODY, NS_PQ, NS_PQ_BUNDLES,
    NS_PQ_DEVICES,
};
use crate::pq::storage::PqStorage;
use crate::session::AccountSession;
use crate::util::timestamp_secs;

pub const DEFAULT_OPKS: u32 = 100;
pub const DEFAULT_PQOPKS: u32 = 100;
pub const SPK_ROTATE_INTERVAL_SECS: i64 = 7 * 86_400;
pub const SELF_HEAL_COOLDOWN_SECS: u64 = 300; // 5 minutes
pub const BUNDLE_TTL_SECS: u64 = 1800;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DiagnosticsInfo {
    pub available: bool,
    pub ready: bool,
    pub device_id: Option<u32>,
    pub fingerprint: String,
    pub opk_count: usize,
    pub pqopk_count: usize,
    pub session_count: usize,
    pub last_spk_rotation: i64,
    pub last_spk_rotation_age_s: Option<i64>,
    pub pep_checked: bool,
    pub pep_listed: bool,
    pub pep_device_count: usize,
    pub pep_bundle_present: bool,
    pub pep_error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct DeviceBackup {
    jid: String,
    identity: IdentityState,
    kv: HashMap<String, String>,
}

type BundleCacheMap = HashMap<(i64, String, u32), (PublicBundle, Instant)>;

/// Manages post-quantum encryption (`urn:ward:pq:0`) for all accounts.
pub struct PqService {
    core: Weak<Core>,
    db: DbHandle,
    identities: Mutex<HashMap<i64, IdentityState>>,
    own_bundles: RwLock<HashMap<i64, PublicBundle>>,
    devices: RwLock<HashMap<(i64, String), BTreeMap<u32, String>>>,
    refreshed: RwLock<HashMap<i64, HashSet<String>>>,
    bundle_cache: Mutex<BundleCacheMap>,
    heal_cooldowns: Mutex<HashMap<(i64, String, u32), Instant>>,
    history_syncing: RwLock<BTreeSet<i64>>,
    reflections: Mutex<HashMap<String, Vec<String>>>,
    pub bundle_republishes: AtomicU64,
}

impl PqService {
    pub fn new(core: Weak<Core>, db: DbHandle) -> Self {
        Self {
            core,
            db,
            identities: Mutex::new(HashMap::new()),
            own_bundles: RwLock::new(HashMap::new()),
            devices: RwLock::new(HashMap::new()),
            refreshed: RwLock::new(HashMap::new()),
            bundle_cache: Mutex::new(HashMap::new()),
            heal_cooldowns: Mutex::new(HashMap::new()),
            history_syncing: RwLock::new(BTreeSet::new()),
            reflections: Mutex::new(HashMap::new()),
            bundle_republishes: AtomicU64::new(0),
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub fn available(&self) -> bool {
        true
    }

    pub fn btbv(&self, _account_id: i64) -> bool {
        self.core()
            .is_none_or(|c| c.settings.get_str("encryption.trust") == "btbv")
    }

    pub fn storage(&self, account_id: i64) -> PqStorage {
        PqStorage::new(self.db.clone(), account_id)
    }

    pub fn register_pep_handlers(core: &Arc<Core>) {
        let weak = Arc::downgrade(core);
        core.pep.register(
            NS_PQ_DEVICES,
            move |session, frm, items, retracted| {
                let weak = weak.clone();
                async move {
                    if let Some(c) = weak.upgrade() {
                        c.pq.on_devices_event(&session, &frm, &items, &retracted)
                            .await;
                    }
                }
            },
            true,
        );
    }

    pub fn ready(&self, account_id: i64) -> bool {
        self.own_bundles.read().unwrap().contains_key(&account_id)
    }

    pub fn has_peer_devices(&self, account_id: i64, jid: &str) -> bool {
        let bare = bare_jid(jid);
        self.devices
            .read()
            .unwrap()
            .get(&(account_id, bare))
            .is_some_and(|m| !m.is_empty())
    }

    pub fn own_device_id(&self, account_id: i64) -> Option<u32> {
        self.own_bundles
            .read()
            .unwrap()
            .get(&account_id)
            .map(|b| b.device_id)
    }

    pub async fn load_cache(&self) -> Result<()> {
        let Some(core) = self.core() else {
            return Ok(());
        };
        let mut map: HashMap<(i64, String), BTreeMap<u32, String>> = HashMap::new();
        for acc in core.accounts.list() {
            let aid = acc.row.id;
            for row in self
                .db
                .run(move |db| db.pq_list_devices(aid, None))
                .await
                .unwrap_or_default()
            {
                if row.active && row.device_id > 0 {
                    map.entry((row.account_id, row.jid))
                        .or_default()
                        .insert(row.device_id as u32, row.label);
                }
            }
        }
        *self.devices.write().unwrap() = map;
        Ok(())
    }

    pub fn drop_account(&self, account_id: i64) {
        self.own_bundles.write().unwrap().remove(&account_id);
        self.devices
            .write()
            .unwrap()
            .retain(|(aid, _), _| *aid != account_id);
        self.refreshed.write().unwrap().remove(&account_id);
        self.history_syncing.write().unwrap().remove(&account_id);
        if let Ok(mut ids) = self.identities.try_lock() {
            ids.remove(&account_id);
        }
    }

    pub fn history_sync(&self, account_id: i64, started: bool) {
        let mut hs = self.history_syncing.write().unwrap();
        if started {
            hs.insert(account_id);
        } else {
            hs.remove(&account_id);
        }
    }

    pub async fn on_online(&self, session: &AccountSession, resumed: bool) -> Result<()> {
        if resumed && self.ready(session.account_id) {
            return Ok(());
        }
        if !resumed {
            self.refreshed.write().unwrap().remove(&session.account_id);
        }
        self.ensure_ready(session.account_id, &session.jid(), Some(session), true)
            .await?;
        if let Some(core) = self.core() {
            core.emit(CoreEvent::E2eReady {
                account_id: session.account_id,
                protocol: "pq".to_string(),
            });
        }
        Ok(())
    }

    /// Initialize or load local PQ identity, rotating SPK/OPKs if needed, and optionally publish PEP.
    pub async fn ensure_ready(
        &self,
        account_id: i64,
        own_jid: &str,
        session: Option<&AccountSession>,
        publish: bool,
    ) -> Result<PublicBundle> {
        if crate::qr::is_matrix_user_id(own_jid) {
            return Err(CoreError::Other(
                "Ward PQ is only used for XMPP accounts".into(),
            ));
        }
        let bare_own = bare_jid(own_jid);
        let storage = self.storage(account_id);
        let mut publish_needed = false;

        let (_identity, bundle) = {
            let mut guard = self.identities.lock().await;
            if let Some(existing) = guard.get(&account_id).cloned() {
                let b = keys::export_bundle(&existing, &bare_own)
                    .map_err(|e| CoreError::Other(e.to_string()))?;
                (existing, b)
            } else if let Some(mut loaded) = storage.load_identity().await? {
                let now = timestamp_secs();
                let last_rot: i64 = storage
                    .get_json("last_spk_rotation")
                    .await?
                    .unwrap_or(0);
                let rot_secs = self
                    .core()
                    .map(|c| c.settings.get_i64("advanced.spk_rotation_days").max(1) * 86_400)
                    .unwrap_or(SPK_ROTATE_INTERVAL_SECS);
                let rotate_spk = last_rot == 0 || (now - last_rot) >= rot_secs;
                let thresh = self
                    .core()
                    .map(|c| c.settings.get_i64("advanced.prekey_threshold").max(5) as u32)
                    .unwrap_or(25);
                let (b, changed) = keys::rotate_prekeys(
                    &mut loaded,
                    &bare_own,
                    thresh,
                    DEFAULT_OPKS,
                    thresh,
                    DEFAULT_PQOPKS,
                    rotate_spk,
                    rotate_spk,
                )
                .map_err(|e| CoreError::Other(e.to_string()))?;
                if changed {
                    storage.save_identity(&loaded).await?;
                    if rotate_spk {
                        storage.put_json("last_spk_rotation", &now).await?;
                    }
                    publish_needed = true;
                }
                guard.insert(account_id, loaded.clone());
                (loaded, b)
            } else {
                let dev_id = random_device_id();
                let (id, b) = keys::init_identity(dev_id, &bare_own, DEFAULT_OPKS, DEFAULT_PQOPKS)
                    .map_err(|e| CoreError::Other(e.to_string()))?;
                storage.save_identity(&id).await?;
                storage.put_json("last_spk_rotation", &timestamp_secs()).await?;
                storage.put_json("own_label", &"Ward".to_string()).await?;
                guard.insert(account_id, id.clone());
                publish_needed = true;
                (id, b)
            }
        };

        self.own_bundles.write().unwrap().insert(account_id, bundle.clone());
        let label: String = storage
            .get_json("own_label")
            .await?
            .unwrap_or_else(|| "Ward".to_string());
        storage
            .upsert_device(
                &bare_own,
                bundle.device_id,
                Some(&label),
                Some(&bundle.fingerprint),
                Some("VERIFIED"),
                Some(true),
                None,
            )
            .await?;

        // Clean up any stale self-to-self session (never encrypt to or decrypt from own device).
        let _ = storage.delete_session(&bare_own, bundle.device_id).await;

        if publish
            && let Some(sess) = session
            && sess.online()
        {
            self.publish_own(sess, &bundle, &label, publish_needed, false)
                .await?;
        }
        Ok(bundle)
    }

    fn bundle_signature(bundle: &PublicBundle) -> String {
        let first_opk = bundle.opks.first().map(|o| o.id).unwrap_or(0);
        let last_opk = bundle.opks.last().map(|o| o.id).unwrap_or(0);
        let first_pqopk = bundle.pqopks.first().map(|o| o.id).unwrap_or(0);
        let last_pqopk = bundle.pqopks.last().map(|o| o.id).unwrap_or(0);
        format!(
            "v1:{}:{}:{}:{}:{}:{}:{}:{}:{}",
            bundle.device_id,
            bundle.spk_id,
            bundle.pqspk_id,
            bundle.opks.len(),
            first_opk,
            last_opk,
            bundle.pqopks.len(),
            first_pqopk,
            last_pqopk,
        )
    }

    pub async fn publish_own(
        &self,
        session: &AccountSession,
        bundle: &PublicBundle,
        label: &str,
        force_bundle: bool,
        force_devices: bool,
    ) -> Result<()> {
        let own = bare_jid(&session.jid());
        let opts = open_publish_options("1");
        let storage = self.storage(session.account_id);

        // Start from what is actually published on PEP (matching Python Ward) so devices
        // removed on another client are never resurrected from stale local cache.
        let mut devs = BTreeMap::new();
        if let Ok(items) = Pep::get_items(session, Some(&own), NS_PQ_DEVICES, &[], Some(1)).await {
            for it in items {
                if let Some(p) = it.payload
                    && p.name == "devices"
                    && let Ok(parsed) = pq_stanzas::parse_device_list(&p)
                {
                    devs = parsed;
                    break;
                }
            }
        }

        let listed_ok = devs.get(&bundle.device_id).map(String::as_str) == Some(label);
        let cur_sig = Self::bundle_signature(bundle);
        let prev_sig: Option<String> = storage
            .get_json("published_bundle_sig")
            .await
            .ok()
            .flatten();

        // Only re-upload the ~230 KB PQ bundle when keys changed, forced, or our device is
        // not yet listed on PEP.
        if force_bundle || !listed_ok || prev_sig.as_deref() != Some(cur_sig.as_str()) {
            let bundle_node = format!("{NS_PQ_BUNDLES}{}", bundle.device_id);
            Pep::publish(
                session,
                &bundle_node,
                pq_stanzas::build_bundle(bundle),
                Some("current"),
                Some(&opts),
            )
            .await?;
            let _ = storage.put_json("published_bundle_sig", &cur_sig).await;
            self.bundle_republishes.fetch_add(1, Ordering::Relaxed);
        }

        if force_devices || !listed_ok {
            devs.insert(bundle.device_id, label.to_string());
            let _ = Pep::publish(
                session,
                NS_PQ_DEVICES,
                pq_stanzas::build_device_list(&devs),
                Some("current"),
                Some(&opts),
            )
            .await;
        }

        self.devices
            .write()
            .unwrap()
            .insert((session.account_id, own.clone()), devs.clone());
        self.refreshed
            .write()
            .unwrap()
            .entry(session.account_id)
            .or_default()
            .insert(own.clone());
        let _ = storage.sync_active_devices(&own, &devs).await;
        Ok(())
    }

    async fn on_devices_event(
        &self,
        session: &AccountSession,
        frm: &str,
        items: &[pep::PepItem],
        retracted: &[String],
    ) {
        let bare = bare_jid(frm);
        let mut devs = BTreeMap::new();
        if !(!retracted.is_empty() && items.is_empty()) {
            for it in items {
                if let Some(p) = &it.payload
                    && p.name == "devices"
                    && let Ok(parsed) = pq_stanzas::parse_device_list(p)
                {
                    devs = parsed;
                    break;
                }
            }
        }
        self.devices
            .write()
            .unwrap()
            .insert((session.account_id, bare.clone()), devs.clone());
        self.refreshed
            .write()
            .unwrap()
            .entry(session.account_id)
            .or_default()
            .insert(bare.clone());
        let _ = self
            .storage(session.account_id)
            .sync_active_devices(&bare, &devs)
            .await;
        if let Some(core) = self.core() {
            core.emit(CoreEvent::DevicesChanged {
                account_id: session.account_id,
                jid: bare.clone(),
            });
            for chat in core.chats.for_account(session.account_id) {
                if chat.row.jid == bare {
                    core.e2e.refresh(chat.row.id);
                }
            }
        }
    }

    pub async fn refresh_devices(
        &self,
        session: &AccountSession,
        jid: &str,
        force: bool,
    ) -> Result<BTreeMap<u32, String>> {
        let bare = bare_jid(jid);
        if !force
            && self
                .refreshed
                .read()
                .unwrap()
                .get(&session.account_id)
                .is_some_and(|s| s.contains(&bare))
            && let Some(cached) = self
                .devices
                .read()
                .unwrap()
                .get(&(session.account_id, bare.clone()))
                .cloned()
        {
            return Ok(cached);
        }
        let items = Pep::get_items(session, Some(&bare), NS_PQ_DEVICES, &[], Some(1)).await?;
        let mut devs = BTreeMap::new();
        for it in items {
            if let Some(p) = it.payload
                && p.name == "devices"
            {
                devs = pq_stanzas::parse_device_list(&p)?;
                break;
            }
        }
        self.devices
            .write()
            .unwrap()
            .insert((session.account_id, bare.clone()), devs.clone());
        self.refreshed
            .write()
            .unwrap()
            .entry(session.account_id)
            .or_default()
            .insert(bare.clone());
        let storage = self.storage(session.account_id);
        storage.sync_active_devices(&bare, &devs).await?;
        let own_jid = bare_jid(&session.jid());
        let own_id = self.own_device_id(session.account_id).unwrap_or(0);
        for did in devs.keys().copied() {
            if bare == own_jid && did == own_id {
                continue;
            }
            let missing_fp = storage
                .get_device(&bare, did)
                .await
                .ok()
                .flatten()
                .is_none_or(|r| r.fingerprint.is_empty());
            if missing_fp || force {
                let _ = self.fetch_bundle(session, &bare, did, force).await;
            }
        }
        let _ = self.review_btbv(session.account_id, &own_jid, &bare).await;
        Ok(devs)
    }

    pub async fn fetch_bundle(
        &self,
        session: &AccountSession,
        jid: &str,
        device_id: u32,
        force: bool,
    ) -> Result<Option<PublicBundle>> {
        let bare = bare_jid(jid);
        let key = (session.account_id, bare.clone(), device_id);
        if !force
            && let Some((b, at)) = self.bundle_cache.lock().await.get(&key)
            && at.elapsed().as_secs() < BUNDLE_TTL_SECS
        {
            return Ok(Some(b.clone()));
        }
        let node = format!("{NS_PQ_BUNDLES}{device_id}");
        let items = Pep::get_items(session, Some(&bare), &node, &[], Some(1)).await?;
        for it in items {
            if let Some(p) = it.payload
                && p.name == "bundle"
            {
                let mut parsed = pq_stanzas::parse_bundle(&p, Some(device_id))?;
                let verified = keys::parse_and_verify_bundle(
                    &bare_jid(&session.jid()),
                    &bare,
                    device_id,
                    &parsed,
                )
                .map_err(|e| CoreError::Other(e.to_string()))?;
                if parsed.fingerprint.is_empty() {
                    parsed.fingerprint = verified.fingerprint.clone();
                }
                self.storage(session.account_id)
                    .upsert_device(
                        &bare,
                        device_id,
                        None,
                        Some(&verified.fingerprint),
                        None,
                        Some(true),
                        None,
                    )
                    .await?;
                self.bundle_cache
                    .lock()
                    .await
                    .insert(key, (parsed.clone(), Instant::now()));
                return Ok(Some(parsed));
            }
        }
        Ok(None)
    }

    pub async fn list_devices(
        &self,
        session: &AccountSession,
        jid: &str,
        refresh: bool,
    ) -> Result<Vec<DeviceItem>> {
        let bare = bare_jid(jid);
        if refresh && session.online() {
            let _ = self.refresh_devices(session, &bare, false).await;
        }
        let rows = self
            .storage(session.account_id)
            .list_devices(Some(&bare))
            .await?;
        let own_id = self.own_device_id(session.account_id);
        let own_jid = bare_jid(&session.jid());
        Ok(rows
            .into_iter()
            .map(|r| DeviceItem {
                jid: r.jid.clone(),
                device_id: r.device_id,
                fingerprint: r.fingerprint,
                label: r.label,
                trust: r.trust.to_ascii_lowercase(),
                active: r.active,
                inactive: !r.active,
                own: r.jid == own_jid,
                this_device: r.jid == own_jid && own_id == Some(r.device_id as u32),
                versions: "pq".to_string(),
                first_seen: r.first_seen,
                last_used: r.last_message.unwrap_or(0),
                kind: "pq".to_string(),
            })
            .collect())
    }

    pub async fn trust_device(
        &self,
        account_id: i64,
        jid: &str,
        device_id: u32,
        level: &str,
    ) -> Result<()> {
        let norm = TrustLevel::from_stored_str(level)
            .map(|t| t.as_stored_str())
            .unwrap_or("UNDECIDED");
        self.storage(account_id).set_trust(jid, device_id, norm).await
    }

    /// Review new/undecided devices for `jid` using BTBV (Blind Trust Before Verification).
    pub async fn review_btbv(&self, account_id: i64, _own_jid: &str, peer_jid: &str) -> Result<Vec<u32>> {
        let bare = bare_jid(peer_jid);
        let storage = self.storage(account_id);
        let rows = storage.list_devices(Some(&bare)).await?;
        let has_verified = rows.iter().any(|r| r.trust == "VERIFIED");
        let btbv_enabled = self.btbv(account_id);
        let mut undecided = Vec::new();

        for r in &rows {
            if !r.active || r.fingerprint.is_empty() {
                continue;
            }
            if r.trust == "UNDECIDED" {
                if btbv_enabled && !has_verified {
                    storage
                        .set_trust(&bare, r.device_id as u32, "BLIND")
                        .await?;
                } else {
                    undecided.push(r.device_id as u32);
                }
            }
        }
        Ok(undecided)
    }

    pub fn describe(&self, chat: &ChatRuntime) -> (String, String) {
        let aid = chat.row.account_id;
        if !self.ready(aid) {
            return (
                "blocked".into(),
                "Ward PQ identity is still initializing".into(),
            );
        }
        if chat.row.chat_type == "groupchat" {
            let Some(core) = self.core() else {
                return ("blocked".into(), "Core unavailable".into());
            };
            let recips = core.muc.encryption_recipients(chat);
            if recips.is_empty() {
                return (
                    "blocked".into(),
                    "No other members in this group have Ward PQ keys yet".into(),
                );
            }
            return (
                "encrypted".into(),
                "Encrypted end-to-end with Ward PQ (PQXDH+SPQR)".into(),
            );
        }
        if !self.has_peer_devices(aid, &chat.row.jid) {
            return (
                "plain".into(),
                "This contact has no Ward PQ devices yet".into(),
            );
        }
        (
            "encrypted".into(),
            "Encrypted end-to-end with Ward PQ (PQXDH+SPQR)".into(),
        )
    }

    // ------------------------------------------------------------------ Encrypt & Decrypt (Core Logic)

    /// Pure local PQ encryption against already-cached bundles/sessions (testable without XMPP).
    pub async fn encrypt_payload_for_targets(
        &self,
        account_id: i64,
        own_jid: &str,
        targets: &[(String, u32, Option<PublicBundle>)],
        plaintext: &[u8],
    ) -> Result<(Option<String>, Vec<PqKeyEnvelope>, u32)> {
        let bare_own = bare_jid(own_jid);
        let storage = self.storage(account_id);
        let guard = self.identities.lock().await;
        let identity = guard
            .get(&account_id)
            .cloned()
            .ok_or_else(|| CoreError::EncryptionBlocked("Ward PQ identity not ready".into()))?;

        let target_pairs: Vec<(String, u32)> =
            targets.iter().map(|(j, d, _)| (bare_jid(j), *d)).collect();
        let mut sessions = storage.load_sessions_for(&target_pairs).await?;

        for (raw_jid, did, bundle_opt) in targets {
            let bare = bare_jid(raw_jid);
            if bare == bare_own && *did == identity.device_id {
                continue;
            }
            let key = format!("{bare}:{did}");
            if let std::collections::btree_map::Entry::Vacant(e) = sessions.entry(key) {
                let bundle = bundle_opt
                    .as_ref()
                    .ok_or_else(|| CoreError::EncryptionBlocked(format!("no bundle for {bare}/{did}")))?;
                let bundle_json = serde_json::to_string(bundle)
                    .map_err(|e| CoreError::Other(e.to_string()))?;
                let (sess, fp) =
                    pqxdh::init_session(&identity, &bare_own, &bare, *did, &bundle_json)
                        .map_err(|e| CoreError::Other(e.to_string()))?;
                storage
                    .upsert_device(&bare, *did, None, Some(&fp), None, Some(true), None)
                    .await?;
                e.insert(sess);
            }
        }

        let target_json_vec: Vec<serde_json::Value> = targets
            .iter()
            .filter_map(|(j, d, _)| {
                let bare = bare_jid(j);
                if bare == bare_own && *d == identity.device_id {
                    None
                } else {
                    Some(json!({ "jid": bare, "device_id": *d }))
                }
            })
            .collect();
        if target_json_vec.is_empty() {
            return Err(CoreError::OnlyThisDevice);
        }

        let sessions_json =
            serde_json::to_string(&sessions).map_err(|e| CoreError::Other(e.to_string()))?;
        let targets_json = serde_json::to_string(&target_json_vec)
            .map_err(|e| CoreError::Other(e.to_string()))?;
        let pt_b64 = if plaintext.is_empty() {
            String::new()
        } else {
            B64.encode(plaintext)
        };

        let out =
            ratchet::encrypt_messages(&identity, &sessions_json, &bare_own, &pt_b64, &targets_json)
                .map_err(|e| CoreError::Other(e.to_string()))?;

        storage
            .save_encrypted_state(&out.updated_sessions, None)
            .await?;
        drop(guard);

        let envelopes = out
            .envelopes
            .into_iter()
            .map(|e| PqKeyEnvelope {
                jid: e.jid,
                rid: e.device_id,
                kex: e.kex,
                envelope_b64: e.envelope_b64,
            })
            .collect();

        Ok((out.payload_b64, envelopes, identity.device_id))
    }

    /// Live outgoing stanza encryption for a chat via PQ + XEP-0420 SCE.
    pub async fn encrypt_stanza(
        &self,
        session: &AccountSession,
        chat: &ChatRuntime,
        el: &Element,
    ) -> Result<(Element, String)> {
        let aid = session.account_id;
        let own_jid = bare_jid(&session.jid());
        self.ensure_ready(aid, &own_jid, Some(session), false).await?;

        let bare_chat = bare_jid(&chat.row.jid);
        let recips: Vec<String> = if chat.row.chat_type == "groupchat" {
            self.core()
                .map(|c| c.muc.encryption_recipients(chat))
                .unwrap_or_default()
        } else if bare_chat == own_jid {
            Vec::new()
        } else {
            vec![bare_chat.clone()]
        };

        let mut all_jids: BTreeSet<String> = recips.iter().cloned().collect();
        all_jids.insert(own_jid.clone());

        let mut targets: Vec<(String, u32, Option<PublicBundle>)> = Vec::new();
        let own_id = self.own_device_id(aid).unwrap_or(0);
        let storage = self.storage(aid);

        let mut peer_device_count = 0usize;
        let mut undecided_peers: BTreeSet<String> = BTreeSet::new();
        let mut untrusted_peers: BTreeSet<String> = BTreeSet::new();
        for jid in &all_jids {
            let devs = match self.refresh_devices(session, jid, false).await {
                Ok(d) => d,
                Err(_) => self
                    .devices
                    .read()
                    .unwrap()
                    .get(&(aid, jid.clone()))
                    .cloned()
                    .unwrap_or_default(),
            };

            // Fetch bundles for active devices missing a fingerprint/session BEFORE running BTBV.
            // `review_btbv` skips devices with an empty fingerprint, so skipping `fetch_bundle`
            // for Undecided devices previously caused a deadlock ("decide about the new Ward PQ
            // devices first") on every fresh install.
            let mut fetched_bundles: HashMap<u32, PublicBundle> = HashMap::new();
            for did in devs.keys().copied() {
                if jid == &own_jid && did == own_id {
                    continue;
                }
                let dev_row = storage.get_device(jid, did).await.ok().flatten();
                let is_distrusted = dev_row
                    .as_ref()
                    .is_some_and(|r| r.trust == "DISTRUSTED");
                if is_distrusted {
                    continue;
                }
                let missing_fp = dev_row
                    .as_ref()
                    .is_none_or(|r| r.fingerprint.is_empty());
                let has_sess = storage.load_session(jid, did).await?.is_some();
                if (missing_fp || !has_sess)
                    && let Ok(Some(bundle)) = self.fetch_bundle(session, jid, did, true).await
                {
                    fetched_bundles.insert(did, bundle);
                }
            }

            let _ = self.review_btbv(aid, &own_jid, jid).await;
            let mut jid_usable = 0usize;
            let mut jid_undecided = false;
            let mut jid_active = 0usize;
            for did in devs.keys().copied() {
                if jid == &own_jid && did == own_id {
                    continue;
                }
                jid_active += 1;
                if let Ok(Some(dev_row)) = storage.get_device(jid, did).await {
                    let lvl = TrustLevel::from_stored_str(&dev_row.trust)
                        .unwrap_or(TrustLevel::Undecided);
                    if !lvl.is_encrypted_to() {
                        if lvl == TrustLevel::Undecided {
                            jid_undecided = true;
                        }
                        continue;
                    }
                }
                let has_sess = storage.load_session(jid, did).await?.is_some();
                let bundle = if has_sess {
                    None
                } else {
                    fetched_bundles.remove(&did)
                };
                if has_sess || bundle.is_some() {
                    jid_usable += 1;
                    if recips.contains(jid) {
                        peer_device_count += 1;
                    }
                    targets.push((jid.clone(), did, bundle));
                }
            }
            if jid_usable == 0 && recips.contains(jid) && jid_active > 0 {
                if jid_undecided {
                    undecided_peers.insert(jid.clone());
                } else {
                    untrusted_peers.insert(jid.clone());
                }
            }
        }

        if peer_device_count == 0 && bare_chat != own_jid {
            if !undecided_peers.is_empty() {
                return Err(CoreError::EncryptionBlocked(
                    "Not sent: decide about the new Ward PQ devices first".into(),
                ));
            }
            if !untrusted_peers.is_empty() {
                let names: Vec<String> = untrusted_peers.into_iter().collect();
                return Err(CoreError::EncryptionBlocked(format!(
                    "Not sent: {} has no trusted Ward PQ device.",
                    names.join(", ")
                )));
            }
            return Err(CoreError::PqNoPeerDevices(format!(
                "{} has no Ward PQ devices",
                chat.row.jid
            )));
        }
        if targets.is_empty() {
            return Err(CoreError::OnlyThisDevice);
        }

        let (inside, outside) = split_sce_children(el);
        let inside_strs: Vec<String> = inside.iter().map(|c| c.to_xml()).collect();
        let inside_refs: Vec<&str> = inside_strs.iter().map(String::as_str).collect();
        let to_jid = if chat.row.chat_type == "groupchat" {
            chat.row.jid.clone()
        } else {
            bare_jid(&chat.row.jid)
        };
        let sce_bytes = sce::wrap_envelope(&inside_refs, &to_jid, &own_jid, None)?;

        let (payload_b64, envelopes, sid) = self
            .encrypt_payload_for_targets(aid, &own_jid, &targets, &sce_bytes)
            .await?;

        let mut out = Element::new(el.name.clone(), el.ns.clone());
        out.attrs = el.attrs.clone();
        for o in outside {
            if o.name != "body" {
                out.add_child(o);
            }
        }
        out.add_child(pq_stanzas::build_encrypted(
            sid,
            &envelopes,
            payload_b64.as_deref(),
        ));
        stanzas::add_eme(&mut out, NS_PQ, EME_NAME);
        if el.child_text("body", NS_CLIENT).is_some() {
            out.add_child(Element::new("body", NS_CLIENT).with_text(FALLBACK_BODY));
        }
        if out.child("store", NS_HINTS).is_none() {
            out.add_child(Element::new("store", NS_HINTS));
        }
        if chat.row.chat_type == "groupchat"
            && let Some(id) = el.attr("id")
        {
            self.reflections
                .lock()
                .await
                .insert(id.to_string(), inside_strs);
        }
        Ok((out, "pq".to_string()))
    }

    /// Decrypt raw PQ key envelope & payload bytes locally. Returns `(plaintext_opt, consumed_prekey, sender_fp)`.
    #[allow(clippy::too_many_arguments)]
    pub async fn decrypt_raw_for_device(
        &self,
        account_id: i64,
        own_jid: &str,
        sender_jid: &str,
        sender_device_id: u32,
        kex: &str,
        envelope_b64: &str,
        payload_b64: Option<&str>,
    ) -> Result<(Option<Vec<u8>>, bool, String)> {
        let bare_own = bare_jid(own_jid);
        let bare_sender = bare_jid(sender_jid);
        let storage = self.storage(account_id);

        let mut guard = self.identities.lock().await;
        let mut identity = guard
            .get(&account_id)
            .cloned()
            .ok_or_else(|| CoreError::Other("Ward PQ identity not ready".into()))?;
        if bare_sender == bare_own && sender_device_id == identity.device_id {
            return Err(CoreError::Other(
                "refusing to decrypt message from own device".into(),
            ));
        }
        let sess_opt = storage.load_session(&bare_sender, sender_device_id).await?;

        let out = ratchet::decrypt_message(
            &mut identity,
            sess_opt,
            &bare_own,
            &bare_sender,
            sender_device_id,
            kex,
            envelope_b64,
            payload_b64,
        )
        .map_err(|e| CoreError::Other(e.to_string()))?;

        guard.insert(account_id, out.identity_state.clone());
        let mut sess_map = BTreeMap::new();
        sess_map.insert(format!("{bare_sender}:{sender_device_id}"), out.session_state);
        storage
            .save_encrypted_state(&sess_map, Some(&out.identity_state))
            .await?;

        if let Ok(b) = keys::export_bundle(&out.identity_state, &bare_own) {
            self.own_bundles.write().unwrap().insert(account_id, b);
        }

        let consumed = out.consumed_opk_id.is_some() || out.consumed_pqopk_id.is_some();
        let pt = out
            .plaintext_b64
            .as_deref()
            .map(|b| B64.decode(b))
            .transpose()
            .map_err(|e| CoreError::Other(e.to_string()))?;

        Ok((pt, consumed, out.sender_fingerprint))
    }

    pub async fn decrypt_incoming(
        &self,
        session: &AccountSession,
        el: &Element,
        inc: &mut IncomingMessage,
    ) {
        let aid = session.account_id;
        let own_jid = bare_jid(&session.jid());
        inc.encryption = "pq".to_string();

        let Some(pq_el) = inc.pm.pq.clone() else {
            return;
        };
        let (inner, _) = stanzas::unwrap_message(el);

        let group = inc.pm.msg_type == "groupchat";
        let (sender, expect_to): (String, Vec<String>) = if group {
            let bare_room = bare_jid(&inc.pm.from_jid);
            let nick = inc
                .pm
                .from_jid
                .split_once('/')
                .map(|x| x.1)
                .unwrap_or("");
            let real = self
                .core()
                .and_then(|c| c.muc.room(aid, &bare_room))
                .and_then(|r| {
                    if !inc.pm.occupant_id.is_empty() {
                        r.by_occupant_id
                            .get(&inc.pm.occupant_id)
                            .map(|o| o.real_jid.clone())
                    } else {
                        r.by_nick.get(nick).map(|o| o.real_jid.clone())
                    }
                })
                .filter(|s| !s.is_empty())
                .or_else(|| {
                    inc.pm
                        .muc_user
                        .as_ref()
                        .map(|m| bare_jid(&m.jid))
                        .filter(|s| !s.is_empty())
                })
                .unwrap_or_default();
            (real, vec![bare_room])
        } else {
            let s = if inc.outgoing {
                own_jid.clone()
            } else {
                bare_jid(&inc.pm.from_jid)
            };
            let to_list = if inc.outgoing {
                vec![bare_jid(&inc.peer)]
            } else {
                vec![own_jid.clone(), bare_jid(&inc.pm.to_jid)]
            };
            (s, to_list)
        };

        if let Err(e) = self.ensure_ready(aid, &own_jid, Some(session), false).await {
            inc.decrypt_error = format!("Ward PQ not ready: {e}");
            return;
        }

        if inc.outgoing
            && group
            && !inc.pm.id.is_empty()
            && let Some(reflected) = self.reflections.lock().await.remove(&inc.pm.id)
        {
            apply_sce_content_xml(inc, inner.clone(), &reflected);
            return;
        }
        if sender.is_empty() {
            inc.decrypt_error = "Can't decrypt: group does not reveal sender identity".to_string();
            return;
        }

        let parsed = match pq_stanzas::parse_encrypted(&pq_el) {
            Ok(p) => p,
            Err(e) => {
                inc.decrypt_error = format!("Malformed Ward PQ message: {e}");
                return;
            }
        };
        let own_id = self.own_device_id(aid).unwrap_or(0);
        if sender == own_jid && parsed.sid == own_id {
            // Own device never encrypts to itself; any carbon/MAM echo from this exact device
            // is already stored locally or is a stale self-addressed stanza.
            inc.pm.body = None;
            inc.pm.pq = None;
            return;
        }
        let Some(key_el) = parsed.find_key(&own_jid, own_id).cloned() else {
            if pq_stanzas::is_key_exchange(&pq_el) {
                inc.pm.body = None;
                inc.pm.pq = None;
                return;
            }
            inc.decrypt_error = if group && inc.outgoing {
                "Sent from this account before this device was added".to_string()
            } else {
                "This message was not encrypted for this device".to_string()
            };
            return;
        };

        let storage = self.storage(aid);
        if let Ok(Some(dev)) = storage.get_device(&sender, parsed.sid).await
            && dev.trust == "DISTRUSTED"
        {
            inc.decrypt_error = "Sent from a device you distrusted; not shown".to_string();
            return;
        }

        match self
            .decrypt_raw_for_device(
                aid,
                &own_jid,
                &sender,
                parsed.sid,
                &key_el.kex,
                &key_el.envelope_b64,
                parsed.payload_b64.as_deref(),
            )
            .await
        {
            Ok((pt_opt, consumed, fp)) => {
                let _ = storage
                    .upsert_device(
                        &sender,
                        parsed.sid,
                        None,
                        Some(&fp),
                        None,
                        Some(true),
                        Some(inc.when),
                    )
                    .await;
                let _ = self.review_btbv(aid, &own_jid, &sender).await;
                let dev_trust = storage
                    .get_device(&sender, parsed.sid)
                    .await
                    .ok()
                    .flatten()
                    .map(|d| {
                        TrustLevel::from_stored_str(&d.trust)
                            .unwrap_or(TrustLevel::Undecided)
                            .ui_label()
                            .to_string()
                    })
                    .unwrap_or_else(|| "undecided".to_string());
                inc.sender_device = parsed.sid as i64;
                inc.trust = dev_trust;

                // Always republish PEP bundle when an OPK or PQOPK was consumed.
                let hs = self.history_syncing.read().unwrap().contains(&aid);
                if consumed && !hs {
                    let _ = self.maybe_refill_and_republish(session).await;
                }

                let Some(pt) = pt_opt else {
                    inc.pm.body = None;
                    inc.pm.pq = None;
                    return;
                };
                let expect_refs: Vec<&str> = expect_to.iter().map(String::as_str).collect();
                match sce::unwrap_envelope(&pt, &sender, &expect_refs) {
                    Ok(env) => {
                        apply_sce_content_xml(inc, inner.clone(), &env.content_xml);
                    }
                    Err(e) => {
                        if let Some(core) = self.core() {
                            core.e2e.record_error("pq-sce", &sender, &e.to_string(), aid);
                        }
                        inc.decrypt_error = format!("Rejected an encrypted message: {e}");
                    }
                }
            }
            Err(e) => {
                if let Some(core) = self.core() {
                    core.e2e.record_error(
                        "pq-decrypt",
                        &format!("{sender}/{}", parsed.sid),
                        &e.to_string(),
                        aid,
                    );
                }
                inc.decrypt_error = format!("Could not decrypt this message ({e})");
                let hs = self.history_syncing.read().unwrap().contains(&aid);
                if inc.mode == "live"
                    && !hs
                    && session.online()
                    && !(sender == own_jid && parsed.sid == own_id)
                {
                    let _ = self.maybe_self_heal(session, &sender, parsed.sid).await;
                }
            }
        }
    }

    /// Replenish prekeys below threshold and ALWAYS republish the PEP bundle (removes consumed OPK).
    pub async fn maybe_refill_and_republish(&self, session: &AccountSession) -> Result<PublicBundle> {
        let aid = session.account_id;
        let own_jid = bare_jid(&session.jid());
        let thresh = self
            .core()
            .map(|c| c.settings.get_i64("advanced.prekey_threshold").max(5) as u32)
            .unwrap_or(25);
        let bundle = {
            let mut guard = self.identities.lock().await;
            let identity = guard
                .get_mut(&aid)
                .ok_or_else(|| CoreError::Other("Ward PQ identity missing".into()))?;
            let (b, changed) = keys::rotate_prekeys(
                identity,
                &own_jid,
                thresh,
                DEFAULT_OPKS,
                thresh,
                DEFAULT_PQOPKS,
                false,
                false,
            )
            .map_err(|e| CoreError::Other(e.to_string()))?;
            if changed {
                self.storage(aid).save_identity(identity).await?;
            }
            self.own_bundles.write().unwrap().insert(aid, b.clone());
            b
        };
        if session.online() {
            let node = format!("{NS_PQ_BUNDLES}{}", bundle.device_id);
            let opts = open_publish_options("1");
            Pep::publish(
                session,
                &node,
                pq_stanzas::build_bundle(&bundle),
                Some("current"),
                Some(&opts),
            )
            .await?;
            let _ = self
                .storage(aid)
                .put_json("published_bundle_sig", &Self::bundle_signature(&bundle))
                .await;
            self.bundle_republishes.fetch_add(1, Ordering::Relaxed);
        }
        Ok(bundle)
    }

    /// Check/consume 5-minute self-heal cooldown for `(account_id, sender, sid)`. Returns `true` if allowed.
    pub async fn try_acquire_heal_cooldown(
        &self,
        account_id: i64,
        sender: &str,
        sid: u32,
        now: Instant,
    ) -> bool {
        let bare = bare_jid(sender);
        let key = (account_id, bare, sid);
        let mut guard = self.heal_cooldowns.lock().await;
        if let Some(last) = guard.get(&key)
            && now.duration_since(*last) < Duration::from_secs(SELF_HEAL_COOLDOWN_SECS)
        {
            return false;
        }
        guard.insert(key, now);
        true
    }

    async fn maybe_self_heal(
        &self,
        session: &AccountSession,
        sender: &str,
        sid: u32,
    ) -> Result<bool> {
        let own_jid = bare_jid(&session.jid());
        if bare_jid(sender) == own_jid && Some(sid) == self.own_device_id(session.account_id) {
            return Ok(false);
        }
        if !self
            .try_acquire_heal_cooldown(session.account_id, sender, sid, Instant::now())
            .await
        {
            return Ok(false);
        }
        let aid = session.account_id;
        let storage = self.storage(aid);
        storage.delete_session(sender, sid).await?;
        self.bundle_cache
            .lock()
            .await
            .remove(&(aid, bare_jid(sender), sid));
        let Some(_bundle) = self.fetch_bundle(session, sender, sid, true).await? else {
            return Ok(false);
        };
        self.send_key_exchange(session, sender, sid).await?;
        Ok(true)
    }

    /// Send a silent empty key-exchange message (`payload=None`) to establish/heal a session.
    pub async fn send_key_exchange(
        &self,
        session: &AccountSession,
        peer_jid: &str,
        peer_device_id: u32,
    ) -> Result<()> {
        let aid = session.account_id;
        let own_jid = bare_jid(&session.jid());
        if bare_jid(peer_jid) == own_jid && Some(peer_device_id) == self.own_device_id(aid) {
            return Err(CoreError::OnlyThisDevice);
        }
        let bundle = self
            .fetch_bundle(session, peer_jid, peer_device_id, true)
            .await?;
        let (_, envelopes, sid) = self
            .encrypt_payload_for_targets(
                aid,
                &own_jid,
                &[(bare_jid(peer_jid), peer_device_id, bundle)],
                &[],
            )
            .await?;
        let mut msg = session.new_message(&bare_jid(peer_jid), "chat", None);
        msg.add_child(pq_stanzas::build_encrypted(sid, &envelopes, None));
        stanzas::add_eme(&mut msg, NS_PQ, EME_NAME);
        session.send_stanza(msg)
    }

    /// Rotate SPK/PQSPK, clear broken sessions, and republish PEP bundle + device list.
    pub async fn repair(
        &self,
        account_id: i64,
        own_jid: &str,
        session: Option<&AccountSession>,
    ) -> Result<String> {
        let bare_own = bare_jid(own_jid);
        self.ensure_ready(account_id, &bare_own, session, false)
            .await?;
        let storage = self.storage(account_id);
        let (bundle, cleared) = {
            let mut guard = self.identities.lock().await;
            let identity = guard
                .get_mut(&account_id)
                .ok_or_else(|| CoreError::Other("Ward PQ identity missing".into()))?;
            let (b, _) = keys::rotate_prekeys(
                identity,
                &bare_own,
                DEFAULT_OPKS,
                DEFAULT_OPKS,
                DEFAULT_PQOPKS,
                DEFAULT_PQOPKS,
                true,
                true,
            )
            .map_err(|e| CoreError::Other(e.to_string()))?;
            storage.save_identity(identity).await?;
            storage
                .put_json("last_spk_rotation", &timestamp_secs())
                .await?;
            self.own_bundles.write().unwrap().insert(account_id, b.clone());
            let cleared = storage.clear_sessions().await?;
            self.bundle_cache
                .lock()
                .await
                .retain(|(a, _, _), _| *a != account_id);
            self.heal_cooldowns
                .lock()
                .await
                .retain(|(a, _, _), _| *a != account_id);
            (b, cleared)
        };

        let label: String = storage
            .get_json("own_label")
            .await?
            .unwrap_or_else(|| "Ward".to_string());
        let mut published = false;
        if let Some(sess) = session
            && sess.online()
        {
            self.publish_own(sess, &bundle, &label, true, true).await?;
            let _ = self.refresh_devices(sess, &bare_own, true).await;
            published = true;
        }
        Ok(format!(
            "Ward PQ repaired{} (device {}): rotated prekeys ({} OPKs, {} PQOPKs), cleared {} session(s).",
            if published { " and republished to PEP" } else { " locally" },
            bundle.device_id,
            bundle.opks.len(),
            bundle.pqopks.len(),
            cleared
        ))
    }

    pub async fn diagnostics(
        &self,
        account_id: i64,
        own_jid: &str,
        session: Option<&AccountSession>,
    ) -> Result<DiagnosticsInfo> {
        let mut info = DiagnosticsInfo {
            available: true,
            ..Default::default()
        };
        let bundle = self
            .ensure_ready(account_id, own_jid, session, false)
            .await?;
        let storage = self.storage(account_id);
        let last_rot: i64 = storage.get_json("last_spk_rotation").await?.unwrap_or(0);
        let now = timestamp_secs();
        info.ready = self.ready(account_id);
        info.device_id = Some(bundle.device_id);
        info.fingerprint = bundle.fingerprint.clone();
        info.opk_count = bundle.opks.len();
        info.pqopk_count = bundle.pqopks.len();
        info.session_count = storage.count_sessions().await.unwrap_or(0);
        info.last_spk_rotation = last_rot;
        info.last_spk_rotation_age_s = (last_rot > 0).then(|| (now - last_rot).max(0));

        if let Some(sess) = session
            && sess.online()
        {
            info.pep_checked = true;
            let own = bare_jid(own_jid);
            match self.refresh_devices(sess, &own, true).await {
                Ok(devs) => {
                    info.pep_device_count = devs.len();
                    info.pep_listed = devs.contains_key(&bundle.device_id);
                }
                Err(e) => {
                    info.pep_error = e.to_string();
                }
            }
            match self.fetch_bundle(sess, &own, bundle.device_id, true).await {
                Ok(Some(_)) => info.pep_bundle_present = true,
                Ok(None) => info.pep_bundle_present = false,
                Err(e) => {
                    if info.pep_error.is_empty() {
                        info.pep_error = e.to_string();
                    }
                }
            }
        }
        Ok(info)
    }

    pub async fn forget_contact(&self, session_aid: i64, jid: &str) -> Result<usize> {
        let bare = bare_jid(jid);
        self.devices
            .write()
            .unwrap()
            .remove(&(session_aid, bare.clone()));
        if let Some(set) = self.refreshed.write().unwrap().get_mut(&session_aid) {
            set.remove(&bare);
        }
        self.bundle_cache
            .lock()
            .await
            .retain(|(a, j, _), _| !(*a == session_aid && j == &bare));
        self.storage(session_aid).forget_contact(&bare).await
    }

    pub async fn reset_identity(
        &self,
        account_id: i64,
        own_jid: &str,
        session: Option<&AccountSession>,
    ) -> Result<()> {
        let storage = self.storage(account_id);
        storage.wipe().await?;
        self.identities.lock().await.remove(&account_id);
        self.own_bundles.write().unwrap().remove(&account_id);
        self.devices
            .write()
            .unwrap()
            .retain(|(a, _), _| *a != account_id);
        self.ensure_ready(account_id, own_jid, session, session.is_some_and(AccountSession::online))
            .await?;
        Ok(())
    }

    pub async fn verification_uri(&self, account_id: i64, own_jid: &str) -> Result<String> {
        if crate::qr::is_matrix_user_id(own_jid) {
            return Ok(crate::qr::share_account_uri(
                ward_storage::models::Protocol::Matrix,
                own_jid,
            ));
        }
        let bundle = self
            .ensure_ready(account_id, own_jid, None, false)
            .await?;
        Ok(format!(
            "xmpp:{}?pq-sid-{}={}",
            bare_jid(own_jid),
            bundle.device_id,
            bundle.fingerprint
        ))
    }

    pub async fn verify_uri(&self, account_id: i64, raw_uri: &str) -> Result<(usize, usize)> {
        let parsed = uri::parse_xmpp(raw_uri)
            .ok_or_else(|| CoreError::Other("invalid xmpp: URI".into()))?;
        let bare = bare_jid(&parsed.jid);
        let mut matched = 0usize;
        let mut total = 0usize;
        for (did, fp) in &parsed.pq {
            total += 1;
            if let Some(dev) = self.storage(account_id).get_device(&bare, *did).await?
                && dev.fingerprint.eq_ignore_ascii_case(fp)
            {
                self.trust_device(account_id, &bare, *did, "VERIFIED").await?;
                matched += 1;
            }
        }
        Ok((matched, total))
    }

    pub async fn export_trust(&self, account_id: i64, passphrase: &str) -> Result<Vec<u8>> {
        let rows = self.storage(account_id).list_devices(None).await?;
        let entries: Vec<TrustEntry> = rows
            .into_iter()
            .filter(|r| matches!(r.trust.as_str(), "VERIFIED" | "DISTRUSTED") && !r.fingerprint.is_empty())
            .map(|r| TrustEntry {
                jid: r.jid,
                fingerprint: r.fingerprint,
                level: r.trust,
            })
            .collect();
        Ok(export_trust(&entries, passphrase)?)
    }

    pub async fn import_trust(
        &self,
        account_id: i64,
        blob: &[u8],
        passphrase: &str,
    ) -> Result<usize> {
        let entries = import_trust(blob, passphrase)?;
        let rows = self.storage(account_id).list_devices(None).await?;
        let mut applied = 0usize;
        for entry in entries {
            let bare = bare_jid(&entry.jid);
            for r in &rows {
                if r.jid == bare && r.fingerprint.eq_ignore_ascii_case(&entry.fingerprint) {
                    self.trust_device(account_id, &bare, r.device_id as u32, &entry.level)
                        .await?;
                    applied += 1;
                }
            }
        }
        Ok(applied)
    }

    pub async fn export_device(
        &self,
        account_id: i64,
        own_jid: &str,
        passphrase: &str,
    ) -> Result<Vec<u8>> {
        self.ensure_ready(account_id, own_jid, None, false).await?;
        let kv = self.db.run(move |db| db.pq_dump(account_id)).await?;
        let id = self
            .identities
            .lock()
            .await
            .get(&account_id)
            .cloned()
            .ok_or_else(|| CoreError::Other("identity missing".into()))?;
        let payload = DeviceBackup {
            jid: bare_jid(own_jid),
            identity: id,
            kv,
        };
        Ok(seal(&payload, passphrase, "pq-device")?)
    }

    pub async fn import_device(
        &self,
        account_id: i64,
        own_jid: &str,
        blob: &[u8],
        passphrase: &str,
    ) -> Result<()> {
        let payload: DeviceBackup = unseal(blob, passphrase, "pq-device")?;
        if bare_jid(&payload.jid) != bare_jid(own_jid) {
            return Err(CoreError::Other(
                "this backup belongs to another account".into(),
            ));
        }
        let kv = payload.kv;
        self.db
            .run(move |db| db.pq_replace_all(account_id, &kv))
            .await?;
        self.storage(account_id).save_identity(&payload.identity).await?;
        let b = keys::export_bundle(&payload.identity, &bare_jid(own_jid))
            .map_err(|e| CoreError::Other(e.to_string()))?;
        self.identities.lock().await.insert(account_id, payload.identity);
        self.own_bundles.write().unwrap().insert(account_id, b);
        Ok(())
    }
}

fn random_device_id() -> u32 {
    let mut buf = [0u8; 4];
    let _ = getrandom::fill(&mut buf);
    (u32::from_le_bytes(buf) & 0x7FFF_FFFF).max(1)
}

pub fn split_sce_children(el: &Element) -> (Vec<Element>, Vec<Element>) {
    stanzas::split_content(el)
}

fn is_encryption_wrapper_tag(c: &Element) -> bool {
    matches!(
        (c.ns.as_str(), c.name.as_str()),
        (NS_PQ, "encrypted")
            | (stanzas::NS_OMEMO2, "encrypted")
            | (stanzas::NS_OMEMO, "encrypted")
            | (stanzas::NS_OPENPGP, "openpgp")
            | (NS_CLIENT, "body")
            | (NS_EME, "encryption")
    )
}

fn finalize_decrypted_message(inc: &mut IncomingMessage, inner: &Element) {
    let outer_markdown = inc.pm.markdown;
    let outer_hints = inc.pm.hints.clone();
    let outer_wrapper = inc.pm.wrapper.clone();
    let outer_stanza_ids = inc.pm.stanza_ids.clone();
    let outer_delay = inc.pm.delay;

    let mut pm = stanzas::parse_message(inner);
    pm.markdown = pm.markdown || outer_markdown;
    if pm.hints.is_empty() {
        pm.hints = outer_hints;
    }
    pm.wrapper = outer_wrapper;
    if pm.stanza_ids.is_empty() {
        pm.stanza_ids = outer_stanza_ids;
    }
    pm.delay = pm.delay.or(outer_delay);
    inc.pm = pm;
}

pub fn apply_sce_content_xml(
    inc: &mut IncomingMessage,
    mut inner: Element,
    content_xml: &[String],
) {
    inner.children.retain(|n| match n {
        ward_xmpp::Node::Element(c) => !is_encryption_wrapper_tag(c) && !stanzas::is_sce_content(c),
        _ => true,
    });
    for xml in content_xml {
        match Element::from_xml(xml) {
            Ok(mut parsed_child) => {
                if matches!(parsed_child.name.as_str(), "body" | "subject" | "thread")
                    && (parsed_child.ns.is_empty() || parsed_child.ns == "urn:xmpp:sce:1")
                {
                    parsed_child.ns = NS_CLIENT.to_string();
                }
                inner.add_child(parsed_child);
            }
            Err(e) => {
                tracing::warn!(error = %e, xml = %xml, "failed to parse decrypted SCE content child XML");
            }
        }
    }
    finalize_decrypted_message(inc, &inner);
}

/// Apply decrypted Legacy OMEMO 0.3 plaintext body while preserving outer non-body
/// extensions (`<replace>`, `<reply>`, `<fallback>`, `<spoiler>`, `<silent>`, etc.).
pub(crate) fn apply_legacy_body(inc: &mut IncomingMessage, mut inner: Element, body_text: &str) {
    inner.children.retain(|n| match n {
        ward_xmpp::Node::Element(c) => !is_encryption_wrapper_tag(c),
        _ => true,
    });
    inner.add_child(Element::new("body", NS_CLIENT).with_text(body_text));
    finalize_decrypted_message(inc, &inner);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apply_legacy_body_preserves_outer_correction_reply_and_spoiler() {
        let raw = Element::from_xml(
            "<message xmlns='jabber:client' from='bob@example.org/phone' to='alice@example.org' type='chat' id='m2'>\
                <encrypted xmlns='eu.siacs.conversations.axolotl'><header sid='1'/><payload>AAAA</payload></encrypted>\
                <encryption xmlns='urn:xmpp:eme:0' namespace='eu.siacs.conversations.axolotl'/>\
                <replace xmlns='urn:xmpp:message-correct:0' id='m1'/>\
                <reply xmlns='urn:xmpp:reply:0' to='alice@example.org' id='orig-1'/>\
                <spoiler xmlns='urn:xmpp:spoiler:0'>hint</spoiler>\
                <body>fallback</body>\
            </message>",
        )
        .unwrap();
        let pm = stanzas::parse_message(&raw);
        let mut inc = IncomingMessage::new(pm, false, "bob@example.org".into(), 1000, "live", "");
        apply_legacy_body(&mut inc, raw, "Edited secret text");

        assert_eq!(inc.pm.body.as_deref(), Some("Edited secret text"));
        assert_eq!(inc.pm.correction_of, "m1");
        assert_eq!(
            inc.pm.reply_to,
            Some(("alice@example.org".into(), "orig-1".into()))
        );
        assert_eq!(inc.pm.spoiler.as_deref(), Some("hint"));
        assert!(inc.pm.omemo.is_none());
    }

    #[test]
    fn apply_sce_content_xml_strips_outer_spoofed_correction_and_wrappers() {
        let raw = Element::from_xml(
            "<message xmlns='jabber:client' from='bob@example.org/phone' to='alice@example.org' type='chat' id='m3'>\
                <encrypted xmlns='urn:xmpp:omemo:2'><header sid='1'/><payload>AAAA</payload></encrypted>\
                <replace xmlns='urn:xmpp:message-correct:0' id='spoofed'/>\
                <body>fallback</body>\
            </message>",
        )
        .unwrap();
        let pm = stanzas::parse_message(&raw);
        let mut inc = IncomingMessage::new(pm, false, "bob@example.org".into(), 1000, "live", "");
        apply_sce_content_xml(&mut inc, raw, &["<body xmlns='jabber:client'>Real text</body>".into()]);

        assert_eq!(inc.pm.body.as_deref(), Some("Real text"));
        assert!(inc.pm.correction_of.is_empty());
        assert!(inc.pm.omemo2.is_none());
    }
}
