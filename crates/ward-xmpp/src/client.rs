//! Async XMPP client (`XmppClient`), Direct TLS / STARTTLS with custom certificate
//! pinning, SASL authentication, Resource Binding, XEP-0198 Stream Management,
//! XEP-0199 Ping, and IQ tracking with timeouts.

use std::collections::{BTreeSet, HashMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::WebPkiServerVerifier;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot, RwLock};
use tokio_rustls::client::TlsStream;
use tokio_rustls::TlsConnector;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::jid::Jid;
use crate::proxy::{self, ProxyConfig};
use crate::resolver::{self, Candidate, TlsMode};
use crate::sasl::{self, ChannelBinding, SaslSession};
use crate::stanzas::{parse_error, NS_STANZAS};
use crate::xml::{Element, StreamFrame, StreamFramer};
use crate::{Result, XmppError, NS_BIND, NS_CLIENT, NS_PING, NS_SASL, NS_SM, NS_STREAM, NS_TLS};

pub const NS_SESSION: &str = "urn:ietf:params:xml:ns:xmpp-session";
pub const NS_CSI: &str = "urn:xmpp:csi:0";
pub const NS_SASL_CB: &str = "urn:xmpp:sasl-cb:0";
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(20);
pub const DEFAULT_NEGOTIATION_TIMEOUT: Duration = Duration::from_secs(45);

/// Decision returned by a certificate pin prompt callback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CertPinDecision {
    Accept,
    Reject,
}

/// Information about an untrusted server certificate for user pin prompts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CertInfo {
    pub host: String,
    pub port: u16,
    pub domain: String,
    pub sha256: String,
    pub subject: String,
    pub reason: String,
    pub der: Vec<u8>,
}

impl CertInfo {
    pub fn pretty_fingerprint(&self) -> String {
        let up = self.sha256.to_ascii_uppercase();
        up.as_bytes()
            .chunks(2)
            .filter_map(|c| std::str::from_utf8(c).ok())
            .collect::<Vec<_>>()
            .join(":")
    }
}

pub type CertPinFuture = Pin<Box<dyn Future<Output = CertPinDecision> + Send>>;

#[derive(Clone)]
pub struct PinPromptCallback(Arc<dyn Fn(CertInfo) -> CertPinFuture + Send + Sync>);

impl PinPromptCallback {
    pub fn new<F, Fut>(f: F) -> Self
    where
        F: Fn(CertInfo) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = CertPinDecision> + Send + 'static,
    {
        Self(Arc::new(move |info| Box::pin(f(info))))
    }

    pub async fn prompt(&self, info: CertInfo) -> CertPinDecision {
        (self.0)(info).await
    }
}

impl fmt::Debug for PinPromptCallback {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PinPromptCallback(..)")
    }
}

/// Snapshot of XEP-0198 Stream Management state for session resumption.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct SmState {
    pub enabled: bool,
    pub sm_id: Option<String>,
    pub resumable: bool,
    pub inbound_count: u32,
    pub outbound_count: u32,
    pub unacked: VecDeque<(u32, Element)>,
}

impl SmState {
    /// Record an outgoing stanza sent under Stream Management.
    pub fn record_outbound(&mut self, stanza: Element) -> u32 {
        self.outbound_count = self.outbound_count.wrapping_add(1);
        self.unacked.push_back((self.outbound_count, stanza));
        self.outbound_count
    }

    /// Acknowledge outgoing stanzas up to sequence `h`, returning acknowledged stanzas.
    pub fn acknowledge(&mut self, h: u32) -> Vec<Element> {
        let mut acked = Vec::new();
        while let Some((seq, _)) = self.unacked.front() {
            // Handle wraparound with signed 32-bit modular comparison: seq <= h
            let diff = h.wrapping_sub(*seq);
            if diff < 0x8000_0000 {
                if let Some((_, elem)) = self.unacked.pop_front() {
                    acked.push(elem);
                }
            } else {
                break;
            }
        }
        acked
    }

    /// Increment inbound stanza counter when a stanza arrives under SM.
    pub fn record_inbound(&mut self) {
        if self.enabled {
            self.inbound_count = self.inbound_count.wrapping_add(1);
        }
    }
}

/// Parsed XEP-0198 Stream Management nonza.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmPacket {
    Enable { resume: bool },
    Enabled { id: Option<String>, resume: bool, max: Option<u32> },
    Resume { previd: String, h: u32 },
    Resumed { previd: String, h: u32 },
    Failed { h: Option<u32>, condition: Option<String> },
    Request,
    Ack { h: u32 },
}

pub fn sm_enable(resume: bool) -> Element {
    let mut el = Element::new("enable", NS_SM);
    if resume {
        el.set_attr("resume", "true");
    }
    el
}

pub fn sm_resume(previd: &str, h: u32) -> Element {
    Element::new("resume", NS_SM)
        .with_attr("previd", previd)
        .with_attr("h", h.to_string())
}

pub fn sm_request() -> Element {
    Element::new("r", NS_SM)
}

pub fn sm_ack(h: u32) -> Element {
    Element::new("a", NS_SM).with_attr("h", h.to_string())
}

pub fn parse_sm_element(el: &Element) -> Option<SmPacket> {
    if el.ns != NS_SM {
        return None;
    }
    match el.name.as_str() {
        "enable" => Some(SmPacket::Enable {
            resume: matches!(el.attr("resume"), Some("true" | "1")),
        }),
        "enabled" => Some(SmPacket::Enabled {
            id: el.attr("id").map(|s| s.to_string()).filter(|s| !s.is_empty()),
            resume: matches!(el.attr("resume"), Some("true" | "1")),
            max: el.attr("max").and_then(|s| s.parse::<u32>().ok()),
        }),
        "resume" => Some(SmPacket::Resume {
            previd: el.attr("previd").unwrap_or("").to_string(),
            h: el.attr("h").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0),
        }),
        "resumed" => Some(SmPacket::Resumed {
            previd: el.attr("previd").unwrap_or("").to_string(),
            h: el.attr("h").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0),
        }),
        "failed" => {
            let cond = el
                .all_children()
                .into_iter()
                .find(|c| c.ns == NS_STANZAS)
                .map(|c| c.name.clone());
            Some(SmPacket::Failed {
                h: el.attr("h").and_then(|s| s.parse::<u32>().ok()),
                condition: cond,
            })
        }
        "r" => Some(SmPacket::Request),
        "a" => Some(SmPacket::Ack {
            h: el.attr("h").and_then(|s| s.parse::<u32>().ok()).unwrap_or(0),
        }),
        _ => None,
    }
}

