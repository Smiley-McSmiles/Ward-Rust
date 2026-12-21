//! Comprehensive RFC 6120/6121 and XEP protocol conformance test suite for `ward-xmpp`.

use std::sync::Arc;

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use ward_xmpp::admin::{self, CommandStatus};
use sha2::Digest;
use ward_xmpp::client::{
    parse_sm_element, sm_ack, sm_enable, sm_request, sm_resume, ConnectConfig, SmPacket, SmState,
    StreamEvent, XmppClient,
};
use ward_xmpp::disco::{self, DiscoInfo, Identity};
use ward_xmpp::forms::{DataForm, Field, FieldType, FormKind};
use ward_xmpp::jid::{valid_bare_jid, Jid};
use ward_xmpp::pep;
use ward_xmpp::register;
use ward_xmpp::resolver::{order_srv, SrvRecord};
use ward_xmpp::sasl::{self, ChannelBinding, SaslMechanism, SaslSession};
use ward_xmpp::stanzas::{
    add_chat_state, add_correction, add_direct_invite, add_eme, add_file_sharing, add_hint,
    add_markable, add_marker, add_mention, add_nick, add_oob, add_origin_id, add_reactions,
    add_receipt, add_receipt_request, add_reply, add_retraction, add_spoiler, build_message,
    format_stamp, is_valid_wrapper_sender, moderation_request, parse_message, parse_stamp,
    reply_fallback, ChatState, FileInfo, MarkerKind, Wrapper, WrapperKind, NS_CARBONS, NS_CLIENT,
    NS_DELAY, NS_FORWARD, NS_MODERATE, NS_MODERATE_0, NS_OCCUPANT_ID, NS_OMEMO2, NS_RETRACT,
    NS_SID,
};
use ward_xmpp::xml::{Element, StreamFrame, StreamFramer};
use ward_xmpp::NS_SM;

// ========================================================================= RFC 6120 XML & Framing

#[test]
fn rfc6120_stream_framing_and_namespace_inheritance() {
    let mut framer = StreamFramer::new();
    let chunks: &[&[u8]] = &[
        b"\xEF\xBB\xBF<?xml version='1.0'?>\r\n",
        b"<stream:stream xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams' ",
        b"from='example.org' id='s1' version='1.0'>\n  ",
        b"<!-- keepalive -->",
        b"<message from='romeo@example.org' to='juliet@example.org'>",
        b"<body>Hello &lt;world&gt; &amp; &#x1F600;</body>",
        b"<custom xmlns=''/>",
        b"</message>",
        b"</stream:stream>",
    ];

    let mut frames = Vec::new();
    for chunk in chunks {
        framer.push_bytes(chunk).unwrap();
        while let Some(f) = framer.next_frame().unwrap() {
            frames.push(f);
        }
    }

    assert_eq!(frames.len(), 3);
    match &frames[0] {
        StreamFrame::Open {
            id,
            from,
            version,
            ..
        } => {
            assert_eq!(id.as_deref(), Some("s1"));
            assert_eq!(from.as_deref(), Some("example.org"));
            assert_eq!(version.as_deref(), Some("1.0"));
        }
        other => panic!("expected Open, got {other:?}"),
    }
    match &frames[1] {
        StreamFrame::Stanza(el) => {
            assert_eq!(el.name, "message");
            assert_eq!(el.ns, NS_CLIENT);
            assert_eq!(el.child_text("body", NS_CLIENT).as_deref(), Some("Hello <world> & 😀"));
            let custom = el.child("custom", "").expect("custom child with empty ns");
            assert_eq!(custom.ns, "");
            // Re-serializing with parent NS_CLIENT omits redundant jabber:client and preserves xmlns=""
            let xml = el.to_xml_with_parent_ns(NS_CLIENT);
            assert!(!xml.contains("xmlns=\"jabber:client\""));
            assert!(xml.contains("<custom xmlns=\"\"/>"));
        }
        other => panic!("expected Stanza, got {other:?}"),
    }
    assert_eq!(frames[2], StreamFrame::Close);
}

// ========================================================================= RFC 6120 SASL & XEP-0440

