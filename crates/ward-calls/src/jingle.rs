//! Full XEP-0166/0167/0176/0320/0353 Jingle XML <-> SDP codec and Jingle Message Initiation.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use quick_xml::escape::unescape;
use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event as XmlEvent};
use quick_xml::name::ResolveResult;
use quick_xml::{NsReader, Writer, XmlVersion};
use uuid::Uuid;
use ward_xmpp::{Element, Node};

use crate::{
    CallError, NS_JINGLE as LIB_NS_JINGLE, NS_JINGLE_DTLS, NS_JINGLE_ICE_UDP, NS_JINGLE_RTP,
    NS_JMI as LIB_NS_JMI, Result,
};

pub const NS_JINGLE: &str = LIB_NS_JINGLE;
pub const NS_RTP: &str = NS_JINGLE_RTP;
pub const NS_RTP_AUDIO: &str = "urn:xmpp:jingle:apps:rtp:audio";
pub const NS_RTP_VIDEO: &str = "urn:xmpp:jingle:apps:rtp:video";
pub const NS_RTCP_FB: &str = "urn:xmpp:jingle:apps:rtp:rtcp-fb:0";
pub const NS_HDREXT: &str = "urn:xmpp:jingle:apps:rtp:rtp-hdrext:0";
pub const NS_SSMA: &str = "urn:xmpp:jingle:apps:rtp:ssma:0";
pub const NS_GROUPING: &str = "urn:xmpp:jingle:apps:grouping:0";
pub const NS_ICE_UDP: &str = NS_JINGLE_ICE_UDP;
pub const NS_DTLS: &str = NS_JINGLE_DTLS;
pub const NS_JMI: &str = LIB_NS_JMI;
pub const NS_ERRORS: &str = "urn:xmpp:jingle:errors:1";
pub const NS_SDP_OA: &str = "urn:ietf:rfc:3264";

pub const FEATURES: &[&str] = &[
    NS_JINGLE,
    NS_RTP,
    NS_RTP_AUDIO,
    NS_RTP_VIDEO,
    NS_ICE_UDP,
    NS_DTLS,
    NS_JMI,
    NS_SDP_OA,
];

pub const PROTOCOL: &str = "UDP/TLS/RTP/SAVPF";

const DIRECTIONS: &[&str] = &["sendrecv", "sendonly", "recvonly", "inactive"];

/// XEP-0166 Jingle action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JingleAction {
    SessionInitiate,
    SessionAccept,
    SessionTerminate,
    TransportInfo,
    ContentModify,
    SessionInfo,
    Other(String),
}

impl JingleAction {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "session-initiate" => Self::SessionInitiate,
            "session-accept" => Self::SessionAccept,
            "session-terminate" => Self::SessionTerminate,
            "transport-info" => Self::TransportInfo,
            "content-modify" => Self::ContentModify,
            "session-info" => Self::SessionInfo,
            other => Self::Other(other.to_string()),
        }
    }

    pub fn as_str(&self) -> &str {
        match self {
            Self::SessionInitiate => "session-initiate",
            Self::SessionAccept => "session-accept",
            Self::SessionTerminate => "session-terminate",
            Self::TransportInfo => "transport-info",
            Self::ContentModify => "content-modify",
            Self::SessionInfo => "session-info",
            Self::Other(s) => s.as_str(),
        }
    }
}

/// XEP-0353 Jingle Message Initiation element kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JmiKind {
    Propose,
    Ringing,
    Proceed,
    Accept,
    Reject,
    Retract,
    Finish,
}

impl JmiKind {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "propose" => Some(Self::Propose),
            "ringing" => Some(Self::Ringing),
            "proceed" => Some(Self::Proceed),
            "accept" => Some(Self::Accept),
            "reject" => Some(Self::Reject),
            "retract" => Some(Self::Retract),
            "finish" => Some(Self::Finish),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Propose => "propose",
            Self::Ringing => "ringing",
            Self::Proceed => "proceed",
            Self::Accept => "accept",
            Self::Reject => "reject",
            Self::Retract => "retract",
            Self::Finish => "finish",
        }
    }
}

/// An ICE candidate represented identically to SDP (`candidate:...`) and Jingle (`<candidate/>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IceCandidate {
    pub foundation: String,
    pub component: u16,
    pub protocol: String,
    pub priority: u32,
    pub ip: String,
    pub port: u16,
    pub cand_type: String,
    pub rel_addr: String,
    pub rel_port: u16,
    pub generation: u32,
    pub id: String,
}

impl IceCandidate {
    /// Parse an SDP `a=candidate:...` or `candidate:...` line.
    pub fn from_sdp(line: &str) -> Option<Self> {
        let trimmed = line.trim().strip_prefix("a=").unwrap_or(line.trim());
        let rest = trimmed.strip_prefix("candidate:")?;
        let parts: Vec<&str> = rest.split_whitespace().collect();
        if parts.len() < 8 || parts[6] != "typ" {
            return None;
        }
        let foundation = parts[0].to_string();
        let component = parts[1].parse::<u16>().ok()?;
        let protocol = parts[2].to_ascii_lowercase();
        let priority = parts[3].parse::<u32>().ok()?;
        let ip = parts[4].to_string();
        let port = parts[5].parse::<u16>().ok()?;
        let cand_type = parts[7].to_string();

        let mut rel_addr = String::new();
        let mut rel_port = 0u16;
        let mut generation = 0u32;
        let mut idx = 8;
        while idx + 1 < parts.len() {
            match parts[idx] {
                "raddr" => rel_addr = parts[idx + 1].to_string(),
                "rport" => rel_port = parts[idx + 1].parse().unwrap_or(0),
                "generation" => generation = parts[idx + 1].parse().unwrap_or(0),
                _ => {}
            }
            idx += 2;
        }

        Some(Self {
            foundation,
            component,
            protocol,
            priority,
            ip,
            port,
            cand_type,
            rel_addr,
            rel_port,
            generation,
            id: random_id(10),
        })
    }

