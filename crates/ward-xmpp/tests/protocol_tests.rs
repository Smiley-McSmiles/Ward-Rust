use std::collections::{BTreeMap, HashSet};
use std::time::Duration;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use ward_xmpp::admin::{self, CommandStatus, NoteKind};
use ward_xmpp::client::{
    parse_sm_element, sm_ack, sm_enable, sm_request, sm_resume, CertPinDecision, ConnectConfig,
    PinPromptCallback, SmPacket, SmState, StreamEvent, XmppClient,
};
use ward_xmpp::disco::{self, DiscoInfo, Identity};
use ward_xmpp::forms::{self, DataForm, FormKind};
use ward_xmpp::jid::{valid_bare_jid, Jid};
use ward_xmpp::pep;
use ward_xmpp::proxy::{self, ProxyConfig, ProxyKind};
use ward_xmpp::register;
use ward_xmpp::resolver::{self, Candidate, SrvRecord, TlsMode};
use ward_xmpp::sasl::{self, ChannelBinding, SaslMechanism, SaslSession};
use ward_xmpp::stanzas::{self, ChatState, FileInfo, MarkerKind, WrapperKind};
use ward_xmpp::uri;
use ward_xmpp::xml::{Element, Node, StreamFrame, StreamFramer};
use ward_xmpp::{NS_CLIENT, NS_DISCO_INFO, NS_MAM, NS_PING, NS_PUBSUB_EVENT, NS_SM, NS_STREAM};

// ========================================================================= JID

#[test]
fn test_jid_parse_normalize_and_display() {
    let j = Jid::parse("  Alice@Example.COM/Phone-One/Extra ").unwrap();
    assert_eq!(j.local(), Some("alice"));
    assert_eq!(j.domain(), "example.com");
    assert_eq!(j.resource(), Some("Phone-One/Extra"));
    assert_eq!(j.bare(), "alice@example.com");
    assert_eq!(j.full(), "alice@example.com/Phone-One/Extra");
    assert!(j.is_full());
    assert!(!j.is_bare());

    let bare = j.to_bare();
    assert!(bare.is_bare());
    assert_eq!(bare.full(), "alice@example.com");

    let domain_only = Jid::parse("Conference.Example.ORG").unwrap();
    assert_eq!(domain_only.local(), None);
    assert_eq!(domain_only.domain(), "conference.example.org");
    assert!(domain_only.is_domain_only());

    let ipv6 = Jid::parse("bob@[::1]/res").unwrap();
    assert_eq!(ipv6.domain(), "[::1]");
    assert_eq!(ipv6.bare(), "bob@[::1]");
}

#[test]
fn test_jid_equality_hash_and_invalid() {
    let a = Jid::parse("USER@EXAMPLE.ORG/Res").unwrap();
    let b = Jid::parse("user@example.org/Res").unwrap();
    assert_eq!(a, b);
    let mut set = HashSet::new();
    set.insert(a);
    assert!(set.contains(&b));

    for bad in [
        "",
        "   ",
        "@example.org",
        "user@",
        "user@example.org/",
        "a@b@example.org",
        "user name@example.org",
        "user@.example.org",
        "user@example.org.",
        "user@ex..ample.org",
        "us<er@example.org",
    ] {
        assert!(Jid::parse(bad).is_err(), "expected {bad:?} to fail");
    }
    assert!(valid_bare_jid("alice@example.org"));
    assert!(!valid_bare_jid("alice@example.org/res"));
}

// ========================================================================= XML DOM & Framer

#[test]
fn test_xml_dom_roundtrip_and_escaping() {
    let mut msg = Element::new("message", NS_CLIENT)
        .with_attr("to", "bob@example.org")
        .with_attr("type", "chat")
        .with_attr("xml:lang", "en");
    msg.add_child(
        Element::new("body", NS_CLIENT).with_text("Hello <world> & \"friends\" 'ok' &#x2603;!"),
    );
    msg.add_child(Element::new("markable", stanzas::NS_MARKERS));
    msg.add_child(
        Element::new("x", "jabber:x:oob")
            .with_child(Element::new("url", "jabber:x:oob").with_text("https://a.example/?x=1&y=2")),
    );

    let xml = msg.to_xml();
    let parsed = Element::from_xml(&xml).unwrap();
    assert_eq!(parsed.name, "message");
    assert_eq!(parsed.ns, NS_CLIENT);
    assert_eq!(parsed.attr("xml:lang"), Some("en"));
    assert_eq!(
        parsed.child("body", NS_CLIENT).unwrap().text(),
        "Hello <world> & \"friends\" 'ok' &#x2603;!"
    );
    assert_eq!(parsed.all_children().len(), 3);
    assert_eq!(parsed.children("body", "").len(), 1);
    assert_eq!(parsed.find_descendants("url", "jabber:x:oob").len(), 1);
}

#[test]
fn test_xml_entity_and_cdata_parsing() {
    let raw = "<message xmlns='jabber:client' attr='a &amp; b'><body>1 &lt; 2 &amp; &#x41; <![CDATA[& <raw>]]></body></message>";
    let el = Element::from_xml(raw).unwrap();
    assert_eq!(el.attr("attr"), Some("a & b"));
    assert_eq!(
        el.child("body", NS_CLIENT).unwrap().text(),
        "1 < 2 & A & <raw>"
    );
}