#[test]
fn rfc6120_sasl_mechanisms_and_scram_sha1_plus() {
    // Priority: EXTERNAL > SCRAM-SHA-256-PLUS > SCRAM-SHA-256 > SCRAM-SHA-1-PLUS > SCRAM-SHA-1 > PLAIN
    let offered = vec![
        "PLAIN".into(),
        "SCRAM-SHA-1".into(),
        "SCRAM-SHA-1-PLUS".into(),
        "SCRAM-SHA-256".into(),
        "SCRAM-SHA-256-PLUS".into(),
        "EXTERNAL".into(),
    ];
    assert_eq!(
        sasl::select_mechanism(&offered, true, true, true, true),
        Some(SaslMechanism::External)
    );
    assert_eq!(
        sasl::select_mechanism(&offered, true, true, true, false),
        Some(SaslMechanism::ScramSha256Plus)
    );
    assert_eq!(
        sasl::select_mechanism(&offered, true, false, true, false),
        Some(SaslMechanism::ScramSha256)
    );

    let sha1_only = vec!["PLAIN".into(), "SCRAM-SHA-1".into(), "SCRAM-SHA-1-PLUS".into()];
    assert_eq!(
        sasl::select_mechanism(&sha1_only, true, true, true, false),
        Some(SaslMechanism::ScramSha1Plus)
    );
    assert_eq!(
        sasl::select_mechanism(&sha1_only, true, false, true, false),
        Some(SaslMechanism::ScramSha1)
    );
    assert_eq!(
        sasl::select_mechanism(&["PLAIN".into()], false, false, true, false),
        None
    );

    // SCRAM-SHA-1-PLUS with XEP-0440 tls-exporter channel binding
    let cb = ChannelBinding::TlsExporter(vec![0xAA; 32]);
    let mut sess = SaslSession::with_nonce(
        SaslMechanism::ScramSha1Plus,
        None,
        "alice",
        "secret",
        cb,
        true,
        "clientnonce",
    );
    let init = String::from_utf8(sess.initial_response().unwrap().unwrap()).unwrap();
    assert_eq!(init, "p=tls-exporter,,n=alice,r=clientnonce");

    let salt_b64 = BASE64.encode(b"saltsalt");
    let server_first = format!("r=clientnonceservernonce,s={salt_b64},i=4096");
    let resp = String::from_utf8(sess.step(server_first.as_bytes()).unwrap().unwrap()).unwrap();
    let expected_c = BASE64.encode([b"p=tls-exporter,,".as_slice(), &[0xAA; 32]].concat());
    assert!(resp.starts_with(&format!("c={expected_c},r=clientnonceservernonce,p=")));

    // SCRAM-SHA-256 without -PLUS when server did not offer -PLUS uses 'y,,' GS2 header
    let mut non_plus = SaslSession::with_nonce(
        SaslMechanism::ScramSha256,
        None,
        "alice",
        "secret",
        ChannelBinding::TlsExporter(vec![0x11; 32]),
        false,
        "cnonce",
    );
    let init2 = String::from_utf8(non_plus.initial_response().unwrap().unwrap()).unwrap();
    assert_eq!(init2, "y,,n=alice,r=cnonce");
}

// ========================================================================= RFC 7622 JID & RFC 2782 SRV

#[test]
fn rfc7622_jid_and_rfc2782_srv() {
    let j = Jid::parse("Alice@Example.ORG/Ward-Desktop").unwrap();
    assert_eq!(j.local(), Some("alice"));
    assert_eq!(j.domain(), "example.org");
    assert_eq!(j.resource(), Some("Ward-Desktop"));
    assert_eq!(j.bare(), "alice@example.org");
    assert!(valid_bare_jid("alice@example.org"));
    assert!(!valid_bare_jid("alice@example.org/res"));
    assert!(Jid::parse("bad jid@example.org").is_err());

    let ordered = order_srv(&[
        SrvRecord {
            priority: 20,
            weight: 10,
            port: 5222,
            target: "b.example.org.".into(),
        },
        SrvRecord {
            priority: 10,
            weight: 10,
            port: 5223,
            target: "a.example.org.".into(),
        },
    ]);
    assert_eq!(ordered[0], ("a.example.org".into(), 5223));
    assert_eq!(ordered[1], ("b.example.org".into(), 5222));
}

// ========================================================================= XEP-0030 & XEP-0115 Caps