    /// Format as `candidate:...` (without `a=` prefix).
    pub fn to_sdp(&self) -> String {
        let mut s = format!(
            "candidate:{} {} {} {} {} {} typ {}",
            self.foundation,
            self.component,
            self.protocol.to_ascii_uppercase(),
            self.priority,
            self.ip,
            self.port,
            self.cand_type
        );
        if !self.rel_addr.is_empty() {
            s.push_str(&format!(" raddr {} rport {}", self.rel_addr, self.rel_port));
        } else if matches!(self.cand_type.as_str(), "srflx" | "relay" | "prflx") {
            let fallback_ip = if self.ip.contains(':') { "::" } else { "0.0.0.0" };
            s.push_str(&format!(" raddr {fallback_ip} rport 0"));
        }
        s.push_str(&format!(" generation {}", self.generation));
        s
    }

    /// Parse a `<candidate xmlns='urn:xmpp:jingle:transports:ice-udp:1'/>` element.
    pub fn from_xml(el: &Element) -> Option<Self> {
        let component = el.attr("component").unwrap_or("1").parse::<u16>().ok()?;
        let priority = el.attr("priority").unwrap_or("0").parse::<u32>().ok()?;
        let port = el.attr("port").unwrap_or("0").parse::<u16>().ok()?;
        let rel_port = el
            .attr("rel-port")
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(0);
        let generation = el
            .attr("generation")
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<u32>().ok())
            .unwrap_or(0);
        let ip = el.attr("ip").unwrap_or("").to_string();
        if ip.is_empty() || port == 0 {
            return None;
        }
        Some(Self {
            foundation: el.attr("foundation").unwrap_or("").to_string(),
            component,
            protocol: el.attr("protocol").unwrap_or("udp").to_ascii_lowercase(),
            priority,
            ip,
            port,
            cand_type: el.attr("type").unwrap_or("host").to_string(),
            rel_addr: el.attr("rel-addr").unwrap_or("").to_string(),
            rel_port,
            generation,
            id: el
                .attr("id")
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| random_id(10)),
        })
    }

    /// Serialize into a `<candidate xmlns='urn:xmpp:jingle:transports:ice-udp:1'/>` element.
    pub fn to_xml(&self) -> Element {
        let mut el = Element::new("candidate", NS_ICE_UDP);
        el.set_attr("component", self.component.to_string());
        el.set_attr("foundation", self.foundation.clone());
        el.set_attr("generation", self.generation.to_string());
        el.set_attr(
            "id",
            if self.id.is_empty() {
                random_id(10)
            } else {
                self.id.clone()
            },
        );
        el.set_attr("ip", self.ip.clone());
        el.set_attr("network", "0");
        el.set_attr("port", self.port.to_string());
        el.set_attr("priority", self.priority.to_string());
        el.set_attr("protocol", self.protocol.clone());
        el.set_attr("type", self.cand_type.clone());
        if !self.rel_addr.is_empty() {
            el.set_attr("rel-addr", self.rel_addr.clone());
            el.set_attr("rel-port", self.rel_port.to_string());
        }
        el
    }
}

/// Parsed SDP media section.
#[derive(Debug, Clone, Default)]
pub struct SdpMedia {
    pub kind: String,
    pub formats: Vec<String>,
    pub attrs: Vec<(String, String)>,
}

impl SdpMedia {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }

    pub fn all(&self, name: &str) -> Vec<&str> {
        self.attrs
            .iter()
            .filter(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }

    pub fn mid(&self) -> &str {
        self.get("mid")
            .filter(|s| !s.is_empty())
            .unwrap_or(self.kind.as_str())
    }
}

/// Parsed SDP session model.
#[derive(Debug, Clone, Default)]
pub struct Sdp {
    pub attrs: Vec<(String, String)>,
    pub media: Vec<SdpMedia>,
}

impl Sdp {
    pub fn get(&self, name: &str) -> Option<&str> {
        self.attrs
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| v.as_str())
    }
}

/// Parse an SDP string into session + m-section attributes.
pub fn parse_sdp(text: &str) -> Sdp {
    let mut sdp = Sdp::default();
    let mut cur: Option<SdpMedia> = None;
    for raw in text.replace("\r\n", "\n").split('\n') {
        let line = raw.trim();
        let bytes = line.as_bytes();
        if bytes.len() < 2 || bytes[1] != b'=' {
            continue;
        }
        let kind = bytes[0] as char;
        let value = &line[2..];
        if kind == 'm' {
            if let Some(prev) = cur.take() {
                sdp.media.push(prev);
            }
            let parts: Vec<&str> = value.split_whitespace().collect();
            if !parts.is_empty() {
                let m_kind = parts[0].to_string();
                let formats = if parts.len() > 3 {
                    parts[3..].iter().map(|s| (*s).to_string()).collect()
                } else {
                    Vec::new()
                };
                cur = Some(SdpMedia {
                    kind: m_kind,
                    formats,
                    attrs: Vec::new(),
                });
            }
        } else if kind == 'a' {
            let (name, val) = match value.split_once(':') {
                Some((n, v)) => (n.to_string(), v.to_string()),
                None => (value.to_string(), String::new()),
            };
            if let Some(m) = cur.as_mut() {
                m.attrs.push((name, val));
            } else {
                sdp.attrs.push((name, val));
            }
        }
    }
    if let Some(last) = cur.take() {
        sdp.media.push(last);
    }
    sdp
}

/// Map an SDP direction (from its author's perspective) to Jingle `senders`.
pub fn senders_of(direction: &str, author_is_initiator: bool) -> &'static str {
    let (me, other) = if author_is_initiator {
        ("initiator", "responder")
    } else {
        ("responder", "initiator")
    };
    match direction {
        "sendrecv" => "both",
        "sendonly" => me,
        "recvonly" => other,
        "inactive" => "none",
        _ => "both",
    }
}

