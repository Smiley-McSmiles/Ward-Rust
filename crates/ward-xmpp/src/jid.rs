//! XMPP Jabber ID (RFC 7622) parsing, formatting, and normalization.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::{Result, XmppError};

const FORBIDDEN_CHARS: &[char] = &['"', '&', '\'', '/', ':', '<', '>', '@'];

/// Parsed XMPP Jabber ID (`[local@]domain[/resource]`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Jid {
    pub local: Option<String>,
    pub domain: String,
    pub resource: Option<String>,
}

impl Jid {
    /// Parse a JID string into a normalized [`Jid`].
    ///
    /// Localpart and domainpart are lowercased; resourcepart preserves case.
    pub fn parse(raw: &str) -> Result<Self> {
        let s = raw.trim();
        if s.is_empty() || s.len() > 3071 {
            return Err(XmppError::InvalidJid(raw.to_string()));
        }

        let (bare, resource) = match s.split_once('/') {
            Some((_, "")) => {
                return Err(XmppError::InvalidJid(raw.to_string()));
            }
            Some((b, r)) => {
                if r.len() > 1023 || r.chars().any(is_disallowed_control) {
                    return Err(XmppError::InvalidJid(raw.to_string()));
                }
                (b, Some(r.to_string()))
            }
            None => (s, None),
        };

        if bare.is_empty() || bare.chars().any(|c| c.is_whitespace() || is_disallowed_control(c)) {
            return Err(XmppError::InvalidJid(raw.to_string()));
        }

        let (local, domain) = match bare.split_once('@') {
            Some((l, d)) => {
                if l.is_empty()
                    || l.len() > 1023
                    || l.chars().any(|c| FORBIDDEN_CHARS.contains(&c))
                    || d.contains('@')
                {
                    return Err(XmppError::InvalidJid(raw.to_string()));
                }
                (Some(l.to_lowercase()), d.to_lowercase())
            }
            None => (None, bare.to_lowercase()),
        };

        if !valid_domain(&domain) {
            return Err(XmppError::InvalidJid(raw.to_string()));
        }

        Ok(Self {
            local,
            domain,
            resource,
        })
    }

    /// Construct a `Jid` from validated or raw parts (normalizes local and domain to lowercase).
    pub fn new(
        local: Option<impl Into<String>>,
        domain: impl Into<String>,
        resource: Option<impl Into<String>>,
    ) -> Result<Self> {
        let l = local.map(|s| s.into()).filter(|s| !s.is_empty());
        let d = domain.into();
        let r = resource.map(|s| s.into()).filter(|s| !s.is_empty());
        let raw = match (&l, &r) {
            (Some(l), Some(r)) => format!("{l}@{d}/{r}"),
            (Some(l), None) => format!("{l}@{d}"),
            (None, Some(r)) => format!("{d}/{r}"),
            (None, None) => d,
        };
        Self::parse(&raw)
    }

    /// Return the localpart (`user`), if present.
    pub fn local(&self) -> Option<&str> {
        self.local.as_deref()
    }

    /// Return the domainpart (`example.org`).
    pub fn domain(&self) -> &str {
        &self.domain
    }

    /// Return the resourcepart, if present.
    pub fn resource(&self) -> Option<&str> {
        self.resource.as_deref()
    }

    /// Return the bare JID string (`local@domain` or `domain`).
    pub fn bare(&self) -> String {
        match &self.local {
            Some(l) => format!("{l}@{}", self.domain),
            None => self.domain.clone(),
        }
    }

    /// Return the full JID string (`local@domain/resource` or bare).
    pub fn full(&self) -> String {
        match &self.resource {
            Some(r) => format!("{}/{r}", self.bare()),
            None => self.bare(),
        }
    }

    /// Return a new [`Jid`] with its resource stripped.
    pub fn to_bare(&self) -> Self {
        Self {
            local: self.local.clone(),
            domain: self.domain.clone(),
            resource: None,
        }
    }

    /// Return a new [`Jid`] with the given resource.
    pub fn with_resource(&self, resource: impl Into<String>) -> Result<Self> {
        let r = resource.into();
        if r.is_empty() || r.len() > 1023 || r.chars().any(is_disallowed_control) {
            return Err(XmppError::InvalidJid(format!("{}/{r}", self.bare())));
        }
        Ok(Self {
            local: self.local.clone(),
            domain: self.domain.clone(),
            resource: Some(r),
        })
    }

    pub fn is_bare(&self) -> bool {
        self.resource.is_none()
    }

    pub fn is_full(&self) -> bool {
        self.resource.is_some()
    }

    pub fn is_domain_only(&self) -> bool {
        self.local.is_none() && self.resource.is_none()
    }
}

impl fmt::Display for Jid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.full())
    }
}

impl FromStr for Jid {
    type Err = XmppError;

    fn from_str(s: &str) -> Result<Self> {
        Self::parse(s)
    }
}

/// Quick bare-JID validity check matching Ward's `util.valid_bare_jid`.
pub fn valid_bare_jid(jid: &str) -> bool {
    Jid::parse(jid).map(|j| j.is_bare()).unwrap_or(false)
}

fn is_disallowed_control(c: char) -> bool {
    c.is_control()
}

fn valid_domain(dom: &str) -> bool {
    if dom.is_empty()
        || dom.len() > 1023
        || dom.starts_with('.')
        || dom.ends_with('.')
        || dom.contains("..")
    {
        return false;
    }
    // Allow IPv6 literals in brackets `[::1]` or standard domain chars without forbidden delimiters.
    if dom.starts_with('[') && dom.ends_with(']') {
        return dom[1..dom.len() - 1].parse::<std::net::Ipv6Addr>().is_ok();
    }
    !dom.chars().any(|c| FORBIDDEN_CHARS.contains(&c))
}
