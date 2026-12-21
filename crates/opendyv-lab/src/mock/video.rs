use std::sync::Arc;
use std::time::Instant;

use bytes::{Bytes, BytesMut};
use openh264::decoder::{DecodedYUV, Decoder};
use openh264::formats::YUVSource;
use rtc::peer_connection::configuration::media_engine::MIME_TYPE_H264;
use rtc::rtp::codec::h264::H264Packet;
use rtc::rtp::packet::Packet;
use rtc::rtp::packetizer::Depacketizer;
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use tokio::sync::{mpsc, watch};
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};

use super::peer::PeerObservation;
use crate::fiducial::Frame;

/// One decoded H.264 video frame presented to a [`VideoFrameInspector`] on the decode thread.
pub struct DecodedVideoFrame<'a> {
    /// 1-based count of decoded frames on this track.
    pub index: usize,
    /// Whether this frame's Annex-B access unit carried an IDR slice.
    pub is_idr: bool,
    /// Monotonic timestamp recorded when the first RTP packet of this access unit arrived on the
    /// loopback track (before depacketization, channel queueing, or OpenH264 decoding).
    pub first_rtp_at: Instant,
    pub width: usize,
    pub height: usize,
    pub mean_luma: f64,
    pub rgb: &'a Frame,
    pub yuv: &'a DecodedYUV<'a>,
}

#[derive(Debug, Clone)]
pub(super) struct TimedAccessUnit {
    pub(super) data: Bytes,
    pub(super) first_rtp_at: Instant,
}

pub type VideoFrameInspector = Arc<dyn Fn(&DecodedVideoFrame<'_>) -> anyhow::Result<()> + Send + Sync>;

/// Errors kept per track; later ones only raise `error_count`.
pub const MAX_VIDEO_ERRORS: usize = 32;
const MAX_ACCESS_UNIT_BYTES: usize = 8 * 1024 * 1024;
const DECODE_QUEUE: usize = 64;
const IDR_NALU_TYPE: u8 = 5;
const STAP_A_NALU_TYPE: u8 = 24;
const FU_A_NALU_TYPE: u8 = 28;
/// How far behind the expected sequence number a packet may be to count as late; anything further is a forward gap.
const LATE_WINDOW: u16 = 1024;

/// What the peer received and decoded on one inbound video track.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct VideoObservation {
    /// The peer connection that received the track, numbered from 0 in the order the peer began answering offers.
    pub connection: u64,
    pub track_id: String,
    pub mime_type: String,
    pub rtp_packets: usize,
    /// Access units that decoded to a picture.
    pub frames: usize,
    /// Decoded frames whose access unit carried an IDR slice.
    pub keyframes: usize,
    /// Width and height of the newest decoded frame.
    pub dimensions: Option<(usize, usize)>,
    pub rgb: Option<Arc<Frame>>,
    pub latest_frame_first_rtp_at: Option<Instant>,
    /// Mean luma (Y) over the visible area of the newest decoded frame.
    pub mean_luma: Option<f64>,
    /// Every depacketizing or decoding failure, including the ones past `errors`.
    pub error_count: usize,
    /// The first `MAX_VIDEO_ERRORS` failures, in order.
    pub errors: Vec<String>,
    /// The track ended and every access unit rebuilt from it went through the decoder.
    pub closed: bool,
}

impl VideoObservation {
    fn record_error(&mut self, error: String) {
        self.error_count += 1;
        if self.errors.len() < MAX_VIDEO_ERRORS {
            self.errors.push(error);
        }
    }
}

