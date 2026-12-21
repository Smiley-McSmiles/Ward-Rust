//! Pure-Rust Sans-IO WebRTC media engine built on `str0m` + `tokio::net::UdpSocket`.
//!
//! Runs with zero C multimedia dependencies and degrades gracefully when no local
//! audio/video hardware capture or playback device is attached.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use str0m::change::{SdpAnswer, SdpOffer, SdpPendingOffer};
use str0m::media::{Direction, MediaKind, MediaTime, Mid};
use str0m::net::{Protocol, Receive};
use str0m::{Candidate, Event, IceConnectionState, Input, Output, Rtc};
use tokio::net::UdpSocket;
use tokio::sync::{broadcast, mpsc, oneshot};

use crate::audio::AudioBridge;
use crate::stun;
use crate::turn::TurnRelayClient;
use crate::{CallError, IceServer, Result};

/// Pure-Rust `str0m` media stack is always available without external GStreamer plugins.
pub fn available() -> bool {
    true
}

/// Returns missing multimedia runtime dependencies (always empty for pure-Rust `str0m`).
pub fn missing_elements() -> Vec<&'static str> {
    Vec::new()
}

/// Extract preferred Opus/VP8 payload types from an SDP offer (`{"audio": 111, "video": 96}`).
pub fn payload_types(sdp_text: &str) -> HashMap<String, u8> {
    let mut out = HashMap::new();
    let mut current_media = String::new();
    for raw in sdp_text.replace("\r\n", "\n").split('\n') {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix("m=") {
            current_media = rest.split_whitespace().next().unwrap_or("").to_string();
        } else if let Some(rest) = line.strip_prefix("a=rtpmap:") {
            let Some((pt_str, enc)) = rest.split_once(' ') else {
                continue;
            };
            let Ok(pt) = pt_str.parse::<u8>() else {
                continue;
            };
            let codec = enc.split('/').next().unwrap_or("").to_ascii_lowercase();
            if current_media == "audio" && codec == "opus" && !out.contains_key("audio") {
                out.insert("audio".to_string(), pt);
            } else if current_media == "video" && codec == "vp8" && !out.contains_key("video") {
                out.insert("video".to_string(), pt);
            }
        }
    }
    out
}

/// Media track kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaTrackKind {
    Audio,
    Video,
}

/// WebRTC ICE/DTLS connection state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum MediaConnectionState {
    New = 0,
    Checking = 1,
    Connected = 2,
    Completed = 3,
    Disconnected = 4,
    Failed = 5,
    Closed = 6,
}

impl MediaConnectionState {
    fn from_u8(v: u8) -> Self {
        match v {
            1 => Self::Checking,
            2 => Self::Connected,
            3 => Self::Completed,
            4 => Self::Disconnected,
            5 => Self::Failed,
            6 => Self::Closed,
            _ => Self::New,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Checking => "checking",
            Self::Connected => "connected",
            Self::Completed => "completed",
            Self::Disconnected => "disconnected",
            Self::Failed => "failed",
            Self::Closed => "closed",
        }
    }
}

/// Decoded/depayloaded media frame emitted from `str0m` for audio playback or video rendering.
#[derive(Debug, Clone)]
pub struct MediaFrame {
    pub kind: MediaTrackKind,
    pub mid: String,
    pub pt: u8,
    pub timestamp_us: u64,
    pub clock_rate: u32,
    pub is_keyframe: bool,
    pub contiguous: bool,
    pub data: Vec<u8>,
}

/// Control/signaling events emitted by [`MediaSession`].
#[derive(Debug, Clone)]
pub enum MediaEvent {
    LocalCandidate {
        mline: usize,
        mid: String,
        candidate_sdp: String,
    },
    StateChanged(MediaConnectionState),
    MediaAdded {
        mid: String,
        kind: MediaTrackKind,
        direction: String,
    },
    Error(String),
    Closed,
}

/// Protocol-neutral frame transform hook for end-to-end media encryption (e.g. SFrame for MatrixRTC).
///
/// Implementations transform outbound encoded media payloads before RTP packetization
/// (`encrypt_frame`) and inbound depayloaded payloads after SRTP/RTP reception (`decrypt_frame`).
pub trait FrameTransform: Send + Sync + 'static {
    /// Transform an outbound encoded frame payload (e.g. SFrame encrypt).
    /// Returning `Ok(None)` drops the frame without sending; `Ok(Some(bytes))` sends `bytes`.
    fn encrypt_frame(
        &self,
        kind: MediaTrackKind,
        mid: &str,
        timestamp_us: u64,
        plaintext: &[u8],
    ) -> Result<Option<Vec<u8>>>;

    /// Transform an inbound depayloaded frame payload (e.g. SFrame decrypt).
    /// Returning `Ok(None)` drops the frame (e.g. missing key / unverified); `Ok(Some(bytes))` forwards `bytes`.
    fn decrypt_frame(
        &self,
        kind: MediaTrackKind,
        mid: &str,
        timestamp_us: u64,
        ciphertext: &[u8],
    ) -> Result<Option<Vec<u8>>>;
}

/// Options for [`MediaSession::renegotiate_sdp`].
#[derive(Debug, Clone, Default)]
pub struct RenegotiationOptions {
    /// Whether to perform an ICE restart (`sdp.ice_restart(true)`).
    pub ice_restart: bool,
    /// Optional new audio send/recv state (`Some(true)` = `SendRecv`, `Some(false)` = `RecvOnly`).
    pub audio: Option<bool>,
    /// Optional new video state (`Some(true)` = add/enable video, `Some(false)` = disable send).
    pub video: Option<bool>,
    /// Optional receive-video preference when toggling video (`true` => `SendRecv`/`RecvOnly`, `false` => `SendOnly`/`Inactive`).
    pub receive_video: Option<bool>,
}

