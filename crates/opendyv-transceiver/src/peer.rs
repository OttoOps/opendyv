use std::collections::VecDeque;
use std::io::Cursor;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use bytes::Bytes;
use rtc::ice::mdns::MulticastDnsMode;
use rtc::interceptor::{Interceptor, Packet as InterceptorPacket, Slot, StreamInfo, TaggedPacket};
use rtc::media::Sample;
use rtc::peer_connection::configuration::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS};
use rtc::rtcp::receiver_report::ReceiverReport;
use rtc::rtcp::reception_report::ReceptionReport;
use rtc::rtcp::sender_report::SenderReport;
use rtc::rtp::codec::opus::OpusPacket;
use rtc::rtp::packetizer::Depacketizer;
use rtc::rtp_transceiver::rtp_sender::{
    RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters, RtpCodecKind,
};
use rtc::sansio::Protocol as SansIoProtocol;
use rtc::sdp::SessionDescription;
use rtc::sdp::description::common::Attribute;
use rtc::shared::error::Error as RtcSharedError;
use tokio::runtime::Handle;
use tokio::sync::{Mutex, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;
use webrtc::data_channel::{DataChannel, DataChannelEvent, RTCDataChannelInit, RTCDataChannelState};
use webrtc::media_stream::MediaStreamTrack;
use webrtc::media_stream::track_local::TrackLocal;
use webrtc::media_stream::track_local::static_sample::TrackLocalStaticSample;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    MediaEngine, PeerConnection, PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceConnectionState, RTCIceGatheringState, RTCIceServer, RTCPeerConnectionState, RTCSessionDescription,
    RTCStatsReportEntry, Registry, SettingEngineBuilder, register_default_interceptors,
};
use webrtc::rtp_transceiver::RtpSender;

use opendyv_protocol::{ClientEvent, DATACHANNEL_ID, DATACHANNEL_LABEL, ProtocolError, ServerEvent, VIDEO_TRACK_ID};

use crate::TransceiverError;

const VIDEO_PAYLOAD_TYPE: u8 = 102;
const AUDIO_PAYLOAD_TYPE: u8 = 111;
const DC_TASK_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const TRACK_TASK_STOP_TIMEOUT: Duration = Duration::from_secs(2);
const DC_CLOSE_POLL_INTERVAL: Duration = Duration::from_millis(5);
const MAX_OVERFLOW_DIAGNOSTICS: usize = 512;
const INBOUND_AUDIO_CAPACITY: usize = 128;
const MAX_INBOUND_OPUS_PACKET_BYTES: usize = 8_192;

/// Effective audio media directions negotiated by the remote SDP answer relative to the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct NegotiatedAudio {
    /// Whether the remote peer accepted inbound audio from the client (client may capture & send).
    pub send: bool,
    /// Whether the remote peer may send audio to the client (client may open playback).
    pub recv: bool,
}

impl NegotiatedAudio {
    fn to_bits(self) -> u8 {
        u8::from(self.send) | (u8::from(self.recv) << 1)
    }

    fn from_bits(bits: u8) -> Self {
        Self { send: (bits & 1) != 0, recv: (bits & 2) != 0 }
    }
}

/// Cumulative per-peer counts, sampled independently. RTP includes packets drained on clear
/// or after delivery stops. Track arrivals include unsupported audio codecs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct InboundAudioSnapshot {
    pub negotiated: NegotiatedAudio,
    pub clears: u64,
    pub remote_audio_tracks: u64,
    pub rtp_packets: u64,
    pub unsupported_codec_drops: u64,
    pub depacketization_failures: u64,
    pub oversized_drops: u64,
    pub pending_queue_drops: u64,
    pub channel_queue_drops: u64,
    pub track_clear_discards: u64,
    pub receiver_clear_discards: u64,
}

#[derive(Debug, Default)]
pub(crate) struct InboundAudioCounters {
    remote_audio_tracks: AtomicU64,
    rtp_packets: AtomicU64,
    unsupported_codec_drops: AtomicU64,
    depacketization_failures: AtomicU64,
    oversized_drops: AtomicU64,
    pending_queue_drops: AtomicU64,
    channel_queue_drops: AtomicU64,
    track_clear_discards: AtomicU64,
    receiver_clear_discards: AtomicU64,
}

impl InboundAudioCounters {
    fn snapshot(&self, negotiated: NegotiatedAudio, clears: u64) -> InboundAudioSnapshot {
        InboundAudioSnapshot {
            negotiated,
            clears,
            remote_audio_tracks: self.remote_audio_tracks.load(Ordering::Relaxed),
            rtp_packets: self.rtp_packets.load(Ordering::Relaxed),
            unsupported_codec_drops: self.unsupported_codec_drops.load(Ordering::Relaxed),
            depacketization_failures: self.depacketization_failures.load(Ordering::Relaxed),
            oversized_drops: self.oversized_drops.load(Ordering::Relaxed),
            pending_queue_drops: self.pending_queue_drops.load(Ordering::Relaxed),
            channel_queue_drops: self.channel_queue_drops.load(Ordering::Relaxed),
            track_clear_discards: self.track_clear_discards.load(Ordering::Relaxed),
            receiver_clear_discards: self.receiver_clear_discards.load(Ordering::Relaxed),
        }
    }
}

/// Local Opus write outcomes for this peer. Successful writes do not establish remote receipt.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioSendDiagnostics {
    pub enabled: bool,
    pub negotiated: NegotiatedAudio,
    pub successful_writes: u64,
    pub write_failures: u64,
    pub canceled_writes: u64,
    pub disabled_sends: u64,
    pub unaccepted_sends: u64,
    /// Number of successful local Opus writes carrying a non-zero `prev_dropped_packets` gap.
    pub gap_events: u64,
    /// Cumulative `prev_dropped_packets` signaled across successful local Opus writes.
    pub gap_packets: u64,
}

/// WebRTC outbound audio RTP and RTCP Receiver Report counters sampled from the local audio sender.
///
/// `packets_sent` and `bytes_sent` reflect local RTP transmission; `rtcp_rr_reports > 0` means
/// remote RTCP Receiver Reports arrived for this SSRC (still distinct from assistant ASR ingestion).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct AudioTransportStats {
    pub packets_sent: u64,
    pub bytes_sent: u64,
    pub retransmitted_packets_sent: u64,
    pub nack_count: u64,
    pub rtcp_rr_reports: u64,
    pub rtcp_remote_packets_lost: u64,
    pub rtcp_remote_fraction_lost: f64,
}

#[derive(Default)]
struct AudioRtcpCounters {
    /// Local outbound audio SSRC (`0` until assigned).
    target_ssrc: AtomicU32,
    rr_reports: AtomicU64,
    remote_packets_lost: AtomicU64,
    remote_fraction_lost_raw: AtomicU8,
}

impl AudioRtcpCounters {
    fn record_report(&self, report: &ReceptionReport) {
        let target = self.target_ssrc.load(Ordering::Acquire);
        if target != 0 && report.ssrc == target {
            self.remote_packets_lost.store(u64::from(report.total_lost), Ordering::Relaxed);
            self.remote_fraction_lost_raw.store(report.fraction_lost, Ordering::Relaxed);
            self.rr_reports.fetch_add(1, Ordering::Release);
        }
    }
}

/// Pass-through RTCP observer that counts actual Receiver Report and Sender Report reception
/// blocks targeting the local outbound audio SSRC, independent of RTT measurement availability.
struct AudioRtcpObserver {
    counters: Arc<AudioRtcpCounters>,
    read_queue: VecDeque<TaggedPacket>,
    write_queue: VecDeque<TaggedPacket>,
}

impl AudioRtcpObserver {
    fn new(counters: Arc<AudioRtcpCounters>) -> Self {
        Self { counters, read_queue: VecDeque::new(), write_queue: VecDeque::new() }
    }
}

impl SansIoProtocol<TaggedPacket, TaggedPacket, ()> for AudioRtcpObserver {
    type Rout = TaggedPacket;
    type Wout = TaggedPacket;
    type Eout = ();
    type Error = RtcSharedError;
    type Time = Instant;

    fn handle_read(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        if let InterceptorPacket::Rtcp(packets) = &msg.message.packet {
            for pkt in packets {
                if let Some(rr) = pkt.as_any().downcast_ref::<ReceiverReport>() {
                    for report in &rr.reports {
                        self.counters.record_report(report);
                    }
                } else if let Some(sr) = pkt.as_any().downcast_ref::<SenderReport>() {
                    for report in &sr.reports {
                        self.counters.record_report(report);
                    }
                }
            }
        }
        self.read_queue.push_back(msg);
        Ok(())
    }

    fn poll_read(&mut self) -> Option<Self::Rout> {
        self.read_queue.pop_front()
    }

    fn handle_write(&mut self, msg: TaggedPacket) -> Result<(), Self::Error> {
        self.write_queue.push_back(msg);
        Ok(())
    }

    fn poll_write(&mut self) -> Option<Self::Wout> {
        self.write_queue.pop_front()
    }
}

impl Interceptor for AudioRtcpObserver {
    fn bind_local_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_local_stream(&mut self, _info: &StreamInfo) {}
    fn bind_remote_stream(&mut self, _info: &StreamInfo) {}
    fn unbind_remote_stream(&mut self, _info: &StreamInfo) {}
}

#[derive(Default)]
struct AudioSendCounters {
    negotiated: AtomicU8,
    successful_writes: AtomicU64,
    write_failures: AtomicU64,
    canceled_writes: AtomicU64,
    disabled_sends: AtomicU64,
    unaccepted_sends: AtomicU64,
    gap_events: AtomicU64,
    gap_packets: AtomicU64,
}

impl AudioSendCounters {
    fn direction(&self) -> NegotiatedAudio {
        NegotiatedAudio::from_bits(self.negotiated.load(Ordering::Acquire))
    }
}

struct PendingAudioWrite {
    counters: Arc<AudioSendCounters>,
    finished: bool,
}

impl PendingAudioWrite {
    async fn run(mut self, write: impl Future<Output = Result<(), TransceiverError>>) -> Result<(), TransceiverError> {
        let outcome = write.await;
        self.finished = true;
        outcome
    }
}