/// Starts receiving `track` if it is video: RTP is rebuilt into Annex-B access units on a task and decoded with
/// OpenH264 on a blocking thread, both reporting into `observed.video`. `hold` is kept until decoding ends.
pub(super) async fn watch_track(
    track: Arc<dyn TrackRemote>,
    connection: u64,
    observed: watch::Sender<PeerObservation>,
    hold: impl Send + 'static,
    check: Option<VideoFrameInspector>,
) {
    if track.kind().await != RtpCodecKind::Video {
        return;
    }
    let track_id = track.track_id().await;
    let mime_type = track
        .codings()
        .await
        .into_iter()
        .map(|coding| coding.codec.mime_type)
        .find(|mime| !mime.is_empty())
        .unwrap_or_default();
    let mut index = 0;
    observed.send_modify(|o| {
        index = o.video.len();
        o.video.push(VideoObservation {
            connection,
            track_id,
            mime_type: mime_type.clone(),
            ..VideoObservation::default()
        });
    });
    let report = Report { observed, index };
    if !mime_type.eq_ignore_ascii_case(MIME_TYPE_H264) {
        report.error(format!("unsupported video codec {mime_type}"));
        tokio::spawn(async move {
            while let Some(event) = track.poll().await {
                match event {
                    TrackRemoteEvent::OnRtpPacket(_) => report.update(|v| v.rtp_packets += 1),
                    TrackRemoteEvent::OnEnded => break,
                    _ => {}
                }
            }
            report.update(|v| v.closed = true);
            drop(hold);
        });
        return;
    }

    let (units, queued) = mpsc::channel(DECODE_QUEUE);
    let decoding = report.clone();
    tokio::task::spawn_blocking(move || {
        decode_units(queued, &decoding, check);
        decoding.update(|v| v.closed = true);
        drop(hold);
    });
    tokio::spawn(async move {
        let mut assembler = AccessUnits::default();
        while let Some(event) = track.poll().await {
            match event {
                TrackRemoteEvent::OnRtpPacket(packet) => {
                    let arrived_at = Instant::now();
                    report.update(|v| v.rtp_packets += 1);
                    for unit in assembler.push_timed(&packet, arrived_at) {
                        match unit {
                            Ok(unit) => {
                                if units.send(unit).await.is_err() {
                                    return;
                                }
                            }
                            Err(error) => report.error(error),
                        }
                    }
                }
                TrackRemoteEvent::OnEnded => break,
                _ => {}
            }
        }
        if let Some(error) = assembler.finish() {
            report.error(error);
        }
    });
}

#[derive(Clone)]
struct Report {
    observed: watch::Sender<PeerObservation>,
    index: usize,
}

impl Report {
    fn update(&self, change: impl FnOnce(&mut VideoObservation)) {
        self.observed.send_modify(|o| change(&mut o.video[self.index]));
    }

    fn error(&self, error: String) {
        self.update(|v| v.record_error(error));
    }
}

fn decode_units(mut queued: mpsc::Receiver<TimedAccessUnit>, report: &Report, check: Option<VideoFrameInspector>) {
    let mut decoder = match FrameDecoder::new() {
        Ok(decoder) => decoder,
        Err(error) => return report.error(error),
    };
    let mut frame_index = 0usize;
    while let Some(unit) = queued.blocking_recv() {
        let is_idr = has_idr(&unit.data);
        let first_rtp_at = unit.first_rtp_at;
        match decoder.decode_with(&unit.data, |picture| {
            let (width, height) = picture.dimensions();
            let stride = picture.strides().0;
            let luma: u64 =
                picture.y().chunks(stride).take(height).flat_map(|row| &row[..width]).map(|&y| u64::from(y)).sum();
            let pixels = (width * height).max(1);
            let mean_luma = luma as f64 / pixels as f64;
            let rgb = Frame::from_yuv(picture);
            frame_index += 1;
            let error = check.as_ref().and_then(|validate| {
                let view = DecodedVideoFrame {
                    index: frame_index,
                    is_idr,
                    first_rtp_at,
                    width,
                    height,
                    mean_luma,
                    rgb: &rgb,
                    yuv: picture,
                };
                validate(&view).err()
            });
            (DecodedFrame { width, height, mean_luma, rgb }, error)
        }) {
            Ok((frame, error)) => {
                report.update(|v| {
                    v.frames += 1;
                    v.latest_frame_first_rtp_at = Some(first_rtp_at);
                    if let Some(error) = error {
                        v.record_error(format!("frame {}: {error:#}", v.frames));
                    }
                    if is_idr {
                        v.keyframes += 1;
                    }
                    v.dimensions = Some((frame.width, frame.height));
                    v.mean_luma = Some(frame.mean_luma);
                    v.rgb = Some(Arc::new(frame.rgb));
                });
            }
            Err(error) => report.error(error),
        }
    }
}

