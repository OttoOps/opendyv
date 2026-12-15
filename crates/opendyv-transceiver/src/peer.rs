use std::collections::VecDeque;
use std::io::Cursor;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::media::Sample;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS};
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use rtc::sdp::SessionDescription;
use rtc::sdp::description::common::Attribute;
use tokio::runtime::Handle;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit, RTCDataChannelState};
use webrtc::media_stream::MediaStreamTrack;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceConnectionState, RTCIceGatheringState, RTCIceServer, RTCPeerConnectionState, RTCSessionDescription, Registry,
    SettingEngineBuilder, register_default_interceptors,
};
use webrtc::rtp_transceiver::RtpSender;

use opendyv_protocol::{ClientEvent, DATACHANNEL_ID, DATACHANNEL_LABEL, ProtocolError, ServerEvent, VIDEO_TRACK_ID};

use crate::TransceiverError;

const VIDEO_PAYLOAD_TYPE: u8 = 102;
const AUDIO_PAYLOAD_TYPE: u8 = 111;
const DC_TASK_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const DC_CLOSE_POLL_INTERVAL: Duration = Duration::from_millis(5);
const MAX_OVERFLOW_DIAGNOSTICS: usize = 512;

#[derive(Debug, Clone)]
pub struct PeerConfig {
    pub ice_servers: Vec<String>,
    /// Gathers only loopback host candidates, with no ICE servers and no mDNS, so ICE never leaves the
    /// host's loopback interface. For tests against a local peer.
    pub loopback_only: bool,
    pub enable_audio: bool,
    pub ice_gather_timeout: Duration,
    pub channel_open_timeout: Duration,
    /// Optional ICE disconnected timeout; `None` uses the WebRTC stack default (5 s).
    pub ice_disconnected_timeout: Option<Duration>,
    /// Optional ICE failed timeout after checking/disconnected; `None` uses the WebRTC stack default (25 s).
    pub ice_failed_timeout: Option<Duration>,
    /// Optional ICE keepalive interval; `None` uses the WebRTC stack default (2 s).
    pub ice_keepalive_interval: Option<Duration>,
}

