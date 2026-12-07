//! Personal Eventing Protocol (XEP-0060 / XEP-0163) dispatcher and helpers
//! (mirrors `ward/core/pep.py`).

use std::collections::{BTreeSet, HashMap};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tracing::warn;
use ward_xmpp::Element;
use ward_xmpp::pep::{self, PepItem};

use crate::Result;
use crate::session::AccountSession;
use crate::util;

pub type PepFuture = Pin<Box<dyn Future<Output = ()> + Send>>;
pub type PepHandler = Arc<dyn Fn(Arc<AccountSession>, String, Vec<PepItem>, Vec<String>) -> PepFuture + Send + Sync>;

pub struct Pep {
    handlers: RwLock<HashMap<String, PepHandler>>,
    interests: RwLock<BTreeSet<String>>,
}

impl Default for Pep {
    fn default() -> Self {
        Self::new()
    }
}

impl Pep {
    pub fn new() -> Self {
        Self {
            handlers: RwLock::new(HashMap::new()),
            interests: RwLock::new(BTreeSet::new()),
        }
    }

    /// Register a PEP handler for `node`. When `notify` is true, adds `+notify` interest.
    pub fn register<F, Fut>(&self, node: &str, handler: F, notify: bool)
    where
        F: Fn(Arc<AccountSession>, String, Vec<PepItem>, Vec<String>) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let boxed: PepHandler = Arc::new(move |sess, frm, items, retracted| {
            Box::pin(handler(sess, frm, items, retracted))
        });
        self.handlers
            .write()
            .unwrap()
            .insert(node.to_string(), boxed);
        if notify {
            self.interests.write().unwrap().insert(node.to_string());
        }
    }

    pub fn interests(&self) -> Vec<String> {
        self.interests.read().unwrap().iter().cloned().collect()
    }

    /// Handle an incoming `<message/>` if it carries a `<event xmlns='http://jabber.org/protocol/pubsub#event'/>`.
    /// Returns `true` if the message was a PEP event.
    pub async fn handle(&self, session: &Arc<AccountSession>, msg_el: &Element) -> bool {
        let Some(events) = pep::parse_event(msg_el) else {
            return false;
        };
        let own_jid = session.jid();
        for ev in events {
            let frm = if ev.from.is_empty() {
                own_jid.clone()
            } else {
                util::bare_jid(&ev.from)
            };
            let handler = self.handlers.read().unwrap().get(&ev.node).cloned();
            if let Some(h) = handler {
                h(session.clone(), frm, ev.items, ev.retracted).await;
            }
        }
        true
    }

    pub async fn get_items(
        session: &AccountSession,
        jid: Option<&str>,
        node: &str,
        item_ids: &[&str],
        max_items: Option<u32>,
    ) -> Result<Vec<PepItem>> {
        let client = session.need_client()?;
        let items = pep::get_items(&client, jid, node, item_ids, max_items, Duration::from_secs(30)).await?;
        Ok(items)
    }

    pub async fn publish(
        session: &AccountSession,
        node: &str,
        payload: Element,
        item_id: Option<&str>,
        options: Option<&[(&str, Vec<String>)]>,
    ) -> Result<()> {
        let client = session.need_client()?;
        pep::publish(&client, node, payload, item_id, options, Duration::from_secs(30)).await?;
        Ok(())
    }

    pub async fn configure(
        session: &AccountSession,
        node: &str,
        options: &[(&str, Vec<String>)],
    ) -> Result<()> {
        let client = session.need_client()?;
        pep::configure(&client, node, options, Duration::from_secs(30)).await?;
        Ok(())
    }

    pub async fn retract(
        session: &AccountSession,
        node: &str,
        item_id: &str,
        notify: bool,
    ) -> Result<()> {
        let client = session.need_client()?;
        pep::retract(&client, node, item_id, notify, Duration::from_secs(30)).await?;
        Ok(())
    }

    pub async fn delete_node(session: &AccountSession, node: &str) -> Result<()> {
        let client = session.need_client()?;
        pep::delete_node(&client, node, Duration::from_secs(30)).await?;
        Ok(())
    }

    pub async fn nodes(
        session: &AccountSession,
        jid: Option<&str>,
    ) -> Result<Vec<(String, String)>> {
        let client = session.need_client()?;
        let list = pep::nodes(&client, jid, Duration::from_secs(30)).await?;
        Ok(list)
    }
}

pub fn open_publish_options(max_items: &str) -> Vec<(&'static str, Vec<String>)> {
    vec![
        ("pubsub#access_model", vec!["open".to_string()]),
        ("pubsub#persist_items", vec!["true".to_string()]),
        ("pubsub#max_items", vec![max_items.to_string()]),
    ]
}

pub fn whitelist_publish_options() -> Vec<(&'static str, Vec<String>)> {
    vec![
        ("pubsub#persist_items", vec!["true".to_string()]),
        ("pubsub#max_items", vec!["max".to_string()]),
        ("pubsub#send_last_published_item", vec!["never".to_string()]),
        ("pubsub#access_model", vec!["whitelist".to_string()]),
    ]
}

#[allow(dead_code)]
fn _log_unused() {
    warn!("");
}