/// Configuration for [`MediaSession`].
#[derive(Debug, Clone)]
pub struct MediaConfig {
    pub audio: bool,
    pub video: bool,
    pub receive_video: bool,
    pub ice_servers: Vec<IceServer>,
    pub relay_only: bool,
    pub mic_gain: f32,
    pub speaker_gain: f32,
    pub bind_addr: Option<SocketAddr>,
}

impl Default for MediaConfig {
    fn default() -> Self {
        Self {
            audio: true,
            video: false,
            receive_video: false,
            ice_servers: Vec::new(),
            relay_only: false,
            mic_gain: 1.0,
            speaker_gain: 1.0,
            bind_addr: None,
        }
    }
}

enum MediaCommand {
    CreateOffer {
        reply: oneshot::Sender<Result<String>>,
    },
    AcceptOffer {
        offer_sdp: String,
        reply: oneshot::Sender<Result<String>>,
    },
    SetAnswer {
        answer_sdp: String,
        reply: oneshot::Sender<Result<()>>,
    },
    RenegotiateSdp {
        options: RenegotiationOptions,
        reply: oneshot::Sender<Result<String>>,
    },
    AddRemoteCandidate {
        candidate_sdp: String,
        reply: oneshot::Sender<Result<()>>,
    },
    SendFrame {
        kind: MediaTrackKind,
        timestamp_us: u64,
        data: Vec<u8>,
        reply: Option<oneshot::Sender<Result<()>>>,
    },
    Close {
        reply: oneshot::Sender<()>,
    },
}

struct SharedState {
    state: AtomicU8,
    muted: Arc<AtomicBool>,
    camera_enabled: AtomicBool,
    screen_sharing: AtomicBool,
    audio_negotiated: AtomicBool,
    video_negotiated: AtomicBool,
    mic_gain_bits: Arc<AtomicU32>,
    speaker_gain_bits: Arc<AtomicU32>,
    received_audio: AtomicU64,
    received_video: AtomicU64,
    frame_transform: RwLock<Option<Arc<dyn FrameTransform>>>,
}

/// Pure-Rust WebRTC media session wrapping `str0m::Rtc` over an async `tokio::net::UdpSocket`.
pub struct MediaSession {
    config: MediaConfig,
    local_addr: SocketAddr,
    cmd_tx: mpsc::Sender<MediaCommand>,
    events_tx: broadcast::Sender<MediaEvent>,
    frame_rx: Mutex<Option<mpsc::Receiver<MediaFrame>>>,
    audio_bridge: Mutex<Option<AudioBridge>>,
    shared: Arc<SharedState>,
}