impl Default for PeerConfig {
    fn default() -> Self {
        Self {
            ice_servers: vec!["stun:stun.l.google.com:19302".to_string()],
            loopback_only: false,
            enable_audio: true,
            ice_gather_timeout: Duration::from_secs(5),
            channel_open_timeout: Duration::from_secs(15),
            ice_disconnected_timeout: None,
            ice_failed_timeout: None,
            ice_keepalive_interval: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelLifecycle {
    Pending,
    Open,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PeerLifecycle {
    channel: ChannelLifecycle,
    peer: RTCPeerConnectionState,
    ice: RTCIceConnectionState,
    startup_disconnect: Option<&'static str>,
    disconnect_epoch: u64,
    last_disconnect_reason: Option<&'static str>,
    locally_closed: bool,
}

impl Default for PeerLifecycle {
    fn default() -> Self {
        Self {
            channel: ChannelLifecycle::Pending,
            peer: RTCPeerConnectionState::New,
            ice: RTCIceConnectionState::New,
            startup_disconnect: None,
            disconnect_epoch: 0,
            last_disconnect_reason: None,
            locally_closed: false,
        }
    }
}

impl PeerLifecycle {
    fn set_peer_state(&mut self, state: RTCPeerConnectionState) -> bool {
        if self.locally_closed || self.peer == RTCPeerConnectionState::Closed || self.peer == state {
            return false;
        }
        if self.peer == RTCPeerConnectionState::Failed && state != RTCPeerConnectionState::Closed {
            return false;
        }
        if state == RTCPeerConnectionState::Disconnected {
            self.disconnect_epoch = self.disconnect_epoch.wrapping_add(1);
            self.last_disconnect_reason = Some("peer connection disconnected");
            if self.channel == ChannelLifecycle::Pending {
                self.startup_disconnect.get_or_insert("peer connection disconnected");
            }
        }
        self.peer = state;
        true
    }

    fn set_ice_state(&mut self, state: RTCIceConnectionState) -> bool {
        if self.locally_closed || self.ice == RTCIceConnectionState::Closed || self.ice == state {
            return false;
        }
        if self.ice == RTCIceConnectionState::Failed && state != RTCIceConnectionState::Closed {
            return false;
        }
        if state == RTCIceConnectionState::Disconnected {
            self.disconnect_epoch = self.disconnect_epoch.wrapping_add(1);
            self.last_disconnect_reason = Some("ICE connection disconnected");
            if self.channel == ChannelLifecycle::Pending {
                self.startup_disconnect.get_or_insert("ICE connection disconnected");
            }
        }
        self.ice = state;
        true
    }

    fn mark_channel_open(&mut self) -> bool {
        if self.locally_closed || self.channel != ChannelLifecycle::Pending {
            return false;
        }
        self.channel = ChannelLifecycle::Open;
        true
    }

    fn mark_channel_closed(&mut self) -> bool {
        if self.channel == ChannelLifecycle::Closed {
            return false;
        }
        self.channel = ChannelLifecycle::Closed;
        true
    }

    fn mark_closed(&mut self) -> bool {
        let changed = !self.locally_closed
            || self.channel != ChannelLifecycle::Closed
            || self.peer != RTCPeerConnectionState::Closed
            || self.ice != RTCIceConnectionState::Closed;
        self.locally_closed = true;
        self.channel = ChannelLifecycle::Closed;
        self.peer = RTCPeerConnectionState::Closed;
        self.ice = RTCIceConnectionState::Closed;
        changed
    }

    /// Returns an error if opening the DataChannel can no longer succeed because the channel closed
    /// or the peer/ICE connection entered a failed, closed, or disconnected state.
    fn open_wait_error(self) -> Option<TransceiverError> {
        if self.locally_closed {
            return Some(TransceiverError::DataChannelClosed);
        }
        if self.peer == RTCPeerConnectionState::Failed {
            return Some(TransceiverError::ConnectionFailed("peer connection failed".into()));
        }
        if self.ice == RTCIceConnectionState::Failed {
            return Some(TransceiverError::ConnectionFailed("ICE connection failed".into()));
        }
        if let Some(reason) = self.startup_disconnect {
            return Some(TransceiverError::ConnectionFailed(reason.into()));
        }
        match self.peer {
            RTCPeerConnectionState::Disconnected => {
                return Some(TransceiverError::ConnectionFailed("peer connection disconnected".into()));
            }
            RTCPeerConnectionState::Closed => {
                return Some(TransceiverError::ConnectionFailed("peer connection closed".into()));
            }
            _ => {}
        }
        match self.ice {
            RTCIceConnectionState::Disconnected => {
                return Some(TransceiverError::ConnectionFailed("ICE connection disconnected".into()));
            }
            RTCIceConnectionState::Closed => {
                return Some(TransceiverError::ConnectionFailed("ICE connection closed".into()));
            }
            _ => {}
        }
        if self.channel == ChannelLifecycle::Closed {
            return Some(TransceiverError::DataChannelClosed);
        }
        None
    }

    /// True once the DataChannel or underlying peer/ICE transport has reached a terminal state
    /// (`Closed` or `Failed`) or `close()` was requested locally.
    fn is_terminated(self) -> bool {
        self.locally_closed
            || self.channel == ChannelLifecycle::Closed
            || matches!(self.peer, RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed)
            || matches!(self.ice, RTCIceConnectionState::Failed | RTCIceConnectionState::Closed)
    }
}

struct PeerEvents {
    lifecycle: Arc<watch::Sender<PeerLifecycle>>,
    disconnected: Arc<watch::Sender<bool>>,
    gathering: Arc<watch::Sender<RTCIceGatheringState>>,
}

fn mark_disconnected(disconnected: &watch::Sender<bool>) {
    disconnected.send_if_modified(|closed| {
        if *closed {
            false
        } else {
            *closed = true;
            true
        }
    });
}

#[async_trait]
impl PeerConnectionEventHandler for PeerEvents {
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        info!("WebRTC peer connection state: {state}");
        self.lifecycle.send_if_modified(|s| s.set_peer_state(state));
        if self.lifecycle.borrow().is_terminated() {
            mark_disconnected(&self.disconnected);
        }
    }

    async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
        debug!("WebRTC ICE connection state: {state}");
        self.lifecycle.send_if_modified(|s| s.set_ice_state(state));
        if self.lifecycle.borrow().is_terminated() {
            mark_disconnected(&self.disconnected);
        }
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        self.gathering.send_replace(state);
    }
}

struct MediaSender {
    track: Arc<TrackLocalStaticSample>,
    sender: Arc<dyn RtpSender>,
    ssrc: u32,
    payload_type: AtomicU8,
}

#[derive(Default)]
pub(crate) struct OverflowDiagnostics {
    queue: VecDeque<ServerEvent>,
    omitted_errors: usize,
}

impl OverflowDiagnostics {
    pub(crate) fn push(&mut self, event: ServerEvent) {
        if !is_disconnect_diagnostic(&event) {
            return;
        }
        if self.queue.len() < MAX_OVERFLOW_DIAGNOSTICS {
            self.queue.push_back(event);
        } else if matches!(event, ServerEvent::SessionClosed { .. }) {
            if let Some(pos) = self.queue.iter().position(|e| !matches!(e, ServerEvent::SessionClosed { .. })) {
                self.queue.remove(pos);
                self.omitted_errors = self.omitted_errors.saturating_add(1);
                self.queue.push_back(event);
            }
        } else {
            self.omitted_errors = self.omitted_errors.saturating_add(1);
        }
    }

    pub(crate) fn pop_front(&mut self) -> Option<ServerEvent> {
        if let Some(ev) = self.queue.pop_front() {
            return Some(ev);
        }
        if self.omitted_errors > 0 {
            let omitted = std::mem::take(&mut self.omitted_errors);
            return Some(ServerEvent::Error {
                code: Some("diagnostics_truncated".into()),
                message: Some(format!("omitted {omitted} additional server error(s) during disconnect")),
            });
        }
        None
    }
}

pub struct TransceiverPeer {
    pc: Arc<dyn PeerConnection>,
    dc: Arc<dyn DataChannel>,
    video: MediaSender,
    audio: Option<MediaSender>,
    lifecycle: Arc<watch::Sender<PeerLifecycle>>,
    disconnected: Arc<watch::Sender<bool>>,
    pending_event: Arc<StdMutex<Option<ServerEvent>>>,
    overflow_diagnostics: Arc<StdMutex<OverflowDiagnostics>>,
    #[cfg(test)]
    send_blocked: Arc<watch::Sender<bool>>,
    gathering: Arc<watch::Sender<RTCIceGatheringState>>,
    dc_task: Mutex<Option<JoinHandle<()>>>,
    pc_closed: AtomicBool,
    runtime: Handle,
    inbound_events: Option<mpsc::Receiver<ServerEvent>>,
    loopback_only: bool,
}

impl Drop for TransceiverPeer {
    fn drop(&mut self) {
        self.lifecycle.send_if_modified(PeerLifecycle::mark_closed);
        mark_disconnected(&self.disconnected);
        if let Some(handle) = self.dc_task.get_mut().take() {
            handle.abort();
        }
        if !self.pc_closed.load(Ordering::Acquire) {
            let dc = Arc::clone(&self.dc);
            let pc = Arc::clone(&self.pc);
            self.runtime.spawn(async move {
                let _ = dc.close().await;
                let _ = pc.close().await;
            });
        }
    }
}

impl TransceiverPeer {
    /// Creates the WebRTC peer connection matching `SkydiveTransceiver.LocalPeer`:
    /// - Video track `"screen"` with H.264 (`packetization-mode=1;level-asymmetry-allowed=1;profile-level-id=42e01f`)
    /// - Audio track with Opus 48 kHz stereo
    /// - Pre-negotiated DataChannel (`negotiated: Some(0)`, `ordered: true`, `label: ""`)
    pub async fn create(config: PeerConfig) -> Result<Self, TransceiverError> {
        let lifecycle = Arc::new(watch::Sender::new(PeerLifecycle::default()));
        Self::create_with_lifecycle(config, lifecycle).await
    }

    async fn create_with_lifecycle(
        config: PeerConfig,
        lifecycle: Arc<watch::Sender<PeerLifecycle>>,
    ) -> Result<Self, TransceiverError> {
        let runtime = Handle::current();
        let (tx, rx) = tokio::sync::oneshot::channel();
        // Run construction inside an owning task so cancelling `create()` mid-build still closes
        // the WebRTC peer connection and driver instead of detaching them.
        runtime.spawn(async move {
            let result = Self::create_inner(config, lifecycle).await;
            if let Err(Ok(peer)) = tx.send(result) {
                let _ = peer.close().await;
            }
        });
        rx.await.map_err(|_| TransceiverError::DataChannelClosed)?
    }

    async fn create_inner(
        config: PeerConfig,
        lifecycle: Arc<watch::Sender<PeerLifecycle>>,
    ) -> Result<Self, TransceiverError> {
        let opus_codec = RTCRtpCodec {
            mime_type: MIME_TYPE_OPUS.to_owned(),
            clock_rate: 48_000,
            channels: 2,
            sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
            rtcp_feedback: vec![],
        };
        let h264_codec = RTCRtpCodec {
            mime_type: MIME_TYPE_H264.to_owned(),
            clock_rate: 90_000,
            channels: 0,
            sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".to_owned(),
            rtcp_feedback: vec![],
        };

        let mut m = MediaEngine::default();
        m.register_codec(
            RTCRtpCodecParameters { rtp_codec: opus_codec.clone(), payload_type: AUDIO_PAYLOAD_TYPE },
            RtpCodecKind::Audio,
        )?;
        m.register_codec(
            RTCRtpCodecParameters { rtp_codec: h264_codec.clone(), payload_type: VIDEO_PAYLOAD_TYPE },
            RtpCodecKind::Video,
        )?;

        let mut registry = Registry::new();
        registry = register_default_interceptors(registry, &mut m)?;

        let ice_servers = if config.loopback_only { vec![] } else { config.ice_servers.clone() };
        let mut settings_builder =
            SettingEngineBuilder::default().with_include_loopback_candidate(ice_servers.is_empty());
        if config.loopback_only {
            settings_builder = settings_builder.with_multicast_dns_mode(MulticastDnsMode::Disabled);
        }
        if config.ice_disconnected_timeout.is_some()
            || config.ice_failed_timeout.is_some()
            || config.ice_keepalive_interval.is_some()
        {
            settings_builder = settings_builder.with_ice_timeouts(
                config.ice_disconnected_timeout,
                config.ice_failed_timeout,
                config.ice_keepalive_interval,
            );
        }
        let settings = settings_builder.build();

        let rtc_config = if ice_servers.is_empty() {
            RTCConfigurationBuilder::new().build()
        } else {
            RTCConfigurationBuilder::new()
                .with_ice_servers(vec![RTCIceServer { urls: ice_servers.clone(), ..Default::default() }])
                .build()
        };

        let udp_addrs = if config.loopback_only {
            vec!["127.0.0.1:0"]
        } else if ice_servers.is_empty() {
            vec!["0.0.0.0:0", "127.0.0.1:0"]
        } else {
            vec!["0.0.0.0:0"]
        };

        let gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let disconnected = Arc::new(watch::Sender::new(false));
        let handler = Arc::new(PeerEvents {
            lifecycle: Arc::clone(&lifecycle),
            disconnected: Arc::clone(&disconnected),
            gathering: Arc::clone(&gathering),
        });

        let pc: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(rtc_config)
                .with_media_engine(m)
                .with_interceptor_registry(registry)
                .with_setting_engine(settings)
                .with_handler(handler)
                .with_udp_addrs(udp_addrs)
                .build()
                .await?,
        );

        let (video, audio, dc) = match setup_media_and_channel(&pc, config.enable_audio, h264_codec, opus_codec).await {
            Ok(parts) => parts,
            Err(err) => {
                let _ = pc.close().await;
                return Err(err);
            }
        };

        let (tx, rx) = mpsc::channel(256);
        let pending_event = Arc::new(StdMutex::new(None));
        let overflow_diagnostics = Arc::new(StdMutex::new(OverflowDiagnostics::default()));
        #[cfg(test)]
        let send_blocked = Arc::new(watch::Sender::new(false));
        let dc_task = spawn_data_channel_task(
            Arc::clone(&dc),
            Arc::clone(&lifecycle),
            Arc::clone(&disconnected),
            tx,
            Arc::clone(&pending_event),
            Arc::clone(&overflow_diagnostics),
            #[cfg(test)]
            Arc::clone(&send_blocked),
        );

        Ok(Self {
            pc,
            dc,
            video,
            audio,
            lifecycle,
            disconnected,
            pending_event,
            overflow_diagnostics,
            #[cfg(test)]
            send_blocked,
            gathering,
            dc_task: Mutex::new(Some(dc_task)),
            pc_closed: AtomicBool::new(false),
            runtime: Handle::current(),
            inbound_events: Some(rx),
            loopback_only: config.loopback_only,
        })
    }

    pub fn connection_state(&self) -> RTCPeerConnectionState {
        self.lifecycle.borrow().peer
    }

    pub fn ice_connection_state(&self) -> RTCIceConnectionState {
        self.lifecycle.borrow().ice
    }

    pub(crate) fn closed_error(&self) -> TransceiverError {
        self.lifecycle.borrow().open_wait_error().unwrap_or(TransceiverError::DataChannelClosed)
    }

    pub(crate) fn pending_event(&self) -> Arc<StdMutex<Option<ServerEvent>>> {
        Arc::clone(&self.pending_event)
    }

    pub(crate) fn overflow_diagnostics(&self) -> Arc<StdMutex<OverflowDiagnostics>> {
        Arc::clone(&self.overflow_diagnostics)
    }

    /// Creates a local SDP offer and waits for ICE gathering (up to `gather_timeout`).
    pub async fn create_offer_sdp(&self, gather_timeout: Duration) -> Result<String, TransceiverError> {
        let offer = self.pc.create_offer(None).await?;
        let mut gathering = self.gathering.subscribe();
        self.pc.set_local_description(offer).await?;

        let _ =
            tokio::time::timeout(gather_timeout, gathering.wait_for(|s| *s == RTCIceGatheringState::Complete)).await;

        let local_desc = self
            .pc
            .local_description()
            .await
            .ok_or_else(|| TransceiverError::InvalidAnswer("missing local WebRTC offer".into()))?;
        Ok(local_desc.sdp)
    }

    pub async fn apply_answer_sdp(&self, sdp: String) -> Result<(), TransceiverError> {
        let sdp = if self.loopback_only { loopback_candidates_only(&sdp)? } else { sdp };
        let answer = RTCSessionDescription::answer(sdp)?;
        self.pc.set_remote_description(answer).await?;
        if let Some(pt) = negotiated_payload_type(&self.video.sender, MIME_TYPE_H264).await {
            self.video.payload_type.store(pt, Ordering::Relaxed);
        }
        if let Some(audio) = &self.audio
            && let Some(pt) = negotiated_payload_type(&audio.sender, MIME_TYPE_OPUS).await
        {
            audio.payload_type.store(pt, Ordering::Relaxed);
        }
        Ok(())
    }

    pub async fn wait_for_data_channel_open(&self, timeout: Duration) -> Result<(), TransceiverError> {
        let mut lifecycle = self.lifecycle.subscribe();
        let initial_disconnect_epoch = {
            let current = *lifecycle.borrow();
            if let Some(err) = current.open_wait_error() {
                return Err(err);
            }
            current.disconnect_epoch
        };

        let check_disconnect = |state: PeerLifecycle| -> Option<TransceiverError> {
            if let Some(err) = state.open_wait_error() {
                return Some(err);
            }
            if state.disconnect_epoch != initial_disconnect_epoch {
                let reason = state.last_disconnect_reason.unwrap_or("connection disconnected");
                return Some(TransceiverError::ConnectionFailed(reason.into()));
            }
            None
        };

        match self.dc.ready_state().await {
            Ok(RTCDataChannelState::Open) => {
                if let Some(err) = check_disconnect(*lifecycle.borrow()) {
                    return Err(err);
                }
                self.lifecycle.send_if_modified(PeerLifecycle::mark_channel_open);
                return Ok(());
            }
            Ok(RTCDataChannelState::Closing | RTCDataChannelState::Closed) | Err(_) => {
                return Err(check_disconnect(*lifecycle.borrow()).unwrap_or(TransceiverError::DataChannelClosed));
            }
            Ok(_) => {}
        }

        let state = *tokio::time::timeout(
            timeout,
            lifecycle.wait_for(|s| {
                s.channel != ChannelLifecycle::Pending
                    || s.open_wait_error().is_some()
                    || s.disconnect_epoch != initial_disconnect_epoch
            }),
        )
        .await
        .map_err(|_| TransceiverError::Timeout("Transceiver data channel open"))?
        .map_err(|_| TransceiverError::DataChannelClosed)?;

        if let Some(err) = check_disconnect(state) {
            return Err(err);
        }
        match state.channel {
            ChannelLifecycle::Open => match self.dc.ready_state().await {
                Ok(RTCDataChannelState::Open) => {
                    if let Some(err) = check_disconnect(*lifecycle.borrow()) {
                        return Err(err);
                    }
                    Ok(())
                }
                _ => Err(check_disconnect(*lifecycle.borrow()).unwrap_or(TransceiverError::DataChannelClosed)),
            },
            ChannelLifecycle::Closed | ChannelLifecycle::Pending => Err(TransceiverError::DataChannelClosed),
        }
    }

    pub fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<ServerEvent>> {
        self.inbound_events.take()
    }

    pub fn closed_watcher(&self) -> watch::Receiver<bool> {
        self.disconnected.subscribe()
    }

    pub async fn send_event(&self, event: &ClientEvent) -> Result<(), TransceiverError> {
        let bytes = event.to_wire_bytes()?;
        let text =
            String::from_utf8(bytes).map_err(|e| TransceiverError::InvalidAnswer(format!("non-UTF-8 JSON: {e}")))?;
        self.dc.send_text(&text).await?;
        Ok(())
    }

    /// Pushes one H.264 Annex-B encoded desktop frame onto the `"screen"` WebRTC video track.
    pub async fn write_h264_frame(&self, annex_b: Bytes, duration: Duration) -> Result<(), TransceiverError> {
        let payload_type = self.video.payload_type.load(Ordering::Relaxed);
        self.video
            .track
            .sample_writer(self.video.ssrc, payload_type)
            .write_sample(&Sample { data: annex_b, duration, ..Sample::new(Instant::now()) })
            .await?;
        Ok(())
    }

    /// Pushes one Opus-encoded audio packet onto the outbound audio track.
    pub async fn write_opus_frame(&self, opus_packet: Bytes, duration: Duration) -> Result<(), TransceiverError> {
        if let Some(audio) = &self.audio {
            let payload_type = audio.payload_type.load(Ordering::Relaxed);
            audio
                .track
                .sample_writer(audio.ssrc, payload_type)
                .write_sample(&Sample { data: opus_packet, duration, ..Sample::new(Instant::now()) })
                .await?;
        }
        Ok(())
    }

    pub async fn close(&self) -> Result<(), TransceiverError> {
        self.lifecycle.send_if_modified(PeerLifecycle::mark_closed);
        mark_disconnected(&self.disconnected);
        // Stop `dc_task` BEFORE closing `dc`/`pc` so its bounded diagnostic drain can read
        // any diagnostics still staged in WebRTC's driver queue before the driver shuts down.
        let mut guard = self.dc_task.lock().await;
        if let Some(handle) = guard.as_mut() {
            if tokio::time::timeout(DC_TASK_STOP_TIMEOUT, handle).await.is_err() {
                if let Some(handle) = guard.take() {
                    handle.abort();
                    let _ = handle.await;
                }
            } else {
                *guard = None;
            }
        }
        drop(guard);
        let _ = self.dc.close().await;
        let pc_res = self.pc.close().await;
        if pc_res.is_ok() {
            self.pc_closed.store(true, Ordering::Release);
        }
        pc_res?;
        Ok(())
    }
}

async fn setup_media_and_channel(
    pc: &Arc<dyn PeerConnection>,
    enable_audio: bool,
    h264_codec: RTCRtpCodec,
    opus_codec: RTCRtpCodec,
) -> Result<(MediaSender, Option<MediaSender>, Arc<dyn DataChannel>), TransceiverError> {
    let now = Instant::now();
    let video_ssrc = random_ssrc();
    // Local H.264 screen video track (track ID = "screen")
    let video_track = Arc::new(TrackLocalStaticSample::new(
        now,
        MediaStreamTrack::new(
            "skydive".to_owned(),
            VIDEO_TRACK_ID.to_owned(),
            VIDEO_TRACK_ID.to_owned(),
            RtpCodecKind::Video,
            vec![RTCRtpEncodingParameters {
                rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(video_ssrc), ..Default::default() },
                codec: h264_codec,
                ..Default::default()
            }],
        ),
    )?);
    let video_sender = pc.add_track(Arc::clone(&video_track) as Arc<dyn TrackLocal>).await?;
    let video = MediaSender {
        track: video_track,
        sender: video_sender,
        ssrc: video_ssrc,
        payload_type: AtomicU8::new(VIDEO_PAYLOAD_TYPE),
    };

