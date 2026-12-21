//! Lean pure-Rust LiveKit SFU WebSocket signaling client (`tokio-tungstenite` + `prost`)
//! driving dual pub/sub `str0m` / `org.webrtc` PeerConnections.

use crate::{MatrixError, Result};
use futures_util::{SinkExt, StreamExt};
use prost::Message;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

#[derive(Clone, PartialEq, Message)]
pub struct SessionDescription {
    #[prost(string, tag = "1")]
    pub r#type: String,
    #[prost(string, tag = "2")]
    pub sdp: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct TrickleRequest {
    #[prost(string, tag = "1")]
    pub candidate_init: String,
    #[prost(int32, tag = "2")]
    pub target: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct AddTrackRequest {
    #[prost(string, tag = "1")]
    pub cid: String,
    #[prost(string, tag = "2")]
    pub name: String,
    #[prost(int32, tag = "3")]
    pub r#type: i32,
    #[prost(uint32, tag = "4")]
    pub width: u32,
    #[prost(uint32, tag = "5")]
    pub height: u32,
    #[prost(bool, tag = "6")]
    pub muted: bool,
    #[prost(int32, tag = "8")]
    pub source: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct MuteTrackRequest {
    #[prost(string, tag = "1")]
    pub sid: String,
    #[prost(bool, tag = "2")]
    pub muted: bool,
}

#[derive(Clone, PartialEq, Message)]
pub struct LeaveRequest {
    #[prost(bool, tag = "1")]
    pub can_reconnect: bool,
    #[prost(int32, tag = "2")]
    pub reason: i32,
}

#[derive(Clone, PartialEq, Message)]
pub struct SignalRequest {
    #[prost(oneof = "signal_request::Message", tags = "1, 2, 3, 4, 5, 8")]
    pub message: Option<signal_request::Message>,
}

pub mod signal_request {
    use super::*;
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Message {
        #[prost(message, tag = "1")]
        Offer(SessionDescription),
        #[prost(message, tag = "2")]
        Answer(SessionDescription),
        #[prost(message, tag = "3")]
        Trickle(TrickleRequest),
        #[prost(message, tag = "4")]
        AddTrack(AddTrackRequest),
        #[prost(message, tag = "5")]
        Mute(MuteTrackRequest),
        #[prost(message, tag = "8")]
        Leave(LeaveRequest),
    }
}

#[derive(Clone, PartialEq, Message)]
pub struct ParticipantInfo {
    #[prost(string, tag = "1")]
    pub sid: String,
    #[prost(string, tag = "2")]
    pub identity: String,
    #[prost(int32, tag = "3")]
    pub state: i32,
    #[prost(string, tag = "9")]
    pub name: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct RoomInfo {
    #[prost(string, tag = "1")]
    pub sid: String,
    #[prost(string, tag = "2")]
    pub name: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct JoinResponse {
    #[prost(message, optional, tag = "1")]
    pub room: Option<RoomInfo>,
    #[prost(message, optional, tag = "2")]
    pub participant: Option<ParticipantInfo>,
    #[prost(message, repeated, tag = "3")]
    pub other_participants: Vec<ParticipantInfo>,
    #[prost(string, tag = "4")]
    pub server_version: String,
}

#[derive(Clone, PartialEq, Message)]
pub struct ParticipantUpdate {
    #[prost(message, repeated, tag = "1")]
    pub participants: Vec<ParticipantInfo>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SignalResponse {
    #[prost(oneof = "signal_response::Message", tags = "1, 2, 3, 4, 5")]
    pub message: Option<signal_response::Message>,
}

pub mod signal_response {
    use super::*;
    #[derive(Clone, PartialEq, prost::Oneof)]
    pub enum Message {
        #[prost(message, tag = "1")]
        Join(JoinResponse),
        #[prost(message, tag = "2")]
        Answer(SessionDescription),
        #[prost(message, tag = "3")]
        Offer(SessionDescription),
        #[prost(message, tag = "4")]
        Trickle(TrickleRequest),
        #[prost(message, tag = "5")]
        Update(ParticipantUpdate),
    }
}

pub struct LiveKitSfuClient {
    ws: WebSocketStream<MaybeTlsStream<TcpStream>>,
}

impl LiveKitSfuClient {
    /// Connect to a LiveKit SFU WebSocket endpoint (`wss://.../rtc?access_token=...`).
    pub async fn connect(sfu_url: &str, jwt: &str) -> Result<Self> {
        let base = sfu_url
            .trim_end_matches('/')
            .replacen("https://", "wss://", 1)
            .replacen("http://", "ws://", 1);
        let url = format!(
            "{base}/rtc?access_token={}&auto_subscribe=1&protocol=12",
            url::form_urlencoded::byte_serialize(jwt.as_bytes()).collect::<String>()
        );
        let (ws, _) = connect_async(&url)
            .await
            .map_err(|e| MatrixError::WebSocket(format!("LiveKit WS connect failed: {e}")))?;
        Ok(Self { ws })
    }

    pub async fn send_signal(&mut self, req: &SignalRequest) -> Result<()> {
        let bytes = req.encode_to_vec();
        self.ws
            .send(WsMessage::Binary(bytes.into()))
            .await
            .map_err(|e| MatrixError::WebSocket(format!("LiveKit WS send failed: {e}")))
    }

    pub async fn send_offer(&mut self, sdp: String) -> Result<()> {
        self.send_signal(&SignalRequest {
            message: Some(signal_request::Message::Offer(SessionDescription {
                r#type: "offer".to_string(),
                sdp,
            })),
        })
        .await
    }

    pub async fn send_answer(&mut self, sdp: String) -> Result<()> {
        self.send_signal(&SignalRequest {
            message: Some(signal_request::Message::Answer(SessionDescription {
                r#type: "answer".to_string(),
                sdp,
            })),
        })
        .await
    }

    pub async fn send_trickle(&mut self, candidate_init: String, target: i32) -> Result<()> {
        self.send_signal(&SignalRequest {
            message: Some(signal_request::Message::Trickle(TrickleRequest {
                candidate_init,
                target,
            })),
        })
        .await
    }

    pub async fn recv_signal(&mut self) -> Result<Option<SignalResponse>> {
        while let Some(msg) = self.ws.next().await {
            let msg = msg.map_err(|e| MatrixError::WebSocket(e.to_string()))?;
            match msg {
                WsMessage::Binary(data) => {
                    let decoded = SignalResponse::decode(data.as_ref())
                        .map_err(|e| MatrixError::Serialization(format!("LiveKit proto: {e}")))?;
                    return Ok(Some(decoded));
                }
                WsMessage::Close(_) => return Ok(None),
                _ => continue,
            }
        }
        Ok(None)
    }

    pub async fn close(mut self) -> Result<()> {
        let _ = self
            .send_signal(&SignalRequest {
                message: Some(signal_request::Message::Leave(LeaveRequest {
                    can_reconnect: false,
                    reason: 0,
                })),
            })
            .await;
        self.ws
            .close(None)
            .await
            .map_err(|e| MatrixError::WebSocket(e.to_string()))
    }
}
