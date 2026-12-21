//! Service Discovery (XEP-0030), Entity Capabilities hash (XEP-0115),
//! Software Version (XEP-0092), and Last Activity (XEP-0012).

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use sha1::{Digest, Sha1};

use crate::client::XmppClient;
use crate::forms::{self, DataForm, FormKind};
use crate::xml::Element;
use crate::{Result, NS_CAPS, NS_DISCO_INFO, NS_DISCO_ITEMS};

pub const NS_VERSION: &str = "jabber:iq:version";
pub const NS_LAST: &str = "jabber:iq:last";
pub const NS_SERVERINFO: &str = "http://jabber.org/network/serverinfo";
pub const NS_UPLOAD: &str = "urn:xmpp:http:upload:0";

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Identity {
    pub category: String,
    pub kind: String,
    pub lang: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DiscoInfo {
    pub jid: String,
    pub node: String,
    pub identities: Vec<Identity>,
    pub features: BTreeSet<String>,
    pub forms: Vec<DataForm>,
}

impl DiscoInfo {
    pub fn has_identity(&self, category: &str, kind: Option<&str>) -> bool {
        self.identities
            .iter()
            .any(|i| i.category == category && kind.is_none_or(|k| i.kind == k))
    }

    pub fn form(&self, form_type: &str) -> Option<&DataForm> {
        self.forms.iter().find(|f| f.form_type() == form_type)
    }

    pub fn name(&self) -> &str {
        self.identities
            .iter()
            .find(|i| !i.name.is_empty())
            .map(|i| i.name.as_str())
            .unwrap_or("")
    }

    pub fn upload_max_size(&self) -> u64 {
        self.form(NS_UPLOAD)
            .and_then(|f| f.value("max-file-size").parse::<u64>().ok())
            .unwrap_or(0)
    }

    /// XEP-0157 server contact addresses (abuse, admin, support, ...).
    pub fn contact_addresses(&self) -> BTreeMap<String, Vec<String>> {
        let mut out = BTreeMap::new();
        if let Some(f) = self.form(NS_SERVERINFO) {
            for fld in &f.fields {
                if fld.var != "FORM_TYPE" && !fld.values.is_empty() {
                    out.insert(fld.var.clone(), fld.values.clone());
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoItem {
    pub jid: String,
    pub node: String,
    pub name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SoftwareVersion {
    pub name: String,
    pub version: String,
    pub os: String,
}

pub fn build_info_query(node: &str) -> Element {
    let mut q = Element::new("query", NS_DISCO_INFO);
    if !node.is_empty() {
        q.set_attr("node", node);
    }
    q
}

pub fn build_items_query(node: &str) -> Element {
    let mut q = Element::new("query", NS_DISCO_ITEMS);
    if !node.is_empty() {
        q.set_attr("node", node);
    }
    q
}

pub fn build_info_response(info: &DiscoInfo) -> Element {
    let mut q = Element::new("query", NS_DISCO_INFO);
    if !info.node.is_empty() {
        q.set_attr("node", &info.node);
    }
    for id in &info.identities {
        let mut el = Element::new("identity", NS_DISCO_INFO)
            .with_attr("category", &id.category)
            .with_attr("type", &id.kind);
        if !id.lang.is_empty() {
            el.set_attr("xml:lang", &id.lang);
        }
        if !id.name.is_empty() {
            el.set_attr("name", &id.name);
        }
        q.add_child(el);
    }
    for feat in &info.features {
        q.add_child(Element::new("feature", NS_DISCO_INFO).with_attr("var", feat));
    }
    for form in &info.forms {
        q.add_child(forms::to_element(form, FormKind::Result, true));
    }
    q
}

pub fn parse_info(jid: &str, node: &str, query: Option<&Element>) -> DiscoInfo {
    let mut info = DiscoInfo {
        jid: jid.to_string(),
        node: node.to_string(),
        ..Default::default()
    };
    let Some(q) = query else {
        return info;
    };
    for i in q.children("identity", NS_DISCO_INFO) {
        info.identities.push(Identity {
            category: i.attr("category").unwrap_or("").to_string(),
            kind: i.attr("type").unwrap_or("").to_string(),
            lang: i.attr("xml:lang").unwrap_or("").to_string(),
            name: i.attr("name").unwrap_or("").to_string(),
        });
    }
    for f in q.children("feature", NS_DISCO_INFO) {
        if let Some(var) = f.attr("var").filter(|v| !v.is_empty()) {
            info.features.insert(var.to_string());
        }
    }
    for x in q.children("x", forms::NS_DATA_FORMS) {
        info.forms.push(forms::parse(x, None));
    }
    info
}

pub fn parse_items(iq_result: &Element) -> Vec<DiscoItem> {
    iq_result
        .find_descendants("item", NS_DISCO_ITEMS)
        .into_iter()
        .map(|i| DiscoItem {
            jid: i.attr("jid").unwrap_or("").to_string(),
            node: i.attr("node").unwrap_or("").to_string(),
            name: i.attr("name").unwrap_or("").to_string(),
        })
        .collect()
}

/// Compute XEP-0115 §5.1 Entity Capabilities verification hash (`sha-1`, base64).
pub fn caps_hash(info: &DiscoInfo) -> String {
    let mut s = String::new();

    // XEP-0115 §5.1 step 3: sort identities by category, then type, then xml:lang, then name.
    let mut ids: Vec<(&str, &str, &str, &str)> = info
        .identities
        .iter()
        .map(|i| (i.category.as_str(), i.kind.as_str(), i.lang.as_str(), i.name.as_str()))
        .collect();
    ids.sort_unstable();
    ids.dedup();
    for (category, kind, lang, name) in ids {
        s.push_str(category);
        s.push('/');
        s.push_str(kind);
        s.push('/');
        s.push_str(lang);
        s.push('/');
        s.push_str(name);
        s.push('<');
    }

    let mut feats: Vec<&str> = info.features.iter().map(|f| f.as_str()).collect();
    feats.sort_unstable();
    feats.dedup();
    for f in feats {
        s.push_str(f);
        s.push('<');
    }

    let mut ext_forms: Vec<(&str, &DataForm)> = info
        .forms
        .iter()
        .filter(|f| !f.form_type().is_empty())
        .map(|f| (f.form_type(), f))
        .collect();
    ext_forms.sort_by(|a, b| a.0.cmp(b.0));

    for (ft, form) in ext_forms {
        s.push_str(ft);
        s.push('<');
        let mut fields: Vec<(&str, Vec<String>)> = form
            .fields
            .iter()
            .filter(|fld| !fld.var.is_empty() && fld.var != "FORM_TYPE")
            .map(|fld| {
                let mut vals = fld.values.clone();
                vals.sort();
                (fld.var.as_str(), vals)
            })
            .collect();
        fields.sort_by(|a, b| a.0.cmp(b.0));
        for (var, vals) in fields {
            s.push_str(var);
            s.push('<');
            for v in vals {
                s.push_str(&v);
                s.push('<');
            }
        }
    }

    let digest = Sha1::digest(s.as_bytes());
    BASE64.encode(digest)
}

/// Build an XEP-0115 `<c xmlns='http://jabber.org/protocol/caps' .../>` presence extension.
pub fn build_caps_c(node: &str, info: &DiscoInfo) -> Element {
    Element::new("c", NS_CAPS)
        .with_attr("hash", "sha-1")
        .with_attr("node", node)
        .with_attr("ver", caps_hash(info))
}

pub fn parse_software_version(iq_result: &Element) -> Option<SoftwareVersion> {
    let q = iq_result.child("query", NS_VERSION)?;
    Some(SoftwareVersion {
        name: q.child_text("name", NS_VERSION).unwrap_or_default(),
        version: q.child_text("version", NS_VERSION).unwrap_or_default(),
        os: q.child_text("os", NS_VERSION).unwrap_or_default(),
    })
}

pub fn parse_last_activity(iq_result: &Element) -> Option<u64> {
    iq_result
        .child("query", NS_LAST)
        .and_then(|q| q.attr("seconds"))
        .and_then(|s| s.parse::<u64>().ok())
}

pub async fn fetch_info(
    client: &XmppClient,
    jid: Option<&str>,
    node: &str,
    timeout: Duration,
) -> Result<DiscoInfo> {
    let res = client.iq("get", jid, build_info_query(node), timeout).await?;
    let effective_jid = match jid {
        Some(j) if !j.is_empty() => j.to_string(),
        _ => client.bound_jid().await.bare(),
    };
    Ok(parse_info(
        &effective_jid,
        node,
        res.child("query", NS_DISCO_INFO),
    ))
}

pub async fn fetch_items(
    client: &XmppClient,
    jid: Option<&str>,
    node: &str,
    timeout: Duration,
) -> Result<Vec<DiscoItem>> {
    let res = client.iq("get", jid, build_items_query(node), timeout).await?;
    Ok(parse_items(&res))
}

pub async fn fetch_software_version(
    client: &XmppClient,
    jid: &str,
    timeout: Duration,
) -> Result<Option<SoftwareVersion>> {
    let res = client
        .iq("get", Some(jid), Element::new("query", NS_VERSION), timeout)
        .await?;
    Ok(parse_software_version(&res))
}

pub async fn fetch_last_activity(
    client: &XmppClient,
    jid: &str,
    timeout: Duration,
) -> Result<Option<u64>> {
    let res = client
        .iq("get", Some(jid), Element::new("query", NS_LAST), timeout)
        .await?;
    Ok(parse_last_activity(&res))
}