#[test]
fn test_stream_framer_chunked_and_restart() {
    let stream_bytes = concat!(
        "<?xml version='1.0'?>",
        "<stream:stream from='example.org' id='s1' version='1.0' xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams'>",
        "   \r\n ",
        "<stream:features><starttls xmlns='urn:ietf:params:xml:ns:xmpp-tls'/><mechanisms xmlns='urn:ietf:params:xml:ns:xmpp-sasl'><mechanism>SCRAM-SHA-256</mechanism></mechanisms></stream:features>",
        "<message to='a@b' data='x>y/>z'><body><![CDATA[</message>]]></body></message>",
        "<r xmlns='urn:xmpp:sm:3'/>",
        "  ",
        "</stream:stream>"
    )
    .as_bytes();

    let mut framer = StreamFramer::new();
    let mut frames = Vec::new();
    for chunk in stream_bytes.chunks(5) {
        framer.push_bytes(chunk).unwrap();
        while let Some(f) = framer.next_frame().unwrap() {
            frames.push(f);
        }
    }

    assert_eq!(frames.len(), 5);
    match &frames[0] {
        StreamFrame::Open { id, from, .. } => {
            assert_eq!(id.as_deref(), Some("s1"));
            assert_eq!(from.as_deref(), Some("example.org"));
        }
        other => panic!("expected Open, got {other:?}"),
    }
    match &frames[1] {
        StreamFrame::Stanza(el) => {
            assert_eq!(el.name, "features");
            assert_eq!(el.ns, NS_STREAM);
            assert!(el.child("starttls", "urn:ietf:params:xml:ns:xmpp-tls").is_some());
        }
        other => panic!("expected features stanza, got {other:?}"),
    }
    match &frames[2] {
        StreamFrame::Stanza(el) => {
            assert_eq!(el.name, "message");
            assert_eq!(el.ns, NS_CLIENT);
            assert_eq!(el.attr("data"), Some("x>y/>z"));
            assert_eq!(el.child("body", NS_CLIENT).unwrap().text(), "</message>");
        }
        other => panic!("expected message stanza, got {other:?}"),
    }
    match &frames[3] {
        StreamFrame::Stanza(el) => {
            assert_eq!(el.name, "r");
            assert_eq!(el.ns, NS_SM);
        }
        other => panic!("expected <r/>, got {other:?}"),
    }
    assert_eq!(frames[4], StreamFrame::Close);

    // Reset after TLS / SASL restart
    framer.reset();
    framer
        .push_bytes(b"<stream:stream xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams'><stream:features/></stream:stream>")
        .unwrap();
    assert!(matches!(framer.next_frame().unwrap(), Some(StreamFrame::Open { .. })));
    assert!(matches!(framer.next_frame().unwrap(), Some(StreamFrame::Stanza(_))));
    assert!(matches!(framer.next_frame().unwrap(), Some(StreamFrame::Close)));
}

// ========================================================================= Resolver & Proxy

#[test]
fn test_srv_ordering_and_candidates() {
    let ordered = resolver::order_srv(&[
        SrvRecord {
            priority: 20,
            weight: 10,
            port: 5222,
            target: "backup.example.org.".into(),
        },
        SrvRecord {
            priority: 10,
            weight: 100,
            port: 5223,
            target: "primary.example.org.".into(),
        },
    ]);
    assert_eq!(ordered[0], ("primary.example.org".into(), 5223));
    assert_eq!(ordered[1], ("backup.example.org".into(), 5222));

    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(async {
        let c1 = resolver::candidates("example.org", Some("xmpp.example.org"), None, TlsMode::Auto).await;
        assert_eq!(
            c1,
            vec![
                Candidate {
                    host: "xmpp.example.org".into(),
                    port: 5223,
                    direct_tls: true
                },
                Candidate {
                    host: "xmpp.example.org".into(),
                    port: 5222,
                    direct_tls: false
                }
            ]
        );
        let c2 = resolver::candidates("example.org", Some("xmpp.example.org"), Some(5299), TlsMode::Auto).await;
        assert_eq!(
            c2,
            vec![Candidate {
                host: "xmpp.example.org".into(),
                port: 5299,
                direct_tls: false
            }]
        );
    });
}

#[test]
fn test_proxy_parsing_and_wire_encoding() {
    let tor = ProxyConfig::from_url("tor").unwrap();
    assert_eq!(tor.kind, ProxyKind::Socks5);
    assert_eq!(tor.host, "127.0.0.1");
    assert_eq!(tor.port, 9050);

    let auth_proxy = ProxyConfig::from_url("http://alice:p%40ss@proxy.local:3128/").unwrap();
    assert_eq!(auth_proxy.kind, ProxyKind::Http);
    assert_eq!(auth_proxy.user, "alice");
    assert_eq!(auth_proxy.password, "p@ss");
    assert_eq!(auth_proxy.port, 3128);

    let s5 = proxy::encode_socks5_request("example4onion.onion", 5222).unwrap();
    assert_eq!(&s5[..4], &[0x05, 0x01, 0x00, 0x03]);
    assert_eq!(s5[4], 19);
    assert_eq!(&s5[s5.len() - 2..], &5222u16.to_be_bytes());

    let http_req = String::from_utf8(proxy::encode_http_connect("chat.org", 5223, &auth_proxy).unwrap()).unwrap();
    assert!(http_req.starts_with("CONNECT chat.org:5223 HTTP/1.1\r\n"));
    assert!(http_req.contains("Proxy-Authorization: Basic "));
}

#[tokio::test]
async fn test_proxy_live_socks5_and_http_connect() {
    // Mock SOCKS5 server requiring username/password auth
    let socks_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let socks_port = socks_listener.local_addr().unwrap().port();
    let socks_task = tokio::spawn(async move {
        let (mut sock, _) = socks_listener.accept().await.unwrap();
        let mut greeting = [0u8; 4];
        sock.read_exact(&mut greeting).await.unwrap();
        assert_eq!(greeting, [0x05, 0x02, 0x00, 0x02]);
        sock.write_all(&[0x05, 0x02]).await.unwrap();

        let mut auth = [0u8; 14];
        sock.read_exact(&mut auth).await.unwrap();
        assert_eq!(&auth, b"\x01\x05alice\x06secret");
        sock.write_all(&[0x01, 0x00]).await.unwrap();

        let mut req_head = [0u8; 5];
        sock.read_exact(&mut req_head).await.unwrap();
        assert_eq!(&req_head[..4], &[0x05, 0x01, 0x00, 0x03]);
        let mut rest = vec![0u8; usize::from(req_head[4]) + 2];
        sock.read_exact(&mut rest).await.unwrap();
        sock.write_all(&[0x05, 0x00, 0x00, 0x01, 127, 0, 0, 1, 0x14, 0x66])
            .await
            .unwrap();
        sock.write_all(b"OK").await.unwrap();
    });

    let cfg = ProxyConfig {
        kind: ProxyKind::Socks5,
        host: "127.0.0.1".into(),
        port: socks_port,
        user: "alice".into(),
        password: "secret".into(),
    };
    let mut stream = proxy::dial_through_proxy(&cfg, "chat.example.org", 5222, Duration::from_secs(5))
        .await
        .unwrap();
    let mut ok = [0u8; 2];
    stream.read_exact(&mut ok).await.unwrap();
    assert_eq!(&ok, b"OK");
    socks_task.await.unwrap();

    // Mock HTTP CONNECT server
    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_port = http_listener.local_addr().unwrap().port();
    let http_task = tokio::spawn(async move {
        let (mut sock, _) = http_listener.accept().await.unwrap();
        let mut buf = [0u8; 512];
        let n = sock.read(&mut buf).await.unwrap();
        let text = String::from_utf8_lossy(&buf[..n]);
        assert!(text.starts_with("CONNECT chat.example.org:5223 HTTP/1.1\r\n"));
        sock.write_all(b"HTTP/1.1 200 Connection Established\r\n\r\nOK")
            .await
            .unwrap();
    });

    let http_cfg = ProxyConfig {
        kind: ProxyKind::Http,
        host: "127.0.0.1".into(),
        port: http_port,
        user: String::new(),
        password: String::new(),
    };
    let mut http_stream =
        proxy::dial_through_proxy(&http_cfg, "chat.example.org", 5223, Duration::from_secs(5))
            .await
            .unwrap();
    let mut ok2 = [0u8; 2];
    http_stream.read_exact(&mut ok2).await.unwrap();
    assert_eq!(&ok2, b"OK");
    http_task.await.unwrap();
}

