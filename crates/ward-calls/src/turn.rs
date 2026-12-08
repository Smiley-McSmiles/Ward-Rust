//! XEP-0215 External Service Discovery, TURN credentials, and async TURN UDP relay client.

use std::collections::{HashMap, HashSet};
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64_STANDARD};
use hmac::{Hmac, KeyInit, Mac};
use sha1::Sha1;
use tokio::net::UdpSocket;
use tokio::time::Instant;
use ward_xmpp::{Element, Node};

use crate::stun::{
    self, ALLOCATE_ERROR, ALLOCATE_SUCCESS, ATTR_DATA, ATTR_NONCE, ATTR_REALM,
    CHANNEL_BIND_SUCCESS, CREATE_PERMISSION_SUCCESS, DATA_INDICATION, REFRESH_SUCCESS,
    StunMessage,
};
use crate::{CallError, IceServer, NS_EXTDISCO, Result};

pub const NS_EXTDISCO2: &str = NS_EXTDISCO;
pub const NS_EXTDISCO1: &str = "urn:xmpp:extdisco:1";
pub const DEFAULT_TURN_PORT: u16 = 3478;
pub const DEFAULT_TURNS_PORT: u16 = 5349;
pub const DEFAULT_STUN_PORT: u16 = 3478;
pub const CACHE_SECONDS: u64 = 300;

type HmacSha1 = Hmac<Sha1>;

/// Extended XEP-0215 service entry retaining optional REST secret and expiry timestamp.
#[derive(Debug, Clone)]
pub struct DiscoveredService {
    pub server: IceServer,
    pub secret: Option<String>,
    pub expires_at: Option<u64>,
}

/// Build an XEP-0215 `<services xmlns='urn:xmpp:extdisco:2'/>` IQ payload.
pub fn build_extdisco_request(ns: &str) -> Element {
    Element::new("services", ns)
}

/// Parse an XML string containing `<services xmlns='urn:xmpp:extdisco:2'>...</services>`
/// (or an `<iq>` wrapping `<services>`) into `Vec<IceServer>`.
pub fn parse_services_xml(xml: &str) -> Result<Vec<IceServer>> {
    let elem = crate::jingle::xml_to_element(xml)?;
    if elem.name == "services" {
        return Ok(parse_services(&elem));
    }
    if let Some(services_el) = elem.child("services", "") {
        return Ok(parse_services(services_el));
    }
    Ok(parse_services(&elem))
}

/// Parse a `<services xmlns='urn:xmpp:extdisco:2'>` (or v1) element into `Vec<IceServer>`.
pub fn parse_services(el: &Element) -> Vec<IceServer> {
    parse_services_detailed(el, unix_now_secs())
        .into_iter()
        .map(|d| d.server)
        .collect()
}

/// Parse a `<services/>` element (or an `<iq>` wrapping `<services/>`) into `Vec<DiscoveredService>`, resolving `expires` / `ttl`.
pub fn parse_services_detailed(el: &Element, now_secs: u64) -> Vec<DiscoveredService> {
    let target = if el.name == "services" {
        el
    } else if let Some(services_el) = el.children.iter().find_map(|n| match n {
        Node::Element(c) if c.name == "services" => Some(c),
        _ => None,
    }) {
        services_el
    } else {
        el
    };
    let mut out = Vec::new();
    for node in &target.children {
        let Node::Element(child) = node else {
            continue;
        };
        if child.name != "service" {
            continue;
        }
        let raw_kind = child.attr("type").unwrap_or("").to_ascii_lowercase();
        let (kind, default_transport, default_port) = match raw_kind.as_str() {
            "turns" => ("turns", "tls", DEFAULT_TURNS_PORT),
            "turn" => ("turn", "udp", DEFAULT_TURN_PORT),
            "stuns" => ("stuns", "tls", DEFAULT_TURNS_PORT),
            "stun" => ("stun", "udp", DEFAULT_STUN_PORT),
            _ => continue,
        };
        let host = child.attr("host").unwrap_or("").trim();
        if host.is_empty() {
            continue;
        }
        let port = match child.attr("port") {
            Some(p) if !p.is_empty() => match p.parse::<u16>() {
                Ok(n) => n,
                Err(_) => continue,
            },
            _ => default_port,
        };
        let raw_transport = child
            .attr("transport")
            .unwrap_or(default_transport)
            .to_ascii_lowercase();
        let transport = if raw_kind == "turns" || raw_kind == "stuns" || raw_transport.starts_with("tls") {
            "tls".to_string()
        } else if raw_transport == "tcp" {
            "tcp".to_string()
        } else {
            "udp".to_string()
        };

        let mut expires_at = child.attr("expires").and_then(parse_expiry);
        if expires_at.is_none()
            && let Some(ttl_str) = child.attr("ttl")
                && let Ok(ttl) = ttl_str.parse::<u64>()
                    && ttl > 0 {
                        expires_at = Some(now_secs.saturating_add(ttl));
                    }

        let username = child
            .attr("username")
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let password = child
            .attr("password")
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let secret = child
            .attr("secret")
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        out.push(DiscoveredService {
            server: IceServer {
                kind: kind.to_string(),
                host: host.to_string(),
                port,
                transport,
                username,
                password,
            },
            secret,
            expires_at,
        });
    }
    out
}

