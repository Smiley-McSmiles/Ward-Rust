//! Diagnostic & regression tests for Ward-Rust <-> Ward-Rust, Ward-Rust <-> Ward-Android,
//! Ward-Rust <-> Ward-Python, and TURN relay connectivity.

use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::time::timeout;
use ward_calls::jingle;
use ward_calls::media::{MediaConfig, MediaConnectionState, MediaEvent, MediaSession};
use ward_calls::service::CallCoordinator;
use ward_calls::stun::{
    self, ALLOCATE_ERROR, ALLOCATE_REQUEST, ALLOCATE_SUCCESS, ATTR_DATA, ATTR_ERROR_CODE,
    ATTR_LIFETIME, ATTR_NONCE, ATTR_REALM, ATTR_XOR_PEER_ADDRESS, ATTR_XOR_RELAYED_ADDRESS,
    CREATE_PERMISSION_REQUEST, CREATE_PERMISSION_SUCCESS, DATA_INDICATION, SEND_INDICATION,
    StunMessage,
};
use ward_calls::IceServer;

#[tokio::test]
async fn inspect_str0m_offer_and_answer_through_jingle_roundtrip() {
    let caller = MediaSession::start(MediaConfig {
        audio: true,
        video: false,
        receive_video: false,
        bind_addr: Some("127.0.0.1:0".parse().unwrap()),
        ..Default::default()
    })
    .await
    .unwrap();
    let callee = MediaSession::start(MediaConfig {
        audio: true,
        video: false,
        receive_video: false,
        bind_addr: Some("127.0.0.1:0".parse().unwrap()),
        ..Default::default()
    })
    .await
    .unwrap();

    let caller_ev = caller.subscribe();
    let callee_ev = callee.subscribe();

    let offer_sdp = caller.create_offer().await.unwrap();
    let init_iq =
        jingle::session_initiate("sid-1", "alice@example.org/rust", &offer_sdp, true).unwrap();
    let decoded_offer = jingle::jingle_to_sdp_for_role(&init_iq, true).unwrap();
    let answer_sdp = callee.accept_offer(&decoded_offer).await.unwrap();
    let acc_iq =
        jingle::session_accept("sid-1", "bob@example.org/rust", &answer_sdp, true).unwrap();
    let decoded_answer = jingle::jingle_to_sdp_for_role(&acc_iq, false).unwrap();
    caller.set_answer(&decoded_answer).await.unwrap();

    let wait_connected = |mut rx: tokio::sync::broadcast::Receiver<MediaEvent>| async move {
        loop {
            match rx.recv().await {
                Ok(MediaEvent::StateChanged(
                    MediaConnectionState::Connected | MediaConnectionState::Completed,
                )) => return,
                Ok(_) => continue,
                Err(e) => panic!("rx err: {e}"),
            }
        }
    };

    timeout(Duration::from_secs(5), async {
        tokio::join!(wait_connected(caller_ev), wait_connected(callee_ev));
    })
    .await
    .expect("Jingle roundtrip with embedded candidates should connect ICE+DTLS");

    caller.close().await;
    callee.close().await;
}

/// Verify callee emits `LocalCandidate` with the offer's real `mid` (not hardcoded `"0"`).
#[tokio::test]
async fn callee_local_candidate_uses_offer_mid() {
    let caller = MediaSession::start(MediaConfig {
        audio: true,
        video: false,
        receive_video: false,
        bind_addr: Some("127.0.0.1:0".parse().unwrap()),
        ..Default::default()
    })
    .await
    .unwrap();
    let callee = MediaSession::start(MediaConfig {
        audio: true,
        video: false,
        receive_video: false,
        bind_addr: Some("127.0.0.1:0".parse().unwrap()),
        ..Default::default()
    })
    .await
    .unwrap();

    let mut callee_ev = callee.subscribe();
    let offer_sdp = caller.create_offer().await.unwrap();
    let offer_mid = offer_sdp
        .lines()
        .find_map(|l| l.trim().strip_prefix("a=mid:"))
        .expect("offer has a=mid:")
        .to_string();
    assert_ne!(offer_mid, "0", "str0m offers use random non-0 mid");

    let _answer_sdp = callee.accept_offer(&offer_sdp).await.unwrap();
    let ev = timeout(Duration::from_secs(2), async {
        loop {
            if let Ok(MediaEvent::LocalCandidate { mid, .. }) = callee_ev.recv().await {
                return mid;
            }
        }
    })
    .await
    .expect("callee should emit initial LocalCandidate");

    assert_eq!(
        ev, offer_mid,
        "callee LocalCandidate mid must match offer mid, not fallback '0'"
    );

    caller.close().await;
    callee.close().await;
}

