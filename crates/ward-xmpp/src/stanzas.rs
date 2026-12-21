//! Raw XML message stanza parsers & builders for all XEPs used in Ward.
//!
//! Mirrors `ward/core/stanzas.py` so both plain messages and decrypted OMEMO 2 (SCE)
//! or Ward PQ envelopes pass through the exact same parser and builder primitives.

use std::collections::{BTreeMap, BTreeSet};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use chrono::{DateTime, NaiveDateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::xml::{Element, Node};

pub const NS_CLIENT: &str = "jabber:client";
pub const NS_SID: &str = "urn:xmpp:sid:0";
pub const NS_RECEIPTS: &str = "urn:xmpp:receipts";
pub const NS_MARKERS: &str = "urn:xmpp:chat-markers:0";
pub const NS_CHATSTATES: &str = "http://jabber.org/protocol/chatstates";
pub const NS_CORRECT: &str = "urn:xmpp:message-correct:0";
pub const NS_RETRACT: &str = "urn:xmpp:message-retract:1";
pub const NS_RETRACT_0: &str = "urn:xmpp:message-retract:0";
pub const NS_FASTEN: &str = "urn:xmpp:fasten:0";
pub const NS_MODERATE: &str = "urn:xmpp:message-moderate:1";
pub const NS_MODERATE_0: &str = "urn:xmpp:message-moderate:0";
pub const NS_REACTIONS: &str = "urn:xmpp:reactions:0";
pub const NS_REPLY: &str = "urn:xmpp:reply:0";
pub const NS_FALLBACK: &str = "urn:xmpp:fallback:0";
pub const NS_HINTS: &str = "urn:xmpp:hints";
pub const NS_CARBONS: &str = "urn:xmpp:carbons:2";
pub const NS_FORWARD: &str = "urn:xmpp:forward:0";
pub const NS_DELAY: &str = "urn:xmpp:delay";
pub const NS_MAM: &str = "urn:xmpp:mam:2";
pub const NS_OOB: &str = "jabber:x:oob";
pub const NS_SFS: &str = "urn:xmpp:sfs:0";
pub const NS_FILE: &str = "urn:xmpp:file:metadata:0";
pub const NS_HASHES: &str = "urn:xmpp:hashes:2";
pub const NS_THUMBS: &str = "urn:xmpp:thumbs:1";
pub const NS_URL_DATA: &str = "http://jabber.org/protocol/url-data";
pub const NS_ESFS: &str = "urn:xmpp:esfs:0";
pub const NS_OCCUPANT_ID: &str = "urn:xmpp:occupant-id:0";
pub const NS_REFERENCE: &str = "urn:xmpp:reference:0";
pub const NS_MUC_USER: &str = "http://jabber.org/protocol/muc#user";
pub const NS_SILENT: &str = "urn:ward:silent:0";
pub const NS_MARKDOWN: &str = "urn:xmpp:ward:markdown:0";
pub const NS_MARKDOWN_ALT: &str = "urn:ward:markdown:0";
pub const NS_CONFERENCE: &str = "jabber:x:conference";
pub const NS_EME: &str = "urn:xmpp:eme:0";
pub const NS_PQ: &str = "urn:ward:pq:0";
pub const NS_OMEMO2: &str = "urn:xmpp:omemo:2";
pub const NS_OMEMO: &str = "eu.siacs.conversations.axolotl";
pub const NS_OPENPGP: &str = "urn:xmpp:openpgp:0";
pub const NS_SPOILER: &str = "urn:xmpp:spoiler:0";
pub const NS_STANZAS: &str = "urn:ietf:params:xml:ns:xmpp-stanzas";
pub const NS_NICK: &str = "http://jabber.org/protocol/nick";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChatState {
    Active,
    Composing,
    Paused,
    Inactive,
    Gone,
}

impl ChatState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Composing => "composing",
            Self::Paused => "paused",
            Self::Inactive => "inactive",
            Self::Gone => "gone",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s {
            "active" => Some(Self::Active),
            "composing" => Some(Self::Composing),
            "paused" => Some(Self::Paused),
            "inactive" => Some(Self::Inactive),
            "gone" => Some(Self::Gone),
            _ => None,
        }
    }
}

impl std::str::FromStr for ChatState {
    type Err = ();
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Self::from_name(s).ok_or(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MarkerKind {
    Received,
    Displayed,
    Acknowledged,
}

impl MarkerKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Received => "received",
            Self::Displayed => "displayed",
            Self::Acknowledged => "acknowledged",
        }
    }

    pub fn from_name(s: &str) -> Option<Self> {
        match s {
            "received" => Some(Self::Received),
            "displayed" => Some(Self::Displayed),
            "acknowledged" => Some(Self::Acknowledged),
            _ => None,
        }
    }
}

