//! XEP-0420 Stanza Content Encryption (SCE) envelope builder & parser.
//!
//! Parity with `ward/core/omemo/sce.py`.

use std::io::{Cursor, Write as _};
use std::time::{SystemTime, UNIX_EPOCH};

use quick_xml::XmlVersion;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesEnd, BytesStart, BytesText, Event};
use quick_xml::{NsReader, Writer};

use crate::store::bare_jid;
use crate::{NS_SCE, OmemoError, Result};

/// A timestamp further in the future than 7 days is rejected.
pub const MAX_SKEW_SECS: f64 = 7.0 * 24.0 * 3600.0;
const NS_CLIENT: &str = "jabber:client";

const URL_SAFE_ALPHABET: &[u8] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

#[derive(Debug, Clone, PartialEq)]
pub struct SceEnvelope {
    /// Serialized child XML elements inside `<content>`.
    pub content_xml: Vec<String>,
    /// Extracted `<body/>` text if a `body` child element is present.
    pub body: Option<String>,
    /// XEP-0082 `<time stamp='...'/>` parsed as Unix epoch seconds.
    pub timestamp: Option<f64>,
    /// Sender bare/full JID from `<from jid='...'/>`.
    pub from_jid: String,
    /// Recipient bare/full JID from `<to jid='...'/>`.
    pub to_jid: String,
}

/// Strip XML 1.0 invalid control characters (`0x00..=0x08`, `0x0B..=0x0C`, `0x0E..=0x1F`, `\uFFFE`, `\uFFFF`).
pub fn sanitize_xml_str(input: &str) -> String {
    input
        .chars()
        .filter(|&c| {
            let code = c as u32;
            !((code <= 0x08)
                || code == 0x0B
                || code == 0x0C
                || (0x0E..=0x1F).contains(&code)
                || code == 0xFFFE
                || code == 0xFFFF)
        })
        .collect()
}

fn current_unix_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Format Unix seconds as XEP-0082 UTC `YYYY-MM-DDTHH:MM:SS.ffffffZ`.
pub fn format_stamp(ts: f64) -> String {
    let clamped = if ts.is_finite() && ts >= 0.0 { ts } else { 0.0 };
    let whole_secs = clamped.floor() as i64;
    let micros = ((clamped - (whole_secs as f64)) * 1_000_000.0).round() as u32;
    let (whole_secs, micros) = if micros >= 1_000_000 {
        (whole_secs + 1, 0)
    } else {
        (whole_secs, micros)
    };
    let days = whole_secs.div_euclid(86_400);
    let secs_of_day = whole_secs.rem_euclid(86_400);
    let hour = secs_of_day / 3600;
    let min = (secs_of_day % 3600) / 60;
    let sec = secs_of_day % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{min:02}:{sec:02}.{micros:06}Z")
}

/// Parse XEP-0082 ISO-8601 date-time string to Unix seconds.
pub fn parse_stamp(stamp: &str) -> Option<f64> {
    let s = stamp.trim();
    if s.len() < 20 {
        return None;
    }
    let date_part = s.get(0..10)?;
    if s.as_bytes().get(10).copied() != Some(b'T') && s.as_bytes().get(10).copied() != Some(b't') {
        return None;
    }
    let rest = &s[11..];

    let mut date_parts = date_part.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: u32 = date_parts.next()?.parse().ok()?;
    let day: u32 = date_parts.next()?.parse().ok()?;
    if date_parts.next().is_some() || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }

    let (time_body, tz_offset_secs) =
        if let Some(stripped) = rest.strip_suffix('Z').or_else(|| rest.strip_suffix('z')) {
            (stripped, 0i64)
        } else {
            let pos = rest.rfind(['+', '-'])?;
            let tz_str = &rest[pos..];
            let sign = if tz_str.starts_with('-') { -1i64 } else { 1i64 };
            let tz_hm = &tz_str[1..];
            let (hh_s, mm_s) = tz_hm.split_once(':')?;
            let hh: i64 = hh_s.parse().ok()?;
            let mm: i64 = mm_s.parse().ok()?;
            (&rest[..pos], sign * (hh * 3600 + mm * 60))
        };

    let (hms, frac_secs) = if let Some((hms, frac)) = time_body.split_once('.') {
        let digits: String = frac.chars().take(6).collect();
        let mut val: u32 = if digits.is_empty() {
            0
        } else {
            digits.parse().ok()?
        };
        for _ in digits.len()..6 {
            val *= 10;
        }
        (hms, (val as f64) / 1_000_000.0)
    } else {
        (time_body, 0.0)
    };

    let mut t_parts = hms.split(':');
    let hour: i64 = t_parts.next()?.parse().ok()?;
    let min: i64 = t_parts.next()?.parse().ok()?;
    let sec: i64 = t_parts.next()?.parse().ok()?;
    if t_parts.next().is_some()
        || !(0..=23).contains(&hour)
        || !(0..=59).contains(&min)
        || !(0..=60).contains(&sec)
    {
        return None;
    }

    let days = days_from_civil(year, month, day);
    let total_secs = days * 86_400 + hour * 3600 + min * 60 + sec - tz_offset_secs;
    Some((total_secs as f64) + frac_secs)
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = mp + if mp < 10 { 3 } else { -9 };
    let year = y + if m <= 2 { 1 } else { 0 };
    (year, m as u32, d as u32)
}

fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = y - if m <= 2 { 1 } else { 0 };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m_i = m as i64;
    let doy = (153 * (m_i + if m_i > 2 { -3 } else { 9 }) + 2) / 5 + (d as i64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn random_rpad() -> Result<String> {
    let mut len_buf = [0u8; 2];
    getrandom::fill(&mut len_buf).map_err(|e| OmemoError::Crypto(format!("rng failed: {e}")))?;
    let pad_len = (u16::from_le_bytes(len_buf) as usize) % 200;
    let mut bytes = vec![0u8; pad_len];
    if pad_len > 0 {
        getrandom::fill(&mut bytes).map_err(|e| OmemoError::Crypto(format!("rng failed: {e}")))?;
    }
    Ok(bytes
        .into_iter()
        .map(|b| URL_SAFE_ALPHABET[(b as usize) % URL_SAFE_ALPHABET.len()] as char)
        .collect())
}

fn resolve_entity(ref_name: &str) -> Result<String> {
    if let Some(pre) = resolve_predefined_entity(ref_name) {
        return Ok(pre.to_owned());
    }
    if let Some(hex) = ref_name.strip_prefix("#x").or_else(|| ref_name.strip_prefix("#X")) {
        if let Ok(cp) = u32::from_str_radix(hex, 16)
            && let Some(ch) = char::from_u32(cp) {
                return Ok(ch.to_string());
            }
    } else if let Some(dec) = ref_name.strip_prefix('#')
        && let Ok(cp) = dec.parse::<u32>()
            && let Some(ch) = char::from_u32(cp) {
                return Ok(ch.to_string());
            }
    Err(OmemoError::Sce(format!("unknown XML entity &{ref_name};")))
}

/// Sanitize all text and attribute values inside an XML fragment string.
fn sanitize_fragment(xml_fragment: &str) -> Result<String> {
    let sanitized_input = sanitize_xml_str(xml_fragment);
    let mut reader = quick_xml::Reader::from_str(&sanitized_input);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    loop {
        match reader.read_event() {
            Ok(Event::Start(e)) => {
                let mut clean = BytesStart::new(e.name().as_ref().to_owned());
                for attr in e.attributes() {
                    let attr = attr
                        .map_err(|err| OmemoError::Sce(format!("invalid content attribute: {err}")))?;
                    let key = attr.key.as_ref().to_owned();
                    let val = attr
                        .normalized_value(XmlVersion::Implicit1_0)
                        .map_err(|err| OmemoError::Sce(format!("invalid attr value: {err}")))?;
                    let clean_val = sanitize_xml_str(&val);
                    clean.push_attribute((key.as_str(), clean_val.as_str()));
                }
                writer
                    .write_event(Event::Start(clean))
                    .map_err(|err| OmemoError::Sce(err.to_string()))?;
            }
            Ok(Event::Empty(e)) => {
                let mut clean = BytesStart::new(e.name().as_ref().to_owned());
                for attr in e.attributes() {
                    let attr = attr
                        .map_err(|err| OmemoError::Sce(format!("invalid content attribute: {err}")))?;
                    let key = attr.key.as_ref().to_owned();
                    let val = attr
                        .normalized_value(XmlVersion::Implicit1_0)
                        .map_err(|err| OmemoError::Sce(format!("invalid attr value: {err}")))?;
                    let clean_val = sanitize_xml_str(&val);
                    clean.push_attribute((key.as_str(), clean_val.as_str()));
                }
                writer
                    .write_event(Event::Empty(clean))
                    .map_err(|err| OmemoError::Sce(err.to_string()))?;
            }
            Ok(Event::Text(e)) => {
                let text = e.xml10_content();
                let clean = sanitize_xml_str(&text);
                writer
                    .write_event(Event::Text(BytesText::new(&clean)))
                    .map_err(|err| OmemoError::Sce(err.to_string()))?;
            }
            Ok(Event::GeneralRef(r)) => {
                let resolved = resolve_entity(r.as_ref())?;
                let clean = sanitize_xml_str(&resolved);
                writer
                    .write_event(Event::Text(BytesText::new(&clean)))
                    .map_err(|err| OmemoError::Sce(err.to_string()))?;
            }
            Ok(Event::End(e)) => {
                writer
                    .write_event(Event::End(BytesEnd::new(e.name().as_ref())))
                    .map_err(|err| OmemoError::Sce(err.to_string()))?;
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(err) => return Err(OmemoError::Sce(format!("invalid content XML: {err}"))),
        }
    }
    String::from_utf8(writer.into_inner().into_inner())
        .map_err(|e| OmemoError::Sce(format!("utf-8 error: {e}")))
}

/// Build an XEP-0420 `<envelope xmlns='urn:xmpp:sce:1'>` from serialized XML content children.
pub fn wrap_envelope(
    content_elements: &[&str],
    to_jid: &str,
    from_jid: &str,
    now_unix_secs: Option<f64>,
) -> Result<Vec<u8>> {
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut env = BytesStart::new("envelope");
    env.push_attribute(("xmlns", NS_SCE));
    writer
        .write_event(Event::Start(env))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;

    writer
        .write_event(Event::Start(BytesStart::new("content")))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;
    for el in content_elements {
        let clean = sanitize_fragment(el)?;
        writer
            .get_mut()
            .write_all(clean.as_bytes())
            .map_err(|e| OmemoError::Sce(e.to_string()))?;
    }
    writer
        .write_event(Event::End(BytesEnd::new("content")))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;

    let rpad = random_rpad()?;
    writer
        .write_event(Event::Start(BytesStart::new("rpad")))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;
    writer
        .write_event(Event::Text(BytesText::new(&rpad)))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("rpad")))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;

    let stamp = format_stamp(now_unix_secs.unwrap_or_else(current_unix_secs));
    let mut time_el = BytesStart::new("time");
    time_el.push_attribute(("stamp", stamp.as_str()));
    writer
        .write_event(Event::Empty(time_el))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;

    let mut to_el = BytesStart::new("to");
    to_el.push_attribute(("jid", to_jid));
    writer
        .write_event(Event::Empty(to_el))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;

    let mut from_el = BytesStart::new("from");
    from_el.push_attribute(("jid", from_jid));
    writer
        .write_event(Event::Empty(from_el))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;

    writer
        .write_event(Event::End(BytesEnd::new("envelope")))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;

    Ok(writer.into_inner().into_inner())
}

