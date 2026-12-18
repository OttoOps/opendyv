use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use tokio::sync::{mpsc, watch};
use tracing::info;

use opendyv_auth::Credentials;
use opendyv_protocol::{
    ClientEvent, CommandExecutionResult, ComputerConfig, ComputerDrawing, ComputerKeyboard, ComputerTiming,
    ReasoningEffort, ServerEvent, SkydiveAppBootstrap, StartupTiming,
};

use crate::TransceiverError;
use crate::peer::{InboundAudioReceiver, OverflowDiagnostics, PeerConfig, TransceiverPeer, is_disconnect_diagnostic};
use crate::signaling::SignalingClient;

const STARTUP_ERROR_DRAIN_TIMEOUT: Duration = Duration::from_millis(200);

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

impl SessionConfig {
    fn peer_for(&self, _signaling: &SignalingClient) -> PeerConfig {
        let mut peer = self.peer.clone();
        peer.enable_audio = self.enable_audio;
        peer
    }
}

#[derive(Debug, Clone)]
pub struct SessionEvent {
    pub event: ServerEvent,
}

pub struct SkydiveSession {
    pub session_id: String,
    pub startup_timing: StartupTiming,
    creds: Credentials,
    peer: TransceiverPeer,
    events: mpsc::Receiver<ServerEvent>,
    inbound_audio: Option<InboundAudioReceiver>,
    pending_event: Arc<StdMutex<Option<ServerEvent>>>,
    overflow_diagnostics: Arc<StdMutex<OverflowDiagnostics>>,
    transport_closed: watch::Receiver<bool>,
}

impl SkydiveSession {
    /// Connects to Skydive's WebRTC transceiver, exchanges SDP offer/answer, waits for the
    /// pre-negotiated DataChannel (id=0), and confirms `session.created`.
    pub async fn connect(creds: &Credentials, config: SessionConfig) -> Result<Self, TransceiverError> {
        Self::connect_cancellable(creds, config, std::future::pending())
            .await?
            .ok_or(TransceiverError::DataChannelClosed)
    }

    pub async fn connect_cancellable(
        creds: &Credentials,
        mut config: SessionConfig,
        shutdown: impl Future<Output = ()>,
    ) -> Result<Option<Self>, TransceiverError> {
        let signaling = SignalingClient::new(config.signaling_url.as_deref(), config.preview_header.take())?;
        let peer_cfg = config.peer_for(&signaling);
        let mut peer = TransceiverPeer::create(peer_cfg.clone()).await?;
        let pending_event = peer.pending_event();
        let overflow_diagnostics = peer.overflow_diagnostics();
        let result = tokio::select! {
            biased;
            _ = shutdown => None,
            result = Self::handshake(creds, config, &peer_cfg, &signaling, &mut peer, &pending_event, &overflow_diagnostics) => Some(result),
        };
        match result {
            Some(Ok((session_id, startup_timing, events, inbound_audio, transport_closed))) => Ok(Some(Self {
                session_id,
                startup_timing,
                creds: creds.clone(),
                peer,
                events,
                inbound_audio,
                pending_event,
                overflow_diagnostics,
                transport_closed,
            })),
            Some(Err(err)) => {
                let _ = peer.close().await;
                Err(err)
            }
            None => {
                peer.close().await?;
                Ok(None)
            }
        }
    }

    #[allow(clippy::type_complexity)]
    async fn handshake(
        creds: &Credentials,
        config: SessionConfig,
        peer_cfg: &PeerConfig,
        signaling: &SignalingClient,
        peer: &mut TransceiverPeer,
        pending_event: &StdMutex<Option<ServerEvent>>,
        overflow_diagnostics: &StdMutex<OverflowDiagnostics>,
    ) -> Result<
        (String, StartupTiming, mpsc::Receiver<ServerEvent>, Option<InboundAudioReceiver>, watch::Receiver<bool>),
        TransceiverError,
    > {
        let mut events = peer.take_event_receiver().ok_or(TransceiverError::DataChannelClosed)?;
        let mut inbound_audio = peer.take_audio_receiver();
        let transport_closed = peer.closed_watcher();

        let offer_sdp = peer.create_offer_sdp(peer_cfg.ice_gather_timeout).await?;

        let bootstrap = SkydiveAppBootstrap {
            session_type: Some("skydive".into()),
            computer: Some(ComputerConfig {
                platform: std::env::consts::OS.into(),
                reasoning_effort: config.reasoning_effort,
                command_extensions: Some(vec!["confirm".into(), "hangup".into()]),
                timing: Some(ComputerTiming::relative()),
                keyboard: Some(ComputerKeyboard::standard(false)),
                drawing: Some(ComputerDrawing::from_flags(false, config.enable_ink)),
                previews: Some(vec!["label_text".into()]),
                inspect: config.enable_inspect.then_some(true),
            }),
            model: config.model,
            context: config.context,
            frame_telemetry: Some(true),
            ..Default::default()
        };

        let offer_sent = Instant::now();
        let resp =
            signaling.exchange_offer_with_dcid(creds, bootstrap, offer_sdp, peer_cfg.negotiated_channel_id).await?;
        let expected_id = resp.answer.session.id.clone();

        peer.apply_answer_sdp(resp.answer.transport.sdp)
            .await
            .map_err(|_| TransceiverError::InvalidAnswer("WebRTC stack rejected the SDP answer".into()))?;
        let startup_timing = complete_startup(
            creds,
            &expected_id,
            offer_sent,
            peer_cfg.channel_open_timeout,
            config.session_created_timeout,
            peer,
            &mut events,
            inbound_audio.as_mut(),
            pending_event,
            overflow_diagnostics,
        )
        .await?;

        Ok((expected_id, startup_timing, events, inbound_audio, transport_closed))
    }