// ========================================================================= SASL Vectors

#[test]
fn test_sasl_scram_sha1_rfc5802_vector() {
    // RFC 5802 Section 5
    let mut sasl = SaslSession::with_nonce(
        SaslMechanism::ScramSha1,
        None,
        "user",
        "pencil",
        ChannelBinding::None,
        false,
        "fyko+d2lbbFgONRv9qkxdawL",
    );
    let init = String::from_utf8(sasl.initial_response().unwrap().unwrap()).unwrap();
    assert_eq!(init, "n,,n=user,r=fyko+d2lbbFgONRv9qkxdawL");

    let challenge = b"r=fyko+d2lbbFgONRv9qkxdawL3rfcNHYJY1ZVvWVs7j,s=QSXCR+Q6sek8bf92,i=4096";
    let resp = String::from_utf8(sasl.step(challenge).unwrap().unwrap()).unwrap();
    assert_eq!(
        resp,
        "c=biws,r=fyko+d2lbbFgONRv9qkxdawL3rfcNHYJY1ZVvWVs7j,p=v0X8v3Bz2T0CJGbJQyF0X+HI4Ts="
    );
    sasl.verify_success(Some(b"v=rmF9pqV8S7suAoZWja4dJRkFsKQ="))
        .unwrap();
    assert!(sasl
        .verify_success(Some(b"v=AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA="))
        .is_err());
}

#[test]
fn test_sasl_scram_sha256_rfc7677_vector() {
    // RFC 7677 Section 3
    let mut sasl = SaslSession::with_nonce(
        SaslMechanism::ScramSha256,
        None,
        "user",
        "pencil",
        ChannelBinding::None,
        false,
        "rOprNGfwEbeRWgbNEkqO",
    );
    let init = String::from_utf8(sasl.initial_response().unwrap().unwrap()).unwrap();
    assert_eq!(init, "n,,n=user,r=rOprNGfwEbeRWgbNEkqO");

    let challenge =
        b"r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096";
    let resp = String::from_utf8(sasl.step(challenge).unwrap().unwrap()).unwrap();
    assert_eq!(
        resp,
        "c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ="
    );
    sasl.verify_success(Some(b"v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4="))
        .unwrap();
}