/// Convenience helper: wrap a plain text message body in an XEP-0420 `<envelope>`.
pub fn wrap_body(
    body: &str,
    to_jid: &str,
    from_jid: &str,
    now_unix_secs: Option<f64>,
) -> Result<Vec<u8>> {
    let clean_body = sanitize_xml_str(body);
    let mut writer = Writer::new(Cursor::new(Vec::new()));
    let mut body_el = BytesStart::new("body");
    body_el.push_attribute(("xmlns", NS_CLIENT));
    writer
        .write_event(Event::Start(body_el))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;
    writer
        .write_event(Event::Text(BytesText::new(&clean_body)))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;
    writer
        .write_event(Event::End(BytesEnd::new("body")))
        .map_err(|e| OmemoError::Sce(e.to_string()))?;
    let body_xml = String::from_utf8(writer.into_inner().into_inner())
        .map_err(|e| OmemoError::Sce(e.to_string()))?;
    wrap_envelope(&[body_xml.as_str()], to_jid, from_jid, now_unix_secs)
}

/// Parse and validate an XEP-0420 `<envelope xmlns='urn:xmpp:sce:1'>`.
pub fn unwrap_envelope(data: &[u8], expect_from: &str, expect_to: &[&str]) -> Result<SceEnvelope> {
    if data.windows(9).any(|w| w == b"<!DOCTYPE") || data.windows(8).any(|w| w == b"<!ENTITY") {
        return Err(OmemoError::Sce("refusing XML with a document type".into()));
    }
    let xml_str =
        std::str::from_utf8(data).map_err(|e| OmemoError::Sce(format!("not UTF-8: {e}")))?;
    let mut reader = NsReader::from_str(xml_str);

    let mut root_seen = false;
    let mut from_jid: Option<String> = None;
    let mut to_jid: Option<String> = None;
    let mut timestamp: Option<f64> = None;
    let mut content_xml: Vec<String> = Vec::new();
    let mut body: Option<String> = None;

    struct ChildState {
        writer: Writer<Cursor<Vec<u8>>>,
        start_depth: usize,
        is_body: bool,
        body_acc: String,
        ns_stack: Vec<String>,
    }

    let mut depth: usize = 0;
    let mut in_content = false;
    let mut current_child: Option<ChildState> = None;

    loop {
        let (ns, event) = reader
            .read_resolved_event()
            .map_err(|e| OmemoError::Sce(format!("not XML: {e}")))?;
        match event {
            Event::Start(ref e) => {
                let ns_str = match ns {
                    quick_xml::name::ResolveResult::Bound(n) => n.as_ref().to_owned(),
                    _ => String::new(),
                };
                let local = e.local_name().as_ref().to_owned();
                if depth == 0 {
                    if ns_str != NS_SCE || local != "envelope" {
                        return Err(OmemoError::Sce("not an SCE envelope".into()));
                    }
                    root_seen = true;
                } else if depth == 1 && ns_str == NS_SCE {
                    if local == "content" {
                        in_content = true;
                    } else if local == "from" {
                        from_jid = extract_attr(e, "jid");
                    } else if local == "to" {
                        to_jid = extract_attr(e, "jid");
                    } else if local == "time"
                        && let Some(st) = extract_attr(e, "stamp") {
                            timestamp = parse_stamp(&st);
                        }
                } else if in_content {
                    if current_child.is_none() {
                        let is_body = local == "body"
                            && (ns_str == NS_CLIENT || ns_str == NS_SCE || ns_str.is_empty());
                        let elem_ns = if is_body {
                            NS_CLIENT.to_string()
                        } else {
                            ns_str
                        };
                        let mut w = Writer::new(Cursor::new(Vec::new()));
                        write_resolved_start_elem(&mut w, e, &local, &elem_ns, "")?;
                        current_child = Some(ChildState {
                            writer: w,
                            start_depth: depth,
                            is_body,
                            body_acc: String::new(),
                            ns_stack: vec![elem_ns],
                        });
                    } else if let Some(ref mut ch) = current_child {
                        let parent_ns = ch.ns_stack.last().map(String::as_str).unwrap_or("");
                        write_resolved_start_elem(&mut ch.writer, e, &local, &ns_str, parent_ns)?;
                        ch.ns_stack.push(ns_str);
                    }
                }
                depth += 1;
            }
            Event::Empty(ref e) => {
                let ns_str = match ns {
                    quick_xml::name::ResolveResult::Bound(n) => n.as_ref().to_owned(),
                    _ => String::new(),
                };
                let local = e.local_name().as_ref().to_owned();
                if depth == 0 {
                    if ns_str != NS_SCE || local != "envelope" {
                        return Err(OmemoError::Sce("not an SCE envelope".into()));
                    }
                    root_seen = true;
                } else if depth == 1 && ns_str == NS_SCE {
                    if local == "from" {
                        from_jid = extract_attr(e, "jid");
                    } else if local == "to" {
                        to_jid = extract_attr(e, "jid");
                    } else if local == "time"
                        && let Some(st) = extract_attr(e, "stamp") {
                            timestamp = parse_stamp(&st);
                        }
                } else if in_content {
                    if let Some(ref mut ch) = current_child {
                        let parent_ns = ch.ns_stack.last().map(String::as_str).unwrap_or("");
                        write_resolved_empty_elem(&mut ch.writer, e, &local, &ns_str, parent_ns)?;
                    } else {
                        let is_body = local == "body"
                            && (ns_str == NS_CLIENT || ns_str == NS_SCE || ns_str.is_empty());
                        let elem_ns = if is_body {
                            NS_CLIENT.to_string()
                        } else {
                            ns_str
                        };
                        let mut w = Writer::new(Cursor::new(Vec::new()));
                        write_resolved_empty_elem(&mut w, e, &local, &elem_ns, "")?;
                        let s = String::from_utf8(w.into_inner().into_inner())
                            .map_err(|err| OmemoError::Sce(err.to_string()))?;
                        if is_body && body.is_none() {
                            body = Some(String::new());
                        }
                        content_xml.push(s);
                    }
                }
            }
            Event::Text(ref e) => {
                if let Some(ref mut ch) = current_child {
                    let decoded = e.xml10_content();
                    if ch.is_body {
                        ch.body_acc.push_str(&decoded);
                    }
                    ch.writer
                        .write_event(Event::Text(BytesText::new(&decoded)))
                        .map_err(|err| OmemoError::Sce(err.to_string()))?;
                }
            }
            Event::GeneralRef(ref r) => {
                if let Some(ref mut ch) = current_child {
                    let resolved = resolve_entity(r.as_ref())?;
                    if ch.is_body {
                        ch.body_acc.push_str(&resolved);
                    }
                    ch.writer
                        .write_event(Event::Text(BytesText::new(&resolved)))
                        .map_err(|err| OmemoError::Sce(err.to_string()))?;
                }
            }
            Event::End(ref e) => {
                depth = depth.saturating_sub(1);
                let local_name = e.local_name();
                let local = local_name.as_ref();
                if depth == 1 && in_content && local == "content" {
                    in_content = false;
                } else if let Some(mut ch) = current_child.take() {
                    ch.ns_stack.pop();
                    ch.writer
                        .write_event(Event::End(BytesEnd::new(local)))
                        .map_err(|err| OmemoError::Sce(err.to_string()))?;
                    if depth == ch.start_depth {
                        let serialized = String::from_utf8(ch.writer.into_inner().into_inner())
                            .map_err(|err| OmemoError::Sce(err.to_string()))?;
                        content_xml.push(serialized);
                        if ch.is_body && body.is_none() {
                            body = Some(ch.body_acc);
                        }
                    } else {
                        current_child = Some(ch);
                    }
                }
            }
            Event::Eof => break,
            _ => {}
        }
    }

    if !root_seen {
        return Err(OmemoError::Sce("not an SCE envelope".into()));
    }

    let frm =
        from_jid.ok_or_else(|| OmemoError::Sce("the envelope was sent by someone else".into()))?;
    if bare_jid(&frm) != bare_jid(expect_from) {
        return Err(OmemoError::Sce("the envelope was sent by someone else".into()));
    }

    let to = to_jid
        .ok_or_else(|| OmemoError::Sce("the envelope was meant for another conversation".into()))?;
    let to_bare = bare_jid(&to);
    if !expect_to.iter().any(|t| bare_jid(t) == to_bare) {
        return Err(OmemoError::Sce(
            "the envelope was meant for another conversation".into(),
        ));
    }

    if let Some(stamp) = timestamp
        && stamp - current_unix_secs() > MAX_SKEW_SECS {
            return Err(OmemoError::Sce("the envelope is dated in the future".into()));
        }

    Ok(SceEnvelope {
        content_xml,
        body,
        timestamp,
        from_jid: frm,
        to_jid: to,
    })
}

