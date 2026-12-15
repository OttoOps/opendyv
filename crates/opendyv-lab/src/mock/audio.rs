use std::f32::consts::TAU;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use opus_pure::{Application, OpusDecoder, OpusEncoder};
use rtc::peer_connection::configuration::media_engine::MIME_TYPE_OPUS;
use rtc::rtp::codec::opus::OpusPacket;
use rtc::rtp::packetizer::Depacketizer;
use rtc::rtp_transceiver::rtp_sender::RtpCodecKind;
use tokio::sync::{mpsc, watch};
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};

use super::peer::PeerObservation;

/// Errors kept per track; later ones only raise `error_count`.
pub const MAX_AUDIO_ERRORS: usize = 32;
pub const MOCK_OPUS_SAMPLE_RATE: u32 = 48_000;
pub const MOCK_OPUS_CHANNELS: usize = 2;
pub const MOCK_OPUS_FRAME_SAMPLES_PER_CHANNEL: usize = 960;
pub const MOCK_OPUS_FRAME_DURATION: Duration = Duration::from_millis(20);
const MAX_OPUS_PACKET_BYTES: usize = 8_192;
const MAX_OPUS_FRAME_SAMPLES_PER_CHANNEL: usize = 5_760;
const DECODE_QUEUE: usize = 128;

/// What the peer received and decoded on one inbound audio track.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct AudioObservation {
    /// The peer connection that received the track, numbered from 0 in the order the peer began answering offers.
    pub connection: u64,
    pub track_id: String,
    pub mime_type: String,
    pub rtp_packets: usize,
    /// Opus packets that decoded to PCM frames.
    pub frames: usize,
    /// Total decoded PCM samples per channel across all decoded frames.
    pub decoded_samples_per_channel: usize,
    /// Peak absolute sample amplitude (`0.0..=1.0`) of the newest decoded frame.
    pub last_peak_amplitude: Option<f32>,
    /// Root-mean-square amplitude of the newest decoded frame.
    pub last_rms: Option<f32>,
    /// Opus packets dropped because the blocking decoder queue was full (keeps RTP draining non-blockingly).
    pub dropped_packets: usize,
    /// Every depacketizing or decoding failure, including the ones past `errors`.
    pub error_count: usize,
    /// The first `MAX_AUDIO_ERRORS` failures, in order.
    pub errors: Vec<String>,
    /// The track ended and every packet queued from it went through the decoder.
    pub closed: bool,
}

impl AudioObservation {
    fn record_error(&mut self, error: String) {
        self.error_count += 1;
        if self.errors.len() < MAX_AUDIO_ERRORS {
            self.errors.push(error);
        }
    }
}

/// Encodes `frames` consecutive 20 ms stereo 48 kHz Opus packets containing a continuous-phase sine tone.
pub fn encode_synthetic_opus_tone(freq_hz: f32, amplitude: f32, frames: usize) -> anyhow::Result<Vec<Bytes>> {
    let mut encoder = OpusEncoder::new(MOCK_OPUS_SAMPLE_RATE as i32, MOCK_OPUS_CHANNELS, Application::Voip)
        .map_err(|err| anyhow::anyhow!("failed to create synthetic Opus encoder: {err}"))?;
    let amp = if amplitude.is_finite() { amplitude.clamp(0.0, 1.0) } else { 0.0 };
    let freq = if freq_hz.is_finite() && freq_hz >= 0.0 { freq_hz } else { 440.0 };
    let mut pcm = vec![0.0f32; MOCK_OPUS_FRAME_SAMPLES_PER_CHANNEL * MOCK_OPUS_CHANNELS];
    let mut encoded_buf = vec![0u8; MAX_OPUS_PACKET_BYTES];
    let mut packets = Vec::with_capacity(frames);
    let mut sample_index: u64 = 0;

    for _ in 0..frames {
        for frame in pcm.as_chunks_mut::<MOCK_OPUS_CHANNELS>().0 {
            let phase = TAU * freq * (sample_index as f32 / MOCK_OPUS_SAMPLE_RATE as f32);
            let sample = amp * phase.sin();
            frame[0] = sample;
            frame[1] = sample;
            sample_index += 1;
        }
        let len = encoder
            .encode(&pcm, MOCK_OPUS_FRAME_SAMPLES_PER_CHANNEL, &mut encoded_buf)
            .map_err(|err| anyhow::anyhow!("failed to encode synthetic Opus frame: {err}"))?;
        packets.push(Bytes::copy_from_slice(&encoded_buf[..len]));
    }
    Ok(packets)
}