/// Rebuilds H.264 access units from RTP packets: an access unit ends at the packet that carries the marker bit.
#[derive(Default)]
pub(super) struct AccessUnits {
    depacketizer: H264Packet,
    pending: BytesMut,
    /// Payload bytes fed to the depacketizer for the current access unit, fragments it still holds included.
    received: usize,
    /// A FU-A fragmented NAL has started and not yet ended.
    in_fragment: bool,
    timestamp: Option<u32>,
    first_rtp_at: Option<Instant>,
    next_sequence: Option<u16>,
    /// The current access unit lost data and is dropped when it ends.
    broken: bool,
}

impl AccessUnits {
    /// Feeds one packet, in arrival order, and returns each access unit it completed or lost.
    #[cfg(test)]
    pub(super) fn push(&mut self, packet: &Packet) -> Vec<Result<Bytes, String>> {
        self.push_timed(packet, Instant::now()).into_iter().map(|r| r.map(|u| u.data)).collect()
    }

    /// Feeds one packet with its monotonic arrival time and returns each access unit stamped with
    /// the arrival time of its first RTP packet.
    pub(super) fn push_timed(&mut self, packet: &Packet, arrived_at: Instant) -> Vec<Result<TimedAccessUnit, String>> {
        let mut out = Vec::new();
        let header = &packet.header;
        if let Some(expected) = self.next_sequence
            && expected.wrapping_sub(header.sequence_number).wrapping_sub(1) < LATE_WINDOW
        {
            out.push(Err(format!("late RTP packet {} ignored, expected {expected}", header.sequence_number)));
            return out;
        }
        let same_unit = self.timestamp == Some(header.timestamp);
        if let Some(previous) = self.timestamp.filter(|_| !same_unit) {
            out.push(Err(format!("access unit at RTP timestamp {previous} ended without a marker bit")));
            self.restart();
        }
        if let Some(expected) = self.next_sequence.filter(|seq| *seq != header.sequence_number) {
            out.push(Err(format!("RTP sequence gap: expected {expected}, got {}", header.sequence_number)));
            self.restart();
            self.broken = true;
        }
        self.next_sequence = Some(header.sequence_number.wrapping_add(1));
        self.timestamp = Some(header.timestamp);
        let first_rtp_at = *self.first_rtp_at.get_or_insert(arrived_at);

        if !self.broken {
            self.received += packet.payload.len();
            let nalus = if self.received > MAX_ACCESS_UNIT_BYTES {
                Err(format!("access unit exceeds {MAX_ACCESS_UNIT_BYTES} bytes"))
            } else {
                self.check_fragment(&packet.payload).and_then(|()| check_stap_a(&packet.payload)).and_then(|()| {
                    self.depacketizer
                        .depacketize(&packet.payload)
                        .map_err(|error| format!("H.264 depacketizing failed: {error}"))
                })
            };
            match nalus {
                Ok(nalus) => self.pending.extend_from_slice(&nalus),
                Err(error) => {
                    out.push(Err(error));
                    self.restart();
                    self.timestamp = Some(header.timestamp);
                    self.broken = true;
                }
            }
        }

        if header.marker {
            if self.in_fragment && !self.broken {
                out.push(Err("access unit ended inside a FU-A fragmented NAL".to_string()));
                self.broken = true;
            }
            let unit = self.pending.split().freeze();
            if !self.broken && !unit.is_empty() {
                out.push(Ok(TimedAccessUnit { data: unit, first_rtp_at }));
            }
            self.restart();
        }
        out
    }

    /// Ends the stream, reporting an access unit still waiting for its marker bit.
    pub(super) fn finish(&mut self) -> Option<String> {
        let timestamp = self.timestamp?;
        self.restart();
        Some(format!("access unit at RTP timestamp {timestamp} was unfinished when the track ended"))
    }

