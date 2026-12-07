//! SOCKS5 (with remote DNS for `.onion`) and HTTP CONNECT proxy dialing.

use std::net::IpAddr;
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use crate::{Result, XmppError};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxyKind {
    Socks5,
    Http,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyConfig {
    pub kind: ProxyKind,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub password: String,
}

impl ProxyConfig {
    pub fn tor() -> Self {
        Self {
            kind: ProxyKind::Socks5,
            host: "127.0.0.1".to_string(),
            port: 9050,
            user: String::new(),
            password: String::new(),
        }
    }

    /// Parse a proxy URL (`socks5://[user:pass@]host[:port]`, `socks5h://...`, `http://...`, or `"tor"`).
    pub fn from_url(raw: &str) -> Result<Self> {
        let s = raw.trim();
        if s.eq_ignore_ascii_case("tor") {
            return Ok(Self::tor());
        }
        let (scheme, rest) = s
            .split_once("://")
            .ok_or_else(|| XmppError::Io(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid proxy URL")))?;

        let kind = match scheme.to_ascii_lowercase().as_str() {
            "socks" | "socks5" | "socks5h" => ProxyKind::Socks5,
            "http" | "https" => ProxyKind::Http,
            other => {
                return Err(XmppError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("unsupported proxy scheme: {other}"),
                )));
            }
        };

        let authority = rest.trim_end_matches('/');
        let (auth_part, hostport) = match authority.rsplit_once('@') {
            Some((a, hp)) => (Some(a), hp),
            None => (None, authority),
        };
        let (user, password) = match auth_part {
            Some(a) => match a.split_once(':') {
                Some((u, p)) => (pct_decode(u), pct_decode(p)),
                None => (pct_decode(a), String::new()),
            },
            None => (String::new(), String::new()),
        };

        let (host, port) = split_host_port(hostport, match kind {
            ProxyKind::Socks5 => 1080,
            ProxyKind::Http => 8080,
        })?;

        Ok(Self {
            kind,
            host,
            port,
            user,
            password,
        })
    }
}

fn pct_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len()
            && let Ok(hex_str) = std::str::from_utf8(&bytes[i + 1..i + 3])
                && let Ok(val) = u8::from_str_radix(hex_str, 16) {
                    out.push(val);
                    i += 3;
                    continue;
                }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn split_host_port(hostport: &str, default_port: u16) -> Result<(String, u16)> {
    if let Some(stripped) = hostport.strip_prefix('[')
        && let Some((h, rest)) = stripped.split_once(']') {
            let port = if let Some(p) = rest.strip_prefix(':') {
                p.parse::<u16>().map_err(|_| {
                    XmppError::Io(std::io::Error::new(
                        std::io::ErrorKind::InvalidInput,
                        "invalid proxy port",
                    ))
                })?
            } else {
                default_port
            };
            return Ok((h.to_string(), port));
        }
    if let Some((h, p)) = hostport.rsplit_once(':')
        && !h.is_empty() && !h.contains(':') {
            let port = p.parse::<u16>().map_err(|_| {
                XmppError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "invalid proxy port",
                ))
            })?;
            return Ok((h.to_string(), port));
        }
    if hostport.is_empty() {
        return Err(XmppError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "empty proxy host",
        )));
    }
    Ok((hostport.to_string(), default_port))
}

/// Build a SOCKS5 CONNECT request packet (RFC 1928) with remote DNS for hostnames.
pub fn encode_socks5_request(host: &str, port: u16) -> Result<Vec<u8>> {
    let mut out = Vec::with_capacity(7 + host.len());
    out.extend_from_slice(&[0x05, 0x01, 0x00]);
    if let Ok(ip) = host.parse::<IpAddr>() {
        match ip {
            IpAddr::V4(v4) => {
                out.push(0x01);
                out.extend_from_slice(&v4.octets());
            }
            IpAddr::V6(v6) => {
                out.push(0x04);
                out.extend_from_slice(&v6.octets());
            }
        }
    } else {
        let host_bytes = host.as_bytes();
        if host_bytes.is_empty() || host_bytes.len() > 255 {
            return Err(XmppError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "invalid host length for SOCKS5",
            )));
        }
        out.push(0x03);
        out.push(host_bytes.len() as u8);
        out.extend_from_slice(host_bytes);
    }
    out.extend_from_slice(&port.to_be_bytes());
    Ok(out)
}

/// Build an HTTP CONNECT request payload.
pub fn encode_http_connect(host: &str, port: u16, proxy: &ProxyConfig) -> Result<Vec<u8>> {
    if host.chars().any(|c| matches!(c, '\r' | '\n' | ' ' | '\t')) {
        return Err(XmppError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "invalid proxy target host",
        )));
    }
    let mut req = format!("CONNECT {host}:{port} HTTP/1.1\r\nHost: {host}:{port}\r\n");
    if !proxy.user.is_empty() {
        let creds = format!("{}:{}", proxy.user, proxy.password);
        let b64 = BASE64.encode(creds.as_bytes());
        req.push_str(&format!("Proxy-Authorization: Basic {b64}\r\n"));
    }
    req.push_str("\r\n");
    Ok(req.into_bytes())
}

fn socks5_error_msg(code: u8) -> &'static str {
    match code {
        1 => "general failure",
        2 => "not allowed by ruleset",
        3 => "network unreachable",
        4 => "host unreachable",
        5 => "connection refused",
        6 => "TTL expired",
        7 => "command not supported",
        8 => "address type not supported",
        _ => "unknown SOCKS5 error",
    }
}