#[test]
fn test_sasl_scram_sha256_plus_plain_external_and_selection() {
    let offered = vec![
        "PLAIN".into(),
        "SCRAM-SHA-1".into(),
        "SCRAM-SHA-256".into(),
        "SCRAM-SHA-256-PLUS".into(),
    ];
    assert_eq!(
        sasl::select_mechanism(&offered, true, true, false, false),
        Some(SaslMechanism::ScramSha256Plus)
    );
    assert_eq!(
        sasl::select_mechanism(&offered, true, false, false, false),
        Some(SaslMechanism::ScramSha256)
    );
    assert_eq!(
        sasl::select_mechanism(&["PLAIN".into()], false, false, true, false),
        None
    );
    assert_eq!(
        sasl::select_mechanism(&["PLAIN".into()], true, false, true, false),
        Some(SaslMechanism::Plain)
    );

    let mut plain = SaslSession::new(
        SaslMechanism::Plain,
        None,
        "alice",
        "pw",
        ChannelBinding::None,
        false,
    );
    assert_eq!(plain.initial_response().unwrap().unwrap(), b"\0alice\0pw");

    let cb = sasl::tls_server_end_point_from_der(b"fake-cert-der");
    let mut plus = SaslSession::with_nonce(
        SaslMechanism::ScramSha256Plus,
        None,
        "alice=1,2",
        "pw",
        ChannelBinding::TlsServerEndPoint(cb.clone()),
        true,
        "cNonce",
    );
    let init = String::from_utf8(plus.initial_response().unwrap().unwrap()).unwrap();
    assert_eq!(init, "p=tls-server-end-point,,n=alice=3D1=2C2,r=cNonce");
    let step = String::from_utf8(
        plus.step(b"r=cNonceServer,s=c2FsdA==,i=2")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let mut expected_c = b"p=tls-server-end-point,,".to_vec();
    expected_c.extend_from_slice(&cb);
    assert!(step.starts_with(&format!("c={},r=cNonceServer,p=", BASE64.encode(expected_c))));

    // RFC 9266 tls-exporter channel binding
    let exp_cb = vec![0xABu8; 32];
    let mut plus_exp = SaslSession::with_nonce(
        SaslMechanism::ScramSha256Plus,
        None,
        "alice",
        "pw",
        ChannelBinding::TlsExporter(exp_cb.clone()),
        true,
        "cNonce",
    );
    let init_exp = String::from_utf8(plus_exp.initial_response().unwrap().unwrap()).unwrap();
    assert_eq!(init_exp, "p=tls-exporter,,n=alice,r=cNonce");
    let step_exp = String::from_utf8(
        plus_exp
            .step(b"r=cNonceServer,s=c2FsdA==,i=2")
            .unwrap()
            .unwrap(),
    )
    .unwrap();
    let mut expected_c_exp = b"p=tls-exporter,,".to_vec();
    expected_c_exp.extend_from_slice(&exp_cb);
    assert!(step_exp.starts_with(&format!("c={},r=cNonceServer,p=", BASE64.encode(expected_c_exp))));

    // Non-PLUS SCRAM when server advertises -PLUS MUST send "n,," (never "y,,")
    let mut scram_with_plus_server = SaslSession::with_nonce(
        SaslMechanism::ScramSha256,
        None,
        "alice",
        "pw",
        ChannelBinding::None,
        true,
        "cNonce",
    );
    let init_n = String::from_utf8(scram_with_plus_server.initial_response().unwrap().unwrap()).unwrap();
    assert_eq!(init_n, "n,,n=alice,r=cNonce");

    // Non-PLUS SCRAM when client has CB and server does NOT advertise -PLUS sends "y,,"
    let mut scram_downgrade_check = SaslSession::with_nonce(
        SaslMechanism::ScramSha256,
        None,
        "alice",
        "pw",
        ChannelBinding::TlsExporter(exp_cb),
        false,
        "cNonce",
    );
    let init_y = String::from_utf8(scram_downgrade_check.initial_response().unwrap().unwrap()).unwrap();
    assert_eq!(init_y, "y,,n=alice,r=cNonce");
}

// ========================================================================= XEP-0198 Stream Management

#[test]
fn test_xep0198_serialization_and_queue() {
    let en = sm_enable(true);
    assert_eq!(
        parse_sm_element(&Element::from_xml(&en.to_xml()).unwrap()),
        Some(SmPacket::Enable { resume: true })
    );

    let res = sm_resume("sm-id-99", 42);
    assert_eq!(
        parse_sm_element(&Element::from_xml(&res.to_xml()).unwrap()),
        Some(SmPacket::Resume {
            previd: "sm-id-99".into(),
            h: 42
        })
    );

    assert_eq!(
        parse_sm_element(&Element::from_xml(&sm_request().to_xml()).unwrap()),
        Some(SmPacket::Request)
    );
    assert_eq!(
        parse_sm_element(&Element::from_xml(&sm_ack(17).to_xml()).unwrap()),
        Some(SmPacket::Ack { h: 17 })
    );

    let enabled_xml = "<enabled xmlns='urn:xmpp:sm:3' id='abc' resume='true' max='300'/>";
    assert_eq!(
        parse_sm_element(&Element::from_xml(enabled_xml).unwrap()),
        Some(SmPacket::Enabled {
            id: Some("abc".into()),
            resume: true,
            max: Some(300)
        })
    );

    let mut sm = SmState {
        enabled: true,
        resumable: true,
        sm_id: Some("abc".into()),
        inbound_count: 0,
        outbound_count: 0,
        unacked: Default::default(),
    };
    sm.record_inbound();
    sm.record_inbound();
    assert_eq!(sm.inbound_count, 2);

    let m1 = stanzas::build_message("bob@example.org", "chat", Some("m1"), Some("one"));
    let m2 = stanzas::build_message("bob@example.org", "chat", Some("m2"), Some("two"));
    let m3 = stanzas::build_message("bob@example.org", "chat", Some("m3"), Some("three"));
    assert_eq!(sm.record_outbound(m1), 1);
    assert_eq!(sm.record_outbound(m2), 2);
    assert_eq!(sm.record_outbound(m3), 3);
    assert_eq!(sm.unacked.len(), 3);

    let acked = sm.acknowledge(2);
    assert_eq!(acked.len(), 2);
    assert_eq!(acked[0].attr("id"), Some("m1"));
    assert_eq!(acked[1].attr("id"), Some("m2"));
    assert_eq!(sm.unacked.len(), 1);
    assert_eq!(sm.unacked[0].1.attr("id"), Some("m3"));
}

// ========================================================================= Message Stanzas Roundtrips

#[test]
fn test_stanzas_comprehensive_roundtrips() {
    let mut msg = stanzas::build_message("bob@example.org", "chat", Some("msg-1"), None);
    let fb = stanzas::reply_fallback("Hello 👋 world", "Alice", 3);
    stanzas::set_body(&mut msg, &format!("{fb}Actual reply"));
    stanzas::add_reply(&mut msg, "alice@example.org/res", "orig-1", &fb);
    stanzas::add_origin_id(&mut msg, "oid-1");
    stanzas::add_receipt_request(&mut msg);
    stanzas::add_markable(&mut msg);
    stanzas::add_chat_state(&mut msg, ChatState::Active);
    stanzas::add_correction(&mut msg, "prev-1");
    stanzas::add_markdown_flag(&mut msg);
    stanzas::add_silent(&mut msg);
    stanzas::add_spoiler(&mut msg, "plot twist");
    stanzas::add_nick(&mut msg, "Alice");
    stanzas::add_mention(&mut msg, "xmpp:bob@example.org", 0, 3);
    stanzas::add_oob(&mut msg, "https://cdn.example/img.png", "Photo");
    stanzas::add_direct_invite(&mut msg, "room@conf.example.org", "Join us", "pw123");
    stanzas::add_eme(&mut msg, stanzas::NS_PQ, "Ward PQ");
    stanzas::add_hint(&mut msg, "store");
    stanzas::add_file_sharing(
        &mut msg,
        &FileInfo {
            url: "https://cdn.example/clip.mp4".into(),
            name: "clip.mp4".into(),
            mime: "video/mp4".into(),
            size: Some(42_000),
            width: Some(1280),
            height: Some(720),
            duration: Some(15),
            sha256: "01".repeat(32),
            desc: "Clip".into(),
            thumbnail: Some(b"JPEG".to_vec()),
            thumbnail_mime: "image/jpeg".into(),
            encrypted: false,
        },
        "inline",
    );

    let round = Element::from_xml(&msg.to_xml()).unwrap();
    let parsed = stanzas::parse_message(&round);
    assert_eq!(parsed.id, "msg-1");
    assert_eq!(parsed.origin_id, "oid-1");
    assert!(parsed.receipt_request);
    assert!(parsed.markable);
    assert_eq!(parsed.chat_state, Some(ChatState::Active));
    assert_eq!(parsed.correction_of, "prev-1");
    assert!(parsed.markdown);
    assert!(parsed.silent);
    assert_eq!(parsed.spoiler.as_deref(), Some("plot twist"));
    assert_eq!(parsed.nick, "Alice");
    assert_eq!(parsed.mentions, vec![("xmpp:bob@example.org".into(), 0, 3)]);
    assert_eq!(parsed.oob, vec![("https://cdn.example/img.png".into(), "Photo".into())]);
    assert_eq!(
        parsed.direct_invite,
        Some(("room@conf.example.org".into(), "pw123".into(), "Join us".into()))
    );
    assert_eq!(parsed.eme, stanzas::NS_PQ);
    assert!(parsed.hints.contains("store"));
    assert_eq!(parsed.reply_to, Some(("alice@example.org/res".into(), "orig-1".into())));
    assert_eq!(parsed.display_body(), "Actual reply");
    assert_eq!(parsed.files.len(), 1);
    assert_eq!(parsed.files[0].sha256, "01".repeat(32));
    assert_eq!(parsed.files[0].thumbnail.as_deref(), Some(b"JPEG".as_slice()));

    // SCE content split
    let (inside, outside) = stanzas::split_content(&round);
    assert!(inside.iter().any(|e| e.name == "body"));
    assert!(inside.iter().any(|e| e.name == "file-sharing"));
    assert!(outside.iter().any(|e| e.name == "origin-id"));
    assert!(outside.iter().any(|e| e.name == "request"));
    assert!(outside.iter().any(|e| e.name == "encryption"));

    // Retraction & Reactions & Receipt & Marker
    let mut r_msg = stanzas::build_message("bob@example.org", "chat", Some("r1"), None);
    stanzas::add_retraction(&mut r_msg, "target-1");
    let p_ret = stanzas::parse_message(&Element::from_xml(&r_msg.to_xml()).unwrap());
    assert_eq!(p_ret.retraction_of, "target-1");
    assert_eq!(p_ret.display_body(), "");

    let mut react_msg = stanzas::build_message("bob@example.org", "chat", Some("re1"), None);
    stanzas::add_reactions(&mut react_msg, "target-2", &["👍".into(), "🔥".into()]);
    let p_react = stanzas::parse_message(&Element::from_xml(&react_msg.to_xml()).unwrap());
    assert_eq!(
        p_react.reactions,
        Some(("target-2".into(), vec!["👍".into(), "🔥".into()]))
    );

    let mut mk_msg = stanzas::build_message("bob@example.org", "chat", Some("mk1"), None);
    stanzas::add_receipt(&mut mk_msg, "orig-rcpt");
    stanzas::add_marker(&mut mk_msg, MarkerKind::Displayed, "orig-disp");
    let p_mk = stanzas::parse_message(&Element::from_xml(&mk_msg.to_xml()).unwrap());
    assert_eq!(p_mk.receipt_for, "orig-rcpt");
    assert_eq!(p_mk.marker, Some((MarkerKind::Displayed, "orig-disp".into())));
}

#[test]
fn test_stanzas_carbons_mam_muc_and_moderation() {
    let mam_xml = format!(
        "<message xmlns='{}' from='alice@example.org' to='alice@example.org/pc'>
           <result xmlns='{}' queryid='q1' id='arch-99'>
             <forwarded xmlns='{}'>
               <delay xmlns='{}' stamp='2026-01-15T12:30:00.500000Z'/>
               <message xmlns='{}' from='room@muc.org/mod' to='alice@example.org' type='groupchat' id='m9'>
                 <stanza-id xmlns='{}' by='Room@Muc.Org' id='sid-9'/>
                 <occupant-id xmlns='{}' id='occ-xyz'/>
                 <retract xmlns='{}' id='bad-msg'>
                   <moderated xmlns='{}' by='room@muc.org/mod'>
                     <occupant-id xmlns='{}' id='occ-mod'/>
                   </moderated>
                   <reason>spam</reason>
                 </retract>
                 <x xmlns='{}'>
                   <status code='110'/>
                   <item jid='real@example.org' affiliation='admin' role='moderator' nick='mod'/>
                 </x>
               </message>
             </forwarded>
           </result>
         </message>",
        NS_CLIENT,
        NS_MAM,
        stanzas::NS_FORWARD,
        stanzas::NS_DELAY,
        NS_CLIENT,
        stanzas::NS_SID,
        stanzas::NS_OCCUPANT_ID,
        stanzas::NS_RETRACT,
        stanzas::NS_MODERATE,
        stanzas::NS_OCCUPANT_ID,
        stanzas::NS_MUC_USER
    );

    let parsed = stanzas::parse_message(&Element::from_xml(&mam_xml).unwrap());
    let wrap = parsed.wrapper.as_ref().unwrap();
    assert_eq!(wrap.kind, WrapperKind::Mam);
    assert_eq!(wrap.queryid, "q1");
    assert_eq!(wrap.archive_id, "arch-99");
    assert!(wrap.delay.is_some());
    assert_eq!(parsed.stanza_ids.get("room@muc.org").map(String::as_str), Some("sid-9"));
    assert_eq!(parsed.occupant_id, "occ-xyz");
    let moderation = parsed.moderation.as_ref().unwrap();
    assert_eq!(moderation.target, "bad-msg");
    assert_eq!(moderation.reason, "spam");
    assert_eq!(moderation.occupant_id, "occ-mod");
    let muc = parsed.muc_user.as_ref().unwrap();
    assert!(muc.status.contains(&110));
    assert_eq!(muc.role, "moderator");

    // Moderation builder sanity
    let mods = stanzas::moderation_request("sid-9", "off-topic");
    assert_eq!(mods[0].ns, stanzas::NS_MODERATE);
    assert_eq!(mods[1].ns, stanzas::NS_FASTEN);

    // Timestamp roundtrip
    let ts = stanzas::parse_stamp("2026-01-15T12:30:00.500000Z").unwrap();
    assert_eq!(stanzas::format_stamp(ts), "2026-01-15T12:30:00.500000Z");
}

// ========================================================================= DataForm, PEP, Disco, URI, Register, Admin

#[test]
fn test_dataform_captcha_and_submit_roundtrip() {
    let b64_img = BASE64.encode(b"PNGDATA");
    let iq_xml = format!(
        "<iq xmlns='jabber:client' type='result' id='1'>
           <query xmlns='jabber:iq:register'>
             <x xmlns='jabber:x:data' type='form'>
               <title>Register</title>
               <instructions>Fill this out</instructions>
               <field var='FORM_TYPE' type='hidden'><value>urn:xmpp:captcha</value></field>
               <field var='note' type='fixed'><value>Ignored on submit</value></field>
               <field var='accept' type='boolean' label='Accept TOS'><required/><value>true</value></field>
               <field var='ocr' type='text-single'><required/>
                 <media xmlns='urn:xmpp:media-element' width='200' height='50'>
                   <uri type='image/png'>cid:sha1+abc@bob.xmpp.org</uri>
                 </media>
               </field>
             </x>
           </query>
           <data xmlns='urn:xmpp:bob' cid='sha1+abc@bob.xmpp.org' type='image/png'>{b64_img}</data>
         </iq>"
    );
    let stanza = Element::from_xml(&iq_xml).unwrap();
    let q = stanza.child("query", "jabber:iq:register").unwrap();
    let mut form = forms::find(q, Some(&stanza)).unwrap();
    assert_eq!(form.form_type(), "urn:xmpp:captcha");
    assert!(form.get("accept").unwrap().bool_value());
    assert_eq!(
        form.get("ocr").unwrap().media[0].data.as_deref(),
        Some(b"PNGDATA".as_slice())
    );
    assert_eq!(form.missing_required().len(), 1);
    form.set("ocr", "42XY");
    assert!(form.missing_required().is_empty());

    let sub_el = forms::to_element(&form, FormKind::Submit, false);
    let reparsed = forms::parse(&sub_el, None);
    assert_eq!(reparsed.kind, FormKind::Submit);
    assert!(reparsed.get("note").is_none()); // fixed dropped on submit
    assert_eq!(reparsed.value("accept"), "1");
    assert_eq!(reparsed.value("ocr"), "42XY");
}

#[test]
fn test_pep_and_disco_caps_hash() {
    // XEP-0115 §5.2 verification string vector (Exodus 0.9.1)
    let mut info = DiscoInfo {
        jid: "romeo@montague.lit/orchard".into(),
        node: String::new(),
        identities: vec![Identity {
            category: "client".into(),
            kind: "pc".into(),
            lang: String::new(),
            name: "Exodus 0.9.1".into(),
        }],
        features: [
            "http://jabber.org/protocol/caps",
            "http://jabber.org/protocol/disco#info",
            "http://jabber.org/protocol/disco#items",
            "http://jabber.org/protocol/muc",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        forms: Vec::new(),
    };
    assert_eq!(disco::caps_hash(&info), "QgayPKawpkPSDYmwT/WM94uAlu0=");

    // Roundtrip disco info response
    let resp_el = disco::build_info_response(&info);
    let parsed_info = disco::parse_info(&info.jid, "", Some(&Element::from_xml(&resp_el.to_xml()).unwrap()));
    assert_eq!(parsed_info.identities, info.identities);
    assert_eq!(parsed_info.features, info.features);

    info.forms = vec![DataForm::default()];
    let c = disco::build_caps_c("https://ward.app", &info);
    assert_eq!(c.attr("hash"), Some("sha-1"));

    // PEP event & publish roundtrip
    let payload = Element::new("nick", stanzas::NS_NICK).with_text("Alice");
    let pub_iq = pep::build_publish(
        stanzas::NS_NICK,
        payload,
        Some("current"),
        Some(&[("pubsub#access_model", vec!["open".into()])]),
    );
    let pub_parsed = Element::from_xml(&pub_iq.to_xml()).unwrap();
    assert!(pub_parsed.child("publish-options", ward_xmpp::NS_PUBSUB).is_some());

    let ev_msg = Element::from_xml(&format!(
        "<message xmlns='{NS_CLIENT}' from='alice@example.org'>
           <event xmlns='{NS_PUBSUB_EVENT}'>
             <items node='urn:xmpp:omemo:2:devices'>
               <item id='current'><devices xmlns='urn:xmpp:omemo:2'/></item>
               <retract id='old'/>
             </items>
           </event>
         </message>"
    ))
    .unwrap();
    let events = pep::parse_event(&ev_msg).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].node, "urn:xmpp:omemo:2:devices");
    assert_eq!(events[0].items.len(), 1);
    assert_eq!(events[0].retracted, vec!["old"]);
}