/// Parse manual server strings like `"turn:turn.example.org:3478?transport=tcp, stun:stun.example.org"`.
pub fn parse_manual(text: &str, default_kind: &str) -> Vec<IceServer> {
    let mut out = Vec::new();
    for raw_item in text.replace(',', " ").split_whitespace() {
        let item = raw_item.trim();
        if item.is_empty() {
            continue;
        }
        let lower = item.to_ascii_lowercase();
        let (scheme, rest) = if let Some((s, r)) = item.split_once("://") {
            (s.to_ascii_lowercase(), r)
        } else if lower.starts_with("stuns:")
            || lower.starts_with("stun:")
            || lower.starts_with("turns:")
            || lower.starts_with("turn:")
        {
            let (s, r) = item.split_once(':').unwrap_or((default_kind, item));
            (s.to_ascii_lowercase(), r)
        } else {
            (default_kind.to_ascii_lowercase(), item)
        };

        let default_port = match scheme.as_str() {
            "turns" | "stuns" => DEFAULT_TURNS_PORT,
            "stun" => DEFAULT_STUN_PORT,
            _ => DEFAULT_TURN_PORT,
        };
        let (host_port, query) = rest.split_once('?').unwrap_or((rest, ""));
        let host_port = host_port.split('/').next().unwrap_or(host_port);
        let Some((host, port)) = parse_host_port(host_port, default_port) else {
            continue;
        };

        let query_lower = query.to_ascii_lowercase();
        let mut transport = if scheme == "turns" || scheme == "stuns" {
            "tls".to_string()
        } else {
            "udp".to_string()
        };
        for candidate in ["udp", "tcp", "tls"] {
            if query_lower.contains(&format!("transport={candidate}")) {
                transport = candidate.to_string();
            }
        }
        if scheme == "turns" || scheme == "stuns" {
            transport = "tls".to_string();
        }
        let kind = match scheme.as_str() {
            "stun" | "stuns" | "turn" | "turns" => scheme,
            _ => default_kind.to_ascii_lowercase(),
        };

        out.push(IceServer {
            kind,
            host,
            port,
            transport,
            username: None,
            password: None,
        });
    }
    out
}

fn parse_host_port(input: &str, default_port: u16) -> Option<(String, u16)> {
    let s = input.trim();
    if s.is_empty() {
        return None;
    }
    // Strip userinfo if present (user:pass@host:port)
    let hp = s.rsplit_once('@').map(|(_, r)| r).unwrap_or(s);
    if hp.starts_with('[') {
        let end = hp.find(']')?;
        let host = &hp[1..end];
        if host.is_empty() {
            return None;
        }
        let after = &hp[end + 1..];
        let port = if let Some(p) = after.strip_prefix(':') {
            p.parse::<u16>().ok()?
        } else if after.is_empty() {
            default_port
        } else {
            return None;
        };
        return Some((host.to_string(), port));
    }
    if let Some((h, p)) = hp.rsplit_once(':')
        && !h.is_empty() && !h.contains(':') {
            let port = p.parse::<u16>().ok()?;
            return Some((h.to_string(), port));
        }
    Some((hp.to_string(), default_port))
}

