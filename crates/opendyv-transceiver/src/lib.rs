pub mod peer;
pub mod session;
pub mod signaling;

pub use peer::{
    AudioSendDiagnostics, AudioTransportStats, InboundAudioPacket, InboundAudioReceiver, InboundAudioSnapshot,
    NegotiatedAudio, PeerConfig, TransceiverPeer, loopback_candidates_only,
};
pub use session::{SessionConfig, SessionEvent, SkydiveSession};
pub use signaling::{SignalingClient, SignalingResponse, normalize_signaling_url};

#[derive(Debug, thiserror::Error)]
pub enum TransceiverError {
    #[error("invalid transceiver signaling URL: {0}")]
    InvalidUrl(String),
    #[error("transceiver rejected the WebRTC offer (HTTP {status}): {body}")]
    SignalingRejected { status: u16, body: String },
    #[error("invalid WebRTC answer: {0}")]
    InvalidAnswer(String),
    #[error("WebRTC error: {0}")]
    WebRtc(#[from] webrtc::error::Error),
    #[error("protocol error: {0}")]
    Protocol(#[from] opendyv_protocol::ProtocolError),
    #[error("network error: {0}")]
    Network(#[from] reqwest::Error),
    #[error("timed out waiting for {0}")]
    Timeout(&'static str),
    #[error("data channel is closed")]
    DataChannelClosed,
    #[error("WebRTC connection failed: {0}")]
    ConnectionFailed(String),
    #[error("failed to send outbound video frame: {0}")]
    VideoSendFailed(&'static str),
    #[error("failed to send outbound audio frame: {0}")]
    AudioSendFailed(&'static str),
    #[error("session.created ID ({received}) did not match WebRTC answer ({expected})")]
    SessionIdMismatch { expected: String, received: String },
}