#[test]
fn test_uri_register_and_admin_roundtrips() {
    let mut omemo = BTreeMap::new();
    omemo.insert(101, "AA".repeat(32));
    let mut pq = BTreeMap::new();
    pq.insert(202, "bb".repeat(32));
    let mut params = BTreeMap::new();
    params.insert("preauth".into(), "tok123".into());
    params.insert("ibr".into(), "y".into());

    let built = uri::build_xmpp("alice@example.org", "roster", &params, &omemo, &pq);
    let parsed = uri::parse_xmpp(&built).unwrap();
    assert_eq!(parsed.jid, "alice@example.org");
    assert_eq!(parsed.action, "roster");
    assert!(parsed.is_invite());
    assert!(parsed.is_account_invite());
    assert_eq!(parsed.omemo.get(&101).map(String::as_str), Some("aa".repeat(32).as_str()));
    assert_eq!(parsed.pq.get(&202).map(String::as_str), Some("bb".repeat(32).as_str()));

    let iv = [1u8; 12];
    let key = [2u8; 32];
    let link = uri::build_aesgcm("https://upload.example/file.bin", &iv, &key).unwrap();
    let dec = uri::parse_aesgcm(&link).unwrap();
    assert_eq!(dec.https_url, "https://upload.example/file.bin");
    assert_eq!(dec.iv, iv);
    assert_eq!(dec.key, key);

    let geo = uri::parse_geo("geo:37.786971,-122.399677,10.5;u=35").unwrap();
    assert!((geo.lat - 37.786971).abs() < 1e-6);
    assert_eq!(geo.alt, Some(10.5));
    assert_eq!(geo.uncertainty, Some(35.0));

    // Register form & providers JSON
    let reg_res = Element::from_xml(
        "<iq xmlns='jabber:client' type='result' id='1'>
           <query xmlns='jabber:iq:register'>
             <instructions>Pick a name</instructions>
             <username/><password/>
           </query>
         </iq>",
    )
    .unwrap();
    let rf = register::parse_query("example.org", &reg_res);
    assert_eq!(rf.legacy_fields, vec!["username", "password"]);
    assert_eq!(rf.instructions, "Pick a name");

    let providers = register::parse_providers_json(
        r#"["simple.org", {"jid":"chat.org","freeOfCharge":{"content":true},"inBandRegistration":true,"maximumHttpFileUploadFileSize":50000000,"serverLocations":["DE"]}]"#,
    )
    .unwrap();
    assert_eq!(providers.len(), 2);
    assert_eq!(providers[1].domain, "chat.org");
    assert_eq!(providers[1].free, Some(true));
    assert_eq!(providers[1].upload_mb, Some(50));

    // Ad-Hoc command parsing
    let cmd_res = Element::from_xml(
        "<iq xmlns='jabber:client' type='result' id='1'>
           <command xmlns='http://jabber.org/protocol/commands' node='http://jabber.org/protocol/admin#add-user' sessionid='sess1' status='executing'>
             <note type='warn'>Check policy</note>
             <actions execute='complete'><complete/><prev/></actions>
             <x xmlns='jabber:x:data' type='form'>
               <field var='accountjid' type='jid-single'/>
             </x>
           </command>
         </iq>",
    )
    .unwrap();
    let step = admin::parse_command("example.org", admin::admin_node("add-user"), &cmd_res);
    assert_eq!(step.status, CommandStatus::Executing);
    assert_eq!(step.notes[0].kind, NoteKind::Warn);
    assert_eq!(step.default_action, "complete");
    assert!(!step.finished());
    let mut adv_form = step.form.clone().unwrap();
    adv_form.set("accountjid", "new@example.org");
    let adv_el = admin::build_advance(&step, "", Some(&adv_form));
    assert_eq!(adv_el.attr("action"), Some("complete"));
    assert_eq!(adv_el.attr("sessionid"), Some("sess1"));

    // Verify Node::Text variant is exercised cleanly
    let txt_el = Element {
        name: "body".into(),
        ns: NS_CLIENT.into(),
        attrs: BTreeMap::new(),
        children: vec![Node::Text("hi".into())],
    };
    assert_eq!(txt_el.text(), "hi");
}