#[test]
fn xep0115_official_complex_caps_hash_vector() {
    // XEP-0115 §5.4 Complex Generation Example -> expected hash: q07IKJEyjvHSyhy//CH0CxmKi8w=
    let mut info = DiscoInfo {
        jid: "benvolio@montague.lit/mobile".into(),
        node: "http://psi-im.org#q07IKJEyjvHSyhy//CH0CxmKi8w=".into(),
        identities: vec![
            Identity {
                category: "client".into(),
                kind: "pc".into(),
                lang: "en".into(),
                name: "Psi 0.11".into(),
            },
            Identity {
                category: "client".into(),
                kind: "pc".into(),
                lang: "el".into(),
                name: "Ψ 0.11".into(),
            },
        ],
        features: [
            "http://jabber.org/protocol/caps",
            "http://jabber.org/protocol/disco#info",
            "http://jabber.org/protocol/disco#items",
            "http://jabber.org/protocol/muc",
        ]
        .into_iter()
        .map(String::from)
        .collect(),
        forms: vec![DataForm {
            kind: FormKind::Result,
            fields: vec![
                Field {
                    var: "FORM_TYPE".into(),
                    field_type: FieldType::Hidden,
                    values: vec!["urn:xmpp:dataforms:softwareinfo".into()],
                    ..Default::default()
                },
                Field {
                    var: "ip_version".into(),
                    field_type: FieldType::TextMulti,
                    values: vec!["ipv4".into(), "ipv6".into()],
                    ..Default::default()
                },
                Field {
                    var: "os".into(),
                    field_type: FieldType::TextSingle,
                    values: vec!["Mac".into()],
                    ..Default::default()
                },
                Field {
                    var: "os_version".into(),
                    field_type: FieldType::TextSingle,
                    values: vec!["10.5.1".into()],
                    ..Default::default()
                },
                Field {
                    var: "software".into(),
                    field_type: FieldType::TextSingle,
                    values: vec!["Psi".into()],
                    ..Default::default()
                },
                Field {
                    var: "software_version".into(),
                    field_type: FieldType::TextSingle,
                    values: vec!["0.11".into()],
                    ..Default::default()
                },
            ],
            ..Default::default()
        }],
    };
    // Reverse order of identities and values to verify sorting
    info.identities.reverse();
    info.forms[0].fields.reverse();

    assert_eq!(disco::caps_hash(&info), "q07IKJEyjvHSyhy//CH0CxmKi8w=");

    let c = disco::build_caps_c("https://ward.chat", &info);
    assert_eq!(c.attr("hash"), Some("sha-1"));
    assert_eq!(c.attr("node"), Some("https://ward.chat"));
    assert_eq!(c.attr("ver"), Some("q07IKJEyjvHSyhy//CH0CxmKi8w="));
}

// ========================================================================= XEP-0198 Stream Management

#[test]
fn xep0198_mod32_wraparound_and_packets() {
    let mut sm = SmState {
        enabled: true,
        sm_id: Some("sm-1".into()),
        resumable: true,
        inbound_count: u32::MAX,
        outbound_count: u32::MAX - 1,
        ..Default::default()
    };
    sm.record_inbound();
    assert_eq!(sm.inbound_count, 0); // 2^32 wraparound

    let m1 = build_message("a@example.org", "chat", Some("m1"), Some("1"));
    let m2 = build_message("a@example.org", "chat", Some("m2"), Some("2"));
    let m3 = build_message("a@example.org", "chat", Some("m3"), Some("3"));
    assert_eq!(sm.record_outbound(m1), u32::MAX);
    assert_eq!(sm.record_outbound(m2), 0);
    assert_eq!(sm.record_outbound(m3), 1);

    // Server acks h=0 -> m1 (u32::MAX) and m2 (0) are acked; m3 (1) stays unacked
    let acked = sm.acknowledge(0);
    assert_eq!(acked.len(), 2);
    assert_eq!(acked[0].attr("id"), Some("m1"));
    assert_eq!(acked[1].attr("id"), Some("m2"));
    assert_eq!(sm.unacked.len(), 1);
    assert_eq!(sm.unacked[0].1.attr("id"), Some("m3"));

    assert_eq!(
        parse_sm_element(&sm_enable(true)),
        Some(SmPacket::Enable { resume: true })
    );
    assert_eq!(
        parse_sm_element(&sm_resume("sm-1", 42)),
        Some(SmPacket::Resume {
            previd: "sm-1".into(),
            h: 42
        })
    );
    assert_eq!(parse_sm_element(&sm_request()), Some(SmPacket::Request));
    assert_eq!(parse_sm_element(&sm_ack(42)), Some(SmPacket::Ack { h: 42 }));
}