    // Local Opus 48 kHz stereo audio track (optional)
    let audio = if enable_audio {
        let mut audio_ssrc = random_ssrc();
        while audio_ssrc == video_ssrc {
            audio_ssrc = random_ssrc();
        }
        let track = Arc::new(TrackLocalStaticSample::new(
            now,
            MediaStreamTrack::new(
                "skydive".to_owned(),
                "audio".to_owned(),
                "audio".to_owned(),
                RtpCodecKind::Audio,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters { ssrc: Some(audio_ssrc), ..Default::default() },
                    codec: opus_codec,
                    ..Default::default()
                }],
            ),
        )?);
        let sender = pc.add_track(Arc::clone(&track) as Arc<dyn TrackLocal>).await?;
        Some(MediaSender { track, sender, ssrc: audio_ssrc, payload_type: AtomicU8::new(AUDIO_PAYLOAD_TYPE) })
    } else {
        None
    };

    // Pre-negotiated DataChannel matching `SkydiveTransceiver.LocalPeer`:
    // setIsNegotiated: true, setChannelId: 0, label: ""
    let dc_init = RTCDataChannelInit { ordered: true, negotiated: Some(DATACHANNEL_ID), ..Default::default() };
    let dc = pc.create_data_channel(DATACHANNEL_LABEL, Some(dc_init)).await?;
    Ok((video, audio, dc))
}