/// Dial `target_host:target_port`, optionally tunneling through `proxy`.
pub async fn dial(
    target_host: &str,
    target_port: u16,
    proxy: Option<&ProxyConfig>,
    timeout: Duration,
) -> Result<TcpStream> {
    match proxy {
        Some(p) => dial_through_proxy(p, target_host, target_port, timeout).await,
        None => {
            let stream = tokio::time::timeout(
                timeout,
                TcpStream::connect((target_host, target_port)),
            )
            .await
            .map_err(|_| XmppError::Timeout)??;
            Ok(stream)
        }
    }
}

/// Dial `target_host:target_port` through a SOCKS5 or HTTP CONNECT proxy.
pub async fn dial_through_proxy(
    proxy: &ProxyConfig,
    target_host: &str,
    target_port: u16,
    timeout: Duration,
) -> Result<TcpStream> {
    tokio::time::timeout(timeout, async {
        let mut stream = TcpStream::connect((proxy.host.as_str(), proxy.port)).await?;
        match proxy.kind {
            ProxyKind::Socks5 => {
                socks5_handshake(&mut stream, proxy, target_host, target_port).await?;
            }
            ProxyKind::Http => {
                http_connect_handshake(&mut stream, proxy, target_host, target_port).await?;
            }
        }
        Ok(stream)
    })
    .await
    .map_err(|_| XmppError::Timeout)?
}

async fn socks5_handshake(
    stream: &mut TcpStream,
    proxy: &ProxyConfig,
    target_host: &str,
    target_port: u16,
) -> Result<()> {
    let methods: &[u8] = if proxy.user.is_empty() {
        &[0x05, 0x01, 0x00]
    } else {
        &[0x05, 0x02, 0x00, 0x02]
    };
    stream.write_all(methods).await?;

    let mut greeting_resp = [0u8; 2];
    stream.read_exact(&mut greeting_resp).await?;
    if greeting_resp[0] != 0x05 || greeting_resp[1] == 0xFF {
        return Err(proxy_err("the SOCKS5 proxy refused our authentication methods"));
    }

    if greeting_resp[1] == 0x02 {
        let u = proxy.user.as_bytes();
        let p = proxy.password.as_bytes();
        if u.len() > 255 || p.len() > 255 {
            return Err(proxy_err("SOCKS5 username or password exceeds 255 bytes"));
        }
        let mut auth = Vec::with_capacity(3 + u.len() + p.len());
        auth.push(0x01);
        auth.push(u.len() as u8);
        auth.extend_from_slice(u);
        auth.push(p.len() as u8);
        auth.extend_from_slice(p);
        stream.write_all(&auth).await?;

        let mut auth_resp = [0u8; 2];
        stream.read_exact(&mut auth_resp).await?;
        if auth_resp[1] != 0x00 {
            return Err(proxy_err("SOCKS5 proxy rejected username/password"));
        }
    } else if greeting_resp[1] != 0x00 {
        return Err(proxy_err("SOCKS5 proxy selected unsupported auth method"));
    }

    let req = encode_socks5_request(target_host, target_port)?;
    stream.write_all(&req).await?;

    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    if head[1] != 0x00 {
        return Err(proxy_err(&format!(
            "SOCKS5 error {}: {}",
            head[1],
            socks5_error_msg(head[1])
        )));
    }

    match head[3] {
        0x01 => {
            let mut rest = [0u8; 6];
            stream.read_exact(&mut rest).await?;
        }
        0x04 => {
            let mut rest = [0u8; 18];
            stream.read_exact(&mut rest).await?;
        }
        0x03 => {
            let mut len_buf = [0u8; 1];
            stream.read_exact(&mut len_buf).await?;
            let mut rest = vec![0u8; usize::from(len_buf[0]) + 2];
            stream.read_exact(&mut rest).await?;
        }
        other => {
            return Err(proxy_err(&format!("SOCKS5 invalid address type {other}")));
        }
    }
    Ok(())
}

async fn http_connect_handshake(
    stream: &mut TcpStream,
    proxy: &ProxyConfig,
    target_host: &str,
    target_port: u16,
) -> Result<()> {
    let req = encode_http_connect(target_host, target_port, proxy)?;
    stream.write_all(&req).await?;

    // Read 1 byte at a time up to `\r\n\r\n` so post-CONNECT bytes remain in the TCP stream.
    let mut buf = Vec::with_capacity(512);
    let mut byte = [0u8; 1];
    loop {
        let n = stream.read(&mut byte).await?;
        if n == 0 {
            return Err(proxy_err("HTTP proxy closed the connection"));
        }
        buf.push(byte[0]);
        if buf.ends_with(b"\r\n\r\n") {
            break;
        }
        if buf.len() > 16 * 1024 {
            return Err(proxy_err("HTTP proxy response headers exceeded 16 KiB"));
        }
    }

    let head_str = String::from_utf8_lossy(&buf[..buf.len().saturating_sub(4)]);
    let status_line = head_str.lines().next().unwrap_or("");
    let code = status_line.split_whitespace().nth(1).unwrap_or("");
    if code != "200" {
        return Err(proxy_err(&format!("HTTP proxy rejected CONNECT: {status_line}")));
    }
    Ok(())
}

fn proxy_err(msg: &str) -> XmppError {
    XmppError::Io(std::io::Error::new(std::io::ErrorKind::ConnectionRefused, msg))
}
