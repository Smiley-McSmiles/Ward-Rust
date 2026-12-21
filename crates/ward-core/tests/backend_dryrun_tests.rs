//! Comprehensive end-to-end backend dry-run tests exercising REAL
//! `ward_core::Core` + `AccountSession` + `XmppClient` against an in-process
//! loopback mock XMPP server (TLS + SASL + Bind + XEP-0198 SM + Ping + Disco
//! + PEP + Roster + Carbons + MAM + MUC).

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use quick_xml::events::Event as XmlEvent;
use quick_xml::Reader as XmlReader;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use rustls::ServerConfig;
use serde_json::{json, Map};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc, oneshot};
use uuid::Uuid;
use ward_calls::CallState;
use ward_core::files::{decrypt_file, encrypt_file, extract_body_aesgcm, safe_name, sha256_file};
use ward_core::models::{message_status, AccountState, CoreEvent, IncomingMessage};
use ward_core::pq::service::apply_sce_content_xml;
use ward_core::pq::stanzas::NS_PQ;
use ward_core::{Core, WardPaths};
use ward_omemo::OmemoVersion;
use ward_storage::util::now_ms;
use ward_xmpp::stanzas::{parse_message, NS_CLIENT};
use ward_xmpp::uri::{build_aesgcm, parse_aesgcm};
use ward_xmpp::{Element, NS_DISCO_INFO, NS_DISCO_ITEMS};

// Static self-signed P-256 certificate + PKCS#8 private key (SAN: example.com, localhost, 127.0.0.1).
const CERT_B64: &str = "MIIBizCCATGgAwIBAgIUANawsRDVP8Cg3uA2xKD7Q4ux5UYwCgYIKoZIzj0EAwIwFjEUMBIGA1UEAwwLZXhhbXBsZS5jb20wIBcNMjYxMjA3MDE0NjQxWhgPMjEyNjExMTMwMTQ2NDFaMBYxFDASBgNVBAMMC2V4YW1wbGUuY29tMFkwEwYHKoZIzj0CAQYIKoZIzj0DAQcDQgAEOjQnBCA0L/WJDm+BqZD3ufh10vEecKSXl4SuQGmMIX5n9CguptSli/LfbzQgfGKlSQmoFKZKEmpiJtx6ryh9EqNbMFkwHQYDVR0OBBYEFMJ0Q30vFbUAFh80cPxzsxu2NxTGMA8GA1UdEwEB/wQFMAMBAf8wJwYDVR0RBCAwHoILZXhhbXBsZS5jb22CCWxvY2FsaG9zdIcEfwAAATAKBggqhkjOPQQDAgNIADBFAiEAoTEU7DOh6kAfPc87D8GcEFaaDQ51hiH8reIt3HyfwrkCIDDM46cCIAqM2YAntj2U3mJ5Fv+8x0bwnkSF4+WYv7wG";
const KEY_B64: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgVBy7T1FD+ceVw4QFeABOBZdw9vcw5PSuMbWGX+XgsaShRANCAAQ6NCcEIDQv9YkOb4GpkPe5+HXS8R5wpJeXhK5AaYwhfmf0KC6m1KWL8t9vNCB8YqVJCagUpkoSamIm3HqvKH0S";

struct TempDirGuard(PathBuf);

impl TempDirGuard {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("ward-dryrun-{name}-{}", Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn paths(&self) -> WardPaths {
        let p = WardPaths::resolve_with(
            None,
            Some(self.0.clone()),
            &self.0,
            None,
            None,
            None,
            None,
            None,
        );
        p.ensure_all().unwrap();
        p
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

// ---------------------------------------------------------------------------
// In-process loopback Mock XMPP Server (TLS + SASL + Bind + SM + Disco + PEP +
// Roster + Blocking + Carbons + MAM + MUC)
// ---------------------------------------------------------------------------

#[derive(Clone)]
struct RosterEntry {
    jid: String,
    name: String,
    subscription: String,
}

#[derive(Clone)]
struct MamRecord {
    id: String,
    stanza: Element,
}

struct MockState {
    clients: HashMap<String, mpsc::UnboundedSender<String>>,
    received_stanzas: Vec<Element>,
    stanza_tx: broadcast::Sender<Element>,
    iq_waiters: HashMap<String, oneshot::Sender<Element>>,
    pep: HashMap<(String, String), Vec<(String, Element)>>,
    rosters: HashMap<String, Vec<RosterEntry>>,
    blocklists: HashMap<String, Vec<String>>,
    mam: HashMap<String, Vec<MamRecord>>,
    muc_rooms: HashMap<String, Vec<(String, String)>>,
    auto_route_messages: bool,
    last_client_sm_h: HashMap<String, u32>,
}

impl MockState {
    fn new() -> Self {
        let (stanza_tx, _) = broadcast::channel(512);
        Self {
            clients: HashMap::new(),
            received_stanzas: Vec::new(),
            stanza_tx,
            iq_waiters: HashMap::new(),
            pep: HashMap::new(),
            rosters: HashMap::new(),
            blocklists: HashMap::new(),
            mam: HashMap::new(),
            muc_rooms: HashMap::new(),
            auto_route_messages: true,
            last_client_sm_h: HashMap::new(),
        }
    }
}

struct MockXmppServer {
    addr: SocketAddr,
    cert_sha256: String,
    state: Arc<Mutex<MockState>>,
    _task: tokio::task::JoinHandle<()>,
}

impl Drop for MockXmppServer {
    fn drop(&mut self) {
        self._task.abort();
    }
}

impl MockXmppServer {
    #[allow(deprecated)]
    async fn start() -> Self {
        let cert_der = B64.decode(CERT_B64).unwrap();
        let key_der = B64.decode(KEY_B64).unwrap();
        let cert_sha256 = hex::encode(Sha256::digest(&cert_der));

        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let tls_cfg = ServerConfig::builder_with_provider(provider)
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from(cert_der)],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
            )
            .unwrap();
        let tls_cfg = Arc::new(tls_cfg);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(MockState::new()));
        let state_bg = state.clone();

        let task = tokio::spawn(async move {
            loop {
                let Ok((tcp, _)) = listener.accept().await else {
                    break;
                };
                let cfg = tls_cfg.clone();
                let st = state_bg.clone();
                tokio::spawn(async move {
                    if let Err(e) = handle_client(tcp, cfg, st).await {
                        eprintln!("[mock-server] handle_client error: {e}");
                    }
                });
            }
        });

        Self {
            addr,
            cert_sha256,
            state,
            _task: task,
        }
    }

    fn port(&self) -> u16 {
        self.addr.port()
    }

    fn set_roster(&self, owner_bare: &str, items: Vec<(&str, &str, &str)>) {
        let mut st = self.state.lock().unwrap();
        st.rosters.insert(
            owner_bare.to_string(),
            items
                .into_iter()
                .map(|(j, n, s)| RosterEntry {
                    jid: j.to_string(),
                    name: n.to_string(),
                    subscription: s.to_string(),
                })
                .collect(),
        );
    }

    fn seed_mam(&self, archive_bare: &str, records: Vec<(String, Element)>) {
        let mut st = self.state.lock().unwrap();
        let entry = st.mam.entry(archive_bare.to_string()).or_default();
        for (id, stanza) in records {
            entry.push(MamRecord { id, stanza });
        }
    }

    fn seed_muc_occupant(&self, room_bare: &str, nick: &str, full_jid: &str) {
        let mut st = self.state.lock().unwrap();
        st.muc_rooms
            .entry(room_bare.to_string())
            .or_default()
            .push((nick.to_string(), full_jid.to_string()));
    }

    fn inject_xml(&self, target_bare: &str, xml: &str) {
        let st = self.state.lock().unwrap();
        if let Some(tx) = st.clients.get(target_bare) {
            let _ = tx.send(xml.to_string());
        }
    }

    fn inject_stanza(&self, target_bare: &str, el: &Element) {
        self.inject_xml(target_bare, &el.to_xml());
    }