/// Connection configuration for an XMPP client stream.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ConnectConfig {
    pub jid: Jid,
    pub password: String,
    pub host_override: Option<(String, u16)>,
    pub direct_tls: bool,
    pub proxy_url: Option<String>,
    pub resource: Option<String>,
    pub pinned_cert_sha256: Option<String>,
    #[serde(default)]
    pub allow_plain: bool,
    #[serde(default)]
    pub use_external: bool,
    #[serde(default)]
    pub extra_ca_der: Vec<Vec<u8>>,
    #[serde(default)]
    pub sm_resume: Option<SmState>,
    #[serde(default = "default_keepalive")]
    pub keepalive_interval: Option<Duration>,
    #[serde(default = "default_connect_timeout")]
    pub connect_timeout: Duration,
    #[serde(skip)]
    pub pin_callback: Option<PinPromptCallback>,
}

fn default_keepalive() -> Option<Duration> {
    Some(Duration::from_secs(60))
}

fn default_connect_timeout() -> Duration {
    DEFAULT_CONNECT_TIMEOUT
}

impl ConnectConfig {
    pub fn new(jid: Jid, password: impl Into<String>) -> Self {
        Self {
            jid,
            password: password.into(),
            host_override: None,
            direct_tls: false,
            proxy_url: None,
            resource: None,
            pinned_cert_sha256: None,
            allow_plain: false,
            use_external: false,
            extra_ca_der: Vec::new(),
            sm_resume: None,
            keepalive_interval: default_keepalive(),
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            pin_callback: None,
        }
    }
}

/// Events emitted by an active XMPP stream to `ward-core`.
#[derive(Debug, Clone)]
pub enum StreamEvent {
    Connecting {
        step: String,
    },
    Connected {
        bound_jid: Jid,
        resumed: bool,
    },
    Message(Element),
    Presence(Element),
    Iq(Element),
    Xml {
        incoming: bool,
        xml: String,
    },
    StanzaAcked {
        id: String,
    },
    CertificateProblem {
        host: String,
        sha256: String,
        subject: String,
        reason: String,
    },
    Disconnected {
        reason: String,
    },
}

enum ClientCmd {
    SendStanza(Element),
    SendIq {
        iq: Element,
        reply: oneshot::Sender<Result<Element>>,
    },
    SetCsi(bool),
    Disconnect,
}

/// Handle to a connected async XMPP client stream.
#[derive(Clone)]
pub struct XmppClient {
    cmd_tx: mpsc::Sender<ClientCmd>,
    bound_jid: Arc<RwLock<Jid>>,
    server_features: Arc<RwLock<BTreeSet<String>>>,
    sm_state: Arc<RwLock<SmState>>,
    csi_available: Arc<RwLock<bool>>,
}

impl XmppClient {
    /// Connect, negotiate TLS + SASL + Bind/SM, and spawn the background stream loop.
    pub async fn connect(config: ConnectConfig) -> Result<(Self, mpsc::Receiver<StreamEvent>)> {
        let (event_tx, event_rx) = mpsc::channel(256);
        let (cmd_tx, cmd_rx) = mpsc::channel(256);

        let _ = event_tx
            .send(StreamEvent::Connecting {
                step: "resolving".to_string(),
            })
            .await;

        let proxy_cfg = match &config.proxy_url {
            Some(url) if !url.trim().is_empty() => Some(ProxyConfig::from_url(url)?),
            _ => None,
        };

        let domain = config.jid.domain().to_string();
        let cands = if proxy_cfg.is_some() && config.host_override.is_none() {
            // Avoid leaking DNS queries outside the proxy when proxying without host override.
            if config.direct_tls {
                vec![Candidate {
                    host: domain.clone(),
                    port: 5223,
                    direct_tls: true,
                }]
            } else {
                vec![
                    Candidate {
                        host: domain.clone(),
                        port: 5222,
                        direct_tls: false,
                    },
                    Candidate {
                        host: domain.clone(),
                        port: 5223,
                        direct_tls: true,
                    },
                ]
            }
        } else {
            let tls_mode = if config.direct_tls {
                TlsMode::Direct
            } else {
                TlsMode::Auto
            };
            let (host_ov, port_ov) = match &config.host_override {
                Some((h, p)) => (Some(h.as_str()), Some(*p)),
                None => (None, None),
            };
            resolver::candidates(&domain, host_ov, port_ov, tls_mode).await
        };

        if cands.is_empty() {
            return Err(XmppError::Dns(format!("no XMPP candidates found for {domain}")));
        }

        let mut last_err: Option<XmppError> = None;
        let mut negotiated: Option<NegotiatedStream> = None;

        for cand in &cands {
            let _ = event_tx
                .send(StreamEvent::Connecting {
                    step: "connecting".to_string(),
                })
                .await;
            match negotiate_candidate(&config, cand, proxy_cfg.as_ref(), &event_tx).await {
                Ok(n) => {
                    negotiated = Some(n);
                    break;
                }
                Err(XmppError::Auth(msg)) => return Err(XmppError::Auth(msg)),
                Err(XmppError::Tls(msg)) => return Err(XmppError::Tls(msg)),
                Err(e) => {
                    debug!("candidate {cand} failed: {e}");
                    last_err = Some(e);
                }
            }
        }

        let neg = negotiated.ok_or_else(|| {
            last_err.unwrap_or_else(|| XmppError::Io(std::io::Error::other("connection failed")))
        })?;

        let bound_jid = Arc::new(RwLock::new(neg.bound_jid.clone()));
        let server_features = Arc::new(RwLock::new(neg.server_features.clone()));
        let sm_state = Arc::new(RwLock::new(neg.sm_state.clone()));
        let csi_available = Arc::new(RwLock::new(neg.csi_available));

        let _ = event_tx
            .send(StreamEvent::Connected {
                bound_jid: neg.bound_jid.clone(),
                resumed: neg.resumed,
            })
            .await;

        let sm_clone = sm_state.clone();
        let csi_clone = csi_available.clone();
        let keepalive = config.keepalive_interval;
        let domain_clone = domain.clone();
        let early = neg.early_stanzas;

        tokio::spawn(async move {
            run_stream_loop(
                neg.stream,
                neg.framer,
                domain_clone,
                cmd_rx,
                event_tx,
                sm_clone,
                csi_clone,
                keepalive,
                early,
            )
            .await;
        });

        Ok((
            Self {
                cmd_tx,
                bound_jid,
                server_features,
                sm_state,
                csi_available,
            },
            event_rx,
        ))
    }