impl MediaSession {
    /// Bind a local UDP socket, discover host/STUN/TURN candidates, and spawn the Sans-IO `Rtc` loop.
    pub async fn start(config: MediaConfig) -> Result<Self> {
        let bind_addr = config
            .bind_addr
            .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 0));
        let socket = Arc::new(UdpSocket::bind(bind_addr).await?);
        let raw_local = socket.local_addr()?;
        let advertised_ip = resolve_advertised_local_ip(raw_local.ip(), &config.ice_servers).await;
        let host_addr = SocketAddr::new(advertised_ip, raw_local.port());

        let mut rtc = Rtc::new(Instant::now());
        let mut initial_candidates: Vec<String> = Vec::new();

        if !config.relay_only {
            match Candidate::host(host_addr, "udp") {
                Ok(cand) => {
                    let sdp = cand.to_sdp_string();
                    if rtc.add_local_candidate(cand).is_some() {
                        initial_candidates.push(sdp);
                    }
                }
                Err(e) => {
                    tracing::warn!("unable to add host candidate {host_addr}: {e}");
                }
            }

            // Best-effort STUN reflexive discovery on the media socket.
            for srv in config
                .ice_servers
                .iter()
                .filter(|s| s.kind == "stun" || s.kind == "turn")
            {
                if let Ok(srv_addr) = stun::resolve_server_addr(srv).await
                    && srv_addr.is_ipv4() == host_addr.is_ipv4()
                        && let Ok(srflx) = stun::discover_reflexive_on_socket(
                            &socket,
                            srv_addr,
                            Duration::from_millis(800),
                        )
                        .await
                            && srflx != host_addr
                                && let Ok(cand) = Candidate::server_reflexive(srflx, host_addr, "udp")
                                {
                                    let sdp = cand.to_sdp_string();
                                    if rtc.add_local_candidate(cand).is_some() {
                                        initial_candidates.push(sdp);
                                    }
                                    break;
                                }
            }
        }

        // Best-effort TURN relay allocation when TURN servers are provided.
        let mut turn_relay: Option<TurnRelayClient> = None;
        for srv in config
            .ice_servers
            .iter()
            .filter(|s| s.kind == "turn" && s.transport == "udp")
        {
            if let Ok(client) =
                TurnRelayClient::connect_with_timeout(srv, Duration::from_secs(2)).await
            {
                let relay_addr = client.relay_addr();
                if let Ok(cand) = Candidate::relayed(relay_addr, host_addr, "udp") {
                    let sdp = cand.to_sdp_string();
                    if rtc.add_local_candidate(cand).is_some() {
                        initial_candidates.push(sdp);
                    }
                }
                turn_relay = Some(client);
                break;
            }
        }

        let (cmd_tx, cmd_rx) = mpsc::channel(64);
        let (events_tx, _) = broadcast::channel(128);
        let (frame_tx, frame_rx) = mpsc::channel(256);

        let shared = Arc::new(SharedState {
            state: AtomicU8::new(MediaConnectionState::New as u8),
            muted: Arc::new(AtomicBool::new(false)),
            camera_enabled: AtomicBool::new(config.video),
            screen_sharing: AtomicBool::new(false),
            audio_negotiated: AtomicBool::new(config.audio),
            video_negotiated: AtomicBool::new(config.video),
            mic_gain_bits: Arc::new(AtomicU32::new(config.mic_gain.max(0.0).to_bits())),
            speaker_gain_bits: Arc::new(AtomicU32::new(config.speaker_gain.max(0.0).to_bits())),
            received_audio: AtomicU64::new(0),
            received_video: AtomicU64::new(0),
            frame_transform: RwLock::new(None),
        });

        let driver = MediaDriver {
            rtc,
            socket,
            host_addr,
            turn_relay,
            config: config.clone(),
            pending_offer: None,
            audio_mid: None,
            video_mid: None,
            mid_order: Vec::new(),
            initial_candidates,
            events_tx: events_tx.clone(),
            frame_tx,
            shared: Arc::clone(&shared),
        };

        tokio::spawn(driver.run(cmd_rx));

        Ok(Self {
            config,
            local_addr: host_addr,
            cmd_tx,
            events_tx,
            frame_rx: Mutex::new(Some(frame_rx)),
            audio_bridge: Mutex::new(None),
            shared,
        })
    }

    /// Subscribe to signaling/ICE/state events from this media session.
    pub fn subscribe(&self) -> broadcast::Receiver<MediaEvent> {
        self.events_tx.subscribe()
    }

    /// Take the receiver for decoded/depayloaded incoming media frames (audio & video).
    pub fn take_frame_rx(&self) -> Option<mpsc::Receiver<MediaFrame>> {
        self.frame_rx.lock().ok().and_then(|mut g| g.take())
    }

    /// Local bound socket address used for host candidate generation.
    pub fn local_addr(&self) -> SocketAddr {
        self.local_addr
    }

    /// Create an SDP offer for the configured audio/video tracks.
    pub async fn create_offer(&self) -> Result<String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(MediaCommand::CreateOffer { reply: tx })
            .await
            .map_err(|_| CallError::Media("media session closed".into()))?;
        rx.await
            .map_err(|_| CallError::Media("media driver dropped".into()))?
    }

    /// Accept a remote SDP offer and return our SDP answer.
    pub async fn accept_offer(&self, offer_sdp: &str) -> Result<String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(MediaCommand::AcceptOffer {
                offer_sdp: offer_sdp.to_string(),
                reply: tx,
            })
            .await
            .map_err(|_| CallError::Media("media session closed".into()))?;
        rx.await
            .map_err(|_| CallError::Media("media driver dropped".into()))?
    }

    /// Apply a remote SDP answer to our pending offer.
    pub async fn set_answer(&self, answer_sdp: &str) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(MediaCommand::SetAnswer {
                answer_sdp: answer_sdp.to_string(),
                reply: tx,
            })
            .await
            .map_err(|_| CallError::Media("media session closed".into()))?;
        rx.await
            .map_err(|_| CallError::Media("media driver dropped".into()))?
    }

    /// Feed a trickled remote ICE candidate (`candidate:...` or `a=candidate:...`).
    pub async fn add_remote_candidate(&self, candidate_sdp: &str) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(MediaCommand::AddRemoteCandidate {
                candidate_sdp: candidate_sdp.to_string(),
                reply: tx,
            })
            .await
            .map_err(|_| CallError::Media("media session closed".into()))?;
        rx.await
            .map_err(|_| CallError::Media("media driver dropped".into()))?
    }

    /// Protocol-neutral alias for [`Self::create_offer`], creating an initial SDP offer.
    pub async fn create_sdp_offer(&self) -> Result<String> {
        self.create_offer().await
    }

    /// Protocol-neutral alias for [`Self::accept_offer`], accepting a remote SDP offer and returning an SDP answer.
    pub async fn accept_sdp_offer_create_answer(&self, offer_sdp: &str) -> Result<String> {
        self.accept_offer(offer_sdp).await
    }

    /// Protocol-neutral alias for [`Self::set_answer`], applying a remote SDP answer to the pending offer.
    pub async fn apply_sdp_answer(&self, answer_sdp: &str) -> Result<()> {
        self.set_answer(answer_sdp).await
    }

    /// Protocol-neutral alias for [`Self::add_remote_candidate`], adding a trickled remote ICE candidate.
    pub async fn add_remote_ice_candidate(&self, candidate_sdp: &str) -> Result<()> {
        self.add_remote_candidate(candidate_sdp).await
    }

    /// Create a renegotiation SDP offer (e.g. ICE restart or mid-call audio/video track changes).
    pub async fn renegotiate_sdp(&self, options: RenegotiationOptions) -> Result<String> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(MediaCommand::RenegotiateSdp { options, reply: tx })
            .await
            .map_err(|_| CallError::Media("media session closed".into()))?;
        rx.await
            .map_err(|_| CallError::Media("media driver dropped".into()))?
    }

    /// Install or replace the per-frame E2EE transform hook (e.g. SFrame for MatrixRTC).
    /// Passing `None` clears the transform and reverts to plaintext RTP/SRTP payloads.
    pub fn set_frame_transform(&self, transform: Option<Arc<dyn FrameTransform>>) {
        if let Ok(mut guard) = self.shared.frame_transform.write() {
            *guard = transform;
        }
    }

    /// Send an encoded audio frame (no-op if muted or audio track is absent).
    pub async fn send_audio_frame(&self, timestamp_us: u64, data: Vec<u8>) -> Result<()> {
        if self.is_muted() || !self.shared.audio_negotiated.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.send_frame(MediaTrackKind::Audio, timestamp_us, data).await
    }

    /// Send an encoded video frame (no-op if camera is disabled or video track is absent).
    pub async fn send_video_frame(&self, timestamp_us: u64, data: Vec<u8>) -> Result<()> {
        if !self.is_camera_enabled() || !self.shared.video_negotiated.load(Ordering::Relaxed) {
            return Ok(());
        }
        self.send_frame(MediaTrackKind::Video, timestamp_us, data).await
    }

    async fn send_frame(
        &self,
        kind: MediaTrackKind,
        timestamp_us: u64,
        data: Vec<u8>,
    ) -> Result<()> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(MediaCommand::SendFrame {
                kind,
                timestamp_us,
                data,
                reply: Some(tx),
            })
            .await
            .map_err(|_| CallError::Media("media session closed".into()))?;
        rx.await
            .map_err(|_| CallError::Media("media driver dropped".into()))?
    }

    /// Start live microphone capture + Opus encoding + speaker playback for this call.
    /// Idempotent and degrades gracefully if no sound server or `libopus.so.0` is available.
    pub fn start_audio_io(&self, mic_device: &str, speaker_device: &str) {
        if !self.config.audio {
            return;
        }
        let Ok(mut guard) = self.audio_bridge.lock() else {
            return;
        };
        if guard.is_some() {
            return;
        }
        let Some(frame_rx) = self.take_frame_rx() else {
            return;
        };
        let cmd_tx = self.cmd_tx.clone();
        let bridge = AudioBridge::start(
            mic_device.to_string(),
            speaker_device.to_string(),
            Arc::clone(&self.shared.muted),
            Arc::clone(&self.shared.mic_gain_bits),
            Arc::clone(&self.shared.speaker_gain_bits),
            frame_rx,
            move |timestamp_us, data| match cmd_tx.try_send(MediaCommand::SendFrame {
                kind: MediaTrackKind::Audio,
                timestamp_us,
                data,
                reply: None,
            }) {
                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => true,
                Err(mpsc::error::TrySendError::Closed(_)) => false,
            },
        );
        *guard = bridge;
    }

    /// Stop live audio capture/playback if running.
    pub fn stop_audio_io(&self) {
        if let Ok(mut guard) = self.audio_bridge.lock()
            && let Some(mut bridge) = guard.take()
        {
            bridge.stop();
        }
    }

    pub fn set_muted(&self, muted: bool) {
        self.shared.muted.store(muted, Ordering::Relaxed);
    }

    pub fn is_muted(&self) -> bool {
        self.shared.muted.load(Ordering::Relaxed)
    }

    pub fn set_camera(&self, enabled: bool) {
        self.shared.camera_enabled.store(enabled, Ordering::Relaxed);
    }

    pub fn is_camera_enabled(&self) -> bool {
        self.shared.camera_enabled.load(Ordering::Relaxed)
    }

    pub fn set_screen(&self, enabled: bool) -> Result<()> {
        if !self.shared.video_negotiated.load(Ordering::Relaxed) {
            return Err(CallError::Media("Screen sharing requires a video call".into()));
        }
        self.shared.screen_sharing.store(enabled, Ordering::Relaxed);
        Ok(())
    }

    pub fn is_screen_sharing(&self) -> bool {
        self.shared.screen_sharing.load(Ordering::Relaxed)
    }

    pub fn set_mic_gain(&self, gain: f32) {
        self.shared
            .mic_gain_bits
            .store(gain.max(0.0).to_bits(), Ordering::Relaxed);
    }

    pub fn mic_gain(&self) -> f32 {
        f32::from_bits(self.shared.mic_gain_bits.load(Ordering::Relaxed))
    }

    pub fn set_speaker_gain(&self, gain: f32) {
        self.shared
            .speaker_gain_bits
            .store(gain.max(0.0).to_bits(), Ordering::Relaxed);
    }

    pub fn speaker_gain(&self) -> f32 {
        f32::from_bits(self.shared.speaker_gain_bits.load(Ordering::Relaxed))
    }

    pub fn state(&self) -> MediaConnectionState {
        MediaConnectionState::from_u8(self.shared.state.load(Ordering::Relaxed))
    }

    pub fn received_audio_count(&self) -> u64 {
        self.shared.received_audio.load(Ordering::Relaxed)
    }

    pub fn received_video_count(&self) -> u64 {
        self.shared.received_video.load(Ordering::Relaxed)
    }

    /// Gracefully close the media session and terminate the `Rtc` driver loop.
    pub async fn close(&self) {
        if let Ok(mut guard) = self.audio_bridge.lock() {
            // Drop signals stop without blocking the async runtime.
            let _ = guard.take();
        }
        let (tx, rx) = oneshot::channel();
        if self
            .cmd_tx
            .send(MediaCommand::Close { reply: tx })
            .await
            .is_ok()
        {
            let _ = rx.await;
        }
    }
}