/// Starts receiving `track` if it is audio: RTP is depacketized as Opus on a task and decoded
/// with `opus-pure` on a blocking thread, both reporting into `observed.audio`. `hold` is kept
/// until decoding ends.
pub(super) async fn watch_track(
    track: Arc<dyn TrackRemote>,
    connection: u64,
    observed: watch::Sender<PeerObservation>,
    hold: impl Send + 'static,
) {
    if track.kind().await != RtpCodecKind::Audio {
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
        index = o.audio.len();
        o.audio.push(AudioObservation {
            connection,
            track_id,
            mime_type: mime_type.clone(),
            ..AudioObservation::default()
        });
    });
    let report = Report { observed, index };
    if !mime_type.eq_ignore_ascii_case(MIME_TYPE_OPUS) {
        report.error(format!("unsupported audio codec {mime_type}"));
        tokio::spawn(async move {
            while let Some(event) = track.poll().await {
                match event {
                    TrackRemoteEvent::OnRtpPacket(_) => report.update(|a| a.rtp_packets += 1),
                    TrackRemoteEvent::OnEnded => break,
                    _ => {}
                }
            }
            report.update(|a| a.closed = true);
            drop(hold);
        });
        return;
    }

    let (packets_tx, packets_rx) = mpsc::channel(DECODE_QUEUE);
    let decoding = report.clone();
    tokio::task::spawn_blocking(move || {
        decode_packets(packets_rx, &decoding);
        decoding.update(|a| a.closed = true);
        drop(hold);
    });
    tokio::spawn(async move {
        let mut depacketizer = OpusPacket;
        while let Some(event) = track.poll().await {
            match event {
                TrackRemoteEvent::OnRtpPacket(packet) => {
                    report.update(|a| a.rtp_packets += 1);
                    if packet.payload.is_empty() || packet.payload.len() > MAX_OPUS_PACKET_BYTES {
                        report.error(format!("Opus RTP payload has invalid size {} bytes", packet.payload.len()));
                        continue;
                    }
                    match depacketizer.depacketize(&packet.payload) {
                        Ok(opus) => match packets_tx.try_send(opus) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_) | mpsc::error::TrySendError::Closed(_)) => {
                                // Keep draining `track.poll()` without blocking so webrtc's bounded
                                // remote-track queue never overflows and logs raw RTP payloads.
                                report.update(|a| a.dropped_packets += 1);
                            }
                        },
                        Err(err) => report.error(format!("Opus depacketizing failed: {err}")),
                    }
                }
                TrackRemoteEvent::OnEnded => break,
                _ => {}
            }
        }
    });
}

#[derive(Clone)]
struct Report {
    observed: watch::Sender<PeerObservation>,
    index: usize,
}

impl Report {
    fn update(&self, change: impl FnOnce(&mut AudioObservation)) {
        self.observed.send_modify(|o| change(&mut o.audio[self.index]));
    }

    fn error(&self, error: String) {
        self.update(|a| a.record_error(error));
    }
}

fn decode_packets(mut queued: mpsc::Receiver<Bytes>, report: &Report) {
    let mut decoder = match OpusDecoder::new(MOCK_OPUS_SAMPLE_RATE as i32, MOCK_OPUS_CHANNELS) {
        Ok(decoder) => decoder,
        Err(err) => return report.error(format!("starting the Opus decoder failed: {err}")),
    };
    let mut decode_buf = vec![0.0f32; MAX_OPUS_FRAME_SAMPLES_PER_CHANNEL * MOCK_OPUS_CHANNELS];
    while let Some(packet) = queued.blocking_recv() {
        match decoder.decode(&packet, MAX_OPUS_FRAME_SAMPLES_PER_CHANNEL, &mut decode_buf) {
            Ok(samples_per_channel) => {
                let total = samples_per_channel * MOCK_OPUS_CHANNELS;
                let slice = &decode_buf[..total];
                let mut peak = 0.0f32;
                let mut sum_sq = 0.0f64;
                for &sample in slice {
                    let s = if sample.is_finite() { sample.clamp(-1.0, 1.0) } else { 0.0 };
                    peak = peak.max(s.abs());
                    sum_sq += f64::from(s) * f64::from(s);
                }
                let rms = if total > 0 { (sum_sq / total as f64).sqrt() as f32 } else { 0.0 };
                report.update(|a| {
                    a.frames += 1;
                    a.decoded_samples_per_channel += samples_per_channel;
                    a.last_peak_amplitude = Some(peak);
                    a.last_rms = Some(rms);
                });
            }
            Err(err) => report.error(format!("Opus decoding failed: {err}")),
        }
    }
}