/// Map Jingle `senders` to SDP direction from the author's perspective.
pub fn direction_of(senders: &str, author_is_initiator: bool) -> &'static str {
    let me = if author_is_initiator {
        "initiator"
    } else {
        "responder"
    };
    match senders {
        "" | "both" => "sendrecv",
        "none" => "inactive",
        s if s == me => "sendonly",
        _ => "recvonly",
    }
}

/// Convert SDP text into a list of Jingle `<content>` elements and optional `<group>` element.
pub fn sdp_to_jingle_contents(
    text: &str,
    author_is_initiator: bool,
    with_candidates: bool,
) -> Result<Vec<Element>> {
    let sdp = parse_sdp(text);
    let mut out = Vec::new();
    let session_ufrag = sdp.get("ice-ufrag").unwrap_or("");
    let session_pwd = sdp.get("ice-pwd").unwrap_or("");
    let session_fp = sdp.get("fingerprint");
    let session_setup = sdp.get("setup");

    for m in &sdp.media {
        if m.kind != "audio" && m.kind != "video" {
            continue;
        }
        let direction = m
            .attrs
            .iter()
            .find_map(|(n, _)| DIRECTIONS.contains(&n.as_str()).then_some(n.as_str()))
            .unwrap_or("sendrecv");

        let mut content = Element::new("content", NS_JINGLE);
        content.set_attr("creator", "initiator");
        content.set_attr("name", m.mid());
        content.set_attr("senders", senders_of(direction, author_is_initiator));

        let mut desc = Element::new("description", NS_RTP);
        desc.set_attr("media", m.kind.clone());

        let mut fmtp_map: HashMap<&str, &str> = HashMap::new();
        for v in m.all("fmtp") {
            if let Some((pt, params)) = v.split_once(' ') {
                fmtp_map.insert(pt, params);
            }
        }
        let mut fb_map: HashMap<&str, Vec<&str>> = HashMap::new();
        for v in m.all("rtcp-fb") {
            if let Some((pt, rest)) = v.split_once(' ') {
                fb_map.entry(pt).or_default().push(rest);
            }
        }
        let mut rtpmap: HashMap<&str, &str> = HashMap::new();
        for v in m.all("rtpmap") {
            if let Some((pt, rest)) = v.split_once(' ') {
                rtpmap.insert(pt, rest);
            }
        }

        for pt in &m.formats {
            let Some(&enc_str) = rtpmap.get(pt.as_str()) else {
                continue;
            };
            let enc: Vec<&str> = enc_str.split('/').collect();
            if enc.is_empty() {
                continue;
            }
            let mut pel = Element::new("payload-type", NS_RTP);
            pel.set_attr("id", pt.clone());
            if enc[0].eq_ignore_ascii_case("opus") {
                pel.set_attr("name", "opus");
                pel.set_attr("clockrate", "48000");
                pel.set_attr("channels", "2");
            } else {
                pel.set_attr("name", enc[0]);
                if enc.len() > 1 && !enc[1].is_empty() {
                    pel.set_attr("clockrate", enc[1]);
                }
                if enc.len() > 2 && !enc[2].is_empty() {
                    pel.set_attr("channels", enc[2]);
                }
            }

            if let Some(&params) = fmtp_map.get(pt.as_str()) {
                for p in params.split(';') {
                    let p_trim = p.trim();
                    if p_trim.is_empty() {
                        continue;
                    }
                    let mut prm = Element::new("parameter", NS_RTP);
                    if let Some((k, v)) = p_trim.split_once('=') {
                        prm.set_attr("name", k.trim());
                        prm.set_attr("value", v.trim());
                    } else {
                        prm.set_attr("name", "");
                        prm.set_attr("value", p_trim);
                    }
                    pel.children.push(Node::Element(prm));
                }
            }

            if let Some(fbs) = fb_map.get(pt.as_str()) {
                for fb in fbs {
                    if let Some(fb_el) = build_feedback_element(fb) {
                        pel.children.push(Node::Element(fb_el));
                    }
                }
            }
            desc.children.push(Node::Element(pel));
        }

        if let Some(wild_fbs) = fb_map.get("*") {
            for fb in wild_fbs {
                if let Some(fb_el) = build_feedback_element(fb) {
                    desc.children.push(Node::Element(fb_el));
                }
            }
        }

        for v in m.all("extmap") {
            let Some((raw_id, raw_uri)) = v.split_once(' ') else {
                continue;
            };
            let ident = raw_id.split('/').next().unwrap_or("");
            let uri = raw_uri.split_whitespace().next().unwrap_or("");
            if !ident.is_empty() && !uri.is_empty() {
                let mut ext = Element::new("rtp-hdrext", NS_HDREXT);
                ext.set_attr("id", ident);
                ext.set_attr("uri", uri);
                desc.children.push(Node::Element(ext));
            }
        }

        if m.get("extmap-allow-mixed").is_some() {
            desc.children
                .push(Node::Element(Element::new("extmap-allow-mixed", NS_HDREXT)));
        }

        for v in m.all("ssrc-group") {
            let parts: Vec<&str> = v.split_whitespace().collect();
            if parts.len() > 1 {
                let mut grp = Element::new("ssrc-group", NS_SSMA);
                grp.set_attr("semantics", parts[0]);
                for ssrc in &parts[1..] {
                    let mut src = Element::new("source", NS_SSMA);
                    src.set_attr("ssrc", *ssrc);
                    grp.children.push(Node::Element(src));
                }
                desc.children.push(Node::Element(grp));
            }
        }

        let mut source_order: Vec<String> = Vec::new();
        let mut sources: HashMap<String, Element> = HashMap::new();
        for v in m.all("ssrc") {
            let Some((ssrc, rest)) = v.split_once(' ') else {
                continue;
            };
            let (name, value) = match rest.split_once(':') {
                Some((n, val)) => (n, val),
                None => (rest, ""),
            };
            if ssrc.is_empty() || name.is_empty() {
                continue;
            }
            let src = sources.entry(ssrc.to_string()).or_insert_with(|| {
                source_order.push(ssrc.to_string());
                let mut el = Element::new("source", NS_SSMA);
                el.set_attr("ssrc", ssrc);
                el
            });
            if !value.is_empty() {
                let mut prm = Element::new("parameter", NS_SSMA);
                prm.set_attr("name", name);
                prm.set_attr("value", value);
                src.children.push(Node::Element(prm));
            }
        }
        for ssrc in source_order {
            if let Some(el) = sources.remove(&ssrc) {
                desc.children.push(Node::Element(el));
            }
        }

        if m.get("rtcp-mux").is_some() {
            desc.children
                .push(Node::Element(Element::new("rtcp-mux", NS_RTP)));
        }

        content.children.push(Node::Element(desc));

        let mut tr = Element::new("transport", NS_ICE_UDP);
        tr.set_attr(
            "ufrag",
            m.get("ice-ufrag")
                .filter(|s| !s.is_empty())
                .unwrap_or(session_ufrag),
        );
        tr.set_attr(
            "pwd",
            m.get("ice-pwd")
                .filter(|s| !s.is_empty())
                .unwrap_or(session_pwd),
        );

        if let Some(fp) = m.get("fingerprint").or(session_fp)
            && let Some((hash, val)) = fp.split_once(' ') {
                let mut fp_el = Element::new("fingerprint", NS_DTLS);
                fp_el.set_attr("hash", hash);
                fp_el.set_attr(
                    "setup",
                    m.get("setup").or(session_setup).unwrap_or("actpass"),
                );
                fp_el.children.push(Node::Text(val.trim().to_string()));
                tr.children.push(Node::Element(fp_el));
            }

        if with_candidates {
            for v in m.all("candidate") {
                if let Some(c) = IceCandidate::from_sdp(&format!("candidate:{v}"))
                    && c.protocol == "udp" {
                        tr.children.push(Node::Element(c.to_xml()));
                    }
            }
        }

        content.children.push(Node::Element(tr));
        out.push(content);
    }

    if out.is_empty() {
        return Err(CallError::Jingle("SDP contains no audio/video media lines".into()));
    }

    if let Some(group) = sdp.get("group") {
        let parts: Vec<&str> = group.split_whitespace().collect();
        if !parts.is_empty() {
            let mut g = Element::new("group", NS_GROUPING);
            g.set_attr("semantics", parts[0]);
            for name in &parts[1..] {
                let mut c = Element::new("content", NS_GROUPING);
                c.set_attr("name", *name);
                g.children.push(Node::Element(c));
            }
            out.push(g);
        }
    }

    Ok(out)
}

