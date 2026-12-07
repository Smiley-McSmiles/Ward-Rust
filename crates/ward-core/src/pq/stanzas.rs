//! XML stanza and PEP payload codec for Ward PQ (`urn:ward:pq:0`).

use std::collections::BTreeMap;

use ward_pq::types::{PublicBundle, PublicOpk, PublicPqopk};
use ward_storage::util::bare_jid;
use ward_xmpp::Element;

use crate::models::{CoreError, Result};

pub const NS_PQ: &str = "urn:ward:pq:0";
pub const NS_PQ_DEVICES: &str = "urn:ward:pq:0:devices";
pub const NS_PQ_BUNDLES: &str = "urn:ward:pq:0:bundles:";
pub const EME_NAME: &str = "Ward PQ";
pub const FALLBACK_BODY: &str =
    "This message is encrypted with Ward PQ (PQXDH+SPQR). Your app does not support it, or this device was not added.";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PqKeyEnvelope {
    pub jid: String,
    pub rid: u32,
    pub kex: String,
    pub envelope_b64: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedPqEncrypted {
    pub sid: u32,
    pub keys: Vec<PqKeyEnvelope>,
    pub payload_b64: Option<String>,
}

impl ParsedPqEncrypted {
    pub fn find_key(&self, own_jid: &str, own_device_id: u32) -> Option<&PqKeyEnvelope> {
        let target = bare_jid(own_jid);
        self.keys
            .iter()
            .find(|k| bare_jid(&k.jid) == target && k.rid == own_device_id)
    }
}

/// Build `<devices xmlns='urn:ward:pq:0'><device id='...' [label='...']/></devices>`.
pub fn build_device_list(devices: &BTreeMap<u32, String>) -> Element {
    let mut root = Element::new("devices", NS_PQ);
    for (&dev_id, label) in devices {
        let mut dev = Element::new("device", NS_PQ).with_attr("id", dev_id.to_string());
        if !label.is_empty() {
            dev.set_attr("label", label);
        }
        root.add_child(dev);
    }
    root
}

/// Parse `<devices xmlns='urn:ward:pq:0'>` into `{device_id -> label}`.
pub fn parse_device_list(el: &Element) -> Result<BTreeMap<u32, String>> {
    if el.name != "devices" {
        return Err(CoreError::Other(format!(
            "expected <devices>, got <{}>",
            el.name
        )));
    }
    let mut out = BTreeMap::new();
    for child in el.children("device", NS_PQ) {
        if let Some(id_str) = child.attr("id")
            && let Ok(id) = id_str.trim().parse::<u32>()
            && id > 0
        {
            out.insert(id, child.attr("label").unwrap_or("").trim().to_string());
        }
    }
    Ok(out)
}

/// Build `<bundle xmlns='urn:ward:pq:0'>` from a `PublicBundle`.
pub fn build_bundle(bundle: &PublicBundle) -> Element {
    let mut root = Element::new("bundle", NS_PQ).with_attr("id", bundle.device_id.to_string());
    root.add_child(Element::new("ik_ed", NS_PQ).with_text(&bundle.ik_ed));
    root.add_child(Element::new("ik_x", NS_PQ).with_text(&bundle.ik_x));
    root.add_child(Element::new("ik_bind_sig", NS_PQ).with_text(&bundle.ik_bind_sig));
    if !bundle.fingerprint.is_empty() {
        root.add_child(Element::new("fingerprint", NS_PQ).with_text(&bundle.fingerprint));
    }
    root.add_child(
        Element::new("spk", NS_PQ)
            .with_attr("id", bundle.spk_id.to_string())
            .with_text(&bundle.spk),
    );
    root.add_child(Element::new("spks", NS_PQ).with_text(&bundle.spks));
    root.add_child(
        Element::new("pqspk", NS_PQ)
            .with_attr("id", bundle.pqspk_id.to_string())
            .with_text(&bundle.pqspk),
    );
    root.add_child(Element::new("pqspks", NS_PQ).with_text(&bundle.pqspks));

    let mut opks = Element::new("opks", NS_PQ);
    for o in &bundle.opks {
        opks.add_child(
            Element::new("opk", NS_PQ)
                .with_attr("id", o.id.to_string())
                .with_text(&o.pk),
        );
    }
    root.add_child(opks);

    let mut pqopks = Element::new("pqopks", NS_PQ);
    for p in &bundle.pqopks {
        let mut item = Element::new("pqopk", NS_PQ).with_attr("id", p.id.to_string());
        item.add_child(Element::new("ek", NS_PQ).with_text(&p.ek));
        item.add_child(Element::new("sig", NS_PQ).with_text(&p.sig));
        pqopks.add_child(item);
    }
    root.add_child(pqopks);

    root
}

fn req_child_text(parent: &Element, tag: &str) -> Result<String> {
    parent
        .child_text(tag, NS_PQ)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| CoreError::Other(format!("missing <{tag}> in PQ stanza")))
}

fn parse_u32_attr(el: &Element, attr: &str) -> Result<u32> {
    el.attr(attr)
        .map(str::trim)
        .and_then(|s| s.parse::<u32>().ok())
        .ok_or_else(|| CoreError::Other(format!("missing/invalid {attr} attribute")))
}