impl std::str::FromStr for MarkerKind {
    type Err = ();
    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        Self::from_name(s).ok_or(())
    }
}

/// Parse an XEP-0082 date-time string into Unix seconds.
pub fn parse_stamp(stamp: &str) -> Option<f64> {
    let s = stamp.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(s) {
        return Some(dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) / 1e9);
    }
    // Fallback for timestamps without timezone (assumed UTC) or >9 fractional digits.
    let no_z = s.strip_suffix('Z').or_else(|| s.strip_suffix('z')).unwrap_or(s);
    if let Ok(ndt) = NaiveDateTime::parse_from_str(no_z, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(no_z, "%Y-%m-%dT%H:%M:%S"))
    {
        let dt = DateTime::<Utc>::from_naive_utc_and_offset(ndt, Utc);
        return Some(dt.timestamp() as f64 + f64::from(dt.timestamp_subsec_nanos()) / 1e9);
    }
    None
}

/// Format Unix seconds into an XEP-0082 UTC timestamp (`YYYY-MM-DDTHH:MM:SS.ffffffZ`).
pub fn format_stamp(ts: f64) -> String {
    let secs = ts.floor() as i64;
    let micros = ((ts - ts.floor()) * 1_000_000.0).round() as u32;
    let (secs, nanos) = if micros >= 1_000_000 {
        (secs + 1, 0)
    } else {
        (secs, micros * 1_000)
    };
    let dt = DateTime::<Utc>::from_timestamp(secs, nanos)
        .unwrap_or_else(|| DateTime::<Utc>::from_timestamp(0, 0).unwrap());
    dt.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct FileInfo {
    pub url: String,
    pub name: String,
    pub mime: String,
    pub size: Option<u64>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub duration: Option<u32>,
    pub sha256: String,
    pub desc: String,
    pub thumbnail: Option<Vec<u8>>,
    pub thumbnail_mime: String,
    pub encrypted: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct MucUser {
    pub status: BTreeSet<u16>,
    pub invite_from: String,
    pub invite_reason: String,
    pub password: String,
    pub declined_from: String,
    pub jid: String,
    pub affiliation: String,
    pub role: String,
    pub nick: String,
    pub destroyed: bool,
    pub destroy_reason: String,
    pub alternate: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Moderation {
    pub target: String,
    pub by: String,
    pub reason: String,
    pub occupant_id: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WrapperKind {
    CarbonReceived,
    CarbonSent,
    Mam,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Wrapper {
    pub kind: WrapperKind,
    pub delay: Option<f64>,
    pub queryid: String,
    pub archive_id: String,
    pub from_jid: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Fallback {
    pub for_ns: String,
    pub ranges: Vec<(usize, usize)>,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct ParsedMessage {
    pub msg_type: String,
    pub from_jid: String,
    pub to_jid: String,
    pub id: String,
    pub body: Option<String>,
    pub subject: Option<String>,
    pub thread: String,
    pub origin_id: String,
    pub stanza_ids: BTreeMap<String, String>,
    pub delay: Option<f64>,
    pub delay_from: String,
    pub receipt_request: bool,
    pub receipt_for: String,
    pub markable: bool,
    pub marker: Option<(MarkerKind, String)>,
    pub chat_state: Option<ChatState>,
    pub correction_of: String,
    pub retraction_of: String,
    pub moderation: Option<Moderation>,
    pub reactions: Option<(String, Vec<String>)>,
    pub reply_to: Option<(String, String)>,
    pub fallbacks: Vec<Fallback>,
    pub oob: Vec<(String, String)>,
    pub files: Vec<FileInfo>,
    pub occupant_id: String,
    pub mentions: Vec<(String, usize, usize)>,
    pub muc_user: Option<MucUser>,
    pub direct_invite: Option<(String, String, String)>,
    pub eme: String,
    pub pq: Option<Element>,
    pub omemo2: Option<Element>,
    pub omemo: Option<Element>,
    pub openpgp: Option<Element>,
    pub markdown: bool,
    pub silent: bool,
    pub hints: BTreeSet<String>,
    pub error: Option<(String, String)>,
    pub spoiler: Option<String>,
    pub nick: String,
    pub wrapper: Option<Wrapper>,
}

impl ParsedMessage {
    pub fn is_encrypted(&self) -> bool {
        self.pq.is_some()
            || self.omemo2.is_some()
            || self.omemo.is_some()
            || self.openpgp.is_some()
    }

    pub fn is_me(&self) -> bool {
        self.body.as_deref().unwrap_or("").starts_with("/me ")
    }

    pub fn has_content(&self) -> bool {
        !self.body.as_deref().unwrap_or("").trim().is_empty()
            || !self.files.is_empty()
            || !self.oob.is_empty()
    }

    /// Return the body with XEP-0428 fallback ranges stripped for features we support.
    pub fn display_body(&self) -> String {
        self.display_body_with(&[
            NS_REPLY,
            NS_RETRACT,
            NS_RETRACT_0,
            NS_REACTIONS,
            NS_OOB,
            NS_SFS,
        ])
    }

    pub fn display_body_with(&self, supported_fallbacks: &[&str]) -> String {
        let body = self.body.as_deref().unwrap_or("");
        let mut ranges: Vec<(usize, usize)> = Vec::new();
        for fb in &self.fallbacks {
            if !supported_fallbacks.contains(&fb.for_ns.as_str()) {
                continue;
            }
            if fb.ranges.is_empty() {
                return String::new();
            }
            ranges.extend_from_slice(&fb.ranges);
        }
        if ranges.is_empty() {
            return body.to_string();
        }

        let chars: Vec<char> = body.chars().collect();
        let total_chars = chars.len();
        ranges.sort_unstable();

        let mut out = String::new();
        let mut pos = 0usize;
        for (s, e) in ranges {
            let start = s.max(pos).min(total_chars);
            let end = e.min(total_chars);
            if start > pos {
                out.extend(&chars[pos..start]);
            }
            pos = pos.max(end);
        }
        if pos < total_chars {
            out.extend(&chars[pos..]);
        }
        out.trim_matches('\n').to_string()
    }
}

/// Unwrap XEP-0280 Carbons (`received`/`sent`) or XEP-0313 MAM `<result>` wrappers.
pub fn unwrap_message(el: &Element) -> (&Element, Option<Wrapper>) {
    for (tag, kind) in [
        ("received", WrapperKind::CarbonReceived),
        ("sent", WrapperKind::CarbonSent),
    ] {
        if let Some(c) = el.child(tag, NS_CARBONS)
            && let Some(fwd) = c.child("forwarded", NS_FORWARD)
                && let Some(inner) = fwd.child("message", NS_CLIENT) {
                    let delay = fwd
                        .child("delay", NS_DELAY)
                        .and_then(|d| d.attr("stamp"))
                        .and_then(parse_stamp);
                    return (
                        inner,
                        Some(Wrapper {
                            kind,
                            delay,
                            queryid: String::new(),
                            archive_id: String::new(),
                            from_jid: el.attr("from").unwrap_or("").to_string(),
                        }),
                    );
                }
    }

    if let Some(r) = el.child("result", NS_MAM)
        && let Some(fwd) = r.child("forwarded", NS_FORWARD)
            && let Some(inner) = fwd.child("message", NS_CLIENT) {
                let delay = fwd
                    .child("delay", NS_DELAY)
                    .and_then(|d| d.attr("stamp"))
                    .and_then(parse_stamp);
                return (
                    inner,
                    Some(Wrapper {
                        kind: WrapperKind::Mam,
                        delay,
                        queryid: r.attr("queryid").unwrap_or("").to_string(),
                        archive_id: r.attr("id").unwrap_or("").to_string(),
                        from_jid: el.attr("from").unwrap_or("").to_string(),
                    }),
                );
            }

    (el, None)
}

/// Validate the outer `from` JID of an XEP-0280 Carbon or XEP-0313 MAM wrapper
/// to prevent stanza spoofing from arbitrary third-party JIDs.
///
/// - **XEP-0280 Carbons**: outer `from` MUST match `own_bare_jid`.
/// - **XEP-0313 MAM**: outer `from` MUST be empty, `own_bare_jid`, `own_domain`,
///   or a known MUC room bare JID (`is_muc_room`).
pub fn is_valid_wrapper_sender<F>(
    wrapper: &Wrapper,
    own_bare_jid: &str,
    own_domain: &str,
    is_muc_room: F,
) -> bool
where
    F: Fn(&str) -> bool,
{
    let outer_bare = wrapper
        .from_jid
        .split_once('/')
        .map(|(b, _)| b)
        .unwrap_or(&wrapper.from_jid)
        .to_ascii_lowercase();
    let own = own_bare_jid.to_ascii_lowercase();
    let dom = own_domain.to_ascii_lowercase();

    match wrapper.kind {
        WrapperKind::CarbonReceived | WrapperKind::CarbonSent => {
            !outer_bare.is_empty() && outer_bare == own
        }
        WrapperKind::Mam => {
            outer_bare.is_empty()
                || outer_bare == own
                || (!dom.is_empty() && outer_bare == dom)
                || is_muc_room(&outer_bare)
        }
    }
}

/// Parse an XEP-0447 `<file-sharing/>` element with XEP-0446 metadata.
pub fn parse_file(fs: &Element) -> FileInfo {
    let mut info = FileInfo::default();
    if let Some(f) = fs.child("file", NS_FILE) {
        info.name = f.child_text("name", NS_FILE).unwrap_or_default();
        info.mime = f.child_text("media-type", NS_FILE).unwrap_or_default();
        info.size = f.child_text("size", NS_FILE).and_then(|s| s.parse().ok());
        info.width = f.child_text("width", NS_FILE).and_then(|s| s.parse().ok());
        info.height = f.child_text("height", NS_FILE).and_then(|s| s.parse().ok());
        info.duration = f.child_text("length", NS_FILE).and_then(|s| s.parse().ok());
        info.desc = f.child_text("desc", NS_FILE).unwrap_or_default();

        for h in f.children("hash", NS_HASHES) {
            if h.attr("algo") == Some("sha-256") {
                let b64 = h.text();
                let cleaned: String = b64.split_whitespace().collect();
                if let Ok(bytes) = BASE64.decode(cleaned.as_bytes()) {
                    info.sha256 = hex::encode(bytes);
                }
            }
        }

        if let Some(th) = f.child("thumbnail", NS_THUMBS) {
            let uri = th.attr("uri").unwrap_or("");
            info.thumbnail_mime = th.attr("media-type").unwrap_or("").to_string();
            if let Some(rest) = uri.strip_prefix("data:")
                && let Some((meta, data)) = rest.split_once(',') {
                    if meta.ends_with(";base64")
                        && let Ok(decoded) = BASE64.decode(data.as_bytes()) {
                            info.thumbnail = Some(decoded);
                        }
                    if info.thumbnail_mime.is_empty() {
                        info.thumbnail_mime = meta.split(';').next().unwrap_or("").to_string();
                    }
                }
        }
    }

    if let Some(sources) = fs.child("sources", NS_SFS) {
        if let Some(u) = sources.child("url-data", NS_URL_DATA) {
            info.url = u.attr("target").unwrap_or("").to_string();
        }
        if let Some(enc) = sources.child("encrypted", NS_ESFS) {
            info.encrypted = true;
            if info.url.is_empty()
                && let Some(u) = enc.find_descendants("url-data", NS_URL_DATA).into_iter().next() {
                    info.url = u.attr("target").unwrap_or("").to_string();
                }
        }
    }
    if info.url.len() >= 9 && info.url[..9].eq_ignore_ascii_case("aesgcm://") {
        info.encrypted = true;
    }

    info
}

/// Parse a `<message/>` (or Carbon/MAM wrapped message) into [`ParsedMessage`].
pub fn parse_message(el: &Element) -> ParsedMessage {
    let (inner, wrapper) = unwrap_message(el);
    let mut m = ParsedMessage {
        msg_type: inner.attr("type").unwrap_or("normal").to_string(),
        from_jid: inner.attr("from").unwrap_or("").to_string(),
        to_jid: inner.attr("to").unwrap_or("").to_string(),
        id: inner.attr("id").unwrap_or("").to_string(),
        body: inner.child("body", NS_CLIENT).map(|e| e.text()),
        subject: inner.child("subject", NS_CLIENT).map(|e| e.text()),
        thread: inner.child_text("thread", NS_CLIENT).unwrap_or_default(),
        wrapper,
        ..Default::default()
    };

    for child in inner.all_children() {
        let ns = child.ns.as_str();
        let name = child.name.as_str();

        match (ns, name) {
            (NS_SID, "stanza-id") => {
                if let (Some(by), Some(id)) = (child.attr("by"), child.attr("id"))
                    && !by.is_empty() && !id.is_empty() {
                        m.stanza_ids.insert(by.to_lowercase(), id.to_string());
                    }
            }
            (NS_SID, "origin-id") => {
                m.origin_id = child.attr("id").unwrap_or("").to_string();
            }
            (NS_DELAY, "delay") => {
                m.delay = child.attr("stamp").and_then(parse_stamp);
                m.delay_from = child.attr("from").unwrap_or("").to_string();
            }
            (NS_RECEIPTS, "request") => {
                m.receipt_request = true;
            }
            (NS_RECEIPTS, "received") => {
                m.receipt_for = child.attr("id").unwrap_or("").to_string();
            }
            (NS_MARKERS, "markable") => {
                m.markable = true;
            }
            (NS_MARKERS, "received" | "displayed" | "acknowledged") => {
                if let Some(kind) = MarkerKind::from_name(name) {
                    m.marker = Some((kind, child.attr("id").unwrap_or("").to_string()));
                }
            }
            (NS_CHATSTATES, _) => {
                if let Some(st) = ChatState::from_name(name) {
                    m.chat_state = Some(st);
                }
            }
            (NS_CORRECT, "replace") => {
                m.correction_of = child.attr("id").unwrap_or("").to_string();
            }
            (NS_RETRACT, "retract") => {
                let target = child.attr("id").unwrap_or("").to_string();
                if let Some(mod_el) = child.child("moderated", NS_MODERATE) {
                    let occ = mod_el
                        .child("occupant-id", NS_OCCUPANT_ID)
                        .and_then(|o| o.attr("id"))
                        .unwrap_or("")
                        .to_string();
                    m.moderation = Some(Moderation {
                        target,
                        by: mod_el.attr("by").unwrap_or("").to_string(),
                        reason: child
                            .child_text("reason", NS_RETRACT)
                            .or_else(|| mod_el.child_text("reason", NS_MODERATE))
                            .unwrap_or_default(),
                        occupant_id: occ,
                    });
                } else {
                    m.retraction_of = target;
                }
            }
            (NS_FASTEN, "apply-to") => {
                let target = child.attr("id").unwrap_or("").to_string();
                if child.child("retract", NS_RETRACT_0).is_some() {
                    m.retraction_of = target.clone();
                }
                if let Some(mod_el) = child.child("moderated", NS_MODERATE_0)
                    && mod_el.child("retract", NS_RETRACT_0).is_some() {
                        let occ = mod_el
                            .child("occupant-id", NS_OCCUPANT_ID)
                            .and_then(|o| o.attr("id"))
                            .unwrap_or("")
                            .to_string();
                        m.moderation = Some(Moderation {
                            target,
                            by: mod_el.attr("by").unwrap_or("").to_string(),
                            reason: mod_el
                                .child_text("reason", NS_MODERATE_0)
                                .unwrap_or_default(),
                            occupant_id: occ,
                        });
                    }
            }
            (NS_REACTIONS, "reactions") => {
                let emojis: Vec<String> = child
                    .children("reaction", NS_REACTIONS)
                    .into_iter()
                    .map(|r| r.text().trim().to_string())
                    .filter(|e| !e.is_empty())
                    .collect();
                m.reactions = Some((child.attr("id").unwrap_or("").to_string(), emojis));
            }
            (NS_REPLY, "reply") => {
                m.reply_to = Some((
                    child.attr("to").unwrap_or("").to_string(),
                    child.attr("id").unwrap_or("").to_string(),
                ));
            }
            (NS_FALLBACK, "fallback") => {
                let mut ranges = Vec::new();
                for b in child.children("body", NS_FALLBACK) {
                    if let (Some(s), Some(e)) = (
                        b.attr("start").and_then(|v| v.parse::<usize>().ok()),
                        b.attr("end").and_then(|v| v.parse::<usize>().ok()),
                    )
                        && s <= e {
                            ranges.push((s, e));
                        }
                }
                m.fallbacks.push(Fallback {
                    for_ns: child.attr("for").unwrap_or("").to_string(),
                    ranges,
                });
            }
            (NS_HINTS, "store" | "no-store" | "no-copy" | "no-permanent-store") => {
                m.hints.insert(name.to_string());
            }
            (NS_OOB, "x") => {
                let url = child.child_text("url", NS_OOB).unwrap_or_default();
                let trimmed = url.trim().to_string();
                if !trimmed.is_empty() {
                    let desc = child.child_text("desc", NS_OOB).unwrap_or_default();
                    m.oob.push((trimmed, desc));
                }
            }
            (NS_SFS, "file-sharing") => {
                m.files.push(parse_file(child));
            }
            (NS_OCCUPANT_ID, "occupant-id") => {
                m.occupant_id = child.attr("id").unwrap_or("").to_string();
            }
            (NS_REFERENCE, "reference") => {
                if child.attr("type") == Some("mention") {
                    let begin = child
                        .attr("begin")
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    let end = child
                        .attr("end")
                        .and_then(|v| v.parse::<usize>().ok())
                        .unwrap_or(0);
                    m.mentions.push((
                        child.attr("uri").unwrap_or("").to_string(),
                        begin,
                        end,
                    ));
                }
            }
            (NS_MUC_USER, "x") => {
                m.muc_user = Some(parse_muc_user(child));
            }
            (NS_CONFERENCE, "x") => {
                m.direct_invite = Some((
                    child.attr("jid").unwrap_or("").to_string(),
                    child.attr("password").unwrap_or("").to_string(),
                    child.attr("reason").unwrap_or("").to_string(),
                ));
            }
            (NS_EME, "encryption") => {
                m.eme = child.attr("namespace").unwrap_or("").to_string();
            }
            (NS_PQ, "encrypted") => {
                m.pq = Some(child.clone());
            }
            (NS_OMEMO2, "encrypted") => {
                m.omemo2 = Some(child.clone());
            }
            (NS_OMEMO, "encrypted") => {
                m.omemo = Some(child.clone());
            }
            (NS_OPENPGP, "openpgp") => {
                m.openpgp = Some(child.clone());
            }
            (NS_MARKDOWN | NS_MARKDOWN_ALT, "markdown") => {
                m.markdown = true;
            }
            (NS_SILENT, "silent") => {
                m.silent = true;
            }
            (NS_SPOILER, "spoiler") => {
                m.spoiler = Some(child.text());
            }
            (NS_NICK, "nick") => {
                m.nick = child.text();
            }
            (NS_CLIENT, "error") => {
                m.error = Some(parse_error(child));
            }
            _ => {}
        }
    }

    if m.msg_type == "error" && m.error.is_none() {
        m.error = Some(("undefined-condition".to_string(), String::new()));
    }
    m
}

/// Alias for [`parse_message`].
pub fn parse(el: &Element) -> ParsedMessage {
    parse_message(el)
}

/// Parse an `<error>` stanza element into `(condition, text)`.
pub fn parse_error(err: &Element) -> (String, String) {
    let mut cond = String::new();
    let mut text = String::new();
    for c in err.all_children() {
        if c.ns == NS_STANZAS {
            if c.name == "text" {
                text = c.text();
            } else {
                cond = c.name.clone();
            }
        }
    }
    if cond.is_empty() {
        cond = "undefined-condition".to_string();
    }
    (cond, text)
}

/// Parse a `<x xmlns='http://jabber.org/protocol/muc#user'/>` element.
pub fn parse_muc_user(x: &Element) -> MucUser {
    let mut mu = MucUser::default();
    for s in x.children("status", NS_MUC_USER) {
        if let Some(code) = s.attr("code").and_then(|c| c.parse::<u16>().ok()) {
            mu.status.insert(code);
        }
    }
    if let Some(inv) = x.child("invite", NS_MUC_USER) {
        mu.invite_from = inv.attr("from").unwrap_or("").to_string();
        mu.invite_reason = inv.child_text("reason", NS_MUC_USER).unwrap_or_default();
    }
    if let Some(pw) = x.child("password", NS_MUC_USER) {
        mu.password = pw.text();
    }
    if let Some(dec) = x.child("decline", NS_MUC_USER) {
        mu.declined_from = dec.attr("from").unwrap_or("").to_string();
    }
    if let Some(item) = x.child("item", NS_MUC_USER) {
        mu.jid = item.attr("jid").unwrap_or("").to_string();
        mu.affiliation = item.attr("affiliation").unwrap_or("").to_string();
        mu.role = item.attr("role").unwrap_or("").to_string();
        mu.nick = item.attr("nick").unwrap_or("").to_string();
    }
    if let Some(d) = x.child("destroy", NS_MUC_USER) {
        mu.destroyed = true;
        mu.destroy_reason = d.child_text("reason", NS_MUC_USER).unwrap_or_default();
        mu.alternate = d.attr("jid").unwrap_or("").to_string();
    }
    mu
}

// ========================================================================= building

pub fn new_message(to: &str, msg_type: &str, msg_id: Option<&str>) -> Element {
    let id = msg_id
        .map(|s| s.to_string())
        .unwrap_or_else(|| Uuid::new_v4().simple().to_string());
    let mut el = Element::new("message", NS_CLIENT);
    if !to.is_empty() {
        el.set_attr("to", to);
    }
    el.set_attr("type", msg_type);
    el.set_attr("id", id);
    el
}

pub fn build_message(
    to: &str,
    msg_type: &str,
    msg_id: Option<&str>,
    body: Option<&str>,
) -> Element {
    let mut el = new_message(to, msg_type, msg_id);
    if let Some(b) = body {
        set_body(&mut el, b);
    }
    el
}

pub fn set_body(el: &mut Element, text: &str) {
    el.remove_children("body", NS_CLIENT);
    el.add_child(Element::new("body", NS_CLIENT).with_text(text));
}

pub fn add_origin_id(el: &mut Element, oid: &str) {
    el.add_child(Element::new("origin-id", NS_SID).with_attr("id", oid));
}

pub fn add_receipt_request(el: &mut Element) {
    el.add_child(Element::new("request", NS_RECEIPTS));
}

pub fn add_receipt(el: &mut Element, msg_id: &str) {
    el.add_child(Element::new("received", NS_RECEIPTS).with_attr("id", msg_id));
}

pub fn add_markable(el: &mut Element) {
    el.add_child(Element::new("markable", NS_MARKERS));
}

pub fn add_marker(el: &mut Element, kind: MarkerKind, msg_id: &str) {
    el.add_child(Element::new(kind.as_str(), NS_MARKERS).with_attr("id", msg_id));
}

pub fn add_chat_state(el: &mut Element, state: ChatState) {
    el.add_child(Element::new(state.as_str(), NS_CHATSTATES));
}

pub fn add_correction(el: &mut Element, msg_id: &str) {
    el.add_child(Element::new("replace", NS_CORRECT).with_attr("id", msg_id));
}

pub fn add_hint(el: &mut Element, hint: &str) {
    el.add_child(Element::new(hint, NS_HINTS));
}

pub fn add_markdown_flag(el: &mut Element) {
    el.add_child(Element::new("markdown", NS_MARKDOWN));
}

pub fn add_silent(el: &mut Element) {
    el.add_child(Element::new("silent", NS_SILENT));
}

pub fn add_spoiler(el: &mut Element, reason: &str) {
    let mut sp = Element::new("spoiler", NS_SPOILER);
    if !reason.is_empty() {
        sp.set_text(reason);
    }
    el.add_child(sp);
}

pub fn add_nick(el: &mut Element, nick: &str) {
    el.add_child(Element::new("nick", NS_NICK).with_text(nick));
}

pub fn add_mention(el: &mut Element, uri: &str, begin: usize, end: usize) {
    el.add_child(
        Element::new("reference", NS_REFERENCE)
            .with_attr("type", "mention")
            .with_attr("uri", uri)
            .with_attr("begin", begin.to_string())
            .with_attr("end", end.to_string()),
    );
}

pub fn add_eme(el: &mut Element, namespace: &str, name: &str) {
    el.add_child(
        Element::new("encryption", NS_EME)
            .with_attr("namespace", namespace)
            .with_attr("name", name),
    );
}

pub fn add_retraction(el: &mut Element, msg_id: &str) {
    el.add_child(Element::new("retract", NS_RETRACT).with_attr("id", msg_id));
    let mut apply = Element::new("apply-to", NS_FASTEN).with_attr("id", msg_id);
    apply.add_child(Element::new("retract", NS_RETRACT_0));
    el.add_child(apply);
    el.add_child(Element::new("fallback", NS_FALLBACK).with_attr("for", NS_RETRACT));
    set_body(
        el,
        "This person attempted to retract a previous message, but it's unsupported by your client.",
    );
    add_hint(el, "store");
}

pub fn add_reactions(el: &mut Element, msg_id: &str, emojis: &[String]) {
    let mut r = Element::new("reactions", NS_REACTIONS).with_attr("id", msg_id);
    for e in emojis {
        r.add_child(Element::new("reaction", NS_REACTIONS).with_text(e));
    }
    el.add_child(r);
    add_hint(el, "store");
}

pub fn reply_fallback(quoted_text: &str, author: &str, max_lines: usize) -> String {
    let mut lines: Vec<String> = quoted_text
        .split('\n')
        .filter(|x| !x.starts_with('>') && !x.trim().is_empty())
        .take(max_lines)
        .map(|x| {
            let count = x.chars().count();
            if count <= 120 {
                x.to_string()
            } else {
                let truncated: String = x.chars().take(119).collect();
                format!("{truncated}…")
            }
        })
        .collect();
    if lines.is_empty() {
        lines.push("…".to_string());
    }
    let mut prefixed = Vec::new();
    if !author.is_empty() {
        prefixed.push(format!("> {author}:"));
    }
    for line in lines {
        if line.starts_with("> ") {
            prefixed.push(line);
        } else {
            prefixed.push(format!("> {line}"));
        }
    }
    format!("{}\n", prefixed.join("\n"))
}

pub fn add_reply(el: &mut Element, to_jid: &str, msg_id: &str, fallback: &str) {
    let mut reply = Element::new("reply", NS_REPLY).with_attr("id", msg_id);
    if !to_jid.is_empty() {
        reply.set_attr("to", to_jid);
    }
    el.add_child(reply);
    if !fallback.is_empty() {
        let mut fb = Element::new("fallback", NS_FALLBACK).with_attr("for", NS_REPLY);
        let char_len = fallback.chars().count();
        fb.add_child(
            Element::new("body", NS_FALLBACK)
                .with_attr("start", "0")
                .with_attr("end", char_len.to_string()),
        );
        el.add_child(fb);
    }
}

pub fn add_oob(el: &mut Element, url: &str, desc: &str) {
    let mut x = Element::new("x", NS_OOB);
    x.add_child(Element::new("url", NS_OOB).with_text(url));
    if !desc.is_empty() {
        x.add_child(Element::new("desc", NS_OOB).with_text(desc));
    }
    el.add_child(x);
}

pub fn add_file_sharing(el: &mut Element, info: &FileInfo, disposition: &str) {
    let mut fs = Element::new("file-sharing", NS_SFS).with_attr("disposition", disposition);
    let mut f = Element::new("file", NS_FILE);
    if !info.mime.is_empty() {
        f.add_child(Element::new("media-type", NS_FILE).with_text(&info.mime));
    }
    if !info.name.is_empty() {
        f.add_child(Element::new("name", NS_FILE).with_text(&info.name));
    }
    if let Some(sz) = info.size {
        f.add_child(Element::new("size", NS_FILE).with_text(sz.to_string()));
    }
    if let Some(w) = info.width.filter(|&v| v > 0) {
        f.add_child(Element::new("width", NS_FILE).with_text(w.to_string()));
    }
    if let Some(h) = info.height.filter(|&v| v > 0) {
        f.add_child(Element::new("height", NS_FILE).with_text(h.to_string()));
    }
    if let Some(d) = info.duration.filter(|&v| v > 0) {
        f.add_child(Element::new("length", NS_FILE).with_text(d.to_string()));
    }
    if !info.desc.is_empty() {
        f.add_child(Element::new("desc", NS_FILE).with_text(&info.desc));
    }
    if !info.sha256.is_empty()
        && let Ok(raw) = hex::decode(&info.sha256) {
            f.add_child(
                Element::new("hash", NS_HASHES)
                    .with_attr("algo", "sha-256")
                    .with_text(BASE64.encode(raw)),
            );
        }
    if let Some(ref thumb) = info.thumbnail {
        let mime = if info.thumbnail_mime.is_empty() {
            "image/jpeg"
        } else {
            &info.thumbnail_mime
        };
        let uri = format!("data:{mime};base64,{}", BASE64.encode(thumb));
        f.add_child(
            Element::new("thumbnail", NS_THUMBS)
                .with_attr("uri", uri)
                .with_attr("media-type", mime),
        );
    }
    fs.add_child(f);

    let mut src = Element::new("sources", NS_SFS);
    src.add_child(Element::new("url-data", NS_URL_DATA).with_attr("target", &info.url));
    fs.add_child(src);
    el.add_child(fs);
}

pub fn add_direct_invite(el: &mut Element, room: &str, reason: &str, password: &str) {
    let mut x = Element::new("x", NS_CONFERENCE).with_attr("jid", room);
    if !reason.is_empty() {
        x.set_attr("reason", reason);
    }
    if !password.is_empty() {
        x.set_attr("password", password);
    }
    el.add_child(x);
}

/// Build both XEP-0425 v1 (`moderate`) and legacy fastening (`apply-to`) moderation IQ payloads.
pub fn moderation_request(msg_stanza_id: &str, reason: &str) -> [Element; 2] {
    let mut mod_v1 = Element::new("moderate", NS_MODERATE).with_attr("id", msg_stanza_id);
    mod_v1.add_child(Element::new("retract", NS_RETRACT));
    if !reason.is_empty() {
        mod_v1.add_child(Element::new("reason", NS_MODERATE).with_text(reason));
    }

    let mut old = Element::new("apply-to", NS_FASTEN).with_attr("id", msg_stanza_id);
    let mut om = Element::new("moderate", NS_MODERATE_0);
    om.add_child(Element::new("retract", NS_RETRACT_0));
    if !reason.is_empty() {
        om.add_child(Element::new("reason", NS_MODERATE_0).with_text(reason));
    }
    old.add_child(om);

    [mod_v1, old]
}

/// Return whether an element is part of XEP-0420 SCE encrypted content.
pub fn is_sce_content(el: &Element) -> bool {
    matches!(
        (el.ns.as_str(), el.name.as_str()),
        (NS_CLIENT, "body" | "subject" | "thread")
            | (NS_CORRECT, "replace")
            | (NS_RETRACT, "retract")
            | (NS_RETRACT_0, "retract")
            | (NS_FASTEN, "apply-to")
            | (NS_REACTIONS, "reactions")
            | (NS_REPLY, "reply")
            | (NS_FALLBACK, "fallback")
            | (NS_OOB, "x")
            | (NS_SFS, "file-sharing")
            | (NS_MARKDOWN | NS_MARKDOWN_ALT, _)
            | (NS_SILENT, _)
            | (NS_REFERENCE, "reference")
            | (NS_SPOILER, "spoiler")
            | (NS_CHATSTATES, "active" | "composing" | "paused" | "inactive" | "gone")
            | (NS_MARKERS, "markable" | "displayed" | "received" | "acknowledged")
            | (NS_CONFERENCE, "x")
            | (NS_NICK, "nick")
    )
}

/// Split `<message>` children into `(inside_sce, outside_sce)`.
pub fn split_content(el: &Element) -> (Vec<Element>, Vec<Element>) {
    let mut inside = Vec::new();
    let mut outside = Vec::new();
    for node in &el.children {
        if let Node::Element(child) = node {
            if is_sce_content(child) {
                inside.push(child.clone());
            } else {
                outside.push(child.clone());
            }
        }
    }
    (inside, outside)
}