/// Convert SDP into a complete `<jingle xmlns='urn:xmpp:jingle:1' action='...' sid='...'>` element.
pub fn sdp_to_jingle(
    sdp_text: &str,
    action: &str,
    sid: &str,
    author_is_initiator: bool,
    with_candidates: bool,
) -> Result<Element> {
    let contents = sdp_to_jingle_contents(sdp_text, author_is_initiator, with_candidates)?;
    let mut j = jingle_element(action, sid, None, None);
    for c in contents {
        j.children.push(Node::Element(c));
    }
    Ok(j)
}

fn build_feedback_element(fb: &str) -> Option<Element> {
    let parts: Vec<&str> = fb.split_whitespace().collect();
    if parts.is_empty() {
        return None;
    }
    if parts[0] == "trr-int" {
        let mut el = Element::new("rtcp-fb-trr-int", NS_RTCP_FB);
        el.set_attr("value", parts.get(1).copied().unwrap_or("0"));
        return Some(el);
    }
    let mut el = Element::new("rtcp-fb", NS_RTCP_FB);
    el.set_attr("type", parts[0]);
    if parts.len() > 1 {
        el.set_attr("subtype", parts[1]);
    }
    Some(el)
}

/// Convert a Jingle `<jingle>` element into an SDP string, inferring role from `action`.
pub fn jingle_to_sdp(jingle: &Element) -> Result<String> {
    let author_is_initiator = jingle.attr("action") != Some("session-accept");
    jingle_to_sdp_for_role(jingle, author_is_initiator)
}