struct MediaDriver {
    rtc: Rtc,
    socket: Arc<UdpSocket>,
    host_addr: SocketAddr,
    turn_relay: Option<TurnRelayClient>,
    config: MediaConfig,
    pending_offer: Option<SdpPendingOffer>,
    audio_mid: Option<Mid>,
    video_mid: Option<Mid>,
    mid_order: Vec<Mid>,
    initial_candidates: Vec<String>,
    events_tx: broadcast::Sender<MediaEvent>,
    frame_tx: mpsc::Sender<MediaFrame>,
    shared: Arc<SharedState>,
}

impl MediaDriver {
    async fn run(mut self, mut cmd_rx: mpsc::Receiver<MediaCommand>) {
        let mut udp_buf = vec![0u8; 4096];
        let mut turn_buf = vec![0u8; 4096];

        loop {
            let next_timeout = match self.drain_outputs().await {
                Ok(t) => t,
                Err(e) => {
                    tracing::warn!("str0m poll_output error: {e}");
                    let _ = self.events_tx.send(MediaEvent::Error(e.to_string()));
                    break;
                }
            };

            if !self.rtc.is_alive() {
                break;
            }

            let sleep_until = tokio::time::Instant::from_std(next_timeout);

            tokio::select! {
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        break;
                    };
                    if self.handle_command(cmd) {
                        break;
                    }
                }
                recv = self.socket.recv_from(&mut udp_buf) => {
                    match recv {
                        Ok((n, source)) => {
                            if let Ok(parsed) = Receive::new(Protocol::Udp, source, self.host_addr, &udp_buf[..n]) {
                                let input = Input::Receive(Instant::now(), parsed);
                                if self.rtc.accepts(&input)
                                    && let Err(e) = self.rtc.handle_input(input) {
                                        tracing::debug!("str0m handle_input error: {e}");
                                    }
                            }
                        }
                        Err(e) => {
                            tracing::warn!("media UDP recv_from error: {e}");
                        }
                    }
                }
                turn_recv = async {
                    match self.turn_relay.as_ref() {
                        Some(client) => client.recv_from(&mut turn_buf).await,
                        None => std::future::pending().await,
                    }
                } => {
                    if let Ok((n, peer)) = turn_recv
                        && let Some(relay_addr) = self.turn_relay.as_ref().map(TurnRelayClient::relay_addr)
                            && let Ok(parsed) = Receive::new(Protocol::Udp, peer, relay_addr, &turn_buf[..n]) {
                                let input = Input::Receive(Instant::now(), parsed);
                                if self.rtc.accepts(&input) {
                                    let _ = self.rtc.handle_input(input);
                                }
                            }
                }
                _ = tokio::time::sleep_until(sleep_until) => {
                    if let Err(e) = self.rtc.handle_input(Input::Timeout(Instant::now())) {
                        tracing::debug!("str0m timeout input error: {e}");
                    }
                    if let Some(relay) = self.turn_relay.as_mut()
                        && let Err(e) = relay.maybe_refresh().await
                    {
                        tracing::debug!("TURN refresh error: {e}");
                    }
                }
            }
        }

        self.set_state(MediaConnectionState::Closed);
        if let Some(mut relay) = self.turn_relay.take() {
            let _ = relay.deallocate().await;
        }
        let _ = self.events_tx.send(MediaEvent::Closed);
    }

    fn handle_command(&mut self, cmd: MediaCommand) -> bool {
        match cmd {
            MediaCommand::CreateOffer { reply } => {
                let res = self.do_create_offer();
                let _ = reply.send(res);
            }
            MediaCommand::AcceptOffer { offer_sdp, reply } => {
                let res = self.do_accept_offer(&offer_sdp);
                let _ = reply.send(res);
            }
            MediaCommand::SetAnswer { answer_sdp, reply } => {
                let res = self.do_set_answer(&answer_sdp);
                let _ = reply.send(res);
            }
            MediaCommand::RenegotiateSdp { options, reply } => {
                let res = self.do_renegotiate_sdp(options);
                let _ = reply.send(res);
            }
            MediaCommand::AddRemoteCandidate {
                candidate_sdp,
                reply,
            } => {
                let normalized = normalize_candidate_sdp(&candidate_sdp);
                let res = match Candidate::from_sdp_string(&normalized) {
                    Ok(cand) => {
                        self.rtc.add_remote_candidate(cand);
                        Ok(())
                    }
                    Err(e) => Err(CallError::Ice(format!("invalid remote candidate: {e}"))),
                };
                let _ = reply.send(res);
            }
            MediaCommand::SendFrame {
                kind,
                timestamp_us,
                data,
                reply,
            } => {
                let res = self.do_send_frame(kind, timestamp_us, data);
                if let Some(tx) = reply {
                    let _ = tx.send(res);
                }
            }
            MediaCommand::Close { reply } => {
                self.rtc.disconnect();
                let _ = reply.send(());
                return true;
            }
        }
        false
    }

    fn do_create_offer(&mut self) -> Result<String> {
        let mut sdp = self.rtc.sdp_api();
        if self.config.audio && self.audio_mid.is_none() {
            let mid = sdp.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
            self.audio_mid = Some(mid);
            self.mid_order.push(mid);
        }
        if self.config.video && self.video_mid.is_none() {
            let dir = if self.config.receive_video {
                Direction::SendRecv
            } else {
                Direction::SendOnly
            };
            let mid = sdp.add_media(MediaKind::Video, dir, None, None, None);
            self.video_mid = Some(mid);
            self.mid_order.push(mid);
        }
        let (offer, pending) = sdp
            .apply()
            .ok_or_else(|| CallError::Media("no media lines configured for offer".into()))?;
        self.pending_offer = Some(pending);
        self.emit_initial_candidates();
        Ok(offer.to_sdp_string())
    }

    fn do_accept_offer(&mut self, offer_sdp: &str) -> Result<String> {
        let offer = SdpOffer::from_sdp_string(offer_sdp)
            .map_err(|e| CallError::Media(format!("invalid remote SDP offer: {e}")))?;
        let answer = self
            .rtc
            .sdp_api()
            .accept_offer(offer)
            .map_err(|e| CallError::Media(format!("accept_offer failed: {e}")))?;
        let answer_sdp = answer.to_sdp_string();
        // Learn mid order from the accepted answer immediately so initial LocalCandidate
        // events carry the real remote mid instead of falling back to "0".
        if self.mid_order.is_empty() {
            for line in answer_sdp.lines() {
                if let Some(mid_str) = line.trim().strip_prefix("a=mid:") {
                    let mid = Mid::from(mid_str.trim());
                    if !self.mid_order.contains(&mid) {
                        self.mid_order.push(mid);
                    }
                }
            }
        }
        self.emit_initial_candidates();
        Ok(answer_sdp)
    }

    fn do_set_answer(&mut self, answer_sdp: &str) -> Result<()> {
        let pending = self
            .pending_offer
            .take()
            .ok_or_else(|| CallError::Media("no pending offer to match answer".into()))?;
        let answer = SdpAnswer::from_sdp_string(answer_sdp)
            .map_err(|e| CallError::Media(format!("invalid remote SDP answer: {e}")))?;
        self.rtc
            .sdp_api()
            .accept_answer(pending, answer)
            .map_err(|e| CallError::Media(format!("accept_answer failed: {e}")))?;
        Ok(())
    }

    fn do_renegotiate_sdp(&mut self, options: RenegotiationOptions) -> Result<String> {
        let mut sdp = self.rtc.sdp_api();
        if options.ice_restart {
            sdp.ice_restart(true);
        }
        if let Some(audio_enabled) = options.audio {
            if audio_enabled {
                if let Some(mid) = self.audio_mid {
                    sdp.set_direction(mid, Direction::SendRecv);
                } else {
                    let mid =
                        sdp.add_media(MediaKind::Audio, Direction::SendRecv, None, None, None);
                    self.audio_mid = Some(mid);
                    self.mid_order.push(mid);
                }
                self.shared.audio_negotiated.store(true, Ordering::Relaxed);
            } else if let Some(mid) = self.audio_mid {
                sdp.set_direction(mid, Direction::RecvOnly);
            }
        }
        if let Some(video_enabled) = options.video {
            let recv_video = options.receive_video.unwrap_or(self.config.receive_video);
            if video_enabled {
                let dir = if recv_video {
                    Direction::SendRecv
                } else {
                    Direction::SendOnly
                };
                if let Some(mid) = self.video_mid {
                    sdp.set_direction(mid, dir);
                } else {
                    let mid = sdp.add_media(MediaKind::Video, dir, None, None, None);
                    self.video_mid = Some(mid);
                    self.mid_order.push(mid);
                }
                self.shared.video_negotiated.store(true, Ordering::Relaxed);
            } else if let Some(mid) = self.video_mid {
                let dir = if recv_video {
                    Direction::RecvOnly
                } else {
                    Direction::Inactive
                };
                sdp.set_direction(mid, dir);
            }
        }
        if !sdp.has_changes() {
            return Err(CallError::Media(
                "no SDP changes requested for renegotiation".into(),
            ));
        }
        let (offer, pending) = sdp
            .apply()
            .ok_or_else(|| CallError::Media("renegotiation produced no SDP offer".into()))?;
        self.pending_offer = Some(pending);
        self.emit_initial_candidates();
        Ok(offer.to_sdp_string())
    }

    fn do_send_frame(
        &mut self,
        kind: MediaTrackKind,
        timestamp_us: u64,
        data: Vec<u8>,
    ) -> Result<()> {
        let mid = match kind {
            MediaTrackKind::Audio => self.audio_mid,
            MediaTrackKind::Video => self.video_mid,
        }
        .ok_or_else(|| CallError::Media("media track not negotiated yet".into()))?;

        let payload = {
            let transform = self
                .shared
                .frame_transform
                .read()
                .ok()
                .and_then(|g| g.clone());
            if let Some(t) = transform {
                match t.encrypt_frame(kind, &mid.to_string(), timestamp_us, &data)? {
                    Some(encrypted) => encrypted,
                    None => return Ok(()),
                }
            } else {
                data
            }
        };

        let Some(writer) = self.rtc.writer(mid) else {
            return Err(CallError::Media("track writer unavailable".into()));
        };
        let pt = writer
            .payload_params()
            .next()
            .map(|p| p.pt())
            .ok_or_else(|| CallError::Media("no negotiated payload type".into()))?;
        writer
            .write(
                pt,
                Instant::now(),
                MediaTime::from_micros(timestamp_us),
                payload,
            )
            .map_err(|e| CallError::Media(format!("frame write error: {e}")))?;
        Ok(())
    }

    fn emit_initial_candidates(&mut self) {
        if self.initial_candidates.is_empty() {
            return;
        }
        let cands = std::mem::take(&mut self.initial_candidates);
        let mid_name = self
            .mid_order
            .first()
            .map(|m| m.to_string())
            .unwrap_or_else(|| "0".to_string());
        for cand_sdp in cands {
            let _ = self.events_tx.send(MediaEvent::LocalCandidate {
                mline: 0,
                mid: mid_name.clone(),
                candidate_sdp: cand_sdp,
            });
        }
    }

    async fn drain_outputs(&mut self) -> Result<Instant> {
        loop {
            let out = self
                .rtc
                .poll_output()
                .map_err(|e| CallError::Media(format!("{e}")))?;
            match out {
                Output::Timeout(t) => return Ok(t),
                Output::Transmit(t) => {
                    if let Some(relay) = self.turn_relay.as_mut()
                        && (self.config.relay_only || t.source == relay.relay_addr())
                    {
                        if let Err(e) = relay.send_to(t.destination, &t.contents).await {
                            tracing::debug!("TURN relay send error: {e}");
                        }
                        continue;
                    }
                    if let Err(e) = self.socket.send_to(&t.contents, t.destination).await {
                        tracing::debug!("UDP send_to {} error: {e}", t.destination);
                    }
                }
                Output::Event(ev) => self.handle_rtc_event(ev),
            }
        }
    }

    fn handle_rtc_event(&mut self, ev: Event) {
        match ev {
            Event::Connected => {
                self.set_state(MediaConnectionState::Connected);
            }
            Event::IceConnectionStateChange(ice_state) => {
                let mapped = match ice_state {
                    IceConnectionState::New => MediaConnectionState::New,
                    IceConnectionState::Checking => MediaConnectionState::Checking,
                    IceConnectionState::Connected => MediaConnectionState::Connected,
                    IceConnectionState::Completed => MediaConnectionState::Completed,
                    IceConnectionState::Disconnected => MediaConnectionState::Disconnected,
                };
                self.set_state(mapped);
            }
            Event::MediaAdded(added) => {
                if !self.mid_order.contains(&added.mid) {
                    self.mid_order.push(added.mid);
                }
                let kind = match added.kind {
                    MediaKind::Audio => {
                        if self.audio_mid.is_none() {
                            self.audio_mid = Some(added.mid);
                        }
                        self.shared.audio_negotiated.store(true, Ordering::Relaxed);
                        MediaTrackKind::Audio
                    }
                    MediaKind::Video => {
                        if self.video_mid.is_none() {
                            self.video_mid = Some(added.mid);
                        }
                        self.shared.video_negotiated.store(true, Ordering::Relaxed);
                        MediaTrackKind::Video
                    }
                };
                let _ = self.events_tx.send(MediaEvent::MediaAdded {
                    mid: added.mid.to_string(),
                    kind,
                    direction: added.direction.to_string(),
                });
            }
            Event::MediaData(md) => {
                let is_video = Some(md.mid) == self.video_mid || md.params.spec().codec.is_video();
                let kind = if is_video {
                    MediaTrackKind::Video
                } else {
                    MediaTrackKind::Audio
                };
                let mid_str = md.mid.to_string();
                let timestamp_us = md.time.numer();
                let transform = self
                    .shared
                    .frame_transform
                    .read()
                    .ok()
                    .and_then(|g| g.clone());
                let data = if let Some(t) = transform {
                    match t.decrypt_frame(kind, &mid_str, timestamp_us, &md.data) {
                        Ok(Some(plaintext)) => plaintext,
                        Ok(None) => return,
                        Err(e) => {
                            tracing::debug!("frame transform decrypt failed (dropping frame): {e}");
                            return;
                        }
                    }
                } else {
                    md.data.to_vec()
                };
                if is_video {
                    self.shared.received_video.fetch_add(1, Ordering::Relaxed);
                } else {
                    self.shared.received_audio.fetch_add(1, Ordering::Relaxed);
                }
                let frame = MediaFrame {
                    kind,
                    mid: mid_str,
                    pt: *md.pt,
                    timestamp_us,
                    clock_rate: md.time.denom(),
                    is_keyframe: md.is_keyframe(),
                    contiguous: md.contiguous,
                    data,
                };
                // Non-blocking send: if no audio/video playback consumer is open, drop gracefully.
                let _ = self.frame_tx.try_send(frame);
            }
            Event::Closed => {
                self.rtc.disconnect();
            }
            _ => {}
        }
    }

    fn set_state(&self, state: MediaConnectionState) {
        let prev = self.shared.state.swap(state as u8, Ordering::Relaxed);
        if prev != state as u8 {
            let _ = self.events_tx.send(MediaEvent::StateChanged(state));
        }
    }
}