    /// Rejects a FU-A fragment that continues a NAL whose start this assembler never saw.
    fn check_fragment(&mut self, payload: &[u8]) -> Result<(), String> {
        let (Some(indicator), Some(header)) = (payload.first(), payload.get(1)) else {
            return Ok(());
        };
        if indicator & 0x1f != FU_A_NALU_TYPE {
            return Ok(());
        }
        let (start, end) = (header & 0x80 != 0, header & 0x40 != 0);
        if !start && !self.in_fragment {
            return Err("H.264 depacketizing failed: FU-A fragment without its start".to_string());
        }
        self.in_fragment = !end;
        Ok(())
    }

    fn restart(&mut self) {
        self.depacketizer = H264Packet::default();
        self.pending.clear();
        self.received = 0;
        self.in_fragment = false;
        self.timestamp = None;
        self.first_rtp_at = None;
        self.broken = false;
    }
}

/// Rejects a STAP-A packet whose last length field is cut short, which the depacketizer would index past.
fn check_stap_a(payload: &[u8]) -> Result<(), String> {
    if payload.first().is_none_or(|b| b & 0x1f != STAP_A_NALU_TYPE) {
        return Ok(());
    }
    let mut offset = 1;
    while offset < payload.len() {
        let Some(size) = payload.get(offset..offset + 2) else {
            return Err("H.264 depacketizing failed: STAP-A length field is truncated".to_string());
        };
        offset += 2 + usize::from(u16::from_be_bytes([size[0], size[1]]));
    }
    Ok(())
}

/// Whether an Annex-B access unit holds an IDR slice.
pub(super) fn has_idr(unit: &[u8]) -> bool {
    unit.windows(4).any(|w| w[..3] == [0, 0, 1] && w[3] & 0x1f == IDR_NALU_TYPE)
}

pub(super) struct DecodedFrame {
    pub width: usize,
    pub height: usize,
    pub mean_luma: f64,
    pub rgb: Frame,
}

pub(super) struct FrameDecoder(Decoder);

impl FrameDecoder {
    pub(super) fn new() -> Result<Self, String> {
        Decoder::new().map(Self).map_err(|error| format!("starting the OpenH264 decoder failed: {error}"))
    }

    /// Decodes one complete access unit and invokes `inspect` with the borrowed YUV picture.
    pub(super) fn decode_with<T>(
        &mut self,
        unit: &[u8],
        inspect: impl FnOnce(&DecodedYUV<'_>) -> T,
    ) -> Result<T, String> {
        let picture = self
            .0
            .decode(unit)
            .map_err(|error| format!("H.264 decoding failed: {error}"))?
            .ok_or_else(|| "H.264 access unit decoded to no picture".to_string())?;
        Ok(inspect(&picture))
    }

    /// Decodes one complete access unit, which must yield a picture.
    #[cfg(test)]
    pub(super) fn decode(&mut self, unit: &[u8]) -> Result<DecodedFrame, String> {
        self.decode_with(unit, |picture| {
            let (width, height) = picture.dimensions();
            let stride = picture.strides().0;
            let luma: u64 =
                picture.y().chunks(stride).take(height).flat_map(|row| &row[..width]).map(|&y| u64::from(y)).sum();
            let pixels = (width * height).max(1);
            DecodedFrame { width, height, mean_luma: luma as f64 / pixels as f64, rgb: Frame::from_yuv(picture) }
        })
    }
}

#[cfg(test)]
mod tests {
    use openh264::encoder::{Encoder, EncoderConfig};
    use openh264::formats::YUVBuffer;
    use rtc::rtp::codec::h264::H264Payloader;
    use rtc::rtp::header::Header;
    use rtc::rtp::packetizer::Payloader;

    use super::*;

    const MTU: usize = 100;

    fn frames(count: usize) -> Vec<Vec<u8>> {
        let (width, height) = (64, 48);
        let mut encoder =
            Encoder::with_api_config(openh264::OpenH264API::from_source(), EncoderConfig::new().skip_frames(false))
                .unwrap();
        (0..count)
            .map(|i| {
                let mut yuv = vec![128u8; width * height * 3 / 2];
                for (n, y) in yuv[..width * height].iter_mut().enumerate() {
                    let (col, row) = (n % width, n / width);
                    *y = ((col * 37 + row * 91 + i * 13) ^ (col * row)) as u8;
                }
                encoder.encode(&YUVBuffer::from_vec(yuv, width, height)).unwrap().to_vec()
            })
            .collect()
    }

