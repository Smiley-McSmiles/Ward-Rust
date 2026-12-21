//! RFC 5122 `xmpp:` URIs (with XEP-0147 actions, XEP-0379/0401 invites,
//! `omemo-sid-N` and `pq-sid-N` verification parameters), XEP-0454 `aesgcm://`
//! encrypted file links, and RFC 5870 `geo:` URIs.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::{Result, XmppError};

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct XmppUri {
    pub jid: String,
    pub action: String,
    pub params: BTreeMap<String, String>,
    pub omemo: BTreeMap<u32, String>,
    pub pq: BTreeMap<u32, String>,
}

impl XmppUri {
    pub fn is_invite(&self) -> bool {
        self.params.contains_key("preauth")
    }

    pub fn is_account_invite(&self) -> bool {
        self.is_invite()
            && (self.action == "register"
                || matches!(
                    self.params.get("ibr").map(|s| s.as_str()),
                    Some("y" | "yes" | "1")
                ))
    }
}

fn is_hex_64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_omemo_fingerprint(s: &str) -> bool {
    matches!(s.len(), 64 | 66) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let Ok(h) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(v) = u8::from_str_radix(h, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn pct_encode(s: &str, safe: &[u8]) -> String {
    let mut out = String::with_capacity(s.len());
    for &b in s.as_bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) || safe.contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Parse an `xmpp:` URI (RFC 5122 / XEP-0147 / OMEMO & Ward PQ fingerprint links).
pub fn parse_xmpp(uri: &str) -> Option<XmppUri> {
    let mut s = uri.trim();
    if s.len() < 5 || !s[..5].eq_ignore_ascii_case("xmpp:") {
        return None;
    }
    s = &s[5..];
    if let Some(after) = s.strip_prefix("//") {
        s = after
            .split_once('/')
            .map(|(_, rest)| rest)
            .unwrap_or(after);
    }
    if let Some((before_frag, _)) = s.split_once('#') {
        s = before_frag;
    }

    let (path, query) = match s.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (s, None),
    };

    let jid = pct_decode(path);
    if jid.is_empty() || jid.chars().any(char::is_whitespace) {
        return None;
    }

    let mut out = XmppUri {
        jid,
        ..Default::default()
    };

    if let Some(q) = query.filter(|q| !q.is_empty()) {
        let mut parts = q.split(';');
        let first = parts.next().unwrap_or("");
        let rest: Vec<&str> = if first.contains('=') {
            std::iter::once(first).chain(parts).collect()
        } else {
            out.action = pct_decode(first).to_ascii_lowercase();
            parts.collect()
        };

        for p in rest {
            if p.is_empty() {
                continue;
            }
            let (k_raw, v_raw) = match p.split_once('=') {
                Some((k, v)) => (k, v),
                None => (p, ""),
            };
            let k = pct_decode(k_raw);
            let v = pct_decode(v_raw);

            if let Some(id_str) = k.strip_prefix("omemo-sid-")
                && !id_str.is_empty() && id_str.bytes().all(|b| b.is_ascii_digit())
                    && let Ok(dev) = id_str.parse::<u32>() {
                        if is_omemo_fingerprint(&v) {
                            out.omemo.insert(dev, v.to_ascii_lowercase());
                        }
                        continue;
                    }

            if let Some(id_str) = k.strip_prefix("pq-sid-")
                && !id_str.is_empty() && id_str.bytes().all(|b| b.is_ascii_digit())
                    && let Ok(dev) = id_str.parse::<u32>() {
                        if is_hex_64(&v) {
                            out.pq.insert(dev, v.to_ascii_lowercase());
                        }
                        continue;
                    }

            out.params.insert(k, v);
        }
    }

    Some(out)
}

/// Build an RFC 5122 `xmpp:` URI string.
pub fn build_xmpp(
    jid: &str,
    action: &str,
    params: &BTreeMap<String, String>,
    omemo: &BTreeMap<u32, String>,
    pq: &BTreeMap<u32, String>,
) -> String {
    let mut out = format!("xmpp:{}", pct_encode(jid, b"@/!$&'()*+,=:"));
    let mut items: Vec<String> = Vec::new();
    if !action.is_empty() {
        items.push(action.to_string());
    }
    for (k, v) in params {
        items.push(format!(
            "{}={}",
            pct_encode(k, b"@!$&'()*+,:"),
            pct_encode(v, b"@!$&'()*+,=:")
        ));
    }
    for (dev, fp) in omemo {
        items.push(format!("omemo-sid-{dev}={}", fp.to_ascii_lowercase()));
    }
    for (dev, fp) in pq {
        items.push(format!("pq-sid-{dev}={}", fp.to_ascii_lowercase()));
    }
    if !items.is_empty() {
        out.push('?');
        out.push_str(&items.join(";"));
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AesgcmLink {
    pub https_url: String,
    pub iv: Vec<u8>,
    pub key: Vec<u8>,
}

/// Parse an XEP-0454 `aesgcm://host/path#<iv><key>` URI.
pub fn parse_aesgcm(uri: &str) -> Option<AesgcmLink> {
    let trimmed = uri.trim();
    if trimmed.len() < 9 || !trimmed[..9].eq_ignore_ascii_case("aesgcm://") {
        return None;
    }
    let rest = &trimmed[9..];
    let (base, frag) = rest.split_once('#')?;
    if base.is_empty()
        || frag.is_empty()
        || frag.len() % 2 != 0
        || !frag.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return None;
    }
    let raw = hex::decode(frag).ok()?;
    let (iv, key) = match raw.len() {
        44 => (raw[..12].to_vec(), raw[12..].to_vec()),
        48 => (raw[..16].to_vec(), raw[16..].to_vec()),
        _ => return None,
    };
    Some(AesgcmLink {
        https_url: format!("https://{base}"),
        iv,
        key,
    })
}

pub fn build_aesgcm(https_url: &str, iv: &[u8], key: &[u8]) -> Result<String> {
    if https_url.len() < 8 || !https_url[..8].eq_ignore_ascii_case("https://") {
        return Err(XmppError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "aesgcm links require an https:// URL",
        )));
    }
    let rest = &https_url[8..];
    if rest.is_empty() {
        return Err(XmppError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "aesgcm URL missing host",
        )));
    }
    if !matches!(iv.len(), 12 | 16) || key.len() != 32 {
        return Err(XmppError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "aesgcm requires a 12- or 16-byte IV and 32-byte key",
        )));
    }
    let mut combined = Vec::with_capacity(iv.len() + key.len());
    combined.extend_from_slice(iv);
    combined.extend_from_slice(key);
    Ok(format!("aesgcm://{rest}#{}", hex::encode(combined)))
}

