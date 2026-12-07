//! Personal Eventing Protocol (XEP-0060 / XEP-0163) stanza codecs and async IQ helpers.

use std::time::Duration;

use crate::client::XmppClient;
use crate::forms::{self, FormKind};
use crate::xml::Element;
use crate::{Result, XmppError, NS_DISCO_ITEMS, NS_PUBSUB, NS_PUBSUB_EVENT};

pub const NS_PUBSUB_OWNER: &str = "http://jabber.org/protocol/pubsub#owner";
pub const NS_PUBSUB_PUBLISH_OPTIONS: &str = "http://jabber.org/protocol/pubsub#publish-options";
pub const NS_PUBSUB_NODE_CONFIG: &str = "http://jabber.org/protocol/pubsub#node_config";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PepItem {
    pub id: String,
    pub payload: Option<Element>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PepEvent {
    pub from: String,
    pub node: String,
    pub items: Vec<PepItem>,
    pub retracted: Vec<String>,
}

/// Parse any `<event xmlns='http://jabber.org/protocol/pubsub#event'/>` notifications inside a `<message/>`.
pub fn parse_event(msg: &Element) -> Option<Vec<PepEvent>> {
    let ev = msg.child("event", NS_PUBSUB_EVENT)?;
    let from = msg.attr("from").unwrap_or("").to_string();
    let mut out = Vec::new();
    for items_el in ev.children("items", NS_PUBSUB_EVENT) {
        let node = items_el.attr("node").unwrap_or("").to_string();
        let items = items_el
            .children("item", NS_PUBSUB_EVENT)
            .into_iter()
            .map(|it| PepItem {
                id: it.attr("id").unwrap_or("").to_string(),
                payload: it.all_children().into_iter().next().cloned(),
            })
            .collect();
        let retracted = items_el
            .children("retract", NS_PUBSUB_EVENT)
            .into_iter()
            .filter_map(|r| r.attr("id").map(|s| s.to_string()))
            .collect();
        out.push(PepEvent {
            from: from.clone(),
            node,
            items,
            retracted,
        });
    }
    Some(out)
}

pub fn build_get_items(node: &str, item_ids: &[&str], max_items: Option<u32>) -> Element {
    let mut ps = Element::new("pubsub", NS_PUBSUB);
    let mut items = Element::new("items", NS_PUBSUB).with_attr("node", node);
    if let Some(m) = max_items.filter(|&v| v > 0) {
        items.set_attr("max_items", m.to_string());
    }
    for id in item_ids {
        items.add_child(Element::new("item", NS_PUBSUB).with_attr("id", *id));
    }
    ps.add_child(items);
    ps
}

pub fn parse_get_items(iq_result: &Element) -> Vec<PepItem> {
    iq_result
        .child("pubsub", NS_PUBSUB)
        .and_then(|ps| ps.child("items", NS_PUBSUB))
        .map(|items| {
            items
                .children("item", NS_PUBSUB)
                .into_iter()
                .map(|it| PepItem {
                    id: it.attr("id").unwrap_or("").to_string(),
                    payload: it.all_children().into_iter().next().cloned(),
                })
                .collect()
        })
        .unwrap_or_default()
}

pub fn build_publish(
    node: &str,
    payload: Element,
    item_id: Option<&str>,
    options: Option<&[(&str, Vec<String>)]>,
) -> Element {
    let mut ps = Element::new("pubsub", NS_PUBSUB);
    let mut pub_el = Element::new("publish", NS_PUBSUB).with_attr("node", node);
    let mut item = Element::new("item", NS_PUBSUB);
    if let Some(id) = item_id.filter(|s| !s.is_empty()) {
        item.set_attr("id", id);
    }
    item.add_child(payload);
    pub_el.add_child(item);
    ps.add_child(pub_el);

    if let Some(opts) = options.filter(|o| !o.is_empty()) {
        let mut po = Element::new("publish-options", NS_PUBSUB);
        po.add_child(forms::simple(NS_PUBSUB_PUBLISH_OPTIONS, opts, FormKind::Submit));
        ps.add_child(po);
    }
    ps
}

pub fn build_configure(node: &str, options: &[(&str, Vec<String>)]) -> Element {
    let mut ps = Element::new("pubsub", NS_PUBSUB_OWNER);
    let mut cfg = Element::new("configure", NS_PUBSUB_OWNER).with_attr("node", node);
    cfg.add_child(forms::simple(NS_PUBSUB_NODE_CONFIG, options, FormKind::Submit));
    ps.add_child(cfg);
    ps
}

pub fn build_retract(node: &str, item_id: &str, notify: bool) -> Element {
    let mut ps = Element::new("pubsub", NS_PUBSUB);
    let mut retract = Element::new("retract", NS_PUBSUB)
        .with_attr("node", node)
        .with_attr("notify", if notify { "true" } else { "false" });
    retract.add_child(Element::new("item", NS_PUBSUB).with_attr("id", item_id));
    ps.add_child(retract);
    ps
}

pub fn build_delete_node(node: &str) -> Element {
    let mut ps = Element::new("pubsub", NS_PUBSUB_OWNER);
    ps.add_child(Element::new("delete", NS_PUBSUB_OWNER).with_attr("node", node));
    ps
}

pub fn build_nodes_query() -> Element {
    Element::new("query", NS_DISCO_ITEMS)
}

pub fn parse_nodes(iq_result: &Element) -> Vec<(String, String)> {
    iq_result
        .find_descendants("item", NS_DISCO_ITEMS)
        .into_iter()
        .filter_map(|i| {
            let node = i.attr("node").unwrap_or("").to_string();
            if node.is_empty() {
                None
            } else {
                Some((node, i.attr("name").unwrap_or("").to_string()))
            }
        })
        .collect()
}

pub async fn get_items(
    client: &XmppClient,
    jid: Option<&str>,
    node: &str,
    item_ids: &[&str],
    max_items: Option<u32>,
    timeout: Duration,
) -> Result<Vec<PepItem>> {
    let res = client
        .iq("get", jid, build_get_items(node, item_ids, max_items), timeout)
        .await?;
    Ok(parse_get_items(&res))
}

pub async fn configure(
    client: &XmppClient,
    node: &str,
    options: &[(&str, Vec<String>)],
    timeout: Duration,
) -> Result<()> {
    client
        .iq("set", None, build_configure(node, options), timeout)
        .await?;
    Ok(())
}

pub async fn publish(
    client: &XmppClient,
    node: &str,
    payload: Element,
    item_id: Option<&str>,
    options: Option<&[(&str, Vec<String>)]>,
    timeout: Duration,
) -> Result<()> {
    let ps = build_publish(node, payload.clone(), item_id, options);
    match client.iq("set", None, ps, timeout).await {
        Ok(_) => Ok(()),
        Err(XmppError::Stanza { ref condition, .. })
            if options.is_some()
                && matches!(
                    condition.as_str(),
                    "conflict" | "precondition-not-met" | "not-acceptable"
                ) =>
        {
            configure(client, node, options.unwrap_or(&[]), timeout).await?;
            let retry_ps = build_publish(node, payload, item_id, None);
            client.iq("set", None, retry_ps, timeout).await?;
            Ok(())
        }
        Err(e) => Err(e),
    }
}

pub async fn retract(
    client: &XmppClient,
    node: &str,
    item_id: &str,
    notify: bool,
    timeout: Duration,
) -> Result<()> {
    client
        .iq("set", None, build_retract(node, item_id, notify), timeout)
        .await?;
    Ok(())
}

pub async fn delete_node(client: &XmppClient, node: &str, timeout: Duration) -> Result<()> {
    client
        .iq("set", None, build_delete_node(node), timeout)
        .await?;
    Ok(())
}

pub async fn nodes(
    client: &XmppClient,
    jid: Option<&str>,
    timeout: Duration,
) -> Result<Vec<(String, String)>> {
    let target = match jid {
        Some(j) if !j.is_empty() => Some(j.to_string()),
        _ => Some(client.bound_jid().await.bare()),
    };
    let res = client
        .iq("get", target.as_deref(), build_nodes_query(), timeout)
        .await?;
    Ok(parse_nodes(&res))
}