/// Verify `add_remote_candidate` tolerates older Android `srflx`/`relay` candidates missing
/// `raddr`/`rport` instead of rejecting them.
#[tokio::test]
async fn remote_srflx_candidate_without_raddr_is_accepted() {
    let callee = MediaSession::start(MediaConfig {
        audio: true,
        video: false,
        receive_video: false,
        bind_addr: Some("127.0.0.1:0".parse().unwrap()),
        ..Default::default()
    })
    .await
    .unwrap();
    let _ = callee.create_offer().await.unwrap();

    // Missing raddr/rport — exactly what older Ward-Android emitted
    let broken_srflx = "candidate:67890 1 udp 1686052607 203.0.113.5 55000 typ srflx generation 0";
    callee
        .add_remote_candidate(broken_srflx)
        .await
        .expect("should normalize missing raddr/rport on srflx candidate");

    let broken_relay = "candidate:99999 1 udp 16777215 198.51.100.2 60000 typ relay generation 0";
    callee
        .add_remote_candidate(broken_relay)
        .await
        .expect("should normalize missing raddr/rport on relay candidate");

    callee.close().await;
}

/// True NAT simulation with `relay_only = false`:
/// Caller has a TURN relay (and `relay_only = false`), callee has NO direct reachability to
/// caller's host address (caller's host candidate is replaced with an unreachable RFC 5737 IP
/// AND callee's host candidate is replaced with an unreachable IP except via TURN relay).
/// Actually simpler & 100% deterministic:
/// Give caller ONLY callee's host candidate, give callee ONLY caller's RELAY candidate,
/// AND verify the mini TURN server actually relays packets (SendIndication + DataIndication count > 0)!
/// Because callee ONLY has caller's relay candidate, callee sends STUN Binding Requests to
/// `relay_addr`. Caller receives them via `DataIndication` (with `destination = relay_addr`)
/// and `str0m` MUST send its replies with `source = relay_addr` via `turn_relay.send_to()`!
/// With Bug R2, `drain_outputs` sends those replies out `self.socket` (NOT through TURN!),
/// so `turn_send_indications == 0` AND callee receives replies from the wrong source port,
/// OR if callee only accepts packets from `relay_addr` (realistic symmetric NAT!), ICE FAILS!
#[tokio::test]
async fn turn_relay_actually_transmits_via_turn_when_relay_only_false() {
    let turn_srv = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let turn_srv_addr = turn_srv.local_addr().unwrap();
    let relay_sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let relay_addr = relay_sock.local_addr().unwrap();

    let realm = "ward.test";
    let nonce = b"nonce-turn-1";
    let key = stun::long_term_key("alice", realm, "secret");
    let send_ind_count = Arc::new(AtomicUsize::new(0));
    let send_ind_count_srv = Arc::clone(&send_ind_count);

    let turn_task = tokio::spawn(async move {
        let mut client_addr: Option<SocketAddr> = None;
        let mut permitted_peers: Vec<std::net::IpAddr> = Vec::new();
        let mut buf_c = [0u8; 4096];
        let mut buf_r = [0u8; 4096];
        loop {
            tokio::select! {
                Ok((n, cli)) = turn_srv.recv_from(&mut buf_c) => {
                    let slice = &buf_c[..n];
                    if let Ok(msg) = StunMessage::decode(slice) {
                        match msg.msg_type {
                            ALLOCATE_REQUEST => {
                                if msg.first(stun::ATTR_USERNAME).is_none() {
                                    let mut err = StunMessage::new(ALLOCATE_ERROR, msg.txid);
                                    err.push_attr(ATTR_ERROR_CODE, vec![0, 0, 4, 1]);
                                    err.push_attr(ATTR_REALM, realm.as_bytes().to_vec());
                                    err.push_attr(ATTR_NONCE, nonce.to_vec());
                                    let _ = turn_srv.send_to(&err.encode(None, false), cli).await;
                                } else {
                                    client_addr = Some(cli);
                                    let mut ok = StunMessage::new(ALLOCATE_SUCCESS, msg.txid);
                                    ok.push_attr(ATTR_XOR_RELAYED_ADDRESS, stun::encode_xor_address(relay_addr, &msg.txid));
                                    ok.push_attr(ATTR_LIFETIME, 600u32.to_be_bytes().to_vec());
                                    let _ = turn_srv.send_to(&ok.encode(Some(&key), false), cli).await;
                                }
                            }
                            CREATE_PERMISSION_REQUEST => {
                                if let Some(peer) = msg.xor_peer_address() {
                                    permitted_peers.push(peer.ip());
                                }
                                let ok = StunMessage::new(CREATE_PERMISSION_SUCCESS, msg.txid);
                                let _ = turn_srv.send_to(&ok.encode(Some(&key), false), cli).await;
                            }
                            SEND_INDICATION => {
                                if let (Some(peer), Some(data)) = (msg.xor_peer_address(), msg.first(ATTR_DATA)) {
                                    if permitted_peers.contains(&peer.ip()) {
                                        send_ind_count_srv.fetch_add(1, Ordering::Relaxed);
                                        let _ = relay_sock.send_to(data, peer).await;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Ok((n, peer)) = relay_sock.recv_from(&mut buf_r) => {
                    // RFC 5766: TURN server drops incoming packets unless peer IP has a permission!
                    if let Some(cli) = client_addr
                        && permitted_peers.contains(&peer.ip())
                    {
                        let txid = stun::random_txid();
                        let mut ind = StunMessage::new(DATA_INDICATION, txid);
                        ind.push_attr(ATTR_XOR_PEER_ADDRESS, stun::encode_xor_address(peer, &txid));
                        ind.push_attr(ATTR_DATA, buf_r[..n].to_vec());
                        let _ = turn_srv.send_to(&ind.encode(None, false), cli).await;
                    }
                }
            }
        }
    });

    let turn_ice = IceServer {
        kind: "turn".into(),
        host: turn_srv_addr.ip().to_string(),
        port: turn_srv_addr.port(),
        transport: "udp".into(),
        username: Some("alice".into()),
        password: Some("secret".into()),
    };

    // Caller has relay_only = false (the default!) + TURN server.
    // Callee has relay_only = true + SAME TURN server? Even simpler:
    // Give callee ONLY caller's relay candidate (stripping caller's host candidate),
    // AND give caller a fake unreachable host candidate plus callee's real host candidate via relay:
    // Wait — RFC 5766 requires CreatePermission before DataIndication is forwarded!
    // If caller NEVER calls relay.send_to() (Bug R2), CreatePermission is NEVER sent,
    // so callee's packets to relay_addr are DROPPED by the RFC 5766 TURN server!
    // AND we also strip caller's host candidate AND use a firewall proxy? Wait:
    // If caller also sends directly to callee's host candidate, callee learns caller's host as prflx!
    // So to simulate symmetric NAT where direct UDP is blocked: give BOTH sides TURN relays
    // (caller: relay_only=false, callee: relay_only=true), and strip BOTH host candidates!
    // Then caller's ONLY remote candidate is callee's relay (which only accepts packets from
    // permitted IPs — wait: callee's TURN server permits caller's relay_addr, NOT caller's host!).
    let turn_srv2 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let turn_srv2_addr = turn_srv2.local_addr().unwrap();
    let relay_sock2 = UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let relay_addr2 = relay_sock2.local_addr().unwrap();

    // Strict RFC 5766 TURN server 2 that ONLY forwards if source matches permitted IP,
    // and we simulate NAT by dropping packets whose source port == caller_host_port (only allowing relay_addr)!
    let caller = MediaSession::start(MediaConfig {
        audio: true,
        video: false,
        receive_video: false,
        ice_servers: vec![turn_ice],
        relay_only: false,
        bind_addr: Some("127.0.0.1:0".parse().unwrap()),
        ..Default::default()
    })
    .await
    .unwrap();
    let caller_host_port = caller.local_addr().port();

    let turn_task2 = tokio::spawn(async move {
        let mut client_addr: Option<SocketAddr> = None;
        let mut permitted_peers: Vec<std::net::IpAddr> = Vec::new();
        let mut buf_c = [0u8; 4096];
        let mut buf_r = [0u8; 4096];
        loop {
            tokio::select! {
                Ok((n, cli)) = turn_srv2.recv_from(&mut buf_c) => {
                    let slice = &buf_c[..n];
                    if let Ok(msg) = StunMessage::decode(slice) {
                        match msg.msg_type {
                            ALLOCATE_REQUEST => {
                                if msg.first(stun::ATTR_USERNAME).is_none() {
                                    let mut err = StunMessage::new(ALLOCATE_ERROR, msg.txid);
                                    err.push_attr(ATTR_ERROR_CODE, vec![0, 0, 4, 1]);
                                    err.push_attr(ATTR_REALM, realm.as_bytes().to_vec());
                                    err.push_attr(ATTR_NONCE, nonce.to_vec());
                                    let _ = turn_srv2.send_to(&err.encode(None, false), cli).await;
                                } else {
                                    client_addr = Some(cli);
                                    let mut ok = StunMessage::new(ALLOCATE_SUCCESS, msg.txid);
                                    ok.push_attr(ATTR_XOR_RELAYED_ADDRESS, stun::encode_xor_address(relay_addr2, &msg.txid));
                                    ok.push_attr(ATTR_LIFETIME, 600u32.to_be_bytes().to_vec());
                                    let _ = turn_srv2.send_to(&ok.encode(Some(&key), false), cli).await;
                                }
                            }
                            CREATE_PERMISSION_REQUEST => {
                                if let Some(peer) = msg.xor_peer_address() {
                                    permitted_peers.push(peer.ip());
                                }
                                let ok = StunMessage::new(CREATE_PERMISSION_SUCCESS, msg.txid);
                                let _ = turn_srv2.send_to(&ok.encode(Some(&key), false), cli).await;
                            }
                            SEND_INDICATION => {
                                if let (Some(peer), Some(data)) = (msg.xor_peer_address(), msg.first(ATTR_DATA)) {
                                    if permitted_peers.contains(&peer.ip()) {
                                        let _ = relay_sock2.send_to(data, peer).await;
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                Ok((n, peer)) = relay_sock2.recv_from(&mut buf_r) => {
                    // Simulate NAT firewall: packets straight from caller's private host socket cannot reach peer!
                    if peer.port() == caller_host_port {
                        continue;
                    }
                    if let Some(cli) = client_addr
                        && permitted_peers.contains(&peer.ip())
                    {
                        let txid = stun::random_txid();
                        let mut ind = StunMessage::new(DATA_INDICATION, txid);
                        ind.push_attr(ATTR_XOR_PEER_ADDRESS, stun::encode_xor_address(peer, &txid));
                        ind.push_attr(ATTR_DATA, buf_r[..n].to_vec());
                        let _ = turn_srv2.send_to(&ind.encode(None, false), cli).await;
                    }
                }
            }
        }
    });

    let turn_ice2 = IceServer {
        kind: "turn".into(),
        host: turn_srv2_addr.ip().to_string(),
        port: turn_srv2_addr.port(),
        transport: "udp".into(),
        username: Some("alice".into()),
        password: Some("secret".into()),
    };

    let callee = MediaSession::start(MediaConfig {
        audio: true,
        video: false,
        receive_video: false,
        ice_servers: vec![turn_ice2],
        relay_only: true,
        bind_addr: Some("127.0.0.1:0".parse().unwrap()),
        ..Default::default()
    })
    .await
    .unwrap();

    let caller_ev = caller.subscribe();
    let callee_ev = callee.subscribe();

    let offer_sdp = caller.create_offer().await.unwrap();
    let offer_relay_only: String = offer_sdp
        .lines()
        .filter(|l| !(l.starts_with("a=candidate:") && l.contains("typ host")))
        .collect::<Vec<_>>()
        .join("\r\n")
        + "\r\n";
    assert!(offer_relay_only.contains("typ relay"));

    let answer_sdp = callee.accept_offer(&offer_relay_only).await.unwrap();
    assert!(answer_sdp.contains("typ relay"));
    caller.set_answer(&answer_sdp).await.unwrap();

    let wait_connected = |mut rx: tokio::sync::broadcast::Receiver<MediaEvent>| async move {
        loop {
            match rx.recv().await {
                Ok(MediaEvent::StateChanged(
                    MediaConnectionState::Connected | MediaConnectionState::Completed,
                )) => return,
                Ok(_) => continue,
                Err(e) => panic!("rx err: {e}"),
            }
        }
    };

    timeout(Duration::from_secs(5), async {
        tokio::join!(wait_connected(caller_ev), wait_connected(callee_ev));
    })
    .await
    .expect("TURN relay MUST connect when relay_only=false and direct UDP is blocked");

    assert!(
        send_ind_count.load(Ordering::Relaxed) > 0,
        "caller must actually transmit via TURN relay SendIndication when relay_only=false"
    );

    caller.close().await;
    callee.close().await;
    turn_task.abort();
    turn_task2.abort();
}

/// Verify `CallCoordinator` populates `local_ice` after `initiate_media` and `answer_media`
/// so trickled `transport-info` IQs include valid `ufrag` and `pwd`.
#[tokio::test]
async fn coordinator_populates_local_ice_for_trickle() {
    let mut caller = CallCoordinator::new(Vec::new(), false);
    let (info, _) = caller.start_outgoing(1, "bob@example.org", false).unwrap();
    let proceed = jingle::jmi(jingle::JmiKind::Proceed, &info.sid, None, None);
    let _ = caller
        .handle_jmi(
            1,
            "alice@example.org",
            "bob@example.org/android",
            "alice@example.org/rust",
            &proceed,
            false,
            false,
            true,
            false,
        )
        .await
        .unwrap();
    let _sig = caller
        .initiate_media(1, &info.sid, "alice@example.org/rust")
        .await
        .unwrap();

    let call = caller.get_call(1, &info.sid).unwrap();
    assert!(
        !call.local_ice.is_empty(),
        "CallSession.local_ice must be populated after initiate_media"
    );
    let mid = &call.local_names[0];
    let (ufrag, pwd) = call.local_ice.get(mid).expect("mid present in local_ice");
    assert!(!ufrag.is_empty() && !pwd.is_empty());
}