/// Parse `<bundle xmlns='urn:ward:pq:0'>` into a `PublicBundle`.
pub fn parse_bundle(el: &Element, device_id: Option<u32>) -> Result<PublicBundle> {
    if el.name != "bundle" {
        return Err(CoreError::Other(format!(
            "expected <bundle>, got <{}>",
            el.name
        )));
    }
    let dev_id = device_id
        .or_else(|| el.attr("id").and_then(|s| s.trim().parse::<u32>().ok()))
        .ok_or_else(|| CoreError::Other("missing device_id on bundle".into()))?;

    let spk_el = el
        .child("spk", NS_PQ)
        .ok_or_else(|| CoreError::Other("missing <spk>".into()))?;
    let pqspk_el = el
        .child("pqspk", NS_PQ)
        .ok_or_else(|| CoreError::Other("missing <pqspk>".into()))?;

    let mut opks = Vec::new();
    if let Some(opks_el) = el.child("opks", NS_PQ) {
        for c in opks_el.children("opk", NS_PQ) {
            let pk = c.text().trim().to_string();
            if !pk.is_empty() {
                opks.push(PublicOpk {
                    id: parse_u32_attr(c, "id")?,
                    pk,
                });
            }
        }
    }

    let mut pqopks = Vec::new();
    if let Some(pqopks_el) = el.child("pqopks", NS_PQ) {
        for c in pqopks_el.children("pqopk", NS_PQ) {
            pqopks.push(PublicPqopk {
                id: parse_u32_attr(c, "id")?,
                ek: req_child_text(c, "ek")?,
                sig: req_child_text(c, "sig")?,
            });
        }
    }

    Ok(PublicBundle {
        device_id: dev_id,
        ik_ed: req_child_text(el, "ik_ed")?,
        ik_x: req_child_text(el, "ik_x")?,
        ik_bind_sig: req_child_text(el, "ik_bind_sig")?,
        fingerprint: el
            .child_text("fingerprint", NS_PQ)
            .map(|s| s.trim().to_ascii_lowercase())
            .unwrap_or_default(),
        spk_id: parse_u32_attr(spk_el, "id")?,
        spk: spk_el.text().trim().to_string(),
        spks: req_child_text(el, "spks")?,
        pqspk_id: parse_u32_attr(pqspk_el, "id")?,
        pqspk: pqspk_el.text().trim().to_string(),
        pqspks: req_child_text(el, "pqspks")?,
        opks,
        pqopks,
    })
}

/// Build `<encrypted xmlns='urn:ward:pq:0'>` message stanza child.
pub fn build_encrypted(
    sid: u32,
    envelopes: &[PqKeyEnvelope],
    payload_b64: Option<&str>,
) -> Element {
    let mut root = Element::new("encrypted", NS_PQ);
    let mut header = Element::new("header", NS_PQ).with_attr("sid", sid.to_string());
    let mut by_jid: BTreeMap<&str, Vec<&PqKeyEnvelope>> = BTreeMap::new();
    for env in envelopes {
        by_jid.entry(env.jid.as_str()).or_default().push(env);
    }
    for (jid, envs) in by_jid {
        let mut keys = Element::new("keys", NS_PQ).with_attr("jid", jid);
        for env in envs {
            keys.add_child(
                Element::new("key", NS_PQ)
                    .with_attr("rid", env.rid.to_string())
                    .with_attr("kex", &env.kex)
                    .with_text(&env.envelope_b64),
            );
        }
        header.add_child(keys);
    }
    root.add_child(header);
    if let Some(p) = payload_b64
        && !p.trim().is_empty()
    {
        root.add_child(Element::new("payload", NS_PQ).with_text(p.trim()));
    }
    root
}

/// Parse `<encrypted xmlns='urn:ward:pq:0'>`.
pub fn parse_encrypted(el: &Element) -> Result<ParsedPqEncrypted> {
    let header = el
        .child("header", NS_PQ)
        .ok_or_else(|| CoreError::Other("missing <header> in PQ encrypted element".into()))?;
    let sid = parse_u32_attr(header, "sid")?;
    let mut keys = Vec::new();
    for keys_el in header.children("keys", NS_PQ) {
        let jid = bare_jid(keys_el.attr("jid").unwrap_or(""));
        if jid.is_empty() {
            continue;
        }
        for key_el in keys_el.children("key", NS_PQ) {
            let rid = parse_u32_attr(key_el, "rid")?;
            let kex = key_el.attr("kex").unwrap_or("dr").trim().to_string();
            let env_b64 = key_el.text().trim().to_string();
            if !env_b64.is_empty() {
                keys.push(PqKeyEnvelope {
                    jid: jid.clone(),
                    rid,
                    kex,
                    envelope_b64: env_b64,
                });
            }
        }
    }
    let payload_b64 = el
        .child_text("payload", NS_PQ)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    Ok(ParsedPqEncrypted {
        sid,
        keys,
        payload_b64,
    })
}

pub fn is_key_exchange(el: &Element) -> bool {
    el.child_text("payload", NS_PQ)
        .map(|s| s.trim().is_empty())
        .unwrap_or(true)
}
