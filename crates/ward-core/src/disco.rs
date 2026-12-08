//! Service Discovery (XEP-0030) and Entity Capabilities cache (XEP-0115)
//! (mirrors `ward/core/disco.py`).

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Weak};
use std::time::Duration;

use serde_json::Value;
use tracing::debug;
use ward_storage::{CapsRow, DbHandle};
use ward_xmpp::disco::{self, DiscoInfo, DiscoItem, SoftwareVersion};

use crate::Core;
use crate::session::AccountSession;
use crate::util;
use crate::Result;

pub const NS_UPLOAD: &str = disco::NS_UPLOAD;
pub const NS_MUC: &str = ward_xmpp::NS_MUC;
pub const NS_CHANNEL_SEARCH: &str = "urn:xmpp:channel-search:0:search";
pub const NS_MAM_FEATURE: &str = ward_xmpp::NS_MAM;

#[derive(Debug, Clone, Default)]
pub struct ServiceEntry {
    pub jid: String,
    pub info: DiscoInfo,
}

pub struct DiscoService {
    core: Weak<Core>,
    db: DbHandle,
}

impl DiscoService {
    pub fn new(core: Weak<Core>, db: DbHandle) -> Self {
        Self { core, db }
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }

    pub async fn info(
        &self,
        session: &AccountSession,
        jid: Option<&str>,
        node: &str,
    ) -> Result<DiscoInfo> {
        let client = session.need_client()?;
        let info = disco::fetch_info(&client, jid, node, Duration::from_secs(30)).await?;
        Ok(info)
    }

    pub async fn items(
        &self,
        session: &AccountSession,
        jid: Option<&str>,
        node: &str,
    ) -> Result<Vec<DiscoItem>> {
        let client = session.need_client()?;
        let items = disco::fetch_items(&client, jid, node, Duration::from_secs(30)).await?;
        Ok(items)
    }

    /// Fetch disco info for a contact's resource, consulting the SQLite `caps` cache first.
    pub async fn caps_info(
        &self,
        session: &AccountSession,
        jid: &str,
        caps_node: &str,
    ) -> Option<DiscoInfo> {
        if !caps_node.is_empty() {
            let node_owned = caps_node.to_string();
            if let Ok(Some(cached)) = self.db.run(move |db| db.get_caps(&node_owned)).await {
                let mut info = DiscoInfo {
                    jid: jid.to_string(),
                    node: caps_node.to_string(),
                    ..Default::default()
                };
                if let Some(arr) = cached.identities.as_array() {
                    for item in arr {
                        if let Some(tuple) = item.as_array() {
                            info.identities.push(disco::Identity {
                                category: tuple.first().and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                kind: tuple.get(1).and_then(|v| v.as_str()).unwrap_or("").to_string(),
                                lang: String::new(),
                                name: tuple.get(2).and_then(|v| v.as_str()).unwrap_or("").to_string(),
                            });
                        }
                    }
                }
                info.features = cached.features.into_iter().collect();
                return Some(info);
            }
        }

        let info = self.info(session, Some(jid), caps_node).await.ok()?;
        if !caps_node.is_empty() {
            let ids_json: Vec<Value> = info
                .identities
                .iter()
                .map(|i| Value::Array(vec![i.category.clone().into(), i.kind.clone().into(), i.name.clone().into()]))
                .collect();
            let feats: Vec<String> = info.features.iter().cloned().collect();
            let row = CapsRow {
                node: caps_node.to_string(),
                identities: Value::Array(ids_json),
                features: feats,
                forms: Value::Array(Vec::new()),
                fetched_at: util::timestamp_secs(),
            };
            let _ = self.db.run(move |db| db.upsert_caps(&row)).await;
        }
        Some(info)
    }