/// Generate coturn/eturnal TURN REST API time-limited credentials:
/// `username = "{expiry}:{name}"`, `password = base64(HMAC-SHA1(secret, username))`.
pub fn time_limited_credentials(
    secret: &str,
    ttl_secs: u64,
    name: &str,
    now_secs: Option<u64>,
) -> (String, String) {
    let now = now_secs.unwrap_or_else(unix_now_secs);
    let expiry = now.saturating_add(ttl_secs.max(300));
    let user_part = if name.is_empty() { "ward" } else { name };
    let username = format!("{expiry}:{user_part}");
    let mut mac =
        HmacSha1::new_from_slice(secret.as_bytes()).expect("HMAC-SHA1 accepts any key length");
    mac.update(username.as_bytes());
    let digest = mac.finalize().into_bytes();
    (username, BASE64_STANDARD.encode(digest))
}

/// Resolve credentials for an `IceServer`, falling back to shared secret or static credentials.
pub fn credentials_for(
    server: &IceServer,
    secret: Option<&str>,
    fallback_user: &str,
    fallback_password: &str,
    ttl_secs: u64,
) -> (String, String) {
    if let Some(u) = &server.username
        && !u.is_empty() {
            return (u.clone(), server.password.clone().unwrap_or_default());
        }
    if let Some(sec) = secret.filter(|s| !s.is_empty()) {
        return time_limited_credentials(sec, ttl_secs, fallback_user, None);
    }
    (fallback_user.to_string(), fallback_password.to_string())
}

/// Format an `IceServer` into a standard `stun:` / `turn:` URI.
pub fn server_to_uri(server: &IceServer) -> String {
    let scheme = match server.kind.as_str() {
        "stuns" => "stuns",
        "stun" => "stun",
        "turns" => "turns",
        _ if server.transport == "tls" => "turns",
        _ => "turn",
    };
    if scheme.starts_with("turn") {
        format!(
            "{scheme}:{}:{}?transport={}",
            server.host, server.port, server.transport
        )
    } else {
        format!("{scheme}:{}:{}", server.host, server.port)
    }
}

/// Per-account XEP-0215 service discovery cache and deduplication helper.
#[derive(Debug, Default)]
pub struct TurnCache {
    entries: HashMap<i64, (u64, Vec<DiscoveredService>)>,
}

impl TurnCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self, account_id: Option<i64>) {
        match account_id {
            Some(id) => {
                self.entries.remove(&id);
            }
            None => self.entries.clear(),
        }
    }

    pub fn get_valid(&self, account_id: i64, now_secs: u64) -> Option<Vec<IceServer>> {
        let (expires_at, list) = self.entries.get(&account_id)?;
        if *expires_at > now_secs {
            Some(
                list.iter()
                    .map(|d| {
                        let mut srv = d.server.clone();
                        if matches!(srv.kind.as_str(), "turn" | "turns")
                            && srv.username.as_deref().unwrap_or("").is_empty()
                            && let Some(sec) = d.secret.as_deref().filter(|s| !s.is_empty())
                        {
                            let (u, p) = time_limited_credentials(sec, 3600, "ward", Some(now_secs));
                            srv.username = Some(u);
                            srv.password = Some(p);
                        }
                        srv
                    })
                    .collect(),
            )
        } else {
            None
        }
    }

    pub fn store_from_element(&mut self, account_id: i64, el: &Element, now_secs: u64) -> Vec<IceServer> {
        let detailed = parse_services_detailed(el, now_secs);
        let cache_until = if detailed.is_empty() {
            now_secs + CACHE_SECONDS
        } else {
            let min_exp = detailed
                .iter()
                .filter_map(|d| d.expires_at)
                .min()
                .unwrap_or(now_secs + CACHE_SECONDS);
            (now_secs + CACHE_SECONDS).min(min_exp.saturating_sub(60))
        };
        let servers: Vec<IceServer> = detailed.iter().map(|d| d.server.clone()).collect();
        self.entries.insert(account_id, (cache_until, detailed));
        servers
    }

    /// Combine manual STUN/TURN entries with cached discovered services, deduplicating by `(kind, host, port, transport)`.
    pub fn combined_servers(
        &self,
        account_id: i64,
        manual_stun: &str,
        manual_turn: &str,
        relay_only: bool,
        now_secs: u64,
    ) -> Vec<IceServer> {
        let mut all = parse_manual(manual_stun, "stun");
        all.extend(parse_manual(manual_turn, "turn"));
        if let Some(discovered) = self.get_valid(account_id, now_secs) {
            all.extend(discovered);
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for srv in all {
            if relay_only && (srv.kind == "stun" || srv.kind == "stuns") {
                continue;
            }
            let key = (
                srv.kind.to_ascii_lowercase(),
                srv.host.to_ascii_lowercase(),
                srv.port,
                srv.transport.to_ascii_lowercase(),
            );
            if seen.insert(key) {
                out.push(srv);
            }
        }
        out
    }
}