/// Normalize an incoming SDP candidate line so `str0m` accepts candidates from older peers
/// that omitted `raddr`/`rport` on `srflx`, `relay`, or `prflx` candidates.
fn normalize_candidate_sdp(raw: &str) -> String {
    let trimmed = raw.trim().strip_prefix("a=").unwrap_or(raw.trim());
    let parts: Vec<&str> = trimmed.split_whitespace().collect();
    if parts.len() >= 8 && parts[6] == "typ" {
        let kind = parts[7];
        let needs_raddr = matches!(kind, "srflx" | "relay" | "prflx");
        let has_raddr = parts[8..].contains(&"raddr");
        if needs_raddr && !has_raddr {
            let fallback_ip = if parts[4].contains(':') { "::" } else { "0.0.0.0" };
            let mut out = parts[..8].join(" ");
            out.push_str(&format!(" raddr {fallback_ip} rport 0"));
            if parts.len() > 8 {
                out.push(' ');
                out.push_str(&parts[8..].join(" "));
            }
            return out;
        }
    }
    trimmed.to_string()
}

async fn resolve_advertised_local_ip(bound: IpAddr, ice_servers: &[IceServer]) -> IpAddr {
    if !bound.is_unspecified() {
        return bound;
    }
    // Determine default outbound interface IP without sending packets.
    let probe_target = ice_servers
        .first()
        .and_then(|s| format!("{}:{}", s.host, s.port).parse::<SocketAddr>().ok())
        .unwrap_or_else(|| SocketAddr::new(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1)), 80));
    if let Ok(probe) = UdpSocket::bind("0.0.0.0:0").await
        && probe.connect(probe_target).await.is_ok()
            && let Ok(local) = probe.local_addr()
                && !local.ip().is_unspecified() {
                    return local.ip();
                }
    IpAddr::V4(Ipv4Addr::LOCALHOST)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::timeout;

    #[test]
    fn extract_payload_types_from_sdp() {
        let sdp = "m=audio 9 UDP/TLS/RTP/SAVPF 111 0\r\na=rtpmap:111 opus/48000/2\r\nm=video 9 UDP/TLS/RTP/SAVPF 96\r\na=rtpmap:96 VP8/90000\r\n";
        let pts = payload_types(sdp);
        assert_eq!(pts.get("audio"), Some(&111));
        assert_eq!(pts.get("video"), Some(&96));
    }

    #[tokio::test]
    async fn media_session_peer_to_peer_loopback_handshake() {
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

        let caller_events = caller.subscribe();
        let callee_events = callee.subscribe();

        let offer_sdp = caller.create_offer().await.unwrap();
        let answer_sdp = callee.accept_offer(&offer_sdp).await.unwrap();
        caller.set_answer(&answer_sdp).await.unwrap();

        // Exchange host candidates explicitly
        let caller_cand = Candidate::host(caller.local_addr(), "udp")
            .unwrap()
            .to_sdp_string();
        let callee_cand = Candidate::host(callee.local_addr(), "udp")
            .unwrap()
            .to_sdp_string();
        callee.add_remote_candidate(&caller_cand).await.unwrap();
        caller.add_remote_candidate(&callee_cand).await.unwrap();

        let wait_connected = |mut rx: broadcast::Receiver<MediaEvent>| async move {
            loop {
                match rx.recv().await {
                    Ok(MediaEvent::StateChanged(
                        MediaConnectionState::Connected | MediaConnectionState::Completed,
                    )) => return,
                    Ok(_) => continue,
                    Err(e) => panic!("event channel error: {e}"),
                }
            }
        };

        timeout(Duration::from_secs(5), async {
            tokio::join!(wait_connected(caller_events), wait_connected(callee_events));
        })
        .await
        .expect("loopback WebRTC ICE+DTLS handshake should connect");

        caller.set_muted(true);
        assert!(caller.is_muted());
        caller.send_audio_frame(0, vec![0xF8, 0xFF, 0xFE]).await.unwrap();

        // Unmute and send an Opus-sized frame; verify callee receives it on the frame channel.
        let mut callee_frames = callee.take_frame_rx().unwrap();
        caller.set_muted(false);
        caller
            .send_audio_frame(20_000, vec![0xF8, 0xFF, 0xFE, 0x01, 0x02])
            .await
            .unwrap();

        let frame = timeout(Duration::from_secs(3), callee_frames.recv())
            .await
            .expect("callee should receive audio frame")
            .expect("frame channel open");
        assert_eq!(frame.kind, MediaTrackKind::Audio);
        assert_eq!(frame.data, vec![0xF8, 0xFF, 0xFE, 0x01, 0x02]);
        assert!(callee.received_audio_count() >= 1);

        caller.close().await;
        callee.close().await;
    }

    struct XorTransform {
        key: u8,
        fail_encrypt: bool,
        fail_decrypt: bool,
    }

    impl FrameTransform for XorTransform {
        fn encrypt_frame(
            &self,
            _kind: MediaTrackKind,
            _mid: &str,
            _timestamp_us: u64,
            plaintext: &[u8],
        ) -> Result<Option<Vec<u8>>> {
            if self.fail_encrypt {
                return Err(CallError::Media("encrypt failed".into()));
            }
            Ok(Some(plaintext.iter().map(|b| b ^ self.key).collect()))
        }

        fn decrypt_frame(
            &self,
            _kind: MediaTrackKind,
            _mid: &str,
            _timestamp_us: u64,
            ciphertext: &[u8],
        ) -> Result<Option<Vec<u8>>> {
            if self.fail_decrypt {
                return Err(CallError::Media("decrypt failed".into()));
            }
            Ok(Some(ciphertext.iter().map(|b| b ^ self.key).collect()))
        }
    }

    #[tokio::test]
    async fn protocol_neutral_sdp_ice_renegotiation_and_frame_transform() {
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
            receive_video: true,
            bind_addr: Some("127.0.0.1:0".parse().unwrap()),
            ..Default::default()
        })
        .await
        .unwrap();

        let caller_events = caller.subscribe();
        let callee_events = callee.subscribe();

        let offer_sdp = caller.create_sdp_offer().await.unwrap();
        let answer_sdp = callee.accept_sdp_offer_create_answer(&offer_sdp).await.unwrap();
        caller.apply_sdp_answer(&answer_sdp).await.unwrap();

        let caller_cand = Candidate::host(caller.local_addr(), "udp")
            .unwrap()
            .to_sdp_string();
        let callee_cand = Candidate::host(callee.local_addr(), "udp")
            .unwrap()
            .to_sdp_string();
        callee.add_remote_ice_candidate(&caller_cand).await.unwrap();
        caller.add_remote_ice_candidate(&callee_cand).await.unwrap();

        let wait_connected = |mut rx: broadcast::Receiver<MediaEvent>| async move {
            loop {
                match rx.recv().await {
                    Ok(MediaEvent::StateChanged(
                        MediaConnectionState::Connected | MediaConnectionState::Completed,
                    )) => return,
                    Ok(_) => continue,
                    Err(e) => panic!("event channel error: {e}"),
                }
            }
        };

        timeout(Duration::from_secs(5), async {
            tokio::join!(wait_connected(caller_events), wait_connected(callee_events));
        })
        .await
        .expect("protocol-neutral WebRTC handshake should connect");

        // Install matching SFrame-style frame transforms on both sides.
        caller.set_frame_transform(Some(Arc::new(XorTransform {
            key: 0x5A,
            fail_encrypt: false,
            fail_decrypt: false,
        })));
        callee.set_frame_transform(Some(Arc::new(XorTransform {
            key: 0x5A,
            fail_encrypt: false,
            fail_decrypt: false,
        })));

        let mut callee_frames = callee.take_frame_rx().unwrap();
        let payload = vec![0xF8, 0xFF, 0xFE, 0x10, 0x20];
        caller
            .send_audio_frame(40_000, payload.clone())
            .await
            .unwrap();

        let frame = timeout(Duration::from_secs(3), callee_frames.recv())
            .await
            .expect("callee should receive decrypted audio frame")
            .expect("frame channel open");
        assert_eq!(frame.data, payload);

        // Fail-closed: if callee decrypt fails, frame is dropped.
        callee.set_frame_transform(Some(Arc::new(XorTransform {
            key: 0x5A,
            fail_encrypt: false,
            fail_decrypt: true,
        })));
        let prev_count = callee.received_audio_count();
        caller
            .send_audio_frame(60_000, vec![0xF8, 0x01, 0x02])
            .await
            .unwrap();
        let dropped = timeout(Duration::from_millis(250), callee_frames.recv()).await;
        assert!(dropped.is_err(), "failed decrypt must drop frame");
        assert_eq!(callee.received_audio_count(), prev_count);

        // Fail-closed: if caller encrypt fails, send_audio_frame returns Err.
        caller.set_frame_transform(Some(Arc::new(XorTransform {
            key: 0x5A,
            fail_encrypt: true,
            fail_decrypt: false,
        })));
        assert!(caller.send_audio_frame(80_000, vec![0xF8, 0x03]).await.is_err());

        // Renegotiate SDP: ICE restart + mid-call video upgrade.
        let reneg_offer = caller
            .renegotiate_sdp(RenegotiationOptions {
                ice_restart: true,
                audio: None,
                video: Some(true),
                receive_video: Some(false),
            })
            .await
            .unwrap();
        assert!(reneg_offer.contains("m=video"));
        let reneg_answer = callee
            .accept_sdp_offer_create_answer(&reneg_offer)
            .await
            .unwrap();
        caller.apply_sdp_answer(&reneg_answer).await.unwrap();

        caller.close().await;
        callee.close().await;
    }
}
