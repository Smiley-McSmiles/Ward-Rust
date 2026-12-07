//! XMPP DNS SRV (`_xmpps-client`, `_xmpp-client`) and A/AAAA resolution via `hickory-resolver`.

use std::collections::BTreeSet;
use std::net::IpAddr;

use hickory_resolver::Resolver;
use tracing::debug;
use uuid::Uuid;

use crate::{Result, XmppError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TlsMode {
    #[default]
    Auto,
    Direct,
    StartTls,
}

impl TlsMode {
    pub fn from_str_opt(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "direct" | "direct_tls" | "xmpps" => Self::Direct,
            "starttls" => Self::StartTls,
            _ => Self::Auto,
        }
    }
}

/// Connection candidate ordered by XEP-0368 / RFC 2782 preference.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Candidate {
    pub host: String,
    pub port: u16,
    pub direct_tls: bool,
}

impl std::fmt::Display for Candidate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}:{} ({})",
            self.host,
            self.port,
            if self.direct_tls {
                "direct TLS"
            } else {
                "STARTTLS"
            }
        )
    }
}

/// Raw SRV record fields for RFC 2782 ordering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrvRecord {
    pub priority: u16,
    pub weight: u16,
    pub port: u16,
    pub target: String,
}

/// RFC 2782 ordering: ascending priority, weighted random selection within each priority tier.
pub fn order_srv(records: &[SrvRecord]) -> Vec<(String, u16)> {
    let priorities: BTreeSet<u16> = records.iter().map(|r| r.priority).collect();
    let mut out = Vec::with_capacity(records.len());

    for prio in priorities {
        let mut group: Vec<&SrvRecord> = records
            .iter()
            .filter(|r| r.priority == prio && !r.target.is_empty() && r.target != ".")
            .collect();

        while !group.is_empty() {
            let total_weight: u64 = group.iter().map(|r| u64::from(r.weight)).sum();
            let idx = if total_weight == 0 {
                0
            } else {
                let r = random_u64() % total_weight;
                let mut acc = 0u64;
                let mut chosen = group.len() - 1;
                for (i, item) in group.iter().enumerate() {
                    acc += u64::from(item.weight);
                    if r < acc {
                        chosen = i;
                        break;
                    }
                }
                chosen
            };
            let picked = group.remove(idx);
            let target = picked.target.trim_end_matches('.').to_string();
            out.push((target, picked.port));
        }
    }

    out
}

fn random_u64() -> u64 {
    let bytes = *Uuid::new_v4().as_bytes();
    u64::from_le_bytes([
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
    ])
}

fn build_tokio_resolver() -> Result<Resolver<hickory_resolver::net::runtime::TokioRuntimeProvider>> {
    if let Ok(builder) = Resolver::builder_tokio()
        && let Ok(r) = builder.build() {
            return Ok(r);
        }
    Resolver::builder_with_config(
        hickory_resolver::config::ResolverConfig::default(),
        hickory_resolver::net::runtime::TokioRuntimeProvider::default(),
    )
    .build()
    .map_err(|e| XmppError::Dns(format!("failed to build DNS resolver: {e}")))
}

/// Lookup SRV records for `_{service}._tcp.{domain}`.
///
/// Returns:
/// - `Some(vec![])` when the domain explicitly advertises "no service" (target `"."`).
/// - `None` when no SRV records exist or lookup fails.
/// - `Some(targets)` with RFC 2782-ordered `(host, port)` pairs otherwise.
pub async fn lookup_srv(service: &str, domain: &str) -> Option<Vec<(String, u16)>> {
    let resolver = build_tokio_resolver().ok()?;
    let qname = format!("_{service}._tcp.{}.", domain.trim_end_matches('.'));
    let lookup = match resolver.srv_lookup(qname.as_str()).await {
        Ok(l) => l,
        Err(e) => {
            debug!("no {service} SRV records for {domain}: {e}");
            return None;
        }
    };

    let rows: Vec<SrvRecord> = lookup
        .answers()
        .iter()
        .filter_map(|rec| match &rec.data {
            hickory_resolver::proto::rr::RData::SRV(srv) => Some(SrvRecord {
                priority: srv.priority,
                weight: srv.weight,
                port: srv.port,
                target: srv.target.to_utf8(),
            }),
            _ => None,
        })
        .collect();

    if rows.is_empty() {
        return None;
    }
    if rows.len() == 1 && (rows[0].target == "." || rows[0].target.is_empty()) {
        return Some(Vec::new());
    }

    Some(order_srv(&rows))
}