#[derive(Debug, Clone, PartialEq)]
pub struct GeoUri {
    pub lat: f64,
    pub lon: f64,
    pub alt: Option<f64>,
    pub uncertainty: Option<f64>,
}

/// Parse an RFC 5870 `geo:lat,lon[,alt][;u=uncertainty]` URI.
pub fn parse_geo(uri: &str) -> Option<GeoUri> {
    let s = uri.trim();
    if s.len() < 4 || !s[..4].eq_ignore_ascii_case("geo:") {
        return None;
    }
    let rest = &s[4..];
    let (coords_part, params_part) = match rest.split_once(';') {
        Some((c, p)) => (c, Some(p)),
        None => (rest, None),
    };
    let coords: Vec<&str> = coords_part.split(',').collect();
    if !(2..=3).contains(&coords.len()) {
        return None;
    }
    let lat: f64 = coords[0].parse().ok()?;
    let lon: f64 = coords[1].parse().ok()?;
    if !(-90.0..=90.0).contains(&lat) || !(-180.0..=180.0).contains(&lon) {
        return None;
    }
    let alt = if coords.len() == 3 {
        Some(coords[2].parse::<f64>().ok()?)
    } else {
        None
    };

    let mut uncertainty = None;
    if let Some(params) = params_part {
        for p in params.split(';') {
            if let Some(u_str) = p.strip_prefix("u=").or_else(|| p.strip_prefix("U="))
                && let Ok(u) = u_str.parse::<f64>() {
                    uncertainty = Some(u);
                }
        }
    }

    Some(GeoUri {
        lat,
        lon,
        alt,
        uncertainty,
    })
}