/// Convert a Jingle `<jingle>` element into an SDP string with explicit initiator/responder role.
pub fn jingle_to_sdp_for_role(jingle: &Element, author_is_initiator: bool) -> Result<String> {
    let sess_id = random_sess_id();
    let mut lines = vec![
        "v=0".to_string(),
        format!("o=- {sess_id} 2 IN IP4 0.0.0.0"),
        "s=-".to_string(),
        "t=0 0".to_string(),
    ];

    let group = jingle.child("group", NS_GROUPING);
    if let Some(g) = group {
        let names: Vec<String> = children_named(g, "content", NS_GROUPING)
            .into_iter()
            .filter_map(|c| c.attr("name").map(ToOwned::to_owned))
            .collect();
        let semantics = g.attr("semantics").unwrap_or("BUNDLE");
        if !names.is_empty() {
            lines.push(format!("a=group:{semantics} {}", names.join(" ")));
        }
    }
    lines.push("a=msid-semantic: WMS *".to_string());

    let mut media_count = 0usize;
    for content in children_named(jingle, "content", NS_JINGLE) {
        let Some(desc) = content.child("description", NS_RTP) else {
            continue;
        };
        let Some(tr) = content.child("transport", NS_ICE_UDP) else {
            continue;
        };
        media_count += 1;

        let pts = children_named(desc, "payload-type", NS_RTP);
        let pt_ids: Vec<&str> = pts.iter().filter_map(|p| p.attr("id")).collect();
        let media_kind = desc.attr("media").unwrap_or("audio");
        lines.push(format!("m={media_kind} 9 {PROTOCOL} {}", pt_ids.join(" ")));
        lines.push("c=IN IP4 0.0.0.0".to_string());
        lines.push("a=rtcp:9 IN IP4 0.0.0.0".to_string());
        lines.push(format!("a=ice-ufrag:{}", tr.attr("ufrag").unwrap_or("")));
        lines.push(format!("a=ice-pwd:{}", tr.attr("pwd").unwrap_or("")));
        lines.push("a=ice-options:trickle".to_string());

        if let Some(fp) = tr.child("fingerprint", NS_DTLS) {
            let hash = fp.attr("hash").unwrap_or("sha-256");
            let val = fp.text();
            let setup = fp.attr("setup").unwrap_or("actpass");
            lines.push(format!("a=fingerprint:{hash} {}", val.trim()));
            lines.push(format!("a=setup:{setup}"));
        }

        lines.push(format!("a=mid:{}", content.attr("name").unwrap_or("")));
        lines.push(format!(
            "a={}",
            direction_of(content.attr("senders").unwrap_or("both"), author_is_initiator)
        ));

        if desc.child("rtcp-mux", NS_RTP).is_some() || group.is_some() {
            lines.push("a=rtcp-mux".to_string());
        }

        for ext in children_named(desc, "rtp-hdrext", NS_HDREXT) {
            lines.push(format!(
                "a=extmap:{} {}",
                ext.attr("id").unwrap_or(""),
                ext.attr("uri").unwrap_or("")
            ));
        }
        if desc.child("extmap-allow-mixed", NS_HDREXT).is_some() {
            lines.push("a=extmap-allow-mixed".to_string());
        }

        for p in pts {
            let pid = p.attr("id").unwrap_or("");
            let pname = p.attr("name").unwrap_or("");
            let enc = if pname.eq_ignore_ascii_case("opus") {
                "opus/48000/2".to_string()
            } else {
                let rate = p.attr("clockrate").unwrap_or("90000");
                match p.attr("channels") {
                    Some(ch) if !ch.is_empty() && ch != "1" => format!("{pname}/{rate}/{ch}"),
                    _ => format!("{pname}/{rate}"),
                }
            };
            lines.push(format!("a=rtpmap:{pid} {enc}"));

            let params: Vec<String> = children_named(p, "parameter", NS_RTP)
                .into_iter()
                .filter_map(|prm| {
                    let n = prm.attr("name").unwrap_or("");
                    let v = prm.attr("value").unwrap_or("");
                    if !n.is_empty() && !v.is_empty() {
                        Some(format!("{n}={v}"))
                    } else if !n.is_empty() {
                        Some(n.to_string())
                    } else if !v.is_empty() {
                        Some(v.to_string())
                    } else {
                        None
                    }
                })
                .collect();
            if !params.is_empty() {
                lines.push(format!("a=fmtp:{pid} {}", params.join(";")));
            }
            append_feedback_lines(&mut lines, p, pid);
        }

        append_feedback_lines(&mut lines, desc, "*");

        for g in children_named(desc, "ssrc-group", NS_SSMA) {
            let ssrcs: Vec<&str> = children_named(g, "source", NS_SSMA)
                .into_iter()
                .filter_map(|s| s.attr("ssrc"))
                .collect();
            lines.push(format!(
                "a=ssrc-group:{} {}",
                g.attr("semantics").unwrap_or(""),
                ssrcs.join(" ")
            ));
        }

        for s in children_named(desc, "source", NS_SSMA) {
            let ssrc = s.attr("ssrc").unwrap_or("");
            for prm in children_named(s, "parameter", NS_SSMA) {
                lines.push(format!(
                    "a=ssrc:{ssrc} {}:{}",
                    prm.attr("name").unwrap_or(""),
                    prm.attr("value").unwrap_or("")
                ));
            }
        }

        for c in children_named(tr, "candidate", NS_ICE_UDP) {
            if let Some(cand) = IceCandidate::from_xml(c) {
                lines.push(format!("a={}", cand.to_sdp()));
            }
        }
    }

    if media_count == 0 {
        return Err(CallError::Jingle("Jingle stanza has no media contents".into()));
    }

    Ok(format!("{}\r\n", lines.join("\r\n")))
}

fn append_feedback_lines(lines: &mut Vec<String>, el: &Element, pt: &str) {
    for fb in children_named(el, "rtcp-fb", NS_RTCP_FB) {
        let typ = fb.attr("type").unwrap_or("");
        match fb.attr("subtype").filter(|s| !s.is_empty()) {
            Some(sub) => lines.push(format!("a=rtcp-fb:{pt} {typ} {sub}")),
            None => lines.push(format!("a=rtcp-fb:{pt} {typ}")),
        }
    }
    for trr in children_named(el, "rtcp-fb-trr-int", NS_RTCP_FB) {
        lines.push(format!(
            "a=rtcp-fb:{pt} trr-int {}",
            trr.attr("value").unwrap_or("0")
        ));
    }
}

/// Build a `<jingle xmlns='urn:xmpp:jingle:1'>` stanza element.
pub fn jingle_element(
    action: &str,
    sid: &str,
    initiator: Option<&str>,
    responder: Option<&str>,
) -> Element {
    let mut el = Element::new("jingle", NS_JINGLE);
    el.set_attr("action", action);
    el.set_attr("sid", sid);
    if let Some(init) = initiator.filter(|s| !s.is_empty()) {
        el.set_attr("initiator", init);
    }
    if let Some(resp) = responder.filter(|s| !s.is_empty()) {
        el.set_attr("responder", resp);
    }
    el
}