/// Async TURN UDP relay client wrapper supporting Allocate, CreatePermission, ChannelBind,
/// Refresh, and bidirectional Send/Data/ChannelData packet relaying.
pub struct TurnRelayClient {
    socket: Arc<UdpSocket>,
    server_addr: SocketAddr,
    relay_addr: SocketAddr,
    username: String,
    key: Option<[u8; 16]>,
    realm: String,
    nonce: Vec<u8>,
    lifetime: u32,
    allocated_at: Instant,
    permissions: HashMap<IpAddr, Instant>,
    channels: HashMap<SocketAddr, u16>,
    channel_peers: HashMap<u16, SocketAddr>,
    next_channel: u16,
}

impl TurnRelayClient {
    /// Connect to a TURN server over UDP and establish an allocation.
    pub async fn connect(server: &IceServer) -> Result<Self> {
        Self::connect_with_timeout(server, Duration::from_secs(5)).await
    }

    /// Connect to a TURN server over UDP with an explicit request timeout.
    pub async fn connect_with_timeout(server: &IceServer, req_timeout: Duration) -> Result<Self> {
        let server_addr = stun::resolve_server_addr(server).await?;
        let bind_addr: SocketAddr = if server_addr.is_ipv6() {
            "[::]:0".parse().expect("valid v6 unspecified")
        } else {
            "0.0.0.0:0".parse().expect("valid v4 unspecified")
        };
        let socket = Arc::new(UdpSocket::bind(bind_addr).await?);

        // Step 1: Unauthenticated Allocate (either succeeds directly or returns 401 realm+nonce)
        let txid1 = stun::random_txid();
        let pkt1 = stun::allocate_request(txid1, None, None, None, None).encode(None, false);
        let first =
            stun::exchange_on_udp_socket(&socket, server_addr, &pkt1, &txid1, req_timeout).await?;

        if first.msg_type == ALLOCATE_SUCCESS {
            let relay_addr = first
                .xor_relayed_address()
                .ok_or_else(|| CallError::Ice("TURN Allocate missing XOR-RELAYED-ADDRESS".into()))?;
            let lifetime = first.lifetime().unwrap_or(600);
            return Ok(Self {
                socket,
                server_addr,
                relay_addr,
                username: String::new(),
                key: None,
                realm: String::new(),
                nonce: Vec::new(),
                lifetime,
                allocated_at: Instant::now(),
                permissions: HashMap::new(),
                channels: HashMap::new(),
                channel_peers: HashMap::new(),
                next_channel: 0x4000,
            });
        }

        if first.msg_type != ALLOCATE_ERROR {
            return Err(CallError::Ice("unexpected TURN Allocate response".into()));
        }

        let realm = first.text(ATTR_REALM).unwrap_or_default();
        let mut nonce = first.first(ATTR_NONCE).unwrap_or(&[]).to_vec();
        if realm.is_empty() || nonce.is_empty() {
            return Err(CallError::Ice(
                "TURN server rejected Allocate without realm/nonce".into(),
            ));
        }

        let username = server.username.clone().unwrap_or_default();
        let password = server.password.clone().unwrap_or_default();
        if username.is_empty() {
            return Err(CallError::Ice(
                "TURN server requires credentials, none provided".into(),
            ));
        }
        let key = stun::long_term_key(&username, &realm, &password);

        // Step 2: Authenticated Allocate (with one 438 stale-nonce retry)
        let txid2 = stun::random_txid();
        let pkt2 = stun::allocate_request(txid2, Some(&username), Some(&realm), Some(&nonce), None)
            .encode(Some(&key), false);
        let mut second =
            stun::exchange_on_udp_socket(&socket, server_addr, &pkt2, &txid2, req_timeout).await?;

        if second.msg_type != ALLOCATE_SUCCESS
            && let Some((438, _)) = second.error_code() {
                if let Some(fresh) = second.first(ATTR_NONCE) {
                    nonce = fresh.to_vec();
                }
                let txid3 = stun::random_txid();
                let pkt3 = stun::allocate_request(
                    txid3,
                    Some(&username),
                    Some(&realm),
                    Some(&nonce),
                    None,
                )
                .encode(Some(&key), false);
                second = stun::exchange_on_udp_socket(
                    &socket,
                    server_addr,
                    &pkt3,
                    &txid3,
                    req_timeout,
                )
                .await?;
            }

        if second.msg_type != ALLOCATE_SUCCESS {
            let (code, reason) = second.error_code().unwrap_or((0, String::new()));
            return Err(CallError::Ice(format!(
                "TURN Allocate failed ({code}): {reason}"
            )));
        }

        let relay_addr = second
            .xor_relayed_address()
            .ok_or_else(|| CallError::Ice("TURN Allocate missing XOR-RELAYED-ADDRESS".into()))?;
        let lifetime = second.lifetime().unwrap_or(600);

        Ok(Self {
            socket,
            server_addr,
            relay_addr,
            username,
            key: Some(key),
            realm,
            nonce,
            lifetime,
            allocated_at: Instant::now(),
            permissions: HashMap::new(),
            channels: HashMap::new(),
            channel_peers: HashMap::new(),
            next_channel: 0x4000,
        })
    }