    async fn send_iq_to_client(&self, target_bare: &str, iq: &Element) -> Element {
        let id = iq.attr("id").expect("IQ must have id").to_string();
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self.state.lock().unwrap();
            st.iq_waiters.insert(id, tx);
            let client_tx = st
                .clients
                .get(target_bare)
                .expect("target client not connected")
                .clone();
            client_tx.send(iq.to_xml()).unwrap();
        }
        tokio::time::timeout(Duration::from_secs(5), rx)
            .await
            .expect("timed out waiting for client IQ reply")
            .expect("IQ waiter dropped")
    }

    async fn wait_for_stanza<F>(&self, pred: F) -> Element
    where
        F: Fn(&Element) -> bool,
    {
        let mut rx = {
            let st = self.state.lock().unwrap();
            for existing in &st.received_stanzas {
                if pred(existing) {
                    return existing.clone();
                }
            }
            st.stanza_tx.subscribe()
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match rx.recv().await {
                    Ok(el) if pred(&el) => return el,
                    Ok(_) => continue,
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(e) => panic!("stanza_tx closed: {e}"),
                }
            }
        })
        .await
        .expect("timed out waiting for stanza on mock server")
    }

    async fn connect_account(&self, core: &Arc<Core>, jid: &str, password: &str) -> i64 {
        let mut opts = Map::new();
        opts.insert("host".into(), json!("127.0.0.1"));
        opts.insert("port".into(), json!(self.port() as i64));
        opts.insert("resource".into(), json!("WardTest"));
        opts.insert("allow_plain".into(), json!(true));
        opts.insert("store_password".into(), json!("memory"));
        opts.insert(
            "pinned_certs".into(),
            json!([{ "host": "example.com", "sha256": self.cert_sha256 }]),
        );

        let acc = core
            .accounts
            .add(jid, Some(password), "memory", Some(opts))
            .await
            .unwrap();
        let aid = acc.row.id;
        core.connect_account(aid).await.unwrap();
        let sess = core.sessions.get(aid).unwrap();
        sess.wait_online(Duration::from_secs(8)).await.unwrap();
        // Wait for on_account_online (disco + PQ + OMEMO + roster) to complete
        for _ in 0..50 {
            let acc_rt = core.accounts.get(aid).unwrap();
            if acc_rt.omemo_ready {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        aid
    }
}

enum ParsedChunk {
    StreamOpen,
    StreamClose,
    Stanza(Element),
}

fn pop_next_xml(buf: &mut String) -> Option<ParsedChunk> {
    loop {
        let trimmed = buf.trim_start();
        if trimmed.len() != buf.len() {
            let diff = buf.len() - trimmed.len();
            buf.drain(..diff);
        }
        if buf.is_empty() {
            return None;
        }
        if buf.starts_with("<?xml") {
            if let Some(end) = buf.find("?>") {
                buf.drain(..end + 2);
                continue;
            }
            return None;
        }
        if buf.starts_with("<stream:stream") {
            if let Some(end) = buf.find('>') {
                buf.drain(..end + 1);
                return Some(ParsedChunk::StreamOpen);
            }
            return None;
        }
        if buf.starts_with("</stream:stream>") {
            buf.drain(.."</stream:stream>".len());
            return Some(ParsedChunk::StreamClose);
        }

        let mut reader = XmlReader::from_str(buf);
        reader.config_mut().trim_text(false);
        let mut depth: usize = 0;
        let mut end_pos: Option<usize> = None;
        let mut xml_buf = Vec::new();
        loop {
            match reader.read_event_into(&mut xml_buf) {
                Ok(XmlEvent::Start(_)) => {
                    depth += 1;
                }
                Ok(XmlEvent::End(_)) => {
                    depth = depth.saturating_sub(1);
                    if depth == 0 {
                        end_pos = Some(reader.buffer_position() as usize);
                        break;
                    }
                }
                Ok(XmlEvent::Empty(_)) => {
                    if depth == 0 {
                        end_pos = Some(reader.buffer_position() as usize);
                        break;
                    }
                }
                Ok(XmlEvent::Eof) => break,
                Err(_) => return None,
                _ => {}
            }
            xml_buf.clear();
        }
        let end = end_pos?;
        let chunk: String = buf.drain(..end).collect();
        let el = Element::from_xml(&chunk).ok()?;
        return Some(ParsedChunk::Stanza(el));
    }
}

async fn handle_client(
    mut tcp: TcpStream,
    tls_cfg: Arc<ServerConfig>,
    state: Arc<Mutex<MockState>>,
) -> std::io::Result<()> {
    let mut plain_buf = String::new();
    let mut tmp = [0u8; 4096];
    let mut starttls_done = false;
    while !starttls_done {
        let n = tcp.read(&mut tmp).await?;
        if n == 0 {
            return Ok(());
        }
        plain_buf.push_str(&String::from_utf8_lossy(&tmp[..n]));
        while let Some(chunk) = pop_next_xml(&mut plain_buf) {
            match chunk {
                ParsedChunk::StreamOpen => {
                    let hdr = concat!(
                        "<?xml version='1.0'?>",
                        "<stream:stream xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams' ",
                        "from='example.com' id='s-pre' version='1.0'>",
                        "<stream:features><starttls xmlns='urn:ietf:params:xml:ns:xmpp-tls'><required/></starttls></stream:features>"
                    );
                    tcp.write_all(hdr.as_bytes()).await?;
                }
                ParsedChunk::Stanza(el) if el.name == "starttls" => {
                    tcp.write_all(b"<proceed xmlns='urn:ietf:params:xml:ns:xmpp-tls'/>")
                        .await?;
                    starttls_done = true;
                    break;
                }
                _ => {}
            }
        }
    }

    let mut conn = rustls::ServerConnection::new(tls_cfg).unwrap();
    let mut tls_out = Vec::new();
    while conn.is_handshaking() {
        while conn.wants_write() {
            tls_out.clear();
            conn.write_tls(&mut tls_out)?;
            if !tls_out.is_empty() {
                tcp.write_all(&tls_out).await?;
            }
        }
        if conn.is_handshaking() {
            let n = tcp.read(&mut tmp).await?;
            if n == 0 {
                return Ok(());
            }
            let mut slice = &tmp[..n];
            while !slice.is_empty() {
                let consumed = conn.read_tls(&mut slice)?;
                if consumed == 0 {
                    break;
                }
            }
            conn.process_new_packets()
                .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        }
    }
    while conn.wants_write() {
        tls_out.clear();
        conn.write_tls(&mut tls_out)?;
        if !tls_out.is_empty() {
            tcp.write_all(&tls_out).await?;
        }
    }

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let mut xml_buf = String::new();
    let mut authed_bare: Option<String> = None;
    let mut bound_full: Option<String> = None;
    let mut inbound_h: u32 = 0;

    loop {
        tokio::select! {
            res = tcp.read(&mut tmp) => {
                let n = res?;
                if n == 0 {
                    break;
                }
                let mut slice = &tmp[..n];
                let mut dec = [0u8; 8192];
                while !slice.is_empty() {
                    let consumed = conn.read_tls(&mut slice)?;
                    conn.process_new_packets()
                        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
                    loop {
                        match conn.reader().read(&mut dec) {
                            Ok(0) => break,
                            Ok(m) => xml_buf.push_str(&String::from_utf8_lossy(&dec[..m])),
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                            Err(e) => return Err(e),
                        }
                    }
                    if consumed == 0 {
                        break;
                    }
                }

                while let Some(chunk) = pop_next_xml(&mut xml_buf) {
                    match chunk {
                        ParsedChunk::StreamOpen => {
                            if authed_bare.is_none() {
                                let s = concat!(
                                    "<?xml version='1.0'?>",
                                    "<stream:stream xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams' ",
                                    "from='example.com' id='s-tls' version='1.0'>",
                                    "<stream:features><mechanisms xmlns='urn:ietf:params:xml:ns:xmpp-sasl'>",
                                    "<mechanism>PLAIN</mechanism></mechanisms></stream:features>"
                                );
                                let _ = out_tx.send(s.to_string());
                            } else {
                                let s = concat!(
                                    "<?xml version='1.0'?>",
                                    "<stream:stream xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams' ",
                                    "from='example.com' id='s-auth' version='1.0'>",
                                    "<stream:features><bind xmlns='urn:ietf:params:xml:ns:xmpp-bind'/>",
                                    "<sm xmlns='urn:xmpp:sm:3'/></stream:features>"
                                );
                                let _ = out_tx.send(s.to_string());
                            }
                        }
                        ParsedChunk::StreamClose => {
                            let _ = out_tx.send("</stream:stream>".to_string());
                        }
                        ParsedChunk::Stanza(el) => {
                            if el.name == "auth" && el.ns == "urn:ietf:params:xml:ns:xmpp-sasl" {
                                let raw = B64.decode(el.text().trim()).unwrap_or_default();
                                let parts: Vec<&[u8]> = raw.split(|&b| b == 0).collect();
                                let user = parts.get(1).map(|s| String::from_utf8_lossy(s).to_string()).unwrap_or_else(|| "alice".into());
                                let bare = if user.contains('@') { user } else { format!("{user}@example.com") };
                                authed_bare = Some(bare);
                                xml_buf.clear();
                                let _ = out_tx.send("<success xmlns='urn:ietf:params:xml:ns:xmpp-sasl'/>".to_string());
                                continue;
                            }
                            if el.name == "enable" && el.ns == "urn:xmpp:sm:3" {
                                inbound_h = 0;
                                let _ = out_tx.send("<enabled xmlns='urn:xmpp:sm:3' id='sm-mock-1' resume='true' max='300'/>".to_string());
                                continue;
                            }
                            if el.name == "r" && el.ns == "urn:xmpp:sm:3" {
                                let _ = out_tx.send(format!("<a xmlns='urn:xmpp:sm:3' h='{inbound_h}'/>"));
                                continue;
                            }
                            if el.name == "a" && el.ns == "urn:xmpp:sm:3" {
                                if let (Some(bare), Some(h)) = (&authed_bare, el.attr("h").and_then(|s| s.parse::<u32>().ok())) {
                                    state.lock().unwrap().last_client_sm_h.insert(bare.clone(), h);
                                }
                                continue;
                            }

                            if matches!(el.name.as_str(), "iq" | "message" | "presence") {
                                inbound_h = inbound_h.wrapping_add(1);
                            }

                            {
                                let mut st = state.lock().unwrap();
                                st.received_stanzas.push(el.clone());
                                let _ = st.stanza_tx.send(el.clone());
                            }

                            if el.name == "iq" && el.attr("type") == Some("set")
                                && let Some(bind) = el.child("bind", "urn:ietf:params:xml:ns:xmpp-bind")
                            {
                                let res = bind.child("resource", "urn:ietf:params:xml:ns:xmpp-bind")
                                    .map(|r| r.text())
                                    .filter(|s| !s.is_empty())
                                    .unwrap_or_else(|| "WardTest".to_string());
                                let bare = authed_bare.clone().unwrap_or_else(|| "alice@example.com".into());
                                let full = format!("{bare}/{res}");
                                bound_full = Some(full.clone());
                                {
                                    let mut st = state.lock().unwrap();
                                    st.clients.insert(bare.clone(), out_tx.clone());
                                }
                                let iq_id = el.attr("id").unwrap_or("bind-1");
                                let reply = format!(
                                    "<iq type='result' id='{iq_id}'><bind xmlns='urn:ietf:params:xml:ns:xmpp-bind'><jid>{full}</jid></bind></iq>"
                                );
                                let _ = out_tx.send(reply);
                                continue;
                            }

                            if el.name == "iq" && matches!(el.attr("type"), Some("result" | "error"))
                                && let Some(id) = el.attr("id")
                            {
                                let waiter = state.lock().unwrap().iq_waiters.remove(id);
                                if let Some(tx) = waiter {
                                    let _ = tx.send(el);
                                    continue;
                                }
                            }

                            let bare = authed_bare.as_deref().unwrap_or("alice@example.com");
                            let full = bound_full.as_deref().unwrap_or("alice@example.com/WardTest");
                            route_client_stanza(&state, &out_tx, bare, full, &el);
                        }
                    }
                }
            }
            Some(xml) = out_rx.recv() => {
                for chunk in xml.as_bytes().chunks(4096) {
                    conn.writer().write_all(chunk)?;
                    while conn.wants_write() {
                        tls_out.clear();
                        conn.write_tls(&mut tls_out)?;
                        if !tls_out.is_empty() {
                            tcp.write_all(&tls_out).await?;
                        }
                    }
                }
            }
        }

        while conn.wants_write() {
            tls_out.clear();
            conn.write_tls(&mut tls_out)?;
            if !tls_out.is_empty() {
                tcp.write_all(&tls_out).await?;
            }
        }
    }

    if let Some(bare) = authed_bare {
        state.lock().unwrap().clients.remove(&bare);
    }
    Ok(())
}

fn route_client_stanza(
    state: &Arc<Mutex<MockState>>,
    out_tx: &mpsc::UnboundedSender<String>,
    bare: &str,
    full: &str,
    el: &Element,
) {
    match el.name.as_str() {
        "iq" => route_iq(state, out_tx, bare, full, el),
        "presence" => route_presence(state, out_tx, bare, full, el),
        "message" => route_message(state, bare, full, el),
        _ => {}
    }
}

fn route_iq(
    state: &Arc<Mutex<MockState>>,
    out_tx: &mpsc::UnboundedSender<String>,
    bare: &str,
    full: &str,
    el: &Element,
) {
    let iq_type = el.attr("type").unwrap_or("");
    let id = el.attr("id").unwrap_or("");
    let to = el.attr("to").unwrap_or("");
    let to_bare = to.split('/').next().unwrap_or(to);

    // Forward client-to-client Jingle IQs and IQ result/error replies addressed to another client.
    if !to_bare.is_empty() && to_bare != bare {
        let target_tx = state.lock().unwrap().clients.get(to_bare).cloned();
        if let Some(tx) = target_tx
            && (el.child("jingle", ward_calls::NS_JINGLE).is_some()
                || matches!(iq_type, "result" | "error"))
        {
            let mut fwd = el.clone();
            fwd.attrs.insert("from".into(), full.to_string());
            let _ = tx.send(fwd.to_xml());
            return;
        }
    }

    if iq_type != "get" && iq_type != "set" {
        return;
    }

    if el.child("ping", "urn:xmpp:ping").is_some() {
        let mut res = Element::new("iq", NS_CLIENT)
            .with_attr("type", "result")
            .with_attr("id", id);
        if !to.is_empty() {
            res = res.with_attr("from", to);
        }
        let _ = out_tx.send(res.to_xml());
        return;
    }

    if let Some(_q) = el.child("query", NS_DISCO_INFO) {
        let mut q = Element::new("query", NS_DISCO_INFO);
        let features: &[&str] = if to == "conference.example.com" {
            q.add_child(
                Element::new("identity", NS_DISCO_INFO)
                    .with_attr("category", "conference")
                    .with_attr("type", "text")
                    .with_attr("name", "Ward MUC"),
            );
            &["http://jabber.org/protocol/muc", "urn:xmpp:mam:2"]
        } else if to == "upload.example.com" {
            q.add_child(
                Element::new("identity", NS_DISCO_INFO)
                    .with_attr("category", "store")
                    .with_attr("type", "file")
                    .with_attr("name", "HTTP Upload"),
            );
            &["urn:xmpp:http:upload:0"]
        } else if to.starts_with("room@") {
            q.add_child(
                Element::new("identity", NS_DISCO_INFO)
                    .with_attr("category", "conference")
                    .with_attr("type", "text")
                    .with_attr("name", "Test Room"),
            );
            &[
                "http://jabber.org/protocol/muc",
                "muc_nonanonymous",
                "urn:xmpp:mam:2",
                "urn:xmpp:occupant-id:0",
            ]
        } else {
            q.add_child(
                Element::new("identity", NS_DISCO_INFO)
                    .with_attr("category", "server")
                    .with_attr("type", "im")
                    .with_attr("name", "MockXMPP"),
            );
            &[
                "http://jabber.org/protocol/disco#info",
                "http://jabber.org/protocol/disco#items",
                "urn:xmpp:carbons:2",
                "urn:xmpp:mam:2",
                "urn:xmpp:blocking",
                "urn:xmpp:ping",
                "http://jabber.org/protocol/pubsub#publish",
                "http://jabber.org/protocol/pubsub#publish-options",
            ]
        };
        for f in features {
            q.add_child(Element::new("feature", NS_DISCO_INFO).with_attr("var", *f));
        }
        let mut res = Element::new("iq", NS_CLIENT)
            .with_attr("type", "result")
            .with_attr("id", id);
        if !to.is_empty() {
            res = res.with_attr("from", to);
        }
        res.add_child(q);
        let _ = out_tx.send(res.to_xml());
        return;
    }

    if el.child("query", NS_DISCO_ITEMS).is_some() {
        let mut q = Element::new("query", NS_DISCO_ITEMS);
        q.add_child(
            Element::new("item", NS_DISCO_ITEMS)
                .with_attr("jid", "conference.example.com")
                .with_attr("name", "Conference"),
        );
        q.add_child(
            Element::new("item", NS_DISCO_ITEMS)
                .with_attr("jid", "upload.example.com")
                .with_attr("name", "Upload"),
        );
        let mut res = Element::new("iq", NS_CLIENT)
            .with_attr("type", "result")
            .with_attr("id", id)
            .with_attr("from", to);
        res.add_child(q);
        let _ = out_tx.send(res.to_xml());
        return;
    }

    if let Some(q) = el.child("query", "jabber:iq:roster") {
        let mut st = state.lock().unwrap();
        if iq_type == "get" {
            let items = st.rosters.get(bare).cloned().unwrap_or_default();
            let mut rq = Element::new("query", "jabber:iq:roster");
            for it in items {
                rq.add_child(
                    Element::new("item", "jabber:iq:roster")
                        .with_attr("jid", &it.jid)
                        .with_attr("name", &it.name)
                        .with_attr("subscription", &it.subscription),
                );
            }
            let mut res = Element::new("iq", NS_CLIENT)
                .with_attr("type", "result")
                .with_attr("id", id);
            res.add_child(rq);
            let _ = out_tx.send(res.to_xml());
        } else if iq_type == "set" {
            for item in q.children("item", "jabber:iq:roster") {
                let jid = item.attr("jid").unwrap_or("").to_string();
                let name = item.attr("name").unwrap_or("").to_string();
                let sub = item.attr("subscription").unwrap_or("none").to_string();
                let list = st.rosters.entry(bare.to_string()).or_default();
                list.retain(|r| r.jid != jid);
                if sub != "remove" {
                    list.push(RosterEntry { jid, name, subscription: sub });
                }
            }
            let res = Element::new("iq", NS_CLIENT)
                .with_attr("type", "result")
                .with_attr("id", id);
            let _ = out_tx.send(res.to_xml());
        }
        return;
    }

    if el.child("blocklist", "urn:xmpp:blocking").is_some() {
        let list = state.lock().unwrap().blocklists.get(bare).cloned().unwrap_or_default();
        let mut rbl = Element::new("blocklist", "urn:xmpp:blocking");
        for j in list {
            rbl.add_child(Element::new("item", "urn:xmpp:blocking").with_attr("jid", &j));
        }
        let mut res = Element::new("iq", NS_CLIENT).with_attr("type", "result").with_attr("id", id);
        res.add_child(rbl);
        let _ = out_tx.send(res.to_xml());
        return;
    }
    if let Some(bl) = el.child("block", "urn:xmpp:blocking") {
        let mut st = state.lock().unwrap();
        let list = st.blocklists.entry(bare.to_string()).or_default();
        for item in bl.children("item", "urn:xmpp:blocking") {
            if let Some(j) = item.attr("jid")
                && !list.iter().any(|x| x == j)
            {
                list.push(j.to_string());
            }
        }
        let res = Element::new("iq", NS_CLIENT).with_attr("type", "result").with_attr("id", id);
        let _ = out_tx.send(res.to_xml());
        return;
    }
    if let Some(ubl) = el.child("unblock", "urn:xmpp:blocking") {
        let mut st = state.lock().unwrap();
        let list = st.blocklists.entry(bare.to_string()).or_default();
        let items: Vec<String> = ubl
            .children("item", "urn:xmpp:blocking")
            .into_iter()
            .filter_map(|i| i.attr("jid").map(str::to_string))
            .collect();
        if items.is_empty() {
            list.clear();
        } else {
            list.retain(|j| !items.contains(j));
        }
        let res = Element::new("iq", NS_CLIENT).with_attr("type", "result").with_attr("id", id);
        let _ = out_tx.send(res.to_xml());
        return;
    }

    if let Some(ps) = el.child("pubsub", "http://jabber.org/protocol/pubsub") {
        let target_jid = if to.is_empty() { bare } else { to.split('/').next().unwrap_or(to) };
        if let Some(pub_el) = ps.child("publish", "http://jabber.org/protocol/pubsub") {
            let node = pub_el.attr("node").unwrap_or("").to_string();
            let mut st = state.lock().unwrap();
            let vec_items = st.pep.entry((target_jid.to_string(), node.clone())).or_default();
            for item in pub_el.children("item", "http://jabber.org/protocol/pubsub") {
                let item_id = item.attr("id").unwrap_or("current").to_string();
                vec_items.retain(|(k, _)| k != &item_id);
                vec_items.push((item_id, item.clone()));
            }
            let res = Element::new("iq", NS_CLIENT).with_attr("type", "result").with_attr("id", id);
            let _ = out_tx.send(res.to_xml());
            return;
        }
        if let Some(items_el) = ps.child("items", "http://jabber.org/protocol/pubsub") {
            let node = items_el.attr("node").unwrap_or("").to_string();
            let stored = state.lock().unwrap().pep.get(&(target_jid.to_string(), node.clone())).cloned();
            if let Some(items) = stored {
                let mut rps = Element::new("pubsub", "http://jabber.org/protocol/pubsub");
                let mut ritems = Element::new("items", "http://jabber.org/protocol/pubsub").with_attr("node", &node);
                for (_, item) in items {
                    ritems.add_child(item);
                }
                rps.add_child(ritems);
                let mut res = Element::new("iq", NS_CLIENT)
                    .with_attr("type", "result")
                    .with_attr("id", id)
                    .with_attr("from", target_jid);
                res.add_child(rps);
                let _ = out_tx.send(res.to_xml());
            } else {
                let mut err = Element::new("error", NS_CLIENT).with_attr("type", "cancel");
                err.add_child(Element::new("item-not-found", "urn:ietf:params:xml:ns:xmpp-stanzas"));
                let mut res = Element::new("iq", NS_CLIENT)
                    .with_attr("type", "error")
                    .with_attr("id", id)
                    .with_attr("from", target_jid);
                res.add_child(err);
                let _ = out_tx.send(res.to_xml());
            }
            return;
        }
    }

    if let Some(q) = el.child("query", "urn:xmpp:mam:2") {
        let queryid = q.attr("queryid").unwrap_or("");
        let archive_jid = if to.is_empty() { bare } else { to };
        let records = state.lock().unwrap().mam.get(archive_jid).cloned().unwrap_or_default();
        for rec in &records {
            let mut msg = Element::new("message", NS_CLIENT).with_attr("from", archive_jid);
            let mut result_el = Element::new("result", "urn:xmpp:mam:2")
                .with_attr("queryid", queryid)
                .with_attr("id", &rec.id);
            let mut fwd = Element::new("forwarded", "urn:xmpp:forward:0");
            fwd.add_child(Element::new("delay", "urn:xmpp:delay").with_attr("stamp", "2026-12-06T20:00:00Z"));
            fwd.add_child(rec.stanza.clone());
            result_el.add_child(fwd);
            msg.add_child(result_el);
            let _ = out_tx.send(msg.to_xml());
        }
        let mut fin = Element::new("fin", "urn:xmpp:mam:2").with_attr("complete", "true");
        let mut set = Element::new("set", "http://jabber.org/protocol/rsm");
        set.add_child(Element::new("count", "http://jabber.org/protocol/rsm").with_text(&records.len().to_string()));
        if let Some(first) = records.first() {
            set.add_child(Element::new("first", "http://jabber.org/protocol/rsm").with_text(&first.id));
        }
        if let Some(last) = records.last() {
            set.add_child(Element::new("last", "http://jabber.org/protocol/rsm").with_text(&last.id));
        }
        fin.add_child(set);
        let mut res = Element::new("iq", NS_CLIENT).with_attr("type", "result").with_attr("id", id);
        if !to.is_empty() {
            res = res.with_attr("from", to);
        }
        res.add_child(fin);
        let _ = out_tx.send(res.to_xml());
        return;
    }

    let mut res = Element::new("iq", NS_CLIENT).with_attr("type", "result").with_attr("id", id);
    if !to.is_empty() {
        res = res.with_attr("from", to);
    }
    let _ = out_tx.send(res.to_xml());
}

fn route_presence(
    state: &Arc<Mutex<MockState>>,
    out_tx: &mpsc::UnboundedSender<String>,
    _bare: &str,
    full: &str,
    el: &Element,
) {
    let to = el.attr("to").unwrap_or("");
    if to.contains("@conference.") && el.child("x", "http://jabber.org/protocol/muc").is_some() {
        let room_bare = to.split('/').next().unwrap_or(to);
        let my_nick = to.split('/').nth(1).unwrap_or("alice");
        let existing = state.lock().unwrap().muc_rooms.get(room_bare).cloned().unwrap_or_default();

        for (nick, occ_full) in &existing {
            let mut p = Element::new("presence", NS_CLIENT)
                .with_attr("from", &format!("{room_bare}/{nick}"))
                .with_attr("to", full);
            let mut x = Element::new("x", "http://jabber.org/protocol/muc#user");
            x.add_child(
                Element::new("item", "http://jabber.org/protocol/muc#user")
                    .with_attr("affiliation", "member")
                    .with_attr("role", "participant")
                    .with_attr("jid", occ_full),
            );
            p.add_child(x);
            let _ = out_tx.send(p.to_xml());
        }

        let mut self_p = Element::new("presence", NS_CLIENT)
            .with_attr("from", &format!("{room_bare}/{my_nick}"))
            .with_attr("to", full);
        let mut x = Element::new("x", "http://jabber.org/protocol/muc#user");
        x.add_child(
            Element::new("item", "http://jabber.org/protocol/muc#user")
                .with_attr("affiliation", "owner")
                .with_attr("role", "moderator")
                .with_attr("jid", full),
        );
        x.add_child(Element::new("status", "http://jabber.org/protocol/muc#user").with_attr("code", "110"));
        self_p.add_child(x);
        let _ = out_tx.send(self_p.to_xml());
    }
}

fn route_message(state: &Arc<Mutex<MockState>>, bare: &str, full: &str, el: &Element) {
    let to = el.attr("to").unwrap_or("");
    let to_bare = to.split('/').next().unwrap_or(to);
    let msg_type = el.attr("type").unwrap_or("chat");

    let st = state.lock().unwrap();
    if !st.auto_route_messages {
        return;
    }

    if msg_type == "groupchat" && to_bare.contains("@conference.") {
        if let Some(tx) = st.clients.get(bare) {
            let mut refl = el.clone();
            refl.attrs.insert("from".into(), format!("{to_bare}/alice"));
            refl.attrs.insert("to".into(), full.to_string());
            refl.add_child(
                Element::new("stanza-id", "urn:xmpp:sid:0")
                    .with_attr("by", to_bare)
                    .with_attr("id", &Uuid::new_v4().to_string()),
            );
            let _ = tx.send(refl.to_xml());
        }
        return;
    }

    if let Some(target_tx) = st.clients.get(to_bare)
        && to_bare != bare
    {
        let mut fwd = el.clone();
        fwd.attrs.insert("from".into(), full.to_string());
        let _ = target_tx.send(fwd.to_xml());
    }
}

// ---------------------------------------------------------------------------
// Dry-Run Tests (1..9)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn dryrun_1_session_lifecycle_sm_ping_and_xml_log() {
    let tmp = TempDirGuard::new("t1");
    let server = MockXmppServer::start().await;
    server.set_roster("alice@example.com", vec![("bob@example.com", "Bob", "both")]);
    server.set_roster("bob@example.com", vec![("alice@example.com", "Alice", "both")]);
    let core = Core::new_in_memory(tmp.paths()).unwrap();
    let _ = core.settings.set("advanced.devtools", json!(true));
    let mut events = core.subscribe();

    let aid = server.connect_account(&core, "alice@example.com", "secret").await;
    let sess = core.sessions.get(aid).unwrap();

    let acc_rt = core.accounts.get(aid).unwrap();
    if !sess.online() {
        eprintln!("[dryrun_1] account offline! state={:?} error={} kind={} hist={:?}", acc_rt.state, acc_rt.error, acc_rt.error_kind, sess.xml_history().iter().map(|x| (&x.incoming, &x.stanza)).collect::<Vec<_>>());
    }
    assert!(sess.online());
    let client = sess.need_client().unwrap();
    assert!(client.sm_enabled().await, "XEP-0198 SM should be enabled");
    assert_eq!(sess.bound_jid(), "alice@example.com/WardTest");
    let acc_rt = core.accounts.get(aid).unwrap();
    assert_eq!(acc_rt.state, AccountState::Online);

    // Outbound XEP-0199 ping via real XmppClient
    client.ping(None, Duration::from_secs(3)).await.unwrap();
    let ping_sent = server
        .wait_for_stanza(|el| el.name == "iq" && el.child("ping", "urn:xmpp:ping").is_some())
        .await;
    assert_eq!(ping_sent.attr("type"), Some("get"));

    // Inbound XEP-0199 ping from server -> client must reply result
    let mut srv_ping = Element::new("iq", NS_CLIENT)
        .with_attr("type", "get")
        .with_attr("from", "example.com")
        .with_attr("to", "alice@example.com/WardTest")
        .with_attr("id", "srv-ping-1");
    srv_ping.add_child(Element::new("ping", "urn:xmpp:ping"));
    let ping_reply = server.send_iq_to_client("alice@example.com", &srv_ping).await;
    assert_eq!(ping_reply.attr("type"), Some("result"));
    assert_eq!(ping_reply.attr("id"), Some("srv-ping-1"));

    // Server-initiated XEP-0198 <r/> -> client responds with <a h='...'/>
    server.inject_xml("alice@example.com", "<r xmlns='urn:xmpp:sm:3'/>");
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(server.state.lock().unwrap().last_client_sm_h.contains_key("alice@example.com"));

    // Live XML traffic log (xml_history + CoreEvent::XmlStanza)
    let hist = sess.xml_history();
    assert!(!hist.is_empty(), "xml_history should record stanzas");
    assert!(hist.iter().any(|e| e.incoming));
    assert!(hist.iter().any(|e| !e.incoming));

    let mut saw_xml_event = false;
    while let Ok(ev) = events.try_recv() {
        if matches!(ev, CoreEvent::XmlStanza { account_id, .. } if account_id == aid) {
            saw_xml_event = true;
            break;
        }
    }
    assert!(saw_xml_event, "CoreEvent::XmlStanza should be emitted");

    core.shutdown().await;
}