    pub async fn on_online(&self, session: &AccountSession, resumed: bool) -> Result<()> {
        if resumed && !session.server_features().is_empty() {
            return Ok(());
        }
        let domain = session.domain();
        let server_info = match self.info(session, Some(&domain), "").await {
            Ok(info) => info,
            Err(e) => {
                debug!("server disco failed for {domain}: {e}");
                DiscoInfo {
                    jid: domain.clone(),
                    ..Default::default()
                }
            }
        };

        let account_features: BTreeSet<String> = match self.info(session, None, "").await {
            Ok(mine) => mine.features,
            Err(_) => BTreeSet::new(),
        };

        let mut services: BTreeMap<String, DiscoInfo> = BTreeMap::new();
        if let Ok(children) = self.items(session, Some(&domain), "").await {
            for item in children {
                if !item.node.is_empty() || item.jid.is_empty() {
                    continue;
                }
                if let Ok(ci) = self.info(session, Some(&item.jid), "").await {
                    services.insert(item.jid, ci);
                }
            }
        }

        session.set_disco_state(server_info.clone(), account_features.clone(), services.clone());

        let has_mam = account_features.contains(NS_MAM_FEATURE);
        let upload = Self::upload_service(session);
        if let Some(core) = self.core() {
            core.accounts.update_runtime(session.account_id, |acc| {
                acc.has_mam = has_mam;
                acc.can_upload = upload.is_some();
                acc.upload_limit = upload.as_ref().map(|u| u.1).unwrap_or(0);
            });
        }
        Ok(())
    }

    pub fn our_info(&self, node: &str) -> DiscoInfo {
        let mut features: BTreeSet<String> = [
            ward_xmpp::NS_DISCO_INFO,
            ward_xmpp::NS_CAPS,
            ward_xmpp::NS_PING,
            disco::NS_VERSION,
            ward_xmpp::stanzas::NS_RECEIPTS,
            ward_xmpp::stanzas::NS_MARKERS,
            ward_xmpp::stanzas::NS_CHATSTATES,
            ward_xmpp::stanzas::NS_CORRECT,
            ward_xmpp::stanzas::NS_RETRACT,
            ward_xmpp::stanzas::NS_REACTIONS,
            ward_xmpp::stanzas::NS_SID,
            ward_xmpp::stanzas::NS_REPLY,
            ward_xmpp::stanzas::NS_CARBONS,
        ]
        .into_iter()
        .map(String::from)
        .collect();
        if let Some(c) = self.core() {
            if c.settings.get_bool("calls.enabled") {
                for f in ward_calls::jingle::FEATURES {
                    features.insert((*f).to_string());
                }
            }
            for n in c.pep.interests() {
                features.insert(format!("{n}+notify"));
            }
        }
        DiscoInfo {
            jid: String::new(),
            node: node.to_string(),
            identities: vec![disco::Identity {
                category: "client".to_string(),
                kind: "pc".to_string(),
                lang: String::new(),
                name: crate::APP_NAME.to_string(),
            }],
            features,
            forms: Vec::new(),
        }
    }

    pub fn caps_ver(&self) -> String {
        ward_xmpp::disco::caps_hash(&self.our_info(""))
    }

    pub fn upload_service(session: &AccountSession) -> Option<(String, u64)> {
        let domain = session.domain();
        let server_info = session.server_info();
        if let Some(info) = server_info
            && info.features.contains(NS_UPLOAD)
        {
            return Some((domain, info.upload_max_size()));
        }
        for (jid, info) in session.services() {
            if info.features.contains(NS_UPLOAD) {
                return Some((jid, info.upload_max_size()));
            }
        }
        None
    }

    pub fn muc_service(session: &AccountSession) -> Option<String> {
        let services = session.services();
        for (jid, info) in &services {
            if info.features.contains(NS_MUC) && info.has_identity("conference", Some("text")) {
                return Some(jid.clone());
            }
        }
        for (jid, info) in services {
            if info.features.contains(NS_MUC) {
                return Some(jid);
            }
        }
        None
    }

    pub fn channel_search_service(session: &AccountSession) -> Option<String> {
        for (jid, info) in session.services() {
            if info.features.contains(NS_CHANNEL_SEARCH) {
                return Some(jid);
            }
        }
        None
    }

    pub fn contact_addresses(session: &AccountSession) -> BTreeMap<String, Vec<String>> {
        session
            .server_info()
            .map(|i| i.contact_addresses())
            .unwrap_or_default()
    }

    pub async fn software(&self, session: &AccountSession, jid: &str) -> Option<SoftwareVersion> {
        let client = session.need_client().ok()?;
        disco::fetch_software_version(&client, jid, Duration::from_secs(20))
            .await
            .ok()
            .flatten()
    }

    pub async fn uptime(&self, session: &AccountSession, jid: &str) -> Option<u64> {
        let client = session.need_client().ok()?;
        disco::fetch_last_activity(&client, jid, Duration::from_secs(20))
            .await
            .ok()
            .flatten()
    }
}