    pub fn connection_state(&self) -> webrtc::peer_connection::RTCPeerConnectionState {
        self.peer.connection_state()
    }

    pub fn ice_connection_state(&self) -> webrtc::peer_connection::RTCIceConnectionState {
        self.peer.ice_connection_state()
    }

    pub fn audio_enabled(&self) -> bool {
        self.peer.has_audio_track()
    }

    /// Returns the audio directions accepted in the remote SDP answer relative to the client.
    pub fn negotiated_audio(&self) -> crate::peer::NegotiatedAudio {
        self.peer.negotiated_audio()
    }

    pub fn audio_send_diagnostics(&self) -> crate::peer::AudioSendDiagnostics {
        self.peer.audio_send_diagnostics()
    }

    /// Snapshots WebRTC outbound audio RTP and RTCP Receiver Report statistics for the local audio sender.
    pub fn audio_transport_stats(
        &self,
    ) -> impl Future<Output = Option<crate::peer::AudioTransportStats>> + Send + use<> {
        self.peer.audio_transport_stats()
    }

    /// Takes the bounded receiver of depacketized inbound Opus audio packets from remote WebRTC tracks.
    /// Returns `None` if audio is disabled or the receiver has already been taken.
    pub fn take_audio_receiver(&mut self) -> Option<InboundAudioReceiver> {
        self.inbound_audio.take()
    }

    pub fn inbound_audio_snapshot(&self) -> crate::peer::InboundAudioSnapshot {
        self.peer.inbound_audio_snapshot()
    }

    pub fn audio_clear_epoch(&self) -> u64 {
        self.peer.audio_clear_epoch()
    }

    /// Returns a watcher that advances whenever an inbound `ServerEvent::AudioClear` arrives
    /// or a local `ClientEvent::AudioClear` flush is initiated.
    pub fn audio_clear_watcher(&self) -> watch::Receiver<u64> {
        self.peer.audio_clear_watcher()
    }

    /// Returns a shared atomic view of the current `audio_clear` epoch for synchronous playback
    /// buffer enqueue and output-callback invalidation.
    pub fn audio_clear_epoch_atomic(&self) -> Arc<std::sync::atomic::AtomicU64> {
        self.peer.audio_clear_epoch_atomic()
    }