/// Build a complete `session-initiate` Jingle element from SDP.
pub fn session_initiate(
    sid: &str,
    initiator: &str,
    sdp: &str,
    with_candidates: bool,
) -> Result<Element> {
    let mut j = sdp_to_jingle(sdp, "session-initiate", sid, true, with_candidates)?;
    if !initiator.is_empty() {
        j.set_attr("initiator", initiator);
    }
    Ok(j)
}

/// Build a complete `session-accept` Jingle element from SDP.
pub fn session_accept(
    sid: &str,
    responder: &str,
    sdp: &str,
    with_candidates: bool,
) -> Result<Element> {
    let mut j = sdp_to_jingle(sdp, "session-accept", sid, false, with_candidates)?;
    if !responder.is_empty() {
        j.set_attr("responder", responder);
    }
    Ok(j)
}

/// Build a `session-terminate` Jingle element with `<reason>`.
pub fn session_terminate(sid: &str, condition: &str, text: Option<&str>) -> Element {
    let mut j = jingle_element("session-terminate", sid, None, None);
    j.children
        .push(Node::Element(reason_element(condition, text)));
    j
}

/// Build a `transport-info` Jingle element carrying one trickled ICE candidate.
pub fn transport_info(
    sid: &str,
    content_name: &str,
    ufrag: &str,
    pwd: &str,
    candidate: &IceCandidate,
) -> Element {
    let mut j = jingle_element("transport-info", sid, None, None);
    let mut content = Element::new("content", NS_JINGLE);
    content.set_attr("creator", "initiator");
    content.set_attr("name", content_name);
    let mut tr = Element::new("transport", NS_ICE_UDP);
    tr.set_attr("ufrag", ufrag);
    tr.set_attr("pwd", pwd);
    tr.children.push(Node::Element(candidate.to_xml()));
    content.children.push(Node::Element(tr));
    j.children.push(Node::Element(content));
    j
}

/// Build a `content-modify` Jingle element updating `senders` for `content_name`.
pub fn content_modify(sid: &str, content_name: &str, creator: &str, senders: &str) -> Element {
    let mut j = jingle_element("content-modify", sid, None, None);
    let mut content = Element::new("content", NS_JINGLE);
    content.set_attr("creator", creator);
    content.set_attr("name", content_name);
    content.set_attr("senders", senders);
    j.children.push(Node::Element(content));
    j
}

/// Build a `<reason xmlns='urn:xmpp:jingle:1'>` element.
pub fn reason_element(condition: &str, text: Option<&str>) -> Element {
    let mut reason = Element::new("reason", NS_JINGLE);
    reason
        .children
        .push(Node::Element(Element::new(condition, NS_JINGLE)));
    if let Some(t) = text.filter(|s| !s.is_empty()) {
        let mut text_el = Element::new("text", NS_JINGLE);
        text_el.children.push(Node::Text(t.to_string()));
        reason.children.push(Node::Element(text_el));
    }
    reason
}

/// Extract the Jingle `<reason>` condition name (e.g. `"success"`, `"decline"`, `"busy"`).
pub fn reason_of(el: &Element) -> Option<String> {
    let reason = if el.name == "reason" {
        el
    } else {
        el.child("reason", "")?
    };
    for node in &reason.children {
        if let Node::Element(child) = node
            && child.name != "text" {
                return Some(child.name.clone());
            }
    }
    None
}

/// Extract the `<text>` child inside `<reason>`.
pub fn text_of(el: &Element) -> Option<String> {
    let reason = if el.name == "reason" {
        el
    } else {
        el.child("reason", "")?
    };
    let text_el = reason.child("text", "")?;
    let trimmed = text_el.text().trim().to_string();
    (!trimmed.is_empty()).then_some(trimmed)
}

/// Insert ICE candidates per content name into `<content><transport/>` elements, avoiding duplicates.
pub fn add_candidates(
    contents: &mut [Element],
    candidates: &HashMap<String, Vec<IceCandidate>>,
) -> usize {
    let mut added = 0;
    for content in contents {
        if content.name != "content" {
            continue;
        }
        let content_name = content.attr("name").unwrap_or("").to_string();
        let Some(cands) = candidates.get(&content_name) else {
            continue;
        };
        let Some(tr) = child_mut(content, "transport", NS_ICE_UDP) else {
            continue;
        };
        let mut have: HashSet<(String, String)> = children_named(tr, "candidate", NS_ICE_UDP)
            .into_iter()
            .map(|c| {
                (
                    c.attr("ip").unwrap_or("").to_string(),
                    c.attr("port").unwrap_or("").to_string(),
                )
            })
            .collect();
        for cand in cands {
            let key = (cand.ip.clone(), cand.port.to_string());
            if have.contains(&key) {
                continue;
            }
            have.insert(key);
            tr.children.push(Node::Element(cand.to_xml()));
            added += 1;
        }
    }
    added
}

/// Collect `{"audio", "video"}` from `<description media='...'>` descendants in `<propose>` or `<jingle>`.
pub fn media_of(el: &Element) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    collect_media_recursive(el, &mut out);
    out
}

fn collect_media_recursive(el: &Element, out: &mut BTreeSet<String>) {
    if el.name == "description"
        && let Some(m) = el.attr("media")
            && (m == "audio" || m == "video") {
                out.insert(m.to_string());
            }
    for node in &el.children {
        if let Node::Element(child) = node {
            collect_media_recursive(child, out);
        }
    }
}