#[tokio::test]
async fn xep0198_resume_resends_unacked_and_xep0199_inbound_ping() {
    const TEST_CERT_B64: &str = "MIIBeDCCAR6gAwIBAgIUbR+XD5cN+s3S0lDUx9QIyuhv+wQwCgYIKoZIzj0EAwIwFjEUMBIGA1UEAwwLZXhhbXBsZS5vcmcwHhcNMjYxMjA2MjM0MDI5WhcNMzYxMjAzMjM0MDI5WjAWMRQwEgYDVQQDDAtleGFtcGxlLm9yZzBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABMwgXxgCF66Jgcy3nG3gF41j9CFetMU3O+B9x3rX6iDu5SyoeXtXqbb7UbjXzCXXzARBDmRO5jdhYWCQulMOhFujSjBIMB0GA1UdDgQWBBQ7DR9g5C17mt6hySfAGkoqgXUIxzAPBgNVHRMBAf8EBTADAQH/MBYGA1UdEQQPMA2CC2V4YW1wbGUub3JnMAoGCCqGSM49BAMCA0gAMEUCIQD2swotLS2dhjCE9Cxa5il6WozPOBlE8p+RoI145xG3ZwIgffdibH9MwCjCCiKShs5gfSl7/MRrY/7O/hanSuenxug=";
    const TEST_KEY_B64: &str = "MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgZAHz1GQ56+dUX3n4eLXydEoIpZw+AcjDey7sZAzl3umhRANCAATMIF8YAheuiYHMt5xt4BeNY/QhXrTFNzvgfcd61+og7uUsqHl7V6m2+1G418wl18wEQQ5kTuY3YWFgkLpTDoRb";

    let cert_der = BASE64.decode(TEST_CERT_B64).unwrap();
    let key_der = BASE64.decode(TEST_KEY_B64).unwrap();
    let expected_fp = hex::encode(sha2::Sha256::digest(&cert_der));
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
    let addr = listener.local_addr().unwrap();

    let server_task = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let mut tls = acceptor.accept(tcp).await.unwrap();
        let mut framer = StreamFramer::new();
        let mut buf = [0u8; 4096];

        // 1. Open stream -> advertise SASL PLAIN
        loop {
            let n = tls.read(&mut buf).await.unwrap();
            framer.push_bytes(&buf[..n]).unwrap();
            if let Some(StreamFrame::Open { .. }) = framer.next_frame().unwrap() {
                break;
            }
        }
        tls.write_all(
            b"<?xml version='1.0'?><stream:stream xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams' from='example.org' id='s1' version='1.0'><stream:features><mechanisms xmlns='urn:ietf:params:xml:ns:xmpp-sasl'><mechanism>PLAIN</mechanism></mechanisms></stream:features>",
        )
        .await
        .unwrap();

        // 2. Expect <auth>
        let _auth = loop {
            if let Some(StreamFrame::Stanza(e)) = framer.next_frame().unwrap() {
                break e;
            }
            let n = tls.read(&mut buf).await.unwrap();
            framer.push_bytes(&buf[..n]).unwrap();
        };
        tls.write_all(b"<success xmlns='urn:ietf:params:xml:ns:xmpp-sasl'/>")
            .await
            .unwrap();
        framer.reset();

        // 3. Post-SASL stream open -> advertise SM
        loop {
            if let Some(StreamFrame::Open { .. }) = framer.next_frame().unwrap() {
                break;
            }
            let n = tls.read(&mut buf).await.unwrap();
            framer.push_bytes(&buf[..n]).unwrap();
        }
        tls.write_all(
            b"<?xml version='1.0'?><stream:stream xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams' from='example.org' id='s2' version='1.0'><stream:features><bind xmlns='urn:ietf:params:xml:ns:xmpp-bind'/><sm xmlns='urn:xmpp:sm:3'/></stream:features>",
        )
        .await
        .unwrap();

        // 4. Expect <resume previd='sm-prev' h='5'/>
        let resume_el = loop {
            if let Some(StreamFrame::Stanza(e)) = framer.next_frame().unwrap() {
                break e;
            }
            let n = tls.read(&mut buf).await.unwrap();
            framer.push_bytes(&buf[..n]).unwrap();
        };
        assert_eq!(resume_el.name, "resume");
        assert_eq!(resume_el.ns, NS_SM);
        assert_eq!(resume_el.attr("previd"), Some("sm-prev"));
        assert_eq!(resume_el.attr("h"), Some("5"));

        // Reply <resumed previd='sm-prev' h='1'/> -> client must resend msg #2!
        tls.write_all(b"<resumed xmlns='urn:xmpp:sm:3' previd='sm-prev' h='1'/>")
            .await
            .unwrap();

        let resent = loop {
            if let Some(StreamFrame::Stanza(e)) = framer.next_frame().unwrap() {
                break e;
            }
            let n = tls.read(&mut buf).await.unwrap();
            framer.push_bytes(&buf[..n]).unwrap();
        };
        assert_eq!(resent.name, "message");
        assert_eq!(resent.attr("id"), Some("unacked-2"));

        // 5. Send inbound XEP-0199 ping to client and verify automatic <iq type='result'/>
        tls.write_all(
            b"<iq type='get' from='example.org' to='alice@example.org/res' id='srv-ping-1'><ping xmlns='urn:xmpp:ping'/></iq>",
        )
        .await
        .unwrap();

        let pong = loop {
            if let Some(StreamFrame::Stanza(e)) = framer.next_frame().unwrap() {
                break e;
            }
            let n = tls.read(&mut buf).await.unwrap();
            framer.push_bytes(&buf[..n]).unwrap();
        };
        assert_eq!(pong.name, "iq");
        assert_eq!(pong.attr("type"), Some("result"));
        assert_eq!(pong.attr("id"), Some("srv-ping-1"));
        assert_eq!(pong.attr("to"), Some("example.org"));
    });

    let mut prev_sm = SmState {
        enabled: true,
        sm_id: Some("sm-prev".into()),
        resumable: true,
        inbound_count: 5,
        outbound_count: 0,
        ..Default::default()
    };
    prev_sm.record_outbound(build_message("bob@example.org", "chat", Some("acked-1"), Some("1")));
    prev_sm.record_outbound(build_message("bob@example.org", "chat", Some("unacked-2"), Some("2")));

    let mut cfg = ConnectConfig::new(Jid::parse("alice@example.org").unwrap(), "pw");
    cfg.host_override = Some(("127.0.0.1".into(), addr.port()));
    cfg.direct_tls = true;
    cfg.allow_plain = true;
    cfg.pinned_cert_sha256 = Some(expected_fp);
    cfg.sm_resume = Some(prev_sm);

    let (client, mut rx) = XmppClient::connect(cfg).await.unwrap();
    let mut got_connected = false;
    while let Some(ev) = rx.recv().await {
        if let StreamEvent::Connected { resumed, .. } = ev {
            assert!(resumed);
            got_connected = true;
            break;
        }
    }
    assert!(got_connected);

    server_task.await.unwrap();
    client.disconnect().await.unwrap();
}