    /// Advances the local `audio_clear` epoch immediately without waiting on a server round-trip.
    pub fn advance_audio_clear_epoch(&self) -> u64 {
        self.peer.advance_audio_clear_epoch()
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

    /// Non-blockingly drains the next already-buffered `Error` or `SessionClosed` diagnostic,
    /// including any diagnostic staged while waiting for queue capacity, skipping non-diagnostic
    /// events without waiting on the transport.
    pub fn try_next_disconnect_diagnostic(&mut self) -> Option<ServerEvent> {
        try_drain_disconnect_diagnostic(&mut self.events, &self.pending_event, &self.overflow_diagnostics)
            .map(|ev| redact_server_event(&self.creds, ev))
    }

    pub async fn next_event(&mut self) -> Option<ServerEvent> {
        loop {
            if *self.transport_closed.borrow() {
                return drain_disconnect_diagnostic(&mut self.events, &self.pending_event, &self.overflow_diagnostics)
                    .await
                    .map(|ev| redact_server_event(&self.creds, ev));
            }
            tokio::select! {
                biased;
                changed = self.transport_closed.changed() => {
                    if changed.is_err() || *self.transport_closed.borrow() {
                        return drain_disconnect_diagnostic(&mut self.events, &self.pending_event, &self.overflow_diagnostics)
                            .await
                            .map(|ev| redact_server_event(&self.creds, ev));
                    }
                }
                ev = self.events.recv() => {
                    return match ev {
                        Some(ev) => Some(redact_server_event(&self.creds, ev)),
                        None => try_drain_disconnect_diagnostic(&mut self.events, &self.pending_event, &self.overflow_diagnostics)
                            .map(|ev| redact_server_event(&self.creds, ev)),
                    };
                }
            }
        }
    }

    pub fn send_text<T: Into<String>>(
        &self,
        text: T,
    ) -> impl Future<Output = Result<(), TransceiverError>> + Send + use<T> {
        self.peer.send_event(&ClientEvent::text_prompt(text))
    }

    pub fn send_command_results(
        &self,
        _batch_seq: Option<u64>,
        results: Vec<CommandExecutionResult>,
    ) -> impl Future<Output = Result<(), TransceiverError>> + Send + use<> {
        self.peer.send_event(&ClientEvent::command_results(results))
    }

    pub fn send_nack<T: Into<String>>(
        &self,
        _batch_seq: Option<u64>,
        reason: T,
    ) -> impl Future<Output = Result<(), TransceiverError>> + Send + use<T> {
        self.peer.send_event(&ClientEvent::input_nack(reason))
    }

    pub fn clear_audio(&self) -> impl Future<Output = Result<(), TransceiverError>> + Send + use<> {
        self.peer.send_event(&ClientEvent::AudioClear {})
    }

    pub fn send_event(&self, event: &ClientEvent) -> impl Future<Output = Result<(), TransceiverError>> + Send + use<> {
        self.peer.send_event(event)
    }

    pub fn push_video_frame(
        &self,
        annex_b: Bytes,
        duration: Duration,
    ) -> impl Future<Output = Result<(), TransceiverError>> + Send + use<> {
        self.peer.write_h264_frame(annex_b, duration)
    }

    pub fn push_audio_frame(
        &self,
        opus_packet: Bytes,
        duration: Duration,
    ) -> impl Future<Output = Result<(), TransceiverError>> + Send + use<> {
        self.peer.write_opus_frame(opus_packet, duration)
    }

    /// Preserves the RTP timestamp gap for missing frames of the same duration.
    pub fn push_audio_frame_with_gap(
        &self,
        opus_packet: Bytes,
        duration: Duration,
        prev_dropped_packets: u16,
    ) -> impl Future<Output = Result<(), TransceiverError>> + Send + use<> {
        self.peer.write_opus_frame_with_gap(opus_packet, duration, prev_dropped_packets)
    }

    pub async fn close(&self) -> Result<(), TransceiverError> {
        self.peer.close().await
    }
}

#[allow(clippy::too_many_arguments)]
async fn complete_startup(
    creds: &Credentials,
    expected_id: &str,
    offer_sent: Instant,
    channel_open_timeout: Duration,
    session_created_timeout: Duration,
    peer: &TransceiverPeer,
    events: &mut mpsc::Receiver<ServerEvent>,
    inbound_audio: Option<&mut InboundAudioReceiver>,
    pending_event: &StdMutex<Option<ServerEvent>>,
    overflow_diagnostics: &StdMutex<OverflowDiagnostics>,
) -> Result<StartupTiming, TransceiverError> {
    if let Err(open_err) = peer.wait_for_data_channel_open(channel_open_timeout).await {
        return Err(startup_error_or_disconnect(
            creds,
            events,
            pending_event,
            overflow_diagnostics,
            session_created_timeout,
            open_err,
        )
        .await);
    }
    let channel_opened = Instant::now();
    let offer_to_dc_ms = channel_opened.duration_since(offer_sent).as_millis() as u64;

    // Wait for `session.created` and verify session ID matches WebRTC answer.
    let mut startup_audio_clears: u64 = 0;
    let created_ev = match tokio::time::timeout(session_created_timeout, async {
        while let Some(ev) = events.recv().await {
            if let ServerEvent::SessionCreated { session, .. } = &ev {
                if let Some(id) = session.get("id").and_then(|v| v.as_str())
                    && id != expected_id
                {
                    return Err(TransceiverError::SessionIdMismatch {
                        expected: creds.redact(expected_id),
                        received: creds.redact(id),
                    });
                }
                return Ok(ev);
            }
            if matches!(ev, ServerEvent::AudioClear {}) {
                startup_audio_clears = startup_audio_clears.saturating_add(1);
                continue;
            }
            if let ServerEvent::Error { code, message } = ev {
                return Err(startup_server_error(creds, code, message));
            }
        }
        if let Some(err) = pop_overflow_startup_error(creds, overflow_diagnostics) {
            return Err(err);
        }
        Err(peer.closed_error())
    })
    .await
    {
        Ok(res) => res?,
        Err(_) => {
            if let Some(err) = try_drain_startup_error(creds, events, pending_event, overflow_diagnostics) {
                return Err(err);
            }
            return Err(TransceiverError::Timeout("Skydive session.created"));
        }
    };

    if startup_audio_clears > 0
        && let Some(audio_rx) = inbound_audio
    {
        audio_rx.advance_min_clear_epoch(startup_audio_clears);
    }

    let _ = created_ev;
    let dc_to_created_ms = channel_opened.elapsed().as_millis() as u64;
    info!(
        "Skydive session {} ready (offer->dc={}ms, dc->created={}ms)",
        creds.redact(expected_id),
        offer_to_dc_ms,
        dc_to_created_ms
    );

    Ok(StartupTiming {
        offer_to_data_channel_open_ms: offer_to_dc_ms,
        data_channel_open_to_session_created_ms: dc_to_created_ms,
    })
}

fn startup_server_error(creds: &Credentials, code: Option<String>, message: Option<String>) -> TransceiverError {
    let clean = |text: String| opendyv_auth::sanitize_diagnostic_text(&creds.redact(&text));
    let code = code.map(clean).unwrap_or_else(|| "server error".into());
    let message = message.map(clean).unwrap_or_else(|| "no reason provided".into());
    TransceiverError::InvalidAnswer(format!("server error before session.created ({code}): {message}"))
}

fn redact_server_event(creds: &Credentials, event: ServerEvent) -> ServerEvent {
    match event {
        ServerEvent::Error { code, message } => {
            ServerEvent::Error { code: code.map(|c| creds.redact(&c)), message: message.map(|m| creds.redact(&m)) }
        }
        ServerEvent::SessionClosed { reason, message } => {
            ServerEvent::SessionClosed { reason, message: message.map(|m| creds.redact(&m)) }
        }
        other => other,
    }
}

fn pop_overflow_startup_error(
    creds: &Credentials,
    overflow: &StdMutex<OverflowDiagnostics>,
) -> Option<TransceiverError> {
    let mut guard = overflow.lock().unwrap_or_else(|e| e.into_inner());
    while let Some(ev) = guard.pop_front() {
        if let ServerEvent::Error { code, message } = ev {
            return Some(startup_server_error(creds, code, message));
        }
    }
    None
}

fn try_drain_startup_error(
    creds: &Credentials,
    events: &mut mpsc::Receiver<ServerEvent>,
    pending: &StdMutex<Option<ServerEvent>>,
    overflow: &StdMutex<OverflowDiagnostics>,
) -> Option<TransceiverError> {
    // Acquire `pending` then `overflow` (same lock order as `peer.rs`) before draining `events`,
    // so an in-flight startup Error held in `pending_event` cannot be missed across a handoff.
    let mut pending_guard = pending.lock().unwrap_or_else(|e| e.into_inner());
    let mut overflow_guard = overflow.lock().unwrap_or_else(|e| e.into_inner());
    loop {
        match events.try_recv() {
            Ok(ServerEvent::Error { code, message }) => return Some(startup_server_error(creds, code, message)),
            Ok(_) => continue,
            Err(_) => break,
        }
    }
    if matches!(pending_guard.as_ref(), Some(ServerEvent::Error { .. }))
        && let Some(ServerEvent::Error { code, message }) = pending_guard.take()
    {
        return Some(startup_server_error(creds, code, message));
    }
    while let Some(ev) = overflow_guard.pop_front() {
        if let ServerEvent::Error { code, message } = ev {
            return Some(startup_server_error(creds, code, message));
        }
    }
    None
}

async fn startup_error_or_disconnect(
    creds: &Credentials,
    events: &mut mpsc::Receiver<ServerEvent>,
    pending_event: &StdMutex<Option<ServerEvent>>,
    overflow_diagnostics: &StdMutex<OverflowDiagnostics>,
    session_created_timeout: Duration,
    open_err: TransceiverError,
) -> TransceiverError {
    if let Some(err) = try_drain_startup_error(creds, events, pending_event, overflow_diagnostics) {
        return err;
    }

    if matches!(open_err, TransceiverError::Timeout(_)) {
        return open_err;
    }

    let drain_timeout = session_created_timeout.min(STARTUP_ERROR_DRAIN_TIMEOUT);
    if !drain_timeout.is_zero()
        && let Ok(Some(err)) = tokio::time::timeout(drain_timeout, async {
            while let Some(ev) = events.recv().await {
                if let ServerEvent::Error { code, message } = ev {
                    return Some(startup_server_error(creds, code, message));
                }
            }
            pop_overflow_startup_error(creds, overflow_diagnostics)
        })
        .await
    {
        return err;
    }

    if let Some(err) = try_drain_startup_error(creds, events, pending_event, overflow_diagnostics) {
        return err;
    }

    open_err
}

fn try_drain_disconnect_diagnostic(
    events: &mut mpsc::Receiver<ServerEvent>,
    pending: &StdMutex<Option<ServerEvent>>,
    overflow: &StdMutex<OverflowDiagnostics>,
) -> Option<ServerEvent> {
    // Acquire `pending` then `overflow` (same lock order as `peer.rs`) before reading `events`.
    // The single producer always publishes older events to `events` before staging anything in
    // `pending` or `overflow`, so draining the queue snapshot while holding both locks guarantees
    // neither `pending` nor `overflow` can overtake an older queued diagnostic.
    let mut pending_guard = pending.lock().unwrap_or_else(|e| e.into_inner());
    let mut overflow_guard = overflow.lock().unwrap_or_else(|e| e.into_inner());
    for _ in 0..events.len() {
        let Ok(ev) = events.try_recv() else { break };
        if is_disconnect_diagnostic(&ev) {
            return Some(ev);
        }
    }
    if pending_guard.as_ref().is_some_and(is_disconnect_diagnostic) {
        return pending_guard.take();
    }
    overflow_guard.pop_front()
}

async fn drain_disconnect_diagnostic(
    events: &mut mpsc::Receiver<ServerEvent>,
    pending: &StdMutex<Option<ServerEvent>>,
    overflow: &StdMutex<OverflowDiagnostics>,
) -> Option<ServerEvent> {
    while let Some(ev) = events.recv().await {
        if is_disconnect_diagnostic(&ev) {
            return Some(ev);
        }
    }
    try_drain_disconnect_diagnostic(events, pending, overflow)
}

#[cfg(test)]
mod tests {
    use async_trait::async_trait;
    use opendyv_auth::AuthSource;
    use opendyv_protocol::{CloseReason, DATACHANNEL_ID, DATACHANNEL_LABEL};
    use rtc::ice::mdns::MulticastDnsMode;
    use webrtc::data_channel::{DataChannelEvent, RTCDataChannelInit};
    use webrtc::peer_connection::{
        MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
        RTCIceGatheringState, RTCSessionDescription, Registry, SettingEngineBuilder, register_default_interceptors,
    };

