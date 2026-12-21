//! Matrix Voice & Video Calls:
//! - `voip_v1`: 1:1 `m.call.*` WebRTC signaling state machine + glare resolution
//! - `matrix_rtc`: MSC3401/4143/4195 MatrixRTC membership, OpenID->LiveKit JWT, SFrame E2EE
//! - `livekit_sfu`: Pure-Rust LiveKit SFU WebSocket/Protobuf client

pub mod livekit_sfu;
pub mod matrix_rtc;
pub mod voip_v1;

pub use livekit_sfu::{
    AddTrackRequest, JoinResponse, LiveKitSfuClient, MuteTrackRequest, ParticipantInfo,
    SessionDescription, SignalRequest, SignalResponse, TrickleRequest,
};
pub use matrix_rtc::{
    DelayedEventResponse, LiveKitJwtResponse, OpenIdTokenResponse, RtcMemberState, SframeCipher,
    build_encryption_keys_event, discover_rtc_foci, exchange_livekit_jwt, leave_call_member,
    publish_call_member, put_delayed_event, request_openid_token, update_delayed_event,
};
pub use voip_v1::{
    GlareResolution, IceCandidatePayload, VoipAction, VoipCallState, VoipSignal, VoipV1Call,
};
