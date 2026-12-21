//! OMEMO 2 (`urn:xmpp:omemo:2`) and Legacy OMEMO 0.3 (`eu.siacs.conversations.axolotl`)
//! service wrapping `ward_omemo`, with `DbOmemoStore`, legacy carbon split fix,
//! startup device-list repair, 5-minute rate-limited self-healing, diagnostics, and backups.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, RwLock, Weak};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use ward_omemo::sce;
use ward_omemo::session::{DeviceInfo, OmemoDiagnostics, OmemoManager};
use ward_omemo::stanzas::{
    build_bundle, build_device_list, build_encrypted, is_key_exchange, parse_bundle,
    parse_device_list, parse_encrypted, DeviceListEntry,
};
use ward_omemo::store::{repair_device_lists, OmemoStore};
use ward_omemo::{
    EncryptedEnvelope, OmemoError, OmemoVersion, TrustLevel, NS_OMEMO2, NS_OMEMO2_BUNDLES,
    NS_OMEMO2_DEVICES, NS_OMEMO_LEGACY, NS_OMEMO_LEGACY_BUNDLES, NS_OMEMO_LEGACY_DEVICES,
};
use ward_storage::util::bare_jid;
use ward_storage::{DbHandle, OmemoDeviceRow};
use ward_xmpp::stanzas::{self, NS_CLIENT, NS_HINTS};
use ward_xmpp::{pep, uri, Element};

use crate::core::Core;
use crate::models::{ChatRuntime, CoreError, CoreEvent, DeviceItem, IncomingMessage, Result};
use crate::pep::{open_publish_options, Pep};
use crate::pq::service::{apply_legacy_body, apply_sce_content_xml, split_sce_children};
use crate::session::AccountSession;
use crate::util::timestamp_ms;

pub const SELF_HEAL_COOLDOWN_SECS: u64 = 300;
pub const DEFAULT_PREKEY_TARGET: usize = 100;
const FALLBACK_BODY: &str =
    "I sent you an OMEMO encrypted message but your client doesn't seem to support that.";

#[derive(Debug, Clone)]
enum StoreOp {
    Set(String, String),
    Delete(String),
    ReplaceAll(BTreeMap<String, String>),
    Wipe,
}

#[derive(Default)]
struct StoreInner {
    data: BTreeMap<String, String>,
    ops: Vec<StoreOp>,
}

/// Thread-safe, flushable `OmemoStore` backed by SQLite `omemo_store`.
#[derive(Clone)]
pub struct DbOmemoStore {
    inner: Arc<std::sync::RwLock<StoreInner>>,
}

impl DbOmemoStore {
    pub async fn load(db: &DbHandle, account_id: i64) -> Result<Self> {
        let map = db.run(move |db| db.omemo_dump(account_id)).await?;
        let data: BTreeMap<String, String> = map.into_iter().collect();
        Ok(Self {
            inner: Arc::new(std::sync::RwLock::new(StoreInner {
                data,
                ops: Vec::new(),
            })),
        })
    }

    pub async fn flush(&self, db: &DbHandle, account_id: i64) -> Result<()> {
        let ops = {
            let mut guard = self.inner.write().unwrap();
            std::mem::take(&mut guard.ops)
        };
        for op in ops {
            match op {
                StoreOp::Set(k, v) => {
                    db.run(move |db| db.omemo_set(account_id, &k, &v)).await?;
                }
                StoreOp::Delete(k) => {
                    db.run(move |db| db.omemo_delete(account_id, &k)).await?;
                }
                StoreOp::ReplaceAll(map) => {
                    let h: HashMap<String, String> = map.into_iter().collect();
                    db.run(move |db| db.omemo_replace_all(account_id, &h)).await?;
                }
                StoreOp::Wipe => {
                    db.run(move |db| db.omemo_wipe(account_id)).await?;
                }
            }
        }
        Ok(())
    }
}

impl OmemoStore for DbOmemoStore {
    fn get(&self, key: &str) -> ward_omemo::Result<Option<String>> {
        Ok(self.inner.read().unwrap().data.get(key).cloned())
    }

    fn set(&self, key: &str, value: &str) -> ward_omemo::Result<()> {
        let mut guard = self.inner.write().unwrap();
        guard.data.insert(key.to_string(), value.to_string());
        guard.ops.push(StoreOp::Set(key.to_string(), value.to_string()));
        Ok(())
    }

    fn delete(&self, key: &str) -> ward_omemo::Result<()> {
        let mut guard = self.inner.write().unwrap();
        guard.data.remove(key);
        guard.ops.push(StoreOp::Delete(key.to_string()));
        Ok(())
    }

    fn dump(&self) -> ward_omemo::Result<BTreeMap<String, String>> {
        Ok(self.inner.read().unwrap().data.clone())
    }

    fn replace_all(&self, data: &BTreeMap<String, String>) -> ward_omemo::Result<()> {
        let mut guard = self.inner.write().unwrap();
        guard.data = data.clone();
        guard.ops.push(StoreOp::ReplaceAll(data.clone()));
        Ok(())
    }

    fn wipe(&self) -> ward_omemo::Result<()> {
        let mut guard = self.inner.write().unwrap();
        guard.data.clear();
        guard.ops.push(StoreOp::Wipe);
        Ok(())
    }
}