    use crate::peer::loopback_candidates_only;

    use super::*;

    #[test]
    fn live_and_lab_channels_both_use_prenegotiated_stream_zero() {
        let config = SessionConfig::default();
        let live = SignalingClient::new(None, None).unwrap();
        let lab = SignalingClient::new(Some("http://127.0.0.1/realtime/sd"), None).unwrap();
        assert_eq!(config.peer_for(&live).negotiated_channel_id, Some(0));
        assert_eq!(config.peer_for(&lab).negotiated_channel_id, Some(0));
    }

    fn test_creds() -> Credentials {
        Credentials { access_token: "synthetic-secret-token".into(), account_id: None, source: AuthSource::EnvVar }
    }

    struct GatheringHandler(Arc<watch::Sender<RTCIceGatheringState>>);

    #[async_trait]
    impl PeerConnectionEventHandler for GatheringHandler {
        async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
            self.0.send_replace(state);
        }
    }

    #[tokio::test]
    async fn drain_disconnect_diagnostic_preserves_errors_and_close_once_and_skips_other_events() {
        let (tx, mut rx) = mpsc::channel(8);
        let pending = StdMutex::new(Some(ServerEvent::Error { code: Some("staged".into()), message: None }));
        let overflow = StdMutex::new(OverflowDiagnostics::default());
        tx.send(ServerEvent::ComputerLabelUpdated { label_id: Some("l1".into()), title: Some("working".into()) })
            .await
            .unwrap();
        tx.send(ServerEvent::Error { code: Some("rate_limit".into()), message: Some("slow down".into()) })
            .await
            .unwrap();
        tx.send(ServerEvent::InputAccepted { client_event_id: Some("c1".into()), submission_id: None }).await.unwrap();
        tx.send(ServerEvent::SessionClosed { reason: Some(CloseReason::Expired), message: Some("done".into()) })
            .await
            .unwrap();
        tx.send(ServerEvent::ComputerLabelUpdated { label_id: Some("l2".into()), title: Some("trailing".into()) })
            .await
            .unwrap();
        drop(tx);
        overflow
            .lock()
            .unwrap()
            .push(ServerEvent::Error { code: Some("overflow_err".into()), message: Some("after queue".into()) });

        assert!(matches!(
            drain_disconnect_diagnostic(&mut rx, &pending, &overflow).await,
            Some(ServerEvent::Error { code: Some(code), message: Some(msg) })
                if code == "rate_limit" && msg == "slow down"
        ));
        assert!(matches!(
            drain_disconnect_diagnostic(&mut rx, &pending, &overflow).await,
            Some(ServerEvent::SessionClosed { reason: Some(CloseReason::Expired), message: Some(msg) })
                if msg == "done"
        ));
        assert!(matches!(
            drain_disconnect_diagnostic(&mut rx, &pending, &overflow).await,
            Some(ServerEvent::Error { code: Some(code), .. }) if code == "staged"
        ));
        assert!(matches!(
            drain_disconnect_diagnostic(&mut rx, &pending, &overflow).await,
            Some(ServerEvent::Error { code: Some(code), message: Some(msg) })
                if code == "overflow_err" && msg == "after queue"
        ));
        assert!(drain_disconnect_diagnostic(&mut rx, &pending, &overflow).await.is_none());
        assert!(drain_disconnect_diagnostic(&mut rx, &pending, &overflow).await.is_none());
    }