pub(crate) fn is_disconnect_diagnostic(event: &ServerEvent) -> bool {
    matches!(event, ServerEvent::Error { .. } | ServerEvent::SessionClosed { .. })
}

fn push_overflow_diagnostic(overflow: &StdMutex<OverflowDiagnostics>, event: ServerEvent) {
    overflow.lock().unwrap_or_else(|e| e.into_inner()).push(event);
}

async fn wait_for_dc_closing_or_closed(dc: &Arc<dyn DataChannel>) {
    loop {
        if matches!(dc.ready_state().await, Ok(RTCDataChannelState::Closing | RTCDataChannelState::Closed) | Err(_)) {
            return;
        }
        tokio::time::sleep(DC_CLOSE_POLL_INTERVAL).await;
    }
}

fn sanitize_wire_parse_error(err: &ProtocolError) -> String {
    match err {
        ProtocolError::EventTooLarge { size } => format!("event exceeds maximum 64 KiB wire limit ({size} bytes)"),
        ProtocolError::OfferTooLarge { size } => format!("offer payload exceeds 10 MiB limit ({size} bytes)"),
        ProtocolError::InvalidJson(json_err) => format!(
            "invalid JSON payload ({:?} at line {}, column {})",
            json_err.classify(),
            json_err.line(),
            json_err.column()
        ),
        ProtocolError::InvalidCommand(_) => "invalid Skydive command payload".into(),
    }
}

async fn drain_ready_dc_diagnostics(
    dc: &Arc<dyn DataChannel>,
    overflow: &StdMutex<OverflowDiagnostics>,
    locally_closed: bool,
) {
    // Allow brief asynchronous wakeups so webrtc's driver can flush retained DataChannel events
    // into `dc.poll()` after consuming earlier slots, while keeping teardown strictly bounded.
    let deadline = Instant::now() + Duration::from_millis(75);
    let idle_wait = Duration::from_millis(if locally_closed { 10 } else { 15 });
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        let wait = idle_wait.min(remaining);
        match tokio::time::timeout(wait, dc.poll()).await {
            Ok(Some(DataChannelEvent::OnMessage(msg))) => {
                if let Ok(ev) = ServerEvent::parse_wire(&msg.data) {
                    push_overflow_diagnostic(overflow, ev);
                }
            }
            Ok(Some(DataChannelEvent::OnClose)) | Ok(None) | Err(_) => break,
            Ok(Some(_)) => continue,
        }
    }
}