#[derive(Debug, Clone, Default)]
struct OwnServerDeviceLists {
    omemo2: Option<(Vec<DeviceListEntry>, bool)>,
    legacy: Option<Vec<DeviceListEntry>>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OmemoServiceDiagnostics {
    pub inner: Option<OmemoDiagnostics>,
    pub pep_checked: bool,
    pub pep_listed_omemo2: bool,
    pub pep_listed_legacy: bool,
    pub pep_bundle2_present: bool,
    pub pep_bundle1_present: bool,
    pub pep_error: String,
}

/// Manages OMEMO 2 & Legacy OMEMO 0.3 sessions, device lists, trust, and self-healing.
pub struct OmemoService {
    core: Weak<Core>,
    db: DbHandle,
    managers: Mutex<HashMap<i64, Arc<OmemoManager<DbOmemoStore>>>>,
    stores: Mutex<HashMap<i64, DbOmemoStore>>,
    devices: RwLock<HashMap<(i64, String), Vec<DeviceInfo>>>,
    refreshed: RwLock<HashMap<i64, HashSet<(String, OmemoVersion)>>>,
    heal_cooldowns: Mutex<HashMap<(i64, String, u32), Instant>>,
    history_syncing: RwLock<BTreeSet<i64>>,
    reflections: Mutex<HashMap<String, Vec<String>>>,
}

impl OmemoService {
    pub fn new(core: Weak<Core>, db: DbHandle) -> Self {
        Self {
            core,
            db,
            managers: Mutex::new(HashMap::new()),
            stores: Mutex::new(HashMap::new()),
            devices: RwLock::new(HashMap::new()),
            refreshed: RwLock::new(HashMap::new()),
            heal_cooldowns: Mutex::new(HashMap::new()),
            history_syncing: RwLock::new(BTreeSet::new()),
            reflections: Mutex::new(HashMap::new()),
        }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub fn available(&self) -> bool {
        true
    }

    pub fn legacy_enabled(&self) -> bool {
        self.core()
            .is_none_or(|c| c.settings.get_bool("encryption.legacy_omemo"))
    }

    pub fn btbv(&self, _account_id: i64) -> bool {
        self.core()
            .is_none_or(|c| c.settings.get_str("encryption.trust") == "btbv")
    }

    pub fn register_pep_handlers(core: &Arc<Core>) {
        for (node, ver) in [
            (NS_OMEMO2_DEVICES, OmemoVersion::Omemo2),
            (NS_OMEMO_LEGACY_DEVICES, OmemoVersion::Legacy),
        ] {
            let weak = Arc::downgrade(core);
            core.pep.register(
                node,
                move |session, frm, items, retracted| {
                    let weak = weak.clone();
                    async move {
                        if let Some(c) = weak.upgrade() {
                            c.omemo
                                .on_device_list(&session, &frm, &items, &retracted, ver)
                                .await;
                        }
                    }
                },
                true,
            );
        }
    }

    pub fn ready(&self, account_id: i64) -> bool {
        self.managers
            .try_lock()
            .is_ok_and(|m| m.contains_key(&account_id))
    }

    pub fn has_peer_devices(&self, account_id: i64, jid: &str) -> bool {
        let bare = bare_jid(jid);
        self.devices
            .read()
            .unwrap()
            .get(&(account_id, bare))
            .is_some_and(|v| !v.is_empty())
    }

    pub async fn load_cache(&self) -> Result<()> {
        if let Some(core) = self.core() {
            for acc in core.accounts.list() {
                let aid = acc.row.id;
                if let Ok(mgr) = self.ensure_manager(aid, &acc.row.jid).await {
                    for jid in self
                        .db
                        .run(move |db| db.omemo_distinct_jids(aid))
                        .await
                        .unwrap_or_default()
                    {
                        if let Ok(list) = mgr.list_devices(&jid) {
                            let active: Vec<_> = list.into_iter().filter(|d| d.active).collect();
                            if !active.is_empty() {
                                self.devices
                                    .write()
                                    .unwrap()
                                    .insert((aid, jid), active);
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn drop_account(&self, account_id: i64) {
        self.devices
            .write()
            .unwrap()
            .retain(|(aid, _), _| *aid != account_id);
        self.refreshed.write().unwrap().remove(&account_id);
        self.history_syncing.write().unwrap().remove(&account_id);
        if let Ok(mut guard) = self.managers.try_lock() {
            guard.remove(&account_id);
        }
        if let Ok(mut guard) = self.stores.try_lock() {
            guard.remove(&account_id);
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

    /// Initialize `OmemoManager` for an account, run `repair_device_lists`, and flush to SQLite.
    pub async fn ensure_manager(
        &self,
        account_id: i64,
        own_jid: &str,
    ) -> Result<Arc<OmemoManager<DbOmemoStore>>> {
        if crate::qr::is_matrix_user_id(own_jid) {
            return Err(CoreError::Other(
                "OMEMO is only used for XMPP accounts".into(),
            ));
        }
        if let Some(existing) = self.managers.lock().await.get(&account_id).cloned() {
            return Ok(existing);
        }
        let bare = bare_jid(own_jid);
        let store = DbOmemoStore::load(&self.db, account_id).await?;
        let repaired = repair_device_lists(&store)?;
        if repaired {
            store.flush(&self.db, account_id).await?;
        }
        let mgr = Arc::new(OmemoManager::with_btbv(store.clone(), self.btbv(account_id)));
        let _ = mgr.init(&bare)?;
        if self.legacy_enabled() {
            let _ = mgr.init_version(&bare, OmemoVersion::Legacy)?;
        }
        store.flush(&self.db, account_id).await?;

        self.stores.lock().await.insert(account_id, store);
        self.managers.lock().await.insert(account_id, mgr.clone());
        Ok(mgr)
    }

    async fn flush_store(&self, account_id: i64) -> Result<()> {
        if let Some(store) = self.stores.lock().await.get(&account_id).cloned() {
            store.flush(&self.db, account_id).await?;
        }
        Ok(())
    }

    pub async fn on_online(&self, session: &AccountSession, resumed: bool) -> Result<()> {
        if resumed && self.ready(session.account_id) {
            return Ok(());
        }
        if !resumed {
            self.refreshed.write().unwrap().remove(&session.account_id);
        }
        let mgr = self
            .ensure_manager(session.account_id, &session.jid())
            .await?;
        let own = bare_jid(&session.jid());
        let server_lists = self.fetch_own_server_lists(session, &mgr, &own).await;
        self.publish_own_bundles_and_lists(session, &mgr, false, Some(&server_lists))
            .await?;
        if let Some(core) = self.core() {
            core.accounts.update_runtime(session.account_id, |a| {
                a.omemo_ready = true;
            });
            core.emit(CoreEvent::E2eReady {
                account_id: session.account_id,
                protocol: "omemo".to_string(),
            });
        }
        Ok(())
    }

    async fn fetch_own_server_lists(
        &self,
        session: &AccountSession,
        mgr: &OmemoManager<DbOmemoStore>,
        own: &str,
    ) -> OwnServerDeviceLists {
        let mut out = OwnServerDeviceLists::default();
        for (node, ver) in [
            (NS_OMEMO2_DEVICES, OmemoVersion::Omemo2),
            (NS_OMEMO_LEGACY_DEVICES, OmemoVersion::Legacy),
        ] {
            if ver == OmemoVersion::Legacy && !self.legacy_enabled() {
                continue;
            }
            if let Ok(items) = Pep::get_items(session, Some(own), node, &[], Some(1)).await {
                for it in items {
                    if let Some(p) = it.payload {
                        let wrong_ns = ver == OmemoVersion::Omemo2 && p.ns != NS_OMEMO2;
                        if let Ok(entries) = parse_device_list(ver, &p.to_xml()) {
                            let _ = mgr.update_device_list(own, ver, &entries);
                            match ver {
                                OmemoVersion::Omemo2 => {
                                    out.omemo2 = Some((entries, wrong_ns));
                                }
                                OmemoVersion::Legacy => {
                                    out.legacy = Some(entries);
                                }
                            }
                            break;
                        }
                    }
                }
            }
        }
        let _ = self.flush_store(session.account_id).await;
        if let Ok(devs) = mgr.list_devices(own) {
            let active: Vec<_> = devs.into_iter().filter(|d| d.active).collect();
            self.devices
                .write()
                .unwrap()
                .insert((session.account_id, own.to_string()), active);
        }
        let mut ref_guard = self.refreshed.write().unwrap();
        let set = ref_guard.entry(session.account_id).or_default();
        set.insert((own.to_string(), OmemoVersion::Omemo2));
        if self.legacy_enabled() {
            set.insert((own.to_string(), OmemoVersion::Legacy));
        }
        drop(ref_guard);
        out
    }

    fn bundle_signature(b: &ward_omemo::PreKeyBundle) -> String {
        use std::fmt::Write as _;
        let mut sig = format!(
            "v2:{}:{}:{}:",
            b.device_id,
            b.signed_prekey_id,
            b.prekeys.len()
        );
        if let Some((first_id, _)) = b.prekeys.first() {
            let _ = write!(sig, "{first_id}:");
        }
        if let Some((last_id, _)) = b.prekeys.last() {
            let _ = write!(sig, "{last_id}:");
        }
        for byte in b.identity_key.iter().chain(b.signed_prekey.iter()) {
            let _ = write!(sig, "{byte:02x}");
        }
        sig
    }

    async fn publish_own_bundles_and_lists(
        &self,
        session: &AccountSession,
        mgr: &OmemoManager<DbOmemoStore>,
        force: bool,
        server_lists: Option<&OwnServerDeviceLists>,
    ) -> Result<()> {
        let own = bare_jid(&session.jid());
        let opts = open_publish_options("1");
        let store_opt = self.stores.lock().await.get(&session.account_id).cloned();

        if let Ok(b2) = mgr.own_bundle(OmemoVersion::Omemo2) {
            let sig_key = "/ward_rust/omemo2_published_bundle_sig";
            let cur_sig = Self::bundle_signature(&b2);
            let prev_sig = store_opt
                .as_ref()
                .and_then(|s| s.get(sig_key).ok().flatten());
            let (server_entries, wrong_ns) = match server_lists.and_then(|sl| sl.omemo2.as_ref()) {
                Some((entries, wrong)) => (Some(entries), *wrong),
                None => (None, false),
            };
            let listed_ok = server_entries.is_some_and(|entries| {
                !wrong_ns
                    && entries
                        .iter()
                        .any(|d| d.id == b2.device_id && d.label.as_deref() == Some("Ward"))
            });
            let need_bundle = force || !listed_ok || prev_sig.as_deref() != Some(cur_sig.as_str());
            if need_bundle {
                let xml = build_bundle(&b2)?;
                if let Ok(el) = Element::from_xml(&xml) {
                    let item_id = b2.device_id.to_string();
                    let opts_max = open_publish_options("max");
                    if Pep::publish(
                        session,
                        NS_OMEMO2_BUNDLES,
                        el,
                        Some(&item_id),
                        Some(&opts_max),
                    )
                    .await
                    .is_ok()
                        && let Some(ref st) = store_opt
                    {
                        let _ = st.set(sig_key, &cur_sig);
                    }
                }
            }
            if force || !listed_ok {
                let mut devs: Vec<DeviceListEntry> = if let Some(entries) = server_entries {
                    entries.clone()
                } else {
                    mgr.list_devices(&own)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|d| d.active && d.versions.contains(&OmemoVersion::Omemo2))
                        .map(|d| DeviceListEntry {
                            id: d.device_id,
                            label: d.label,
                        })
                        .collect()
                };
                if let Some(existing) = devs.iter_mut().find(|d| d.id == b2.device_id) {
                    existing.label = Some("Ward".to_string());
                } else {
                    devs.push(DeviceListEntry {
                        id: b2.device_id,
                        label: Some("Ward".to_string()),
                    });
                }
                if let Ok(list_xml) = build_device_list(OmemoVersion::Omemo2, &devs)
                    && let Ok(el) = Element::from_xml(&list_xml)
                {
                    let _ = Pep::publish(
                        session,
                        NS_OMEMO2_DEVICES,
                        el,
                        Some("current"),
                        Some(&opts),
                    )
                    .await;
                }
            }
        }
        if self.legacy_enabled()
            && let Ok(b1) = mgr.own_bundle(OmemoVersion::Legacy)
        {
            let sig_key = "/ward_rust/legacy_published_bundle_sig";
            let cur_sig = Self::bundle_signature(&b1);
            let prev_sig = store_opt
                .as_ref()
                .and_then(|s| s.get(sig_key).ok().flatten());
            let server_entries = server_lists.and_then(|sl| sl.legacy.as_ref());
            let listed_ok =
                server_entries.is_some_and(|entries| entries.iter().any(|d| d.id == b1.device_id));
            let need_bundle = force || !listed_ok || prev_sig.as_deref() != Some(cur_sig.as_str());
            if need_bundle {
                let xml = build_bundle(&b1)?;
                if let Ok(el) = Element::from_xml(&xml) {
                    let node = format!("{NS_OMEMO_LEGACY_BUNDLES}:{}", b1.device_id);
                    if Pep::publish(session, &node, el, Some("current"), Some(&opts))
                        .await
                        .is_ok()
                        && let Some(ref st) = store_opt
                    {
                        let _ = st.set(sig_key, &cur_sig);
                    }
                }
            }
            if force || !listed_ok {
                let mut devs: Vec<DeviceListEntry> = if let Some(entries) = server_entries {
                    entries.clone()
                } else {
                    mgr.list_devices(&own)
                        .unwrap_or_default()
                        .into_iter()
                        .filter(|d| d.active && d.versions.contains(&OmemoVersion::Legacy))
                        .map(|d| DeviceListEntry {
                            id: d.device_id,
                            label: d.label,
                        })
                        .collect()
                };
                if !devs.iter().any(|d| d.id == b1.device_id) {
                    devs.push(DeviceListEntry {
                        id: b1.device_id,
                        label: None,
                    });
                }
                if let Ok(list_xml) = build_device_list(OmemoVersion::Legacy, &devs)
                    && let Ok(el) = Element::from_xml(&list_xml)
                {
                    let _ = Pep::publish(
                        session,
                        NS_OMEMO_LEGACY_DEVICES,
                        el,
                        Some("current"),
                        Some(&opts),
                    )
                    .await;
                }
            }
        }
        let _ = self.flush_store(session.account_id).await;
        Ok(())
    }

    async fn on_device_list(
        &self,
        session: &AccountSession,
        frm: &str,
        items: &[pep::PepItem],
        retracted: &[String],
        version: OmemoVersion,
    ) {
        let Ok(mgr) = self.ensure_manager(session.account_id, &session.jid()).await else {
            return;
        };
        let bare = bare_jid(frm);
        let entries = if !retracted.is_empty() && items.is_empty() {
            Vec::new()
        } else {
            items
                .iter()
                .filter_map(|it| it.payload.as_ref())
                .find_map(|p| parse_device_list(version, &p.to_xml()).ok())
                .unwrap_or_default()
        };
        let _ = mgr.update_device_list(&bare, version, &entries);
        let _ = self.flush_store(session.account_id).await;
        if let Ok(devs) = mgr.list_devices(&bare) {
            let active: Vec<_> = devs.into_iter().filter(|d| d.active).collect();
            self.devices
                .write()
                .unwrap()
                .insert((session.account_id, bare.clone()), active);
        }
        self.refreshed
            .write()
            .unwrap()
            .entry(session.account_id)
            .or_default()
            .insert((bare.clone(), version));
        let ts = timestamp_ms();
        for e in &entries {
            let aid = session.account_id;
            let b = bare.clone();
            let did = e.id as i64;
            let _ = self
                .db
                .run(move |db| db.omemo_upsert_device(aid, &b, did, ts, None, None))
                .await;
        }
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

    pub async fn refresh(
        &self,
        session: &AccountSession,
        jid: &str,
        force: bool,
    ) -> Result<Vec<DeviceInfo>> {
        let mgr = self
            .ensure_manager(session.account_id, &session.jid())
            .await?;
        let bare = bare_jid(jid);
        let mut fetched_any = false;
        for (node, ver) in [
            (NS_OMEMO2_DEVICES, OmemoVersion::Omemo2),
            (NS_OMEMO_LEGACY_DEVICES, OmemoVersion::Legacy),
        ] {
            if ver == OmemoVersion::Legacy && !self.legacy_enabled() {
                continue;
            }
            if !force
                && self
                    .refreshed
                    .read()
                    .unwrap()
                    .get(&session.account_id)
                    .is_some_and(|s| s.contains(&(bare.clone(), ver)))
            {
                continue;
            }
            fetched_any = true;
            if let Ok(items) = Pep::get_items(session, Some(&bare), node, &[], Some(1)).await {
                for it in items {
                    if let Some(p) = it.payload
                        && let Ok(entries) = parse_device_list(ver, &p.to_xml())
                    {
                        let _ = mgr.update_device_list(&bare, ver, &entries);
                    }
                }
            }
            self.refreshed
                .write()
                .unwrap()
                .entry(session.account_id)
                .or_default()
                .insert((bare.clone(), ver));
        }
        if !fetched_any {
            return Ok(mgr.list_devices(&bare)?);
        }
        self.flush_store(session.account_id).await?;
        let devs = mgr.list_devices(&bare)?;
        let active: Vec<_> = devs.iter().filter(|d| d.active).cloned().collect();
        self.devices
            .write()
            .unwrap()
            .insert((session.account_id, bare.clone()), active);
        if let Some(core) = self.core() {
            for chat in core.chats.for_account(session.account_id) {
                if chat.row.jid == bare {
                    core.e2e.refresh(chat.row.id);
                }
            }
        }
        Ok(devs)
    }

    async fn fetch_and_process_bundle(
        &self,
        session: &AccountSession,
        mgr: &OmemoManager<DbOmemoStore>,
        jid: &str,
        device_id: u32,
        version: OmemoVersion,
    ) -> Result<()> {
        let bare = bare_jid(jid);
        let items = match version {
            OmemoVersion::Omemo2 => {
                let did_str = device_id.to_string();
                Pep::get_items(
                    session,
                    Some(&bare),
                    NS_OMEMO2_BUNDLES,
                    &[did_str.as_str()],
                    None,
                )
                .await?
            }
            OmemoVersion::Legacy => {
                let node = format!("{NS_OMEMO_LEGACY_BUNDLES}:{device_id}");
                Pep::get_items(session, Some(&bare), &node, &[], Some(1)).await?
            }
        };
        for it in items {
            if let Some(p) = it.payload
                && let Ok(bundle) = parse_bundle(version, device_id, &p.to_xml())
            {
                mgr.process_bundle(&bare, bundle)?;
                self.flush_store(session.account_id).await?;
                return Ok(());
            }
        }
        Err(CoreError::Other(format!(
            "no {version:?} bundle for {bare}/{device_id}"
        )))
    }

    pub async fn list_devices(
        &self,
        account_id: i64,
        own_jid: &str,
        jid: &str,
    ) -> Result<Vec<DeviceItem>> {
        let mgr = self.ensure_manager(account_id, own_jid).await?;
        let bare = bare_jid(jid);
        let devs = mgr.list_devices(&bare)?;
        let b2 = bare.clone();
        let meta: HashMap<i64, OmemoDeviceRow> = self
            .db
            .run(move |db| db.omemo_list_devices(account_id, Some(&b2)))
            .await?
            .into_iter()
            .map(|r| (r.device_id, r))
            .collect();
        Ok(devs
            .into_iter()
            .map(|d| {
                let row = meta.get(&(d.device_id as i64));
                let mut vers: Vec<&str> = d
                    .versions
                    .iter()
                    .map(|v| match v {
                        OmemoVersion::Omemo2 => "omemo2",
                        OmemoVersion::Legacy => "omemo",
                    })
                    .collect();
                vers.sort_unstable();
                DeviceItem {
                    jid: d.jid,
                    device_id: d.device_id as i64,
                    fingerprint: d.fingerprint,
                    label: d.label.unwrap_or_default(),
                    trust: d.trust.ui_label().to_string(),
                    active: d.active,
                    inactive: !d.active,
                    own: d.own,
                    this_device: d.this_device,
                    versions: vers.join(","),
                    first_seen: row.map(|r| r.first_seen).unwrap_or(0),
                    last_used: row.and_then(|r| r.last_message).unwrap_or(0),
                    kind: "omemo".to_string(),
                }
            })
            .collect())
    }

    pub async fn set_trust(
        &self,
        account_id: i64,
        own_jid: &str,
        jid: &str,
        device_id: u32,
        level: TrustLevel,
    ) -> Result<()> {
        let mgr = self.ensure_manager(account_id, own_jid).await?;
        let bare = bare_jid(jid);
        mgr.set_trust(&bare, device_id, level)?;
        self.flush_store(account_id).await?;
        if let Ok(devs) = mgr.list_devices(&bare) {
            let active: Vec<_> = devs.into_iter().filter(|d| d.active).collect();
            self.devices
                .write()
                .unwrap()
                .insert((account_id, bare.clone()), active);
        }
        if level == TrustLevel::Verified {
            let ts = timestamp_ms();
            let _ = self
                .db
                .run(move |db| db.omemo_set_verified(account_id, &bare, device_id as i64, Some(ts)))
                .await;
        }
        Ok(())
    }

    pub fn describe(&self, chat: &ChatRuntime) -> (String, String) {
        let aid = chat.row.account_id;
        let force = self
            .core()
            .map(|c| c.e2e.omemo_force_mode(chat))
            .unwrap_or("");
        if chat.row.chat_type == "groupchat" {
            let recips = self
                .core()
                .map(|c| c.muc.encryption_recipients(chat))
                .unwrap_or_default();
            if recips.is_empty() {
                return (
                    "blocked".into(),
                    "No other members in this group have an encryption key yet".into(),
                );
            }
            let ver = self.choose_send_version(aid, &recips, force, true);
            let label = match ver {
                OmemoVersion::Legacy => "Encrypted end-to-end with OMEMO (legacy)",
                OmemoVersion::Omemo2 => "Encrypted end-to-end with OMEMO 2",
            };
            return ("encrypted".into(), label.into());
        }
        if !self.has_peer_devices(aid, &chat.row.jid) {
            return (
                "plain".into(),
                "This contact has no OMEMO devices yet".into(),
            );
        }
        let ver = self.choose_send_version(aid, std::slice::from_ref(&chat.row.jid), force, true);
        let label = match ver {
            OmemoVersion::Legacy => "Encrypted end-to-end with OMEMO (legacy)",
            OmemoVersion::Omemo2 => "Encrypted end-to-end with OMEMO 2",
        };
        ("encrypted".into(), label.into())
    }

    /// Resolve which OMEMO wire version to use when sending to `peer_recipients`.
    ///
    /// - Explicit `force` (`"omemo2"` or `"omemo-legacy"`) always wins.
    /// - `"prefer-legacy"` (default lowest-compatible mode): selects Legacy OMEMO whenever
    ///   Legacy is enabled and any eligible peer device supports Legacy (or no peer devices
    ///   are known yet), falling back to OMEMO 2 only if peer devices are strictly OMEMO 2.
    /// - `""` (OMEMO 2 / PQ-fallback mode): selects Legacy when any active eligible peer
    ///   device only supports Legacy (e.g. Gajim), otherwise OMEMO 2.
    ///
    /// Selection depends solely on `force` and eligible peer devices regardless of whether
    /// the stanza carries a `<body>`, so body-less stanzas (`<displayed/>`, `<reactions/>`,
    /// `<retract/>`) in Legacy / mixed-device chats stay on `OmemoVersion::Legacy` and pass
    /// through unencrypted instead of upgrading to OMEMO 2.
    pub fn choose_send_version(
        &self,
        account_id: i64,
        peer_recipients: &[String],
        force: &str,
        _has_body: bool,
    ) -> OmemoVersion {
        if force == "omemo2" {
            return OmemoVersion::Omemo2;
        }
        if force == "omemo-legacy" {
            return OmemoVersion::Legacy;
        }
        if self.legacy_enabled() {
            if peer_recipients.is_empty() {
                if force == "prefer-legacy" {
                    return OmemoVersion::Legacy;
                }
                return OmemoVersion::Omemo2;
            }
            let btbv_on = self.btbv(account_id);
            let devs_guard = self.devices.read().unwrap();
            let mut peer_has_ns2 = false;
            let mut peer_has_ns1 = false;
            let mut peer_has_legacy_only = false;

            for j in peer_recipients {
                let Some(list) = devs_guard.get(&(account_id, bare_jid(j))) else {
                    continue;
                };
                let has_verified = list
                    .iter()
                    .any(|d| d.active && d.trust == TrustLevel::Verified);
                for d in list {
                    if !d.active {
                        continue;
                    }
                    let eligible = d.trust.is_encrypted_to()
                        || (btbv_on && !has_verified && d.trust == TrustLevel::Undecided);
                    if !eligible {
                        continue;
                    }
                    let has_2 = d.versions.contains(&OmemoVersion::Omemo2);
                    let has_1 = d.versions.contains(&OmemoVersion::Legacy);
                    if has_2 {
                        peer_has_ns2 = true;
                    }
                    if has_1 {
                        peer_has_ns1 = true;
                    }
                    if has_1 && !has_2 {
                        peer_has_legacy_only = true;
                    }
                }
            }

            if force == "prefer-legacy" {
                if peer_has_ns1 || !peer_has_ns2 {
                    return OmemoVersion::Legacy;
                }
                return OmemoVersion::Omemo2;
            }

            if peer_has_legacy_only || (!peer_has_ns2 && peer_has_ns1) {
                return OmemoVersion::Legacy;
            }
        }
        OmemoVersion::Omemo2
    }

    pub fn set_cached_devices(&self, account_id: i64, jid: &str, devices: Vec<DeviceInfo>) {
        self.devices
            .write()
            .unwrap()
            .insert((account_id, bare_jid(jid)), devices);
    }

    pub async fn encrypt_stanza(
        &self,
        session: &AccountSession,
        chat: &ChatRuntime,
        el: &Element,
        force: &str,
    ) -> Result<(Element, String)> {
        let aid = session.account_id;
        let own_jid = bare_jid(&session.jid());
        let mgr = self.ensure_manager(aid, &own_jid).await?;

        let recips: Vec<String> = if chat.row.chat_type == "groupchat" {
            self.core()
                .map(|c| c.muc.encryption_recipients(chat))
                .unwrap_or_default()
        } else if chat.row.jid == own_jid {
            Vec::new()
        } else {
            vec![chat.row.jid.clone()]
        };

        let mut all_jids: BTreeSet<String> = recips.iter().cloned().collect();
        all_jids.insert(own_jid.clone());
        for j in &all_jids {
            let _ = self.refresh(session, j, false).await;
        }

        let body = el.child_text("body", NS_CLIENT);
        let version = self.choose_send_version(aid, &recips, force, body.is_some());

        if version == OmemoVersion::Legacy && body.is_none() {
            return Ok((el.clone(), String::new()));
        }

        let btbv_on = self.btbv(aid);
        let mut target_pairs: Vec<(String, u32)> = Vec::new();
        for j in &all_jids {
            let bare_j = bare_jid(j);
            let mut list = self
                .devices
                .read()
                .unwrap()
                .get(&(aid, bare_j.clone()))
                .cloned()
                .unwrap_or_default();
            // Apply BTBV (Blind Trust Before Verification) to any Undecided devices
            // (matching Python Ward's `OmemoService._decide_trust`): own other devices
            // or contacts with no Verified devices yet are automatically Blind-trusted.
            if btbv_on {
                let has_verified = list
                    .iter()
                    .any(|d| d.active && d.trust == TrustLevel::Verified);
                let mut changed = false;
                for d in &mut list {
                    if !d.active || d.trust != TrustLevel::Undecided {
                        continue;
                    }
                    if bare_j == own_jid || !has_verified {
                        let _ = mgr.set_trust(&bare_j, d.device_id, TrustLevel::Blind);
                        d.trust = TrustLevel::Blind;
                        changed = true;
                    }
                }
                if changed {
                    self.devices
                        .write()
                        .unwrap()
                        .insert((aid, bare_j.clone()), list.clone());
                }
            }
            for d in list {
                if !d.active || !d.versions.contains(&version) {
                    continue;
                }
                if d.jid == own_jid && mgr.own_device_id(version).ok() == Some(d.device_id) {
                    continue;
                }
                if d.trust.is_encrypted_to() {
                    if !mgr.has_session(&d.jid, d.device_id, version)
                        && let Err(e) = self
                            .fetch_and_process_bundle(session, &mgr, &d.jid, d.device_id, version)
                            .await
                    {
                        tracing::debug!(
                            jid = %d.jid,
                            device_id = d.device_id,
                            ?version,
                            error = %e,
                            "skipping OMEMO device without reachable bundle"
                        );
                    }
                    if mgr.has_session_or_bundle(&d.jid, d.device_id, version) {
                        target_pairs.push((d.jid, d.device_id));
                    }
                }
            }
        }

        let has_peer_target = recips.is_empty()
            || target_pairs
                .iter()
                .any(|(j, _)| recips.iter().any(|r| bare_jid(r) == *j));
        if target_pairs.is_empty() || !has_peer_target {
            if recips.is_empty() && chat.row.jid == own_jid {
                return Err(CoreError::OnlyThisDevice);
            }
            return Err(CoreError::EncryptionBlocked(format!(
                "No reachable trusted OMEMO devices for {}",
                chat.row.jid
            )));
        }

        let (inside, outside) = split_sce_children(el);
        let inside_strs: Vec<String> = inside.iter().map(|c| c.to_xml()).collect();
        let inside_refs: Vec<&str> = inside_strs.iter().map(String::as_str).collect();
        let to_jid = bare_jid(&chat.row.jid);

        let pt = match version {
            OmemoVersion::Omemo2 => sce::wrap_envelope(&inside_refs, &to_jid, &own_jid, None)?,
            OmemoVersion::Legacy => body.clone().unwrap_or_default().into_bytes(),
        };

        let recip_refs: Vec<(&str, u32)> =
            target_pairs.iter().map(|(j, d)| (j.as_str(), *d)).collect();
        let env = mgr.encrypt(&recip_refs, version, &pt).map_err(|e| match e {
            OmemoError::UntrustedDevice { jid, device_id } => CoreError::EncryptionBlocked(format!(
                "Undecided or untrusted OMEMO device {device_id} for {jid}"
            )),
            OmemoError::NoSession { jid, .. } if jid == own_jid && recips.is_empty() => {
                CoreError::OnlyThisDevice
            }
            other => CoreError::Omemo(other),
        })?;
        self.flush_store(aid).await?;

        let enc_xml = build_encrypted(&env)?;
        let enc_el = Element::from_xml(&enc_xml)?;
        let mut out = Element::new(el.name.clone(), el.ns.clone());
        out.attrs = el.attrs.clone();
        for o in outside {
            if o.name != "body" {
                out.add_child(o);
            }
        }
        out.add_child(enc_el);
        if version == OmemoVersion::Legacy {
            for child in &inside {
                if child.name == "body" {
                    continue;
                }
                // Defense-in-depth: never leak aesgcm:// encryption keys outside Legacy OMEMO.
                if matches!(child.ns.as_str(), stanzas::NS_OOB | stanzas::NS_SFS)
                    && child.to_xml().to_ascii_lowercase().contains("aesgcm://")
                {
                    continue;
                }
                out.add_child(child.clone());
            }
        }
        stanzas::add_eme(
            &mut out,
            match version {
                OmemoVersion::Omemo2 => NS_OMEMO2,
                OmemoVersion::Legacy => NS_OMEMO_LEGACY,
            },
            "OMEMO",
        );
        if body.is_some() {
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
        Ok((
            out,
            match version {
                OmemoVersion::Omemo2 => "omemo2".to_string(),
                OmemoVersion::Legacy => "omemo".to_string(),
            },
        ))
    }

    pub async fn decrypt_incoming(
        &self,
        session: &AccountSession,
        el: &Element,
        inc: &mut IncomingMessage,
    ) {
        let aid = session.account_id;
        let own_jid = bare_jid(&session.jid());
        let (inner, _) = stanzas::unwrap_message(el);

        let Some(enc_el) = inc.pm.omemo2.clone().or_else(|| inc.pm.omemo.clone()) else {
            return;
        };
        let is_v2 = inc.pm.omemo2.is_some();
        inc.encryption = if is_v2 { "omemo2" } else { "omemo" }.to_string();

        let group = inc.pm.msg_type == "groupchat";
        if inc.outgoing
            && group
            && !inc.pm.id.is_empty()
            && let Some(reflected) = self.reflections.lock().await.remove(&inc.pm.id)
        {
            apply_sce_content_xml(inc, inner.clone(), &reflected);
            return;
        }

        let sender = if group {
            let bare_room = bare_jid(&inc.pm.from_jid);
            let nick = inc.pm.from_jid.split_once('/').map(|x| x.1).unwrap_or("");
            self.core()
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
                .unwrap_or_default()
        } else if inc.outgoing {
            own_jid.clone()
        } else {
            bare_jid(&inc.pm.from_jid)
        };
        if sender.is_empty() {
            inc.decrypt_error = "Can't decrypt: group does not reveal sender identity".to_string();
            return;
        }

        let env: EncryptedEnvelope = match parse_encrypted(&enc_el.to_xml()) {
            Ok(e) => e,
            Err(e) => {
                inc.decrypt_error = format!("Malformed OMEMO message ({e})");
                return;
            }
        };
        let mgr = match self.ensure_manager(aid, &own_jid).await {
            Ok(m) => m,
            Err(e) => {
                inc.decrypt_error = format!("OMEMO not ready ({e})");
                return;
            }
        };

        let expect_to: Vec<String> = if group {
            vec![bare_jid(&inc.pm.from_jid)]
        } else if inc.outgoing {
            vec![bare_jid(&inc.peer)]
        } else {
            vec![own_jid.clone(), bare_jid(&inc.pm.to_jid)]
        };

        match mgr.decrypt(&sender, &env) {
            Ok(dec) => {
                let _ = self.flush_store(aid).await;
                let s2 = sender.clone();
                let did = dec.sender_device_id as i64;
                let wh = inc.when;
                let _ = self
                    .db
                    .run(move |db| db.omemo_upsert_device(aid, &s2, did, wh, Some(wh), None))
                    .await;
                inc.sender_device = did;
                inc.trust = dec.trust.ui_label().to_string();

                if is_key_exchange(&env) || dec.plaintext.is_empty() {
                    inc.pm.body = None;
                    inc.pm.omemo = None;
                    inc.pm.omemo2 = None;
                    return;
                }

                if dec.version == OmemoVersion::Omemo2 {
                    let refs: Vec<&str> = expect_to.iter().map(String::as_str).collect();
                    match sce::unwrap_envelope(&dec.plaintext, &sender, &refs) {
                        Ok(sce_env) => {
                            apply_sce_content_xml(inc, inner.clone(), &sce_env.content_xml)
                        }
                        Err(e) => {
                            if let Some(core) = self.core() {
                                core.e2e
                                    .record_error("omemo-sce", &sender, &e.to_string(), aid);
                            }
                            inc.decrypt_error = format!("Rejected an encrypted message: {e}");
                        }
                    }
                } else {
                    let body_txt = String::from_utf8_lossy(&dec.plaintext).into_owned();
                    apply_legacy_body(inc, inner.clone(), &body_txt);
                }
            }
            Err(OmemoError::NotForThisDevice) => {
                let is_own_device =
                    sender == own_jid && mgr.own_device_id(env.version).ok() == Some(env.sender_device_id);
                if is_key_exchange(&env) || is_own_device {
                    inc.pm.body = None;
                    inc.pm.omemo = None;
                    inc.pm.omemo2 = None;
                } else {
                    inc.decrypt_error = "This message was not encrypted for this device".to_string();
                }
            }
            Err(e) => {
                if let Some(core) = self.core() {
                    core.e2e.record_error(
                        "omemo-decrypt",
                        &format!("{sender}/{}", env.sender_device_id),
                        &e.to_string(),
                        aid,
                    );
                }
                inc.decrypt_error = format!("Could not decrypt this message ({e})");
                let hs = self.history_syncing.read().unwrap().contains(&aid);
                let is_own_device =
                    sender == own_jid && mgr.own_device_id(env.version).ok() == Some(env.sender_device_id);
                if inc.mode == "live" && !hs && session.online() && !is_own_device {
                    let _ = self
                        .maybe_self_heal(session, &mgr, &sender, env.sender_device_id, env.version)
                        .await;
                }
            }
        }
    }

    /// 5-minute rate-limited self-heal cooldown helper.
    pub async fn try_acquire_heal_cooldown(
        &self,
        account_id: i64,
        sender: &str,
        sid: u32,
        now: Instant,
    ) -> bool {
        let key = (account_id, bare_jid(sender), sid);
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
        mgr: &OmemoManager<DbOmemoStore>,
        sender: &str,
        sid: u32,
        version: OmemoVersion,
    ) -> Result<bool> {
        let aid = session.account_id;
        let own_jid = bare_jid(&session.jid());
        if sender == own_jid && mgr.own_device_id(version).ok() == Some(sid) {
            return Ok(false);
        }
        if !self
            .try_acquire_heal_cooldown(aid, sender, sid, Instant::now())
            .await
        {
            return Ok(false);
        }
        let _ = self
            .fetch_and_process_bundle(session, mgr, sender, sid, version)
            .await;
        let env = mgr.replace_session(sender, sid, version)?;
        self.flush_store(aid).await?;
        let xml = build_encrypted(&env)?;
        let enc_el = Element::from_xml(&xml)?;
        let mut msg = session.new_message(&bare_jid(sender), "chat", None);
        msg.add_child(enc_el);
        session.send_stanza(msg)?;
        Ok(true)
    }

    pub async fn diagnostics(
        &self,
        account_id: i64,
        own_jid: &str,
        session: Option<&AccountSession>,
    ) -> Result<OmemoServiceDiagnostics> {
        let mgr = self.ensure_manager(account_id, own_jid).await?;
        let inner = mgr.diagnostics().ok();
        let mut out = OmemoServiceDiagnostics {
            inner: inner.clone(),
            ..Default::default()
        };
        if let Some(sess) = session
            && sess.online()
            && let Some(ref d) = inner
        {
            out.pep_checked = true;
            let own = bare_jid(own_jid);
            let _ = self.refresh(sess, &own, true).await;
            if let Some(id2) = d.omemo2_device_id {
                let devs = self
                    .devices
                    .read()
                    .unwrap()
                    .get(&(account_id, own.clone()))
                    .cloned()
                    .unwrap_or_default();
                out.pep_listed_omemo2 = devs
                    .iter()
                    .any(|x| x.device_id == id2 && x.versions.contains(&OmemoVersion::Omemo2));
                let id2_str = id2.to_string();
                out.pep_bundle2_present = Pep::get_items(
                    sess,
                    Some(&own),
                    NS_OMEMO2_BUNDLES,
                    &[id2_str.as_str()],
                    None,
                )
                .await
                .is_ok_and(|items| !items.is_empty());
            }
            if let Some(id1) = d.legacy_device_id {
                let devs = self
                    .devices
                    .read()
                    .unwrap()
                    .get(&(account_id, own.clone()))
                    .cloned()
                    .unwrap_or_default();
                out.pep_listed_legacy = devs
                    .iter()
                    .any(|x| x.device_id == id1 && x.versions.contains(&OmemoVersion::Legacy));
                out.pep_bundle1_present = Pep::get_items(
                    sess,
                    Some(&own),
                    &format!("{NS_OMEMO_LEGACY_BUNDLES}:{id1}"),
                    &[],
                    Some(1),
                )
                .await
                .is_ok_and(|items| !items.is_empty());
            }
        }
        Ok(out)
    }

    pub async fn forget_contact(&self, account_id: i64, own_jid: &str, jid: &str) -> Result<usize> {
        let mgr = self.ensure_manager(account_id, own_jid).await?;
        let bare = bare_jid(jid);
        let devs = mgr.list_devices(&bare).unwrap_or_default();
        let store = self.stores.lock().await.get(&account_id).cloned();
        let mut cleared = 0usize;
        if let Some(st) = store {
            let dump = st.dump()?;
            let mut next = BTreeMap::new();
            for (k, v) in dump {
                if k.contains(&format!("/{bare}/")) {
                    cleared += 1;
                } else {
                    next.insert(k, v);
                }
            }
            st.replace_all(&next)?;
            st.flush(&self.db, account_id).await?;
        }
        let b2 = bare.clone();
        self.db
            .run(move |db| db.omemo_delete_devices_for_jid(account_id, &b2))
            .await?;
        self.devices.write().unwrap().remove(&(account_id, bare));
        Ok(cleared.max(devs.len()))
    }

    pub async fn forget_legacy(&self, account_id: i64, own_jid: &str) -> Result<usize> {
        let _mgr = self.ensure_manager(account_id, own_jid).await?;
        let store = self.stores.lock().await.get(&account_id).cloned();
        let mut count = 0usize;
        if let Some(st) = store {
            let dump = st.dump()?;
            let mut next = BTreeMap::new();
            for (k, v) in dump {
                if k.starts_with("/omemo/") {
                    count += 1;
                } else {
                    next.insert(k, v);
                }
            }
            st.replace_all(&next)?;
            st.flush(&self.db, account_id).await?;
        }
        Ok(count)
    }

    pub async fn reset_identity(
        &self,
        account_id: i64,
        own_jid: &str,
        session: Option<&AccountSession>,
    ) -> Result<()> {
        if let Some(st) = self.stores.lock().await.get(&account_id).cloned() {
            st.wipe()?;
            st.flush(&self.db, account_id).await?;
        } else {
            self.db.run(move |db| db.omemo_wipe(account_id)).await?;
        }
        self.managers.lock().await.remove(&account_id);
        self.stores.lock().await.remove(&account_id);
        self.devices
            .write()
            .unwrap()
            .retain(|(aid, _), _| *aid != account_id);
        let mgr = self.ensure_manager(account_id, own_jid).await?;
        if let Some(sess) = session
            && sess.online()
        {
            self.publish_own_bundles_and_lists(sess, &mgr, true, None)
                .await?;
        }
        Ok(())
    }

    pub async fn verification_uri(&self, account_id: i64, own_jid: &str) -> Result<String> {
        if crate::qr::is_matrix_user_id(own_jid) {
            return Ok(crate::qr::share_account_uri(
                ward_storage::models::Protocol::Matrix,
                own_jid,
            ));
        }
        let mgr = self.ensure_manager(account_id, own_jid).await?;
        let did = mgr.own_device_id(OmemoVersion::Omemo2)?;
        let fp = mgr.own_fingerprint(OmemoVersion::Omemo2)?;
        Ok(format!(
            "xmpp:{}?omemo2-sid-{did}={fp}",
            bare_jid(own_jid)
        ))
    }

    pub async fn verify_uri(
        &self,
        account_id: i64,
        own_jid: &str,
        raw_uri: &str,
    ) -> Result<(usize, usize)> {
        let mgr = self.ensure_manager(account_id, own_jid).await?;
        let parsed = uri::parse_xmpp(raw_uri)
            .ok_or_else(|| CoreError::Other("invalid xmpp: URI".into()))?;
        let bare = bare_jid(&parsed.jid);
        let devs = mgr.list_devices(&bare)?;
        let mut matched = 0usize;
        let mut total = 0usize;
        let mut verified_ids = Vec::new();
        for (did, fp) in &parsed.omemo {
            total += 1;
            if devs
                .iter()
                .any(|d| d.device_id == *did && d.fingerprint.eq_ignore_ascii_case(fp))
            {
                mgr.set_trust(&bare, *did, TrustLevel::Verified)?;
                verified_ids.push(*did);
                matched += 1;
            }
        }
        for (k, fp) in &parsed.params {
            if let Some(did_str) = k.strip_prefix("omemo2-sid-")
                && let Ok(did) = did_str.parse::<u32>()
            {
                total += 1;
                if devs
                    .iter()
                    .any(|d| d.device_id == did && d.fingerprint.eq_ignore_ascii_case(fp))
                {
                    mgr.set_trust(&bare, did, TrustLevel::Verified)?;
                    verified_ids.push(did);
                    matched += 1;
                }
            }
        }
        self.flush_store(account_id).await?;
        if !verified_ids.is_empty() {
            if let Ok(updated_devs) = mgr.list_devices(&bare) {
                let active: Vec<_> = updated_devs.into_iter().filter(|d| d.active).collect();
                self.devices
                    .write()
                    .unwrap()
                    .insert((account_id, bare.clone()), active);
            }
            let ts = timestamp_ms();
            for did in verified_ids {
                let b = bare.clone();
                let _ = self
                    .db
                    .run(move |db| db.omemo_set_verified(account_id, &b, did as i64, Some(ts)))
                    .await;
            }
        }
        Ok((matched, total))
    }

    pub async fn export_trust(
        &self,
        account_id: i64,
        own_jid: &str,
        passphrase: &str,
    ) -> Result<Vec<u8>> {
        let mgr = self.ensure_manager(account_id, own_jid).await?;
        Ok(mgr.seal_backup(passphrase)?)
    }

    pub async fn import_trust(
        &self,
        account_id: i64,
        own_jid: &str,
        blob: &[u8],
        passphrase: &str,
    ) -> Result<usize> {
        let mgr = self.ensure_manager(account_id, own_jid).await?;
        let count = mgr.unseal_backup(blob, passphrase)?;
        self.flush_store(account_id).await?;
        Ok(count)
    }

    pub async fn export_device(
        &self,
        account_id: i64,
        own_jid: &str,
        passphrase: &str,
    ) -> Result<Vec<u8>> {
        let mgr = self.ensure_manager(account_id, own_jid).await?;
        Ok(mgr.seal_device_backup(passphrase)?)
    }

    pub async fn import_device(
        &self,
        account_id: i64,
        own_jid: &str,
        blob: &[u8],
        passphrase: &str,
    ) -> Result<()> {
        let mgr = self.ensure_manager(account_id, own_jid).await?;
        mgr.unseal_device_backup(blob, passphrase)?;
        self.flush_store(account_id).await?;
        Ok(())
    }
}
