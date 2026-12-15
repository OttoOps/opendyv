use std::io::Cursor;
use std::net::IpAddr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{Notify, mpsc};
use tracing::{debug, info, warn};
use webrtc::api::APIBuilder;
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MIME_TYPE_H264, MIME_TYPE_OPUS, MediaEngine};
use webrtc::api::setting_engine::SettingEngine;
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::ice::mdns::MulticastDnsMode;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::rtp_transceiver::rtp_codec::{RTCRtpCodecCapability, RTCRtpCodecParameters, RTPCodecType};
use webrtc::sdp::SessionDescription;
use webrtc::sdp::description::common::Attribute;
use webrtc::track::track_local::TrackLocal;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;

use opendyv_protocol::{ClientEvent, DATACHANNEL_ID, DATACHANNEL_LABEL, ServerEvent, VIDEO_TRACK_ID};

use crate::TransceiverError;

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

pub struct TransceiverPeer {
    pc: Arc<RTCPeerConnection>,
    dc: Arc<RTCDataChannel>,
    video_track: Arc<TrackLocalStaticSample>,
    audio_track: Option<Arc<TrackLocalStaticSample>>,
    dc_open: Arc<Notify>,
    inbound_events: Option<mpsc::Receiver<ServerEvent>>,
    loopback_only: bool,
}