    pub async fn bound_jid(&self) -> Jid {
        self.bound_jid.read().await.clone()
    }

    pub async fn server_features(&self) -> BTreeSet<String> {
        self.server_features.read().await.clone()
    }

    pub async fn sm_snapshot(&self) -> SmState {
        self.sm_state.read().await.clone()
    }

    pub async fn sm_enabled(&self) -> bool {
        self.sm_state.read().await.enabled
    }

    pub async fn csi_available(&self) -> bool {
        *self.csi_available.read().await
    }

    /// Queue a stanza (`<message/>`, `<presence/>`, or raw `<iq/>`) onto the stream.
    pub async fn send_stanza(&self, elem: Element) -> Result<()> {
        self.cmd_tx
            .send(ClientCmd::SendStanza(elem))
            .await
            .map_err(|_| XmppError::Disconnected)
    }

    /// Non-blocking queue of a stanza onto the stream (safe from any thread).
    pub fn try_send_stanza(&self, elem: Element) -> Result<()> {
        self.cmd_tx
            .try_send(ClientCmd::SendStanza(elem))
            .map_err(|e| match e {
                mpsc::error::TrySendError::Closed(_) => XmppError::Disconnected,
                mpsc::error::TrySendError::Full(_) => XmppError::Stream("outbound stanza queue full".into()),
            })
    }

    /// Send an `<iq>` stanza and await its matching `result` or `error` response.
    pub async fn send_iq(&self, mut iq: Element, timeout: Duration) -> Result<Element> {
        if iq.attr("id").unwrap_or("").is_empty() {
            iq.set_attr("id", format!("iq-{}", Uuid::new_v4().simple()));
        }
        if iq.ns.is_empty() {
            iq.ns = NS_CLIENT.to_string();
        }
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ClientCmd::SendIq { iq, reply: tx })
            .await
            .map_err(|_| XmppError::Disconnected)?;

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(res)) => res,
            Ok(Err(_)) => Err(XmppError::Disconnected),
            Err(_) => Err(XmppError::Timeout),
        }
    }

    /// Convenience helper matching Ward's `session.iq(type, to, payload, timeout)`.
    pub async fn iq(
        &self,
        iq_type: &str,
        to: Option<&str>,
        payload: Element,
        timeout: Duration,
    ) -> Result<Element> {
        let mut iq = Element::new("iq", NS_CLIENT)
            .with_attr("type", iq_type)
            .with_attr("id", format!("iq-{}", Uuid::new_v4().simple()));
        if let Some(target) = to.filter(|t| !t.is_empty()) {
            iq.set_attr("to", target);
        }
        iq.add_child(payload);
        self.send_iq(iq, timeout).await
    }

    /// Send an XEP-0199 ping IQ and await the server's response.
    pub async fn ping(&self, to: Option<&str>, timeout: Duration) -> Result<()> {
        let payload = Element::new("ping", NS_PING);
        self.iq("get", to, payload, timeout).await?;
        Ok(())
    }

    /// Send XEP-0352 Client State Indication (`<inactive/>` or `<active/>`).
    pub async fn set_csi(&self, inactive: bool) -> Result<()> {
        self.cmd_tx
            .send(ClientCmd::SetCsi(inactive))
            .await
            .map_err(|_| XmppError::Disconnected)
    }

    /// Gracefully close the XMPP stream (`</stream:stream>`).
    pub async fn disconnect(&self) -> Result<()> {
        let _ = self.cmd_tx.send(ClientCmd::Disconnect).await;
        Ok(())
    }
}

// ========================================================================= TLS & Cert Verifier

#[derive(Debug)]
struct WardCertVerifier {
    webpki: Arc<WebPkiServerVerifier>,
    pinned_sha256: Option<String>,
    captured_leaf: Arc<Mutex<Option<Vec<u8>>>>,
}

impl ServerCertVerifier for WardCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        if let Ok(mut guard) = self.captured_leaf.lock() {
            *guard = Some(end_entity.as_ref().to_vec());
        }

        if let Some(ref pin) = self.pinned_sha256 {
            let got = hex::encode(Sha256::digest(end_entity.as_ref()));
            if got.eq_ignore_ascii_case(pin) {
                return Ok(ServerCertVerified::assertion());
            }
            return Err(rustls::Error::General(format!(
                "pinned certificate mismatch (expected {pin}, got {got})"
            )));
        }

        self.webpki
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        self.webpki.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.webpki.supported_verify_schemes()
    }

    fn root_hint_subjects(&self) -> Option<&[rustls::DistinguishedName]> {
        self.webpki.root_hint_subjects()
    }
}

#[allow(deprecated)]
pub(crate) fn ring_crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

type CapturedCertSlot = Arc<Mutex<Option<Vec<u8>>>>;