#[tokio::test]
async fn dryrun_2_disco_info_no_node_and_caps_ver() {
    let tmp = TempDirGuard::new("t2");
    let server = MockXmppServer::start().await;
    server.set_roster("alice@example.com", vec![("bob@example.com", "Bob", "both")]);
    server.set_roster("bob@example.com", vec![("alice@example.com", "Alice", "both")]);
    let core = Core::new_in_memory(tmp.paths()).unwrap();
    let aid = server.connect_account(&core, "alice@example.com", "secret").await;
    let sess = core.sessions.get(aid).unwrap();

    assert!(sess.server_features().contains("urn:xmpp:carbons:2"));
    assert!(sess.server_features().contains("urn:xmpp:mam:2"));
    assert_eq!(
        ward_core::disco::DiscoService::muc_service(&sess).as_deref(),
        Some("conference.example.com")
    );

    // 1) Disco#info query with NO node
    let mut iq_no_node = Element::new("iq", NS_CLIENT)
        .with_attr("type", "get")
        .with_attr("from", "bob@example.com/res")
        .with_attr("to", "alice@example.com/WardTest")
        .with_attr("id", "disco-none");
    iq_no_node.add_child(Element::new("query", NS_DISCO_INFO));
    let res1 = server.send_iq_to_client("alice@example.com", &iq_no_node).await;
    assert_eq!(res1.attr("type"), Some("result"), "disco#info without node must never fail");
    let q1 = res1.child("query", NS_DISCO_INFO).unwrap();
    let vars1: Vec<&str> = q1
        .children("feature", NS_DISCO_INFO)
        .into_iter()
        .filter_map(|f| f.attr("var"))
        .collect();
    assert!(vars1.contains(&"urn:xmpp:receipts"));
    assert!(vars1.contains(&"urn:xmpp:chat-markers:0"));
    assert!(vars1.contains(&"urn:xmpp:reactions:0"));

    // 2) Disco#info query with https://ward.chat#<ver>
    let ver = core.disco.caps_ver();
    let node = format!("https://ward.chat#{ver}");
    let mut iq_node = Element::new("iq", NS_CLIENT)
        .with_attr("type", "get")
        .with_attr("from", "bob@example.com/res")
        .with_attr("to", "alice@example.com/WardTest")
        .with_attr("id", "disco-ver");
    iq_node.add_child(Element::new("query", NS_DISCO_INFO).with_attr("node", &node));
    let res2 = server.send_iq_to_client("alice@example.com", &iq_node).await;
    assert_eq!(res2.attr("type"), Some("result"), "disco#info with caps node must return result");
    let q2 = res2.child("query", NS_DISCO_INFO).unwrap();
    assert_eq!(q2.attr("node"), Some(node.as_str()));

    // 3) Unknown node -> item-not-found
    let mut iq_bad = Element::new("iq", NS_CLIENT)
        .with_attr("type", "get")
        .with_attr("from", "bob@example.com/res")
        .with_attr("to", "alice@example.com/WardTest")
        .with_attr("id", "disco-bad");
    iq_bad.add_child(Element::new("query", NS_DISCO_INFO).with_attr("node", "https://ward.chat#WRONG"));
    let res3 = server.send_iq_to_client("alice@example.com", &iq_bad).await;
    assert_eq!(res3.attr("type"), Some("error"));

    core.shutdown().await;
}