/// Build an XEP-0353 Jingle Message Initiation element (`propose`, `ringing`, `proceed`, `accept`, `reject`, `retract`, `finish`).
pub fn jmi(
    kind: JmiKind,
    sid: &str,
    media: Option<&BTreeSet<String>>,
    reason: Option<&str>,
) -> Element {
    let mut el = Element::new(kind.as_str(), NS_JMI);
    el.set_attr("id", sid);
    if let Some(mset) = media {
        for m in mset {
            let mut desc = Element::new("description", NS_RTP);
            desc.set_attr("media", m.clone());
            el.children.push(Node::Element(desc));
        }
    }
    if let Some(cond) = reason.filter(|s| !s.is_empty()) {
        el.children.push(Node::Element(reason_element(cond, None)));
    }
    el
}

/// Parse an XEP-0353 JMI element into `(kind, sid, media, reason)`.
pub fn parse_jmi(el: &Element) -> Option<(JmiKind, String, BTreeSet<String>, Option<String>)> {
    if el.ns != NS_JMI {
        return None;
    }
    let kind = JmiKind::parse(&el.name)?;
    let sid = el.attr("id")?.to_string();
    let media = media_of(el);
    let reason = reason_of(el);
    Some((kind, sid, media, reason))
}

/// Serialize a `ward_xmpp::Element` tree into an XML string using `quick-xml`.
pub fn element_to_xml(elem: &Element) -> Result<String> {
    let mut writer = Writer::new(Vec::new());
    write_element(&mut writer, elem, None)
        .map_err(|e| CallError::Jingle(format!("XML encode error: {e}")))?;
    String::from_utf8(writer.into_inner())
        .map_err(|e| CallError::Jingle(format!("UTF-8 XML error: {e}")))
}

fn write_element(
    writer: &mut Writer<Vec<u8>>,
    elem: &Element,
    parent_ns: Option<&str>,
) -> std::io::Result<()> {
    let mut start = BytesStart::new(elem.name.as_str());
    let emit_ns = !elem.ns.is_empty() && parent_ns != Some(elem.ns.as_str());
    if emit_ns {
        start.push_attribute(("xmlns", elem.ns.as_str()));
    }
    for (k, v) in &elem.attrs {
        start.push_attribute((k.as_str(), v.as_str()));
    }
    if elem.children.is_empty() {
        writer.write_event(XmlEvent::Empty(start))?;
    } else {
        writer.write_event(XmlEvent::Start(start))?;
        let child_parent_ns = if elem.ns.is_empty() {
            parent_ns
        } else {
            Some(elem.ns.as_str())
        };
        for child in &elem.children {
            match child {
                Node::Text(t) => {
                    writer.write_event(XmlEvent::Text(BytesText::new(t)))?;
                }
                Node::Element(sub) => {
                    write_element(writer, sub, child_parent_ns)?;
                }
            }
        }
        writer.write_event(XmlEvent::End(BytesEnd::new(elem.name.as_str())))?;
    }
    Ok(())
}

/// Parse an XML string into a `ward_xmpp::Element` DOM tree using `quick-xml::NsReader`.
pub fn xml_to_element(xml: &str) -> Result<Element> {
    let mut reader = NsReader::from_str(xml);
    reader.config_mut().trim_text(false);
    let mut stack: Vec<Element> = Vec::new();
    let mut root: Option<Element> = None;

    loop {
        match reader
            .read_resolved_event()
            .map_err(|e| CallError::Jingle(format!("XML parse error: {e}")))?
        {
            (ns, XmlEvent::Start(e)) => {
                let elem = build_element_from_start(ns, &e)?;
                stack.push(elem);
            }
            (ns, XmlEvent::Empty(e)) => {
                let elem = build_element_from_start(ns, &e)?;
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(Node::Element(elem));
                } else {
                    root = Some(elem);
                    break;
                }
            }
            (_, XmlEvent::Text(t)) => {
                if let Some(parent) = stack.last_mut() {
                    let raw = t.xml_content(XmlVersion::Implicit1_0);
                    let decoded = unescape(&raw)
                        .map_err(|e| CallError::Jingle(format!("XML text decode error: {e}")))?;
                    if !decoded.trim().is_empty() || !parent.children.is_empty() {
                        parent.children.push(Node::Text(decoded.into_owned()));
                    }
                }
            }
            (_, XmlEvent::End(_)) => {
                if let Some(finished) = stack.pop() {
                    if let Some(parent) = stack.last_mut() {
                        parent.children.push(Node::Element(finished));
                    } else {
                        root = Some(finished);
                        break;
                    }
                }
            }
            (_, XmlEvent::Eof) => break,
            _ => {}
        }
    }

    root.ok_or_else(|| CallError::Jingle("empty XML document".into()))
}

fn build_element_from_start(ns: ResolveResult<'_>, e: &BytesStart<'_>) -> Result<Element> {
    let ns_str = match ns {
        ResolveResult::Bound(n) => n.as_ref().to_string(),
        ResolveResult::Unbound | ResolveResult::Unknown(_) => String::new(),
    };
    let local_name = e.local_name().as_ref().to_string();
    let mut attrs = BTreeMap::new();
    for attr in e.attributes() {
        let attr = attr.map_err(|err| CallError::Jingle(format!("XML attr error: {err}")))?;
        let key = attr.key.as_ref();
        if key == "xmlns" || key.starts_with("xmlns:") {
            continue;
        }
        let val = attr
            .normalized_value(XmlVersion::Implicit1_0)
            .map_err(|err| CallError::Jingle(format!("XML attr decode error: {err}")))?;
        attrs.insert(key.to_string(), val.into_owned());
    }
    Ok(Element {
        name: local_name,
        ns: ns_str,
        attrs,
        children: Vec::new(),
    })
}

fn children_named<'a>(el: &'a Element, name: &str, ns: &str) -> Vec<&'a Element> {
    el.children
        .iter()
        .filter_map(|n| match n {
            Node::Element(e) if e.name == name && (ns.is_empty() || e.ns == ns) => Some(e),
            _ => None,
        })
        .collect()
}

