use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::{mpsc, watch};
use tracing::info;

use opendyv_auth::Credentials;
use opendyv_protocol::{
    ClientEvent, CommandExecutionResult, ReasoningEffort, ServerEvent, SkydiveAppBootstrap, StartupTiming,
};

use crate::TransceiverError;
use crate::peer::{PeerConfig, TransceiverPeer};
use crate::signaling::SignalingClient;

#[derive(Debug, Clone)]
pub struct SessionConfig {
    pub signaling_url: Option<String>,
    pub preview_header: Option<String>,
    pub model: Option<String>,
    pub context: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub enable_audio: bool,
    pub enable_ink: bool,
    pub enable_inspect: bool,
    pub peer: PeerConfig,
    pub session_created_timeout: Duration,
}

impl Default for SessionConfig {
    fn default() -> Self {
        Self {
            signaling_url: None,
            preview_header: None,
            model: None,
            context: None,
            reasoning_effort: Some(ReasoningEffort::Medium),
            enable_audio: true,
            enable_ink: true,
            enable_inspect: true,
            peer: PeerConfig::default(),
            session_created_timeout: Duration::from_secs(15),
        }
    }
}

#[derive(Debug, Clone)]
pub struct SessionEvent {
    pub event: ServerEvent,
}

pub struct SkydiveSession {
    pub session_id: String,
    pub startup_timing: StartupTiming,
    peer: TransceiverPeer,
    events: mpsc::Receiver<ServerEvent>,
    transport_closed: watch::Receiver<bool>,
}

impl SkydiveSession {
    /// Connects to Skydive's WebRTC transceiver, exchanges SDP offer/answer, waits for the
    /// pre-negotiated DataChannel (id=0), and confirms `session.created`.
    pub async fn connect(creds: &Credentials, mut config: SessionConfig) -> Result<Self, TransceiverError> {
        let mut peer_cfg = config.peer.clone();
        peer_cfg.enable_audio = config.enable_audio;

        let signaling = SignalingClient::new(config.signaling_url.as_deref(), config.preview_header.take())?;
        let mut peer = TransceiverPeer::create(peer_cfg.clone()).await?;
        match Self::handshake(creds, config, &peer_cfg, &signaling, &mut peer).await {
            Ok((session_id, startup_timing, events, transport_closed)) => {
                Ok(Self { session_id, startup_timing, peer, events, transport_closed })
            }
            Err(err) => {
                let _ = peer.close().await;
                Err(err)
            }
        }
    }

    async fn handshake(
        creds: &Credentials,
        config: SessionConfig,
        peer_cfg: &PeerConfig,
        signaling: &SignalingClient,
        peer: &mut TransceiverPeer,
    ) -> Result<(String, StartupTiming, mpsc::Receiver<ServerEvent>, watch::Receiver<bool>), TransceiverError> {
        let mut events = peer.take_event_receiver().ok_or(TransceiverError::DataChannelClosed)?;
        let transport_closed = peer.closed_watcher();

        let offer_sdp = peer.create_offer_sdp(peer_cfg.ice_gather_timeout).await?;

        let bootstrap = SkydiveAppBootstrap {
            model: config.model,
            context: config.context,
            reasoning_effort: config.reasoning_effort,
            symbolic_hotkeys: Some(false),
            previews: Some(true),
            canvases: Some(config.enable_ink),
            ink: Some(config.enable_ink),
            inspect: Some(config.enable_inspect),
            frame_telemetry: Some(true),
            ..Default::default()
        };

        let offer_sent = Instant::now();
        let resp = signaling.exchange_offer(creds, bootstrap, offer_sdp).await?;
        let expected_id = resp.answer.session.id.clone();

        peer.apply_answer_sdp(resp.answer.transport.sdp)
            .await
            .map_err(|_| TransceiverError::InvalidAnswer("WebRTC stack rejected the SDP answer".into()))?;
        peer.wait_for_data_channel_open(peer_cfg.channel_open_timeout).await?;
        let channel_opened = Instant::now();
        let offer_to_dc_ms = channel_opened.duration_since(offer_sent).as_millis() as u64;

        // Wait for `session.created` and verify session ID matches WebRTC answer.
        let created_ev = tokio::time::timeout(config.session_created_timeout, async {
            while let Some(ev) = events.recv().await {
                if let ServerEvent::SessionCreated { session, .. } = &ev {
                    if let Some(id) = session.get("id").and_then(|v| v.as_str())
                        && id != expected_id
                    {
                        return Err(TransceiverError::SessionIdMismatch {
                            expected: creds.redact(&expected_id),
                            received: creds.redact(id),
                        });
                    }
                    return Ok(ev);
                }
                if let ServerEvent::Error { code, message } = ev {
                    return Err(TransceiverError::InvalidAnswer(format!(
                        "server error before session.created ({code:?}): {message:?}"
                    )));
                }
            }
            Err(peer.closed_error())
        })
        .await
        .map_err(|_| TransceiverError::Timeout("Skydive session.created"))??;

        let _ = created_ev;
        let dc_to_created_ms = channel_opened.elapsed().as_millis() as u64;
        info!(
            "Skydive session {} ready (offer->dc={}ms, dc->created={}ms)",
            creds.redact(&expected_id),
            offer_to_dc_ms,
            dc_to_created_ms
        );

        Ok((
            expected_id,
            StartupTiming {
                offer_to_data_channel_open_ms: offer_to_dc_ms,
                data_channel_open_to_session_created_ms: dc_to_created_ms,
            },
            events,
            transport_closed,
        ))
    }