    fn packetize(units: &[Vec<u8>]) -> Vec<Packet> {
        let mut payloader = H264Payloader::default();
        let mut sequence = 1000u16;
        let mut packets = Vec::new();
        for (i, unit) in units.iter().enumerate() {
            let payloads = payloader.payload(MTU, &Bytes::copy_from_slice(unit)).unwrap();
            let last = payloads.len() - 1;
            for (n, payload) in payloads.into_iter().enumerate() {
                let header = Header {
                    sequence_number: sequence,
                    timestamp: i as u32 * 3000,
                    marker: n == last,
                    ..Default::default()
                };
                sequence = sequence.wrapping_add(1);
                packets.push(Packet { header, payload });
            }
        }
        packets
    }

    fn assemble(packets: &[Packet]) -> Vec<Result<Bytes, String>> {
        let mut assembler = AccessUnits::default();
        packets.iter().flat_map(|packet| assembler.push(packet)).collect()
    }

    #[test]
    fn a_rejected_frame_is_reported_even_when_the_next_frame_passes() {
        let mut encoder =
            Encoder::with_api_config(openh264::OpenH264API::from_source(), EncoderConfig::new().skip_frames(false))
                .unwrap();
        let (tx, rx) = mpsc::channel(3);
        for luma in [235, 16, 235] {
            let mut pixels = vec![128; 64 * 48 * 3 / 2];
            pixels[..64 * 48].fill(luma);
            let unit = encoder.encode(&YUVBuffer::from_vec(pixels, 64, 48)).unwrap().to_vec();
            tx.try_send(TimedAccessUnit { data: unit.into(), first_rtp_at: Instant::now() }).unwrap();
        }
        drop(tx);
        let mut seen = PeerObservation::default();
        seen.video.push(VideoObservation::default());
        let report = Report { observed: watch::Sender::new(seen), index: 0 };
        decode_units(
            rx,
            &report,
            Some(Arc::new(|frame| {
                anyhow::ensure!(frame.rgb.pixel(0, 0).r > 200, "unexpected dark frame");
                Ok(())
            })),
        );
        let seen = report.observed.borrow();
        let video = &seen.video[0];
        assert_eq!(video.frames, 3);
        assert_eq!(video.error_count, 1);
        assert_eq!(video.errors, ["frame 2: unexpected dark frame"]);
    }

    #[test]
    fn rebuilt_access_units_decode_to_every_frame() {
        let units = frames(3);
        let packets = packetize(&units);
        assert!(packets.len() > units.len(), "the first frame should span several packets");

        let rebuilt = assemble(&packets);

        assert_eq!(rebuilt.len(), 3, "{rebuilt:?}");
        let mut decoder = FrameDecoder::new().unwrap();
        for (i, unit) in rebuilt.into_iter().enumerate() {
            let unit = unit.unwrap();
            assert_eq!(has_idr(&unit), i == 0);
            let frame = decoder.decode(&unit).unwrap();
            assert_eq!((frame.width, frame.height), (64, 48));
        }
    }

    #[test]
    fn a_lost_packet_drops_its_access_unit_and_reports_the_gap() {
        let units = frames(2);
        let mut packets = packetize(&units);
        assert!(!packets[1].header.marker && !packets[2].header.marker, "the first frame should span 3+ packets");
        packets.remove(1);

        let rebuilt = assemble(&packets);

        assert!(matches!(&rebuilt[0], Err(e) if e.contains("sequence gap")), "{rebuilt:?}");
        assert_eq!(rebuilt.iter().filter(|unit| unit.is_ok()).count(), 1, "{rebuilt:?}");
        assert!(!has_idr(rebuilt.last().unwrap().as_ref().unwrap()));
    }