fn child_mut<'a>(el: &'a mut Element, name: &str, ns: &str) -> Option<&'a mut Element> {
    el.children.iter_mut().find_map(|n| match n {
        Node::Element(e) if e.name == name && (ns.is_empty() || e.ns == ns) => Some(e),
        _ => None,
    })
}

pub(crate) fn random_id(len: usize) -> String {
    let hex = Uuid::new_v4().simple().to_string();
    hex.chars().take(len).collect()
}

fn random_sess_id() -> u64 {
    let bytes = *Uuid::new_v4().as_bytes();
    let mut raw = u64::from_be_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ]);
    // Keep within str0m / RFC 8866 signed 62-bit positive session ID range.
    raw &= (1u64 << 61) - 1;
    if raw < 1_000_000_000_000_000 {
        raw += 1_000_000_000_000_000;
    }
    raw
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE_SDP: &str = concat!(
        "v=0\r\n",
        "o=- 1234567890123456 2 IN IP4 0.0.0.0\r\n",
        "s=-\r\n",
        "t=0 0\r\n",
        "a=group:BUNDLE 0 1\r\n",
        "a=msid-semantic: WMS *\r\n",
        "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=rtcp:9 IN IP4 0.0.0.0\r\n",
        "a=ice-ufrag:aufrag\r\n",
        "a=ice-pwd:apasswordsecret123456\r\n",
        "a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n",
        "a=setup:actpass\r\n",
        "a=mid:0\r\n",
        "a=sendrecv\r\n",
        "a=rtcp-mux\r\n",
        "a=extmap:1 urn:ietf:params:rtp-hdrext:ssrc-audio-level\r\n",
        "a=rtpmap:111 opus/48000/2\r\n",
        "a=fmtp:111 minptime=10;useinbandfec=1\r\n",
        "a=rtcp-fb:111 transport-cc\r\n",
        "a=candidate:1 1 UDP 2015363327 192.168.1.10 41234 typ host generation 0\r\n",
        "m=video 9 UDP/TLS/RTP/SAVPF 96\r\n",
        "c=IN IP4 0.0.0.0\r\n",
        "a=rtcp:9 IN IP4 0.0.0.0\r\n",
        "a=ice-ufrag:aufrag\r\n",
        "a=ice-pwd:apasswordsecret123456\r\n",
        "a=fingerprint:sha-256 AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99:AA:BB:CC:DD:EE:FF:00:11:22:33:44:55:66:77:88:99\r\n",
        "a=setup:actpass\r\n",
        "a=mid:1\r\n",
        "a=sendonly\r\n",
        "a=rtcp-mux\r\n",
        "a=extmap:2 urn:ietf:params:rtp-hdrext:sdes:mid\r\n",
        "a=rtpmap:96 VP8/90000\r\n",
        "a=rtcp-fb:96 nack pli\r\n",
        "a=rtcp-fb:96 ccm fir\r\n",
        "a=candidate:2 1 UDP 1686052607 203.0.113.5 55000 typ srflx raddr 192.168.1.10 rport 41234 generation 0\r\n",
    );

    #[test]
    fn jingle_sdp_audio_video_roundtrip_and_str0m_parse() {
        let jingle_el =
            session_initiate("sid-abc", "alice@example.org/phone", SAMPLE_SDP, true).unwrap();
        let xml = element_to_xml(&jingle_el).unwrap();
        let parsed_el = xml_to_element(&xml).unwrap();

        assert_eq!(parsed_el.attr("action"), Some("session-initiate"));
        assert_eq!(parsed_el.attr("sid"), Some("sid-abc"));
        let media = media_of(&parsed_el);
        assert!(media.contains("audio"));
        assert!(media.contains("video"));

        let roundtrip_sdp = jingle_to_sdp(&parsed_el).unwrap();
        // Verify str0m itself parses our translated SDP cleanly!
        let str0m_offer = str0m::change::SdpOffer::from_sdp_string(&roundtrip_sdp).unwrap();
        let back_to_string = str0m_offer.to_sdp_string();
        assert!(back_to_string.contains("a=mid:0"));
        assert!(back_to_string.contains("a=mid:1"));
        assert!(back_to_string.contains("opus/48000/2"));
        assert!(back_to_string.contains("VP8/90000"));
        assert!(back_to_string.contains("a=sendonly"));
        assert!(back_to_string.contains("typ srflx raddr 192.168.1.10 rport 41234"));
    }

    #[test]
    fn jmi_and_stanza_builders_roundtrip() {
        let media = BTreeSet::from(["audio".to_string(), "video".to_string()]);
        let prop = jmi(JmiKind::Propose, "call-1", Some(&media), None);
        let xml = element_to_xml(&prop).unwrap();
        let parsed = xml_to_element(&xml).unwrap();
        let (kind, sid, parsed_media, reason) = parse_jmi(&parsed).unwrap();
        assert_eq!(kind, JmiKind::Propose);
        assert_eq!(sid, "call-1");
        assert_eq!(parsed_media, media);
        assert_eq!(reason, None);

        let rej = jmi(JmiKind::Reject, "call-1", None, Some("busy"));
        let (_, _, _, rej_reason) = parse_jmi(&rej).unwrap();
        assert_eq!(rej_reason.as_deref(), Some("busy"));

        let cand = IceCandidate::from_sdp(
            "candidate:1 1 UDP 2015363327 192.168.1.2 41234 typ host generation 0",
        )
        .unwrap();
        let ti = transport_info("call-1", "0", "u1", "p1", &cand);
        assert_eq!(ti.attr("action"), Some("transport-info"));

        let term = session_terminate("call-1", "decline", Some("Not now"));
        assert_eq!(reason_of(&term).as_deref(), Some("decline"));
        assert_eq!(text_of(&term).as_deref(), Some("Not now"));

        let mod_el = content_modify("call-1", "1", "initiator", "none");
        assert_eq!(mod_el.attr("action"), Some("content-modify"));
    }
}