    #[tokio::test]
    async fn try_drain_disconnect_diagnostic_extracts_pending_diagnostic_once_without_stealing_other_events() {
        let (tx, mut rx) = mpsc::channel(4);
        let pending = StdMutex::new(Some(ServerEvent::ComputerLabelUpdated {
            label_id: Some("l1".into()),
            title: Some("keep me".into()),
        }));
        let overflow = StdMutex::new(OverflowDiagnostics::default());

        assert!(try_drain_disconnect_diagnostic(&mut rx, &pending, &overflow).is_none());
        assert!(pending.lock().unwrap().is_some(), "non-diagnostic pending event must not be stolen");

        // An earlier Error in `events` must be returned before a newer SessionClosed staged in `pending`.
        tx.send(ServerEvent::Error { code: Some("earlier".into()), message: Some("first".into()) }).await.unwrap();
        *pending.lock().unwrap() = Some(ServerEvent::SessionClosed {
            reason: Some(CloseReason::ServerClosed),
            message: Some("parked in reserve".into()),
        });
        assert!(matches!(
            try_drain_disconnect_diagnostic(&mut rx, &pending, &overflow),
            Some(ServerEvent::Error { code: Some(code), message: Some(msg) })
                if code == "earlier" && msg == "first"
        ));
        assert!(matches!(
            try_drain_disconnect_diagnostic(&mut rx, &pending, &overflow),
            Some(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: Some(msg) })
                if msg == "parked in reserve"
        ));
        assert!(pending.lock().unwrap().is_none(), "pending diagnostic must be consumed once");
        assert!(try_drain_disconnect_diagnostic(&mut rx, &pending, &overflow).is_none());
    }

    #[tokio::test]
    async fn startup_error_or_disconnect_prefers_queued_error_and_redacts_token() {
        let creds = test_creds();
        let (tx, mut rx) = mpsc::channel(4);
        let pending = StdMutex::new(None);
        let overflow = StdMutex::new(OverflowDiagnostics::default());
        tx.send(ServerEvent::ComputerLabelUpdated { label_id: None, title: Some("ignored".into()) }).await.unwrap();
        tx.send(ServerEvent::Error {
            code: Some("denied_synthetic-secret-token".into()),
            message: Some("echo synthetic-secret-token".into()),
        })
        .await
        .unwrap();
        drop(tx);

        let err = startup_error_or_disconnect(
            &creds,
            &mut rx,
            &pending,
            &overflow,
            Duration::from_secs(5),
            TransceiverError::DataChannelClosed,
        )
        .await;
        match err {
            TransceiverError::InvalidAnswer(msg) => {
                assert!(msg.contains("denied_<redacted>"), "{msg}");
                assert!(msg.contains("echo <redacted>"), "{msg}");
                assert!(!msg.contains("synthetic-secret-token"), "{msg}");
            }
            other => panic!("expected InvalidAnswer, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn startup_error_or_disconnect_awaits_in_flight_error_before_close() {
        let creds = test_creds();
        let (tx, mut rx) = mpsc::channel(4);
        let pending = StdMutex::new(None);
        let overflow = StdMutex::new(OverflowDiagnostics::default());
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = tx
                .send(ServerEvent::Error { code: Some("late_denied".into()), message: Some("raced close".into()) })
                .await;
        });

        let err = startup_error_or_disconnect(
            &creds,
            &mut rx,
            &pending,
            &overflow,
            Duration::from_secs(5),
            TransceiverError::ConnectionFailed("peer connection closed".into()),
        )
        .await;
        match err {
            TransceiverError::InvalidAnswer(msg) => {
                assert!(msg.contains("late_denied"), "{msg}");
                assert!(msg.contains("raced close"), "{msg}");
            }
            other => panic!("expected InvalidAnswer, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn startup_error_or_disconnect_returns_open_err_when_no_error_arrives() {
        let creds = test_creds();
        let (tx, mut rx) = mpsc::channel(4);
        let pending = StdMutex::new(None);
        let overflow = StdMutex::new(OverflowDiagnostics::default());
        drop(tx);
        let err = startup_error_or_disconnect(
            &creds,
            &mut rx,
            &pending,
            &overflow,
            Duration::from_secs(5),
            TransceiverError::DataChannelClosed,
        )
        .await;
        assert!(matches!(err, TransceiverError::DataChannelClosed), "{err:?}");

        let (_tx, mut rx) = mpsc::channel(4);
        let err = startup_error_or_disconnect(
            &creds,
            &mut rx,
            &pending,
            &overflow,
            Duration::from_secs(5),
            TransceiverError::Timeout("Transceiver data channel open"),
        )
        .await;
        assert!(matches!(err, TransceiverError::Timeout(_)), "{err:?}");
    }

    #[tokio::test]
    async fn complete_startup_recovers_and_redacts_error_when_channel_closes_before_open_wait() {
        let creds = test_creds();
        let mut client =
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: false, ..PeerConfig::default() })
                .await
                .unwrap();
        let mut events = client.take_event_receiver().unwrap();
        let pending = client.pending_event();
        let overflow = client.overflow_diagnostics();
        let mut closed_rx = client.closed_watcher();
        let offer_sdp = client.create_offer_sdp(Duration::from_secs(2)).await.unwrap();

        let mut media = MediaEngine::default();
        media.register_default_codecs().unwrap();
        let registry = register_default_interceptors(Registry::new(), &mut media).unwrap();
        let settings = SettingEngineBuilder::default()
            .with_include_loopback_candidate(true)
            .with_multicast_dns_mode(MulticastDnsMode::Disabled)
            .build();
        let gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let remote_pc: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(RTCConfigurationBuilder::new().build())
                .with_media_engine(media)
                .with_interceptor_registry(registry)
                .with_setting_engine(settings)
                .with_handler(Arc::new(GatheringHandler(Arc::clone(&gathering))))
                .with_udp_addrs(vec!["127.0.0.1:0"])
                .build()
                .await
                .unwrap(),
        );
        let remote_dc = remote_pc
            .create_data_channel(
                DATACHANNEL_LABEL,
                Some(RTCDataChannelInit { ordered: true, negotiated: Some(DATACHANNEL_ID), ..Default::default() }),
            )
            .await
            .unwrap();
        remote_pc
            .set_remote_description(
                RTCSessionDescription::offer(loopback_candidates_only(&offer_sdp).unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let answer = remote_pc.create_answer(None).await.unwrap();
        let mut gathered = gathering.subscribe();
        remote_pc.set_local_description(answer).await.unwrap();
        let _ =
            tokio::time::timeout(Duration::from_secs(2), gathered.wait_for(|s| *s == RTCIceGatheringState::Complete))
                .await;
        let answer_sdp = remote_pc.local_description().await.unwrap().sdp;

        client.apply_answer_sdp(answer_sdp).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = remote_dc.poll().await {
                if matches!(ev, DataChannelEvent::OnOpen) {
                    break;
                }
            }
        })
        .await
        .expect("remote data channel did not open");

        // Send a startup error echoing the bearer token, then close the DataChannel and PeerConnection
        // BEFORE complete_startup even calls wait_for_data_channel_open().
        remote_dc
            .send_text(r#"{"type":"error","code":"startup_denied","message":"leaked synthetic-secret-token"}"#)
            .await
            .unwrap();
        remote_dc.close().await.unwrap();
        remote_pc.close().await.unwrap();

        tokio::time::timeout(Duration::from_secs(5), closed_rx.wait_for(|closed| *closed))
            .await
            .expect("client did not observe closure before open wait")
            .unwrap();
        assert!(!events.is_empty(), "expected startup error already queued before open wait");
        // Verify readiness itself fails with closure before complete_startup recovers the queued error.
        let open_err = client.wait_for_data_channel_open(Duration::from_secs(5)).await.unwrap_err();
        assert!(
            matches!(open_err, TransceiverError::DataChannelClosed | TransceiverError::ConnectionFailed(_)),
            "{open_err:?}"
        );

        let err = complete_startup(
            &creds,
            "sess_synthetic",
            Instant::now(),
            Duration::from_secs(5),
            Duration::from_secs(5),
            &client,
            &mut events,
            None,
            &pending,
            &overflow,
        )
        .await
        .unwrap_err();
        match err {
            TransceiverError::InvalidAnswer(msg) => {
                assert!(msg.contains("startup_denied"), "{msg}");
                assert!(msg.contains("leaked <redacted>"), "{msg}");
                assert!(!msg.contains("synthetic-secret-token"), "{msg}");
            }
            other => panic!("expected InvalidAnswer from open-wait fallback, got {other:?}"),
        }

        client.close().await.unwrap();
    }

    #[test]
    fn try_drain_disconnect_diagnostic_preserves_events_before_overflow_order() {
        let (tx, mut rx) = mpsc::channel(512);
        let pending = StdMutex::new(None);
        let overflow = StdMutex::new(OverflowDiagnostics::default());

        for i in 0..511 {
            tx.try_send(ServerEvent::ComputerLabelUpdated {
                label_id: Some(format!("l-{i}")),
                title: Some("fill".into()),
            })
            .unwrap();
        }
        tx.try_send(ServerEvent::Error { code: Some("older_err".into()), message: Some("first".into()) }).unwrap();
        overflow.lock().unwrap().push(ServerEvent::SessionClosed {
            reason: Some(CloseReason::ServerClosed),
            message: Some("second".into()),
        });

        let first = try_drain_disconnect_diagnostic(&mut rx, &pending, &overflow).expect("expected older Error");
        assert!(matches!(first, ServerEvent::Error { code: Some(ref c), .. } if c == "older_err"));

        let second = try_drain_disconnect_diagnostic(&mut rx, &pending, &overflow).expect("expected newer close");
        assert!(matches!(
            second,
            ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: Some(ref m) }
                if m == "second"
        ));
        assert!(try_drain_disconnect_diagnostic(&mut rx, &pending, &overflow).is_none());
    }

    #[tokio::test]
    async fn complete_startup_returns_staged_overflow_error_on_session_created_timeout() {
        let creds = test_creds();
        let mut client =
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: false, ..PeerConfig::default() })
                .await
                .unwrap();
        let mut events = client.take_event_receiver().unwrap();
        let pending = client.pending_event();
        let overflow = client.overflow_diagnostics();
        let offer_sdp = client.create_offer_sdp(Duration::from_secs(2)).await.unwrap();

        let mut media = MediaEngine::default();
        media.register_default_codecs().unwrap();
        let registry = register_default_interceptors(Registry::new(), &mut media).unwrap();
        let settings = SettingEngineBuilder::default()
            .with_include_loopback_candidate(true)
            .with_multicast_dns_mode(MulticastDnsMode::Disabled)
            .build();
        let gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let remote_pc: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(RTCConfigurationBuilder::new().build())
                .with_media_engine(media)
                .with_interceptor_registry(registry)
                .with_setting_engine(settings)
                .with_handler(Arc::new(GatheringHandler(Arc::clone(&gathering))))
                .with_udp_addrs(vec!["127.0.0.1:0"])
                .build()
                .await
                .unwrap(),
        );
        let remote_dc = remote_pc
            .create_data_channel(
                DATACHANNEL_LABEL,
                Some(RTCDataChannelInit { ordered: true, negotiated: Some(DATACHANNEL_ID), ..Default::default() }),
            )
            .await
            .unwrap();
        remote_pc
            .set_remote_description(
                RTCSessionDescription::offer(loopback_candidates_only(&offer_sdp).unwrap()).unwrap(),
            )
            .await
            .unwrap();
        let answer = remote_pc.create_answer(None).await.unwrap();
        let mut gathered = gathering.subscribe();
        remote_pc.set_local_description(answer).await.unwrap();
        let _ =
            tokio::time::timeout(Duration::from_secs(2), gathered.wait_for(|s| *s == RTCIceGatheringState::Complete))
                .await;
        let answer_sdp = remote_pc.local_description().await.unwrap().sdp;
        client.apply_answer_sdp(answer_sdp).await.unwrap();

        // Wait for the client DataChannel to open so `complete_startup` enters the `session.created` wait.
        client.wait_for_data_channel_open(Duration::from_secs(5)).await.unwrap();

        // Stage a server error in `pending_event` (simulating a backpressured startup error held
        // in-flight while the inbound sender is still alive) and verify `complete_startup` recovers
        // and redacts it on `session_created_timeout`.
        *pending.lock().unwrap() = Some(ServerEvent::Error {
            code: Some("pending_startup_err".into()),
            message: Some("pending synthetic-secret-token".into()),
        });
        let err = complete_startup(
            &creds,
            "sess_timeout_pending",
            Instant::now(),
            Duration::from_secs(5),
            Duration::from_millis(20),
            &client,
            &mut events,
            None,
            &pending,
            &overflow,
        )
        .await
        .unwrap_err();
        match err {
            TransceiverError::InvalidAnswer(msg) => {
                assert!(msg.contains("pending_startup_err"), "{msg}");
                assert!(msg.contains("pending <redacted>"), "{msg}");
                assert!(!msg.contains("synthetic-secret-token"), "{msg}");
            }
            other => panic!("expected pending startup error on timeout, got {other:?}"),
        }

        // Also stage a server error in `overflow_diagnostics` while the inbound sender is still
        // alive and verify `complete_startup` recovers and redacts it on `session_created_timeout`.
        overflow.lock().unwrap().push(ServerEvent::Error {
            code: Some("staged_startup_err".into()),
            message: Some("token synthetic-secret-token".into()),
        });

        let err = complete_startup(
            &creds,
            "sess_timeout_overflow",
            Instant::now(),
            Duration::from_secs(5),
            Duration::from_millis(20),
            &client,
            &mut events,
            None,
            &pending,
            &overflow,
        )
        .await
        .unwrap_err();
        match err {
            TransceiverError::InvalidAnswer(msg) => {
                assert!(msg.contains("staged_startup_err"), "{msg}");
                assert!(msg.contains("token <redacted>"), "{msg}");
                assert!(!msg.contains("synthetic-secret-token"), "{msg}");
            }
            other => panic!("expected staged startup error on timeout, got {other:?}"),
        }

        // Verify an early `audio_clear` before `session.created` uses the shared epoch boundary:
        // a pre-clear packet (epoch 0) AND a post-clear packet (epoch 1) BOTH already queued before
        // `complete_startup()` runs, plus an in-flight older packet (epoch 0) arriving afterward,
        // drop only epoch 0 packets while preserving epoch 1.
        let (audio_tx, raw_audio_rx) = mpsc::channel(8);
        let mut audio_rx = InboundAudioReceiver::new(raw_audio_rx, Arc::default());
        audio_tx
            .try_send(crate::peer::InboundAudioPacket {
                opus: bytes::Bytes::from_static(&[0xFC, 0x01]),
                sequence_number: 1,
                timestamp: 960,
                clear_epoch: 0,
            })
            .unwrap();
        audio_tx
            .try_send(crate::peer::InboundAudioPacket {
                opus: bytes::Bytes::from_static(&[0xFC, 0x02]),
                sequence_number: 2,
                timestamp: 1920,
                clear_epoch: 1,
            })
            .unwrap();
        let (ev_tx, mut ev_rx) = mpsc::channel(8);
        ev_tx.try_send(ServerEvent::AudioClear {}).unwrap();
        ev_tx
            .try_send(ServerEvent::SessionCreated {
                session: serde_json::json!({ "id": "sess_audio_clear" }),
                history: None,
                state_revision: None,
            })
            .unwrap();
        let empty_pending = StdMutex::new(None);
        let empty_overflow = StdMutex::new(OverflowDiagnostics::default());
        complete_startup(
            &creds,
            "sess_audio_clear",
            Instant::now(),
            Duration::from_secs(5),
            Duration::from_secs(5),
            &client,
            &mut ev_rx,
            Some(&mut audio_rx),
            &empty_pending,
            &empty_overflow,
        )
        .await
        .unwrap();
        assert_eq!(audio_rx.min_clear_epoch(), 1);
        assert_eq!(
            audio_rx.try_recv().unwrap().sequence_number,
            2,
            "post-clear packet queued before complete_startup must be preserved while pre-clear packet is dropped"
        );
        // Even an older in-flight packet arriving after startup completes is dropped by epoch filter.
        audio_tx
            .try_send(crate::peer::InboundAudioPacket {
                opus: bytes::Bytes::from_static(&[0xFC, 0x00]),
                sequence_number: 0,
                timestamp: 0,
                clear_epoch: 0,
            })
            .unwrap();
        assert!(audio_rx.try_recv().is_err(), "late epoch-0 packet must be discarded");

        let _ = remote_dc.close().await;
        let _ = remote_pc.close().await;
        client.close().await.unwrap();
    }
}