// ========================================================================= XEP-0280 Carbons & XEP-0313 MAM Spoofing

#[test]
fn xep0280_carbons_and_xep0313_mam_spoofing_validation() {
    let carbon_xml = format!(
        "<message xmlns='{NS_CLIENT}' from='attacker@evil.org' to='me@example.org/res'>\
            <received xmlns='{NS_CARBONS}'>\
                <forwarded xmlns='{NS_FORWARD}'>\
                    <delay xmlns='{NS_DELAY}' stamp='2026-01-01T00:00:00Z'/>\
                    <message xmlns='{NS_CLIENT}' from='friend@example.org' to='me@example.org' type='chat'>\
                        <body>Spoofed</body>\
                    </message>\
                </forwarded>\
            </received>\
        </message>"
    );
    let el = Element::from_xml(&carbon_xml).unwrap();
    let pm = parse_message(&el);
    let w = pm.wrapper.as_ref().expect("wrapper parsed");
    assert_eq!(w.kind, WrapperKind::CarbonReceived);
    assert!(w.delay.is_some());
    assert!(!is_valid_wrapper_sender(w, "me@example.org", "example.org", |_| false));

    let valid_carbon = Wrapper {
        kind: WrapperKind::CarbonSent,
        delay: None,
        queryid: String::new(),
        archive_id: String::new(),
        from_jid: "ME@example.org".into(),
    };
    assert!(is_valid_wrapper_sender(&valid_carbon, "me@example.org", "example.org", |_| false));

    let spoofed_mam = Wrapper {
        kind: WrapperKind::Mam,
        delay: None,
        queryid: "q1".into(),
        archive_id: "a1".into(),
        from_jid: "attacker@evil.org".into(),
    };
    assert!(!is_valid_wrapper_sender(&spoofed_mam, "me@example.org", "example.org", |r| r == "room@muc.example.org"));

    let muc_mam = Wrapper {
        kind: WrapperKind::Mam,
        delay: None,
        queryid: "q1".into(),
        archive_id: "a1".into(),
        from_jid: "room@muc.example.org".into(),
    };
    assert!(is_valid_wrapper_sender(&muc_mam, "me@example.org", "example.org", |r| r == "room@muc.example.org"));
}

// ========================================================================= XEP-0060/0163 PEP, XEP-0004 Forms, XEP-0077 IBR, XEP-0050/0133 Admin