fn build_tls_connector(
    pinned_sha256: Option<String>,
    extra_ca_der: &[Vec<u8>],
) -> Result<(TlsConnector, CapturedCertSlot)> {
    let provider = ring_crypto_provider();
    let mut roots = RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    for der in extra_ca_der {
        let cert = CertificateDer::from(der.clone());
        let _ = roots.add(cert);
    }

    let webpki = WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
        .build()
        .map_err(|e| XmppError::Tls(e.to_string()))?;

    let captured_leaf = Arc::new(Mutex::new(None));
    let verifier = Arc::new(WardCertVerifier {
        webpki,
        pinned_sha256,
        captured_leaf: captured_leaf.clone(),
    });

    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| XmppError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    Ok((TlsConnector::from(Arc::new(cfg)), captured_leaf))
}

async fn connect_tls_with_pin_prompt(
    tcp: TcpStream,
    cand: &Candidate,
    domain: &str,
    config: &ConnectConfig,
    event_tx: &mpsc::Sender<StreamEvent>,
    pinned_override: Option<String>,
) -> std::result::Result<TlsStream<TcpStream>, TlsUpgradeFailure> {
    let active_pin = pinned_override.or_else(|| config.pinned_cert_sha256.clone());
    let (connector, captured) =
        build_tls_connector(active_pin.clone(), &config.extra_ca_der).map_err(TlsUpgradeFailure::Fatal)?;

    let server_name = ServerName::try_from(domain.to_string())
        .map_err(|e| TlsUpgradeFailure::Fatal(XmppError::Tls(e.to_string())))?;

    match tokio::time::timeout(config.connect_timeout, connector.connect(server_name, tcp)).await {
        Ok(Ok(tls)) => Ok(tls),
        Ok(Err(io_err)) => {
            let reason = io_err.to_string();
            let der = captured.lock().ok().and_then(|g| g.clone());
            if active_pin.is_none()
                && let Some(cert_der) = der {
                    let sha256 = hex::encode(Sha256::digest(&cert_der));
                    let info = CertInfo {
                        host: cand.host.clone(),
                        port: cand.port,
                        domain: domain.to_string(),
                        sha256: sha256.clone(),
                        subject: domain.to_string(),
                        reason: reason.clone(),
                        der: cert_der,
                    };
                    let _ = event_tx
                        .send(StreamEvent::CertificateProblem {
                            host: cand.host.clone(),
                            sha256: sha256.clone(),
                            subject: info.subject.clone(),
                            reason: reason.clone(),
                        })
                        .await;
                    if let Some(ref cb) = config.pin_callback
                        && cb.prompt(info).await == CertPinDecision::Accept {
                            return Err(TlsUpgradeFailure::RetryWithPin(sha256));
                        }
                }
            Err(TlsUpgradeFailure::Fatal(XmppError::Tls(reason)))
        }
        Err(_) => Err(TlsUpgradeFailure::Fatal(XmppError::Timeout)),
    }
}

enum TlsUpgradeFailure {
    RetryWithPin(String),
    Fatal(XmppError),
}

// ========================================================================= Stream Negotiation

enum XmppTransport {
    Plain(TcpStream),
    Tls(Box<TlsStream<TcpStream>>),
}

impl XmppTransport {
    fn channel_binding_der(&self) -> Option<Vec<u8>> {
        match self {
            Self::Plain(_) => None,
            Self::Tls(tls) => tls
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certs| certs.first())
                .map(|c| c.as_ref().to_vec()),
        }
    }

    fn channel_binding_exporter(&self) -> Option<Vec<u8>> {
        match self {
            Self::Plain(_) => None,
            Self::Tls(tls) => {
                let conn = tls.get_ref().1;
                if conn.protocol_version() != Some(rustls::ProtocolVersion::TLSv1_3) {
                    return None;
                }
                let mut out = [0u8; 32];
                conn.export_keying_material(&mut out, b"EXPORTER-Channel-Binding", Some(b""))
                    .ok()
                    .map(|b| b.to_vec())
            }
        }
    }

    fn is_tls(&self) -> bool {
        matches!(self, Self::Tls(_))
    }
}