#[tokio::test]
async fn dryrun_3_roster_presence_blocking_and_requests() {
    let tmp = TempDirGuard::new("t3");
    let server = MockXmppServer::start().await;
    server.set_roster("alice@example.com", vec![("bob@example.com", "Bob", "both")]);
    server.set_roster("bob@example.com", vec![("alice@example.com", "Alice", "both")]);
    server.set_roster(
        "alice@example.com",
        vec![
            ("bob@example.com", "Bob", "both"),
            ("carol@example.com", "Carol", "both"),
        ],
    );

    let core = Core::new_in_memory(tmp.paths()).unwrap();
    let aid = server.connect_account(&core, "alice@example.com", "secret").await;
    let sess = core.sessions.get(aid).unwrap();

    let bob = core.roster.contacts.get(aid, "bob@example.com").expect("bob should be in roster");
    assert_eq!(bob.row.name, "Bob");
    assert_eq!(bob.row.subscription, "both");

    // Presence update for Bob
    let mut pres = Element::new("presence", NS_CLIENT)
        .with_attr("from", "bob@example.com/phone")
        .with_attr("to", "alice@example.com/WardTest");
    pres.add_child(Element::new("show", NS_CLIENT).with_text("away"));
    pres.add_child(Element::new("status", NS_CLIENT).with_text("In a meeting"));
    server.inject_stanza("alice@example.com", &pres);
    tokio::time::sleep(Duration::from_millis(80)).await;
    let bob = core.roster.contacts.get(aid, "bob@example.com").unwrap();
    assert_eq!(bob.resources.get("phone").map(|r| r.show.as_str()), Some("away"));
    assert_eq!(bob.resources.get("phone").map(|r| r.status.as_str()), Some("In a meeting"));

    // XEP-0191 Blocking + Unblocking
    core.roster.block(&sess, "carol@example.com", false).await.unwrap();
    assert!(core.roster.is_blocked(aid, "carol@example.com"));
    server
        .wait_for_stanza(|el| el.name == "iq" && el.child("block", "urn:xmpp:blocking").is_some())
        .await;
    core.roster.unblock(&sess, "carol@example.com").await.unwrap();
    assert!(!core.roster.is_blocked(aid, "carol@example.com"));

    // Inbound subscription request -> accept
    let sub_req = Element::new("presence", NS_CLIENT)
        .with_attr("from", "dave@example.com")
        .with_attr("to", "alice@example.com")
        .with_attr("type", "subscribe");
    server.inject_stanza("alice@example.com", &sub_req);
    tokio::time::sleep(Duration::from_millis(80)).await;
    assert!(core.requests.find(aid, "dave@example.com").is_some());
    core.accept_request(aid, "dave@example.com").await.unwrap();
    assert!(core.requests.find(aid, "dave@example.com").is_none());
    server
        .wait_for_stanza(|el| {
            el.name == "presence"
                && el.attr("to") == Some("dave@example.com")
                && el.attr("type") == Some("subscribed")
        })
        .await;

    core.shutdown().await;
}

