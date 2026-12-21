//! In-Band Registration (XEP-0077), Pre-Authenticated Roster/Account Invites
//! (XEP-0401 / XEP-0379), and XMPP Providers list parsing.

use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;

use crate::client::{XmppClient, DEFAULT_CONNECT_TIMEOUT};
use crate::forms::{self, DataForm, Field, FormKind};
use crate::proxy::{self, ProxyConfig};
use crate::resolver::{self, Candidate, TlsMode};
use crate::stanzas::parse_error;
use crate::xml::{Element, StreamFrame, StreamFramer};
use crate::{Result, XmppError, NS_CLIENT, NS_REGISTER, NS_STREAM, NS_TLS};

pub const NS_PARS: &str = "urn:xmpp:pars:0";
pub const NS_IBR_FEATURE: &str = "http://jabber.org/features/iq-register";
pub const NS_OOB: &str = "jabber:x:oob";
pub const PROVIDERS_URL: &str = "https://data.xmpp.net/providers/v2/providers-Ds.json";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistrationForm {
    pub domain: String,
    pub form: Option<DataForm>,
    pub legacy_fields: Vec<String>,
    pub instructions: String,
    pub redirect_url: String,
    pub registered: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Provider {
    pub domain: String,
    pub free: Option<bool>,
    pub in_band: Option<bool>,
    pub upload_mb: Option<u64>,
    pub archive_days: Option<u64>,
    pub locations: Vec<String>,
    pub web_signup: String,
    pub category: String,
}

pub fn parse_query(domain: &str, res: &Element) -> RegistrationForm {
    let mut out = RegistrationForm {
        domain: domain.to_string(),
        form: None,
        legacy_fields: Vec::new(),
        instructions: String::new(),
        redirect_url: String::new(),
        registered: false,
    };
    let Some(q) = res.child("query", NS_REGISTER) else {
        return out;
    };
    out.registered = q.child("registered", NS_REGISTER).is_some();
    out.instructions = q.child_text("instructions", NS_REGISTER).unwrap_or_default();
    out.form = forms::find(q, Some(res));
    if let Some(oob) = q.child("x", NS_OOB) {
        out.redirect_url = oob.child_text("url", NS_OOB).unwrap_or_default();
    }
    for name in ["username", "password", "email", "name", "nick"] {
        if q.child(name, NS_REGISTER).is_some() {
            out.legacy_fields.push(name.to_string());
        }
    }
    out
}

pub fn build_preauth(token: &str) -> Element {
    Element::new("preauth", NS_PARS).with_attr("token", token)
}

pub fn build_register_query(
    username: &str,
    password: &str,
    form: Option<&DataForm>,
    legacy_extra: &[(&str, &str)],
) -> Element {
    let mut q = Element::new("query", NS_REGISTER);
    if let Some(src_form) = form.filter(|f| !f.fields.is_empty()) {
        let mut f = DataForm {
            kind: FormKind::Submit,
            fields: src_form
                .fields
                .iter()
                .map(|x| Field {
                    var: x.var.clone(),
                    field_type: x.field_type,
                    values: x.values.clone(),
                    ..Default::default()
                })
                .collect(),
            ..Default::default()
        };
        if f.get("username").is_some() || src_form.form_type() == NS_REGISTER {
            f.set("username", username);
        }
        if f.get("password").is_some() || src_form.form_type() == NS_REGISTER {
            f.set("password", password);
        }
        q.add_child(forms::to_element(&f, FormKind::Submit, false));
    } else {
        q.add_child(Element::new("username", NS_REGISTER).with_text(username));
        q.add_child(Element::new("password", NS_REGISTER).with_text(password));
        for (k, v) in legacy_extra {
            q.add_child(Element::new(*k, NS_REGISTER).with_text(*v));
        }
    }
    q
}

pub fn build_change_password(username: &str, new_password: &str) -> Element {
    let mut q = Element::new("query", NS_REGISTER);
    q.add_child(Element::new("username", NS_REGISTER).with_text(username));
    q.add_child(Element::new("password", NS_REGISTER).with_text(new_password));
    q
}

pub fn build_delete_account() -> Element {
    let mut q = Element::new("query", NS_REGISTER);
    q.add_child(Element::new("remove", NS_REGISTER));
    q
}

pub async fn change_password(
    client: &XmppClient,
    new_password: &str,
    timeout: Duration,
) -> Result<()> {
    let bound = client.bound_jid().await;
    let username = bound.local().unwrap_or("");
    let domain = bound.domain();
    client
        .iq(
            "set",
            Some(domain),
            build_change_password(username, new_password),
            timeout,
        )
        .await?;
    Ok(())
}

pub async fn delete_account(client: &XmppClient, timeout: Duration) -> Result<()> {
    let bound = client.bound_jid().await;
    let domain = bound.domain();
    let _ = client
        .iq("set", Some(domain), build_delete_account(), timeout)
        .await;
    Ok(())
}

/// Options for standalone unauthenticated IBR stream connections.
#[derive(Debug, Clone, Default)]
pub struct RegisterOptions {
    pub host_override: Option<String>,
    pub port_override: Option<u16>,
    pub tls_mode: TlsMode,
    pub proxy: Option<ProxyConfig>,
}

enum RegStream {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl AsyncRead for RegStream {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for RegStream {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => std::pin::Pin::new(s).poll_flush(cx),
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => std::pin::Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

struct BareStream {
    domain: String,
    stream: RegStream,
    framer: StreamFramer,
    seq: u64,
}

impl BareStream {
    async fn open(domain: &str, opts: &RegisterOptions) -> Result<Self> {
        let cands = if opts.proxy.is_some() && opts.host_override.is_none() {
            // Avoid leaking DNS queries outside the proxy when proxying without host override.
            match opts.tls_mode {
                TlsMode::Direct => vec![Candidate {
                    host: domain.to_string(),
                    port: opts.port_override.unwrap_or(5223),
                    direct_tls: true,
                }],
                TlsMode::StartTls => vec![Candidate {
                    host: domain.to_string(),
                    port: opts.port_override.unwrap_or(5222),
                    direct_tls: false,
                }],
                TlsMode::Auto => vec![
                    Candidate {
                        host: domain.to_string(),
                        port: opts.port_override.unwrap_or(5222),
                        direct_tls: false,
                    },
                    Candidate {
                        host: domain.to_string(),
                        port: opts.port_override.unwrap_or(5223),
                        direct_tls: true,
                    },
                ],
            }
        } else {
            resolver::candidates(
                domain,
                opts.host_override.as_deref(),
                opts.port_override,
                opts.tls_mode,
            )
            .await
        };
        let provider = crate::client::ring_crypto_provider();
        let roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls_cfg = ClientConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .map_err(|e| XmppError::Tls(e.to_string()))?
            .with_root_certificates(roots)
            .with_no_client_auth();
        let connector = TlsConnector::from(Arc::new(tls_cfg));
        let server_name = ServerName::try_from(domain.to_string())
            .map_err(|e| XmppError::Tls(e.to_string()))?;

        let mut last_err = None;
        for cand in cands {
            let attempt = async {
                let tcp = proxy::dial(
                    &cand.host,
                    cand.port,
                    opts.proxy.as_ref(),
                    DEFAULT_CONNECT_TIMEOUT,
                )
                .await?;
                let mut stream = if cand.direct_tls {
                    let tls = connector
                        .connect(server_name.clone(), tcp)
                        .await
                        .map_err(|e| XmppError::Tls(e.to_string()))?;
                    RegStream::Tls(Box::new(tls))
                } else {
                    RegStream::Plain(tcp)
                };
                let mut framer = StreamFramer::new();
                Self::restart(&mut stream, &mut framer, domain).await?;
                let feats = Self::next_stanza(&mut stream, &mut framer).await?;
                if feats.name == "error" && feats.ns == NS_STREAM {
                    return Err(XmppError::Stream("server returned stream error".into()));
                }
                if !cand.direct_tls {
                    if feats.child("starttls", NS_TLS).is_none() {
                        return Err(XmppError::Tls("server does not offer STARTTLS".into()));
                    }
                    let starttls = Element::new("starttls", NS_TLS);
                    stream
                        .write_all(starttls.to_xml_with_parent_ns(NS_CLIENT).as_bytes())
                        .await?;
                    stream.flush().await?;
                    let ans = Self::next_stanza(&mut stream, &mut framer).await?;
                    if ans.name != "proceed" || ans.ns != NS_TLS {
                        return Err(XmppError::Tls("server refused STARTTLS".into()));
                    }
                    let RegStream::Plain(raw) = stream else {
                        unreachable!()
                    };
                    let tls = connector
                        .connect(server_name.clone(), raw)
                        .await
                        .map_err(|e| XmppError::Tls(e.to_string()))?;
                    stream = RegStream::Tls(Box::new(tls));
                    framer.reset();
                    Self::restart(&mut stream, &mut framer, domain).await?;
                    let post_feats = Self::next_stanza(&mut stream, &mut framer).await?;
                    if post_feats.name == "error" && post_feats.ns == NS_STREAM {
                        return Err(XmppError::Stream("server returned stream error".into()));
                    }
                }
                Ok(Self {
                    domain: domain.to_string(),
                    stream,
                    framer,
                    seq: 0,
                })
            }
            .await;

            match attempt {
                Ok(s) => return Ok(s),
                Err(e) => last_err = Some(e),
            }
        }
        Err(last_err.unwrap_or_else(|| XmppError::Dns(format!("could not reach {domain}"))))
    }

    async fn restart(stream: &mut RegStream, framer: &mut StreamFramer, domain: &str) -> Result<()> {
        let escaped_domain = quick_xml::escape::escape(domain);
        let open = format!(
            "<?xml version='1.0'?><stream:stream to='{escaped_domain}' xmlns='{NS_CLIENT}' xmlns:stream='{NS_STREAM}' version='1.0'>"
        );
        stream.write_all(open.as_bytes()).await?;
        stream.flush().await?;
        loop {
            if let Some(StreamFrame::Open { .. }) = framer.next_frame()? {
                return Ok(());
            }
            let mut buf = [0u8; 4096];
            let n = tokio::time::timeout(DEFAULT_CONNECT_TIMEOUT, stream.read(&mut buf))
                .await
                .map_err(|_| XmppError::Timeout)??;
            if n == 0 {
                return Err(XmppError::Disconnected);
            }
            framer.push_bytes(&buf[..n])?;
        }
    }

    async fn next_stanza(stream: &mut RegStream, framer: &mut StreamFramer) -> Result<Element> {
        loop {
            if let Some(frame) = framer.next_frame()? {
                match frame {
                    StreamFrame::Stanza(el) => return Ok(el),
                    StreamFrame::Close => return Err(XmppError::Disconnected),
                    StreamFrame::Open { .. } => {}
                }
            }
            let mut buf = [0u8; 4096];
            let n = tokio::time::timeout(DEFAULT_CONNECT_TIMEOUT, stream.read(&mut buf))
                .await
                .map_err(|_| XmppError::Timeout)??;
            if n == 0 {
                return Err(XmppError::Disconnected);
            }
            framer.push_bytes(&buf[..n])?;
        }
    }

    async fn iq(
        &mut self,
        iq_type: &str,
        payload: Element,
        to: Option<&str>,
        timeout: Duration,
    ) -> Result<Element> {
        self.seq += 1;
        let id = format!("reg{}", self.seq);
        let mut iq = Element::new("iq", NS_CLIENT)
            .with_attr("type", iq_type)
            .with_attr("id", &id);
        if let Some(t) = to.filter(|s| !s.is_empty()) {
            iq.set_attr("to", t);
        }
        iq.add_child(payload);
        self.stream
            .write_all(iq.to_xml_with_parent_ns(NS_CLIENT).as_bytes())
            .await?;
        self.stream.flush().await?;

        tokio::time::timeout(timeout, async {
            loop {
                let el = Self::next_stanza(&mut self.stream, &mut self.framer).await?;
                if el.name == "iq" && el.attr("id") == Some(id.as_str()) {
                    if el.attr("type") == Some("error") {
                        let (condition, text) = el
                            .child("error", NS_CLIENT)
                            .map(parse_error)
                            .unwrap_or_else(|| ("undefined-condition".to_string(), String::new()));
                        return Err(XmppError::Stanza { condition, text });
                    }
                    return Ok(el);
                }
            }
        })
        .await
        .map_err(|_| XmppError::Timeout)?
    }

    async fn close(mut self) {
        let _ = self.stream.write_all(b"</stream:stream>").await;
        let _ = self.stream.flush().await;
        let _ = self.stream.shutdown().await;
    }
}

/// Fetch the server's XEP-0077 In-Band Registration form over a throwaway TLS stream.
pub async fn get_form(
    domain: &str,
    opts: &RegisterOptions,
    preauth: Option<&str>,
) -> Result<RegistrationForm> {
    let mut stream = BareStream::open(domain, opts).await?;
    let res = async {
        if let Some(tok) = preauth.filter(|t| !t.is_empty()) {
            stream
                .iq("set", build_preauth(tok), None, Duration::from_secs(30))
                .await?;
        }
        let iq_res = stream
            .iq(
                "get",
                Element::new("query", NS_REGISTER),
                None,
                Duration::from_secs(30),
            )
            .await?;
        Ok(parse_query(&stream.domain, &iq_res))
    }
    .await;
    stream.close().await;
    res
}

/// Submit an XEP-0077 registration request over a throwaway TLS stream, returning `user@domain`.
pub async fn register_account(
    domain: &str,
    username: &str,
    password: &str,
    form: Option<&DataForm>,
    legacy_extra: &[(&str, &str)],
    opts: &RegisterOptions,
    preauth: Option<&str>,
) -> Result<String> {
    let mut stream = BareStream::open(domain, opts).await?;
    let res = async {
        if let Some(tok) = preauth.filter(|t| !t.is_empty()) {
            stream
                .iq("set", build_preauth(tok), None, Duration::from_secs(30))
                .await?;
        }
        let q = build_register_query(username, password, form, legacy_extra);
        stream.iq("set", q, None, Duration::from_secs(60)).await?;
        Ok(format!("{}@{}", username.to_ascii_lowercase(), domain))
    }
    .await;
    stream.close().await;
    res
}

/// Parse an XMPP Providers v2 JSON array (`providers-Ds.json`).
pub fn parse_providers_json(raw_json: &str) -> Result<Vec<Provider>> {
    let val = parse_json_value(raw_json).map_err(|e| XmppError::Xml(format!("invalid providers JSON: {e}")))?;
    let JsonVal::Array(items) = val else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for item in items {
        match item {
            JsonVal::Str(domain) => {
                out.push(Provider {
                    domain,
                    ..Default::default()
                });
            }
            JsonVal::Object(map) => {
                let Some(JsonVal::Str(jid)) = map.get("jid") else {
                    continue;
                };
                let mut p = Provider {
                    domain: jid.clone(),
                    category: match map.get("category") {
                        Some(JsonVal::Str(s)) => s.clone(),
                        _ => String::new(),
                    },
                    ..Default::default()
                };

                let unwrap_content = |key: &str| -> Option<&JsonVal> {
                    let v = map.get(key)?;
                    if let JsonVal::Object(inner) = v {
                        inner.get("content").or(Some(v))
                    } else {
                        Some(v)
                    }
                };

                if let Some(JsonVal::Bool(b)) = unwrap_content("freeOfCharge") {
                    p.free = Some(*b);
                }
                if let Some(JsonVal::Bool(b)) = unwrap_content("inBandRegistration") {
                    p.in_band = Some(*b);
                }
                if let Some(JsonVal::Num(n)) = unwrap_content("maximumHttpFileUploadFileSize")
                    && *n > 0.0 {
                        p.upload_mb = Some(if *n < 100_000.0 {
                            *n as u64
                        } else {
                            (*n / 1_000_000.0) as u64
                        });
                    }
                if let Some(JsonVal::Num(n)) = unwrap_content("maximumMessageArchiveManagementStorageTime")
                    && *n > 0.0 {
                        p.archive_days = Some(*n as u64);
                    }
                if let Some(JsonVal::Array(locs)) = unwrap_content("serverLocations") {
                    for l in locs {
                        if let JsonVal::Str(s) = l {
                            p.locations.push(s.clone());
                        }
                    }
                }
                match unwrap_content("registrationWebPage") {
                    Some(JsonVal::Str(s)) => p.web_signup = s.clone(),
                    Some(JsonVal::Object(langs)) => {
                        if let Some(JsonVal::Str(en)) = langs.get("en") {
                            p.web_signup = en.clone();
                        } else if let Some(JsonVal::Str(first)) = langs.values().next() {
                            p.web_signup = first.clone();
                        }
                    }
                    _ => {}
                }
                out.push(p);
            }
            _ => {}
        }
    }
    Ok(out)
}

#[derive(Debug)]
enum JsonVal {
    Null,
    Bool(bool),
    Num(f64),
    Str(String),
    Array(Vec<JsonVal>),
    Object(std::collections::BTreeMap<String, JsonVal>),
}

fn parse_json_value(src: &str) -> std::result::Result<JsonVal, &'static str> {
    let bytes = src.as_bytes();
    let mut pos = 0usize;
    let val = parse_val(bytes, &mut pos)?;
    skip_ws(bytes, &mut pos);
    if pos != bytes.len() {
        return Err("trailing characters");
    }
    Ok(val)
}

fn skip_ws(b: &[u8], pos: &mut usize) {
    while *pos < b.len() && b[*pos].is_ascii_whitespace() {
        *pos += 1;
    }
}

fn parse_val(b: &[u8], pos: &mut usize) -> std::result::Result<JsonVal, &'static str> {
    skip_ws(b, pos);
    if *pos >= b.len() {
        return Err("unexpected eof");
    }
    match b[*pos] {
        b'"' => parse_str(b, pos).map(JsonVal::Str),
        b'{' => {
            *pos += 1;
            let mut map = std::collections::BTreeMap::new();
            skip_ws(b, pos);
            if b.get(*pos) == Some(&b'}') {
                *pos += 1;
                return Ok(JsonVal::Object(map));
            }
            loop {
                skip_ws(b, pos);
                let key = parse_str(b, pos)?;
                skip_ws(b, pos);
                if b.get(*pos) != Some(&b':') {
                    return Err("expected ':'");
                }
                *pos += 1;
                let val = parse_val(b, pos)?;
                map.insert(key, val);
                skip_ws(b, pos);
                match b.get(*pos) {
                    Some(&b',') => *pos += 1,
                    Some(&b'}') => {
                        *pos += 1;
                        return Ok(JsonVal::Object(map));
                    }
                    _ => return Err("expected ',' or '}'"),
                }
            }
        }
        b'[' => {
            *pos += 1;
            let mut arr = Vec::new();
            skip_ws(b, pos);
            if b.get(*pos) == Some(&b']') {
                *pos += 1;
                return Ok(JsonVal::Array(arr));
            }
            loop {
                arr.push(parse_val(b, pos)?);
                skip_ws(b, pos);
                match b.get(*pos) {
                    Some(&b',') => *pos += 1,
                    Some(&b']') => {
                        *pos += 1;
                        return Ok(JsonVal::Array(arr));
                    }
                    _ => return Err("expected ',' or ']'"),
                }
            }
        }
        b't' if b[*pos..].starts_with(b"true") => {
            *pos += 4;
            Ok(JsonVal::Bool(true))
        }
        b'f' if b[*pos..].starts_with(b"false") => {
            *pos += 5;
            Ok(JsonVal::Bool(false))
        }
        b'n' if b[*pos..].starts_with(b"null") => {
            *pos += 4;
            Ok(JsonVal::Null)
        }
        b'-' | b'0'..=b'9' => {
            let start = *pos;
            while *pos < b.len()
                && (b[*pos].is_ascii_digit()
                    || matches!(b[*pos], b'-' | b'+' | b'.' | b'e' | b'E'))
            {
                *pos += 1;
            }
            let s = std::str::from_utf8(&b[start..*pos]).map_err(|_| "bad number")?;
            let n = s.parse::<f64>().map_err(|_| "bad number")?;
            Ok(JsonVal::Num(n))
        }
        _ => Err("unexpected token"),
    }
}

fn parse_str(b: &[u8], pos: &mut usize) -> std::result::Result<String, &'static str> {
    if b.get(*pos) != Some(&b'"') {
        return Err("expected '\"'");
    }
    *pos += 1;
    let mut out = String::new();
    while *pos < b.len() {
        let byte = b[*pos];
        if byte == b'"' {
            *pos += 1;
            return Ok(out);
        }
        if byte == b'\\' {
            *pos += 1;
            let esc = *b.get(*pos).ok_or("eof in escape")?;
            *pos += 1;
            match esc {
                b'"' => out.push('"'),
                b'\\' => out.push('\\'),
                b'/' => out.push('/'),
                b'b' => out.push('\x08'),
                b'f' => out.push('\x0c'),
                b'n' => out.push('\n'),
                b'r' => out.push('\r'),
                b't' => out.push('\t'),
                b'u' => {
                    let hex_bytes = b.get(*pos..*pos + 4).ok_or("bad \\u escape")?;
                    let hex_str = std::str::from_utf8(hex_bytes).map_err(|_| "bad \\u escape")?;
                    let code = u32::from_str_radix(hex_str, 16).map_err(|_| "bad \\u hex")?;
                    *pos += 4;
                    if let Some(ch) = char::from_u32(code) {
                        out.push(ch);
                    }
                }
                _ => return Err("unknown escape"),
            }
        } else {
            let s = std::str::from_utf8(&b[*pos..]).map_err(|_| "invalid utf8")?;
            let ch = s.chars().next().ok_or("eof")?;
            out.push(ch);
            *pos += ch.len_utf8();
        }
    }
    Err("unterminated string")
}