    #[test]
    fn a_lost_marker_packet_drops_both_access_units_it_may_belong_to() {
        let units = frames(3);
        let mut packets = packetize(&units);
        let first_marker = packets.iter().position(|p| p.header.marker).unwrap();
        packets.remove(first_marker);

        let rebuilt = assemble(&packets);

        assert!(matches!(&rebuilt[0], Err(e) if e.contains("without a marker bit")), "{rebuilt:?}");
        assert!(matches!(&rebuilt[1], Err(e) if e.contains("sequence gap")), "{rebuilt:?}");
        assert_eq!(rebuilt.len(), 3, "{rebuilt:?}");
        assert_eq!(rebuilt[2].as_ref().unwrap(), &Bytes::from(units[2].clone()));
    }

    #[test]
    fn a_late_packet_is_reported_and_leaves_the_current_access_unit_intact() {
        let units = frames(2);
        let mut packets = packetize(&units);
        let first_marker = packets.iter().position(|p| p.header.marker).unwrap();
        let late = packets[0].clone();
        packets.insert(first_marker + 2, late);

        let rebuilt = assemble(&packets);

        assert!(matches!(&rebuilt[1], Err(e) if e.contains("late RTP packet")), "{rebuilt:?}");
        assert_eq!(rebuilt.len(), 3, "{rebuilt:?}");
        assert_eq!(rebuilt[0].as_ref().unwrap(), &Bytes::from(units[0].clone()));
        assert_eq!(rebuilt[2].as_ref().unwrap(), &Bytes::from(units[1].clone()));
    }

    #[test]
    fn losing_the_first_packet_of_an_access_unit_drops_it() {
        let units = frames(2);
        let mut packets = packetize(&units);
        let first_marker = packets.iter().position(|p| p.header.marker).unwrap();
        packets.remove(first_marker + 1);

        let rebuilt = assemble(&packets);

        assert!(rebuilt.iter().any(|u| matches!(u, Err(e) if e.contains("sequence gap"))), "{rebuilt:?}");
        assert_eq!(rebuilt.iter().filter(|unit| unit.is_ok()).count(), 1, "{rebuilt:?}");
        assert!(has_idr(rebuilt[0].as_ref().unwrap()));
    }

    #[test]
    fn a_gap_too_large_to_be_late_resynchronizes() {
        let units = frames(3);
        let mut packets = packetize(&units);
        let first_marker = packets.iter().position(|p| p.header.marker).unwrap();
        for packet in &mut packets[first_marker + 1..] {
            packet.header.sequence_number = packet.header.sequence_number.wrapping_add(40_000);
        }

        let rebuilt = assemble(&packets);

        assert!(matches!(&rebuilt[1], Err(e) if e.contains("sequence gap")), "{rebuilt:?}");
        assert_eq!(rebuilt.len(), 3, "{rebuilt:?}");
        assert_eq!(rebuilt[2].as_ref().unwrap(), &Bytes::from(units[2].clone()));
    }

    #[test]
    fn a_fragment_without_its_start_is_rejected() {
        let header = Header { sequence_number: 1, timestamp: 0, marker: true, ..Default::default() };
        let packet = Packet { header, payload: Bytes::from_static(&[0x7c, 0x45, 0x01, 0x02]) };

        let rebuilt = AccessUnits::default().push(&packet);

        assert!(matches!(rebuilt.as_slice(), [Err(e)] if e.contains("without its start")), "{rebuilt:?}");
    }

    #[test]
    fn a_marker_inside_a_fragmented_nal_is_reported() {
        let header = Header { sequence_number: 1, timestamp: 0, marker: true, ..Default::default() };
        let packet = Packet { header, payload: Bytes::from_static(&[0x7c, 0x85, 0x01, 0x02]) };

        let rebuilt = AccessUnits::default().push(&packet);

        assert!(matches!(rebuilt.as_slice(), [Err(e)] if e.contains("inside a FU-A")), "{rebuilt:?}");
    }

    #[test]
    fn a_track_that_ends_mid_access_unit_reports_it() {
        let units = frames(1);
        let mut packets = packetize(&units);
        packets.pop();
        let mut assembler = AccessUnits::default();
        let rebuilt: Vec<_> = packets.iter().flat_map(|packet| assembler.push(packet)).collect();

        assert!(rebuilt.is_empty(), "{rebuilt:?}");
        assert!(assembler.finish().is_some_and(|e| e.contains("unfinished")));
        assert_eq!(assembler.finish(), None);
    }