#[tokio::test]
async fn dryrun_4_ward_pq_1to1_roundtrip_sce_interop_heal_and_rich_extensions() {
    let tmp_a = TempDirGuard::new("t4a");
    let tmp_b = TempDirGuard::new("t4b");
    let server = MockXmppServer::start().await;
    server.set_roster("alice@example.com", vec![("bob@example.com", "Bob", "both")]);
    server.set_roster("bob@example.com", vec![("alice@example.com", "Alice", "both")]);

    let core_a = Core::new_in_memory(tmp_a.paths()).unwrap();
    let core_b = Core::new_in_memory(tmp_b.paths()).unwrap();

    let aid_a = server.connect_account(&core_a, "alice@example.com", "pw").await;
    let aid_b = server.connect_account(&core_b, "bob@example.com", "pw").await;

    let sess_a = core_a.sessions.get(aid_a).unwrap();
    let sess_b = core_b.sessions.get(aid_b).unwrap();
    core_a.pq.refresh_devices(&sess_a, "bob@example.com", true).await.unwrap();
    core_b.pq.refresh_devices(&sess_b, "alice@example.com", true).await.unwrap();
    for d in core_a.pq.list_devices(&sess_a, "bob@example.com", false).await.unwrap() {
        core_a.pq.trust_device(aid_a, "bob@example.com", d.device_id as u32, "trusted").await.unwrap();
    }
    for d in core_b.pq.list_devices(&sess_b, "alice@example.com", false).await.unwrap() {
        core_b.pq.trust_device(aid_b, "alice@example.com", d.device_id as u32, "trusted").await.unwrap();
    }

    let chat_ab = core_a
        .chats
        .get_or_create(aid_a, "bob@example.com", "chat", "Bob", true, false)
        .await
        .unwrap();
    let chat_ba = core_b
        .chats
        .get_or_create(aid_b, "alice@example.com", "chat", "Alice", true, false)
        .await
        .unwrap();

    // 1) 1:1 PQ message roundtrip Alice -> MockServer -> Bob
    let sent = core_a
        .messaging
        .send_text(&chat_ab, "Hello Bob via Ward PQ!", None, false)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;

    let bob_msgs = core_b.chats.load_page(chat_ba.row.id, 20).await.unwrap();
    assert!(
        bob_msgs.iter().any(|m| m.row.body == "Hello Bob via Ward PQ!" && m.row.encryption == "pq"),
        "Bob should decrypt Alice's PQ message"
    );

    // 2) Delivery receipt (XEP-0184) + Displayed marker (XEP-0333)
    core_b.messaging.mark_read(chat_ba.row.id).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let alice_msgs = core_a.chats.load_page(chat_ab.row.id, 20).await.unwrap();
    let alice_sent_view = alice_msgs.iter().find(|m| m.row.id == sent.row.id).unwrap().clone();
    assert!(
        alice_sent_view.row.status >= message_status::DELIVERED,
        "Alice should receive receipt/displayed status, got: {}",
        alice_sent_view.row.status
    );

    // 3) Correction (XEP-0308), Reaction (XEP-0444), Retraction (XEP-0424)
    core_a
        .messaging
        .correct(&chat_ab, &alice_sent_view, "Hello Bob (edited)!")
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let bob_msgs = core_b.chats.load_page(chat_ba.row.id, 20).await.unwrap();
    let bob_msg_view = bob_msgs.iter().find(|m| m.row.edited).expect("Bob should see edited message").clone();
    assert_eq!(bob_msg_view.row.body, "Hello Bob (edited)!");

    core_b.messaging.react(&chat_ba, &bob_msg_view, "👍").await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let alice_msgs = core_a.chats.load_page(chat_ab.row.id, 20).await.unwrap();
    let alice_msg_view = alice_msgs.iter().find(|m| m.row.id == sent.row.id).unwrap().clone();
    assert!(alice_msg_view.reactions.iter().any(|r| r.emoji == "👍"), "Alice should see reaction");

    core_a.messaging.retract(&chat_ab, &alice_msg_view).await.unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let bob_msgs = core_b.chats.load_page(chat_ba.row.id, 20).await.unwrap();
    assert!(bob_msgs.iter().any(|m| m.row.retracted != 0), "Bob should see retraction");

    // 4) Reply + Fallback (XEP-0461 + XEP-0428) + Typing indicator (XEP-0085)
    core_a.messaging.set_chat_state(chat_ab.row.id, "composing", true).await;
    server
        .wait_for_stanza(|el| el.name == "message" && el.child("composing", "http://jabber.org/protocol/chatstates").is_some())
        .await;

    core_a
        .messaging
        .send_text(&chat_ab, "Replying to you", Some(&alice_msg_view), false)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let bob_msgs = core_b.chats.load_page(chat_ba.row.id, 20).await.unwrap();
    assert!(bob_msgs.iter().any(|m| m.row.body == "Replying to you" && !m.row.reply_to.is_empty()));

    // 5) Python ElementTree hoisted-prefix SCE interop check
    let hoisted_sce = concat!(
        "<ns0:envelope xmlns:ns0=\"urn:xmpp:sce:1\" xmlns:ns1=\"urn:xmpp:reactions:0\" xmlns:ns2=\"urn:xmpp:hints\">",
        "<ns0:content>",
        "<body xmlns=\"jabber:client\">Hoisted SCE body</body>",
        "<ns1:reactions id=\"orig-1\"><ns1:reaction>🔥</ns1:reaction></ns1:reactions>",
        "<ns2:store/>",
        "</ns0:content>",
        "<ns0:rpad>pad</ns0:rpad>",
        "<ns0:from jid=\"bob@example.com\"/>",
        "<ns0:time stamp=\"2026-12-06T20:00:00Z\"/>",
        "</ns0:envelope>"
    );
    let env_el = Element::from_xml(hoisted_sce).expect("parse hoisted SCE envelope");
    let content_el = env_el.child("content", "urn:xmpp:sce:1").unwrap();
    let inner_xml: Vec<String> = content_el
        .children
        .iter()
        .filter_map(|n| match n {
            ward_xmpp::Node::Element(e) => Some(e.to_xml()),
            _ => None,
        })
        .collect();
    let mut enc_msg = Element::new("message", NS_CLIENT)
        .with_attr("from", "bob@example.com/res")
        .with_attr("to", "alice@example.com")
        .with_attr("type", "chat")
        .with_attr("id", "hoisted-1");
    enc_msg.add_child(Element::new("encrypted", NS_PQ));
    let pm = parse_message(&enc_msg);
    let mut inc = IncomingMessage::new(pm, false, "bob@example.com".to_string(), now_ms(), "live", "");
    apply_sce_content_xml(&mut inc, enc_msg, &inner_xml);
    assert_eq!(inc.pm.body.as_deref(), Some("Hoisted SCE body"));
    assert!(inc.pm.reactions.is_some());

    // 6) Self-heal from tie-break winner (simultaneous PQXDH init)
    let own_a = core_a.pq.ensure_ready(aid_a, "alice@example.com", None, false).await.unwrap().device_id;
    let own_b = core_b.pq.ensure_ready(aid_b, "bob@example.com", None, false).await.unwrap().device_id;
    let (ct_ab, hdr_ab, _) = core_a
        .pq
        .encrypt_payload_for_targets(aid_a, "alice@example.com", &[("bob@example.com".into(), own_b, None)], b"tie-ab")
        .await
        .unwrap();
    let (ct_ba, hdr_ba, _) = core_b
        .pq
        .encrypt_payload_for_targets(aid_b, "bob@example.com", &[("alice@example.com".into(), own_a, None)], b"tie-ba")
        .await
        .unwrap();
    let (dec_b, _, fp_b) = core_b
        .pq
        .decrypt_raw_for_device(aid_b, "bob@example.com", "alice@example.com", own_a, &hdr_ab[0].kex, &hdr_ab[0].envelope_b64, ct_ab.as_deref())
        .await
        .unwrap();
    assert!(!fp_b.is_empty());
    assert_eq!(dec_b.as_deref(), Some(b"tie-ab".as_slice()));
    let (dec_a, _, fp_a) = core_a
        .pq
        .decrypt_raw_for_device(aid_a, "alice@example.com", "bob@example.com", own_b, &hdr_ba[0].kex, &hdr_ba[0].envelope_b64, ct_ba.as_deref())
        .await
        .unwrap();
    assert!(!fp_a.is_empty());
    assert_eq!(dec_a.as_deref(), Some(b"tie-ba".as_slice()));

    core_a.shutdown().await;
    core_b.shutdown().await;
}