    pub fn relay_addr(&self) -> SocketAddr {
        self.relay_addr
    }

    pub fn local_addr(&self) -> Result<SocketAddr> {
        Ok(self.socket.local_addr()?)
    }

    pub fn lifetime(&self) -> u32 {
        self.lifetime
    }

    /// Install or refresh a TURN permission for `peer`'s IP address (with 438 stale-nonce retry).
    pub async fn create_permission(&mut self, peer: SocketAddr) -> Result<()> {
        for attempt in 0..2 {
            let txid = stun::random_txid();
            let req = stun::create_permission_request(
                txid,
                peer,
                (!self.username.is_empty()).then_some(self.username.as_str()),
                (!self.realm.is_empty()).then_some(self.realm.as_str()),
                (!self.nonce.is_empty()).then_some(self.nonce.as_slice()),
            );
            let wire = req.encode(self.key.as_ref().map(|k| &k[..]), false);
            let resp = stun::exchange_on_udp_socket(
                &self.socket,
                self.server_addr,
                &wire,
                &txid,
                Duration::from_secs(5),
            )
            .await?;
            if resp.msg_type == CREATE_PERMISSION_SUCCESS {
                self.permissions.insert(peer.ip(), Instant::now());
                return Ok(());
            }
            let (code, reason) = resp.error_code().unwrap_or((0, String::new()));
            if code == 438 && attempt == 0 && let Some(fresh) = resp.first(ATTR_NONCE) {
                self.nonce = fresh.to_vec();
                continue;
            }
            return Err(CallError::Ice(format!(
                "TURN CreatePermission failed ({code}): {reason}"
            )));
        }
        Err(CallError::Ice("TURN CreatePermission failed after retry".into()))
    }

    /// Bind a TURN channel number (`0x4000..=0x7FFE`) to `peer`.
    pub async fn channel_bind(&mut self, peer: SocketAddr) -> Result<u16> {
        if let Some(&ch) = self.channels.get(&peer) {
            return Ok(ch);
        }
        let channel = self.next_channel;
        if self.next_channel >= 0x7FFE {
            self.next_channel = 0x4000;
        } else {
            self.next_channel += 1;
        }
        for attempt in 0..2 {
            let txid = stun::random_txid();
            let req = stun::channel_bind_request(
                txid,
                channel,
                peer,
                (!self.username.is_empty()).then_some(self.username.as_str()),
                (!self.realm.is_empty()).then_some(self.realm.as_str()),
                (!self.nonce.is_empty()).then_some(self.nonce.as_slice()),
            );
            let wire = req.encode(self.key.as_ref().map(|k| &k[..]), false);
            let resp = stun::exchange_on_udp_socket(
                &self.socket,
                self.server_addr,
                &wire,
                &txid,
                Duration::from_secs(5),
            )
            .await?;
            if resp.msg_type == CHANNEL_BIND_SUCCESS {
                self.channels.insert(peer, channel);
                self.channel_peers.insert(channel, peer);
                self.permissions.insert(peer.ip(), Instant::now());
                return Ok(channel);
            }
            let (code, reason) = resp.error_code().unwrap_or((0, String::new()));
            if code == 438 && attempt == 0 && let Some(fresh) = resp.first(ATTR_NONCE) {
                self.nonce = fresh.to_vec();
                continue;
            }
            return Err(CallError::Ice(format!(
                "TURN ChannelBind failed ({code}): {reason}"
            )));
        }
        Err(CallError::Ice("TURN ChannelBind failed after retry".into()))
    }