fn spawn_data_channel_task(
    dc: Arc<dyn DataChannel>,
    lifecycle: Arc<watch::Sender<PeerLifecycle>>,
    disconnected: Arc<watch::Sender<bool>>,
    tx: mpsc::Sender<ServerEvent>,
    pending_event: Arc<StdMutex<Option<ServerEvent>>>,
    overflow_diagnostics: Arc<StdMutex<OverflowDiagnostics>>,
    #[cfg(test)] send_blocked: Arc<watch::Sender<bool>>,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut lifecycle_rx = lifecycle.subscribe();
        let mut tx = Some(tx);
        'poll: loop {
            if lifecycle_rx.borrow().locally_closed {
                drain_ready_dc_diagnostics(&dc, &overflow_diagnostics, true).await;
                break;
            }
            let event = tokio::select! {
                biased;
                event = dc.poll() => event,
                _ = lifecycle_rx.wait_for(|s| s.is_terminated()) => {
                    None
                }
            };
            let Some(event) = event else {
                if lifecycle_rx.borrow().is_terminated() {
                    let locally_closed = lifecycle_rx.borrow().locally_closed;
                    drain_ready_dc_diagnostics(&dc, &overflow_diagnostics, locally_closed).await;
                }
                break;
            };
            match event {
                DataChannelEvent::OnOpen => {
                    info!("Skydive WebRTC DataChannel (id=0) opened");
                    lifecycle.send_if_modified(PeerLifecycle::mark_channel_open);
                }
                DataChannelEvent::OnMessage(msg) => match ServerEvent::parse_wire(&msg.data) {
                    Ok(ev) => {
                        let mut receiver_dropped = false;
                        if let Some(sender) = &tx {
                            match sender.try_send(ev) {
                                Ok(()) => {}
                                Err(mpsc::error::TrySendError::Closed(_)) => {
                                    debug!("Inbound event receiver dropped");
                                    receiver_dropped = true;
                                }
                                Err(mpsc::error::TrySendError::Full(ev)) => {
                                    // Preserve every accepted DataChannel message in arrival order
                                    // before OnClose (keeping webrtc's bounded SCTP backpressure);
                                    // stage the in-flight event in `pending_event` so non-blocking
                                    // teardown can observe it, announce DataChannel-only closure via
                                    // `disconnected` while waiting for capacity, and preserve
                                    // in-flight/driver-staged diagnostics on terminal failure.
                                    *pending_event.lock().unwrap_or_else(|e| e.into_inner()) = Some(ev);
                                    #[cfg(test)]
                                    send_blocked.send_replace(true);
                                    let mut dc_close_announced = *disconnected.borrow();
                                    let permit = loop {
                                        tokio::select! {
                                            biased;
                                            res = sender.reserve() => break Some(res),
                                            _ = lifecycle_rx.wait_for(|s| s.is_terminated()) => break None,
                                            _ = wait_for_dc_closing_or_closed(&dc), if !dc_close_announced => {
                                                mark_disconnected(&disconnected);
                                                dc_close_announced = true;
                                            }
                                        }
                                    };
                                    #[cfg(test)]
                                    send_blocked.send_replace(false);
                                    match permit {
                                        Some(Ok(permit)) => {
                                            // Publish into `tx` before releasing `pending_event` so
                                            // non-blocking teardown never sees both empty in transit.
                                            let mut guard = pending_event.lock().unwrap_or_else(|e| e.into_inner());
                                            if let Some(ev) = guard.take() {
                                                permit.send(ev);
                                            }
                                        }
                                        Some(Err(_)) => {
                                            let _ = pending_event.lock().unwrap_or_else(|e| e.into_inner()).take();
                                            debug!("Inbound event receiver dropped");
                                            receiver_dropped = true;
                                        }
                                        None => {
                                            // Move into `overflow_diagnostics` before releasing
                                            // `pending_event` so teardown cannot miss the handoff.
                                            {
                                                let mut guard = pending_event.lock().unwrap_or_else(|e| e.into_inner());
                                                if let Some(ev) = guard.take() {
                                                    push_overflow_diagnostic(&overflow_diagnostics, ev);
                                                }
                                            }
                                            let locally_closed = lifecycle_rx.borrow().locally_closed;
                                            drain_ready_dc_diagnostics(&dc, &overflow_diagnostics, locally_closed)
                                                .await;
                                            break 'poll;
                                        }
                                    }
                                }
                            }
                        }
                        if receiver_dropped {
                            tx = None;
                        }
                    }
                    Err(err) => {
                        warn!("Rejected inbound Skydive event: {}", sanitize_wire_parse_error(&err));
                    }
                },
                DataChannelEvent::OnClosing => {
                    lifecycle.send_if_modified(|s| {
                        if s.channel == ChannelLifecycle::Pending { s.mark_channel_closed() } else { false }
                    });
                }
                DataChannelEvent::OnClose => {
                    info!("Skydive WebRTC DataChannel (id=0) closed");
                    lifecycle.send_if_modified(PeerLifecycle::mark_channel_closed);
                    mark_disconnected(&disconnected);
                    break;
                }
                DataChannelEvent::OnError => {
                    warn!("Skydive WebRTC DataChannel (id=0) reported an error");
                }
                _ => {}
            }
        }
        lifecycle.send_if_modified(PeerLifecycle::mark_channel_closed);
        mark_disconnected(&disconnected);
    })
}

async fn negotiated_payload_type(sender: &Arc<dyn RtpSender>, mime_type: &str) -> Option<u8> {
    let params = sender.get_parameters().await.ok()?;
    params
        .rtp_parameters
        .codecs
        .iter()
        .find(|codec| codec.rtp_codec.mime_type.eq_ignore_ascii_case(mime_type))
        .or_else(|| params.rtp_parameters.codecs.first())
        .map(|codec| codec.payload_type)
}

fn random_ssrc() -> u32 {
    loop {
        let value = (Uuid::new_v4().as_u128() & 0xffff_ffff) as u32;
        if value != 0 {
            return value;
        }
    }
}