// ========================================================================= Live XmppClient Stream Test

const TEST_CERT_B64: &str = "MIIBeDCCAR6gAwIBAgIUbR+XD5cN+s3S0lDUx9QIyuhv+wQwCgYIKoZIzj0EAwIwFjEUMBIGA1UEAwwLZXhhbXBsZS5vcmcwHhcNMjYxMjA2MjM0MDI5WhcNMzYxMjAzMjM0MDI5WjAWMRQwEgYDVQQDDAtleGFtcGxlLm9yZzBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABMwgXxgCF66Jgcy3nG3gF41j9CFetMU3O+B9x3rX6iDu5SyoeXtXqbb7UbjXzCXXzARBDmRO5jdhYWCQulMOhFujSjBIMB0GA1UdDgQWBBQ7DR9g5C17mt6hySfAGkoqgXUIxzAPBgNVHRMBAf8EBTADAQH/MBYGA1UdEQQPMA2CC2V4YW1wbGUub3JnMAoGCCqGSM49BAMCA0gAMEUCIQD2swotLS2dhjCE9Cxa5il6WozPOBlE8p+RoI145xG3ZwIgffdibH9MwCjCCiKShs5gfSl7/MRrY/7O/hanSuenxug=";
const TEST_KEY_B64: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgZAHz1GQ56+dUX3n4eLXydEoIpZw+AcjDey7sZAzl3umhRANCAATMIF8YAheuiYHMt5xt4BeNY/QhXrTFNzvgfcd61+og7uUsqHl7V6m2+1G418wl18wEQQ5kTuY3YWFgkLpTDoRb";