#[tokio::test]
async fn dryrun_5_saved_messages_and_reflected_carbon() {
    let tmp = TempDirGuard::new("t5");
    let server = MockXmppServer::start().await;
    server.set_roster("alice@example.com", vec![("bob@example.com", "Bob", "both")]);
    server.set_roster("bob@example.com", vec![("alice@example.com", "Alice", "both")]);
    let core = Core::new_in_memory(tmp.paths()).unwrap();
    let aid = server.connect_account(&core, "alice@example.com", "pw").await;

    let chat = core
        .chats
        .get_or_create(aid, "alice@example.com", "chat", "Saved Messages", true, false)
        .await
        .unwrap();
    assert!(!chat.row.is_request);

    let sent = core
        .messaging
        .send_text(&chat, "Note to self", None, false)
        .await
        .unwrap();

    // Inject reflected Carbons <sent> copy from server (own bare JID, same xmpp_id)
    let mut carbon_msg = Element::new("message", NS_CLIENT)
        .with_attr("from", "alice@example.com")
        .with_attr("to", "alice@example.com/WardTest");
    let mut sent_el = Element::new("sent", "urn:xmpp:carbons:2");
    let mut fwd = Element::new("forwarded", "urn:xmpp:forward:0");
    let mut inner = Element::new("message", NS_CLIENT)
        .with_attr("from", "alice@example.com/WardTest")
        .with_attr("to", "alice@example.com")
        .with_attr("type", "chat")
        .with_attr("id", sent.row.msg_id.as_deref().unwrap_or(""));
    inner.add_child(Element::new("body", NS_CLIENT).with_text("Note to self"));
    fwd.add_child(inner);
    sent_el.add_child(fwd);
    carbon_msg.add_child(sent_el);
    server.inject_stanza("alice@example.com", &carbon_msg);
    tokio::time::sleep(Duration::from_millis(120)).await;

    let chat_after = core.chats.get(chat.row.id).unwrap();
    assert!(!chat_after.row.is_request, "Saved Messages must never become a request");
    let msgs = core.chats.load_page(chat.row.id, 20).await.unwrap();
    assert_eq!(msgs.len(), 1, "Reflected carbon copy must not duplicate Saved Message");
    assert!(msgs[0].row.error.is_empty());

    core.shutdown().await;
}