#[test]
fn xep0060_pep_xep0004_xep0077_xep0050_conformance() {
    // XEP-0060 / XEP-0163 PEP
    let pub_el = pep::build_publish(
        "urn:xmpp:bookmarks:1",
        Element::new("conference", "urn:xmpp:bookmarks:1").with_attr("name", "Ward"),
        Some("ward@conference.example.org"),
        Some(&[("pubsub#access_model", vec!["whitelist".into()])]),
    );
    assert_eq!(pub_el.ns, ward_xmpp::NS_PUBSUB);
    assert!(pub_el.child("publish-options", ward_xmpp::NS_PUBSUB).is_some());

    let retract_el = pep::build_retract("urn:xmpp:bookmarks:1", "ward@conference.example.org", true);
    assert_eq!(
        retract_el.child("retract", ward_xmpp::NS_PUBSUB).and_then(|r| r.attr("notify")),
        Some("true")
    );

    let event_msg = Element::from_xml(
        "<message xmlns='jabber:client' from='alice@example.org'>\
            <event xmlns='http://jabber.org/protocol/pubsub#event'>\
                <items node='urn:xmpp:bookmarks:1'>\
                    <item id='room@muc.example.org'><conference xmlns='urn:xmpp:bookmarks:1' autojoin='true'/></item>\
                    <retract id='old@muc.example.org'/>\
                </items>\
            </event>\
        </message>",
    )
    .unwrap();
    let events = pep::parse_event(&event_msg).unwrap();
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].items.len(), 1);
    assert_eq!(events[0].retracted, vec!["old@muc.example.org"]);

    // XEP-0004 + XEP-0221 + XEP-0231 CAPTCHA DataForm
    let form_xml = Element::from_xml(
        "<iq xmlns='jabber:client' type='result'>\
            <query xmlns='jabber:iq:register'>\
                <x xmlns='jabber:x:data' type='form'>\
                    <title>Register</title>\
                    <field var='FORM_TYPE' type='hidden'><value>jabber:iq:register</value></field>\
                    <field var='username' type='text-single'><required/></field>\
                    <field var='ocr' type='text-single'>\
                        <media xmlns='urn:xmpp:media-element' width='120' height='40'>\
                            <uri type='image/png'>cid:sha1+abc@bob.xmpp.org</uri>\
                        </media>\
                    </field>\
                </x>\
                <data xmlns='urn:xmpp:bob' cid='sha1+abc@bob.xmpp.org' type='image/png'>AQID</data>\
            </query>\
        </iq>",
    )
    .unwrap();
    let reg = register::parse_query("example.org", &form_xml);
    let form = reg.form.unwrap();
    assert_eq!(form.form_type(), "jabber:iq:register");
    assert_eq!(form.missing_required().len(), 1);
    assert_eq!(form.get("ocr").unwrap().media[0].data.as_deref(), Some(&[1u8, 2, 3][..]));

    // XEP-0050 / XEP-0133 Ad-Hoc Admin
    assert_eq!(
        admin::admin_node("add-user"),
        "http://jabber.org/protocol/admin#add-user"
    );
    let exec = admin::build_execute("http://jabber.org/protocol/admin#add-user");
    assert_eq!(exec.attr("action"), Some("execute"));
    let step_iq = Element::from_xml(
        "<iq xmlns='jabber:client' type='result'>\
            <command xmlns='http://jabber.org/protocol/commands' node='http://jabber.org/protocol/admin#add-user' sessionid='s1' status='completed'>\
                <note type='info'>User added</note>\
            </command>\
        </iq>",
    )
    .unwrap();
    let step = admin::parse_command("example.org", "http://jabber.org/protocol/admin#add-user", &step_iq);
    assert_eq!(step.status, CommandStatus::Completed);
    assert!(step.finished());
    assert_eq!(step.notes[0].text, "User added");
}

// ========================================================================= All Message & Extension XEPs