/// Parses `sdp` and drops every ICE candidate whose address is not a loopback IP, judging each by the
/// same field ICE reads, so a peer limited to loopback never checks a pair that leaves the host.
pub fn loopback_candidates_only(sdp: &str) -> Result<String, webrtc::error::Error> {
    let mut parsed = SessionDescription::unmarshal(&mut Cursor::new(sdp.as_bytes()))?;
    let keep = |attribute: &Attribute| {
        !attribute.is_ice_candidate()
            || attribute
                .value
                .as_deref()
                .and_then(|value| value.split_whitespace().nth(4))
                .and_then(|address| address.parse::<IpAddr>().ok())
                .is_some_and(|ip| ip.is_loopback())
    };
    parsed.attributes.retain(keep);
    for media in &mut parsed.media_descriptions {
        media.attributes.retain(keep);
    }
    Ok(parsed.marshal())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn peer_builds_and_offers_with_no_ice_servers() {
        let config = PeerConfig { ice_servers: vec![], ..PeerConfig::default() };
        let peer = TransceiverPeer::create(config).await.unwrap();
        let sdp = peer.create_offer_sdp(Duration::from_secs(2)).await.unwrap();
        assert!(sdp.contains("m=video"), "{sdp}");
        assert!(sdp.lines().any(|l| l.contains(" 127.0.0.1 ") && l.contains("typ host")), "{sdp}");
        assert!(!sdp.contains("typ srflx"), "{sdp}");
        peer.close().await.unwrap();
    }

    #[test]
    fn keeps_only_loopback_candidates_as_ice_reads_them() {
        let sdp = "v=0\r\no=- 1 1 IN IP4 0.0.0.0\r\ns=-\r\nt=0 0\r\n\
m=application 9 UDP/DTLS/SCTP webrtc-datachannel\r\n\
c=IN IP4 0.0.0.0\r\n\
a=candidate:1 1 udp 2130706431 192.0.2.10 50000 typ host\r\n\
a=candidate:2 1 udp 2130706431 127.0.0.1 50001 typ host\r\n\
a=candidate:  3 1 udp 2130706431   198.51.100.4 50002 typ host  \r\n\
a=candidate:4 1 udp 2130706431 ::1 50003 typ host\r\n\
a=candidate:5 1 udp 2130706431 abcd.local 50004 typ host\r\n\
a=candidate:6 1 udp 1694498815 203.0.113.7 50005 typ srflx raddr 127.0.0.1 rport 50005\r\n\
a=end-of-candidates\r\n";
        let filtered = loopback_candidates_only(sdp).unwrap();
        let kept: Vec<&str> = filtered.lines().filter(|l| l.starts_with("a=candidate")).collect();
        assert_eq!(
            kept,
            [
                "a=candidate:2 1 udp 2130706431 127.0.0.1 50001 typ host",
                "a=candidate:4 1 udp 2130706431 ::1 50003 typ host"
            ]
        );
        assert!(filtered.contains("a=end-of-candidates"), "{filtered}");
    }

    #[tokio::test]
    async fn loopback_only_offers_only_loopback_candidates() {
        let config = PeerConfig { loopback_only: true, ..PeerConfig::default() };
        let peer = TransceiverPeer::create(config).await.unwrap();
        let sdp = peer.create_offer_sdp(Duration::from_secs(2)).await.unwrap();
        let candidates: Vec<&str> = sdp.lines().filter(|l| l.starts_with("a=candidate:")).collect();
        assert!(!candidates.is_empty(), "{sdp}");
        for candidate in candidates {
            let address: IpAddr = candidate.split_whitespace().nth(4).unwrap().parse().unwrap();
            assert!(address.is_loopback(), "{candidate}");
        }
        peer.close().await.unwrap();
    }

    #[tokio::test]
    async fn close_transitions_lifecycle_stops_dc_task_and_ends_event_stream() {
        let mut peer =
            TransceiverPeer::create(PeerConfig { loopback_only: true, ..PeerConfig::default() }).await.unwrap();
        let mut events = peer.take_event_receiver().unwrap();

        peer.close().await.unwrap();

        assert_eq!(peer.connection_state(), RTCPeerConnectionState::Closed);
        assert_eq!(peer.ice_connection_state(), RTCIceConnectionState::Closed);
        assert!(peer.dc_task.lock().await.is_none());
        let ended = tokio::time::timeout(Duration::from_secs(1), events.recv()).await;
        assert!(matches!(ended, Ok(None)), "event stream did not end on close: {ended:?}");
        let open_err =
            tokio::time::timeout(Duration::from_secs(1), peer.wait_for_data_channel_open(Duration::from_secs(15)))
                .await
                .expect("wait_for_data_channel_open hung after close")
                .unwrap_err();
        assert!(matches!(open_err, TransceiverError::DataChannelClosed), "{open_err:?}");
        // Calling close a second time is idempotent.
        peer.close().await.unwrap();
    }

    #[tokio::test]
    async fn wait_for_open_wakes_promptly_on_peer_and_ice_terminal_states() {
        let peer_cases =
            [RTCPeerConnectionState::Failed, RTCPeerConnectionState::Closed, RTCPeerConnectionState::Disconnected];
        for state in peer_cases {
            let peer =
                TransceiverPeer::create(PeerConfig { loopback_only: true, ..PeerConfig::default() }).await.unwrap();
            let lifecycle = Arc::clone(&peer.lifecycle);
            let waiter = tokio::spawn(async move {
                let res = peer.wait_for_data_channel_open(Duration::from_secs(15)).await;
                let observed = peer.connection_state();
                let _ = peer.close().await;
                (res, observed)
            });
            tokio::task::yield_now().await;
            lifecycle.send_if_modified(|s| s.set_peer_state(state));

            let (res, observed) =
                tokio::time::timeout(Duration::from_secs(1), waiter).await.expect("open wait hung").unwrap();
            assert_eq!(observed, state);
            assert!(matches!(res, Err(TransceiverError::ConnectionFailed(_))), "state={state}, res={res:?}");
        }

        let ice_cases =
            [RTCIceConnectionState::Failed, RTCIceConnectionState::Closed, RTCIceConnectionState::Disconnected];
        for state in ice_cases {
            let peer =
                TransceiverPeer::create(PeerConfig { loopback_only: true, ..PeerConfig::default() }).await.unwrap();
            let lifecycle = Arc::clone(&peer.lifecycle);
            let waiter = tokio::spawn(async move {
                let res = peer.wait_for_data_channel_open(Duration::from_secs(15)).await;
                let observed = peer.ice_connection_state();
                let _ = peer.close().await;
                (res, observed)
            });
            tokio::task::yield_now().await;
            lifecycle.send_if_modified(|s| s.set_ice_state(state));

            let (res, observed) =
                tokio::time::timeout(Duration::from_secs(1), waiter).await.expect("open wait hung").unwrap();
            assert_eq!(observed, state);
            assert!(matches!(res, Err(TransceiverError::ConnectionFailed(_))), "state={state}, res={res:?}");
        }
    }

    #[tokio::test]
    async fn ice_and_peer_failure_end_event_stream_without_data_channel_close() {
        for fail_ice in [false, true] {
            let mut peer =
                TransceiverPeer::create(PeerConfig { loopback_only: true, ..PeerConfig::default() }).await.unwrap();
            let mut events = peer.take_event_receiver().unwrap();
            // Simulate an already-open channel and a transient Disconnected blip that must not terminate dc_task.
            peer.lifecycle.send_if_modified(PeerLifecycle::mark_channel_open);
            peer.lifecycle.send_if_modified(|s| s.set_ice_state(RTCIceConnectionState::Disconnected));
            peer.lifecycle.send_if_modified(|s| s.set_peer_state(RTCPeerConnectionState::Disconnected));
            assert!(
                tokio::time::timeout(Duration::from_millis(50), events.recv()).await.is_err(),
                "transient Disconnected must not close an active event stream"
            );

            // Transitioning peer or ICE to Failed ends dc_task and drops the inbound event sender.
            if fail_ice {
                peer.lifecycle.send_if_modified(|s| s.set_ice_state(RTCIceConnectionState::Failed));
            } else {
                peer.lifecycle.send_if_modified(|s| s.set_peer_state(RTCPeerConnectionState::Failed));
            }

            let ended = tokio::time::timeout(Duration::from_secs(1), events.recv()).await;
            assert!(matches!(ended, Ok(None)), "event stream did not end on failure (fail_ice={fail_ice}): {ended:?}");
            peer.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn peer_events_handler_updates_lifecycle_states() {
        let lifecycle = Arc::new(watch::Sender::new(PeerLifecycle::default()));
        let disconnected = Arc::new(watch::Sender::new(false));
        let gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let events = PeerEvents {
            lifecycle: Arc::clone(&lifecycle),
            disconnected: Arc::clone(&disconnected),
            gathering: Arc::clone(&gathering),
        };

        events.on_connection_state_change(RTCPeerConnectionState::Connecting).await;
        events.on_ice_connection_state_change(RTCIceConnectionState::Checking).await;
        assert_eq!(lifecycle.borrow().peer, RTCPeerConnectionState::Connecting);
        assert_eq!(lifecycle.borrow().ice, RTCIceConnectionState::Checking);

        events.on_connection_state_change(RTCPeerConnectionState::Failed).await;
        events.on_ice_connection_state_change(RTCIceConnectionState::Failed).await;
        assert!(lifecycle.borrow().is_terminated());

        // Failed does not regress to Connected, and Closed stays sticky.
        events.on_connection_state_change(RTCPeerConnectionState::Connected).await;
        assert_eq!(lifecycle.borrow().peer, RTCPeerConnectionState::Failed);
        lifecycle.send_if_modified(PeerLifecycle::mark_closed);
        events.on_connection_state_change(RTCPeerConnectionState::Connected).await;
        events.on_ice_connection_state_change(RTCIceConnectionState::Connected).await;
        assert_eq!(lifecycle.borrow().peer, RTCPeerConnectionState::Closed);
        assert_eq!(lifecycle.borrow().ice, RTCIceConnectionState::Closed);
    }

    #[tokio::test]
    async fn wait_for_open_observes_transient_startup_disconnect_even_after_recovery() {
        // Case 1: Disconnected -> Connected while channel is still Pending.
        let peer = TransceiverPeer::create(PeerConfig { loopback_only: true, ..PeerConfig::default() }).await.unwrap();
        let lifecycle = Arc::clone(&peer.lifecycle);
        let waiter = tokio::spawn(async move {
            let res = peer.wait_for_data_channel_open(Duration::from_secs(15)).await;
            let live_ice = peer.ice_connection_state();
            let _ = peer.close().await;
            (res, live_ice)
        });
        tokio::task::yield_now().await;

        lifecycle.send_if_modified(|s| s.set_ice_state(RTCIceConnectionState::Disconnected));
        lifecycle.send_if_modified(|s| s.set_ice_state(RTCIceConnectionState::Connected));

        let (res, live_ice) = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("open wait missed transient disconnect")
            .unwrap();
        assert!(matches!(res, Err(TransceiverError::ConnectionFailed(_))), "{res:?}");
        assert_eq!(live_ice, RTCIceConnectionState::Connected);

        // Case 2: OnOpen followed by Disconnected -> Connected before a suspended waiter resumes.
        let peer = TransceiverPeer::create(PeerConfig { loopback_only: true, ..PeerConfig::default() }).await.unwrap();
        let lifecycle = Arc::clone(&peer.lifecycle);
        let mut waiter = Box::pin(peer.wait_for_data_channel_open(Duration::from_secs(15)));
        let pending = std::future::poll_fn(|cx| std::task::Poll::Ready(waiter.as_mut().poll(cx).is_pending())).await;
        assert!(pending, "wait_for_data_channel_open completed before open");

        lifecycle.send_if_modified(PeerLifecycle::mark_channel_open);
        lifecycle.send_if_modified(|s| s.set_ice_state(RTCIceConnectionState::Disconnected));
        lifecycle.send_if_modified(|s| s.set_ice_state(RTCIceConnectionState::Connected));

        let res = tokio::time::timeout(Duration::from_secs(1), waiter)
            .await
            .expect("open wait hung after OnOpen + Disconnected -> Connected");
        assert!(matches!(res, Err(TransceiverError::ConnectionFailed(_))), "{res:?}");
        assert_eq!(peer.ice_connection_state(), RTCIceConnectionState::Connected);
        peer.close().await.unwrap();
    }

    #[tokio::test]
    async fn cancelling_peer_create_closes_the_constructed_peer() {
        use std::task::Poll;

        let lifecycle = Arc::new(watch::Sender::new(PeerLifecycle::default()));
        let mut observed = lifecycle.subscribe();
        let mut create_fut = Box::pin(TransceiverPeer::create_with_lifecycle(
            PeerConfig { loopback_only: true, ..PeerConfig::default() },
            Arc::clone(&lifecycle),
        ));
        let pending = std::future::poll_fn(|cx| Poll::Ready(create_fut.as_mut().poll(cx).is_pending())).await;
        assert!(pending, "TransceiverPeer::create unexpectedly completed on first poll");
        drop(create_fut);

        // Observe the owning creation task close the abandoned peer and verify both dc_task and
        // the WebRTC driver drop their lifecycle handles.
        let closed = tokio::time::timeout(
            Duration::from_secs(5),
            observed.wait_for(|s| {
                s.locally_closed
                    && s.channel == ChannelLifecycle::Closed
                    && s.peer == RTCPeerConnectionState::Closed
                    && s.ice == RTCIceConnectionState::Closed
            }),
        )
        .await
        .expect("cancelled TransceiverPeer::create did not close the constructed peer")
        .unwrap();
        assert!(closed.locally_closed);
        drop(closed);
        drop(observed);

        tokio::time::timeout(Duration::from_secs(5), async {
            while Arc::strong_count(&lifecycle) > 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("cancelled TransceiverPeer::create leaked PeerEvents or dc_task references");
    }

    async fn connect_loopback_pair()
    -> (TransceiverPeer, mpsc::Receiver<ServerEvent>, Arc<dyn PeerConnection>, Arc<dyn DataChannel>) {
        let mut client =
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: false, ..PeerConfig::default() })
                .await
                .unwrap();
        let events = client.take_event_receiver().unwrap();
        let offer_sdp = client.create_offer_sdp(Duration::from_secs(2)).await.unwrap();

        let mut media = MediaEngine::default();
        media.register_default_codecs().unwrap();
        let registry = register_default_interceptors(Registry::new(), &mut media).unwrap();
        let settings = SettingEngineBuilder::default()
            .with_include_loopback_candidate(true)
            .with_multicast_dns_mode(MulticastDnsMode::Disabled)
            .build();
        let remote_gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let remote_lifecycle = Arc::new(watch::Sender::new(PeerLifecycle::default()));
        let remote_disconnected = Arc::new(watch::Sender::new(false));
        let remote_pc: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(RTCConfigurationBuilder::new().build())
                .with_media_engine(media)
                .with_interceptor_registry(registry)
                .with_setting_engine(settings)
                .with_handler(Arc::new(PeerEvents {
                    lifecycle: Arc::clone(&remote_lifecycle),
                    disconnected: Arc::clone(&remote_disconnected),
                    gathering: Arc::clone(&remote_gathering),
                }))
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
        let mut gathered = remote_gathering.subscribe();
        remote_pc.set_local_description(answer).await.unwrap();
        let _ =
            tokio::time::timeout(Duration::from_secs(2), gathered.wait_for(|s| *s == RTCIceGatheringState::Complete))
                .await;
        let answer_sdp = remote_pc.local_description().await.unwrap().sdp;
        client.apply_answer_sdp(answer_sdp).await.unwrap();
        client.wait_for_data_channel_open(Duration::from_secs(5)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(ev) = remote_dc.poll().await {
                if matches!(ev, DataChannelEvent::OnOpen) {
                    break;
                }
            }
        })
        .await
        .expect("remote data channel did not open");
        (client, events, remote_pc, remote_dc)
    }

    async fn wait_until_send_blocked(client: &TransceiverPeer, events: &mpsc::Receiver<ServerEvent>) {
        let mut blocked = client.send_blocked.subscribe();
        tokio::time::timeout(Duration::from_secs(5), blocked.wait_for(|is_blocked| *is_blocked))
            .await
            .expect("dc_task never entered backpressured send")
            .unwrap();
        assert_eq!(events.len(), events.max_capacity());
    }

    #[tokio::test]
    async fn data_channel_only_close_under_backpressure_preserves_events_and_fails_readiness() {
        let (client, mut events, remote_pc, remote_dc) = connect_loopback_pair().await;

        // Overflow the 256-slot inbound event channel and follow with a final session.closed
        // before closing only the remote DataChannel.
        let payload = r#"{"type":"error","code":"synthetic_burst","message":"fill"}"#;
        for _ in 0..269 {
            remote_dc.send_text(payload).await.unwrap();
        }
        remote_dc.send_text(r#"{"type":"session.closed","reason":"server_closed","message":"done"}"#).await.unwrap();
        wait_until_send_blocked(&client, &events).await;
        let mut closed_rx = client.closed_watcher();
        assert!(!*closed_rx.borrow());
        remote_dc.close().await.unwrap();

        // DataChannel-only closure must be published via closed_watcher() promptly even while
        // the inbound queue is full and OnClose has not been polled yet.
        tokio::time::timeout(Duration::from_secs(2), closed_rx.wait_for(|closed| *closed))
            .await
            .expect("closed_watcher did not fire on DataChannel-only close under backpressure")
            .unwrap();

        // wait_for_data_channel_open must not return Ok(()) from cached Open once dc is closed,
        // even while the inbound queue is still full and OnClose has not been polled yet.
        let open_err = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match client.wait_for_data_channel_open(Duration::from_secs(15)).await {
                    Err(err) => break err,
                    Ok(()) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            }
        })
        .await
        .expect("wait_for_data_channel_open kept returning Ok(()) after remote DataChannel close");
        assert!(matches!(open_err, TransceiverError::DataChannelClosed), "{open_err:?}");

        // Draining preserves every accepted message including the trailing session.closed,
        // then ends deterministically with None even though the PeerConnection stayed Connected.
        let mut drained = 0usize;
        let mut last = None;
        let ended = tokio::time::timeout(Duration::from_secs(3), async {
            while let Some(ev) = events.recv().await {
                drained += 1;
                last = Some(ev);
            }
        })
        .await;
        assert!(
            ended.is_ok(),
            "event stream did not end after DataChannel-only close under backpressure (drained={drained})"
        );
        assert_eq!(drained, 270, "graceful DataChannel close dropped queued events");
        assert!(matches!(last, Some(ServerEvent::SessionClosed { .. })), "missing trailing session.closed: {last:?}");
        assert_eq!(client.connection_state(), RTCPeerConnectionState::Connected);

        client.close().await.unwrap();
        let _ = remote_pc.close().await;
    }

    #[tokio::test]
    async fn close_under_backpressure_stops_dc_task_without_draining_events() {
        let (client, events, remote_pc, remote_dc) = connect_loopback_pair().await;

        let payload = r#"{"type":"error","code":"synthetic_burst","message":"fill"}"#;
        for _ in 0..270 {
            remote_dc.send_text(payload).await.unwrap();
        }
        wait_until_send_blocked(&client, &events).await;

        // Calling close() while dc_task is blocked on the full inbound queue must return promptly
        // and drop the inbound sender without requiring the consumer to drain `events`.
        tokio::time::timeout(Duration::from_secs(2), client.close())
            .await
            .expect("client.close() hung while inbound queue was full")
            .unwrap();
        assert!(events.is_closed(), "inbound sender was not dropped on close() under backpressure");
        let _ = remote_pc.close().await;
    }

    #[tokio::test]
    async fn terminal_peer_and_ice_failure_under_backpressure_drop_sender_without_draining() {
        for fail_ice in [false, true] {
            let (client, events, remote_pc, remote_dc) = connect_loopback_pair().await;

            // Fill all 256 mpsc slots with non-diagnostic events, put an Error in slot #257
            // (held in-flight by dc_task on sender.reserve()), then send >256 more filler events
            // plus a trailing SessionClosed so the WebRTC driver queue itself fills and retains
            // the trailing SessionClosed until dc.poll() wakes it.
            let filler = r#"{"type":"computer.label.updated","label_id":"l","title":"fill"}"#;
            for _ in 0..256 {
                remote_dc.send_text(filler).await.unwrap();
            }
            remote_dc.send_text(r#"{"type":"error","code":"in_flight_err","message":"preserved"}"#).await.unwrap();
            for _ in 0..260 {
                remote_dc.send_text(filler).await.unwrap();
            }
            remote_dc
                .send_text(r#"{"type":"session.closed","reason":"server_closed","message":"done"}"#)
                .await
                .unwrap();
            wait_until_send_blocked(&client, &events).await;
            // Give loopback SCTP a brief moment to deliver the post-257 burst to the client driver.
            tokio::time::sleep(Duration::from_millis(50)).await;
            assert!(!events.is_closed());

            if fail_ice {
                client.lifecycle.send_if_modified(|s| s.set_ice_state(RTCIceConnectionState::Failed));
            } else {
                client.lifecycle.send_if_modified(|s| s.set_peer_state(RTCPeerConnectionState::Failed));
            }

            // dc_task must exit and drop its sender promptly while the queue remains full and
            // before close() or any recv() drain, while preserving both the in-flight Error and
            // the driver-staged trailing SessionClosed.
            tokio::time::timeout(Duration::from_secs(2), async {
                while !events.is_closed() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .unwrap_or_else(|_| {
                panic!("inbound sender stayed alive on terminal failure under backpressure (fail_ice={fail_ice})")
            });

            let overflow = client.overflow_diagnostics();
            let mut stashed = Vec::new();
            while let Some(ev) = overflow.lock().unwrap().pop_front() {
                stashed.push(ev);
            }
            assert!(
                stashed.iter().any(|ev| matches!(
                    ev,
                    ServerEvent::Error { code: Some(code), message: Some(msg) }
                        if code == "in_flight_err" && msg == "preserved"
                )),
                "in-flight Error diagnostic was dropped on terminal failure (fail_ice={fail_ice}): {stashed:?}"
            );
            assert!(
                stashed.iter().any(|ev| matches!(
                    ev,
                    ServerEvent::SessionClosed { reason: Some(opendyv_protocol::CloseReason::ServerClosed), message: Some(msg) }
                        if msg == "done"
                )),
                "driver-staged SessionClosed diagnostic was dropped on terminal failure (fail_ice={fail_ice}): {stashed:?}"
            );

            client.close().await.unwrap();
            let _ = remote_pc.close().await;
        }
    }

    #[test]
    fn overflow_diagnostics_reports_truncation_instead_of_silently_dropping_errors() {
        let mut overflow = OverflowDiagnostics::default();
        for i in 0..(MAX_OVERFLOW_DIAGNOSTICS + 3) {
            overflow.push(ServerEvent::Error { code: Some(format!("e{i}")), message: None });
        }
        overflow.push(ServerEvent::SessionClosed {
            reason: Some(opendyv_protocol::CloseReason::Expired),
            message: Some("done".into()),
        });
        let mut drained = Vec::new();
        while let Some(ev) = overflow.pop_front() {
            drained.push(ev);
        }
        assert!(
            drained.iter().any(|ev| matches!(
                ev,
                ServerEvent::SessionClosed { reason: Some(opendyv_protocol::CloseReason::Expired), .. }
            )),
            "SessionClosed must be preserved when overflow is full"
        );
        assert!(
            drained.iter().any(|ev| matches!(
                ev,
                ServerEvent::Error { code: Some(code), message: Some(msg) }
                    if code == "diagnostics_truncated" && msg.contains("4")
            )),
            "expected explicit truncation notice for 4 omitted errors, got tail {:?}",
            drained.last()
        );
    }

    #[tokio::test]
    async fn local_close_under_full_driver_backpressure_preserves_staged_session_closed() {
        let (client, events, remote_pc, remote_dc) = connect_loopback_pair().await;

        // Fill all 256 app mpsc slots, stage an Error in slot #257 (held in `pending_event`),
        // fill WebRTC's 256-slot DataChannel queue, and send a trailing SessionClosed staged
        // in WebRTC's driver queue before calling local `client.close()`.
        let filler = r#"{"type":"computer.label.updated","label_id":"l","title":"fill"}"#;
        for _ in 0..256 {
            remote_dc.send_text(filler).await.unwrap();
        }
        remote_dc.send_text(r#"{"type":"error","code":"local_close_err","message":"in-flight"}"#).await.unwrap();
        for _ in 0..260 {
            remote_dc.send_text(filler).await.unwrap();
        }
        remote_dc
            .send_text(r#"{"type":"session.closed","reason":"server_closed","message":"staged-in-driver"}"#)
            .await
            .unwrap();
        wait_until_send_blocked(&client, &events).await;
        tokio::time::sleep(Duration::from_millis(50)).await;

        tokio::time::timeout(Duration::from_secs(2), client.close())
            .await
            .expect("local close should finish promptly under full driver backpressure")
            .unwrap();
        assert!(events.is_closed(), "local close must stop dc_task and close inbound sender");

        let overflow = client.overflow_diagnostics();
        let mut stashed = Vec::new();
        while let Some(ev) = overflow.lock().unwrap().pop_front() {
            stashed.push(ev);
        }
        assert!(
            stashed.iter().any(|ev| matches!(
                ev,
                ServerEvent::Error { code: Some(code), message: Some(msg) }
                    if code == "local_close_err" && msg == "in-flight"
            )),
            "in-flight Error was lost on local close: {stashed:?}"
        );
        assert!(
            stashed.iter().any(|ev| matches!(
                ev,
                ServerEvent::SessionClosed { reason: Some(opendyv_protocol::CloseReason::ServerClosed), message: Some(msg) }
                    if msg == "staged-in-driver"
            )),
            "WebRTC driver-staged SessionClosed was lost on local close: {stashed:?}"
        );

        let _ = remote_pc.close().await;
    }

    #[test]
    fn sanitize_wire_parse_error_omits_untrusted_payload_values() {
        let token = "synthetic-secret-token";
        let payload = format!(r#"{{"type":"session.closed","reason":"{token}"}}"#);
        let err = ServerEvent::parse_wire(payload.as_bytes()).unwrap_err();
        let sanitized = sanitize_wire_parse_error(&err);
        assert!(!sanitized.contains(token), "sanitized error leaked payload token: {sanitized}");
        assert!(sanitized.contains("invalid JSON payload"), "{sanitized}");
    }
}