#[tokio::test]
async fn dryrun_6_omemo2_and_legacy_omemo_pep_and_roundtrip() {
    let tmp_a = TempDirGuard::new("t6a");
    let tmp_b = TempDirGuard::new("t6b");
    let server = MockXmppServer::start().await;
    server.set_roster("alice@example.com", vec![("bob@example.com", "Bob", "both")]);
    server.set_roster("bob@example.com", vec![("alice@example.com", "Alice", "both")]);

    let core_a = Core::new_in_memory(tmp_a.paths()).unwrap();
    let core_b = Core::new_in_memory(tmp_b.paths()).unwrap();
    let aid_a = server.connect_account(&core_a, "alice@example.com", "pw").await;
    let aid_b = server.connect_account(&core_b, "bob@example.com", "pw").await;

    let sess_a = core_a.sessions.get(aid_a).unwrap();
    let sess_b = core_b.sessions.get(aid_b).unwrap();

    {
        let st = server.state.lock().unwrap();
        assert!(st.pep.contains_key(&("alice@example.com".into(), "urn:xmpp:omemo:2:devices".into())));
        assert!(st.pep.contains_key(&("bob@example.com".into(), "urn:xmpp:omemo:2:devices".into())));
        assert!(st.pep.contains_key(&("bob@example.com".into(), "eu.siacs.conversations.axolotl.devicelist".into())));
    }

    core_a.omemo.refresh(&sess_a, "bob@example.com", true).await.unwrap();
    core_b.omemo.refresh(&sess_b, "alice@example.com", true).await.unwrap();
    assert!(core_a.omemo.has_peer_devices(aid_a, "bob@example.com"));
    for d in core_a.omemo.list_devices(aid_a, "alice@example.com", "bob@example.com").await.unwrap() {
        core_a.omemo.set_trust(aid_a, "alice@example.com", "bob@example.com", d.device_id as u32, ward_omemo::TrustLevel::Verified).await.unwrap();
    }
    for d in core_b.omemo.list_devices(aid_b, "bob@example.com", "alice@example.com").await.unwrap() {
        core_b.omemo.set_trust(aid_b, "bob@example.com", "alice@example.com", d.device_id as u32, ward_omemo::TrustLevel::Verified).await.unwrap();
    }
    core_a.omemo.refresh(&sess_a, "bob@example.com", true).await.unwrap();
    core_b.omemo.refresh(&sess_b, "alice@example.com", true).await.unwrap();

    // OMEMO 2 roundtrip
    let chat_ab = core_a.chats.get_or_create(aid_a, "bob@example.com", "chat", "Bob", true, false).await.unwrap();
    core_a.chats.set_encryption(chat_ab.row.id, "omemo2").await.unwrap();
    let chat_ab = core_a.chats.get(chat_ab.row.id).unwrap();
    assert_eq!(
        core_a.omemo.choose_send_version(aid_a, &["bob@example.com".into()], "omemo2", false),
        OmemoVersion::Omemo2
    );

    // Body-less <displayed/> marker in OMEMO 2 chat: encrypted with OMEMO 2 and NO fallback <body>
    let mut displayed = sess_a.new_message("bob@example.com", "chat", None);
    displayed.add_child(
        Element::new("displayed", ward_xmpp::stanzas::NS_MARKERS).with_attr("id", "m1"),
    );
    let (enc_disp, enc_label) = core_a.e2e.encrypt(&sess_a, &chat_ab, &displayed).await.unwrap();
    assert_eq!(enc_label, "omemo2");
    assert!(enc_disp.child("encrypted", ward_omemo::NS_OMEMO2).is_some());
    assert!(
        enc_disp.child("body", NS_CLIENT).is_none(),
        "body-less encrypted stanza must not attach fallback <body>"
    );

    core_a.messaging.send_text(&chat_ab, "Secret OMEMO2", None, false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let chat_ba = core_b.chats.find(aid_b, "alice@example.com", "chat").unwrap();
    let bob_msgs = core_b.chats.load_page(chat_ba.row.id, 20).await.unwrap();
    assert!(
        bob_msgs.iter().any(|m| m.row.body == "Secret OMEMO2" && m.row.encryption.starts_with("omemo")),
        "bob_msgs={:?}",
        bob_msgs.iter().map(|m| (&m.row.body, &m.row.encryption, &m.row.error)).collect::<Vec<_>>()
    );

    // Legacy OMEMO roundtrip
    core_a.chats.set_encryption(chat_ab.row.id, "omemo-legacy").await.unwrap();
    let chat_ab = core_a.chats.get(chat_ab.row.id).unwrap();
    assert_eq!(
        core_a.omemo.choose_send_version(aid_a, &["bob@example.com".into()], "omemo-legacy", false),
        OmemoVersion::Legacy
    );
    let (leg_disp, leg_label) = core_a.e2e.encrypt(&sess_a, &chat_ab, &displayed).await.unwrap();
    assert!(leg_label.is_empty());
    assert!(leg_disp.child("encrypted", ward_omemo::NS_OMEMO2).is_none());
    assert!(leg_disp.child("body", NS_CLIENT).is_none());
    assert!(leg_disp.child("displayed", ward_xmpp::stanzas::NS_MARKERS).is_some());

    // Default encryption with a Legacy-only peer device alongside OMEMO 2: <displayed/> must stay
    // unencrypted and never upgrade to OMEMO 2.
    core_a.chats.set_encryption(chat_ab.row.id, "default").await.unwrap();
    let chat_ab_default = core_a.chats.get(chat_ab.row.id).unwrap();
    let mut mixed_devs = core_a
        .omemo
        .refresh(&sess_a, "bob@example.com", false)
        .await
        .unwrap();
    mixed_devs.push(ward_omemo::session::DeviceInfo {
        jid: "bob@example.com".to_string(),
        device_id: 999_001,
        fingerprint: String::new(),
        label: None,
        trust: ward_omemo::TrustLevel::Blind,
        active: true,
        own: false,
        this_device: false,
        versions: vec![OmemoVersion::Legacy],
    });
    core_a.omemo.set_cached_devices(aid_a, "bob@example.com", mixed_devs);
    let (def_disp, def_label) = core_a.e2e.encrypt(&sess_a, &chat_ab_default, &displayed).await.unwrap();
    assert!(def_label.is_empty());
    assert!(def_disp.child("encrypted", ward_omemo::NS_OMEMO2).is_none());
    assert!(def_disp.child("body", NS_CLIENT).is_none());
    assert!(def_disp.child("displayed", ward_xmpp::stanzas::NS_MARKERS).is_some());

    core_a.messaging.send_text(&chat_ab, "Secret Legacy OMEMO", None, false).await.unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    let bob_msgs = core_b.chats.load_page(chat_ba.row.id, 20).await.unwrap();
    assert!(bob_msgs.iter().any(|m| m.row.body == "Secret Legacy OMEMO" && m.row.encryption.starts_with("omemo")));

    core_a.shutdown().await;
    core_b.shutdown().await;
}

#[tokio::test]
async fn dryrun_7_muc_join_occupants_message_reflection_moderation_invite() {
    let tmp = TempDirGuard::new("t7");
    let server = MockXmppServer::start().await;
    server.set_roster("alice@example.com", vec![("bob@example.com", "Bob", "both")]);
    server.set_roster("bob@example.com", vec![("alice@example.com", "Alice", "both")]);
    server.seed_muc_occupant("room@conference.example.com", "bob", "bob@example.com/res");

    let core = Core::new_in_memory(tmp.paths()).unwrap();
    let aid = server.connect_account(&core, "alice@example.com", "pw").await;
    let sess = core.sessions.get(aid).unwrap();

    let chat = core
        .muc
        .join(&sess, "room@conference.example.com", "alice", "", true)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;

    let occupants = core.muc.list_occupants(aid, "room@conference.example.com");
    assert!(occupants.iter().any(|o| o.nick == "bob"));
    assert!(occupants.iter().any(|o| o.nick == "alice"));

    let _sent = core
        .messaging
        .send_text(&chat, "Hello MUC!", None, false)
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(150)).await;
    let msgs = core.chats.load_page(chat.row.id, 20).await.unwrap();
    assert_eq!(msgs.iter().filter(|m| m.row.body == "Hello MUC!").count(), 1);
    let stanza_id = msgs[0].row.stanza_id.clone().unwrap_or_default();
    assert!(!stanza_id.is_empty(), "Reflected MUC message should record stanza-id");

    // Moderation (XEP-0425)
    let mut mod_msg = Element::new("message", NS_CLIENT)
        .with_attr("from", "room@conference.example.com")
        .with_attr("to", "alice@example.com/WardTest")
        .with_attr("type", "groupchat");
    let mut apply = Element::new("apply-to", "urn:xmpp:fasten:0").with_attr("id", &stanza_id);
    let mut moderated = Element::new("moderated", "urn:xmpp:message-moderate:0").with_attr("by", "room@conference.example.com/mod");
    moderated.add_child(Element::new("retract", "urn:xmpp:message-retract:0"));
    apply.add_child(moderated);
    mod_msg.add_child(apply);
    server.inject_stanza("alice@example.com", &mod_msg);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let msgs_after = core.chats.load_page(chat.row.id, 20).await.unwrap();
    assert!(msgs_after[0].row.retracted != 0, "Moderated message must be marked retracted");

    // Outbound direct invite (XEP-0249)
    core.muc
        .invite(&sess, "room@conference.example.com", "bob@example.com", "Join us!", false)
        .await
        .unwrap();
    server
        .wait_for_stanza(|el| el.name == "message" && el.child("x", "jabber:x:conference").is_some())
        .await;

    // Inbound direct invite creates muc_invite request
    let mut inv = Element::new("message", NS_CLIENT)
        .with_attr("from", "bob@example.com/res")
        .with_attr("to", "alice@example.com");
    inv.add_child(
        Element::new("x", "jabber:x:conference")
            .with_attr("jid", "other@conference.example.com")
            .with_attr("reason", "Come chat"),
    );
    server.inject_stanza("alice@example.com", &inv);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(core.requests.find(aid, "other@conference.example.com").is_some());

    core.shutdown().await;
}

#[tokio::test]
async fn dryrun_8_mam_catchup_carbons_and_spoofing_rejection() {
    let tmp = TempDirGuard::new("t8");
    let server = MockXmppServer::start().await;
    server.set_roster("alice@example.com", vec![("bob@example.com", "Bob", "both")]);
    server.set_roster("bob@example.com", vec![("alice@example.com", "Alice", "both")]);

    let mut archived = Element::new("message", NS_CLIENT)
        .with_attr("from", "bob@example.com/res")
        .with_attr("to", "alice@example.com")
        .with_attr("type", "chat")
        .with_attr("id", "mam-msg-1");
    archived.add_child(Element::new("body", NS_CLIENT).with_text("Archived from MAM"));
    server.seed_mam("alice@example.com", vec![("mam-1".into(), archived)]);

    let core = Core::new_in_memory(tmp.paths()).unwrap();
    let aid = server.connect_account(&core, "alice@example.com", "pw").await;
    let sess = core.sessions.get(aid).unwrap();

    core.history.catch_up(&sess, None, true).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let chat = core.chats.find(aid, "bob@example.com", "chat").expect("MAM should create chat");
    let msgs = core.chats.load_page(chat.row.id, 20).await.unwrap();
    assert!(msgs.iter().any(|m| m.row.body == "Archived from MAM"));

    // Valid Carbon <received> (outer from == own bare JID)
    let mut valid_carbon = Element::new("message", NS_CLIENT)
        .with_attr("from", "alice@example.com")
        .with_attr("to", "alice@example.com/WardTest");
    let mut recv = Element::new("received", "urn:xmpp:carbons:2");
    let mut fwd = Element::new("forwarded", "urn:xmpp:forward:0");
    let mut inner = Element::new("message", NS_CLIENT)
        .with_attr("from", "bob@example.com/res")
        .with_attr("to", "alice@example.com")
        .with_attr("type", "chat")
        .with_attr("id", "carbon-ok-1");
    inner.add_child(Element::new("body", NS_CLIENT).with_text("Valid carbon"));
    fwd.add_child(inner);
    recv.add_child(fwd);
    valid_carbon.add_child(recv);
    server.inject_stanza("alice@example.com", &valid_carbon);

    // Spoofed Carbon (outer from != own bare JID) -> MUST be rejected!
    let mut spoof_carbon = Element::new("message", NS_CLIENT)
        .with_attr("from", "evil@attacker.com")
        .with_attr("to", "alice@example.com/WardTest");
    let mut recv2 = Element::new("received", "urn:xmpp:carbons:2");
    let mut fwd2 = Element::new("forwarded", "urn:xmpp:forward:0");
    let mut inner2 = Element::new("message", NS_CLIENT)
        .with_attr("from", "bob@example.com/res")
        .with_attr("to", "alice@example.com")
        .with_attr("type", "chat")
        .with_attr("id", "carbon-spoof-1");
    inner2.add_child(Element::new("body", NS_CLIENT).with_text("SPOOFED CARBON"));
    fwd2.add_child(inner2);
    recv2.add_child(fwd2);
    spoof_carbon.add_child(recv2);
    server.inject_stanza("alice@example.com", &spoof_carbon);

    // Spoofed MAM result (outer from != own bare JID / MUC room) -> MUST be rejected!
    let mut spoof_mam = Element::new("message", NS_CLIENT)
        .with_attr("from", "evil@attacker.com")
        .with_attr("to", "alice@example.com/WardTest");
    let mut res = Element::new("result", "urn:xmpp:mam:2").with_attr("id", "spoof-mam-1");
    let mut fwd3 = Element::new("forwarded", "urn:xmpp:forward:0");
    let mut inner3 = Element::new("message", NS_CLIENT)
        .with_attr("from", "bob@example.com/res")
        .with_attr("to", "alice@example.com")
        .with_attr("type", "chat")
        .with_attr("id", "mam-spoof-1");
    inner3.add_child(Element::new("body", NS_CLIENT).with_text("SPOOFED MAM"));
    fwd3.add_child(inner3);
    res.add_child(fwd3);
    spoof_mam.add_child(res);
    server.inject_stanza("alice@example.com", &spoof_mam);
    tokio::time::sleep(Duration::from_millis(120)).await;

    let msgs = core.chats.load_page(chat.row.id, 20).await.unwrap();
    assert!(msgs.iter().any(|m| m.row.body == "Valid carbon"));
    assert!(!msgs.iter().any(|m| m.row.body == "SPOOFED CARBON"));
    assert!(!msgs.iter().any(|m| m.row.body == "SPOOFED MAM"));

    core.shutdown().await;
}