/// Resolve ordered connection candidates for an XMPP domain.
///
/// A manual `host_override` skips DNS SRV lookup (matching `ward/core/resolver.py`).
pub async fn candidates(
    domain: &str,
    host_override: Option<&str>,
    port_override: Option<u16>,
    tls: TlsMode,
) -> Vec<Candidate> {
    if let Some(host) = host_override.map(str::trim).filter(|h| !h.is_empty()) {
        let port = port_override.unwrap_or(0);
        return match tls {
            TlsMode::Direct => vec![Candidate {
                host: host.to_string(),
                port: if port == 0 { 5223 } else { port },
                direct_tls: true,
            }],
            TlsMode::StartTls => vec![Candidate {
                host: host.to_string(),
                port: if port == 0 { 5222 } else { port },
                direct_tls: false,
            }],
            TlsMode::Auto => {
                if !matches!(port, 0 | 443 | 5223) {
                    vec![Candidate {
                        host: host.to_string(),
                        port,
                        direct_tls: false,
                    }]
                } else {
                    vec![
                        Candidate {
                            host: host.to_string(),
                            port: if port == 0 { 5223 } else { port },
                            direct_tls: true,
                        },
                        Candidate {
                            host: host.to_string(),
                            port: if port == 0 { 5222 } else { port },
                            direct_tls: false,
                        },
                    ]
                }
            }
        };
    }

    let want_direct = matches!(tls, TlsMode::Auto | TlsMode::Direct);
    let want_start = matches!(tls, TlsMode::Auto | TlsMode::StartTls);

    let direct = if want_direct {
        lookup_srv("xmpps-client", domain).await
    } else {
        None
    };
    let start = if want_start {
        lookup_srv("xmpp-client", domain).await
    } else {
        None
    };

    let mut out = Vec::new();
    // XEP-0368: direct TLS first when both are published.
    if let Some(ref list) = direct {
        for (h, p) in list {
            push_unique(
                &mut out,
                Candidate {
                    host: h.clone(),
                    port: *p,
                    direct_tls: true,
                },
            );
        }
    }
    if let Some(ref list) = start {
        for (h, p) in list {
            push_unique(
                &mut out,
                Candidate {
                    host: h.clone(),
                    port: *p,
                    direct_tls: false,
                },
            );
        }
    }

    if out.is_empty() && direct.is_none() && start.is_none() {
        if want_start {
            push_unique(
                &mut out,
                Candidate {
                    host: domain.to_string(),
                    port: 5222,
                    direct_tls: false,
                },
            );
        }
        if want_direct {
            push_unique(
                &mut out,
                Candidate {
                    host: domain.to_string(),
                    port: 5223,
                    direct_tls: true,
                },
            );
        }
    }

    out
}

fn push_unique(out: &mut Vec<Candidate>, cand: Candidate) {
    if !out.contains(&cand) {
        out.push(cand);
    }
}

/// Resolve A / AAAA records for `host` via `hickory-resolver`, falling back to OS resolver if needed.
pub async fn lookup_host(host: &str) -> Result<Vec<IpAddr>> {
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(vec![ip]);
    }
    if let Ok(resolver) = build_tokio_resolver()
        && let Ok(resp) = resolver.lookup_ip(host).await {
            let addrs: Vec<IpAddr> = resp.iter().collect();
            if !addrs.is_empty() {
                return Ok(addrs);
            }
        }
    let addrs = tokio::net::lookup_host((host, 0))
        .await
        .map_err(|e| XmppError::Dns(format!("failed to resolve {host}: {e}")))?
        .map(|sa| sa.ip())
        .collect::<Vec<_>>();
    if addrs.is_empty() {
        return Err(XmppError::Dns(format!("no IP addresses found for {host}")));
    }
    Ok(addrs)
}