impl AsyncRead for XmppTransport {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for XmppTransport {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

struct NegotiatedStream {
    stream: XmppTransport,
    framer: StreamFramer,
    bound_jid: Jid,
    resumed: bool,
    server_features: BTreeSet<String>,
    sm_state: SmState,
    csi_available: bool,
    early_stanzas: Vec<Element>,
}

async fn negotiate_candidate(
    config: &ConnectConfig,
    cand: &Candidate,
    proxy_cfg: Option<&ProxyConfig>,
    event_tx: &mpsc::Sender<StreamEvent>,
) -> Result<NegotiatedStream> {
    let mut dynamic_pin: Option<String> = None;
    loop {
        let tcp = proxy::dial(&cand.host, cand.port, proxy_cfg, config.connect_timeout).await?;
        let domain = config.jid.domain();

        let mut transport = if cand.direct_tls {
            match connect_tls_with_pin_prompt(
                tcp,
                cand,
                domain,
                config,
                event_tx,
                dynamic_pin.clone(),
            )
            .await
            {
                Ok(tls) => XmppTransport::Tls(Box::new(tls)),
                Err(TlsUpgradeFailure::RetryWithPin(pin)) => {
                    dynamic_pin = Some(pin);
                    continue;
                }
                Err(TlsUpgradeFailure::Fatal(e)) => return Err(e),
            }
        } else {
            XmppTransport::Plain(tcp)
        };

        let mut framer = StreamFramer::new();
        let mut features = open_stream_and_features(&mut transport, &mut framer, domain).await?;

        if !transport.is_tls() {
            if features.child("starttls", NS_TLS).is_none() {
                return Err(XmppError::Tls(
                    "server does not offer STARTTLS encryption".into(),
                ));
            }
            let _ = event_tx
                .send(StreamEvent::Connecting {
                    step: "securing".to_string(),
                })
                .await;
            let starttls = Element::new("starttls", NS_TLS);
            write_stanza(&mut transport, &starttls).await?;
            let resp = read_next_stanza(&mut transport, &mut framer).await?;
            if resp.name != "proceed" || resp.ns != NS_TLS {
                return Err(XmppError::Tls("server refused STARTTLS".into()));
            }
            let XmppTransport::Plain(raw_tcp) = transport else {
                unreachable!()
            };
            match connect_tls_with_pin_prompt(
                raw_tcp,
                cand,
                domain,
                config,
                event_tx,
                dynamic_pin.clone(),
            )
            .await
            {
                Ok(tls) => transport = XmppTransport::Tls(Box::new(tls)),
                Err(TlsUpgradeFailure::RetryWithPin(pin)) => {
                    dynamic_pin = Some(pin);
                    continue;
                }
                Err(TlsUpgradeFailure::Fatal(e)) => return Err(e),
            }
            framer.reset();
            features = open_stream_and_features(&mut transport, &mut framer, domain).await?;
        }

        // SASL Authentication
        let _ = event_tx
            .send(StreamEvent::Connecting {
                step: "signing-in".to_string(),
            })
            .await;

        let mechs: Vec<String> = features
            .child("mechanisms", NS_SASL)
            .map(|m| {
                m.children("mechanism", NS_SASL)
                    .into_iter()
                    .map(|c| c.text().trim().to_string())
                    .collect()
            })
            .unwrap_or_default();

        let advertised_cb: Vec<String> = features
            .child("sasl-channel-binding", NS_SASL_CB)
            .map(|cb| {
                cb.children("channel-binding", NS_SASL_CB)
                    .into_iter()
                    .filter_map(|c| c.attr("type").map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();

        let server_has_plus = mechs.iter().any(|m| m.ends_with("-PLUS"));
        let cb_data = if advertised_cb.iter().any(|t| t == "tls-exporter") {
            transport
                .channel_binding_exporter()
                .map(ChannelBinding::TlsExporter)
                .or_else(|| {
                    advertised_cb
                        .iter()
                        .any(|t| t == "tls-server-end-point")
                        .then(|| {
                            transport.channel_binding_der().map(|der| {
                                ChannelBinding::TlsServerEndPoint(
                                    sasl::tls_server_end_point_from_der(&der),
                                )
                            })
                        })
                        .flatten()
                })
        } else if advertised_cb.iter().any(|t| t == "tls-server-end-point") || (advertised_cb.is_empty() && server_has_plus) {
            transport.channel_binding_der().map(|der| {
                ChannelBinding::TlsServerEndPoint(sasl::tls_server_end_point_from_der(&der))
            })
        } else {
            None
        };

        let mech = sasl::select_mechanism(
            &mechs,
            transport.is_tls(),
            cb_data.is_some(),
            config.allow_plain,
            config.use_external,
        )
        .ok_or_else(|| {
            XmppError::Auth(format!("no mutually supported SASL mechanism in {mechs:?}"))
        })?;
        debug!(
            domain = %domain,
            mech = %mech.wire_name(),
            cb = ?advertised_cb,
            has_cb = cb_data.is_some(),
            "SASL mechanism selected"
        );

        let username = config.jid.local().unwrap_or("");
        let mut sasl_session = SaslSession::new(
            mech,
            None,
            username,
            &config.password,
            cb_data.unwrap_or(ChannelBinding::None),
            server_has_plus,
        );
        perform_sasl(&mut transport, &mut framer, &mut sasl_session).await?;

        // Restart stream post-SASL (RFC 6120 §6.3.9)
        framer.reset();
        features = open_stream_and_features(&mut transport, &mut framer, domain).await?;

        let feature_names: BTreeSet<String> = features
            .all_children()
            .into_iter()
            .map(|c| c.ns.clone())
            .filter(|ns| !ns.is_empty())
            .collect();
        let csi_available = feature_names.contains(NS_CSI);
        let sm_offered = features.child("sm", NS_SM).is_some();

        let mut early_stanzas = Vec::new();
        let mut sm_state = SmState::default();
        let mut resumed = false;
        let mut bound_jid = config.jid.clone();

        // Try XEP-0198 stream resumption if previous SM state was supplied
        if sm_offered
            && let Some(ref prev) = config.sm_resume
                && prev.enabled && prev.resumable
                    && let Some(ref sm_id) = prev.sm_id {
                        write_stanza(&mut transport, &sm_resume(sm_id, prev.inbound_count)).await?;
                        let resp = read_next_stanza(&mut transport, &mut framer).await?;
                        match parse_sm_element(&resp) {
                            Some(SmPacket::Resumed { h, .. }) => {
                                let mut next_sm = prev.clone();
                                next_sm.acknowledge(h);
                                // Replay remaining unacked stanzas
                                for (_, stanza) in &next_sm.unacked {
                                    write_stanza(&mut transport, stanza).await?;
                                }
                                sm_state = next_sm;
                                resumed = true;
                                if bound_jid.is_bare()
                                    && let Some(res) = config.resource.as_deref().filter(|r| !r.is_empty())
                                    && let Ok(full) = bound_jid.with_resource(res)
                                {
                                    bound_jid = full;
                                }
                            }
                            Some(SmPacket::Failed { .. }) => {
                                // Fall through to fresh resource bind
                            }
                            _ => {
                                early_stanzas.push(resp);
                            }
                        }
                    }

        if !resumed {
            // Resource Binding (RFC 6120 §7)
            let mut bind_iq = Element::new("iq", NS_CLIENT)
                .with_attr("type", "set")
                .with_attr("id", "bind_1");
            let mut bind_el = Element::new("bind", NS_BIND);
            let res_str = config
                .resource
                .as_deref()
                .or_else(|| config.jid.resource())
                .filter(|r| !r.is_empty());
            if let Some(res) = res_str {
                bind_el.add_child(Element::new("resource", NS_BIND).with_text(res));
            }
            bind_iq.add_child(bind_el);
            write_stanza(&mut transport, &bind_iq).await?;

            let bind_resp = wait_iq_response(&mut transport, &mut framer, "bind_1", &mut early_stanzas).await?;
            if bind_resp.attr("type") == Some("error") {
                let (cond, text) = bind_resp
                    .child("error", NS_CLIENT)
                    .map(parse_error)
                    .unwrap_or_else(|| ("undefined-condition".into(), String::new()));
                return Err(XmppError::Stanza {
                    condition: cond,
                    text,
                });
            }
            if let Some(jid_str) = bind_resp
                .child("bind", NS_BIND)
                .and_then(|b| b.child_text("jid", NS_BIND))
            {
                bound_jid = Jid::parse(&jid_str)?;
            }

            // Optional legacy session establishment if server mandates it
            if let Some(sess) = features.child("session", NS_SESSION)
                && sess.child("optional", NS_SESSION).is_none() {
                    let mut sess_iq = Element::new("iq", NS_CLIENT)
                        .with_attr("type", "set")
                        .with_attr("id", "sess_1");
                    sess_iq.add_child(Element::new("session", NS_SESSION));
                    write_stanza(&mut transport, &sess_iq).await?;
                    let _ = wait_iq_response(
                        &mut transport,
                        &mut framer,
                        "sess_1",
                        &mut early_stanzas,
                    )
                    .await?;
                }

            // Enable XEP-0198 Stream Management
            if sm_offered {
                write_stanza(&mut transport, &sm_enable(true)).await?;
                loop {
                    let el = read_next_stanza(&mut transport, &mut framer).await?;
                    match parse_sm_element(&el) {
                        Some(SmPacket::Enabled { id, resume, .. }) => {
                            sm_state.enabled = true;
                            sm_state.resumable = resume;
                            sm_state.sm_id = id;
                            break;
                        }
                        Some(SmPacket::Failed { .. }) => {
                            sm_state.enabled = false;
                            break;
                        }
                        _ => {
                            early_stanzas.push(el);
                        }
                    }
                }
            }
        }

        return Ok(NegotiatedStream {
            stream: transport,
            framer,
            bound_jid,
            resumed,
            server_features: feature_names,
            sm_state,
            csi_available,
            early_stanzas,
        });
    }
}

async fn open_stream_and_features(
    transport: &mut XmppTransport,
    framer: &mut StreamFramer,
    domain: &str,
) -> Result<Element> {
    let escaped_domain = quick_xml::escape::escape(domain);
    let header = format!(
        "<?xml version='1.0'?><stream:stream to='{escaped_domain}' xmlns='{NS_CLIENT}' xmlns:stream='{NS_STREAM}' version='1.0'>"
    );
    transport.write_all(header.as_bytes()).await?;
    transport.flush().await?;

    loop {
        if let Some(frame) = framer.next_frame()? {
            match frame {
                StreamFrame::Open { .. } => break,
                StreamFrame::Close => return Err(XmppError::Stream("stream closed during open".into())),
                StreamFrame::Stanza(e) => {
                    return Err(XmppError::Stream(format!("unexpected stanza before stream open: {}", e.name)));
                }
            }
        }
        read_more(transport, framer).await?;
    }

    let features = read_next_stanza(transport, framer).await?;
    if features.name == "error" && features.ns == NS_STREAM {
        return Err(XmppError::Stream(extract_stream_error(&features)));
    }
    if features.name != "features" {
        return Err(XmppError::Stream(format!(
            "expected <stream:features>, got <{}>",
            features.name
        )));
    }
    Ok(features)
}

async fn perform_sasl(
    transport: &mut XmppTransport,
    framer: &mut StreamFramer,
    sasl: &mut SaslSession,
) -> Result<()> {
    let mut auth = Element::new("auth", NS_SASL).with_attr("mechanism", sasl.mechanism().wire_name());
    if let Some(init) = sasl.initial_response()? {
        if init.is_empty() {
            auth.set_text("=");
        } else {
            auth.set_text(BASE64.encode(init));
        }
    }
    write_stanza(transport, &auth).await?;

    loop {
        let el = read_next_stanza(transport, framer).await?;
        if el.ns != NS_SASL {
            if el.ns == NS_STREAM && el.name == "error" {
                return Err(XmppError::Stream(extract_stream_error(&el)));
            }
            return Err(XmppError::Auth(format!("unexpected SASL element <{}>", el.name)));
        }
        match el.name.as_str() {
            "challenge" => {
                let raw_b64: String = el.text().split_whitespace().collect();
                let challenge = BASE64
                    .decode(raw_b64.as_bytes())
                    .map_err(|_| XmppError::Auth("invalid base64 in SASL challenge".into()))?;
                if let Some(resp_bytes) = sasl.step(&challenge)? {
                    let mut resp = Element::new("response", NS_SASL);
                    if resp_bytes.is_empty() {
                        resp.set_text("=");
                    } else {
                        resp.set_text(BASE64.encode(resp_bytes));
                    }
                    write_stanza(transport, &resp).await?;
                }
            }
            "success" => {
                let raw_b64: String = el.text().split_whitespace().collect();
                let data = if raw_b64.is_empty() || raw_b64 == "=" {
                    None
                } else {
                    Some(
                        BASE64
                            .decode(raw_b64.as_bytes())
                            .map_err(|_| XmppError::Auth("invalid base64 in SASL success".into()))?,
                    )
                };
                sasl.verify_success(data.as_deref())?;
                return Ok(());
            }
            "failure" => {
                let cond = el
                    .all_children()
                    .into_iter()
                    .find(|c| c.name != "text")
                    .map(|c| c.name.clone())
                    .unwrap_or_else(|| "not-authorized".to_string());
                let text = el.child_text("text", NS_SASL).unwrap_or_default();
                let msg = if text.is_empty() {
                    cond
                } else {
                    format!("{cond}: {text}")
                };
                return Err(XmppError::Auth(msg));
            }
            other => {
                return Err(XmppError::Auth(format!("unexpected SASL response <{other}>")));
            }
        }
    }
}

async fn wait_iq_response(
    transport: &mut XmppTransport,
    framer: &mut StreamFramer,
    expected_id: &str,
    early_stanzas: &mut Vec<Element>,
) -> Result<Element> {
    loop {
        let el = read_next_stanza(transport, framer).await?;
        if el.name == "iq" && el.attr("id") == Some(expected_id) {
            return Ok(el);
        }
        if el.name == "error" && el.ns == NS_STREAM {
            return Err(XmppError::Stream(extract_stream_error(&el)));
        }
        early_stanzas.push(el);
    }
}

async fn read_more(transport: &mut XmppTransport, framer: &mut StreamFramer) -> Result<()> {
    let mut buf = [0u8; 8192];
    let n = tokio::time::timeout(DEFAULT_NEGOTIATION_TIMEOUT, transport.read(&mut buf))
        .await
        .map_err(|_| XmppError::Timeout)??;
    if n == 0 {
        return Err(XmppError::Disconnected);
    }
    framer.push_bytes(&buf[..n])
}

async fn read_next_stanza(
    transport: &mut XmppTransport,
    framer: &mut StreamFramer,
) -> Result<Element> {
    loop {
        if let Some(frame) = framer.next_frame()? {
            match frame {
                StreamFrame::Stanza(el) => return Ok(el),
                StreamFrame::Close => return Err(XmppError::Disconnected),
                StreamFrame::Open { .. } => {}
            }
        }
        read_more(transport, framer).await?;
    }
}

async fn write_stanza(transport: &mut XmppTransport, el: &Element) -> Result<()> {
    let xml = el.to_xml_with_parent_ns(NS_CLIENT);
    transport.write_all(xml.as_bytes()).await?;
    transport.flush().await?;
    Ok(())
}

fn extract_stream_error(el: &Element) -> String {
    let mut cond = String::new();
    let mut text = String::new();
    for c in el.all_children() {
        if c.name == "text" {
            text = c.text();
        } else if cond.is_empty() {
            cond = c.name.clone();
        }
    }
    match (cond.is_empty(), text.is_empty()) {
        (false, false) => format!("{cond}: {text}"),
        (false, true) => cond,
        (true, false) => text,
        (true, true) => "stream-error".to_string(),
    }
}

// ========================================================================= Active Stream Loop

#[allow(clippy::too_many_arguments)]
async fn run_stream_loop(
    mut transport: XmppTransport,
    mut framer: StreamFramer,
    domain: String,
    mut cmd_rx: mpsc::Receiver<ClientCmd>,
    event_tx: mpsc::Sender<StreamEvent>,
    sm_state: Arc<RwLock<SmState>>,
    csi_available: Arc<RwLock<bool>>,
    keepalive_interval: Option<Duration>,
    early_stanzas: Vec<Element>,
) {
    let mut pending_iqs: HashMap<String, oneshot::Sender<Result<Element>>> = HashMap::new();
    let mut read_buf = [0u8; 8192];
    let mut disconnect_reason = "disconnected".to_string();

    // Early stanzas arrived before XEP-0198 <enabled/>, so they MUST NOT increment SM inbound_count.
    for el in early_stanzas {
        if let Err(reason) =
            handle_incoming_stanza(el, &mut transport, &event_tx, &sm_state, &mut pending_iqs, false).await
        {
            disconnect_reason = reason;
            break;
        }
    }

    let mut ping_ticker = keepalive_interval.map(tokio::time::interval);
    if let Some(ref mut t) = ping_ticker {
        t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        t.tick().await; // consume immediate first tick
    }

    let mut awaiting_ping_id: Option<String> = None;

    loop {
        tokio::select! {
            read_res = transport.read(&mut read_buf) => {
                match read_res {
                    Ok(0) => {
                        disconnect_reason = "connection closed by peer".to_string();
                        break;
                    }
                    Ok(n) => {
                        if let Err(e) = framer.push_bytes(&read_buf[..n]) {
                            disconnect_reason = e.to_string();
                            break;
                        }
                        let mut stream_dead = false;
                        loop {
                            match framer.next_frame() {
                                Ok(Some(StreamFrame::Stanza(el))) => {
                                    let is_keepalive_pong = awaiting_ping_id
                                        .as_deref()
                                        .is_some_and(|pid| el.name == "iq" && el.attr("id") == Some(pid));
                                    if is_keepalive_pong {
                                        awaiting_ping_id = None;
                                        if matches!(el.ns.as_str(), "" | NS_CLIENT) {
                                            sm_state.write().await.record_inbound();
                                        }
                                        continue;
                                    }
                                    if let Err(reason) = handle_incoming_stanza(
                                        el,
                                        &mut transport,
                                        &event_tx,
                                        &sm_state,
                                        &mut pending_iqs,
                                        true,
                                    ).await {
                                        disconnect_reason = reason;
                                        stream_dead = true;
                                        break;
                                    }
                                }
                                Ok(Some(StreamFrame::Close)) => {
                                    disconnect_reason = "stream closed by server".to_string();
                                    stream_dead = true;
                                    break;
                                }
                                Ok(Some(StreamFrame::Open { .. })) => {}
                                Ok(None) => break,
                                Err(e) => {
                                    disconnect_reason = e.to_string();
                                    stream_dead = true;
                                    break;
                                }
                            }
                        }
                        if stream_dead {
                            break;
                        }
                    }
                    Err(e) => {
                        disconnect_reason = e.to_string();
                        break;
                    }
                }
            }
            cmd_opt = cmd_rx.recv() => {
                match cmd_opt {
                    Some(ClientCmd::SendStanza(elem)) => {
                        if let Err(e) = send_tracked_stanza(&mut transport, &sm_state, &event_tx, elem).await {
                            disconnect_reason = e.to_string();
                            break;
                        }
                    }
                    Some(ClientCmd::SendIq { iq, reply }) => {
                        let id = iq.attr("id").unwrap_or("").to_string();
                        if id.is_empty() {
                            let _ = reply.send(Err(XmppError::Xml("IQ missing id".into())));
                            continue;
                        }
                        pending_iqs.insert(id.clone(), reply);
                        if let Err(e) = send_tracked_stanza(&mut transport, &sm_state, &event_tx, iq).await {
                            if let Some(tx) = pending_iqs.remove(&id) {
                                let _ = tx.send(Err(XmppError::Disconnected));
                            }
                            disconnect_reason = e.to_string();
                            break;
                        }
                    }
                    Some(ClientCmd::SetCsi(inactive)) => {
                        if *csi_available.read().await {
                            let csi = Element::new(if inactive { "inactive" } else { "active" }, NS_CSI);
                            if let Err(e) = write_stanza(&mut transport, &csi).await {
                                disconnect_reason = e.to_string();
                                break;
                            }
                        }
                    }
                    Some(ClientCmd::Disconnect) | None => {
                        let _ = transport.write_all(b"</stream:stream>").await;
                        let _ = transport.flush().await;
                        let _ = transport.shutdown().await;
                        disconnect_reason = "client disconnected".to_string();
                        break;
                    }
                }
            }
            _ = async {
                if let Some(ref mut t) = ping_ticker {
                    t.tick().await;
                } else {
                    std::future::pending::<()>().await;
                }
            } => {
                if awaiting_ping_id.is_some() {
                    disconnect_reason = "XEP-0199 ping timed out".to_string();
                    break;
                }
                let pid = format!("ping-{}", Uuid::new_v4().simple());
                let mut iq = Element::new("iq", NS_CLIENT)
                    .with_attr("type", "get")
                    .with_attr("to", &domain)
                    .with_attr("id", &pid);
                iq.add_child(Element::new("ping", NS_PING));
                if let Err(e) = send_tracked_stanza(&mut transport, &sm_state, &event_tx, iq).await {
                    disconnect_reason = e.to_string();
                    break;
                }
                awaiting_ping_id = Some(pid);
            }
        }
    }

    for (_, tx) in pending_iqs.drain() {
        let _ = tx.send(Err(XmppError::Disconnected));
    }
    let _ = event_tx
        .send(StreamEvent::Disconnected {
            reason: disconnect_reason,
        })
        .await;
}

async fn send_tracked_stanza(
    transport: &mut XmppTransport,
    sm_state: &Arc<RwLock<SmState>>,
    event_tx: &mpsc::Sender<StreamEvent>,
    elem: Element,
) -> Result<()> {
    let is_stanza = matches!(elem.name.as_str(), "message" | "presence" | "iq")
        && (elem.ns.is_empty() || elem.ns == NS_CLIENT);
    let mut request_ack = false;
    if is_stanza {
        let xml = elem.to_xml_with_parent_ns(NS_CLIENT);
        let _ = event_tx
            .send(StreamEvent::Xml {
                incoming: false,
                xml,
            })
            .await;
        let mut sm = sm_state.write().await;
        if sm.enabled {
            sm.record_outbound(elem.clone());
            request_ack = elem.name == "message" || sm.unacked.len() >= 10;
        }
    }
    write_stanza(transport, &elem).await?;
    if request_ack {
        write_stanza(transport, &sm_request()).await?;
    }
    Ok(())
}

async fn handle_incoming_stanza(
    el: Element,
    transport: &mut XmppTransport,
    event_tx: &mpsc::Sender<StreamEvent>,
    sm_state: &Arc<RwLock<SmState>>,
    pending_iqs: &mut HashMap<String, oneshot::Sender<Result<Element>>>,
    count_for_sm: bool,
) -> std::result::Result<(), String> {
    if el.ns == NS_STREAM && el.name == "error" {
        return Err(extract_stream_error(&el));
    }

    if let Some(sm_pkt) = parse_sm_element(&el) {
        match sm_pkt {
            SmPacket::Request => {
                let h = sm_state.read().await.inbound_count;
                if let Err(e) = write_stanza(transport, &sm_ack(h)).await {
                    return Err(e.to_string());
                }
            }
            SmPacket::Ack { h } => {
                let acked = {
                    let mut sm = sm_state.write().await;
                    sm.acknowledge(h)
                };
                for st in acked {
                    if st.name == "message"
                        && let Some(id) = st.attr("id") {
                            let _ = event_tx
                                .send(StreamEvent::StanzaAcked {
                                    id: id.to_string(),
                                })
                                .await;
                        }
                }
            }
            _ => {}
        }
        return Ok(());
    }

    if matches!(el.name.as_str(), "message" | "presence" | "iq")
        && (el.ns.is_empty() || el.ns == NS_CLIENT)
    {
        if count_for_sm {
            sm_state.write().await.record_inbound();
        }
        let _ = event_tx
            .send(StreamEvent::Xml {
                incoming: true,
                xml: el.to_xml_with_parent_ns(NS_CLIENT),
            })
            .await;
    }

    match el.name.as_str() {
        "message" => {
            let _ = event_tx.send(StreamEvent::Message(el)).await;
        }
        "presence" => {
            let _ = event_tx.send(StreamEvent::Presence(el)).await;
        }
        "iq" => {
            let iq_type = el.attr("type").unwrap_or("");
            let id = el.attr("id").unwrap_or("");
            if matches!(iq_type, "result" | "error") {
                if let Some(tx) = pending_iqs.remove(id) {
                    if iq_type == "error" {
                        let (condition, text) = el
                            .child("error", NS_CLIENT)
                            .map(parse_error)
                            .unwrap_or_else(|| ("undefined-condition".to_string(), String::new()));
                        let _ = tx.send(Err(XmppError::Stanza { condition, text }));
                    } else {
                        let _ = tx.send(Ok(el));
                    }
                    return Ok(());
                }
            } else if iq_type == "get" && el.child("ping", NS_PING).is_some() {
                // Automatic XEP-0199 ping responder
                let mut reply = Element::new("iq", NS_CLIENT)
                    .with_attr("type", "result")
                    .with_attr("id", id);
                if let Some(from) = el.attr("from") {
                    reply.set_attr("to", from);
                }
                if let Err(e) = send_tracked_stanza(transport, sm_state, event_tx, reply).await {
                    warn!("failed to send ping reply: {e}");
                }
                return Ok(());
            }
            let _ = event_tx.send(StreamEvent::Iq(el)).await;
        }
        _ => {}
    }

    Ok(())
}