    /// Refresh the allocation with `lifetime` seconds (`0` deallocates).
    pub async fn refresh(&mut self, lifetime: u32) -> Result<u32> {
        for attempt in 0..2 {
            let txid = stun::random_txid();
            let req = stun::refresh_request(
                txid,
                lifetime,
                (!self.username.is_empty()).then_some(self.username.as_str()),
                (!self.realm.is_empty()).then_some(self.realm.as_str()),
                (!self.nonce.is_empty()).then_some(self.nonce.as_slice()),
            );
            let wire = req.encode(self.key.as_ref().map(|k| &k[..]), false);
            let resp = stun::exchange_on_udp_socket(
                &self.socket,
                self.server_addr,
                &wire,
                &txid,
                Duration::from_secs(5),
            )
            .await?;
            if resp.msg_type == REFRESH_SUCCESS {
                let new_lifetime = resp.lifetime().unwrap_or(lifetime);
                self.lifetime = new_lifetime;
                self.allocated_at = Instant::now();
                return Ok(new_lifetime);
            }
            let (code, reason) = resp.error_code().unwrap_or((0, String::new()));
            if code == 438 && attempt == 0 && let Some(fresh) = resp.first(ATTR_NONCE) {
                self.nonce = fresh.to_vec();
                continue;
            }
            return Err(CallError::Ice(format!(
                "TURN Refresh failed ({code}): {reason}"
            )));
        }
        Err(CallError::Ice("TURN Refresh failed after retry".into()))
    }

    /// Refresh the TURN allocation if more than 75% of its lifetime has elapsed.
    pub async fn maybe_refresh(&mut self) -> Result<()> {
        let ttl = u64::from(self.lifetime).max(60);
        let refresh_after = Duration::from_secs((ttl * 3) / 4);
        if self.allocated_at.elapsed() >= refresh_after {
            let target = self.lifetime.max(300);
            let _ = self.refresh(target).await?;
        }
        Ok(())
    }

    /// Deallocate the TURN relay session (`Refresh` with lifetime 0).
    pub async fn deallocate(&mut self) -> Result<()> {
        let _ = self.refresh(0).await?;
        Ok(())
    }

    /// Relay `data` to `peer` (uses ChannelData if bound, otherwise Send Indication after creating/refreshing permission).
    pub async fn send_to(&mut self, peer: SocketAddr, data: &[u8]) -> Result<()> {
        if let Some(&ch) = self.channels.get(&peer) {
            let frame = stun::encode_channel_data(ch, data);
            self.socket.send_to(&frame, self.server_addr).await?;
            return Ok(());
        }
        // RFC 5766 §8 permissions expire after 300s; refresh proactively at 240s.
        let need_perm = self
            .permissions
            .get(&peer.ip())
            .is_none_or(|ts| ts.elapsed() >= Duration::from_secs(240));
        if need_perm {
            self.create_permission(peer).await?;
        }
        let ind = stun::send_indication(peer, data).encode(None, false);
        self.socket.send_to(&ind, self.server_addr).await?;
        Ok(())
    }