    pub fn connection_state(&self) -> webrtc::peer_connection::RTCPeerConnectionState {
        self.peer.connection_state()
    }

    pub fn ice_connection_state(&self) -> webrtc::peer_connection::RTCIceConnectionState {
        self.peer.ice_connection_state()
    }

    /// Returns a watcher that flips to `true` once the WebRTC DataChannel or peer connection
    /// disconnects or closes, independent of buffered inbound events.
    pub fn closed_watcher(&self) -> watch::Receiver<bool> {
        self.transport_closed.clone()
    }

    /// Resolves once the underlying WebRTC DataChannel or peer connection disconnects or closes.
    pub async fn wait_for_transport_closed(&self) {
        let mut rx = self.closed_watcher();
        if *rx.borrow() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
    }

    pub async fn next_event(&mut self) -> Option<ServerEvent> {
        if *self.transport_closed.borrow() {
            return drain_session_closed(&mut self.events);
        }
        tokio::select! {
            biased;
            changed = self.transport_closed.changed() => {
                if changed.is_err() || *self.transport_closed.borrow() {
                    drain_session_closed(&mut self.events)
                } else {
                    self.events.recv().await
                }
            }
            ev = self.events.recv() => ev,
        }
    }

    pub async fn send_text(&self, text: impl Into<String>) -> Result<(), TransceiverError> {
        self.peer.send_event(&ClientEvent::text_prompt(text)).await
    }

    pub async fn send_command_results(
        &self,
        batch_seq: Option<u64>,
        results: Vec<CommandExecutionResult>,
    ) -> Result<(), TransceiverError> {
        self.peer.send_event(&ClientEvent::ComputerCommandResults { batch_seq, results }).await
    }

    pub async fn send_nack(&self, batch_seq: Option<u64>, reason: impl Into<String>) -> Result<(), TransceiverError> {
        self.peer.send_event(&ClientEvent::ComputerInputNack { batch_seq, reason: reason.into() }).await
    }

    pub async fn clear_audio(&self) -> Result<(), TransceiverError> {
        self.peer.send_event(&ClientEvent::AudioClear {}).await
    }

    pub async fn send_event(&self, event: &ClientEvent) -> Result<(), TransceiverError> {
        self.peer.send_event(event).await
    }

    pub async fn push_video_frame(&self, annex_b: Bytes, duration: Duration) -> Result<(), TransceiverError> {
        self.peer.write_h264_frame(annex_b, duration).await
    }

    pub async fn push_audio_frame(&self, opus_packet: Bytes, duration: Duration) -> Result<(), TransceiverError> {
        self.peer.write_opus_frame(opus_packet, duration).await
    }

    pub async fn close(&self) -> Result<(), TransceiverError> {
        self.peer.close().await
    }
}

fn drain_session_closed(events: &mut mpsc::Receiver<ServerEvent>) -> Option<ServerEvent> {
    while let Ok(ev) = events.try_recv() {
        if matches!(ev, ServerEvent::SessionClosed { .. }) {
            return Some(ev);
        }
    }
    None
}