fn extract_attr(e: &BytesStart<'_>, name: &str) -> Option<String> {
    for attr in e.attributes().flatten() {
        if attr.key.as_ref() == name {
            return attr
                .normalized_value(XmlVersion::Implicit1_0)
                .ok()
                .map(|v| v.into_owned());
        }
    }
    None
}

fn build_resolved_elem<'a>(
    e: &BytesStart<'_>,
    local: &'a str,
    elem_ns: &'a str,
    parent_ns: &str,
) -> Result<BytesStart<'a>> {
    let mut out = BytesStart::new(local);
    if !elem_ns.is_empty() && elem_ns != parent_ns {
        out.push_attribute(("xmlns", elem_ns));
    } else if elem_ns.is_empty() && !parent_ns.is_empty() {
        out.push_attribute(("xmlns", ""));
    }
    for attr in e.attributes() {
        let attr = attr.map_err(|err| OmemoError::Sce(err.to_string()))?;
        let k = attr.key.as_ref();
        if k == "xmlns" || k.starts_with("xmlns:") {
            continue;
        }
        let k_owned = k.to_owned();
        let v = attr
            .normalized_value(XmlVersion::Implicit1_0)
            .map_err(|err| OmemoError::Sce(err.to_string()))?;
        out.push_attribute((k_owned.as_str(), v.as_ref()));
    }
    Ok(out)
}

fn write_resolved_start_elem(
    w: &mut Writer<Cursor<Vec<u8>>>,
    e: &BytesStart<'_>,
    local: &str,
    elem_ns: &str,
    parent_ns: &str,
) -> Result<()> {
    let out = build_resolved_elem(e, local, elem_ns, parent_ns)?;
    w.write_event(Event::Start(out))
        .map_err(|err| OmemoError::Sce(err.to_string()))
}

fn write_resolved_empty_elem(
    w: &mut Writer<Cursor<Vec<u8>>>,
    e: &BytesStart<'_>,
    local: &str,
    elem_ns: &str,
    parent_ns: &str,
) -> Result<()> {
    let out = build_resolved_elem(e, local, elem_ns, parent_ns)?;
    w.write_event(Event::Empty(out))
        .map_err(|err| OmemoError::Sce(err.to_string()))
}