    /// Receive a relayed packet from the TURN server (decoding ChannelData or STUN Data Indication).
    pub async fn recv_from(&self, out_buf: &mut [u8]) -> Result<(usize, SocketAddr)> {
        let mut raw = vec![0u8; out_buf.len().max(2048) + 128];
        loop {
            let (n, _from) = self.socket.recv_from(&mut raw).await?;
            let slice = &raw[..n];
            if let Some((ch, payload)) = stun::decode_channel_data(slice)
                && let Some(&peer) = self.channel_peers.get(&ch) {
                    let copy_len = payload.len().min(out_buf.len());
                    out_buf[..copy_len].copy_from_slice(&payload[..copy_len]);
                    return Ok((copy_len, peer));
                }
            if let Ok(msg) = StunMessage::decode(slice)
                && msg.msg_type == DATA_INDICATION
                    && let (Some(peer), Some(data)) =
                        (msg.xor_peer_address(), msg.first(ATTR_DATA))
                    {
                        let copy_len = data.len().min(out_buf.len());
                        out_buf[..copy_len].copy_from_slice(&data[..copy_len]);
                        return Ok((copy_len, peer));
                    }
        }
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parse an ISO-8601 UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`) or unix epoch seconds string.
fn parse_expiry(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if s.is_empty() {
        return None;
    }
    if let Ok(n) = s.parse::<u64>() {
        return Some(n);
    }
    // Parse RFC 3339 / ISO-8601 `YYYY-MM-DDTHH:MM:SSZ`
    let s = s.strip_suffix('Z').unwrap_or(s);
    let (date, time_part) = s.split_once('T')?;
    let mut dparts = date.split('-');
    let year: i64 = dparts.next()?.parse().ok()?;
    let month: i64 = dparts.next()?.parse().ok()?;
    let day: i64 = dparts.next()?.parse().ok()?;
    let time_clean = time_part.split(['.', '+', '-']).next()?;
    let mut tparts = time_clean.split(':');
    let hour: i64 = tparts.next()?.parse().ok()?;
    let min: i64 = tparts.next()?.parse().ok()?;
    let sec: i64 = tparts.next()?.parse().ok()?;
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Howard Hinnant's civil-from-days inverse (days since 1970-01-01)
    let y = year - i64::from(month <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    let ts = days * 86_400 + hour * 3600 + min * 60 + sec;
    u64::try_from(ts).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stun::{ATTR_ERROR_CODE, ATTR_LIFETIME, ATTR_XOR_RELAYED_ADDRESS};

    #[test]
    fn parse_xep0215_services_xml() {
        let xml = r#"
        <services xmlns='urn:xmpp:extdisco:2'>
          <service type='stun' host='stun.example.org' port='3478' transport='udp'/>
          <service type='turn' host='turn.example.org' port='3478' transport='udp' username='u1' password='p1' ttl='3600'/>
          <service type='turns' host='turn.example.org' port='5349' username='u2' password='p2' expires='2030-01-01T00:00:00Z'/>
        </services>"#;
        let servers = parse_services_xml(xml).unwrap();
        assert_eq!(servers.len(), 3);

        assert_eq!(servers[0].kind, "stun");
        assert_eq!(servers[0].host, "stun.example.org");
        assert_eq!(servers[0].port, 3478);
        assert_eq!(servers[0].transport, "udp");

        assert_eq!(servers[1].kind, "turn");
        assert_eq!(servers[1].username.as_deref(), Some("u1"));
        assert_eq!(servers[1].password.as_deref(), Some("p1"));

        assert_eq!(servers[2].kind, "turns");
        assert_eq!(servers[2].port, 5349);
        assert_eq!(servers[2].transport, "tls");
    }

    #[test]
    fn parse_manual_and_time_limited_creds() {
        let list = parse_manual(
            "turn:relay.example.com:3478?transport=tcp, turns:relay.example.com, stun.l.google.com:19302",
            "turn",
        );
        assert_eq!(list.len(), 3);
        assert_eq!(list[0].kind, "turn");
        assert_eq!(list[0].transport, "tcp");
        assert_eq!(list[1].kind, "turns");
        assert_eq!(list[1].port, 5349);
        assert_eq!(list[1].transport, "tls");
        assert_eq!(list[2].kind, "turn");
        assert_eq!(list[2].port, 19302);

        let (user, pass) = time_limited_credentials("shared-secret", 600, "alice", Some(1_700_000_000));
        assert_eq!(user, "1700000600:alice");
        assert!(!pass.is_empty());
        // Verify HMAC-SHA1 deterministic output
        let (user2, pass2) = time_limited_credentials("shared-secret", 600, "alice", Some(1_700_000_000));
        assert_eq!(user, user2);
        assert_eq!(pass, pass2);
    }

    #[tokio::test]
    async fn turn_relay_client_allocate_permission_channel_loopback() {
        let server_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server_addr = server_sock.local_addr().unwrap();
        let relay_addr: SocketAddr = "127.0.0.1:49152".parse().unwrap();
        let peer_addr: SocketAddr = "127.0.0.1:50000".parse().unwrap();

        let task = tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let realm = "ward.test";
            let nonce = b"nonce42";
            let key = stun::long_term_key("alice", realm, "secret");

            // 1. Unauthenticated Allocate -> 401
            let (n, cli) = server_sock.recv_from(&mut buf).await.unwrap();
            let m1 = StunMessage::decode(&buf[..n]).unwrap();
            assert_eq!(m1.msg_type, stun::ALLOCATE_REQUEST);
            let mut err = StunMessage::new(ALLOCATE_ERROR, m1.txid);
            err.push_attr(ATTR_ERROR_CODE, vec![0, 0, 4, 1]);
            err.push_attr(ATTR_REALM, realm.as_bytes().to_vec());
            err.push_attr(ATTR_NONCE, nonce.to_vec());
            server_sock.send_to(&err.encode(None, false), cli).await.unwrap();

            // 2. Authenticated Allocate -> Success
            let (n, cli) = server_sock.recv_from(&mut buf).await.unwrap();
            assert!(stun::verify_message_integrity(&buf[..n], &key));
            let m2 = StunMessage::decode(&buf[..n]).unwrap();
            let mut ok2 = StunMessage::new(ALLOCATE_SUCCESS, m2.txid);
            ok2.push_attr(
                ATTR_XOR_RELAYED_ADDRESS,
                stun::encode_xor_address(relay_addr, &m2.txid),
            );
            ok2.push_attr(ATTR_LIFETIME, 600u32.to_be_bytes().to_vec());
            server_sock.send_to(&ok2.encode(Some(&key), false), cli).await.unwrap();

            // 3. ChannelBind -> Success
            let (n, cli) = server_sock.recv_from(&mut buf).await.unwrap();
            assert!(stun::verify_message_integrity(&buf[..n], &key));
            let m3 = StunMessage::decode(&buf[..n]).unwrap();
            assert_eq!(m3.msg_type, stun::CHANNEL_BIND_REQUEST);
            let ok3 = StunMessage::new(CHANNEL_BIND_SUCCESS, m3.txid);
            server_sock.send_to(&ok3.encode(Some(&key), false), cli).await.unwrap();

            // 4. Receive ChannelData and echo it back via Data Indication
            let (n, cli) = server_sock.recv_from(&mut buf).await.unwrap();
            let (ch, payload) = stun::decode_channel_data(&buf[..n]).unwrap();
            assert_eq!(ch, 0x4000);
            assert_eq!(payload, b"hello-turn");

            let txid = stun::random_txid();
            let mut ind = StunMessage::new(DATA_INDICATION, txid);
            ind.push_attr(
                stun::ATTR_XOR_PEER_ADDRESS,
                stun::encode_xor_address(peer_addr, &txid),
            );
            ind.push_attr(ATTR_DATA, payload.to_vec());
            server_sock.send_to(&ind.encode(None, false), cli).await.unwrap();
        });

        let srv = IceServer {
            kind: "turn".into(),
            host: server_addr.ip().to_string(),
            port: server_addr.port(),
            transport: "udp".into(),
            username: Some("alice".into()),
            password: Some("secret".into()),
        };
        let mut client = TurnRelayClient::connect(&srv).await.unwrap();
        assert_eq!(client.relay_addr(), relay_addr);
        assert_eq!(client.lifetime(), 600);

        let ch = client.channel_bind(peer_addr).await.unwrap();
        assert_eq!(ch, 0x4000);
        client.send_to(peer_addr, b"hello-turn").await.unwrap();

        let mut recv_buf = [0u8; 256];
        let (n, from_peer) = client.recv_from(&mut recv_buf).await.unwrap();
        assert_eq!(from_peer, peer_addr);
        assert_eq!(&recv_buf[..n], b"hello-turn");

        task.await.unwrap();
    }

    #[test]
    fn turn_cache_dedup_expiry_and_relay_only() {
        let mut cache = TurnCache::new();
        let xml = r#"
        <services xmlns='urn:xmpp:extdisco:2'>
          <service type='stun' host='stun.example.org' port='3478'/>
          <service type='turn' host='turn.example.org' port='3478' transport='udp' ttl='200'/>
        </services>"#;
        let el = crate::jingle::xml_to_element(xml).unwrap();
        let stored = cache.store_from_element(1, &el, 1_000);
        assert_eq!(stored.len(), 2);

        // Cache valid at t=1050 (min_exp - 60 = 1140)
        let combined = cache.combined_servers(
            1,
            "stun.example.org:3478",
            "turn:turn.example.org:3478?transport=udp",
            false,
            1_050,
        );
        assert_eq!(combined.len(), 2);

        // relay_only drops STUN servers
        let relay_only = cache.combined_servers(
            1,
            "stun.example.org:3478",
            "turn:turn.example.org:3478?transport=udp",
            true,
            1_050,
        );
        assert_eq!(relay_only.len(), 1);
        assert_eq!(relay_only[0].kind, "turn");

        // Expired at t=1200
        assert!(cache.get_valid(1, 1_200).is_none());
    }
}