    #[test]
    fn a_truncated_stap_a_is_an_error_not_a_panic() {
        let header = Header { sequence_number: 1, timestamp: 0, marker: true, ..Default::default() };
        let packet = Packet { header, payload: Bytes::from_static(&[0x78, 0x00, 0x02, 0x67, 0x42, 0x00]) };

        let rebuilt = AccessUnits::default().push(&packet);

        assert!(matches!(rebuilt.as_slice(), [Err(e)] if e.contains("STAP-A")), "{rebuilt:?}");
    }

    #[test]
    fn fragments_count_toward_the_access_unit_cap() {
        let mut assembler = AccessUnits::default();
        let mut errors = Vec::new();
        // Close earlier NAL units under rtc-rtp's 4 MiB per-NAL FU-A limit, then leave the final
        // NAL unit fragmented so its buffered fragments are what push the access unit past 8 MiB.
        const PACKETS_PER_NAL: u16 = 3000;
        let total_packets = (MAX_ACCESS_UNIT_BYTES / 1000) as u16;
        for sequence in 0..=total_packets {
            let mut payload = vec![0u8; 1000];
            let pos = sequence % PACKETS_PER_NAL;
            let in_final_nal = sequence >= PACKETS_PER_NAL * 2;
            let fu_header = if pos == 0 {
                0x85
            } else if !in_final_nal && pos == PACKETS_PER_NAL - 1 {
                0x45
            } else {
                0x05
            };
            payload[..2].copy_from_slice(&[0x7c, fu_header]);
            let header = Header { sequence_number: sequence, timestamp: 0, ..Default::default() };
            errors.extend(assembler.push(&Packet { header, payload: payload.into() }));
        }

        assert!(matches!(errors.as_slice(), [Err(e)] if e.contains("exceeds")), "{errors:?}");
    }

    #[test]
    fn an_access_unit_without_a_marker_is_reported() {
        let units = frames(2);
        let mut packets = packetize(&units);
        let first_marker = packets.iter().position(|p| p.header.marker).unwrap();
        packets[first_marker].header.marker = false;

        let rebuilt = assemble(&packets);

        assert!(matches!(&rebuilt[0], Err(e) if e.contains("without a marker bit")), "{rebuilt:?}");
        assert_eq!(rebuilt.iter().filter(|unit| unit.is_ok()).count(), 1, "{rebuilt:?}");
    }

    #[test]
    fn a_frame_with_no_reference_fails_to_decode() {
        let units = frames(2);
        let mut decoder = FrameDecoder::new().unwrap();

        assert!(decoder.decode(&units[1]).is_err());
    }

    #[test]
    fn errors_past_the_cap_are_counted() {
        let mut video = VideoObservation::default();
        for n in 0..MAX_VIDEO_ERRORS + 3 {
            video.record_error(format!("error {n}"));
        }
        assert_eq!(video.error_count, MAX_VIDEO_ERRORS + 3);
        assert_eq!(video.errors.len(), MAX_VIDEO_ERRORS);
    }

    #[test]
    fn push_timed_stamps_each_access_unit_with_its_first_packet_arrival() {
        use std::time::Duration;

        let units = frames(2);
        let packets = packetize(&units);
        let first_marker = packets.iter().position(|p| p.header.marker).unwrap();
        assert!(first_marker > 0, "first access unit should span multiple RTP packets");

        let t0 = Instant::now();
        let mut assembler = AccessUnits::default();
        let mut rebuilt = Vec::new();
        for (idx, packet) in packets.iter().enumerate() {
            let arrived_at = t0 + Duration::from_millis((idx as u64) * 5);
            rebuilt.extend(assembler.push_timed(packet, arrived_at));
        }

        assert_eq!(rebuilt.len(), 2);
        let first = rebuilt[0].as_ref().unwrap();
        let second = rebuilt[1].as_ref().unwrap();
        assert_eq!(first.first_rtp_at, t0);
        assert_eq!(second.first_rtp_at, t0 + Duration::from_millis(((first_marker + 1) as u64) * 5));
    }
}