impl Drop for PendingAudioWrite {
    fn drop(&mut self) {
        if !self.finished {
            self.counters.canceled_writes.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// One depacketized inbound Opus audio packet received on a remote WebRTC audio track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InboundAudioPacket {
    pub opus: Bytes,
    pub sequence_number: u16,
    pub timestamp: u32,
    /// Monotonic local `audio_clear` epoch observed when this packet arrived on the peer.
    /// Packets with `clear_epoch` below the active clear boundary are discarded by `InboundAudioReceiver`.
    pub clear_epoch: u64,
}

/// Bounded receiver of depacketized inbound Opus audio packets with epoch-based `audio_clear` filtering.
///
/// Coordinates a conservative flush boundary with DataChannel `audio_clear` events: because
/// WebRTC delivers DataChannel messages and RTP packets over independent queues without a shared
/// arrival tag, each audio track reader discards staged/in-flight packets and non-blockingly
/// drains all RTP packets already queued in its track channel before advancing its local epoch.
/// This guarantees no pre-clear RTP packet can acquire a post-clear epoch, at the cost of
/// conservatively flushing any RTP packet that races into the track queue before the clear drain
/// completes; packets arriving after the clear boundary is established carry the new epoch and
/// are preserved.
#[derive(Debug)]
pub struct InboundAudioReceiver {
    rx: mpsc::Receiver<InboundAudioPacket>,
    min_clear_epoch: u64,
    counters: Arc<InboundAudioCounters>,
}

impl InboundAudioReceiver {
    pub(crate) fn new(rx: mpsc::Receiver<InboundAudioPacket>, counters: Arc<InboundAudioCounters>) -> Self {
        Self { rx, min_clear_epoch: 0, counters }
    }

    /// Advances the minimum accepted `clear_epoch`, causing any older queued packets stamped
    /// before the clear boundary to be dropped while preserving packets stamped at or after the
    /// established clear boundary.
    pub fn advance_min_clear_epoch(&mut self, epoch: u64) {
        if epoch > self.min_clear_epoch {
            self.min_clear_epoch = epoch;
        }
    }

    pub fn min_clear_epoch(&self) -> u64 {
        self.min_clear_epoch
    }

    fn accepts(&self, packet: &InboundAudioPacket) -> bool {
        if packet.clear_epoch < self.min_clear_epoch {
            self.counters.receiver_clear_discards.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        true
    }

    /// Receives the next inbound Opus packet at or after `min_clear_epoch()`, skipping older cleared packets.
    pub async fn recv(&mut self) -> Option<InboundAudioPacket> {
        while let Some(pkt) = self.rx.recv().await {
            if self.accepts(&pkt) {
                return Some(pkt);
            }
        }
        None
    }

    /// Non-blockingly receives the next inbound Opus packet at or after `min_clear_epoch()`.
    pub fn try_recv(&mut self) -> Result<InboundAudioPacket, mpsc::error::TryRecvError> {
        loop {
            let pkt = self.rx.try_recv()?;
            if self.accepts(&pkt) {
                return Ok(pkt);
            }
        }
    }
}

#[derive(Debug, Clone)]
pub struct PeerConfig {
    /// None opens an ordered channel in-band with DCEP.
    pub negotiated_channel_id: Option<u16>,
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
            negotiated_channel_id: Some(DATACHANNEL_ID),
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

    fn mark_channel_closed_locally(&mut self) -> bool {
        let changed = !self.locally_closed || self.channel != ChannelLifecycle::Closed;
        self.locally_closed = true;
        self.channel = ChannelLifecycle::Closed;
        changed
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

    /// True once the underlying WebRTC media transport (`peer`/`ice`) has failed or closed.
    /// Unlike `is_terminated()`, this remains `false` after DataChannel-only closure or while
    /// local `close()` is still shutting down `pc`, keeping remote audio tracks drained until
    /// `pc.close()` actually finishes.
    fn is_media_transport_terminated(self) -> bool {
        matches!(self.peer, RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed)
            || matches!(self.ice, RTCIceConnectionState::Failed | RTCIceConnectionState::Closed)
    }
}

#[derive(Default)]
struct TrackTaskRegistry {
    closed: bool,
    audio_tx: Arc<StdMutex<Option<mpsc::Sender<InboundAudioPacket>>>>,
    tasks: Vec<JoinHandle<()>>,
}

impl TrackTaskRegistry {
    fn new(audio_tx: Option<mpsc::Sender<InboundAudioPacket>>) -> Self {
        Self { closed: false, audio_tx: Arc::new(StdMutex::new(audio_tx)), tasks: Vec::new() }
    }

    /// Stops delivering inbound audio to the application (e.g. on DataChannel-only closure) while
    /// still allowing `on_track` to register drain-only readers until media transport shutdown.
    /// Acquires `audio_tx` so in-flight nonblocking RTP enqueues serialize strictly before closure.
    fn close_sender(&mut self) {
        *self.audio_tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Marks the registry closed so no further reader tasks can be spawned (media transport ended
    /// or `close()` / `Drop` started).
    fn close_registry(&mut self) {
        self.closed = true;
        *self.audio_tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn take_tasks(&mut self) -> Vec<JoinHandle<()>> {
        std::mem::take(&mut self.tasks)
    }

    fn close_and_take_tasks(&mut self) -> Vec<JoinHandle<()>> {
        self.closed = true;
        *self.audio_tx.lock().unwrap_or_else(|e| e.into_inner()) = None;
        std::mem::take(&mut self.tasks)
    }
}

struct PeerEvents {
    audio_counters: Arc<InboundAudioCounters>,
    lifecycle: Arc<watch::Sender<PeerLifecycle>>,
    disconnected: Arc<watch::Sender<bool>>,
    gathering: Arc<watch::Sender<RTCIceGatheringState>>,
    track_tasks: Arc<StdMutex<TrackTaskRegistry>>,
    expected_opus_pt: Arc<AtomicU8>,
    audio_clear_epoch: Arc<watch::Sender<u64>>,
    enable_audio: bool,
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
        let mut next_lifecycle = *self.lifecycle.borrow();
        next_lifecycle.set_peer_state(state);
        if next_lifecycle.is_media_transport_terminated() {
            self.track_tasks.lock().unwrap_or_else(|e| e.into_inner()).close_registry();
        } else if next_lifecycle.is_terminated() {
            self.track_tasks.lock().unwrap_or_else(|e| e.into_inner()).close_sender();
        }
        self.lifecycle.send_if_modified(|s| s.set_peer_state(state));
        if next_lifecycle.is_terminated() {
            mark_disconnected(&self.disconnected);
        }
    }

    async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
        debug!("WebRTC ICE connection state: {state}");
        let mut next_lifecycle = *self.lifecycle.borrow();
        next_lifecycle.set_ice_state(state);
        if next_lifecycle.is_media_transport_terminated() {
            self.track_tasks.lock().unwrap_or_else(|e| e.into_inner()).close_registry();
        } else if next_lifecycle.is_terminated() {
            self.track_tasks.lock().unwrap_or_else(|e| e.into_inner()).close_sender();
        }
        self.lifecycle.send_if_modified(|s| s.set_ice_state(state));
        if next_lifecycle.is_terminated() {
            mark_disconnected(&self.disconnected);
        }
    }

    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        self.gathering.send_replace(state);
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        if !self.enable_audio {
            debug!("Ignoring remote WebRTC track while audio is disabled");
            return;
        }
        // Snapshot the clear epoch at the very entry of `on_track` (BEFORE awaiting `kind()` /
        // `codings()`) so an `audio_clear` arriving while WebRTC awaits track registration still
        // triggers the reader's initial clear drain for any pending first RTP packet.
        let audio_clear_epoch_rx = self.audio_clear_epoch.subscribe();
        let initial_clear_epoch = *audio_clear_epoch_rx.borrow();
        let kind = track.kind().await;
        if kind != RtpCodecKind::Audio {
            debug!("Ignoring non-audio remote WebRTC track (kind={kind:?})");
            return;
        }
        self.audio_counters.remote_audio_tracks.fetch_add(1, Ordering::Relaxed);
        let codings = track.codings().await;
        let is_opus =
            !codings.is_empty() && codings.iter().any(|c| c.codec.mime_type.eq_ignore_ascii_case(MIME_TYPE_OPUS));
        if !is_opus {
            warn!("Ignoring remote audio track with missing or unsupported codec(s): {:?}", codings);
            return;
        }

        let mut registry = self.track_tasks.lock().unwrap_or_else(|e| e.into_inner());
        registry.tasks.retain(|handle| !handle.is_finished());
        if registry.closed || self.lifecycle.borrow().is_media_transport_terminated() {
            return;
        }
        let delivery_enabled = !(self.lifecycle.borrow().is_terminated() || *self.disconnected.borrow());
        let shared_audio_tx = Arc::clone(&registry.audio_tx);
        let lifecycle_rx = self.lifecycle.subscribe();
        let disconnected_rx = self.disconnected.subscribe();
        let drop_first_pending_rtp = *self.audio_clear_epoch.borrow() > initial_clear_epoch;
        let handle = spawn_audio_track_task(
            track,
            lifecycle_rx,
            disconnected_rx,
            Arc::clone(&self.expected_opus_pt),
            audio_clear_epoch_rx,
            initial_clear_epoch,
            drop_first_pending_rtp,
            shared_audio_tx,
            Arc::clone(&self.audio_counters),
            delivery_enabled,
        );
        registry.tasks.push(handle);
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
            if !self.queue.iter().any(|e| matches!(e, ServerEvent::SessionClosed { .. })) {
                self.queue.pop_back();
                self.omitted_errors = self.omitted_errors.saturating_add(1);
                self.queue.push_back(event);
            }
        } else if self.queue.iter().any(|e| matches!(e, ServerEvent::Error { .. })) {
            self.omitted_errors = self.omitted_errors.saturating_add(1);
        } else {
            self.queue.pop_back();
            self.queue.push_back(event);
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

type CloseOutcomeReceiver = watch::Receiver<Option<Result<(), String>>>;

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
    close_driver: StdMutex<Option<CloseOutcomeReceiver>>,
    dc_task: Arc<Mutex<Option<JoinHandle<()>>>>,
    track_tasks: Arc<StdMutex<TrackTaskRegistry>>,
    closing_track_tasks: Arc<Mutex<Vec<JoinHandle<()>>>>,
    expected_opus_pt: Arc<AtomicU8>,
    audio_counters: Arc<InboundAudioCounters>,
    audio_send: Arc<AudioSendCounters>,
    audio_rtcp: Arc<AudioRtcpCounters>,
    audio_clear_epoch: Arc<watch::Sender<u64>>,
    audio_clear_epoch_atomic: Arc<AtomicU64>,
    pc_closed: Arc<AtomicBool>,
    runtime: Handle,
    inbound_events: Option<mpsc::Receiver<ServerEvent>>,
    inbound_audio: Option<InboundAudioReceiver>,
    loopback_only: bool,
}

impl Drop for TransceiverPeer {
    fn drop(&mut self) {
        let close_driver_active_or_done = {
            let slot = self.close_driver.lock().unwrap_or_else(|e| e.into_inner());
            match slot.as_ref() {
                Some(rx) => rx.borrow().is_some() || rx.has_changed().is_ok(),
                None => false,
            }
        };
        if close_driver_active_or_done {
            // Independent close task is still driving or already completed teardown.
            return;
        }
        // Close the audio sender before publishing lifecycle/disconnected closure so any
        // concurrent reader enqueue serializes strictly before closure is observed.
        let mut track_handles = self.track_tasks.lock().unwrap_or_else(|e| e.into_inner()).close_and_take_tasks();
        self.lifecycle.send_if_modified(PeerLifecycle::mark_closed);
        mark_disconnected(&self.disconnected);
        if let Ok(mut guard) = self.dc_task.try_lock()
            && let Some(handle) = guard.take()
        {
            handle.abort();
        }
        if let Ok(mut guard) = self.closing_track_tasks.try_lock() {
            track_handles.append(&mut guard);
        }
        for handle in track_handles {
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
    /// - Ordered DataChannel with an empty label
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

        let audio_rtcp = Arc::new(AudioRtcpCounters::default());
        let mut registry = Registry::new();
        registry = register_default_interceptors(registry, &mut m)?;
        registry = registry.with(Slot::from(12_500), AudioRtcpObserver::new(Arc::clone(&audio_rtcp)));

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
        let audio_counters = Arc::new(InboundAudioCounters::default());
        let (audio_tx, audio_rx) = if config.enable_audio {
            let (tx, rx) = mpsc::channel(INBOUND_AUDIO_CAPACITY);
            (Some(tx), Some(InboundAudioReceiver::new(rx, Arc::clone(&audio_counters))))
        } else {
            (None, None)
        };
        let track_tasks = Arc::new(StdMutex::new(TrackTaskRegistry::new(audio_tx)));
        let expected_opus_pt = Arc::new(AtomicU8::new(AUDIO_PAYLOAD_TYPE));
        let audio_clear_epoch = Arc::new(watch::Sender::new(0));
        let audio_clear_epoch_atomic = Arc::new(AtomicU64::new(0));
        let handler = Arc::new(PeerEvents {
            lifecycle: Arc::clone(&lifecycle),
            disconnected: Arc::clone(&disconnected),
            gathering: Arc::clone(&gathering),
            track_tasks: Arc::clone(&track_tasks),
            expected_opus_pt: Arc::clone(&expected_opus_pt),
            audio_clear_epoch: Arc::clone(&audio_clear_epoch),
            audio_counters: Arc::clone(&audio_counters),
            enable_audio: config.enable_audio,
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

        let (video, audio, dc) = match setup_media_and_channel(
            &pc,
            config.enable_audio,
            config.negotiated_channel_id,
            h264_codec,
            opus_codec,
            &audio_rtcp,
        )
        .await
        {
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
            Arc::clone(&track_tasks),
            Arc::clone(&audio_clear_epoch),
            Arc::clone(&audio_clear_epoch_atomic),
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
            close_driver: StdMutex::new(None),
            dc_task: Arc::new(Mutex::new(Some(dc_task))),
            track_tasks,
            closing_track_tasks: Arc::new(Mutex::new(Vec::new())),
            expected_opus_pt,
            audio_counters,
            audio_send: Arc::default(),
            audio_rtcp,
            audio_clear_epoch,
            audio_clear_epoch_atomic,
            pc_closed: Arc::new(AtomicBool::new(false)),
            runtime: Handle::current(),
            inbound_events: Some(rx),
            inbound_audio: audio_rx,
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
        struct RestorePayloadType<'a> {
            slot: &'a AtomicU8,
            previous: u8,
            armed: bool,
        }
        impl Drop for RestorePayloadType<'_> {
            fn drop(&mut self) {
                if self.armed {
                    self.slot.store(self.previous, Ordering::Release);
                }
            }
        }

        let sdp = if self.loopback_only { loopback_candidates_only(&sdp)? } else { sdp };
        let proposed_pt = answer_opus_payload_type(&sdp);
        let proposed_audio =
            if self.audio.is_some() { answer_negotiated_audio(&sdp) } else { NegotiatedAudio::default() };
        let answer = RTCSessionDescription::answer(sdp)?;
        let previous_pt = self.expected_opus_pt.load(Ordering::Acquire);
        let mut restore_guard =
            RestorePayloadType { slot: &self.expected_opus_pt, previous: previous_pt, armed: false };
        if let Some(pt) = proposed_pt {
            self.expected_opus_pt.store(pt, Ordering::Release);
            restore_guard.armed = true;
        }
        self.pc.set_remote_description(answer).await?;
        restore_guard.armed = false;
        self.audio_send.negotiated.store(proposed_audio.to_bits(), Ordering::Release);
        if let Some(pt) = negotiated_payload_type(&self.video.sender, MIME_TYPE_H264).await {
            self.video.payload_type.store(pt, Ordering::Relaxed);
        }
        if let Some(audio) = &self.audio
            && let Some(pt) = negotiated_payload_type(&audio.sender, MIME_TYPE_OPUS).await
        {
            audio.payload_type.store(pt, Ordering::Relaxed);
            self.expected_opus_pt.store(pt, Ordering::Release);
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

    pub fn take_audio_receiver(&mut self) -> Option<InboundAudioReceiver> {
        self.inbound_audio.take()
    }

    pub fn inbound_audio_snapshot(&self) -> InboundAudioSnapshot {
        self.audio_counters.snapshot(self.negotiated_audio(), self.audio_clear_epoch_atomic.load(Ordering::Acquire))
    }

    pub fn audio_clear_epoch(&self) -> u64 {
        *self.audio_clear_epoch.borrow()
    }

    /// Returns a watcher that advances whenever an inbound `ServerEvent::AudioClear` arrives
    /// or a local `ClientEvent::AudioClear` flush is initiated.
    pub fn audio_clear_watcher(&self) -> watch::Receiver<u64> {
        self.audio_clear_epoch.subscribe()
    }

    /// Returns a shared atomic view of the current `audio_clear` epoch so playback buffers can
    /// reject stale pre-clear decodes and flush output callbacks synchronously without waiting
    /// for an async task wakeup.
    pub fn audio_clear_epoch_atomic(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.audio_clear_epoch_atomic)
    }

    /// Advances the local `audio_clear` epoch immediately so inbound audio track readers drop
    /// pre-clear RTP packets and playback consumers flush buffered audio.
    pub fn advance_audio_clear_epoch(&self) -> u64 {
        bump_audio_clear_epoch(&self.audio_clear_epoch, &self.audio_clear_epoch_atomic)
    }

    pub fn has_audio_track(&self) -> bool {
        self.audio.is_some()
    }

    /// Returns the audio directions accepted in the remote SDP answer relative to the client.
    pub fn negotiated_audio(&self) -> NegotiatedAudio {
        self.audio_send.direction()
    }

    pub fn audio_send_diagnostics(&self) -> AudioSendDiagnostics {
        AudioSendDiagnostics {
            enabled: self.has_audio_track(),
            negotiated: self.negotiated_audio(),
            successful_writes: self.audio_send.successful_writes.load(Ordering::Relaxed),
            write_failures: self.audio_send.write_failures.load(Ordering::Relaxed),
            canceled_writes: self.audio_send.canceled_writes.load(Ordering::Relaxed),
            disabled_sends: self.audio_send.disabled_sends.load(Ordering::Relaxed),
            unaccepted_sends: self.audio_send.unaccepted_sends.load(Ordering::Relaxed),
            gap_events: self.audio_send.gap_events.load(Ordering::Relaxed),
            gap_packets: self.audio_send.gap_packets.load(Ordering::Relaxed),
        }
    }

    /// Snapshots WebRTC outbound audio RTP and RTCP Receiver Report statistics for the local audio sender.
    pub fn audio_transport_stats(&self) -> impl Future<Output = Option<AudioTransportStats>> + Send + use<> {
        let sender = self.audio.as_ref().map(|audio| (Arc::clone(&audio.sender), audio.ssrc));
        let audio_rtcp = Arc::clone(&self.audio_rtcp);
        async move {
            let (sender, ssrc) = sender?;
            let report = sender.get_stats(Instant::now()).await.ok()?;
            let mut stats = AudioTransportStats::default();
            let mut matched = false;
            for entry in report.iter() {
                if let RTCStatsReportEntry::OutboundRtp(outbound) = entry
                    && outbound.sent_rtp_stream_stats.rtp_stream_stats.ssrc == ssrc
                {
                    matched = true;
                    stats.packets_sent = outbound.sent_rtp_stream_stats.packets_sent;
                    stats.bytes_sent = outbound.sent_rtp_stream_stats.bytes_sent;
                    stats.retransmitted_packets_sent = outbound.retransmitted_packets_sent;
                    stats.nack_count = u64::from(outbound.nack_count);
                }
            }
            let rtcp_rr = audio_rtcp.rr_reports.load(Ordering::Acquire);
            if rtcp_rr > 0 {
                matched = true;
                stats.rtcp_rr_reports = rtcp_rr;
                stats.rtcp_remote_packets_lost = audio_rtcp.remote_packets_lost.load(Ordering::Relaxed);
                stats.rtcp_remote_fraction_lost =
                    f64::from(audio_rtcp.remote_fraction_lost_raw.load(Ordering::Relaxed)) / 256.0;
            }
            matched.then_some(stats)
        }
    }

    pub fn closed_watcher(&self) -> watch::Receiver<bool> {
        self.disconnected.subscribe()
    }

    pub fn send_event(&self, event: &ClientEvent) -> impl Future<Output = Result<(), TransceiverError>> + Send + use<> {
        let dc = Arc::clone(&self.dc);
        let serialized = event.to_wire_bytes().map_err(TransceiverError::from).and_then(|bytes| {
            String::from_utf8(bytes).map_err(|e| TransceiverError::InvalidAnswer(format!("non-UTF-8 JSON: {e}")))
        });
        if serialized.is_ok() && matches!(event, ClientEvent::AudioClear {}) {
            bump_audio_clear_epoch(&self.audio_clear_epoch, &self.audio_clear_epoch_atomic);
        }
        async move {
            let text = serialized?;
            dc.send_text(&text).await?;
            Ok(())
        }
    }

    /// Pushes one H.264 Annex-B encoded desktop frame onto the `"screen"` WebRTC video track.
    pub fn write_h264_frame(
        &self,
        annex_b: Bytes,
        duration: Duration,
    ) -> impl Future<Output = Result<(), TransceiverError>> + Send + use<> {
        let track = Arc::clone(&self.video.track);
        let ssrc = self.video.ssrc;
        let payload_type = self.video.payload_type.load(Ordering::Relaxed);
        let lifecycle = Arc::clone(&self.lifecycle);
        let disconnected = Arc::clone(&self.disconnected);
        async move {
            track
                .sample_writer(ssrc, payload_type)
                .write_sample(&Sample { data: annex_b, duration, ..Sample::new(Instant::now()) })
                .await
                .map_err(|_| {
                    if lifecycle.borrow().is_terminated() || *disconnected.borrow() {
                        TransceiverError::VideoSendFailed("WebRTC transport closed")
                    } else {
                        TransceiverError::VideoSendFailed("WebRTC video track write failed")
                    }
                })
        }
    }

    /// Pushes one Opus-encoded audio packet onto the outbound audio track.
    /// Disabled or unaccepted sends are counted no-ops.
    ///
    /// Maps WebRTC send errors to payload-free diagnostics so `webrtc`'s channel-send `Debug`
    /// error formatting can never leak encoded microphone audio payloads into logs.
    pub fn write_opus_frame(
        &self,
        opus_packet: Bytes,
        duration: Duration,
    ) -> impl Future<Output = Result<(), TransceiverError>> + Send + use<> {
        self.write_opus_frame_with_gap(opus_packet, duration, 0)
    }

    pub(crate) fn write_opus_frame_with_gap(
        &self,
        opus_packet: Bytes,
        duration: Duration,
        prev_dropped_packets: u16,
    ) -> impl Future<Output = Result<(), TransceiverError>> + Send + use<> {
        let audio = self
            .audio
            .as_ref()
            .map(|audio| (Arc::clone(&audio.track), audio.ssrc, audio.payload_type.load(Ordering::Relaxed)));
        let lifecycle = Arc::clone(&self.lifecycle);
        let disconnected = Arc::clone(&self.disconnected);
        let counters = Arc::clone(&self.audio_send);
        let pending = PendingAudioWrite { counters: Arc::clone(&counters), finished: false };
        pending.run(async move {
            let closed = || lifecycle.borrow().is_terminated() || *disconnected.borrow();
            if closed() {
                counters.write_failures.fetch_add(1, Ordering::Relaxed);
                return Err(TransceiverError::AudioSendFailed("WebRTC transport closed"));
            }
            let Some((track, ssrc, payload_type)) = audio else {
                counters.disabled_sends.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            };
            if !counters.direction().send {
                counters.unaccepted_sends.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }
            if opus_packet.is_empty() {
                counters.write_failures.fetch_add(1, Ordering::Relaxed);
                return Err(TransceiverError::AudioSendFailed("empty Opus packet"));
            }
            if prev_dropped_packets > 0 && duration > Duration::from_millis(120) {
                counters.write_failures.fetch_add(1, Ordering::Relaxed);
                return Err(TransceiverError::AudioSendFailed("invalid Opus frame duration"));
            }
            track
                .sample_writer(ssrc, payload_type)
                .write_sample(&Sample {
                    data: opus_packet,
                    duration,
                    prev_dropped_packets,
                    ..Sample::new(Instant::now())
                })
                .await
                .map_err(|_| {
                    counters.write_failures.fetch_add(1, Ordering::Relaxed);
                    if closed() {
                        TransceiverError::AudioSendFailed("WebRTC transport closed")
                    } else {
                        TransceiverError::AudioSendFailed("WebRTC audio track write failed")
                    }
                })?;
            counters.successful_writes.fetch_add(1, Ordering::Relaxed);
            if prev_dropped_packets > 0 {
                counters.gap_events.fetch_add(1, Ordering::Relaxed);
                counters.gap_packets.fetch_add(u64::from(prev_dropped_packets), Ordering::Relaxed);
            }
            Ok(())
        })
    }

    pub async fn close(&self) -> Result<(), TransceiverError> {
        // Close the audio sender BEFORE announcing closure on `lifecycle`/`disconnected` so any
        // concurrent reader enqueue serializes strictly before consumers observe closure, while
        // keeping remote audio drain tasks alive until `pc.close()` actually finishes, and drive
        // the entire shutdown in one independently owned task so cancelling `close().await` can
        // neither leave `pc` running without readers nor detach unjoined reader tasks.
        self.track_tasks.lock().unwrap_or_else(|e| e.into_inner()).close_sender();
        self.lifecycle.send_if_modified(PeerLifecycle::mark_channel_closed_locally);
        mark_disconnected(&self.disconnected);

        let mut done_rx = {
            let mut slot = self.close_driver.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = slot.as_ref().filter(|rx| rx.borrow().is_some() || rx.has_changed().is_ok()) {
                existing.clone()
            } else {
                let (done_tx, done_rx) = watch::channel(None);
                *slot = Some(done_rx.clone());

                let lifecycle = Arc::clone(&self.lifecycle);
                let disconnected = Arc::clone(&self.disconnected);
                let dc_task = Arc::clone(&self.dc_task);
                let track_tasks = Arc::clone(&self.track_tasks);
                let closing_track_tasks = Arc::clone(&self.closing_track_tasks);
                let dc = Arc::clone(&self.dc);
                let pc = Arc::clone(&self.pc);
                let pc_closed = Arc::clone(&self.pc_closed);

                self.runtime.spawn(async move {
                    // 1. Stop `dc_task` BEFORE closing `dc`/`pc` so its bounded diagnostic drain
                    //    can read any diagnostics still staged in WebRTC's driver queue.
                    let mut guard = dc_task.lock().await;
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

                    // 2. Shut down the WebRTC transport while audio readers continue draining RTP.
                    let _ = dc.close().await;
                    let pc_res = pc.close().await;
                    if pc_res.is_ok() {
                        pc_closed.store(true, Ordering::Release);
                    }

                    // 3. Now that `pc.close()` has finished, mark media transport terminated and
                    //    deterministically join every audio reader task.
                    lifecycle.send_if_modified(PeerLifecycle::mark_closed);
                    mark_disconnected(&disconnected);
                    track_tasks.lock().unwrap_or_else(|e| e.into_inner()).close_registry();

                    let mut closing_tasks = closing_track_tasks.lock().await;
                    closing_tasks.extend(track_tasks.lock().unwrap_or_else(|e| e.into_inner()).take_tasks());
                    while let Some(handle) = closing_tasks.last_mut() {
                        if tokio::time::timeout(TRACK_TASK_STOP_TIMEOUT, &mut *handle).await.is_err() {
                            handle.abort();
                            let _ = handle.await;
                        }
                        closing_tasks.pop();
                    }
                    drop(closing_tasks);

                    let outcome = pc_res.map_err(|err| err.to_string());
                    done_tx.send_replace(Some(outcome));
                });

                done_rx
            }
        };

        let _ = done_rx.wait_for(|res| res.is_some()).await;
        let outcome = done_rx.borrow().clone();
        match outcome {
            Some(Ok(())) => Ok(()),
            Some(Err(msg)) => Err(TransceiverError::ConnectionFailed(msg)),
            None => Err(TransceiverError::ConnectionFailed(
                "peer close driver interrupted before completing shutdown".into(),
            )),
        }
    }
}

async fn setup_media_and_channel(
    pc: &Arc<dyn PeerConnection>,
    enable_audio: bool,
    negotiated_channel_id: Option<u16>,
    h264_codec: RTCRtpCodec,
    opus_codec: RTCRtpCodec,
    audio_rtcp: &AudioRtcpCounters,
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
        while audio_ssrc == video_ssrc || audio_ssrc == 0 {
            audio_ssrc = random_ssrc();
        }
        audio_rtcp.target_ssrc.store(audio_ssrc, Ordering::Release);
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

    let dc_init = RTCDataChannelInit { ordered: true, negotiated: negotiated_channel_id, ..Default::default() };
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
        ProtocolError::BootstrapTooLarge { size } => {
            format!("bootstrap session payload exceeds 8 MiB limit ({size} bytes)")
        }
        ProtocolError::OfferTooLarge { size } => format!("offer payload exceeds 10 MiB limit ({size} bytes)"),
        ProtocolError::InvalidWire(diagnostic) => diagnostic.to_string(),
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

fn bump_audio_clear_epoch(watch_tx: &watch::Sender<u64>, atomic: &AtomicU64) -> u64 {
    let mut next = 0;
    watch_tx.send_modify(|epoch| {
        *epoch = epoch.saturating_add(1);
        next = *epoch;
        atomic.store(next, Ordering::Release);
    });
    next
}

#[allow(clippy::too_many_arguments)]
fn spawn_data_channel_task(
    dc: Arc<dyn DataChannel>,
    lifecycle: Arc<watch::Sender<PeerLifecycle>>,
    disconnected: Arc<watch::Sender<bool>>,
    track_tasks: Arc<StdMutex<TrackTaskRegistry>>,
    audio_clear_epoch: Arc<watch::Sender<u64>>,
    audio_clear_epoch_atomic: Arc<AtomicU64>,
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
                    info!("Skydive WebRTC DataChannel (id={}) opened", dc.id());
                    lifecycle.send_if_modified(PeerLifecycle::mark_channel_open);
                }
                DataChannelEvent::OnMessage(msg) => match ServerEvent::parse_wire(&msg.data) {
                    Ok(ev) => {
                        if matches!(ev, ServerEvent::AudioClear {}) {
                            bump_audio_clear_epoch(&audio_clear_epoch, &audio_clear_epoch_atomic);
                        }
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
                                                track_tasks.lock().unwrap_or_else(|e| e.into_inner()).close_sender();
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
                    info!("Skydive WebRTC DataChannel (id={}) closed", dc.id());
                    track_tasks.lock().unwrap_or_else(|e| e.into_inner()).close_sender();
                    lifecycle.send_if_modified(PeerLifecycle::mark_channel_closed);
                    mark_disconnected(&disconnected);
                    break;
                }
                DataChannelEvent::OnError => {
                    warn!("Skydive WebRTC DataChannel (id={}) reported an error", dc.id());
                }
                _ => {}
            }
        }
        track_tasks.lock().unwrap_or_else(|e| e.into_inner()).close_sender();
        lifecycle.send_if_modified(PeerLifecycle::mark_channel_closed);
        mark_disconnected(&disconnected);
    })
}

struct PendingRtpPacket {
    packet: rtc::rtp::packet::Packet,
    clear_epoch: u64,
}

struct InFlightCodecLookup {
    packet: rtc::rtp::packet::Packet,
    clear_epoch: u64,
    fut: std::pin::Pin<Box<dyn std::future::Future<Output = Option<RTCRtpCodec>> + Send>>,
}

/// Enqueues a depacketized inbound audio frame while holding `shared_audio_tx`, serializing
/// the final nonblocking send strictly with `TrackTaskRegistry::close_sender()` /
/// `close_registry()` and closure publication.
fn try_send_inbound_audio(
    shared_audio_tx: &StdMutex<Option<mpsc::Sender<InboundAudioPacket>>>,
    lifecycle_rx: &watch::Receiver<PeerLifecycle>,
    disconnected_rx: &watch::Receiver<bool>,
    counters: &InboundAudioCounters,
    inbound: InboundAudioPacket,
) -> bool {
    let mut guard = shared_audio_tx.lock().unwrap_or_else(|e| e.into_inner());
    if lifecycle_rx.borrow().is_terminated() || *disconnected_rx.borrow() {
        *guard = None;
        return false;
    }
    let Some(tx) = guard.as_ref() else {
        return false;
    };
    match tx.try_send(inbound) {
        Ok(()) => true,
        Err(mpsc::error::TrySendError::Full(_)) => {
            counters.channel_queue_drops.fetch_add(1, Ordering::Relaxed);
            true
        }
        Err(mpsc::error::TrySendError::Closed(_)) => {
            *guard = None;
            false
        }
    }
}

/// Polls `track.poll()` once without waiting, returning `Some(event)` when an event is already
/// queued in WebRTC's track channel or `None` when the queue is currently empty.
fn try_poll_track_once(track: &Arc<dyn TrackRemote>) -> Option<Option<TrackRemoteEvent>> {
    use std::task::{Context, Poll, Waker};

    let waker = Waker::noop();
    let mut cx = Context::from_waker(waker);
    let mut fut = track.poll();
    match fut.as_mut().poll(&mut cx) {
        Poll::Ready(event) => Some(event),
        Poll::Pending => None,
    }
}

#[allow(clippy::too_many_arguments)]
fn spawn_audio_track_task(
    track: Arc<dyn TrackRemote>,
    mut lifecycle_rx: watch::Receiver<PeerLifecycle>,
    mut disconnected_rx: watch::Receiver<bool>,
    expected_opus_pt: Arc<AtomicU8>,
    mut audio_clear_epoch_rx: watch::Receiver<u64>,
    initial_clear_epoch: u64,
    mut drop_first_pending_rtp: bool,
    shared_audio_tx: Arc<StdMutex<Option<mpsc::Sender<InboundAudioPacket>>>>,
    counters: Arc<InboundAudioCounters>,
    mut delivery_enabled: bool,
) -> JoinHandle<()> {
    tokio::spawn(async move {
        let mut depacketizer = OpusPacket;
        let mut pending_rtp: VecDeque<PendingRtpPacket> = VecDeque::new();
        let mut in_flight: Option<InFlightCodecLookup> = None;
        // Initialize from the epoch snapshotted synchronously in `on_track` before `tokio::spawn`
        // so any clear arriving before this task's first poll still drains pre-clear queued RTP.
        let mut local_clear_epoch = initial_clear_epoch;

        loop {
            if lifecycle_rx.borrow().is_media_transport_terminated() {
                break;
            }
            if delivery_enabled
                && (lifecycle_rx.borrow().is_terminated()
                    || *disconnected_rx.borrow()
                    || shared_audio_tx
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_ref()
                        .is_none_or(mpsc::Sender::is_closed))
            {
                // Close application audio delivery immediately on DataChannel closure or receiver
                // drop while keeping the track drained until the WebRTC media transport closes so
                // the driver's bounded event queue does not overflow and log raw RTP payloads.
                delivery_enabled = false;
                pending_rtp.clear();
                in_flight = None;
            }

            // Coordinate the `audio_clear` boundary at RTP ingress: before advancing
            // `local_clear_epoch`, drop all pre-clear staged/in-flight packets and non-blockingly
            // drain every RTP packet already queued in WebRTC's track channel so queued pre-clear
            // RTP can never acquire the post-clear epoch.
            let target_clear_epoch = *audio_clear_epoch_rx.borrow_and_update();
            if target_clear_epoch > local_clear_epoch {
                let staged = pending_rtp.len() + usize::from(in_flight.is_some());
                counters.track_clear_discards.fetch_add(staged as u64, Ordering::Relaxed);
                pending_rtp.clear();
                in_flight = None;
                let mut drained_rtp = false;
                for _ in 0..512 {
                    match try_poll_track_once(&track) {
                        Some(Some(TrackRemoteEvent::OnEnded)) | Some(None) => return,
                        Some(Some(TrackRemoteEvent::OnRtpPacket(_))) => {
                            counters.rtp_packets.fetch_add(1, Ordering::Relaxed);
                            counters.track_clear_discards.fetch_add(1, Ordering::Relaxed);
                            drained_rtp = true;
                        }
                        Some(Some(_)) => {}
                        None => break,
                    }
                }
                if drained_rtp {
                    drop_first_pending_rtp = false;
                }
                local_clear_epoch = target_clear_epoch;
            }

            if delivery_enabled && in_flight.is_none() {
                while let Some(next) = pending_rtp.pop_front() {
                    let expected_pt = expected_opus_pt.load(Ordering::Acquire);
                    if next.packet.header.payload_type != expected_pt {
                        counters.unsupported_codec_drops.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    let track_for_codec = Arc::clone(&track);
                    let ssrc = next.packet.header.ssrc;
                    in_flight = Some(InFlightCodecLookup {
                        packet: next.packet,
                        clear_epoch: next.clear_epoch,
                        fut: Box::pin(async move { track_for_codec.codec(ssrc).await }),
                    });
                    break;
                }
            }

            enum AudioSelectOutcome {
                Stop,
                DisableDelivery,
                ClearBoundary,
                CodecResolved(Option<RTCRtpCodec>),
                TrackEvent(Option<TrackRemoteEvent>),
            }

            let wait_for_dc_close = delivery_enabled;
            let has_in_flight = in_flight.is_some();
            let outcome = tokio::select! {
                biased;
                res = lifecycle_rx.wait_for(|s| {
                    s.is_media_transport_terminated() || (wait_for_dc_close && s.is_terminated())
                }) => {
                    match res {
                        Ok(state) if !state.is_media_transport_terminated() => AudioSelectOutcome::DisableDelivery,
                        _ => AudioSelectOutcome::Stop,
                    }
                }
                _ = disconnected_rx.wait_for(|closed| *closed), if wait_for_dc_close => {
                    AudioSelectOutcome::DisableDelivery
                }
                Ok(_) = audio_clear_epoch_rx.wait_for(|&epoch| epoch > local_clear_epoch) => {
                    AudioSelectOutcome::ClearBoundary
                }
                codec = async { (&mut in_flight.as_mut().expect("guarded by has_in_flight").fut).await }, if has_in_flight => {
                    AudioSelectOutcome::CodecResolved(codec)
                }
                event = track.poll() => {
                    AudioSelectOutcome::TrackEvent(event)
                }
            };

            match outcome {
                AudioSelectOutcome::Stop => break,
                AudioSelectOutcome::DisableDelivery => {
                    delivery_enabled = false;
                    pending_rtp.clear();
                    in_flight = None;
                }
                AudioSelectOutcome::ClearBoundary => {
                    // Handled immediately at the top of the loop before any new packet is stamped
                    // or delivered.
                    continue;
                }
                AudioSelectOutcome::CodecResolved(codec) => {
                    let completed = in_flight.take().expect("guarded by has_in_flight");
                    if !delivery_enabled {
                        continue;
                    }
                    if completed.clear_epoch < local_clear_epoch {
                        counters.track_clear_discards.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if !codec.is_some_and(|c| c.mime_type.eq_ignore_ascii_case(MIME_TYPE_OPUS)) {
                        counters.unsupported_codec_drops.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    if completed.packet.payload.len() > MAX_INBOUND_OPUS_PACKET_BYTES {
                        counters.oversized_drops.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }
                    match depacketizer.depacketize(&completed.packet.payload) {
                        Ok(opus) => {
                            let inbound = InboundAudioPacket {
                                opus,
                                sequence_number: completed.packet.header.sequence_number,
                                timestamp: completed.packet.header.timestamp,
                                clear_epoch: completed.clear_epoch,
                            };
                            if !try_send_inbound_audio(
                                &shared_audio_tx,
                                &lifecycle_rx,
                                &disconnected_rx,
                                &counters,
                                inbound,
                            ) {
                                delivery_enabled = false;
                                pending_rtp.clear();
                            }
                        }
                        Err(_) => {
                            counters.depacketization_failures.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
                AudioSelectOutcome::TrackEvent(event) => {
                    let Some(event) = event else {
                        break;
                    };
                    match event {
                        TrackRemoteEvent::OnRtpPacket(pkt) => {
                            counters.rtp_packets.fetch_add(1, Ordering::Relaxed);
                            if drop_first_pending_rtp {
                                counters.track_clear_discards.fetch_add(1, Ordering::Relaxed);
                                // `audio_clear` occurred during `on_track` before WebRTC moved the
                                // triggering pre-clear first RTP packet into the track channel;
                                // drop that stale triggering packet once.
                                drop_first_pending_rtp = false;
                                continue;
                            }
                            if !delivery_enabled {
                                continue;
                            }
                            if pending_rtp.len() >= INBOUND_AUDIO_CAPACITY {
                                pending_rtp.pop_front();
                                counters.pending_queue_drops.fetch_add(1, Ordering::Relaxed);
                            }
                            pending_rtp.push_back(PendingRtpPacket { packet: pkt, clear_epoch: local_clear_epoch });
                        }
                        TrackRemoteEvent::OnEnded => {
                            debug!("Remote Opus audio track ended");
                            break;
                        }
                        _ => {}
                    }
                }
            }
        }
    })
}

fn sdp_direction(attrs: &[Attribute]) -> Option<&'static str> {
    for attr in attrs {
        if attr.key.eq_ignore_ascii_case("sendrecv") {
            return Some("sendrecv");
        }
        if attr.key.eq_ignore_ascii_case("sendonly") {
            return Some("sendonly");
        }
        if attr.key.eq_ignore_ascii_case("recvonly") {
            return Some("recvonly");
        }
        if attr.key.eq_ignore_ascii_case("inactive") {
            return Some("inactive");
        }
    }
    None
}

fn answer_negotiated_audio(sdp: &str) -> NegotiatedAudio {
    let Ok(parsed) = SessionDescription::unmarshal(&mut Cursor::new(sdp.as_bytes())) else {
        return NegotiatedAudio::default();
    };
    let session_dir = sdp_direction(&parsed.attributes);
    let mut negotiated = NegotiatedAudio::default();
    for media in &parsed.media_descriptions {
        if !media.media_name.media.eq_ignore_ascii_case("audio") || media.media_name.port.value == 0 {
            continue;
        }
        // RFC 4566 / 3264: direction in the remote answer is from the answerer's perspective.
        match sdp_direction(&media.attributes).or(session_dir).unwrap_or("sendrecv") {
            "sendrecv" => {
                negotiated.send = true;
                negotiated.recv = true;
            }
            "recvonly" => {
                // Answerer only receives -> client may send mic audio.
                negotiated.send = true;
            }
            "sendonly" => {
                // Answerer only sends -> client may receive remote audio.
                negotiated.recv = true;
            }
            _ => {}
        }
    }
    negotiated
}

fn answer_opus_payload_type(sdp: &str) -> Option<u8> {
    let parsed = SessionDescription::unmarshal(&mut Cursor::new(sdp.as_bytes())).ok()?;
    for media in &parsed.media_descriptions {
        if !media.media_name.media.eq_ignore_ascii_case("audio") {
            continue;
        }
        for attr in &media.attributes {
            if !attr.key.eq_ignore_ascii_case("rtpmap") {
                continue;
            }
            let Some(val) = attr.value.as_deref() else {
                continue;
            };
            let mut parts = val.split_whitespace();
            let Some(pt_str) = parts.next() else {
                continue;
            };
            let Some(codec_spec) = parts.next() else {
                continue;
            };
            if codec_spec.split('/').next().is_some_and(|name| name.eq_ignore_ascii_case("opus"))
                && let Ok(pt) = pt_str.parse::<u8>()
            {
                return Some(pt);
            }
        }
    }
    None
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
        let track_tasks = Arc::new(StdMutex::new(TrackTaskRegistry::default()));
        let events = PeerEvents {
            audio_counters: Arc::default(),
            lifecycle: Arc::clone(&lifecycle),
            disconnected: Arc::clone(&disconnected),
            gathering: Arc::clone(&gathering),
            track_tasks,
            expected_opus_pt: Arc::new(AtomicU8::new(AUDIO_PAYLOAD_TYPE)),
            audio_clear_epoch: Arc::new(watch::Sender::new(0)),
            enable_audio: true,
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
                    audio_counters: Arc::default(),
                    lifecycle: Arc::clone(&remote_lifecycle),
                    disconnected: Arc::clone(&remote_disconnected),
                    gathering: Arc::clone(&remote_gathering),
                    track_tasks: Arc::new(StdMutex::new(TrackTaskRegistry::default())),
                    expected_opus_pt: Arc::new(AtomicU8::new(AUDIO_PAYLOAD_TYPE)),
                    audio_clear_epoch: Arc::new(watch::Sender::new(0)),
                    enable_audio: false,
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
        assert!(matches!(drained.first(), Some(ServerEvent::Error { code: Some(code), .. }) if code == "e0"));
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

    #[test]
    fn repeated_closes_preserve_the_first_overflow_error() {
        let mut overflow = OverflowDiagnostics::default();
        for _ in 0..MAX_OVERFLOW_DIAGNOSTICS {
            overflow.push(ServerEvent::SessionClosed { reason: None, message: None });
        }
        overflow.push(ServerEvent::Error { code: Some("first".into()), message: None });
        overflow.push(ServerEvent::SessionClosed { reason: None, message: None });
        overflow.push(ServerEvent::Error { code: Some("later".into()), message: None });
        let first_error =
            std::iter::from_fn(|| overflow.pop_front()).find(|ev| matches!(ev, ServerEvent::Error { .. }));
        assert!(matches!(first_error, Some(ServerEvent::Error { code: Some(code), .. }) if code == "first"));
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

    #[tokio::test]
    async fn rejected_batch_does_not_deliver_partial_commands_or_block_the_next_message() {
        let (client, mut events, remote_pc, remote_dc) = connect_loopback_pair().await;
        let rejected = r#"{"type":"computer.commands","batch_seq":1,"updates":[
            {"command_id":"a","op":"ready","command":{"type":"click"}},
            {"command_id":"b","op":"delta","field":"points","append":"10,20"}
        ]}"#;
        let valid = r#"{"type":"computer.commands","batch_seq":2,"updates":[
            {"command_id":"c","op":"delta","field":"points","append":["10,20"]},
            {"command_id":"c","op":"ready","command":{"type":"computer.ink","tool":"text1","points":["10,20"],"text":"test"}}
        ]}"#;
        remote_dc.send_text(rejected).await.unwrap();
        remote_dc.send_text(valid).await.unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), events.recv()).await.unwrap().unwrap();
        let ServerEvent::ComputerCommands { batch_seq: Some(2), updates } = event else {
            panic!("expected second batch")
        };
        assert_eq!(updates.len(), 2);
        assert_eq!(updates[1].command.as_ref().unwrap().ink.as_ref().unwrap().text.as_deref(), Some("test"));
        assert!(!*client.closed_watcher().borrow());
        client.close().await.unwrap();
        let _ = remote_pc.close().await;
    }

    #[test]
    fn sanitize_wire_parse_error_omits_untrusted_payload_values() {
        for (payload, event, path, category) in [
            (r#"{"type":"session.closed","reason":"private-token"}"#, "session.closed", "reason", "Data"),
            (
                r#"{"type":"telemetry.frame","frame_id":{"private-key":"private-token"}}"#,
                "telemetry.frame",
                "frame_id",
                "Data",
            ),
            (
                r#"{"type":"computer.commands","updates":[{"op":"delta","field":4,"append":"private-text"}]}"#,
                "computer.commands",
                "updates[].field",
                "Data",
            ),
            (
                r#"{"type":"computer.commands","updates":[{"op":"delta","input_video_capture_ntp_ms":"private-token","append":"ok"}]}"#,
                "computer.commands",
                "updates[].input_video_capture_ntp_ms",
                "Data",
            ),
            (r#"{"type":"private-type","private-key":"private-text"}"#, "unknown", "type", "Data"),
            (
                r#"{"type":"computer.commands","updates":[{"op":"delta","field":"private-field","append":["12345,67890"]}]}"#,
                "computer.commands",
                "updates[].append",
                "Data",
            ),
            (
                r#"{"updates":[{"op":"ready","command":{"type":"computer.ink","tool":"pen","points":["private,0"],"text":"private-text"}}],"type":"computer.commands"}"#,
                "computer.commands",
                "updates[].command.points",
                "Data",
            ),
            (
                r#"{"type":"computer.commands","updates":[{"op":"ready","command":{"type":"ink","ink":{"tool":"pen","gesture":"stroke","points":[false]}}}]}"#,
                "computer.commands",
                "updates[].command.ink.points",
                "Data",
            ),
            (r#"{"type":"error","message":"private-text"#, "error", "message", "Eof"),
            (r#"{"type":"session.closed","private-key":!}"#, "session.closed", "unknown", "Syntax"),
            (r#"{"type":"private-type","private-key":[{"private-key":"private-token"}"#, "unknown", "unknown", "Eof"),
        ] {
            let err = ServerEvent::parse_wire(payload.as_bytes()).unwrap_err();
            let sanitized = sanitize_wire_parse_error(&err);
            assert_eq!(sanitized, format!("invalid JSON payload (event={event}, path={path}, category={category})"));
            assert!(sanitized.len() < 128);
            assert!(!format!("{err:?} {err} {sanitized}").contains("private"));
        }
        let payload = vec![b'!'; opendyv_protocol::MAX_EVENT_BYTES + 1];
        let err = ServerEvent::parse_wire(&payload).unwrap_err();
        assert!(matches!(err, ProtocolError::EventTooLarge { .. }));
        assert_eq!(sanitize_wire_parse_error(&err), "event exceeds maximum 64 KiB wire limit (65537 bytes)");
        assert_eq!(
            sanitize_wire_parse_error(&ProtocolError::BootstrapTooLarge {
                size: opendyv_protocol::MAX_BOOTSTRAP_BYTES + 1,
            }),
            format!(
                "bootstrap session payload exceeds 8 MiB limit ({} bytes)",
                opendyv_protocol::MAX_BOOTSTRAP_BYTES + 1
            )
        );
        assert_eq!(
            sanitize_wire_parse_error(&ProtocolError::OfferTooLarge { size: opendyv_protocol::MAX_OFFER_BYTES + 1 }),
            format!("offer payload exceeds 10 MiB limit ({} bytes)", opendyv_protocol::MAX_OFFER_BYTES + 1)
        );
    }

    struct MockRemoteTrack {
        kind: RtpCodecKind,
        codings: Vec<RTCRtpEncodingParameters>,
        rx: Mutex<mpsc::Receiver<TrackRemoteEvent>>,
        codec_gate: Mutex<Option<(tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>)>>,
    }

    const MOCK_AUDIO_SSRC: u32 = 42;

    impl MockRemoteTrack {
        fn new(kind: RtpCodecKind, mime_type: Option<&str>, rx: mpsc::Receiver<TrackRemoteEvent>) -> Arc<Self> {
            let codings = mime_type
                .map(|mime| {
                    vec![RTCRtpEncodingParameters {
                        rtp_coding_parameters: RTCRtpCodingParameters {
                            ssrc: Some(MOCK_AUDIO_SSRC),
                            ..Default::default()
                        },
                        codec: RTCRtpCodec {
                            mime_type: mime.to_owned(),
                            clock_rate: 48_000,
                            channels: 2,
                            ..Default::default()
                        },
                        ..Default::default()
                    }]
                })
                .unwrap_or_default();
            Arc::new(Self { kind, codings, rx: Mutex::new(rx), codec_gate: Mutex::new(None) })
        }
    }

    #[async_trait]
    impl webrtc::media_stream::Track for MockRemoteTrack {
        async fn stream_id(&self) -> rtc::media_stream::MediaStreamId {
            "mock-stream".to_owned()
        }
        async fn track_id(&self) -> rtc::media_stream::MediaStreamTrackId {
            "mock-audio".to_owned()
        }
        async fn label(&self) -> String {
            "mock-audio".to_owned()
        }
        async fn kind(&self) -> RtpCodecKind {
            self.kind
        }
        async fn rid(&self, _ssrc: rtc::rtp_transceiver::SSRC) -> Option<rtc::rtp_transceiver::RtpStreamId> {
            None
        }
        async fn codec(&self, ssrc: rtc::rtp_transceiver::SSRC) -> Option<RTCRtpCodec> {
            if let Some((entered_tx, release_rx)) = self.codec_gate.lock().await.take() {
                let _ = entered_tx.send(());
                let _ = release_rx.await;
            }
            self.codings.iter().find(|c| c.rtp_coding_parameters.ssrc == Some(ssrc)).map(|c| c.codec.clone())
        }
        async fn ssrcs(&self) -> Vec<rtc::rtp_transceiver::SSRC> {
            vec![]
        }
        async fn enabled(&self) -> bool {
            true
        }
        async fn set_enabled(&self, _enabled: bool) {}
        async fn muted(&self) -> bool {
            false
        }
        async fn set_muted(&self, _muted: bool) {}
        async fn ready_state(&self) -> rtc::media_stream::MediaStreamTrackState {
            rtc::media_stream::MediaStreamTrackState::Live
        }
        async fn stop(&self) {}
        async fn get_capabilities(&self) -> rtc::media_stream::MediaTrackCapabilities {
            Default::default()
        }
        async fn get_constraints(&self) -> rtc::media_stream::MediaTrackConstraints {
            Default::default()
        }
        async fn get_settings(&self) -> rtc::media_stream::MediaTrackSettings {
            Default::default()
        }
        async fn apply_constraints(&self, _constraints: Option<rtc::media_stream::MediaTrackConstraints>) {}
        async fn codings(&self) -> Vec<RTCRtpEncodingParameters> {
            self.codings.clone()
        }
        async fn add_coding(&self, _coding: RTCRtpEncodingParameters) {}
    }

    #[async_trait]
    impl TrackRemote for MockRemoteTrack {
        async fn write_rtcp(&self, _packets: Vec<Box<dyn rtc::rtcp::Packet>>) -> webrtc::error::Result<()> {
            Ok(())
        }

        async fn poll(&self) -> Option<TrackRemoteEvent> {
            self.rx.lock().await.recv().await
        }
    }

    fn rtp_packet_with_ssrc(
        seq: u16,
        ts: u32,
        payload_type: u8,
        ssrc: u32,
        payload: Bytes,
    ) -> rtc::rtp::packet::Packet {
        rtc::rtp::packet::Packet {
            header: rtc::rtp::header::Header {
                sequence_number: seq,
                timestamp: ts,
                payload_type,
                ssrc,
                ..Default::default()
            },
            payload,
        }
    }

    fn rtp_packet(seq: u16, ts: u32, payload_type: u8, payload: Bytes) -> rtc::rtp::packet::Packet {
        rtp_packet_with_ssrc(seq, ts, payload_type, MOCK_AUDIO_SSRC, payload)
    }

    #[test]
    fn answer_opus_payload_type_extracts_negotiated_audio_pt() {
        let sdp = "v=0\r\no=- 1 1 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=rtpmap:102 H264/90000\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 109 101\r\na=rtpmap:109 opus/48000/2\r\na=rtpmap:101 telephone-event/8000\r\n";
        assert_eq!(answer_opus_payload_type(sdp), Some(109));
        assert_eq!(answer_opus_payload_type("invalid"), None);
    }

    #[tokio::test]
    async fn audio_disabled_peer_omits_audio_track_and_receiver() {
        let mut peer =
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: false, ..PeerConfig::default() })
                .await
                .unwrap();
        assert!(!peer.has_audio_track());
        assert_eq!(peer.inbound_audio_snapshot(), InboundAudioSnapshot::default());
        assert!(peer.take_audio_receiver().is_none());
        let sdp = peer.create_offer_sdp(Duration::from_secs(2)).await.unwrap();
        assert!(!sdp.contains("m=audio"), "{sdp}");
        peer.close().await.unwrap();
    }

    #[tokio::test]
    async fn on_track_filters_non_opus_tracks_and_invalid_payloads() {
        let lifecycle = Arc::new(watch::Sender::new(PeerLifecycle::default()));
        let disconnected = Arc::new(watch::Sender::new(false));
        let gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let (audio_tx, mut audio_rx) = mpsc::channel(INBOUND_AUDIO_CAPACITY);
        let track_tasks = Arc::new(StdMutex::new(TrackTaskRegistry::new(Some(audio_tx))));
        let expected_opus_pt = Arc::new(AtomicU8::new(AUDIO_PAYLOAD_TYPE));
        let events = PeerEvents {
            audio_counters: Arc::default(),
            lifecycle: Arc::clone(&lifecycle),
            disconnected: Arc::clone(&disconnected),
            gathering: Arc::clone(&gathering),
            track_tasks: Arc::clone(&track_tasks),
            expected_opus_pt: Arc::clone(&expected_opus_pt),
            audio_clear_epoch: Arc::new(watch::Sender::new(0)),
            enable_audio: true,
        };

        // Video, non-Opus audio, and unknown/empty-coding tracks must be ignored without spawning reader tasks.
        let (_v_tx, v_rx) = mpsc::channel(4);
        events.on_track(MockRemoteTrack::new(RtpCodecKind::Video, Some(MIME_TYPE_H264), v_rx)).await;
        let (_pcmu_tx, pcmu_rx) = mpsc::channel(4);
        events.on_track(MockRemoteTrack::new(RtpCodecKind::Audio, Some("audio/PCMU"), pcmu_rx)).await;
        let (_empty_tx, empty_rx) = mpsc::channel(4);
        events.on_track(MockRemoteTrack::new(RtpCodecKind::Audio, None, empty_rx)).await;
        assert!(track_tasks.lock().unwrap().tasks.is_empty());

        // Valid Opus audio track filters empty, oversized, and wrong-payload-type packets.
        let (opus_tx, opus_rx) = mpsc::channel(8);
        let opus_track = MockRemoteTrack::new(RtpCodecKind::Audio, Some(MIME_TYPE_OPUS), opus_rx);
        events.on_track(Arc::clone(&opus_track) as Arc<dyn TrackRemote>).await;
        assert_eq!(track_tasks.lock().unwrap().tasks.len(), 1);

        opus_tx
            .send(TrackRemoteEvent::OnRtpPacket(rtp_packet(1, 960, AUDIO_PAYLOAD_TYPE, Bytes::new())))
            .await
            .unwrap();
        opus_tx
            .send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                2,
                1920,
                AUDIO_PAYLOAD_TYPE,
                Bytes::from(vec![0xAA; MAX_INBOUND_OPUS_PACKET_BYTES + 1]),
            )))
            .await
            .unwrap();
        opus_tx
            .send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                3,
                2880,
                101, // non-Opus payload type (e.g. telephone-event)
                Bytes::from_static(&[0x01, 0x02, 0x03]),
            )))
            .await
            .unwrap();
        opus_tx
            .send(TrackRemoteEvent::OnRtpPacket(rtp_packet_with_ssrc(
                4,
                3840,
                AUDIO_PAYLOAD_TYPE,
                999, // unknown SSRC -> track.codec(999) returns None
                Bytes::from_static(&[0xFC, 0x99, 0x88, 0x77]),
            )))
            .await
            .unwrap();
        opus_tx
            .send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                5,
                4800,
                AUDIO_PAYLOAD_TYPE,
                Bytes::from_static(&[0xFC, 0x01, 0x02, 0x03]),
            )))
            .await
            .unwrap();

        let received = tokio::time::timeout(Duration::from_secs(1), audio_rx.recv())
            .await
            .expect("timed out waiting for valid Opus packet")
            .expect("audio stream closed unexpectedly");
        assert_eq!(received.sequence_number, 5);
        assert_eq!(received.timestamp, 4800);
        assert_eq!(received.opus, Bytes::from_static(&[0xFC, 0x01, 0x02, 0x03]));

        assert_eq!(
            events.audio_counters.snapshot(NegotiatedAudio::default(), 0),
            InboundAudioSnapshot {
                remote_audio_tracks: 3,
                rtp_packets: 5,
                depacketization_failures: 1,
                oversized_drops: 1,
                unsupported_codec_drops: 2,
                ..Default::default()
            }
        );

        // Terminal failure closes the sender and stops the reader task without waiting on track end.
        events.on_connection_state_change(RTCPeerConnectionState::Failed).await;
        let ended = tokio::time::timeout(Duration::from_secs(1), audio_rx.recv()).await;
        assert!(matches!(ended, Ok(None)), "audio receiver did not close on peer failure: {ended:?}");
        tokio::time::timeout(Duration::from_secs(1), async {
            while Arc::strong_count(&opus_track) > 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("remote audio reader task did not drop track on peer failure");

        // Late on_track after termination spawns nothing.
        let (_late_tx, late_rx) = mpsc::channel(2);
        let late_track = MockRemoteTrack::new(RtpCodecKind::Audio, Some(MIME_TYPE_OPUS), late_rx);
        events.on_track(Arc::clone(&late_track) as Arc<dyn TrackRemote>).await;
        assert_eq!(Arc::strong_count(&late_track), 1);
    }

    #[tokio::test]
    async fn inbound_audio_counts_pending_and_channel_overflow_separately() {
        let mut peer = TransceiverPeer::create(PeerConfig { loopback_only: true, ..Default::default() }).await.unwrap();
        let mut receiver = peer.take_audio_receiver().unwrap();
        let (tx, rx) = mpsc::channel(8);
        let track = MockRemoteTrack::new(RtpCodecKind::Audio, Some(MIME_TYPE_OPUS), rx);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *track.codec_gate.lock().await = Some((entered_tx, release_rx));
        let reader = spawn_audio_track_task(
            track,
            peer.lifecycle.subscribe(),
            peer.disconnected.subscribe(),
            Arc::clone(&peer.expected_opus_pt),
            peer.audio_clear_epoch.subscribe(),
            0,
            false,
            Arc::clone(&peer.track_tasks.lock().unwrap().audio_tx),
            Arc::clone(&peer.audio_counters),
            true,
        );
        let packet =
            |seq| TrackRemoteEvent::OnRtpPacket(rtp_packet(seq, 0, AUDIO_PAYLOAD_TYPE, Bytes::from_static(&[0xfc])));
        tokio::time::timeout(Duration::from_secs(2), async {
            tx.send(packet(0)).await.unwrap();
            entered_rx.await.unwrap();
            for seq in 1..=INBOUND_AUDIO_CAPACITY + 1 {
                tx.send(packet(seq as u16)).await.unwrap();
            }
            while peer.inbound_audio_snapshot().pending_queue_drops == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(peer.inbound_audio_snapshot().channel_queue_drops, 0);
        release_tx.send(()).unwrap();
        tx.send(TrackRemoteEvent::OnEnded).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), reader).await.unwrap().unwrap();
        let stats = peer.inbound_audio_snapshot();
        assert_eq!(stats.rtp_packets, INBOUND_AUDIO_CAPACITY as u64 + 2);
        assert_eq!(stats.pending_queue_drops, 1);
        assert_eq!(stats.channel_queue_drops, 1);
        assert_eq!(receiver.try_recv().unwrap().sequence_number, 0);
        assert_eq!(receiver.try_recv().unwrap().sequence_number, 2);

        receiver.advance_min_clear_epoch(peer.advance_audio_clear_epoch());
        assert!(matches!(receiver.try_recv(), Err(mpsc::error::TryRecvError::Empty)));
        assert_eq!(peer.inbound_audio_snapshot().receiver_clear_discards, INBOUND_AUDIO_CAPACITY as u64 - 2);
        peer.close().await.unwrap();
    }

    #[tokio::test]
    async fn async_receiver_counts_only_packets_below_the_clear_boundary() {
        let (tx, rx) = mpsc::channel(2);
        let mut receiver = InboundAudioReceiver::new(rx, Arc::default());
        for clear_epoch in [0, 1] {
            tx.try_send(InboundAudioPacket { opus: Bytes::new(), sequence_number: 0, timestamp: 0, clear_epoch })
                .unwrap();
        }
        receiver.advance_min_clear_epoch(1);
        assert_eq!(receiver.recv().await.unwrap().clear_epoch, 1);
        assert_eq!(receiver.counters.receiver_clear_discards.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn close_and_drop_deterministically_stop_audio_reader_tasks() {
        // Case 1: close() stops registered audio reader task and closes inbound audio receiver.
        let mut peer =
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: true, ..PeerConfig::default() })
                .await
                .unwrap();
        let mut audio_rx = peer.take_audio_receiver().unwrap();
        let (_pkt_tx, pkt_rx) = mpsc::channel(4);
        let mock_track = MockRemoteTrack::new(RtpCodecKind::Audio, Some(MIME_TYPE_OPUS), pkt_rx);
        {
            let mut registry = peer.track_tasks.lock().unwrap();
            let shared_tx = Arc::clone(&registry.audio_tx);
            let handle = spawn_audio_track_task(
                Arc::clone(&mock_track) as Arc<dyn TrackRemote>,
                peer.lifecycle.subscribe(),
                peer.disconnected.subscribe(),
                Arc::clone(&peer.expected_opus_pt),
                peer.audio_clear_epoch.subscribe(),
                *peer.audio_clear_epoch.borrow(),
                false,
                shared_tx,
                Arc::clone(&peer.audio_counters),
                true,
            );
            registry.tasks.push(handle);
        }
        assert_eq!(Arc::strong_count(&mock_track), 2);

        peer.close().await.unwrap();
        assert_eq!(Arc::strong_count(&mock_track), 1, "close() did not stop audio reader task before returning");
        assert!(peer.track_tasks.lock().unwrap().tasks.is_empty());
        assert!(peer.closing_track_tasks.lock().await.is_empty());
        let ended = tokio::time::timeout(Duration::from_secs(1), audio_rx.recv()).await;
        assert!(matches!(ended, Ok(None)), "audio receiver did not close after close(): {ended:?}");

        // Case 2: Drop without explicit close() aborts reader task and closes inbound audio receiver.
        let mut peer2 =
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: true, ..PeerConfig::default() })
                .await
                .unwrap();
        let mut audio_rx2 = peer2.take_audio_receiver().unwrap();
        let (_pkt_tx2, pkt_rx2) = mpsc::channel(4);
        let mock_track2 = MockRemoteTrack::new(RtpCodecKind::Audio, Some(MIME_TYPE_OPUS), pkt_rx2);
        {
            let mut registry = peer2.track_tasks.lock().unwrap();
            let shared_tx = Arc::clone(&registry.audio_tx);
            let handle = spawn_audio_track_task(
                Arc::clone(&mock_track2) as Arc<dyn TrackRemote>,
                peer2.lifecycle.subscribe(),
                peer2.disconnected.subscribe(),
                Arc::clone(&peer2.expected_opus_pt),
                peer2.audio_clear_epoch.subscribe(),
                *peer2.audio_clear_epoch.borrow(),
                false,
                shared_tx,
                Arc::clone(&peer2.audio_counters),
                true,
            );
            registry.tasks.push(handle);
        }
        drop(peer2);

        let ended2 = tokio::time::timeout(Duration::from_secs(1), audio_rx2.recv()).await;
        assert!(matches!(ended2, Ok(None)), "audio receiver did not close on Drop: {ended2:?}");
        tokio::time::timeout(Duration::from_secs(1), async {
            while Arc::strong_count(&mock_track2) > 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("audio reader task was not torn down on Drop");
    }

    #[tokio::test]
    async fn cancelled_and_concurrent_close_preserve_audio_reader_join_guarantee() {
        let peer = Arc::new(
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: true, ..PeerConfig::default() })
                .await
                .unwrap(),
        );
        let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
        let reader_finished = Arc::new(AtomicBool::new(false));
        let finished_flag = Arc::clone(&reader_finished);
        {
            let mut registry = peer.track_tasks.lock().unwrap();
            registry.tasks.push(tokio::spawn(async move {
                let _ = release_rx.await;
                finished_flag.store(true, Ordering::Release);
            }));
        }

        // Start close() #1 and cancel it SPECIFICALLY while it is awaiting the reader task in `closing_track_tasks`.
        let peer_1 = Arc::clone(&peer);
        let close_1 = tokio::spawn(async move { peer_1.close().await });
        tokio::time::timeout(Duration::from_secs(2), async {
            while !peer.track_tasks.lock().unwrap().tasks.is_empty() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("close() #1 did not advance to closing_track_tasks");
        close_1.abort();
        let _ = close_1.await;
        assert!(!reader_finished.load(Ordering::Acquire));

        // Start two concurrent close() calls (#2 and #3); neither may return before the reader finishes.
        let peer_2 = Arc::clone(&peer);
        let peer_3 = Arc::clone(&peer);
        let close_2 = tokio::spawn(async move { peer_2.close().await });
        let close_3 = tokio::spawn(async move { peer_3.close().await });
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(!close_2.is_finished(), "subsequent close() returned before unjoined reader finished");
        assert!(!close_3.is_finished(), "concurrent close() returned before unjoined reader finished");

        release_tx.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), close_2).await.unwrap().unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(2), close_3).await.unwrap().unwrap().unwrap();
        assert!(reader_finished.load(Ordering::Acquire));
        assert!(peer.closing_track_tasks.lock().await.is_empty());
    }

    #[tokio::test]
    async fn data_channel_only_close_under_backpressure_closes_audio_and_keeps_draining_rtp() {
        let (mut client, events, remote_pc, remote_dc) = connect_loopback_pair().await;
        let (audio_tx, mut audio_rx) = mpsc::channel(INBOUND_AUDIO_CAPACITY);
        let (pkt_tx, pkt_rx) = mpsc::channel(8);
        let mock_track = MockRemoteTrack::new(RtpCodecKind::Audio, Some(MIME_TYPE_OPUS), pkt_rx);
        {
            let mut registry = client.track_tasks.lock().unwrap();
            *registry.audio_tx.lock().unwrap() = Some(audio_tx);
            let shared_tx = Arc::clone(&registry.audio_tx);
            registry.tasks.push(spawn_audio_track_task(
                Arc::clone(&mock_track) as Arc<dyn TrackRemote>,
                client.lifecycle.subscribe(),
                client.disconnected.subscribe(),
                Arc::clone(&client.expected_opus_pt),
                client.audio_clear_epoch.subscribe(),
                *client.audio_clear_epoch.borrow(),
                false,
                shared_tx,
                Arc::clone(&client.audio_counters),
                true,
            ));
        }
        assert_eq!(Arc::strong_count(&mock_track), 2);

        // Fill the 256-slot event queue so dc_task blocks in reserve() while remote_dc closes.
        let payload = r#"{"type":"error","code":"synthetic_burst","message":"fill"}"#;
        for _ in 0..270 {
            remote_dc.send_text(payload).await.unwrap();
        }
        wait_until_send_blocked(&client, &events).await;
        remote_dc.close().await.unwrap();

        // Even while `events` remains completely full and undrained, DataChannel closure must
        // immediately close application audio delivery.
        let ended = tokio::time::timeout(Duration::from_secs(2), audio_rx.recv()).await;
        assert!(
            matches!(ended, Ok(None)),
            "audio channel stayed open after DataChannel closure under backpressure: {ended:?}"
        );

        // While the peer media transport remains open before `close()`, continued RTP packets
        // (>256 driver queue size) must still be drained and discarded rather than backing up.
        for seq in 1u16..=300 {
            tokio::time::timeout(
                Duration::from_secs(2),
                pkt_tx.send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                    seq,
                    u32::from(seq) * 960,
                    AUDIO_PAYLOAD_TYPE,
                    Bytes::from_static(&[0xFC, 0x11, 0x22]),
                ))),
            )
            .await
            .expect("audio reader stopped draining RTP after DataChannel-only closure")
            .expect("mock track channel closed unexpectedly");
        }
        assert_eq!(Arc::strong_count(&mock_track), 2, "drain task exited before peer transport shutdown");

        // Verify events were still preserved and closing the peer deterministically stops the drain task.
        assert_eq!(events.len(), events.max_capacity());
        let _ = client.take_audio_receiver();
        client.close().await.unwrap();
        assert_eq!(Arc::strong_count(&mock_track), 1, "close() did not stop draining audio reader task");
        let _ = remote_pc.close().await;
    }

    #[tokio::test]
    async fn loopback_peer_exchanges_outbound_and_inbound_opus_audio_tracks() {
        let mut client =
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: true, ..PeerConfig::default() })
                .await
                .unwrap();
        assert!(client.has_audio_track());
        let mut client_inbound_audio = client.take_audio_receiver().unwrap();
        assert!(client.take_audio_receiver().is_none());

        let offer_sdp = client.create_offer_sdp(Duration::from_secs(2)).await.unwrap();
        assert!(offer_sdp.contains("m=audio"), "{offer_sdp}");
        assert!(offer_sdp.contains("opus/48000/2"), "{offer_sdp}");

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

        let mut media = MediaEngine::default();
        media
            .register_codec(
                RTCRtpCodecParameters { rtp_codec: opus_codec.clone(), payload_type: AUDIO_PAYLOAD_TYPE },
                RtpCodecKind::Audio,
            )
            .unwrap();
        media
            .register_codec(
                RTCRtpCodecParameters { rtp_codec: h264_codec, payload_type: VIDEO_PAYLOAD_TYPE },
                RtpCodecKind::Video,
            )
            .unwrap();
        let registry = register_default_interceptors(Registry::new(), &mut media).unwrap();
        let settings = SettingEngineBuilder::default()
            .with_include_loopback_candidate(true)
            .with_multicast_dns_mode(MulticastDnsMode::Disabled)
            .build();
        let remote_gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let remote_lifecycle = Arc::new(watch::Sender::new(PeerLifecycle::default()));
        let remote_disconnected = Arc::new(watch::Sender::new(false));
        let (remote_audio_tx, mut remote_audio_rx) = mpsc::channel(INBOUND_AUDIO_CAPACITY);
        let remote_track_tasks = Arc::new(StdMutex::new(TrackTaskRegistry::new(Some(remote_audio_tx))));
        let remote_pc: Arc<dyn PeerConnection> = Arc::new(
            PeerConnectionBuilder::new()
                .with_configuration(RTCConfigurationBuilder::new().build())
                .with_media_engine(media)
                .with_interceptor_registry(registry)
                .with_setting_engine(settings)
                .with_handler(Arc::new(PeerEvents {
                    audio_counters: Arc::default(),
                    lifecycle: Arc::clone(&remote_lifecycle),
                    disconnected: Arc::clone(&remote_disconnected),
                    gathering: Arc::clone(&remote_gathering),
                    track_tasks: Arc::clone(&remote_track_tasks),
                    expected_opus_pt: Arc::new(AtomicU8::new(AUDIO_PAYLOAD_TYPE)),
                    audio_clear_epoch: Arc::new(watch::Sender::new(0)),
                    enable_audio: true,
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

        // Add remote Opus audio track on the negotiated audio transceiver so the server sends audio back.
        let remote_audio_ssrc = random_ssrc();
        let remote_audio_track = Arc::new(
            TrackLocalStaticSample::new(
                Instant::now(),
                MediaStreamTrack::new(
                    "assistant".to_owned(),
                    "assistant-audio".to_owned(),
                    "assistant-audio".to_owned(),
                    RtpCodecKind::Audio,
                    vec![RTCRtpEncodingParameters {
                        rtp_coding_parameters: RTCRtpCodingParameters {
                            ssrc: Some(remote_audio_ssrc),
                            ..Default::default()
                        },
                        codec: opus_codec,
                        ..Default::default()
                    }],
                ),
            )
            .unwrap(),
        );
        let remote_audio_sender =
            remote_pc.add_track(Arc::clone(&remote_audio_track) as Arc<dyn TrackLocal>).await.unwrap();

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

        let remote_pt =
            negotiated_payload_type(&remote_audio_sender, MIME_TYPE_OPUS).await.unwrap_or(AUDIO_PAYLOAD_TYPE);

        // Send synthetic Opus payloads in both directions and verify depacketized delivery.
        let server_payloads = [
            Bytes::from_static(&[0xFC, 0xFF, 0xFE, 0x10]),
            Bytes::from_static(&[0xFC, 0xFF, 0xFE, 0x20]),
            Bytes::from_static(&[0xFC, 0xFF, 0xFE, 0x30]),
        ];
        for payload in &server_payloads {
            remote_audio_track
                .sample_writer(remote_audio_ssrc, remote_pt)
                .write_sample(&Sample {
                    data: payload.clone(),
                    duration: Duration::from_millis(20),
                    ..Sample::new(Instant::now())
                })
                .await
                .unwrap();
        }
        for expected in &server_payloads {
            let received = tokio::time::timeout(Duration::from_secs(5), client_inbound_audio.recv())
                .await
                .expect("timed out waiting for inbound Opus packet on client")
                .expect("client inbound audio channel closed early");
            assert_eq!(&received.opus, expected);
        }

        let stats = client.inbound_audio_snapshot();
        assert!(stats.negotiated.recv);
        assert_eq!(stats.remote_audio_tracks, 1);
        assert_eq!(stats.rtp_packets, server_payloads.len() as u64);

        let client_payloads = [
            Bytes::from_static(&[0xF8, 0x01, 0x02, 0x03]),
            Bytes::from_static(&[0xF8, 0x04, 0x05, 0x06]),
            Bytes::from_static(&[0xF8, 0x07, 0x08, 0x09]),
        ];
        for (index, payload) in client_payloads.iter().enumerate() {
            client
                .write_opus_frame_with_gap(payload.clone(), Duration::from_millis(20), u16::from(index == 1))
                .await
                .unwrap();
        }
        let mut previous_timestamp = None;
        for (index, expected) in client_payloads.iter().enumerate() {
            let received = tokio::time::timeout(Duration::from_secs(5), remote_audio_rx.recv())
                .await
                .expect("timed out waiting for outbound Opus packet on remote peer")
                .expect("remote inbound audio channel closed early");
            assert_eq!(&received.opus, expected);
            if let Some(previous) = previous_timestamp {
                assert_eq!(received.timestamp.wrapping_sub(previous), if index == 1 { 1920 } else { 960 });
            }
            previous_timestamp = Some(received.timestamp);
        }

        client.audio.as_ref().unwrap().track.unbind().await;
        let err = client.write_opus_frame(client_payloads[0].clone(), Duration::from_millis(20)).await.unwrap_err();
        assert!(matches!(err, TransceiverError::AudioSendFailed("WebRTC audio track write failed")));
        let stats = client.audio_send_diagnostics();
        assert_eq!((stats.successful_writes, stats.write_failures), (3, 1));

        client.close().await.unwrap();
        assert!(client.track_tasks.lock().unwrap().tasks.is_empty());
        let ended = tokio::time::timeout(Duration::from_secs(2), client_inbound_audio.recv()).await;
        assert!(matches!(ended, Ok(None)), "client inbound audio stream did not end on close: {ended:?}");

        remote_lifecycle.send_if_modified(PeerLifecycle::mark_closed);
        for handle in remote_track_tasks.lock().unwrap().close_and_take_tasks() {
            handle.abort();
        }
        let _ = remote_dc.close().await;
        let _ = remote_pc.close().await;
    }

    #[tokio::test]
    async fn dropped_audio_receiver_keeps_draining_remote_track_until_shutdown() {
        let lifecycle = Arc::new(watch::Sender::new(PeerLifecycle::default()));
        let disconnected = Arc::new(watch::Sender::new(false));
        let gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let (audio_tx, mut audio_rx) = mpsc::channel(4);
        let track_tasks = Arc::new(StdMutex::new(TrackTaskRegistry::new(Some(audio_tx))));
        let events = PeerEvents {
            audio_counters: Arc::default(),
            lifecycle: Arc::clone(&lifecycle),
            disconnected: Arc::clone(&disconnected),
            gathering,
            track_tasks: Arc::clone(&track_tasks),
            expected_opus_pt: Arc::new(AtomicU8::new(AUDIO_PAYLOAD_TYPE)),
            audio_clear_epoch: Arc::new(watch::Sender::new(0)),
            enable_audio: true,
        };

        // Small bounded track queue ensures sends would block/fail if the reader exited early.
        let (pkt_tx, pkt_rx) = mpsc::channel(8);
        let opus_track = MockRemoteTrack::new(RtpCodecKind::Audio, Some(MIME_TYPE_OPUS), pkt_rx);
        events.on_track(Arc::clone(&opus_track) as Arc<dyn TrackRemote>).await;
        assert_eq!(Arc::strong_count(&opus_track), 2);

        // Verify initial delivery works before the playback consumer drops its receiver.
        pkt_tx
            .send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                1,
                960,
                AUDIO_PAYLOAD_TYPE,
                Bytes::from_static(&[0xFC, 0x01, 0x02]),
            )))
            .await
            .unwrap();
        let first = tokio::time::timeout(Duration::from_secs(1), audio_rx.recv())
            .await
            .expect("timed out waiting for first packet")
            .expect("audio channel closed early");
        assert_eq!(first.sequence_number, 1);

        // Drop the playback consumer while remote audio continues streaming (>256 driver queue size).
        drop(audio_rx);
        for seq in 2u16..=300 {
            tokio::time::timeout(
                Duration::from_secs(2),
                pkt_tx.send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                    seq,
                    u32::from(seq) * 960,
                    AUDIO_PAYLOAD_TYPE,
                    Bytes::from_static(&[0xFC, 0xAA, 0xBB]),
                ))),
            )
            .await
            .expect("remote audio reader stopped draining after receiver drop")
            .expect("mock track channel closed unexpectedly");
        }
        assert_eq!(Arc::strong_count(&opus_track), 2, "reader task exited before track/transport end");

        // Ending the track stops the drain task cleanly.
        pkt_tx.send(TrackRemoteEvent::OnEnded).await.unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while Arc::strong_count(&opus_track) > 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("draining audio reader did not stop on TrackRemoteEvent::OnEnded");
    }

    #[tokio::test]
    async fn late_remote_track_after_data_channel_only_closure_still_drains_rtp() {
        let lifecycle = Arc::new(watch::Sender::new(PeerLifecycle::default()));
        let disconnected = Arc::new(watch::Sender::new(false));
        let gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let (audio_tx, mut audio_rx) = mpsc::channel(4);
        let track_tasks = Arc::new(StdMutex::new(TrackTaskRegistry::new(Some(audio_tx))));
        let events = PeerEvents {
            audio_counters: Arc::default(),
            lifecycle: Arc::clone(&lifecycle),
            disconnected: Arc::clone(&disconnected),
            gathering,
            track_tasks: Arc::clone(&track_tasks),
            expected_opus_pt: Arc::new(AtomicU8::new(AUDIO_PAYLOAD_TYPE)),
            audio_clear_epoch: Arc::new(watch::Sender::new(0)),
            enable_audio: true,
        };

        // Simulate DataChannel-only closure while peer/ICE media transport stays open.
        lifecycle.send_if_modified(PeerLifecycle::mark_channel_closed);
        mark_disconnected(&disconnected);
        track_tasks.lock().unwrap().close_sender();

        let ended = tokio::time::timeout(Duration::from_secs(1), audio_rx.recv()).await;
        assert!(matches!(ended, Ok(None)), "application audio channel must close on DataChannel closure");

        // A NEW remote audio track arriving AFTER DataChannel-only closure must still register
        // a drain-only reader so WebRTC's bounded event queue does not overflow and log RTP payloads.
        let (late_tx, late_rx) = mpsc::channel(8);
        let late_track = MockRemoteTrack::new(RtpCodecKind::Audio, Some(MIME_TYPE_OPUS), late_rx);
        events.on_track(Arc::clone(&late_track) as Arc<dyn TrackRemote>).await;
        assert_eq!(Arc::strong_count(&late_track), 2, "late track after DataChannel-only close must be drained");

        for seq in 1u16..=300 {
            tokio::time::timeout(
                Duration::from_secs(2),
                late_tx.send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                    seq,
                    u32::from(seq) * 960,
                    AUDIO_PAYLOAD_TYPE,
                    Bytes::from_static(&[0xFC, 0x33, 0x44]),
                ))),
            )
            .await
            .expect("late track drain task failed to drain RTP packets")
            .expect("mock track channel closed unexpectedly");
        }
        assert_eq!(Arc::strong_count(&late_track), 2);

        // Once the media transport closes, the drain task exits deterministically.
        events.on_connection_state_change(RTCPeerConnectionState::Closed).await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while Arc::strong_count(&late_track) > 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("late track drain task did not exit on media transport close");
    }

    #[tokio::test]
    async fn cancelled_local_close_completes_transport_shutdown_without_leaving_audio_undrained() {
        let peer = Arc::new(
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: true, ..PeerConfig::default() })
                .await
                .unwrap(),
        );
        let (pkt_tx, pkt_rx) = mpsc::channel(8);
        let mock_track = MockRemoteTrack::new(RtpCodecKind::Audio, Some(MIME_TYPE_OPUS), pkt_rx);
        {
            let mut registry = peer.track_tasks.lock().unwrap();
            let shared_tx = Arc::clone(&registry.audio_tx);
            registry.tasks.push(spawn_audio_track_task(
                Arc::clone(&mock_track) as Arc<dyn TrackRemote>,
                peer.lifecycle.subscribe(),
                peer.disconnected.subscribe(),
                Arc::clone(&peer.expected_opus_pt),
                peer.audio_clear_epoch.subscribe(),
                *peer.audio_clear_epoch.borrow(),
                false,
                shared_tx,
                Arc::clone(&peer.audio_counters),
                true,
            ));
        }

        // Start close(), wait until the spawned shutdown driver starts, then cancel the caller
        // future while retaining `peer`.
        let peer_c = Arc::clone(&peer);
        let close_handle = tokio::spawn(async move { peer_c.close().await });
        tokio::time::timeout(Duration::from_secs(1), async {
            while peer.close_driver.lock().unwrap().is_none() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("close() did not start shutdown driver");
        close_handle.abort();
        let _ = close_handle.await;

        // The independently owned close task must still shut down `pc` and join the reader task
        // even though the caller cancelled `close()` and retained `peer`.
        tokio::time::timeout(Duration::from_secs(3), async {
            while !peer.pc_closed.load(Ordering::Acquire) || Arc::strong_count(&mock_track) > 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("cancelled close() failed to complete transport shutdown and reader teardown");
        drop(pkt_tx);
    }

    #[tokio::test]
    async fn pre_clear_rtp_packet_snapshots_epoch_before_async_codec_lookup() {
        let lifecycle = Arc::new(watch::Sender::new(PeerLifecycle::default()));
        let disconnected = Arc::new(watch::Sender::new(false));
        let gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let (audio_tx, raw_audio_rx) = mpsc::channel(8);
        let mut audio_rx = InboundAudioReceiver::new(raw_audio_rx, Arc::default());
        let track_tasks = Arc::new(StdMutex::new(TrackTaskRegistry::new(Some(audio_tx))));
        let audio_clear_epoch = Arc::new(watch::Sender::new(0));
        let events = PeerEvents {
            audio_counters: Arc::clone(&audio_rx.counters),
            lifecycle: Arc::clone(&lifecycle),
            disconnected: Arc::clone(&disconnected),
            gathering,
            track_tasks,
            expected_opus_pt: Arc::new(AtomicU8::new(AUDIO_PAYLOAD_TYPE)),
            audio_clear_epoch: Arc::clone(&audio_clear_epoch),
            enable_audio: true,
        };

        let (pkt_tx, pkt_rx) = mpsc::channel(8);
        let track = MockRemoteTrack::new(RtpCodecKind::Audio, Some(MIME_TYPE_OPUS), pkt_rx);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *track.codec_gate.lock().await = Some((entered_tx, release_rx));

        events.on_track(Arc::clone(&track) as Arc<dyn TrackRemote>).await;

        // Send packet 1 BEFORE the clear; it pauses inside `track.codec()`.
        pkt_tx
            .send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                1,
                960,
                AUDIO_PAYLOAD_TYPE,
                Bytes::from_static(&[0xFC, 0x01]),
            )))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), entered_rx)
            .await
            .expect("reader did not enter track.codec()")
            .unwrap();

        // Enqueue packet 2 WHILE packet 1 is paused inside `track.codec()`, and IMMEDIATELY
        // advance `audio_clear_epoch` WITHOUT waiting for packet 2 to be dequeued. The clear
        // boundary fence must drain already-queued packet 2 before advancing `local_clear_epoch`
        // so packet 2 can never acquire the post-clear epoch.
        pkt_tx
            .send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                2,
                1920,
                AUDIO_PAYLOAD_TYPE,
                Bytes::from_static(&[0xFC, 0x02]),
            )))
            .await
            .unwrap();
        audio_clear_epoch.send_modify(|epoch| *epoch += 1);
        release_tx.send(()).unwrap();

        // Wait until the clear fence drains packet 2 and establishes epoch 1 before sending
        // post-clear packet 3.
        tokio::time::timeout(Duration::from_secs(1), async {
            while pkt_tx.capacity() < pkt_tx.max_capacity() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("clear boundary did not drain queued pre-clear packet 2");

        // Send post-clear packet 3 after the clear boundary has been applied.
        pkt_tx
            .send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                3,
                2880,
                AUDIO_PAYLOAD_TYPE,
                Bytes::from_static(&[0xFC, 0x03]),
            )))
            .await
            .unwrap();

        // With clear boundary at epoch 1, BOTH pre-clear packets (1 paused in codec lookup, 2
        // queued in WebRTC's track channel prior to clear) must be discarded, while packet 3
        // carries epoch 1 and is delivered.
        audio_rx.advance_min_clear_epoch(1);
        let next = tokio::time::timeout(Duration::from_secs(1), audio_rx.recv())
            .await
            .expect("timed out waiting for post-clear packet")
            .expect("audio channel closed early");
        assert_eq!(next.sequence_number, 3);
        assert_eq!(next.clear_epoch, 1);
        let stats = events.audio_counters.snapshot(NegotiatedAudio::default(), 1);
        assert_eq!(stats.rtp_packets, u64::from(next.sequence_number));
        assert_eq!(stats.track_clear_discards, stats.rtp_packets - 1);
        assert_eq!(stats.receiver_clear_discards, 0);

        events.on_connection_state_change(RTCPeerConnectionState::Closed).await;
    }

    #[tokio::test]
    async fn pre_clear_rtp_before_reader_first_poll_and_racing_packet_follow_conservative_flush() {
        // Case 1: Queue pre-clear RTP AND advance `audio_clear_epoch` synchronously right after
        // `on_track` returns (without yielding to the newly spawned reader task on current_thread).
        // Because `initial_clear_epoch` is snapshotted before `tokio::spawn`, the reader's first
        // poll must still run the clear drain and discard packet 1 rather than stamping it epoch 1.
        let lifecycle = Arc::new(watch::Sender::new(PeerLifecycle::default()));
        let disconnected = Arc::new(watch::Sender::new(false));
        let gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let (audio_tx, raw_audio_rx) = mpsc::channel(8);
        let mut audio_rx = InboundAudioReceiver::new(raw_audio_rx, Arc::default());
        let track_tasks = Arc::new(StdMutex::new(TrackTaskRegistry::new(Some(audio_tx))));
        let audio_clear_epoch = Arc::new(watch::Sender::new(0));
        let events = PeerEvents {
            audio_counters: Arc::clone(&audio_rx.counters),
            lifecycle: Arc::clone(&lifecycle),
            disconnected: Arc::clone(&disconnected),
            gathering,
            track_tasks,
            expected_opus_pt: Arc::new(AtomicU8::new(AUDIO_PAYLOAD_TYPE)),
            audio_clear_epoch: Arc::clone(&audio_clear_epoch),
            enable_audio: true,
        };

        let (pkt_tx, pkt_rx) = mpsc::channel(8);
        let track = MockRemoteTrack::new(RtpCodecKind::Audio, Some(MIME_TYPE_OPUS), pkt_rx);
        events.on_track(Arc::clone(&track) as Arc<dyn TrackRemote>).await;

        // Immediately enqueue pre-clear packet 1, advance epoch 0 -> 1, and enqueue packet 2
        // racing into the track queue before the reader task has polled once.
        pkt_tx
            .try_send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                1,
                960,
                AUDIO_PAYLOAD_TYPE,
                Bytes::from_static(&[0xFC, 0x01]),
            )))
            .unwrap();
        audio_clear_epoch.send_modify(|epoch| *epoch += 1);
        pkt_tx
            .try_send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                2,
                1920,
                AUDIO_PAYLOAD_TYPE,
                Bytes::from_static(&[0xFC, 0x02]),
            )))
            .unwrap();

        // Wait for the reader's first poll + clear drain to flush the queued pre-clear/racing packets.
        tokio::time::timeout(Duration::from_secs(1), async {
            while pkt_tx.capacity() < pkt_tx.max_capacity() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("new reader did not run initial clear drain");

        // Packet 3 arriving after the clear boundary is established carries epoch 1 and is delivered.
        pkt_tx
            .send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                3,
                2880,
                AUDIO_PAYLOAD_TYPE,
                Bytes::from_static(&[0xFC, 0x03]),
            )))
            .await
            .unwrap();

        audio_rx.advance_min_clear_epoch(1);
        let next = tokio::time::timeout(Duration::from_secs(1), audio_rx.recv())
            .await
            .expect("timed out waiting for post-clear packet 3")
            .expect("audio channel closed early");
        assert_eq!(next.sequence_number, 3);
        assert_eq!(next.clear_epoch, 1);
        let stats = events.audio_counters.snapshot(NegotiatedAudio::default(), 1);
        assert_eq!(stats.rtp_packets, u64::from(next.sequence_number));
        assert_eq!(stats.track_clear_discards, stats.rtp_packets - 1);
        assert_eq!(stats.receiver_clear_discards, 0);

        events.on_connection_state_change(RTCPeerConnectionState::Closed).await;
    }

    #[tokio::test]
    async fn audio_clear_during_on_track_registration_flushes_pending_first_packet() {
        struct GatedCodingsTrack {
            inner: Arc<MockRemoteTrack>,
            codings_gate: Mutex<Option<(tokio::sync::oneshot::Sender<()>, tokio::sync::oneshot::Receiver<()>)>>,
        }

        #[async_trait]
        impl webrtc::media_stream::Track for GatedCodingsTrack {
            async fn stream_id(&self) -> rtc::media_stream::MediaStreamId {
                self.inner.stream_id().await
            }
            async fn track_id(&self) -> rtc::media_stream::MediaStreamTrackId {
                self.inner.track_id().await
            }
            async fn label(&self) -> String {
                self.inner.label().await
            }
            async fn kind(&self) -> RtpCodecKind {
                self.inner.kind().await
            }
            async fn rid(&self, ssrc: rtc::rtp_transceiver::SSRC) -> Option<rtc::rtp_transceiver::RtpStreamId> {
                self.inner.rid(ssrc).await
            }
            async fn codec(&self, ssrc: rtc::rtp_transceiver::SSRC) -> Option<RTCRtpCodec> {
                self.inner.codec(ssrc).await
            }
            async fn ssrcs(&self) -> Vec<rtc::rtp_transceiver::SSRC> {
                self.inner.ssrcs().await
            }
            async fn enabled(&self) -> bool {
                self.inner.enabled().await
            }
            async fn set_enabled(&self, enabled: bool) {
                self.inner.set_enabled(enabled).await
            }
            async fn muted(&self) -> bool {
                self.inner.muted().await
            }
            async fn set_muted(&self, muted: bool) {
                self.inner.set_muted(muted).await
            }
            async fn ready_state(&self) -> rtc::media_stream::MediaStreamTrackState {
                self.inner.ready_state().await
            }
            async fn stop(&self) {
                self.inner.stop().await
            }
            async fn get_capabilities(&self) -> rtc::media_stream::MediaTrackCapabilities {
                self.inner.get_capabilities().await
            }
            async fn get_constraints(&self) -> rtc::media_stream::MediaTrackConstraints {
                self.inner.get_constraints().await
            }
            async fn get_settings(&self) -> rtc::media_stream::MediaTrackSettings {
                self.inner.get_settings().await
            }
            async fn apply_constraints(&self, constraints: Option<rtc::media_stream::MediaTrackConstraints>) {
                self.inner.apply_constraints(constraints).await
            }
            async fn codings(&self) -> Vec<RTCRtpEncodingParameters> {
                let gate = self.codings_gate.lock().await.take();
                if let Some((entered_tx, release_rx)) = gate {
                    let _ = entered_tx.send(());
                    let _ = release_rx.await;
                }
                self.inner.codings().await
            }
            async fn add_coding(&self, coding: RTCRtpEncodingParameters) {
                self.inner.add_coding(coding).await
            }
        }

        #[async_trait]
        impl TrackRemote for GatedCodingsTrack {
            async fn write_rtcp(&self, packets: Vec<Box<dyn rtc::rtcp::Packet>>) -> webrtc::error::Result<()> {
                self.inner.write_rtcp(packets).await
            }
            async fn poll(&self) -> Option<TrackRemoteEvent> {
                self.inner.poll().await
            }
        }

        let lifecycle = Arc::new(watch::Sender::new(PeerLifecycle::default()));
        let disconnected = Arc::new(watch::Sender::new(false));
        let gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let (audio_tx, raw_audio_rx) = mpsc::channel(8);
        let mut audio_rx = InboundAudioReceiver::new(raw_audio_rx, Arc::default());
        let track_tasks = Arc::new(StdMutex::new(TrackTaskRegistry::new(Some(audio_tx))));
        let audio_clear_epoch = Arc::new(watch::Sender::new(0));
        let events = Arc::new(PeerEvents {
            audio_counters: Arc::clone(&audio_rx.counters),
            lifecycle: Arc::clone(&lifecycle),
            disconnected: Arc::clone(&disconnected),
            gathering,
            track_tasks,
            expected_opus_pt: Arc::new(AtomicU8::new(AUDIO_PAYLOAD_TYPE)),
            audio_clear_epoch: Arc::clone(&audio_clear_epoch),
            enable_audio: true,
        });

        let (pkt_tx, pkt_rx) = mpsc::channel(8);
        let inner_track = MockRemoteTrack::new(RtpCodecKind::Audio, Some(MIME_TYPE_OPUS), pkt_rx);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let gated_track = Arc::new(GatedCodingsTrack {
            inner: inner_track,
            codings_gate: Mutex::new(Some((entered_tx, release_rx))),
        });

        let events_bg = Arc::clone(&events);
        let track_bg: Arc<dyn TrackRemote> = gated_track;
        let reg_handle = tokio::spawn(async move { events_bg.on_track(track_bg).await });
        tokio::time::timeout(Duration::from_secs(1), entered_rx)
            .await
            .expect("on_track did not reach track.codings()")
            .unwrap();

        // Advance `audio_clear_epoch` WHILE `on_track` is suspended inside `track.codings()`.
        audio_clear_epoch.send_modify(|epoch| *epoch += 1);
        release_tx.send(()).unwrap();
        reg_handle.await.unwrap();

        // Simulate WebRTC pushing the pending first RTP packet immediately after `on_track` returns.
        pkt_tx
            .try_send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                1,
                960,
                AUDIO_PAYLOAD_TYPE,
                Bytes::from_static(&[0xFC, 0x01]),
            )))
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), async {
            while pkt_tx.capacity() < pkt_tx.max_capacity() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("reader did not drain stale first packet after on_track clear");

        // Post-clear packet 2 arrives after the clear drain and is delivered at epoch 1.
        pkt_tx
            .send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                2,
                1920,
                AUDIO_PAYLOAD_TYPE,
                Bytes::from_static(&[0xFC, 0x02]),
            )))
            .await
            .unwrap();
        audio_rx.advance_min_clear_epoch(1);
        let next = tokio::time::timeout(Duration::from_secs(1), audio_rx.recv())
            .await
            .expect("timed out waiting for post-clear packet")
            .expect("audio channel closed early");
        assert_eq!(next.sequence_number, 2);
        assert_eq!(next.clear_epoch, 1);
        let stats = events.audio_counters.snapshot(NegotiatedAudio::default(), 1);
        assert_eq!(stats.rtp_packets, u64::from(next.sequence_number));
        assert_eq!(stats.track_clear_discards, stats.rtp_packets - 1);
        assert_eq!(stats.receiver_clear_discards, 0);

        events.on_connection_state_change(RTCPeerConnectionState::Closed).await;
    }

    #[tokio::test]
    async fn rejected_answer_sdp_preserves_prior_expected_opus_payload_type_and_interrupted_close_reports_error() {
        let peer =
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: true, ..PeerConfig::default() })
                .await
                .unwrap();
        assert_eq!(peer.expected_opus_pt.load(Ordering::Acquire), AUDIO_PAYLOAD_TYPE);

        // Apply an invalid/unmatched answer SDP advertising Opus PT 112 without a matching offer:
        // `set_remote_description` fails and MUST restore the prior expected PT (111).
        let rejected_sdp = "\
v=0\r\n\
o=- 1 2 IN IP4 127.0.0.1\r\n\
s=-\r\n\
t=0 0\r\n\
m=audio 9 UDP/TLS/RTP/SAVPF 112\r\n\
c=IN IP4 127.0.0.1\r\n\
a=rtpmap:112 opus/48000/2\r\n";
        assert!(peer.apply_answer_sdp(rejected_sdp.to_owned()).await.is_err());
        assert_eq!(
            peer.expected_opus_pt.load(Ordering::Acquire),
            AUDIO_PAYLOAD_TYPE,
            "rejected SDP answer must not overwrite active Opus payload type"
        );

        // Simulate an interrupted close driver (`done_tx` dropped before sending `Some(...)`).
        // `close()` must treat the cached dead receiver as interrupted (re-running cleanly or
        // reporting an error) rather than returning `Ok(())` when the driver never published.
        let (dead_tx, dead_rx) = watch::channel(None);
        drop(dead_tx);
        assert!(dead_rx.borrow().is_none() && dead_rx.has_changed().is_err());

        // Inject a cancelled driver on a fresh peer and verify `Drop` does not skip fallback cleanup.
        let mut peer2 =
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: true, ..PeerConfig::default() })
                .await
                .unwrap();
        let mut audio_rx2 = peer2.take_audio_receiver().unwrap();
        *peer2.close_driver.lock().unwrap() = Some(dead_rx);
        drop(peer2);
        let ended = tokio::time::timeout(Duration::from_secs(1), audio_rx2.recv()).await;
        assert!(
            matches!(ended, Ok(None)),
            "Drop must run fallback cleanup when cached close driver was interrupted: {ended:?}"
        );
        peer.close().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn final_rtp_enqueue_serializes_with_close_sender_without_post_closure_delivery() {
        let lifecycle = watch::Sender::new(PeerLifecycle::default());
        let disconnected = watch::Sender::new(false);
        let (audio_tx, raw_audio_rx) = mpsc::channel(8);
        let mut audio_rx = InboundAudioReceiver::new(raw_audio_rx, Arc::default());
        let mut registry = TrackTaskRegistry::new(Some(audio_tx));
        let shared = Arc::clone(&registry.audio_tx);

        // Close sender first: no subsequent enqueue can ever succeed, and receiver sees EOF.
        registry.close_sender();
        let sent = try_send_inbound_audio(
            &shared,
            &lifecycle.subscribe(),
            &disconnected.subscribe(),
            &audio_rx.counters,
            InboundAudioPacket {
                opus: Bytes::from_static(&[0xFC, 0x01]),
                sequence_number: 1,
                timestamp: 960,
                clear_epoch: 0,
            },
        );
        assert!(!sent, "enqueue after close_sender must fail");
        assert!(matches!(audio_rx.try_recv(), Err(mpsc::error::TryRecvError::Disconnected)));
        assert!(audio_rx.recv().await.is_none(), "receiver must observe EOF immediately after close_sender");

        // Verify local `TransceiverPeer::close()` closes `shared_audio_tx` BEFORE publishing
        // `disconnected` or `lifecycle` closure so no in-flight enqueue can land after closure
        // is observed by watchers.
        let mut peer =
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: true, ..PeerConfig::default() })
                .await
                .unwrap();
        let mut peer_audio_rx = peer.take_audio_receiver().unwrap();
        let peer_shared_tx = Arc::clone(&peer.track_tasks.lock().unwrap().audio_tx);
        let peer_disconnected_rx = peer.disconnected.subscribe();
        let peer_lifecycle_rx = peer.lifecycle.subscribe();

        let held_guard = peer_shared_tx.lock().unwrap();
        let peer = Arc::new(peer);
        let peer_for_close = Arc::clone(&peer);
        let close_task = tokio::spawn(async move { peer_for_close.close().await });
        std::thread::sleep(Duration::from_millis(25));
        assert!(
            !*peer_disconnected_rx.borrow(),
            "close() published disconnected before serializing against shared_audio_tx"
        );
        assert!(
            !peer_lifecycle_rx.borrow().is_terminated(),
            "close() published lifecycle termination before serializing against shared_audio_tx"
        );
        drop(held_guard);
        close_task.await.unwrap().unwrap();
        assert!(*peer_disconnected_rx.borrow());
        assert!(
            !try_send_inbound_audio(
                &peer_shared_tx,
                &peer_lifecycle_rx,
                &peer_disconnected_rx,
                &peer.audio_counters,
                InboundAudioPacket {
                    opus: Bytes::from_static(&[0xFC, 0x02]),
                    sequence_number: 2,
                    timestamp: 1920,
                    clear_epoch: 0,
                },
            ),
            "enqueue after close() must fail"
        );
        assert!(peer_audio_rx.recv().await.is_none());

        // Verify `Drop` likewise closes `shared_audio_tx` BEFORE publishing `disconnected`/`lifecycle`.
        let mut peer2 =
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: true, ..PeerConfig::default() })
                .await
                .unwrap();
        let mut peer2_audio_rx = peer2.take_audio_receiver().unwrap();
        let peer2_shared_tx = Arc::clone(&peer2.track_tasks.lock().unwrap().audio_tx);
        let peer2_disconnected_rx = peer2.disconnected.subscribe();
        let peer2_lifecycle_rx = peer2.lifecycle.subscribe();

        let held_guard2 = peer2_shared_tx.lock().unwrap();
        let drop_thread = std::thread::spawn(move || drop(peer2));
        std::thread::sleep(Duration::from_millis(25));
        assert!(
            !*peer2_disconnected_rx.borrow(),
            "Drop published disconnected before serializing against shared_audio_tx"
        );
        assert!(
            !peer2_lifecycle_rx.borrow().is_terminated(),
            "Drop published lifecycle termination before serializing against shared_audio_tx"
        );
        drop(held_guard2);
        drop_thread.join().unwrap();
        assert!(*peer2_disconnected_rx.borrow());
        assert!(peer2_audio_rx.recv().await.is_none());
    }

    #[tokio::test]
    async fn data_channel_close_during_codec_lookup_suppresses_delivery_while_draining_rtp() {
        let lifecycle = Arc::new(watch::Sender::new(PeerLifecycle::default()));
        let disconnected = Arc::new(watch::Sender::new(false));
        let gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let (audio_tx, raw_audio_rx) = mpsc::channel(8);
        let mut audio_rx = InboundAudioReceiver::new(raw_audio_rx, Arc::default());
        let track_tasks = Arc::new(StdMutex::new(TrackTaskRegistry::new(Some(audio_tx))));
        let events = PeerEvents {
            audio_counters: Arc::clone(&audio_rx.counters),
            lifecycle: Arc::clone(&lifecycle),
            disconnected: Arc::clone(&disconnected),
            gathering,
            track_tasks: Arc::clone(&track_tasks),
            expected_opus_pt: Arc::new(AtomicU8::new(AUDIO_PAYLOAD_TYPE)),
            audio_clear_epoch: Arc::new(watch::Sender::new(0)),
            enable_audio: true,
        };

        let (pkt_tx, pkt_rx) = mpsc::channel(8);
        let track = MockRemoteTrack::new(RtpCodecKind::Audio, Some(MIME_TYPE_OPUS), pkt_rx);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        *track.codec_gate.lock().await = Some((entered_tx, release_rx));

        events.on_track(Arc::clone(&track) as Arc<dyn TrackRemote>).await;

        // Send an RTP packet and wait until the reader suspends inside `track.codec()`.
        pkt_tx
            .send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                1,
                960,
                AUDIO_PAYLOAD_TYPE,
                Bytes::from_static(&[0xFC, 0x01]),
            )))
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(1), entered_rx)
            .await
            .expect("reader did not enter track.codec()")
            .unwrap();

        // Close DataChannel delivery WHILE `track.codec()` is suspended, keeping media transport open.
        lifecycle.send_if_modified(PeerLifecycle::mark_channel_closed);
        mark_disconnected(&disconnected);
        track_tasks.lock().unwrap().close_sender();
        release_tx.send(()).unwrap();

        // The in-flight packet MUST NOT be delivered; the application receiver must observe EOF.
        let res = tokio::time::timeout(Duration::from_secs(1), audio_rx.recv()).await;
        assert!(
            matches!(res, Ok(None)),
            "in-flight RTP packet reached playback after DataChannel closed during codec lookup: {res:?}"
        );

        // Continued RTP packets (>256 driver queue) must still be drained until media transport closes.
        for seq in 2u16..=300 {
            tokio::time::timeout(
                Duration::from_secs(2),
                pkt_tx.send(TrackRemoteEvent::OnRtpPacket(rtp_packet(
                    seq,
                    u32::from(seq) * 960,
                    AUDIO_PAYLOAD_TYPE,
                    Bytes::from_static(&[0xFC, 0x22, 0x33]),
                ))),
            )
            .await
            .expect("reader stopped draining RTP after DataChannel close during codec lookup")
            .expect("mock track channel closed unexpectedly");
        }
        assert_eq!(Arc::strong_count(&track), 2);

        events.on_connection_state_change(RTCPeerConnectionState::Closed).await;
        tokio::time::timeout(Duration::from_secs(1), async {
            while Arc::strong_count(&track) > 1 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("drain task did not stop on media transport close");
    }

    #[tokio::test]
    async fn client_audio_clear_advances_epoch_and_notifies_watcher() {
        let peer =
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: true, ..PeerConfig::default() })
                .await
                .unwrap();
        let mut watcher = peer.audio_clear_watcher();
        let atomic = peer.audio_clear_epoch_atomic();
        assert_eq!(*watcher.borrow(), 0);
        assert_eq!(peer.audio_clear_epoch(), 0);
        assert_eq!(atomic.load(Ordering::Acquire), 0);

        let next = peer.advance_audio_clear_epoch();
        assert_eq!(next, 1);
        assert_eq!(peer.audio_clear_epoch(), 1);
        assert_eq!(atomic.load(Ordering::Acquire), 1);
        watcher.changed().await.unwrap();
        assert_eq!(*watcher.borrow(), 1);

        // Sending ClientEvent::AudioClear advances the local epoch immediately even if the
        // DataChannel is not open yet.
        let _ = peer.send_event(&ClientEvent::AudioClear {}).await;
        assert_eq!(peer.audio_clear_epoch(), 2);
        assert_eq!(peer.inbound_audio_snapshot().clears, 2);
        assert_eq!(atomic.load(Ordering::Acquire), 2);
        watcher.changed().await.unwrap();
        assert_eq!(*watcher.borrow(), 2);

        peer.close().await.unwrap();
    }

    #[tokio::test]
    async fn write_h264_frame_error_after_close_omits_video_payload_bytes() {
        let peer = TransceiverPeer::create(PeerConfig { loopback_only: true, ..PeerConfig::default() }).await.unwrap();
        let canary = Bytes::from_static(b"\x00\x00\x00\x01\x65CANARY_VIDEO_PAYLOAD_98765");
        let write = peer.write_h264_frame(canary, Duration::from_millis(33));
        peer.close().await.unwrap();
        drop(peer);

        let err = write.await.unwrap_err();
        assert!(matches!(err, TransceiverError::VideoSendFailed("WebRTC transport closed")));
        for diagnostic in [err.to_string(), format!("{err:?}")] {
            assert!(!diagnostic.contains("CANARY") && !diagnostic.contains("67, 65, 78"));
        }
    }

    #[tokio::test]
    async fn dropping_a_polled_audio_write_counts_one_cancellation() {
        let counters = Arc::new(AudioSendCounters::default());
        let pending = PendingAudioWrite { counters: Arc::clone(&counters), finished: false };
        let mut write = Box::pin(pending.run(std::future::pending()));
        tokio::select! {
            biased;
            _ = &mut write => panic!("write should be pending"),
            () = std::future::ready(()) => {}
        }
        assert_eq!(counters.canceled_writes.load(Ordering::Relaxed), 0);
        drop(write);
        assert_eq!(counters.canceled_writes.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn write_opus_frame_error_after_close_omits_audio_payload_bytes() {
        let peer =
            TransceiverPeer::create(PeerConfig { loopback_only: true, enable_audio: true, ..PeerConfig::default() })
                .await
                .unwrap();
        let canary = Bytes::from_static(b"CANARY_MIC_AUDIO_PAYLOAD_98765");
        drop(peer.write_opus_frame(canary.clone(), Duration::from_millis(20)));
        assert_eq!(peer.audio_send_diagnostics().unaccepted_sends, 0);
        peer.write_opus_frame(canary.clone(), Duration::from_millis(20)).await.unwrap();
        assert_eq!(peer.audio_send_diagnostics().unaccepted_sends, 1);
        peer.close().await.unwrap();

        let err = peer.write_opus_frame(canary, Duration::from_millis(20)).await.unwrap_err();
        let stats = peer.audio_send_diagnostics();
        assert_eq!((stats.successful_writes, stats.write_failures, stats.unaccepted_sends), (0, 1, 1));
        assert_eq!(stats.canceled_writes, 1);
        assert!(!format!("{stats:?}").contains("CANARY"));
        let display = format!("{err}");
        let debug = format!("{err:?}");
        assert!(matches!(err, TransceiverError::AudioSendFailed(_)), "{debug}");
        assert!(!display.contains("CANARY") && !display.contains("67, 65, 78"), "display leaked payload: {display}");
        assert!(!debug.contains("CANARY") && !debug.contains("67, 65, 78"), "debug leaked payload: {debug}");
    }

    #[test]
    fn answer_negotiated_audio_parses_bidirectional_one_way_and_rejected_sdp() {
        let base = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n";
        assert_eq!(
            answer_negotiated_audio(&format!("{base}m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=sendrecv\r\n")),
            NegotiatedAudio { send: true, recv: true }
        );
        assert_eq!(
            answer_negotiated_audio(&format!("{base}m=audio 9 UDP/TLS/RTP/SAVPF 111\r\n")),
            NegotiatedAudio { send: true, recv: true }
        );
        // Answerer sendonly => client only receives.
        assert_eq!(
            answer_negotiated_audio(&format!("{base}m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=sendonly\r\n")),
            NegotiatedAudio { send: false, recv: true }
        );
        // Answerer recvonly => client only sends.
        assert_eq!(
            answer_negotiated_audio(&format!("{base}m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=recvonly\r\n")),
            NegotiatedAudio { send: true, recv: false }
        );
        // Answerer inactive or port 0 or omitted => neither direction.
        assert_eq!(
            answer_negotiated_audio(&format!("{base}m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=inactive\r\n")),
            NegotiatedAudio { send: false, recv: false }
        );
        assert_eq!(
            answer_negotiated_audio(&format!("{base}m=audio 0 UDP/TLS/RTP/SAVPF 111\r\na=sendrecv\r\n")),
            NegotiatedAudio { send: false, recv: false }
        );
        assert_eq!(
            answer_negotiated_audio(&format!("{base}m=video 9 UDP/TLS/RTP/SAVPF 102\r\na=sendrecv\r\n")),
            NegotiatedAudio { send: false, recv: false }
        );
    }

    #[test]
    fn audio_rtcp_observer_counts_receiver_and_sender_reports_for_target_ssrc() {
        use std::net::{Ipv4Addr, SocketAddr};

        use rtc::rtcp::packet::Packet as RtcpPacket;
        use rtc::shared::TransportContext;

        let counters = Arc::new(AudioRtcpCounters::default());
        counters.target_ssrc.store(0x1122_3344, Ordering::Release);
        let mut observer = AudioRtcpObserver::new(Arc::clone(&counters));

        let make_packet = |packets: Vec<Box<dyn RtcpPacket>>| TaggedPacket {
            now: Instant::now(),
            transport: TransportContext {
                local_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5000),
                peer_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 5001),
                ..TransportContext::default()
            },
            message: InterceptorPacket::Rtcp(packets).into(),
        };

        // 1. ReceiverReport with zero LSR/DLSR (no RTT measurement possible) must still be counted.
        let rr = ReceiverReport {
            ssrc: 0xDEAD_BEEF,
            reports: vec![
                ReceptionReport {
                    ssrc: 0x9999_0000, // unrelated SSRC (e.g. video)
                    fraction_lost: 128,
                    total_lost: 99,
                    ..ReceptionReport::default()
                },
                ReceptionReport {
                    ssrc: 0x1122_3344,
                    fraction_lost: 16,
                    total_lost: 3,
                    last_sender_report: 0,
                    delay: 0,
                    ..ReceptionReport::default()
                },
            ],
            profile_extensions: Bytes::new(),
        };
        observer.handle_read(make_packet(vec![Box::new(rr)])).unwrap();
        assert!(observer.poll_read().is_some(), "observer must pass packets through unchanged");
        assert_eq!(counters.rr_reports.load(Ordering::Acquire), 1);
        assert_eq!(counters.remote_packets_lost.load(Ordering::Relaxed), 3);
        assert_eq!(counters.remote_fraction_lost_raw.load(Ordering::Relaxed), 16);

        // 2. SenderReport reception block targeting the audio SSRC must also be counted.
        let sr = SenderReport {
            ssrc: 0xDEAD_BEEF,
            reports: vec![ReceptionReport {
                ssrc: 0x1122_3344,
                fraction_lost: 32,
                total_lost: 5,
                ..ReceptionReport::default()
            }],
            ..SenderReport::default()
        };
        observer.handle_read(make_packet(vec![Box::new(sr)])).unwrap();
        assert!(observer.poll_read().is_some(), "observer must pass SenderReport through unchanged");
        assert_eq!(counters.rr_reports.load(Ordering::Acquire), 2);
        assert_eq!(counters.remote_packets_lost.load(Ordering::Relaxed), 5);
        assert_eq!(counters.remote_fraction_lost_raw.load(Ordering::Relaxed), 32);

        // 3. Unrelated ReceiverReport must not increment counts or overwrite loss stats.
        let other_rr = ReceiverReport {
            ssrc: 0xDEAD_BEEF,
            reports: vec![ReceptionReport {
                ssrc: 0xAAAA_BBBB,
                fraction_lost: 200,
                total_lost: 42,
                ..ReceptionReport::default()
            }],
            profile_extensions: Bytes::new(),
        };
        observer.handle_read(make_packet(vec![Box::new(other_rr)])).unwrap();
        assert!(observer.poll_read().is_some());
        assert_eq!(counters.rr_reports.load(Ordering::Acquire), 2);
        assert_eq!(counters.remote_packets_lost.load(Ordering::Relaxed), 5);
        assert_eq!(counters.remote_fraction_lost_raw.load(Ordering::Relaxed), 32);
    }
}