impl TransceiverPeer {
    /// Creates the WebRTC peer connection matching `SkydiveTransceiver.LocalPeer`:
    /// - Video track `"screen"` with H.264 (`packetization-mode=1;level-asymmetry-allowed=1;profile-level-id=42e01f`)
    /// - Audio track with Opus 48 kHz stereo
    /// - Pre-negotiated DataChannel (`negotiated: Some(0)`, `ordered: Some(true)`, `label: ""`)
    pub async fn create(config: PeerConfig) -> Result<Self, TransceiverError> {
        let mut m = MediaEngine::default();
        m.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    clock_rate: 48_000,
                    channels: 2,
                    sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                    rtcp_feedback: vec![],
                },
                payload_type: 111,
                ..Default::default()
            },
            RTPCodecType::Audio,
        )?;
        m.register_codec(
            RTCRtpCodecParameters {
                capability: RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_H264.to_owned(),
                    clock_rate: 90_000,
                    channels: 0,
                    sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".to_owned(),
                    rtcp_feedback: vec![],
                },
                payload_type: 102,
                ..Default::default()
            },
            RTPCodecType::Video,
        )?;

        let mut registry = Registry::new();
        registry = register_default_interceptors(registry, &mut m)?;

        let ice_servers = if config.loopback_only { vec![] } else { config.ice_servers.clone() };
        let mut settings = SettingEngine::default();
        settings.set_include_loopback_candidate(ice_servers.is_empty());
        if config.loopback_only {
            settings.set_ip_filter(Box::new(|ip: IpAddr| ip.is_loopback()));
            settings.set_ice_multicast_dns_mode(MulticastDnsMode::Disabled);
        }

        let api = APIBuilder::new()
            .with_media_engine(m)
            .with_interceptor_registry(registry)
            .with_setting_engine(settings)
            .build();

        let rtc_config = RTCConfiguration {
            ice_servers: if ice_servers.is_empty() {
                vec![]
            } else {
                vec![RTCIceServer { urls: ice_servers, ..Default::default() }]
            },
            ..Default::default()
        };

        let pc = Arc::new(api.new_peer_connection(rtc_config).await?);

        // Local H.264 screen video track (track ID = "screen")
        let video_track = Arc::new(TrackLocalStaticSample::new(
            RTCRtpCodecCapability {
                mime_type: MIME_TYPE_H264.to_owned(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line: "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".to_owned(),
                rtcp_feedback: vec![],
            },
            VIDEO_TRACK_ID.to_owned(),
            "skydive".to_owned(),
        ));
        pc.add_track(Arc::clone(&video_track) as Arc<dyn TrackLocal + Send + Sync>).await?;

        // Local Opus 48 kHz stereo audio track (optional)
        let audio_track = if config.enable_audio {
            let track = Arc::new(TrackLocalStaticSample::new(
                RTCRtpCodecCapability {
                    mime_type: MIME_TYPE_OPUS.to_owned(),
                    clock_rate: 48_000,
                    channels: 2,
                    sdp_fmtp_line: "minptime=10;useinbandfec=1".to_owned(),
                    rtcp_feedback: vec![],
                },
                "audio".to_owned(),
                "skydive".to_owned(),
            ));
            pc.add_track(Arc::clone(&track) as Arc<dyn TrackLocal + Send + Sync>).await?;
            Some(track)
        } else {
            None
        };

        // Pre-negotiated DataChannel matching `SkydiveTransceiver.LocalPeer`:
        // setIsNegotiated: true, setChannelId: 0, label: ""
        let dc_init =
            RTCDataChannelInit { ordered: Some(true), negotiated: Some(DATACHANNEL_ID), ..Default::default() };
        let dc = pc.create_data_channel(DATACHANNEL_LABEL, Some(dc_init)).await?;

        let dc_open = Arc::new(Notify::new());
        let dc_open_clone = Arc::clone(&dc_open);
        dc.on_open(Box::new(move || {
            info!("Skydive WebRTC DataChannel (id=0) opened");
            dc_open_clone.notify_waiters();
            Box::pin(async {})
        }));

        let (tx, rx) = mpsc::channel(256);
        dc.on_message(Box::new(move |msg: DataChannelMessage| {
            let tx = tx.clone();
            Box::pin(async move {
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
            })
        }));

        pc.on_peer_connection_state_change(Box::new(|state: RTCPeerConnectionState| {
            info!("WebRTC peer connection state: {state}");
            Box::pin(async {})
        }));
        pc.on_ice_connection_state_change(Box::new(|state| {
            debug!("WebRTC ICE connection state: {state}");
            Box::pin(async {})
        }));

        Ok(Self {
            pc,
            dc,
            video_track,
            audio_track,
            dc_open,
            inbound_events: Some(rx),
            loopback_only: config.loopback_only,
        })
    }

    /// Creates a local SDP offer and waits for ICE gathering (up to `gather_timeout`).
    pub async fn create_offer_sdp(&self, gather_timeout: Duration) -> Result<String, TransceiverError> {
        let offer = self.pc.create_offer(None).await?;
        let mut gather_complete = self.pc.gathering_complete_promise().await;
        self.pc.set_local_description(offer).await?;

        let _ = tokio::time::timeout(gather_timeout, gather_complete.recv()).await;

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
        Ok(())
    }

    pub async fn wait_for_data_channel_open(&self, timeout: Duration) -> Result<(), TransceiverError> {
        if self.dc.ready_state() == webrtc::data_channel::data_channel_state::RTCDataChannelState::Open {
            return Ok(());
        }
        tokio::time::timeout(timeout, self.dc_open.notified())
            .await
            .map_err(|_| TransceiverError::Timeout("Transceiver data channel open"))
    }

    pub fn take_event_receiver(&mut self) -> Option<mpsc::Receiver<ServerEvent>> {
        self.inbound_events.take()
    }

    pub async fn send_event(&self, event: &ClientEvent) -> Result<(), TransceiverError> {
        let bytes = event.to_wire_bytes()?;
        let text =
            String::from_utf8(bytes).map_err(|e| TransceiverError::InvalidAnswer(format!("non-UTF-8 JSON: {e}")))?;
        self.dc.send_text(text).await?;
        Ok(())
    }

    /// Pushes one H.264 Annex-B encoded desktop frame onto the `"screen"` WebRTC video track.
    pub async fn write_h264_frame(&self, annex_b: Bytes, duration: Duration) -> Result<(), TransceiverError> {
        self.video_track.write_sample(&Sample { data: annex_b, duration, ..Default::default() }).await?;
        Ok(())
    }

    /// Pushes one Opus-encoded audio packet onto the outbound audio track.
    pub async fn write_opus_frame(&self, opus_packet: Bytes, duration: Duration) -> Result<(), TransceiverError> {
        if let Some(track) = &self.audio_track {
            track.write_sample(&Sample { data: opus_packet, duration, ..Default::default() }).await?;
        }
        Ok(())
    }

    pub async fn close(&self) -> Result<(), TransceiverError> {
        let _ = self.dc.close().await;
        self.pc.close().await?;
        Ok(())
    }
}

/// Parses `sdp` and drops every ICE candidate whose address is not a loopback IP, judging each by the
/// same field ICE reads, so a peer limited to loopback never checks a pair that leaves the host.
pub fn loopback_candidates_only(sdp: &str) -> Result<String, webrtc::Error> {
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
