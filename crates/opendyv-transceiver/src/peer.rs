use std::io::Cursor;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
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
use tokio::sync::{mpsc, watch};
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

use opendyv_protocol::{ClientEvent, DATACHANNEL_ID, DATACHANNEL_LABEL, ServerEvent, VIDEO_TRACK_ID};

use crate::TransceiverError;

const VIDEO_PAYLOAD_TYPE: u8 = 102;
const AUDIO_PAYLOAD_TYPE: u8 = 111;

#[derive(Debug, Clone)]
pub struct PeerConfig {
    pub ice_servers: Vec<String>,
    /// Gathers only loopback host candidates, with no ICE servers and no mDNS, so ICE never leaves the
    /// host's loopback interface. For tests against a local peer.
    pub loopback_only: bool,
    pub enable_audio: bool,
    pub ice_gather_timeout: Duration,
    pub channel_open_timeout: Duration,
}

impl Default for PeerConfig {
    fn default() -> Self {
        Self {
            ice_servers: vec!["stun:stun.l.google.com:19302".to_string()],
            loopback_only: false,
            enable_audio: true,
            ice_gather_timeout: Duration::from_secs(5),
            channel_open_timeout: Duration::from_secs(15),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChannelLifecycle {
    Pending,
    Open,
    Closed,
}

struct PeerEvents {
    gathering: Arc<watch::Sender<RTCIceGatheringState>>,
    disconnected: Arc<watch::Sender<bool>>,
    inbound_tx: Arc<Mutex<Option<mpsc::Sender<ServerEvent>>>>,
}

#[async_trait]
impl PeerConnectionEventHandler for PeerEvents {
    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        info!("WebRTC peer connection state: {state}");
        if matches!(
            state,
            RTCPeerConnectionState::Disconnected | RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed
        ) {
            self.disconnected.send_replace(true);
            if let Ok(mut guard) = self.inbound_tx.lock() {
                guard.take();
            }
        }
    }

    async fn on_ice_connection_state_change(&self, state: RTCIceConnectionState) {
        debug!("WebRTC ICE connection state: {state}");
        if matches!(
            state,
            RTCIceConnectionState::Disconnected | RTCIceConnectionState::Failed | RTCIceConnectionState::Closed
        ) {
            self.disconnected.send_replace(true);
            if let Ok(mut guard) = self.inbound_tx.lock() {
                guard.take();
            }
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

pub struct TransceiverPeer {
    pc: Arc<dyn PeerConnection>,
    dc: Arc<dyn DataChannel>,
    video: MediaSender,
    audio: Option<MediaSender>,
    dc_lifecycle: Arc<watch::Sender<ChannelLifecycle>>,
    disconnected: Arc<watch::Sender<bool>>,
    gathering: Arc<watch::Sender<RTCIceGatheringState>>,
    dc_task: JoinHandle<()>,
    inbound_tx: Arc<Mutex<Option<mpsc::Sender<ServerEvent>>>>,
    inbound_events: Option<mpsc::Receiver<ServerEvent>>,
    loopback_only: bool,
}

impl Drop for TransceiverPeer {
    fn drop(&mut self) {
        self.dc_task.abort();
    }
}

impl TransceiverPeer {
    /// Creates the WebRTC peer connection matching `SkydiveTransceiver.LocalPeer`:
    /// - Video track `"screen"` with H.264 (`packetization-mode=1;level-asymmetry-allowed=1;profile-level-id=42e01f`)
    /// - Audio track with Opus 48 kHz stereo
    /// - Pre-negotiated DataChannel (`negotiated: Some(0)`, `ordered: true`, `label: ""`)
    pub async fn create(config: PeerConfig) -> Result<Self, TransceiverError> {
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

        let (tx, rx) = mpsc::channel(256);
        let inbound_tx = Arc::new(Mutex::new(Some(tx)));

        let gathering = Arc::new(watch::Sender::new(RTCIceGatheringState::New));
        let disconnected = Arc::new(watch::Sender::new(false));
        let handler = Arc::new(PeerEvents {
            gathering: Arc::clone(&gathering),
            disconnected: Arc::clone(&disconnected),
            inbound_tx: Arc::clone(&inbound_tx),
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
        let audio = if config.enable_audio {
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

        let dc_lifecycle = Arc::new(watch::Sender::new(ChannelLifecycle::Pending));
        let dc_poll = Arc::clone(&dc);
        let dc_lifecycle_clone = Arc::clone(&dc_lifecycle);
        let dc_disconnected = Arc::clone(&disconnected);
        let dc_inbound_tx = Arc::clone(&inbound_tx);
        let dc_task = tokio::spawn(async move {
            while let Some(event) = dc_poll.poll().await {
                match event {
                    DataChannelEvent::OnOpen => {
                        info!("Skydive WebRTC DataChannel (id=0) opened");
                        dc_lifecycle_clone.send_replace(ChannelLifecycle::Open);
                    }
                    DataChannelEvent::OnMessage(msg) => {
                        let sender = dc_inbound_tx.lock().ok().and_then(|guard| guard.clone());
                        let Some(tx) = sender else {
                            continue;
                        };
                        match ServerEvent::parse_wire(&msg.data) {
                            Ok(ev) => {
                                if tx.send(ev).await.is_err() {
                                    debug!("Inbound event receiver dropped");
                                }
                            }
                            Err(err) => {
                                warn!("Rejected inbound Skydive event: {err}");
                            }
                        }
                    }
                    DataChannelEvent::OnClose => {
                        info!("Skydive WebRTC DataChannel (id=0) closed");
                        dc_lifecycle_clone.send_replace(ChannelLifecycle::Closed);
                        dc_disconnected.send_replace(true);
                        if let Ok(mut guard) = dc_inbound_tx.lock() {
                            guard.take();
                        }
                        break;
                    }
                    _ => {}
                }
            }
            dc_lifecycle_clone.send_replace(ChannelLifecycle::Closed);
            dc_disconnected.send_replace(true);
            if let Ok(mut guard) = dc_inbound_tx.lock() {
                guard.take();
            }
        });

        Ok(Self {
            pc,
            dc,
            video,
            audio,
            dc_lifecycle,
            disconnected,
            gathering,
            dc_task,
            inbound_tx,
            inbound_events: Some(rx),
            loopback_only: config.loopback_only,
        })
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
        if self.dc.ready_state().await.is_ok_and(|s| s == RTCDataChannelState::Open) {
            return Ok(());
        }
        let mut lifecycle = self.dc_lifecycle.subscribe();
        let state = tokio::time::timeout(timeout, lifecycle.wait_for(|s| *s != ChannelLifecycle::Pending))
            .await
            .map_err(|_| TransceiverError::Timeout("Transceiver data channel open"))?
            .map_err(|_| TransceiverError::DataChannelClosed)?;
        match *state {
            ChannelLifecycle::Open => Ok(()),
            ChannelLifecycle::Closed | ChannelLifecycle::Pending => Err(TransceiverError::DataChannelClosed),
        }
    }

    pub fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<ServerEvent>> {
        self.inbound_events.take()
    }

    pub(crate) async fn wait_for_disconnect(&self) {
        let mut disconnected = self.disconnected.subscribe();
        let _ = disconnected.wait_for(|closed| *closed).await;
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
        self.disconnected.send_replace(true);
        if let Ok(mut guard) = self.inbound_tx.lock() {
            guard.take();
        }
        let _ = self.dc.close().await;
        self.pc.close().await?;
        Ok(())
    }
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
}