#[tokio::test]
async fn dryrun_9_scheduled_fts5_retention_files_jingle_calls() {
    let tmp = TempDirGuard::new("t9");
    let server = MockXmppServer::start().await;
    server.set_roster("alice@example.com", vec![("bob@example.com", "Bob", "both")]);
    server.set_roster("bob@example.com", vec![("alice@example.com", "Alice", "both")]);
    let core = Core::new_in_memory(tmp.paths()).unwrap();
    let aid = server.connect_account(&core, "alice@example.com", "pw").await;

    let chat = core
        .chats
        .get_or_create(aid, "bob@example.com", "chat", "Bob", true, false)
        .await
        .unwrap();
    core.chats.set_encryption(chat.row.id, "plain").await.unwrap();
    let chat = core.chats.get(chat.row.id).unwrap();

    // 1) Scheduled messages
    let due_ts = now_ms() - 1000;
    let _sched = core
        .messaging
        .schedule_message(chat.row.id, "Scheduled hello", due_ts, None, false);
    assert_eq!(core.messaging.scheduled_for(chat.row.id).len(), 1);
    let dispatched = core.messaging.dispatch_due_scheduled().await;
    assert_eq!(dispatched, 1);
    assert!(core.messaging.scheduled_for(chat.row.id).is_empty());
    server
        .wait_for_stanza(|el| el.name == "message" && el.attr("to") == Some("bob@example.com"))
        .await;

    // 2) FTS5 search
    core.messaging
        .send_text(&chat, "Quantum cryptography dryrun token", None, false)
        .await
        .unwrap();
    let hits = core.search.search("cryptography", Some(chat.row.id), 10).await.unwrap();
    assert!(!hits.is_empty(), "FTS5 search should find indexed message");

    // 3) Retention cleanup
    let future_cutoff = now_ms() + 60_000;
    let deleted = core.chats.apply_retention(chat.row.id, aid, future_cutoff).await.unwrap();
    assert!(deleted >= 1, "Retention cleanup should remove old messages");

    // 4) AES-GCM encrypted file transfer helpers
    let src_file = tmp.paths().cache_dir.join("secret.txt");
    let enc_file = tmp.paths().cache_dir.join("secret.enc");
    std::fs::write(&src_file, b"Confidential attachment payload").unwrap();
    let (key, iv) = encrypt_file(&src_file, &enc_file).unwrap();
    let url = build_aesgcm("https://upload.example.com/files/blob.bin", &iv, &key).unwrap();
    let parsed = parse_aesgcm(&url).unwrap();
    assert_eq!(parsed.https_url, "https://upload.example.com/files/blob.bin");
    let mut pm_el = Element::new("message", NS_CLIENT);
    pm_el.add_child(Element::new("body", NS_CLIENT).with_text(&url));
    let pm = parse_message(&pm_el);
    assert_eq!(extract_body_aesgcm(&pm), vec![url.clone()]);
    assert_eq!(safe_name("../../evil?.txt"), "evil.txt");
    let hash = sha256_file(&src_file).unwrap();
    assert_eq!(hash.len(), 64);

    let dec_path = tmp.paths().cache_dir.join("decrypted.txt");
    decrypt_file(&enc_file, &dec_path, &parsed.key, &parsed.iv).unwrap();
    assert_eq!(std::fs::read(&dec_path).unwrap(), b"Confidential attachment payload");

    // 5) Jingle JMI call state machine
    let call_pump = core.calls.start_event_pump().await;
    let call = core
        .calls
        .start_call(aid, "bob@example.com", false)
        .await
        .unwrap();
    assert_eq!(call.state, CallState::Proposing);
    server
        .wait_for_stanza(|el| el.name == "message" && el.child("propose", ward_calls::NS_JMI).is_some())
        .await;
    core.calls.hang_up(aid, &call.sid).await.unwrap();
    server
        .wait_for_stanza(|el| el.name == "message" && el.child("retract", ward_calls::NS_JMI).is_some())
        .await;
    assert!(core.calls.get_call_info(aid, &call.sid).await.is_none());
    call_pump.abort();

    core.shutdown().await;
}

#[tokio::test]
async fn dryrun_10_two_party_jingle_call_reaches_active_and_disco_features() {
    let tmp_a = TempDirGuard::new("t10a");
    let tmp_b = TempDirGuard::new("t10b");
    let server = MockXmppServer::start().await;
    server.set_roster("alice@example.com", vec![("bob@example.com", "Bob", "both")]);
    server.set_roster("bob@example.com", vec![("alice@example.com", "Alice", "both")]);

    let core_a = Core::new_in_memory(tmp_a.paths()).unwrap();
    let core_b = Core::new_in_memory(tmp_b.paths()).unwrap();
    let _ = core_a.settings.set("calls.discover", json!(false));
    let _ = core_b.settings.set("calls.discover", json!(false));
    let _ = core_a.settings.set("calls.stun", json!(""));
    let _ = core_b.settings.set("calls.stun", json!(""));

    // 1) Verify disco#info advertises all Jingle & JMI features when calls.enabled is true.
    let our_info = core_a.disco.our_info("");
    for feat in ward_calls::jingle::FEATURES {
        assert!(
            our_info.features.contains(*feat),
            "disco#info must advertise call feature {feat}"
        );
    }

    let aid = server.connect_account(&core_a, "alice@example.com", "pw").await;
    let bid = server.connect_account(&core_b, "bob@example.com", "pw").await;

    let pump_a = core_a.calls.start_event_pump().await;
    let pump_b = core_b.calls.start_event_pump().await;

    let ev_a = core_a.subscribe();
    let mut ev_b = core_b.subscribe();

    // 2) Alice calls Bob -> Bob gets Incoming -> Bob accepts -> BOTH reach CallState::Active!
    let call_a = core_a
        .calls
        .start_call(aid, "bob@example.com", false)
        .await
        .unwrap();
    let sid = call_a.sid.clone();
    assert_eq!(call_a.state, CallState::Proposing);

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(CoreEvent::CallUpdated(info)) = ev_b.recv().await
                && info.sid == sid
                && info.state == CallState::Incoming
            {
                return;
            }
        }
    })
    .await
    .expect("Bob should receive Incoming call");

    core_b.calls.accept(bid, &sid, Some(false)).await.unwrap();

    let wait_active = |mut rx: broadcast::Receiver<CoreEvent>, sid: String, who: &'static str| async move {
        loop {
            match rx.recv().await {
                Ok(CoreEvent::CallUpdated(info)) if info.sid == sid => {
                    if info.state == CallState::Active {
                        return;
                    }
                    assert_ne!(
                        info.state,
                        CallState::Ended,
                        "{who} call ended unexpectedly before Active: {info:?}"
                    );
                }
                Ok(_) => continue,
                Err(e) => panic!("{who} event error: {e}"),
            }
        }
    };

    tokio::time::timeout(Duration::from_secs(10), async {
        tokio::join!(
            wait_active(ev_a, sid.clone(), "Alice"),
            wait_active(ev_b, sid.clone(), "Bob"),
        );
    })
    .await
    .expect("Both Alice and Bob MUST transition to CallState::Active over real XMPP + str0m ICE/DTLS");

    assert_eq!(
        core_a.calls.get_call_info(aid, &sid).await.map(|c| c.state),
        Some(CallState::Active)
    );
    assert_eq!(
        core_b.calls.get_call_info(bid, &sid).await.map(|c| c.state),
        Some(CallState::Active)
    );

    // 3) Alice hangs up -> Bob's call ends cleanly too
    let mut ev_b2 = core_b.subscribe();
    core_a.calls.hang_up(aid, &sid).await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(CoreEvent::CallUpdated(info)) = ev_b2.recv().await
                && info.sid == sid
                && info.state == CallState::Ended
            {
                return;
            }
        }
    })
    .await
    .expect("Bob's call should end when Alice hangs up");

    // 4) Carbon-wrapped JMI <accept> stops an incoming ringing call on Bob's device
    let mut ev_b3 = core_b.subscribe();
    let call_2 = core_a
        .calls
        .start_call(aid, "bob@example.com", false)
        .await
        .unwrap();
    let sid2 = call_2.sid.clone();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(CoreEvent::CallUpdated(info)) = ev_b3.recv().await
                && info.sid == sid2
                && info.state == CallState::Incoming
            {
                return;
            }
        }
    })
    .await
    .expect("Bob should receive second incoming call");

    let mut carbon_accept = Element::new("message", NS_CLIENT)
        .with_attr("from", "bob@example.com")
        .with_attr("to", "bob@example.com/WardTest");
    let mut sent = Element::new("sent", "urn:xmpp:carbons:2");
    let mut fwd = Element::new("forwarded", "urn:xmpp:forward:0");
    let mut inner = Element::new("message", NS_CLIENT)
        .with_attr("from", "bob@example.com/OtherPhone")
        .with_attr("to", "bob@example.com")
        .with_attr("type", "chat");
    inner.add_child(Element::new("accept", ward_calls::NS_JMI).with_attr("id", &sid2));
    fwd.add_child(inner);
    sent.add_child(fwd);
    carbon_accept.add_child(sent);
    server.inject_stanza("bob@example.com", &carbon_accept);

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(CoreEvent::CallUpdated(info)) = ev_b3.recv().await
                && info.sid == sid2
                && info.state == CallState::Ended
            {
                assert_eq!(info.end_reason, Some(ward_calls::CallEndReason::Elsewhere));
                return;
            }
        }
    })
    .await
    .expect("Carbon-wrapped JMI <accept> must end incoming call as Elsewhere");

    let _ = core_a.calls.hang_up(aid, &sid2).await;
    pump_a.abort();
    pump_b.abort();
    core_a.shutdown().await;
    core_b.shutdown().await;
}