#[test]
fn xep_message_extensions_conformance() {
    let mut msg = build_message("bob@example.org", "chat", Some("msg-1"), Some("Hello Bob"));
    add_origin_id(&mut msg, "orig-1");
    add_receipt_request(&mut msg);
    add_markable(&mut msg);
    add_chat_state(&mut msg, ChatState::Composing);
    add_correction(&mut msg, "msg-0");
    add_hint(&mut msg, "store");
    add_spoiler(&mut msg, "Plot twist");
    add_nick(&mut msg, "Alice");
    add_mention(&mut msg, "xmpp:bob@example.org", 6, 9);
    add_eme(&mut msg, NS_OMEMO2, "OMEMO");
    add_oob(&mut msg, "https://example.org/file.png", "Photo");
    add_direct_invite(&mut msg, "room@muc.example.org", "Join us", "pw123");
    add_file_sharing(
        &mut msg,
        &FileInfo {
            url: "https://example.org/pic.jpg".into(),
            name: "pic.jpg".into(),
            mime: "image/jpeg".into(),
            size: Some(4096),
            width: Some(800),
            height: Some(600),
            sha256: "00".repeat(32),
            ..Default::default()
        },
        "inline",
    );
    msg.add_child(Element::new("occupant-id", NS_OCCUPANT_ID).with_attr("id", "occ-123"));
    msg.add_child(
        Element::new("stanza-id", NS_SID)
            .with_attr("by", "Example.ORG")
            .with_attr("id", "sid-999"),
    );

    let parsed = parse_message(&msg);
    assert_eq!(parsed.origin_id, "orig-1");
    assert!(parsed.receipt_request);
    assert!(parsed.markable);
    assert_eq!(parsed.chat_state, Some(ChatState::Composing));
    assert_eq!(parsed.correction_of, "msg-0");
    assert!(parsed.hints.contains("store"));
    assert_eq!(parsed.spoiler.as_deref(), Some("Plot twist"));
    assert_eq!(parsed.nick, "Alice");
    assert_eq!(parsed.mentions, vec![("xmpp:bob@example.org".into(), 6, 9)]);
    assert_eq!(parsed.eme, NS_OMEMO2);
    assert_eq!(parsed.oob, vec![("https://example.org/file.png".into(), "Photo".into())]);
    assert_eq!(
        parsed.direct_invite,
        Some(("room@muc.example.org".into(), "pw123".into(), "Join us".into()))
    );
    assert_eq!(parsed.files.len(), 1);
    assert_eq!(parsed.files[0].sha256, "00".repeat(32));
    assert_eq!(parsed.occupant_id, "occ-123");
    assert_eq!(parsed.stanza_ids.get("example.org").map(String::as_str), Some("sid-999"));

    // XEP-0461 Replies + XEP-0428 Unicode codepoint Fallback
    let fb = reply_fallback("Original message 😀", "Bob", 2);
    let mut reply_msg = build_message("bob@example.org", "chat", Some("r1"), Some(&format!("{fb}My reply")));
    add_reply(&mut reply_msg, "bob@example.org", "orig-msg", &fb);
    let parsed_reply = parse_message(&reply_msg);
    assert_eq!(parsed_reply.reply_to, Some(("bob@example.org".into(), "orig-msg".into())));
    assert_eq!(parsed_reply.display_body(), "My reply");

    // XEP-0444 Reactions & XEP-0424 Retraction
    let mut react_msg = build_message("bob@example.org", "chat", Some("rx1"), None);
    add_reactions(&mut react_msg, "orig-msg", &["👍".into(), "🎉".into()]);
    let parsed_react = parse_message(&react_msg);
    assert_eq!(parsed_react.reactions, Some(("orig-msg".into(), vec!["👍".into(), "🎉".into()])));

    let mut ret_msg = build_message("bob@example.org", "chat", Some("ret1"), None);
    add_retraction(&mut ret_msg, "orig-msg");
    let parsed_ret = parse_message(&ret_msg);
    assert_eq!(parsed_ret.retraction_of, "orig-msg");
    assert_eq!(parsed_ret.display_body(), "");

    // XEP-0425 Moderation (both v1 and legacy v0)
    let [mod_v1, mod_v0] = moderation_request("stanza-1", "spam");
    assert_eq!(mod_v1.ns, NS_MODERATE);
    assert!(mod_v0.child("moderate", NS_MODERATE_0).is_some());

    let mod_v1_msg = Element::from_xml(&format!(
        "<message xmlns='{NS_CLIENT}' from='room@muc.example.org' type='groupchat'>\
            <retract xmlns='{NS_RETRACT}' id='stanza-1'>\
                <moderated xmlns='{NS_MODERATE}' by='mod@muc.example.org'>\
                    <occupant-id xmlns='{NS_OCCUPANT_ID}' id='occ-mod'/>\
                </moderated>\
                <reason>spam</reason>\
            </retract>\
        </message>"
    ))
    .unwrap();
    let pm_mod = parse_message(&mod_v1_msg);
    let m = pm_mod.moderation.unwrap();
    assert_eq!(m.target, "stanza-1");
    assert_eq!(m.by, "mod@muc.example.org");
    assert_eq!(m.reason, "spam");
    assert_eq!(m.occupant_id, "occ-mod");

    // XEP-0082 Timestamps
    let ts = parse_stamp("2026-12-07T01:45:47.123456Z").unwrap();
    assert_eq!(format_stamp(ts), "2026-12-07T01:45:47.123456Z");
    assert!(parse_stamp("2026-12-07T01:45:47+02:00").is_some());

    // XEP-0184 Receipt & XEP-0333 Marker
    let mut rec_msg = build_message("bob@example.org", "chat", Some("rc1"), None);
    add_receipt(&mut rec_msg, "msg-1");
    assert_eq!(parse_message(&rec_msg).receipt_for, "msg-1");

    let mut mk_msg = build_message("bob@example.org", "chat", Some("mk1"), None);
    add_marker(&mut mk_msg, MarkerKind::Displayed, "msg-1");
    assert_eq!(parse_message(&mk_msg).marker, Some((MarkerKind::Displayed, "msg-1".into())));
}

#[test]
fn xml_empty_ns_reset_grandchild_and_rfc6120_restricted_xml() {
    // Child resetting xmlns="" under jabber:client must propagate "" to grandchildren
    let mut root = Element::new("message", NS_CLIENT);
    let mut empty_ns = Element::new("wrapper", "");
    empty_ns.add_child(Element::new("inner_empty", ""));
    empty_ns.add_child(Element::new("inner_client", NS_CLIENT));
    root.add_child(empty_ns);

    let xml = root.to_xml_with_parent_ns(NS_CLIENT);
    let reparsed = Element::from_xml(&format!("<root xmlns='{NS_CLIENT}'>{xml}</root>"))
        .unwrap()
        .child("message", NS_CLIENT)
        .unwrap()
        .clone();
    let w = reparsed.child("wrapper", "").unwrap();
    assert_eq!(w.ns, "");
    assert_eq!(w.child("inner_empty", "").unwrap().ns, "");
    assert_eq!(w.child("inner_client", NS_CLIENT).unwrap().ns, NS_CLIENT);

    // RFC 6120 §11.1 forbids DOCTYPE / ENTITY in XMPP streams
    let mut framer = StreamFramer::new();
    framer
        .push_bytes(b"<stream:stream xmlns='jabber:client' xmlns:stream='http://etherx.jabber.org/streams'><!DOCTYPE foo><message/>")
        .unwrap();
    assert!(matches!(framer.next_frame().unwrap(), Some(StreamFrame::Open { .. })));
    assert!(framer.next_frame().is_err());
}