#[tokio::test]
async fn test_xmpp_client_starttls_pin_callback_sasl_bind_sm_iq_ping() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use sha2::{Digest, Sha256};

    let cert_der = BASE64.decode(TEST_CERT_B64).unwrap();
    let key_der = BASE64.decode(TEST_KEY_B64).unwrap();
    let expected_fp = hex::encode(Sha256::digest(&cert_der));

    // Verify tls-server-end-point extraction on a real X.509 DER cert
    assert_eq!(sasl::tls_server_end_point_from_der(&cert_der).len(), 32);

    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let server_cfg = rustls::ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(
            vec![CertificateDer::from(cert_der)],
            PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_der)),
        )
        .unwrap();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server_cfg));

    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();

    let server_task = tokio::spawn(async move {
        // First connection fails TLS verification (untrusted self-signed) and drops;
        // second connection succeeds with pinned fingerprint!
        let (mut tcp1, _) = listener.accept().await.unwrap();
        let mut framer1 = StreamFramer::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = tcp1.read(&mut buf).await.unwrap();
            framer1.push_bytes(&buf[..n]).unwrap();
            if matches!(framer1.next_frame().unwrap(), Some(StreamFrame::Open { .. })) {
                break;
            }
        }
        tcp1.write_all(b"<stream:stream from='example.org' id='s1' version='1.0' xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams'><stream:features><starttls xmlns='urn:ietf:params:xml:ns:xmpp-tls'><required/></starttls></stream:features>").await.unwrap();
        loop {
            if let Some(StreamFrame::Stanza(el)) = framer1.next_frame().unwrap() {
                assert_eq!(el.name, "starttls");
                break;
            }
            let n = tcp1.read(&mut buf).await.unwrap();
            framer1.push_bytes(&buf[..n]).unwrap();
        }
        tcp1.write_all(b"<proceed xmlns='urn:ietf:params:xml:ns:xmpp-tls'/>").await.unwrap();
        let _ = acceptor.accept(tcp1).await; // client aborts untrusted cert before retry

        // Second connection (with pin accepted via PinPromptCallback)
        let (mut tcp2, _) = listener.accept().await.unwrap();
        let mut framer2 = StreamFramer::new();
        loop {
            let n = tcp2.read(&mut buf).await.unwrap();
            framer2.push_bytes(&buf[..n]).unwrap();
            if matches!(framer2.next_frame().unwrap(), Some(StreamFrame::Open { .. })) {
                break;
            }
        }
        tcp2.write_all(b"<stream:stream from='example.org' id='s2' version='1.0' xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams'><stream:features><starttls xmlns='urn:ietf:params:xml:ns:xmpp-tls'/></stream:features>").await.unwrap();
        loop {
            if let Some(StreamFrame::Stanza(el)) = framer2.next_frame().unwrap() {
                assert_eq!(el.name, "starttls");
                break;
            }
            let n = tcp2.read(&mut buf).await.unwrap();
            framer2.push_bytes(&buf[..n]).unwrap();
        }
        tcp2.write_all(b"<proceed xmlns='urn:ietf:params:xml:ns:xmpp-tls'/>").await.unwrap();
        let mut tls = acceptor.accept(tcp2).await.unwrap();
        framer2.reset();

        // Post-TLS stream open + SASL PLAIN
        loop {
            let n = tls.read(&mut buf).await.unwrap();
            framer2.push_bytes(&buf[..n]).unwrap();
            if matches!(framer2.next_frame().unwrap(), Some(StreamFrame::Open { .. })) {
                break;
            }
        }
        tls.write_all(b"<stream:stream from='example.org' id='s3' version='1.0' xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams'><stream:features><mechanisms xmlns='urn:ietf:params:xml:ns:xmpp-sasl'><mechanism>PLAIN</mechanism></mechanisms></stream:features>").await.unwrap();
        loop {
            if let Some(StreamFrame::Stanza(el)) = framer2.next_frame().unwrap() {
                assert_eq!(el.name, "auth");
                assert_eq!(BASE64.decode(el.text().as_bytes()).unwrap(), b"\0alice\0secret");
                break;
            }
            let n = tls.read(&mut buf).await.unwrap();
            framer2.push_bytes(&buf[..n]).unwrap();
        }
        tls.write_all(b"<success xmlns='urn:ietf:params:xml:ns:xmpp-sasl'/>").await.unwrap();
        framer2.reset();

        // Post-auth stream open + Bind + SM
        loop {
            let n = tls.read(&mut buf).await.unwrap();
            framer2.push_bytes(&buf[..n]).unwrap();
            if matches!(framer2.next_frame().unwrap(), Some(StreamFrame::Open { .. })) {
                break;
            }
        }
        tls.write_all(b"<stream:stream from='example.org' id='s4' version='1.0' xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams'><stream:features><bind xmlns='urn:ietf:params:xml:ns:xmpp-bind'/><sm xmlns='urn:xmpp:sm:3'/></stream:features>").await.unwrap();

        // Expect bind iq
        let bind_id = loop {
            if let Some(StreamFrame::Stanza(el)) = framer2.next_frame().unwrap()
                && el.name == "iq" {
                    break el.attr("id").unwrap().to_string();
                }
            let n = tls.read(&mut buf).await.unwrap();
            framer2.push_bytes(&buf[..n]).unwrap();
        };
        tls.write_all(
            format!("<iq type='result' id='{bind_id}'><bind xmlns='urn:ietf:params:xml:ns:xmpp-bind'><jid>alice@example.org/ward</jid></bind></iq>").as_bytes(),
        ).await.unwrap();

        // Expect SM enable
        loop {
            if let Some(StreamFrame::Stanza(el)) = framer2.next_frame().unwrap()
                && el.name == "enable" {
                    break;
                }
            let n = tls.read(&mut buf).await.unwrap();
            framer2.push_bytes(&buf[..n]).unwrap();
        }
        tls.write_all(b"<enabled xmlns='urn:xmpp:sm:3' id='sm-1' resume='true'/>").await.unwrap();

        // Send a server->client ping IQ and expect client to reply automatically
        tls.write_all(format!("<iq type='get' from='example.org' id='srv-ping'><ping xmlns='{NS_PING}'/></iq>").as_bytes()).await.unwrap();

        let mut handled_ping = false;
        let mut handled_msg = false;
        let mut handled_disco = false;
        let mut handled_r = false;
        while !(handled_ping && handled_msg && handled_disco && handled_r) {
            if let Some(frame) = framer2.next_frame().unwrap() {
                match frame {
                    StreamFrame::Stanza(el) if el.name == "iq" && el.attr("id") == Some("srv-ping") => {
                        assert_eq!(el.attr("type"), Some("result"));
                        handled_ping = true;
                    }
                    StreamFrame::Stanza(el) if el.name == "iq" && el.attr("type") == Some("get") => {
                        let id = el.attr("id").unwrap();
                        tls.write_all(format!("<iq type='result' id='{id}' from='example.org'><query xmlns='{NS_DISCO_INFO}'><feature var='{NS_MAM}'/></query></iq>").as_bytes()).await.unwrap();
                        handled_disco = true;
                    }
                    StreamFrame::Stanza(el) if el.name == "message" => {
                        handled_msg = true;
                    }
                    StreamFrame::Stanza(el) if el.name == "r" => {
                        tls.write_all(b"<a xmlns='urn:xmpp:sm:3' h='3'/>").await.unwrap();
                        handled_r = true;
                    }
                    _ => {}
                }
            } else {
                let n = tls.read(&mut buf).await.unwrap();
                if n == 0 {
                    break;
                }
                framer2.push_bytes(&buf[..n]).unwrap();
            }
        }
    });

    let prompted = Arc::new(AtomicBool::new(false));
    let prompted_cl = prompted.clone();
    let expected_fp_cl = expected_fp.clone();

    let mut cfg = ConnectConfig::new(Jid::parse("alice@example.org").unwrap(), "secret");
    cfg.host_override = Some(("127.0.0.1".into(), port));
    cfg.allow_plain = true;
    cfg.keepalive_interval = None;
    cfg.pin_callback = Some(PinPromptCallback::new(move |info| {
        let p = prompted_cl.clone();
        let fp = expected_fp_cl.clone();
        async move {
            assert_eq!(info.sha256, fp);
            p.store(true, Ordering::SeqCst);
            CertPinDecision::Accept
        }
    }));

    let (client, mut events) = XmppClient::connect(cfg).await.unwrap();
    assert!(prompted.load(Ordering::SeqCst));
    assert_eq!(client.bound_jid().await.full(), "alice@example.org/ward");
    assert!(client.sm_enabled().await);

    // IQ request/response tracking
    let info = disco::fetch_info(&client, Some("example.org"), "", Duration::from_secs(5))
        .await
        .unwrap();
    assert!(info.features.contains(NS_MAM));

    // Send message & verify XEP-0198 StanzaAcked event
    let msg = stanzas::build_message("bob@example.org", "chat", Some("m-ack-1"), Some("hello"));
    client.send_stanza(msg).await.unwrap();

    let mut got_connected = false;
    let mut got_ack = false;
    let mut got_xml_out = false;
    let mut got_xml_in = false;
    while let Some(ev) = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .unwrap()
    {
        match ev {
            StreamEvent::Connected { bound_jid, resumed } => {
                assert_eq!(bound_jid.full(), "alice@example.org/ward");
                assert!(!resumed);
                got_connected = true;
            }
            StreamEvent::Xml { incoming, xml } => {
                if !incoming && xml.contains("m-ack-1") {
                    got_xml_out = true;
                }
                if incoming && xml.contains("iq") {
                    got_xml_in = true;
                }
            }
            StreamEvent::StanzaAcked { id } if id == "m-ack-1" => {
                got_ack = true;
                break;
            }
            _ => {}
        }
    }
    assert!(got_connected);
    assert!(got_ack);
    assert!(got_xml_out);
    assert!(got_xml_in);

    client.disconnect().await.unwrap();
    server_task.await.unwrap();
}