#[test]
fn xep0115_identity_tuple_sort_xep0420_sce_proxy_ipv6_and_uri_edge_cases() {
    // XEP-0115 §5.1: category "a" MUST sort before "a-b" even though '/' > '-' in ASCII
    let info_ab = DiscoInfo {
        identities: vec![
            Identity {
                category: "a-b".into(),
                kind: "pc".into(),
                lang: String::new(),
                name: "Two".into(),
            },
            Identity {
                category: "a".into(),
                kind: "pc".into(),
                lang: String::new(),
                name: "One".into(),
            },
        ],
        ..Default::default()
    };
    let expected = BASE64.encode(sha1::Sha1::digest(b"a/pc//One<a-b/pc//Two<"));
    assert_eq!(disco::caps_hash(&info_ab), expected);

    // XEP-0420 SCE keeps XEP-0424 <retract>, <apply-to>, and XEP-0333 <acknowledged> inside SCE
    let mut ret = build_message("bob@example.org", "chat", Some("r-sce"), None);
    add_retraction(&mut ret, "target-99");
    add_marker(&mut ret, MarkerKind::Acknowledged, "target-98");
    let (inside, outside) = ward_xmpp::stanzas::split_content(&ret);
    assert!(inside.iter().any(|e| e.name == "retract"));
    assert!(inside.iter().any(|e| e.name == "apply-to"));
    assert!(inside.iter().any(|e| e.name == "acknowledged"));
    assert!(!outside.iter().any(|e| e.name == "apply-to"));

    // XEP-0447 SFS with aesgcm:// URL marks FileInfo.encrypted = true
    let sfs = Element::from_xml(
        "<file-sharing xmlns='urn:xmpp:sfs:0'>\
            <file xmlns='urn:xmpp:file:metadata:0'><name>pic.png</name></file>\
            <sources><url-data xmlns='http://jabber.org/protocol/url-data' target='aesgcm://files.example/pic.png#0011'/></sources>\
         </file-sharing>",
    )
    .unwrap();
    let fi = ward_xmpp::stanzas::parse_file(&sfs);
    assert!(fi.encrypted);

    // HTTP CONNECT wraps bare IPv6 literals in brackets
    let pcfg = ward_xmpp::proxy::ProxyConfig {
        kind: ward_xmpp::proxy::ProxyKind::Http,
        host: "127.0.0.1".into(),
        port: 8080,
        user: String::new(),
        password: String::new(),
    };
    let req = String::from_utf8(ward_xmpp::proxy::encode_http_connect("::1", 5222, &pcfg).unwrap()).unwrap();
    assert!(req.starts_with("CONNECT [::1]:5222 HTTP/1.1\r\nHost: [::1]:5222\r\n"));

    // URI edge cases: '=' in param key, 16-byte IV aesgcm, empty aesgcm host, 66-hex legacy OMEMO fp
    let mut params = std::collections::BTreeMap::new();
    params.insert("a=b".into(), "c=d".into());
    let built = ward_xmpp::uri::build_xmpp("alice@example.org", "message", &params, &Default::default(), &Default::default());
    let parsed = ward_xmpp::uri::parse_xmpp(&built).unwrap();
    assert_eq!(parsed.params.get("a=b").map(String::as_str), Some("c=d"));

    let legacy_fp = format!("05{}", "ab".repeat(32));
    let parsed_legacy = ward_xmpp::uri::parse_xmpp(&format!("xmpp:bob@example.org?omemo-sid-7={legacy_fp}")).unwrap();
    assert_eq!(parsed_legacy.omemo.get(&7).map(String::as_str), Some(legacy_fp.as_str()));

    let iv16 = [9u8; 16];
    let key32 = [7u8; 32];
    let link16 = ward_xmpp::uri::build_aesgcm("HTTPS://upload.example/a.bin", &iv16, &key32).unwrap();
    let parsed16 = ward_xmpp::uri::parse_aesgcm(&link16).unwrap();
    assert_eq!(parsed16.iv, iv16);
    assert_eq!(parsed16.key, key32);
    assert!(ward_xmpp::uri::parse_aesgcm("aesgcm://#0011").is_none());
}
