use std::collections::VecDeque;
use std::f64::consts::{FRAC_1_SQRT_2, PI};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, mpsc as std_mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::Bytes;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use cpal::{
    BufferSize, DeviceDirection, ErrorKind, FromSample, I24, Sample, SampleFormat, SizedSample, StreamConfig,
    SupportedBufferSize, SupportedStreamConfig, U24,
};
use opus_pure::{Application, OpusDecoder, OpusEncoder};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::{debug, warn};

use crate::PlatformError;
use crate::privacy::PrivacyPolicyHandle;

/// Skydive WebRTC Opus audio sample rate (48 kHz).
pub const OPUS_SAMPLE_RATE: u32 = 48_000;
/// Skydive WebRTC Opus channel count (stereo).
pub const OPUS_CHANNELS: u16 = 2;
/// Standard Opus packetization frame duration in milliseconds.
pub const OPUS_FRAME_DURATION_MS: u64 = 20;
/// Standard Opus packetization frame duration.
pub const OPUS_FRAME_DURATION: Duration = Duration::from_millis(OPUS_FRAME_DURATION_MS);
/// Number of PCM samples per channel in one 20 ms frame at 48 kHz.
pub const OPUS_FRAME_SAMPLES_PER_CHANNEL: usize = 960;
/// Number of interleaved stereo PCM samples in one 20 ms frame at 48 kHz.
pub const OPUS_FRAME_INTERLEAVED_SAMPLES: usize = OPUS_FRAME_SAMPLES_PER_CHANNEL * OPUS_CHANNELS as usize;
/// Upper bound on encoded or decoded Opus packet payload size (RFC 6716 maximum 120 ms frame fits well below 8 KiB).
pub const OPUS_MAX_PACKET_BYTES: usize = 8_192;
/// Maximum Opus decoded frame duration at 48 kHz (120 ms per RFC 6716).
pub const OPUS_MAX_FRAME_SAMPLES_PER_CHANNEL: usize = 5_760;

const MIN_SUPPORTED_SAMPLE_RATE: u32 = 8_000;
const MAX_SUPPORTED_SAMPLE_RATE: u32 = 384_000;
const DEFAULT_CAPTURE_CHANNEL_CAPACITY: usize = 64;
/// Upper bound on `AudioCaptureConfig::channel_capacity`, keeping Tokio bounded channel permits
/// and memory strictly bounded.
pub const MAX_CAPTURE_CHANNEL_CAPACITY: usize = 4_096;
const CAPTURE_CALLBACK_QUEUE_LIMIT: usize = 128;
const CAPTURE_RECEIVER_POLL_INTERVAL: Duration = Duration::from_millis(25);
const STARTUP_CANCEL_POLL_INTERVAL: Duration = Duration::from_millis(20);
const DEFAULT_STREAM_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const LOW_LATENCY_BUFFER_DURATION: Duration = Duration::from_millis(20);
const DEFAULT_PLAYBACK_BUFFER_DURATION: Duration = Duration::from_secs(2);
const MAX_PLAYBACK_BUFFER_DURATION: Duration = Duration::from_secs(10);
/// Expected packet loss percentage configured alongside `use_inband_fec` to match the SDP
/// `useinbandfec=1` hint (Opus embeds LBRR FEC when encoding in SILK/Hybrid modes where FEC is active).
const OPUS_FEC_EXPECTED_PACKET_LOSS_PERC: i32 = 5;
/// Largest `f32` strictly below `1.0`, avoiding overflow/wrap in `dasp_sample` integer conversions
/// (which assume `-1.0 <= s < 1.0`, notably `I24`/`U24`).
const MAX_POSITIVE_INT_SAMPLE_F32: f32 = 1.0_f32.next_down();
/// Anti-aliasing low-pass cutoff as a fraction of the target output sample rate when downsampling.
const DOWNSAMPLE_LPF_CUTOFF_RATIO: f64 = 0.40;
/// Q factors for a 6th-order (3-biquad) Butterworth low-pass filter.
const BUTTERWORTH_6TH_ORDER_QS: [f64; 3] = [0.517_638_090_205_041_5, FRAC_1_SQRT_2, 1.931_851_652_578_136_6];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceSummary {
    pub name: String,
    pub is_input: bool,
    pub is_default: bool,
}

/// Active native audio stream parameters negotiated with the OS audio backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioStreamFormat {
    pub sample_rate: u32,
    pub channels: u16,
    pub device_name: Option<String>,
}

/// One encoded 48 kHz stereo Opus packet ready for WebRTC transmission.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedAudioFrame {
    pub opus: Bytes,
    pub captured_at: Instant,
    pub duration: Duration,
    /// Complete 20 ms intervals lost before this packet to callback drops, encoding or channel backpressure.
    pub prev_dropped_packets: u16,
}

impl EncodedAudioFrame {
    pub fn new(opus: Bytes) -> Self {
        Self { opus, captured_at: Instant::now(), duration: OPUS_FRAME_DURATION, prev_dropped_packets: 0 }
    }
}

#[derive(Debug, Clone)]
pub struct AudioCaptureConfig {
    pub privacy: Option<PrivacyPolicyHandle>,
    /// Bounded capacity of the outbound encoded Opus frame channel.
    pub channel_capacity: usize,
    /// Timeout for stream preparation (host/device/config query and stream build) and waiting for
    /// the first audio callback after activation.
    ///
    /// If the timeout expires while still preparing, startup returns promptly and prevents the
    /// stream from ever activating. Once native `Stream::play()` activation has started, startup
    /// cancels the readiness wait and joins the worker thread to guarantee deterministic teardown
    /// of the live OS audio stream, so a synchronously stalled backend `play()` call can extend
    /// teardown beyond this duration.
    pub startup_timeout: Duration,
}

impl Default for AudioCaptureConfig {
    fn default() -> Self {
        Self {
            privacy: None,
            channel_capacity: DEFAULT_CAPTURE_CHANNEL_CAPACITY,
            startup_timeout: DEFAULT_STREAM_STARTUP_TIMEOUT,
        }
    }
}

#[derive(Debug, Clone)]
pub struct AudioPlaybackConfig {
    /// Maximum buffered decoded playback audio kept before dropping the oldest frames.
    pub max_buffer_duration: Duration,
    /// Timeout for stream preparation (host/device/config query and stream build) and waiting for
    /// the first audio callback after activation.
    ///
    /// If the timeout expires while still preparing, startup returns promptly and prevents the
    /// stream from ever activating. Once native `Stream::play()` activation has started, startup
    /// cancels the readiness wait and joins the worker thread to guarantee deterministic teardown
    /// of the live OS audio stream, so a synchronously stalled backend `play()` call can extend
    /// teardown beyond this duration.
    pub startup_timeout: Duration,
    /// Optional shared monotonic `audio_clear` epoch counter. When provided, `AudioPlaybackBuffer`
    /// rejects stale decodes during `push_opus_for_epoch` and flushes queued samples to silence
    /// inside the native output callback as soon as the counter advances.
    pub external_clear_epoch: Option<Arc<AtomicU64>>,
}

impl Default for AudioPlaybackConfig {
    fn default() -> Self {
        Self {
            max_buffer_duration: DEFAULT_PLAYBACK_BUFFER_DURATION,
            startup_timeout: DEFAULT_STREAM_STARTUP_TIMEOUT,
            external_clear_epoch: None,
        }
    }
}

fn device_name(device: &cpal::Device) -> Option<String> {
    device.description().ok().map(|d| d.name().to_owned())
}

fn try_default_host() -> Result<cpal::Host, PlatformError> {
    let mut last_err: Option<cpal::Error> = None;
    for host_id in cpal::available_hosts() {
        match cpal::host_from_id(host_id) {
            Ok(host) => return Ok(host),
            Err(err) => last_err = Some(err),
        }
    }
    match last_err {
        Some(err) => Err(PlatformError::AudioUnavailable(format!("audio host unavailable: {err}"))),
        None => Err(PlatformError::AudioUnavailable("no audio host available on this platform".into())),
    }
}

/// Probes available audio input/output devices across Linux (ALSA/PipeWire/PulseAudio),
/// Windows (WASAPI), and macOS (CoreAudio).
pub fn probe_audio_devices() -> Vec<AudioDeviceSummary> {
    #[cfg(target_os = "linux")]
    let host = match select_linux_audio_backend() {
        Ok(LinuxAudioBackend::DirectPulseAudio) => return probe_direct_pulseaudio_devices(),
        Ok(LinuxAudioBackend::Cpal(host)) => host,
        Err(_) => return Vec::new(),
    };
    #[cfg(not(target_os = "linux"))]
    let Ok(host) = try_default_host() else {
        return Vec::new();
    };
    let mut out = Vec::new();

    let default_in = host.default_input_device();
    let default_in_id = default_in.as_ref().and_then(|d| d.id().ok());
    let default_in_name = default_in.as_ref().and_then(device_name);

    let default_out = host.default_output_device();
    let default_out_id = default_out.as_ref().and_then(|d| d.id().ok());
    let default_out_name = default_out.as_ref().and_then(device_name);

    if let Ok(devs) = host.input_devices() {
        for d in devs {
            if let Some(name) = device_name(&d) {
                let is_default = match (&default_in_id, d.id().ok()) {
                    (Some(def_id), Some(dev_id)) => *def_id == dev_id,
                    _ => default_in_name.as_deref() == Some(name.as_str()),
                };
                out.push(AudioDeviceSummary { name, is_input: true, is_default });
            }
        }
    }
    if let Ok(devs) = host.output_devices() {
        for d in devs {
            if let Some(name) = device_name(&d) {
                let is_default = match (&default_out_id, d.id().ok()) {
                    (Some(def_id), Some(dev_id)) => *def_id == dev_id,
                    _ => default_out_name.as_deref() == Some(name.as_str()),
                };
                out.push(AudioDeviceSummary { name, is_input: false, is_default });
            }
        }
    }
    out
}

/// Passive Linux audio inventory parsed from `/proc/asound/pcm` paired with non-opening
/// `/dev/snd/pcmC*D*<c|p>` node accessibility counts.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct PassiveLinuxAudioInventory {
    pub devices: Vec<AudioDeviceSummary>,
    pub accessible_input_nodes: usize,
    pub accessible_output_nodes: usize,
}

#[cfg(target_os = "linux")]
const ALSA_CHAR_MAJOR: u32 = 116;

#[cfg(target_os = "linux")]
fn snd_node_is_accessible(path: &std::path::Path) -> bool {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::{FileTypeExt, MetadataExt};

    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.file_type().is_char_device() || libc::major(meta.rdev()) != ALSA_CHAR_MAJOR {
        return false;
    }
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a valid NUL-terminated path; `faccessat` checks effective R/W permissions
    // without opening the character device node.
    unsafe { libc::faccessat(libc::AT_FDCWD, c_path.as_ptr(), libc::R_OK | libc::W_OK, libc::AT_EACCESS) == 0 }
}

/// Parses Linux `/proc/asound/pcm` lines (`CC-DD: id : name : playback N : capture M`) into
/// passive audio inventory without opening any ALSA PCM or connecting to PipeWire/PulseAudio.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_proc_asound_pcm_with_access(
    contents: &str,
    mut is_node_accessible: impl FnMut(&std::path::Path) -> bool,
) -> PassiveLinuxAudioInventory {
    let mut out = PassiveLinuxAudioInventory::default();
    for line in contents.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some((dev_id, rest)) = trimmed.split_once(':') else {
            continue;
        };
        let dev_id = dev_id.trim();
        let card_dev = dev_id
            .split_once('-')
            .and_then(|(c, d)| Some((c.trim().parse::<u32>().ok()?, d.trim().parse::<u32>().ok()?)));
        let parts: Vec<&str> = rest.split(':').map(str::trim).collect();
        if parts.is_empty() {
            continue;
        }
        let label = parts.first().copied().filter(|s| !s.is_empty()).unwrap_or(dev_id);
        let name = format!("{label} ({dev_id})");

        let mut has_capture = false;
        let mut has_playback = false;
        for field in parts.iter().skip(1) {
            if let Some(count) = field.strip_prefix("capture").and_then(|s| s.trim().parse::<u32>().ok())
                && count > 0
            {
                has_capture = true;
            }
            if let Some(count) = field.strip_prefix("playback").and_then(|s| s.trim().parse::<u32>().ok())
                && count > 0
            {
                has_playback = true;
            }
        }

        if has_capture {
            out.devices.push(AudioDeviceSummary { name: name.clone(), is_input: true, is_default: false });
            if let Some((card, dev)) = card_dev
                && is_node_accessible(&std::path::PathBuf::from(format!("/dev/snd/pcmC{card}D{dev}c")))
            {
                out.accessible_input_nodes += 1;
            }
        }
        if has_playback {
            out.devices.push(AudioDeviceSummary { name, is_input: false, is_default: false });
            if let Some((card, dev)) = card_dev
                && is_node_accessible(&std::path::PathBuf::from(format!("/dev/snd/pcmC{card}D{dev}p")))
            {
                out.accessible_output_nodes += 1;
            }
        }
    }
    out
}

/// Passive, non-mutating audio device inventory for `opendyv doctor` on Linux.
///
/// Reads `/proc/asound/pcm` and checks `/dev/snd/pcmC*D*<c|p>` permissions via `faccessat`
/// instead of calling CPAL (`snd_pcm_open`), avoiding ALSA's `pipewire` plugin and preventing
/// systemd `pipewire.socket` activation.
#[cfg(target_os = "linux")]
pub(crate) fn probe_audio_devices_passive() -> PassiveLinuxAudioInventory {
    match std::fs::read_to_string("/proc/asound/pcm") {
        Ok(contents) => parse_proc_asound_pcm_with_access(&contents, snd_node_is_accessible),
        Err(_) => PassiveLinuxAudioInventory::default(),
    }
}

#[inline]
fn sanitize_sample(sample: f32) -> f32 {
    if sample.is_finite() { sample.clamp(-1.0, 1.0) } else { 0.0 }
}

fn validate_sample_rate(rate: u32, label: &str) -> Result<(), PlatformError> {
    if !(MIN_SUPPORTED_SAMPLE_RATE..=MAX_SUPPORTED_SAMPLE_RATE).contains(&rate) {
        return Err(PlatformError::Audio(format!(
            "unsupported {label} sample rate {rate} Hz (expected {MIN_SUPPORTED_SAMPLE_RATE}..={MAX_SUPPORTED_SAMPLE_RATE} Hz)"
        )));
    }
    Ok(())
}

fn validate_channels(channels: u16, label: &str) -> Result<(), PlatformError> {
    if channels == 0 {
        return Err(PlatformError::Audio(format!("{label} channel count must be at least 1")));
    }
    Ok(())
}

fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let r = a % b;
        a = b;
        b = r;
    }
    a.max(1)
}

/// Converts interleaved device samples of any `cpal::Sample` format into sanitized interleaved stereo `f32`.
pub fn mix_to_stereo_f32<T: Sample>(input: &[T], input_channels: u16, out: &mut Vec<f32>)
where
    f32: FromSample<T>,
{
    out.clear();
    let ch = usize::from(input_channels);
    if ch == 0 {
        return;
    }
    let frames = input.len() / ch;
    out.reserve(frames.saturating_mul(2));
    match ch {
        1 => {
            for &sample in &input[..frames] {
                let s = sanitize_sample(sample.to_sample::<f32>());
                out.push(s);
                out.push(s);
            }
        }
        2 => {
            for frame in input.as_chunks::<2>().0 {
                out.push(sanitize_sample(frame[0].to_sample::<f32>()));
                out.push(sanitize_sample(frame[1].to_sample::<f32>()));
            }
        }
        _ => {
            for frame in input.chunks_exact(ch) {
                out.push(sanitize_sample(frame[0].to_sample::<f32>()));
                out.push(sanitize_sample(frame[1].to_sample::<f32>()));
            }
        }
    }
}

/// Maps interleaved stereo `f32` samples to the target device channel layout.
pub fn map_stereo_to_device_channels(stereo: &[f32], output_channels: u16, out: &mut Vec<f32>) {
    out.clear();
    let ch = usize::from(output_channels);
    if ch == 0 {
        return;
    }
    let frames = stereo.len() / 2;
    out.reserve(frames.saturating_mul(ch));
    match ch {
        1 => {
            for frame in stereo.as_chunks::<2>().0 {
                let l = sanitize_sample(frame[0]);
                let r = sanitize_sample(frame[1]);
                out.push(sanitize_sample(0.5 * (l + r)));
            }
        }
        2 => {
            for frame in stereo.as_chunks::<2>().0 {
                out.push(sanitize_sample(frame[0]));
                out.push(sanitize_sample(frame[1]));
            }
        }
        _ => {
            for frame in stereo.as_chunks::<2>().0 {
                out.push(sanitize_sample(frame[0]));
                out.push(sanitize_sample(frame[1]));
                out.resize(out.len() + (ch - 2), 0.0);
            }
        }
    }
}

#[derive(Debug, Clone)]
struct StereoBiquad {
    b0: f64,
    b1: f64,
    b2: f64,
    a1: f64,
    a2: f64,
    z1: [f64; 2],
    z2: [f64; 2],
}

impl StereoBiquad {
    fn low_pass(sample_rate: f64, cutoff_hz: f64, q: f64) -> Self {
        let w0 = 2.0 * PI * cutoff_hz / sample_rate;
        let cos_w0 = w0.cos();
        let sin_w0 = w0.sin();
        let alpha = sin_w0 / (2.0 * q);
        let a0 = 1.0 + alpha;
        let b0 = ((1.0 - cos_w0) * 0.5) / a0;
        let b1 = (1.0 - cos_w0) / a0;
        let b2 = b0;
        let a1 = (-2.0 * cos_w0) / a0;
        let a2 = (1.0 - alpha) / a0;
        Self { b0, b1, b2, a1, a2, z1: [0.0; 2], z2: [0.0; 2] }
    }

    #[inline]
    fn process(&mut self, frame: [f64; 2]) -> [f64; 2] {
        let mut out = [0.0; 2];
        for ch in 0..2 {
            let x = frame[ch];
            let y = self.b0 * x + self.z1[ch];
            self.z1[ch] = self.b1 * x - self.a1 * y + self.z2[ch];
            self.z2[ch] = self.b2 * x - self.a2 * y;
            out[ch] = y;
        }
        out
    }

    fn reset(&mut self) {
        self.z1 = [0.0; 2];
        self.z2 = [0.0; 2];
    }
}

#[derive(Debug, Clone)]
struct AntiAliasLowPass {
    stages: [StereoBiquad; 3],
}

impl AntiAliasLowPass {
    fn new(input_rate: u32, output_rate: u32) -> Self {
        let fs = f64::from(input_rate);
        let cutoff = (DOWNSAMPLE_LPF_CUTOFF_RATIO * f64::from(output_rate)).min(0.45 * fs);
        Self {
            stages: [
                StereoBiquad::low_pass(fs, cutoff, BUTTERWORTH_6TH_ORDER_QS[0]),
                StereoBiquad::low_pass(fs, cutoff, BUTTERWORTH_6TH_ORDER_QS[1]),
                StereoBiquad::low_pass(fs, cutoff, BUTTERWORTH_6TH_ORDER_QS[2]),
            ],
        }
    }

    #[inline]
    fn process_frame(&mut self, frame: [f32; 2]) -> [f32; 2] {
        let mut sample = [f64::from(frame[0]), f64::from(frame[1])];
        for stage in &mut self.stages {
            sample = stage.process(sample);
        }
        [sanitize_sample(sample[0] as f32), sanitize_sample(sample[1] as f32)]
    }

    fn reset(&mut self) {
        for stage in &mut self.stages {
            stage.reset();
        }
    }
}

/// Stateful streaming resampler for interleaved stereo `f32` PCM.
///
/// Tracks fractional sample phase with exact integer rational arithmetic so output framing and
/// values are invariant across arbitrary callback chunk sizes, applies a 6th-order Butterworth
/// anti-aliasing low-pass filter when downsampling, and passes through directly when
/// `input_rate == output_rate`.
#[derive(Debug, Clone)]
pub struct StereoResampler {
    input_rate: u32,
    output_rate: u32,
    step_num: i128,
    step_den: i128,
    pos_num: i128,
    prev_frame: [f32; 2],
    has_prev: bool,
    low_pass: Option<AntiAliasLowPass>,
    filtered_scratch: Vec<[f32; 2]>,
}

impl StereoResampler {
    pub fn new(input_rate: u32, output_rate: u32) -> Result<Self, PlatformError> {
        validate_sample_rate(input_rate, "input")?;
        validate_sample_rate(output_rate, "output")?;
        let g = gcd_u32(input_rate, output_rate);
        let low_pass = (input_rate > output_rate).then(|| AntiAliasLowPass::new(input_rate, output_rate));
        Ok(Self {
            input_rate,
            output_rate,
            step_num: i128::from(input_rate / g),
            step_den: i128::from(output_rate / g),
            pos_num: 0,
            prev_frame: [0.0, 0.0],
            has_prev: false,
            low_pass,
            filtered_scratch: Vec::new(),
        })
    }

    pub fn input_rate(&self) -> u32 {
        self.input_rate
    }

    pub fn output_rate(&self) -> u32 {
        self.output_rate
    }

    pub fn reset(&mut self) {
        self.pos_num = 0;
        self.prev_frame = [0.0, 0.0];
        self.has_prev = false;
        if let Some(lpf) = &mut self.low_pass {
            lpf.reset();
        }
    }

    /// Resamples interleaved stereo `f32` frames from `input_stereo` and appends the result to `out`.
    pub fn process_interleaved(&mut self, input_stereo: &[f32], out: &mut Vec<f32>) {
        let frames = input_stereo.len() / 2;
        if frames == 0 {
            return;
        }
        if self.input_rate == self.output_rate {
            out.reserve(frames * 2);
            for frame in input_stereo.as_chunks::<2>().0 {
                out.push(sanitize_sample(frame[0]));
                out.push(sanitize_sample(frame[1]));
            }
            return;
        }

        self.filtered_scratch.clear();
        self.filtered_scratch.reserve(frames);
        if let Some(lpf) = &mut self.low_pass {
            for frame in input_stereo.as_chunks::<2>().0 {
                let sanitized = [sanitize_sample(frame[0]), sanitize_sample(frame[1])];
                self.filtered_scratch.push(lpf.process_frame(sanitized));
            }
        } else {
            for frame in input_stereo.as_chunks::<2>().0 {
                self.filtered_scratch.push([sanitize_sample(frame[0]), sanitize_sample(frame[1])]);
            }
        }

        let estimated =
            ((frames as u128 * self.step_den as u128).div_ceil(self.step_num as u128) as usize).saturating_add(2);
        out.reserve(estimated.saturating_mul(2));

        let frames_i128 = frames as i128;
        let den_f64 = self.step_den as f64;
        loop {
            let idx = self.pos_num.div_euclid(self.step_den);
            if idx + 1 >= frames_i128 {
                break;
            }
            if idx < 0 && !self.has_prev {
                self.pos_num = 0;
                continue;
            }
            let rem = self.pos_num.rem_euclid(self.step_den);
            let frac = (rem as f64 / den_f64) as f32;
            let a = if idx < 0 { self.prev_frame } else { self.filtered_scratch[idx as usize] };
            let b = self.filtered_scratch[(idx + 1) as usize];
            out.push(a[0] + (b[0] - a[0]) * frac);
            out.push(a[1] + (b[1] - a[1]) * frac);
            self.pos_num += self.step_num;
        }

        self.prev_frame = self.filtered_scratch[frames - 1];
        self.has_prev = true;
        self.pos_num = (self.pos_num - frames_i128 * self.step_den).max(-self.step_den);
    }
}

/// 48 kHz stereo Opus encoder producing 20 ms WebRTC packets.
pub struct OpusAudioEncoder {
    encoder: OpusEncoder,
    encode_buf: Vec<u8>,
    sanitized_frame: Vec<f32>,
}

impl OpusAudioEncoder {
    pub fn new() -> Result<Self, PlatformError> {
        let mut encoder = OpusEncoder::new(OPUS_SAMPLE_RATE as i32, usize::from(OPUS_CHANNELS), Application::Voip)
            .map_err(|err| PlatformError::Audio(format!("failed to create Opus encoder: {err}")))?;
        encoder.use_inband_fec = true;
        encoder.packet_loss_perc = OPUS_FEC_EXPECTED_PACKET_LOSS_PERC;
        Ok(Self {
            encoder,
            encode_buf: vec![0u8; OPUS_MAX_PACKET_BYTES],
            sanitized_frame: vec![0.0f32; OPUS_FRAME_INTERLEAVED_SAMPLES],
        })
    }

    /// Encodes one 20 ms (960 samples/channel, 1920 interleaved `f32`) 48 kHz stereo PCM frame.
    pub fn encode_frame(&mut self, stereo_48k_f32: &[f32]) -> Result<EncodedAudioFrame, PlatformError> {
        if stereo_48k_f32.len() != OPUS_FRAME_INTERLEAVED_SAMPLES {
            return Err(PlatformError::Audio(format!(
                "expected {OPUS_FRAME_INTERLEAVED_SAMPLES} interleaved stereo samples for a 20 ms Opus frame, got {}",
                stereo_48k_f32.len()
            )));
        }
        for (dst, &src) in self.sanitized_frame.iter_mut().zip(stereo_48k_f32.iter()) {
            *dst = sanitize_sample(src);
        }
        let encoded_len = self
            .encoder
            .encode(&self.sanitized_frame, OPUS_FRAME_SAMPLES_PER_CHANNEL, &mut self.encode_buf)
            .map_err(|err| PlatformError::Audio(format!("Opus encode failed: {err}")))?;
        Ok(EncodedAudioFrame::new(Bytes::copy_from_slice(&self.encode_buf[..encoded_len])))
    }

    pub fn reset(&mut self) -> Result<(), PlatformError> {
        self.encoder.reset_state().map_err(|err| PlatformError::Audio(format!("failed to reset Opus encoder: {err}")))
    }
}

trait FrameEncoder {
    fn encode_frame(&mut self, stereo_48k_f32: &[f32]) -> Result<EncodedAudioFrame, PlatformError>;
    fn reset(&mut self) -> Result<(), PlatformError>;
}

impl FrameEncoder for OpusAudioEncoder {
    fn encode_frame(&mut self, stereo_48k_f32: &[f32]) -> Result<EncodedAudioFrame, PlatformError> {
        OpusAudioEncoder::encode_frame(self, stereo_48k_f32)
    }

    fn reset(&mut self) -> Result<(), PlatformError> {
        OpusAudioEncoder::reset(self)
    }
}

/// 48 kHz stereo Opus decoder for inbound WebRTC audio packets.
pub struct OpusAudioDecoder {
    decoder: OpusDecoder,
    decode_buf: Vec<f32>,
}

impl OpusAudioDecoder {
    pub fn new() -> Result<Self, PlatformError> {
        let decoder = OpusDecoder::new(OPUS_SAMPLE_RATE as i32, usize::from(OPUS_CHANNELS))
            .map_err(|err| PlatformError::Audio(format!("failed to create Opus decoder: {err}")))?;
        Ok(Self { decoder, decode_buf: vec![0.0f32; OPUS_MAX_FRAME_SAMPLES_PER_CHANNEL * usize::from(OPUS_CHANNELS)] })
    }

    /// Decodes one Opus packet into interleaved 48 kHz stereo `f32` PCM.
    pub fn decode_packet(&mut self, opus_packet: &[u8]) -> Result<Vec<f32>, PlatformError> {
        let mut out = Vec::new();
        self.decode_packet_into(opus_packet, &mut out)?;
        Ok(out)
    }

    /// Decodes one Opus packet into `out` (clearing it first), returning decoded samples per channel.
    pub fn decode_packet_into(&mut self, opus_packet: &[u8], out: &mut Vec<f32>) -> Result<usize, PlatformError> {
        out.clear();
        if opus_packet.is_empty() {
            return Err(PlatformError::Audio("empty Opus packet".into()));
        }
        if opus_packet.len() > OPUS_MAX_PACKET_BYTES {
            return Err(PlatformError::Audio(format!(
                "Opus packet exceeds maximum size of {OPUS_MAX_PACKET_BYTES} bytes (got {})",
                opus_packet.len()
            )));
        }
        let samples_per_channel = self
            .decoder
            .decode(opus_packet, OPUS_MAX_FRAME_SAMPLES_PER_CHANNEL, &mut self.decode_buf)
            .map_err(|err| PlatformError::Audio(format!("Opus decode failed: {err}")))?;
        let total = samples_per_channel * usize::from(OPUS_CHANNELS);
        out.reserve(total);
        for &sample in &self.decode_buf[..total] {
            out.push(sanitize_sample(sample));
        }
        Ok(samples_per_channel)
    }

    pub fn reset(&mut self) -> Result<(), PlatformError> {
        self.decoder.reset_state().map_err(|err| PlatformError::Audio(format!("failed to reset Opus decoder: {err}")))
    }
}

/// Complete 20 ms stereo frames at the encoder input, including failed attempts.
/// Levels are linear full-scale amplitudes of the latest frame. Silence means digital zero.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AudioFrameDiagnostics {
    pub captured_frames: u64,
    pub silent_frames: u64,
    pub non_silent_frames: u64,
    pub last_peak: Option<f32>,
    pub last_rms: Option<f32>,
    pub encoded_packets: u64,
    pub encode_failures: u64,
}

impl AudioFrameDiagnostics {
    fn record_input(&mut self, pcm: &[f32]) {
        let mut peak = 0.0_f32;
        let mut energy = 0.0;
        for &sample in pcm {
            let sample = sanitize_sample(sample);
            peak = peak.max(sample.abs());
            energy += f64::from(sample).powi(2);
        }
        self.captured_frames += 1;
        self.last_peak = Some(peak);
        self.last_rms = Some((energy / pcm.len() as f64).sqrt() as f32);
        if peak == 0.0 {
            self.silent_frames += 1;
        } else {
            self.non_silent_frames += 1;
        }
    }
}

/// Cumulative stream counters. Callback chunks can span a fraction of a frame or several frames.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct AudioCaptureDiagnostics {
    pub callbacks: u64,
    pub last_callback_age: Option<Duration>,
    /// Device-rate sample frames before queueing, including dropped chunks.
    pub input_sample_frames: u64,
    /// Chunks lost to contention, eviction or shutdown before processing.
    pub callback_drops: u64,
    /// Callback chunks intentionally discarded before encoding by the microphone privacy policy.
    pub privacy_discards: u64,
    pub frames: AudioFrameDiagnostics,
    /// Encoded packets rejected by the output channel or discarded by the session at shutdown.
    pub channel_drops: u64,
}

/// Converts arbitrary device-rate/channel PCM chunks into framed 20 ms 48 kHz stereo Opus packets.
pub struct AudioCapturePipeline<E = OpusAudioEncoder> {
    input_channels: u16,
    resampler: StereoResampler,
    encoder: E,
    stereo_scratch: Vec<f32>,
    resampled_scratch: Vec<f32>,
    pending_pcm: Vec<f32>,
    diagnostics: AudioFrameDiagnostics,
    pending_gap: u16,
}

impl AudioCapturePipeline<OpusAudioEncoder> {
    pub fn new(input_sample_rate: u32, input_channels: u16) -> Result<Self, PlatformError> {
        Self::with_encoder(input_sample_rate, input_channels, OpusAudioEncoder::new()?)
    }
}

impl<E> AudioCapturePipeline<E> {
    fn with_encoder(input_sample_rate: u32, input_channels: u16, encoder: E) -> Result<Self, PlatformError> {
        validate_channels(input_channels, "capture")?;
        let resampler = StereoResampler::new(input_sample_rate, OPUS_SAMPLE_RATE)?;
        Ok(Self {
            input_channels,
            resampler,
            encoder,
            stereo_scratch: Vec::new(),
            resampled_scratch: Vec::new(),
            pending_pcm: Vec::with_capacity(OPUS_FRAME_INTERLEAVED_SAMPLES * 2),
            diagnostics: AudioFrameDiagnostics::default(),
            pending_gap: 0,
        })
    }

    pub fn diagnostics(&self) -> AudioFrameDiagnostics {
        self.diagnostics
    }

    pub fn pending_stereo_samples(&self) -> usize {
        self.pending_pcm.len()
    }
}

#[allow(private_bounds)]
impl<E: FrameEncoder> AudioCapturePipeline<E> {
    /// Feeds interleaved device samples of any `cpal::Sample` format and emits every complete 20 ms Opus packet.
    pub fn push_interleaved_samples<T: Sample>(
        &mut self,
        samples: &[T],
    ) -> Result<Vec<EncodedAudioFrame>, PlatformError>
    where
        f32: FromSample<T>,
    {
        mix_to_stereo_f32(samples, self.input_channels, &mut self.stereo_scratch);
        let stereo = std::mem::take(&mut self.stereo_scratch);
        let result = self.push_stereo_f32(&stereo);
        self.stereo_scratch = stereo;
        result
    }

    /// Feeds interleaved device-rate `f32` samples with `input_channels` channels and emits complete 20 ms Opus frames.
    pub fn push_interleaved_f32(&mut self, samples: &[f32]) -> Result<Vec<EncodedAudioFrame>, PlatformError> {
        self.push_interleaved_samples(samples)
    }

    /// Feeds already-mixed device-rate stereo `f32` samples and emits complete 20 ms Opus frames.
    /// On partial failure, returns the successful packets and counts each failed frame in diagnostics.
    pub fn push_stereo_f32(&mut self, stereo_samples: &[f32]) -> Result<Vec<EncodedAudioFrame>, PlatformError> {
        self.resampled_scratch.clear();
        self.resampler.process_interleaved(stereo_samples, &mut self.resampled_scratch);
        self.pending_pcm.extend_from_slice(&self.resampled_scratch);

        let mut frames = Vec::new();
        let mut last_error = None;
        let (chunks, tail) = self.pending_pcm.as_chunks::<OPUS_FRAME_INTERLEAVED_SAMPLES>();
        for pcm in chunks {
            self.diagnostics.record_input(pcm);
            match self.encoder.encode_frame(pcm) {
                Ok(mut frame) => {
                    frame.prev_dropped_packets = std::mem::take(&mut self.pending_gap);
                    self.diagnostics.encoded_packets += 1;
                    frames.push(frame);
                }
                Err(err) => {
                    self.diagnostics.encode_failures += 1;
                    self.pending_gap = self.pending_gap.saturating_add(1);
                    let _ = self.encoder.reset();
                    last_error = Some(err);
                }
            }
        }
        let consumed = self.pending_pcm.len() - tail.len();
        self.pending_pcm.drain(..consumed);
        if frames.is_empty()
            && let Some(err) = last_error
        {
            return Err(err);
        }
        Ok(frames)
    }

    pub fn reset(&mut self) -> Result<(), PlatformError> {
        self.pending_gap = 0;
        self.pending_pcm.clear();
        self.resampler.reset();
        self.encoder.reset()
    }
}

/// Independent cumulative counts. Samples are interleaved device samples. Silent samples
/// include padding and values below one 16-bit PCM step, including Opus silence noise.
/// A successful decode can still be discarded if a clear races with enqueue.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct AudioPlaybackSnapshot {
    pub decode_successes: u64,
    pub decode_failures: u64,
    pub stale_decode_skips: u64,
    pub stale_after_decode: u64,
    pub overflow_samples: u64,
    pub buffer_clears: u64,
    pub output_callbacks: u64,
    pub silent_samples: u64,
    pub non_silent_samples: u64,
    pub padding_samples: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioPlaybackSinkState {
    Running,
    Failed,
    Stopped,
    Unavailable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioPlaybackSinkSnapshot {
    pub state: AudioPlaybackSinkState,
    pub playback: AudioPlaybackSnapshot,
}

impl AudioPlaybackSinkSnapshot {
    pub fn from_start_error(error: &PlatformError) -> Self {
        let state = match error {
            PlatformError::AudioUnavailable(_) => AudioPlaybackSinkState::Unavailable,
            _ => AudioPlaybackSinkState::Failed,
        };
        Self { state, playback: AudioPlaybackSnapshot::default() }
    }
}

#[derive(Default)]
struct PlaybackCounters {
    decode_successes: AtomicU64,
    decode_failures: AtomicU64,
    stale_decode_skips: AtomicU64,
    stale_after_decode: AtomicU64,
    overflow_samples: AtomicU64,
    buffer_clears: AtomicU64,
    output_callbacks: AtomicU64,
    silent_samples: AtomicU64,
    non_silent_samples: AtomicU64,
    padding_samples: AtomicU64,
}

impl PlaybackCounters {
    fn record_output(&self, total: usize, drained: usize, non_silent: usize) {
        self.silent_samples.fetch_add((total - non_silent) as u64, Ordering::Relaxed);
        self.non_silent_samples.fetch_add(non_silent as u64, Ordering::Relaxed);
        self.padding_samples.fetch_add((total - drained) as u64, Ordering::Relaxed);
        self.output_callbacks.fetch_add(1, Ordering::Relaxed);
    }
}

struct PlaybackDecoderState {
    decoder: OpusAudioDecoder,
    resampler: StereoResampler,
    decoded_scratch: Vec<f32>,
    resampled_scratch: Vec<f32>,
    device_scratch: Vec<f32>,
    last_epoch: (u64, u64),
    #[cfg(test)]
    reset_count: usize,
}

struct PlaybackRing {
    shutdown_queue: Option<(usize, u64)>,
    samples: VecDeque<f32>,
    epoch: (u64, u64),
    server_epoch: Option<(u64, u64)>,
}

impl PlaybackRing {
    fn clear_for_epoch(&mut self, epoch: (u64, u64), counters: &PlaybackCounters) -> u64 {
        self.samples.clear();
        self.epoch = epoch;
        counters.buffer_clears.fetch_add(1, Ordering::Relaxed)
    }
}

struct AudioPlaybackBufferInner {
    counters: PlaybackCounters,
    output_sample_rate: u32,
    output_channels: u16,
    max_samples: usize,
    clear_epoch: AtomicU64,
    external_clear_epoch: Option<Arc<AtomicU64>>,
    decoder_state: Mutex<PlaybackDecoderState>,
    ring: Mutex<PlaybackRing>,
}

/// Thread-safe bounded playback buffer that decodes 48 kHz Opus packets, resamples to the output
/// device's native rate/channel layout, and flushes immediately on `clear()` or external epoch change.
#[derive(Clone)]
pub struct AudioPlaybackBuffer {
    inner: Arc<AudioPlaybackBufferInner>,
}

impl AudioPlaybackBuffer {
    pub fn new(
        output_sample_rate: u32,
        output_channels: u16,
        max_buffer_duration: Duration,
    ) -> Result<Self, PlatformError> {
        Self::new_with_clear_epoch(output_sample_rate, output_channels, max_buffer_duration, None)
    }

    pub fn new_with_clear_epoch(
        output_sample_rate: u32,
        output_channels: u16,
        max_buffer_duration: Duration,
        external_clear_epoch: Option<Arc<AtomicU64>>,
    ) -> Result<Self, PlatformError> {
        validate_sample_rate(output_sample_rate, "playback")?;
        validate_channels(output_channels, "playback")?;
        if max_buffer_duration.is_zero() {
            return Err(PlatformError::Audio("playback buffer duration must be non-zero".into()));
        }
        let capped_duration = max_buffer_duration.min(MAX_PLAYBACK_BUFFER_DURATION);
        let frames = ((u128::from(output_sample_rate) * capped_duration.as_nanos()) / 1_000_000_000).max(1) as usize;
        let ch = usize::from(output_channels);
        let max_samples = frames.saturating_mul(ch).max(ch);
        let initial_ext = external_clear_epoch.as_ref().map_or(0, |e| e.load(Ordering::Acquire));
        let initial_epoch = (0, initial_ext);

        let decoder = OpusAudioDecoder::new()?;
        let resampler = StereoResampler::new(OPUS_SAMPLE_RATE, output_sample_rate)?;
        Ok(Self {
            inner: Arc::new(AudioPlaybackBufferInner {
                counters: PlaybackCounters::default(),
                output_sample_rate,
                output_channels,
                max_samples,
                clear_epoch: AtomicU64::new(0),
                external_clear_epoch,
                decoder_state: Mutex::new(PlaybackDecoderState {
                    decoder,
                    resampler,
                    decoded_scratch: Vec::new(),
                    resampled_scratch: Vec::new(),
                    device_scratch: Vec::new(),
                    last_epoch: initial_epoch,
                    #[cfg(test)]
                    reset_count: 0,
                }),
                ring: Mutex::new(PlaybackRing {
                    shutdown_queue: None,
                    samples: VecDeque::with_capacity(max_samples.min(OPUS_SAMPLE_RATE as usize * ch)),
                    epoch: initial_epoch,
                    server_epoch: None,
                }),
            }),
        })
    }

    pub fn snapshot(&self) -> AudioPlaybackSnapshot {
        let counters = &self.inner.counters;
        AudioPlaybackSnapshot {
            decode_successes: counters.decode_successes.load(Ordering::Relaxed),
            decode_failures: counters.decode_failures.load(Ordering::Relaxed),
            stale_decode_skips: counters.stale_decode_skips.load(Ordering::Relaxed),
            stale_after_decode: counters.stale_after_decode.load(Ordering::Relaxed),
            overflow_samples: counters.overflow_samples.load(Ordering::Relaxed),
            buffer_clears: counters.buffer_clears.load(Ordering::Relaxed),
            output_callbacks: counters.output_callbacks.load(Ordering::Relaxed),
            silent_samples: counters.silent_samples.load(Ordering::Relaxed),
            non_silent_samples: counters.non_silent_samples.load(Ordering::Relaxed),
            padding_samples: counters.padding_samples.load(Ordering::Relaxed),
        }
    }

    fn current_external_epoch(&self) -> u64 {
        self.inner.external_clear_epoch.as_ref().map_or(0, |e| e.load(Ordering::Acquire))
    }

    fn current_epoch_pair(&self) -> (u64, u64) {
        (self.inner.clear_epoch.load(Ordering::Acquire), self.current_external_epoch())
    }

    pub fn output_sample_rate(&self) -> u32 {
        self.inner.output_sample_rate
    }

    pub fn output_channels(&self) -> u16 {
        self.inner.output_channels
    }

    pub fn max_samples(&self) -> usize {
        self.inner.max_samples
    }

    /// Decodes one 48 kHz stereo Opus packet, resamples to device format, and enqueues it for playback.
    ///
    /// If `clear()` runs concurrently before or during decoding, stale pre-clear samples are discarded
    /// without disturbing post-clear decoder or resampler state.
    pub fn push_opus(&self, opus_packet: &[u8]) -> Result<usize, PlatformError> {
        self.push_opus_for_epoch(opus_packet, self.current_external_epoch())
    }

    /// Decodes one 48 kHz stereo Opus packet stamped with `expected_external_epoch`, discarding
    /// the decoded samples if `clear()` or the shared external clear epoch advances before enqueue.
    pub fn push_opus_for_epoch(
        &self,
        opus_packet: &[u8],
        expected_external_epoch: u64,
    ) -> Result<usize, PlatformError> {
        let local_epoch = self.inner.clear_epoch.load(Ordering::Acquire);
        let expected_ext = if self.inner.external_clear_epoch.is_some() { expected_external_epoch } else { 0 };
        self.push_opus_with_epoch_hook(opus_packet, (local_epoch, expected_ext), || {})
    }

    #[cfg(test)]
    fn push_opus_with_epoch(&self, opus_packet: &[u8], epoch: u64) -> Result<usize, PlatformError> {
        self.push_opus_with_epoch_hook(opus_packet, (epoch, self.current_external_epoch()), || {})
    }

    fn push_opus_with_epoch_hook(
        &self,
        opus_packet: &[u8],
        epoch: (u64, u64),
        after_decode: impl FnOnce(),
    ) -> Result<usize, PlatformError> {
        let mut state = self.inner.decoder_state.lock().unwrap_or_else(|e| e.into_inner());
        if self.current_epoch_pair() != epoch {
            self.inner.counters.stale_decode_skips.fetch_add(1, Ordering::Relaxed);
            return Ok(0);
        }
        if state.last_epoch != epoch {
            state.decoder.reset()?;
            state.resampler.reset();
            state.last_epoch = epoch;
            #[cfg(test)]
            {
                state.reset_count += 1;
            }
        }
        let state_ref = &mut *state;
        if let Err(err) = state_ref.decoder.decode_packet_into(opus_packet, &mut state_ref.decoded_scratch) {
            self.inner.counters.decode_failures.fetch_add(1, Ordering::Relaxed);
            return Err(err);
        }
        self.inner.counters.decode_successes.fetch_add(1, Ordering::Relaxed);
        state_ref.resampled_scratch.clear();
        state_ref.resampler.process_interleaved(&state_ref.decoded_scratch, &mut state_ref.resampled_scratch);
        map_stereo_to_device_channels(
            &state_ref.resampled_scratch,
            self.inner.output_channels,
            &mut state_ref.device_scratch,
        );
        after_decode();
        Ok(self.enqueue_device_samples(epoch, &state_ref.device_scratch).unwrap_or_else(|| {
            self.inner.counters.stale_after_decode.fetch_add(1, Ordering::Relaxed);
            0
        }))
    }

    /// Resamples interleaved 48 kHz stereo `f32` PCM to device format and enqueues it for playback.
    pub fn push_pcm_48k_stereo(&self, stereo_48k: &[f32]) -> Result<usize, PlatformError> {
        if !stereo_48k.len().is_multiple_of(2) {
            return Err(PlatformError::Audio(format!(
                "interleaved stereo PCM slice must have an even length (got {})",
                stereo_48k.len()
            )));
        }
        let epoch = self.current_epoch_pair();
        let mut state = self.inner.decoder_state.lock().unwrap_or_else(|e| e.into_inner());
        if self.current_epoch_pair() != epoch {
            return Ok(0);
        }
        if state.last_epoch != epoch {
            state.decoder.reset()?;
            state.resampler.reset();
            state.last_epoch = epoch;
            #[cfg(test)]
            {
                state.reset_count += 1;
            }
        }
        let state_ref = &mut *state;
        state_ref.resampled_scratch.clear();
        state_ref.resampler.process_interleaved(stereo_48k, &mut state_ref.resampled_scratch);
        map_stereo_to_device_channels(
            &state_ref.resampled_scratch,
            self.inner.output_channels,
            &mut state_ref.device_scratch,
        );
        Ok(self.enqueue_device_samples(epoch, &state_ref.device_scratch).unwrap_or(0))
    }

    fn enqueue_device_samples(&self, epoch: (u64, u64), device_samples: &[f32]) -> Option<usize> {
        if self.current_epoch_pair() != epoch {
            return None;
        }
        if device_samples.is_empty() {
            return Some(0);
        }
        let ch = usize::from(self.inner.output_channels);
        let mut ring = self.inner.ring.lock().unwrap_or_else(|e| e.into_inner());
        if ring.shutdown_queue.is_some() || self.current_epoch_pair() != epoch {
            return None;
        }
        if ring.epoch != epoch {
            ring.clear_for_epoch(epoch, &self.inner.counters);
        }
        let aligned = (device_samples.len() / ch) * ch;
        let slice = &device_samples[..aligned];
        if slice.len() >= self.inner.max_samples {
            let start = slice.len() - self.inner.max_samples;
            self.inner.counters.overflow_samples.fetch_add((ring.samples.len() + start) as u64, Ordering::Relaxed);
            ring.samples.clear();
            ring.samples.extend(&slice[start..]);
            return Some(self.inner.max_samples);
        }
        let projected = ring.samples.len().saturating_add(slice.len());
        if projected > self.inner.max_samples {
            let overflow = projected - self.inner.max_samples;
            let drop_count = overflow.div_ceil(ch) * ch;
            let actual_drop = drop_count.min(ring.samples.len());
            ring.samples.drain(..actual_drop);
            self.inner.counters.overflow_samples.fetch_add(actual_drop as u64, Ordering::Relaxed);
        }
        ring.samples.extend(slice);
        Some(slice.len())
    }

    /// Immediately flushes all queued playback audio and invalidates any in-flight decode from before the clear.
    pub fn clear(&self) {
        let mut ring = self.inner.ring.lock().unwrap_or_else(|e| e.into_inner());
        self.clear_locked(&mut ring);
    }

    fn flush_for_shutdown(&self) -> (usize, u64) {
        let mut ring = self.inner.ring.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(counts) = ring.shutdown_queue {
            return counts;
        }
        let counts = self.clear_locked(&mut ring);
        ring.shutdown_queue = Some(counts);
        counts
    }

    fn clear_locked(&self, ring: &mut PlaybackRing) -> (usize, u64) {
        // Hold `ring` while advancing `clear_epoch` and emptying the queue so a concurrent push
        // observing the new epoch cannot enqueue samples before `ring.samples.clear()` runs.
        let previous = self.inner.clear_epoch.fetch_add(1, Ordering::AcqRel);
        let external = self.current_external_epoch();
        let queued = if ring.epoch == (previous, external) { ring.samples.len() } else { 0 };
        let clears = ring.clear_for_epoch((previous.wrapping_add(1), external), &self.inner.counters);
        (queued, clears)
    }

    #[cfg(target_os = "linux")]
    fn set_server_epoch(&self, epoch: (u64, u64)) {
        self.inner.ring.lock().unwrap_or_else(|e| e.into_inner()).server_epoch = Some(epoch);
    }

    /// Drains buffered audio into `output`, padding any shortfall with silence.
    ///
    /// Checks both local and external clear epochs under the ring lock and revalidates before
    /// returning so any `audio_clear` epoch advance immediately silences the native output
    /// callback without waiting for an explicit `clear()` call. Preserves whole-frame channel
    /// alignment so stereo channels never swap, and clamps integer sample formats strictly below
    /// `+1.0` so `I24`/`U24` and signed integer outputs never wrap.
    pub fn drain_into_output<T: SizedSample + FromSample<f32>>(&self, output: &mut [T]) -> usize {
        let (drained, non_silent, drained_epoch) = self.drain_into_output_with_epoch(output);
        if drained > 0 && self.current_epoch_pair() != drained_epoch {
            output.fill(T::from_sample(0.0));
            self.inner.counters.record_output(output.len(), 0, 0);
            return 0;
        }
        self.inner.counters.record_output(output.len(), drained, non_silent);
        drained
    }

    fn drain_into_output_with_epoch<T: SizedSample + FromSample<f32>>(
        &self,
        output: &mut [T],
    ) -> (usize, usize, (u64, u64)) {
        let mut non_silent = 0;
        let ch = usize::from(self.inner.output_channels);
        let aligned_len = (output.len() / ch) * ch;
        let max_pos =
            if matches!(T::FORMAT, SampleFormat::F32 | SampleFormat::F64) { 1.0 } else { MAX_POSITIVE_INT_SAMPLE_F32 };
        let (drained, epoch) = {
            let mut ring = self.inner.ring.lock().unwrap_or_else(|e| e.into_inner());
            let current = self.current_epoch_pair();
            if ring.epoch != current {
                ring.clear_for_epoch(current, &self.inner.counters);
                (0, current)
            } else if ring.server_epoch.is_some_and(|epoch| epoch != current) {
                (0, current)
            } else {
                let available_aligned = (ring.samples.len() / ch) * ch;
                let count = aligned_len.min(available_aligned);
                for slot in &mut output[..count] {
                    let raw = ring.samples.pop_front().unwrap_or(0.0);
                    let sample = if raw.is_finite() { raw.clamp(-1.0, max_pos) } else { 0.0 };
                    *slot = T::from_sample(sample);
                    non_silent += usize::from(sample.abs() >= 1.0 / 32768.0 && *slot != T::EQUILIBRIUM);
                }
                (count, current)
            }
        };
        let silence = T::from_sample(0.0);
        for slot in &mut output[drained..] {
            *slot = silence;
        }
        (drained, non_silent, epoch)
    }

    /// Drains buffered audio into little-endian `f32` stereo bytes for native callbacks (such as
    /// direct PulseAudio), revalidating the clear epoch at handoff so an `audio_clear` racing
    /// between the scratch drain and byte copy replaces the entire output buffer with silence.
    #[cfg(any(target_os = "linux", test))]
    fn drain_into_f32le_bytes(&self, sample_scratch: &mut Vec<f32>, out_bytes: &mut [u8]) -> usize {
        self.drain_into_f32le_bytes_with_hook(sample_scratch, out_bytes, || {})
    }

    #[cfg(any(target_os = "linux", test))]
    fn drain_into_f32le_bytes_with_hook(
        &self,
        sample_scratch: &mut Vec<f32>,
        out_bytes: &mut [u8],
        before_handoff: impl FnOnce(),
    ) -> usize {
        let complete_bytes = (out_bytes.len() / 8) * 8;
        let sample_count = complete_bytes / 4;
        sample_scratch.resize(sample_count, 0.0f32);
        let (drained, non_silent, drained_epoch) = self.drain_into_output_with_epoch(sample_scratch);
        before_handoff();
        if drained == 0 || self.current_epoch_pair() != drained_epoch {
            out_bytes.fill(0);
            self.inner.counters.record_output(sample_count, 0, 0);
            return out_bytes.len();
        }
        for (chunk, sample) in out_bytes[..complete_bytes].as_chunks_mut::<4>().0.iter_mut().zip(sample_scratch.iter())
        {
            *chunk = sample.to_le_bytes();
        }
        out_bytes[complete_bytes..].fill(0);
        if self.current_epoch_pair() != drained_epoch {
            out_bytes.fill(0);
            self.inner.counters.record_output(sample_count, 0, 0);
        } else {
            self.inner.counters.record_output(sample_count, drained, non_silent);
        }
        out_bytes.len()
    }

    pub fn buffered_samples(&self) -> usize {
        let ring = self.inner.ring.lock().unwrap_or_else(|e| e.into_inner());
        if ring.epoch != self.current_epoch_pair() { 0 } else { ring.samples.len() }
    }

    pub fn buffered_frames(&self) -> usize {
        self.buffered_samples() / usize::from(self.inner.output_channels)
    }
}

struct CaptureChunk {
    captured_at: Instant,
    first_sample_frame: u64,
    stereo: Vec<f32>,
}

struct CaptureQueue {
    stopped: bool,
    chunks: VecDeque<CaptureChunk>,
    last_error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupWaitExit {
    Cancelled,
    Timeout,
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartupPhase {
    /// Querying host/device/config or building an unactivated stream.
    Preparing,
    /// Stream activation (`play()`) or readiness wait is in progress.
    Activating,
    /// Caller cancelled before activation; stream may never be activated.
    CancelledBeforeActivation,
    /// Startup completed or failed and any unhanded-off stream was dropped.
    Finished,
}

struct CaptureSignal {
    started: Instant,
    callbacks: AtomicU64,
    last_callback_ns: AtomicU64,
    input_sample_frames: AtomicU64,
    callback_drops: AtomicU64,
    privacy_discards: AtomicU64,
    frames: Mutex<AudioFrameDiagnostics>,
    channel_drops: AtomicU64,
    queue: Mutex<CaptureQueue>,
    condvar: Condvar,
    running: AtomicBool,
    caller_cancelled: AtomicBool,
    external_cancel: Option<Arc<AtomicBool>>,
    first_callback: AtomicBool,
    startup_phase: Mutex<StartupPhase>,
}

impl CaptureSignal {
    #[cfg(test)]
    fn new() -> Self {
        Self::new_with_cancel(None)
    }

    fn new_with_cancel(external_cancel: Option<Arc<AtomicBool>>) -> Self {
        Self {
            started: Instant::now(),
            callbacks: AtomicU64::new(0),
            last_callback_ns: AtomicU64::new(0),
            input_sample_frames: AtomicU64::new(0),
            callback_drops: AtomicU64::new(0),
            privacy_discards: AtomicU64::new(0),
            frames: Mutex::default(),
            channel_drops: AtomicU64::new(0),
            queue: Mutex::new(CaptureQueue { stopped: false, chunks: VecDeque::new(), last_error: None }),
            condvar: Condvar::new(),
            running: AtomicBool::new(true),
            caller_cancelled: AtomicBool::new(false),
            external_cancel,
            first_callback: AtomicBool::new(false),
            startup_phase: Mutex::new(StartupPhase::Preparing),
        }
    }

    fn has_external_cancel(&self) -> bool {
        self.external_cancel.is_some()
    }

    fn begin_activation(&self) -> bool {
        let mut phase = self.startup_phase.lock().unwrap_or_else(|e| e.into_inner());
        if *phase != StartupPhase::Preparing || self.is_cancelled() {
            return false;
        }
        *phase = StartupPhase::Activating;
        true
    }

    fn revert_activation_to_preparing(&self) {
        let mut phase = self.startup_phase.lock().unwrap_or_else(|e| e.into_inner());
        if *phase == StartupPhase::Activating && !self.is_cancelled() {
            *phase = StartupPhase::Preparing;
        }
    }

    fn finish_startup(&self) {
        let mut phase = self.startup_phase.lock().unwrap_or_else(|e| e.into_inner());
        *phase = StartupPhase::Finished;
    }

    /// Cancels startup on caller timeout. Returns `true` if the worker already entered
    /// activation (or finished) and must be joined to guarantee active stream teardown; returns
    /// `false` if cancelled during `Preparing` (atomically preventing activation so a stalled
    /// backend config/build call cannot block the caller past `startup_timeout`).
    fn cancel_for_timeout(&self) -> bool {
        let mut phase = self.startup_phase.lock().unwrap_or_else(|e| e.into_inner());
        self.caller_cancelled.store(true, Ordering::Release);
        self.stop();
        match *phase {
            StartupPhase::Preparing => {
                *phase = StartupPhase::CancelledBeforeActivation;
                false
            }
            StartupPhase::Activating | StartupPhase::Finished => true,
            StartupPhase::CancelledBeforeActivation => false,
        }
    }

    fn mark_callback_seen(&self) {
        if !self.first_callback.load(Ordering::Relaxed) && !self.first_callback.swap(true, Ordering::AcqRel) {
            let _guard = self.queue.lock().unwrap_or_else(|e| e.into_inner());
            self.condvar.notify_all();
        }
    }

    fn wait_for_first_callback(&self, deadline: Instant) -> Result<(), PlatformError> {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        while !self.first_callback.load(Ordering::Acquire) && !queue.stopped && !self.is_cancelled() {
            let now = Instant::now();
            if now >= deadline {
                return Err(PlatformError::AudioUnavailable(
                    "audio input stream produced no callbacks before startup timeout".into(),
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            let wait = if self.has_external_cancel() { remaining.min(STARTUP_CANCEL_POLL_INTERVAL) } else { remaining };
            let (guard, _) = self.condvar.wait_timeout(queue, wait).unwrap_or_else(|e| e.into_inner());
            queue = guard;
        }
        if queue.stopped || queue.last_error.is_some() || !self.running.load(Ordering::Acquire) || self.is_cancelled() {
            let last_error = queue.last_error.clone();
            drop(queue);
            if self.is_cancelled() {
                return Err(PlatformError::Audio("audio input startup cancelled".into()));
            }
            return Err(match last_error {
                Some(err) => {
                    PlatformError::AudioUnavailable(format!("audio input stream failed during startup: {err}"))
                }
                None => PlatformError::Audio("audio input startup cancelled".into()),
            });
        }
        Ok(())
    }

    fn diagnostics(&self) -> AudioCaptureDiagnostics {
        let callbacks = self.callbacks.load(Ordering::Acquire);
        let last = Duration::from_nanos(self.last_callback_ns.load(Ordering::Relaxed));
        AudioCaptureDiagnostics {
            callbacks,
            last_callback_age: (callbacks > 0).then(|| self.started.elapsed().saturating_sub(last)),
            input_sample_frames: self.input_sample_frames.load(Ordering::Relaxed),
            callback_drops: self.callback_drops.load(Ordering::Relaxed),
            privacy_discards: self.privacy_discards.load(Ordering::Relaxed),
            frames: *self.frames.lock().unwrap_or_else(|e| e.into_inner()),
            channel_drops: self.channel_drops.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    fn push_callback_chunk(&self, stereo_chunk: Vec<f32>) {
        self.push_callback_chunk_at(Instant::now(), stereo_chunk);
    }

    fn push_callback_chunk_at(&self, captured_at: Instant, stereo_chunk: Vec<f32>) {
        if self.is_cancelled() || !self.running.load(Ordering::Acquire) {
            return;
        }
        self.last_callback_ns.store(self.started.elapsed().as_nanos() as u64, Ordering::Relaxed);
        let first_sample_frame = self.input_sample_frames.fetch_add((stereo_chunk.len() / 2) as u64, Ordering::Relaxed);
        self.callbacks.fetch_add(1, Ordering::Release);
        self.mark_callback_seen();
        if stereo_chunk.is_empty() {
            return;
        }
        if let Ok(mut queue) = self.queue.try_lock() {
            if queue.stopped || self.is_cancelled() {
                self.callback_drops.fetch_add(1, Ordering::Relaxed);
                return;
            }
            if queue.chunks.len() >= CAPTURE_CALLBACK_QUEUE_LIMIT {
                queue.chunks.pop_front();
                self.callback_drops.fetch_add(1, Ordering::Relaxed);
            }
            queue.chunks.push_back(CaptureChunk { captured_at, first_sample_frame, stereo: stereo_chunk });
            self.condvar.notify_one();
        } else {
            self.callback_drops.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn fail(&self, message: String) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue.last_error.is_none() {
            queue.last_error = Some(message);
        }
        self.stop_queue(&mut queue);
    }

    fn stop_queue(&self, queue: &mut CaptureQueue) {
        queue.stopped = true;
        self.callback_drops.fetch_add(queue.chunks.len() as u64, Ordering::Relaxed);
        queue.chunks.clear();
        self.running.store(false, Ordering::Release);
        self.condvar.notify_all();
    }

    fn last_error(&self) -> Option<String> {
        self.queue.lock().unwrap_or_else(|e| e.into_inner()).last_error.clone()
    }

    fn is_cancelled(&self) -> bool {
        self.caller_cancelled.load(Ordering::Acquire)
            || self.external_cancel.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn is_stopped(&self) -> bool {
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        queue.stopped || queue.last_error.is_some() || !self.running.load(Ordering::Acquire)
    }

    fn stop(&self) {
        let mut queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        self.stop_queue(&mut queue);
    }

    /// Publishes stream readiness while holding `self.queue`, serialized with `stop()` / `fail()`.
    /// If a terminal failure occurred before publication, emits `PlatformError::AudioUnavailable`
    /// instead of returning an already-failed stream to the caller.
    fn publish_ready(
        &self,
        ready_tx: &std_mpsc::SyncSender<Result<AudioStreamFormat, PlatformError>>,
        format: AudioStreamFormat,
    ) -> bool {
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if queue.stopped || queue.last_error.is_some() || !self.running.load(Ordering::Acquire) || self.is_cancelled() {
            let err = queue.last_error.clone();
            drop(queue);
            if let Some(err) = err {
                let _ = ready_tx.send(Err(PlatformError::AudioUnavailable(format!(
                    "audio input stream failed during startup: {err}"
                ))));
            }
            return false;
        }
        let published = ready_tx.try_send(Ok(format)).is_ok();
        drop(queue);
        published
    }
}

/// Computes an inner readiness deadline strictly shorter than `startup_timeout` so silent/unlinked
/// streams emit `PlatformError::AudioUnavailable` before the outer `recv_timeout` expires.
fn startup_readiness_deadline(startup_timeout: Duration) -> Instant {
    let margin = (startup_timeout / 4).min(Duration::from_millis(200));
    let budget = startup_timeout.saturating_sub(margin).max(Duration::from_millis(1));
    Instant::now() + budget
}

/// Live `cpal`-backed microphone capture stream producing 20 ms 48 kHz stereo Opus frames.
///
/// The underlying OS audio stream is owned by a dedicated thread so this handle is `Send + Sync`
/// across Linux (PipeWire/PulseAudio/ALSA), Windows (WASAPI), and macOS (CoreAudio), and both
/// `stop()` and `Drop` deterministically close the audio stream and join the thread before returning.
pub struct AudioCaptureStream {
    format: AudioStreamFormat,
    signal: Arc<CaptureSignal>,
    thread: Option<JoinHandle<()>>,
}

impl AudioCaptureStream {
    pub fn start_default() -> Result<(Self, mpsc::Receiver<EncodedAudioFrame>), PlatformError> {
        Self::start(AudioCaptureConfig::default())
    }

    pub fn start_default_cancellable(
        cancel: Arc<AtomicBool>,
    ) -> Result<(Self, mpsc::Receiver<EncodedAudioFrame>), PlatformError> {
        Self::start_cancellable(AudioCaptureConfig::default(), cancel)
    }

    pub fn start(config: AudioCaptureConfig) -> Result<(Self, mpsc::Receiver<EncodedAudioFrame>), PlatformError> {
        let startup_timeout = config.startup_timeout;
        Self::start_with_opener_and_pipeline_cancellable(
            config,
            None,
            move |signal| open_default_cpal_input(signal, startup_timeout),
            |format, _signal| AudioCapturePipeline::new(format.sample_rate, format.channels),
        )
    }

    pub fn start_cancellable(
        config: AudioCaptureConfig,
        cancel: Arc<AtomicBool>,
    ) -> Result<(Self, mpsc::Receiver<EncodedAudioFrame>), PlatformError> {
        let startup_timeout = config.startup_timeout;
        Self::start_with_opener_and_pipeline_cancellable(
            config,
            Some(cancel),
            move |signal| open_default_cpal_input(signal, startup_timeout),
            |format, _signal| AudioCapturePipeline::new(format.sample_rate, format.channels),
        )
    }

    #[cfg(test)]
    fn start_with_opener<F, S>(
        config: AudioCaptureConfig,
        opener: F,
    ) -> Result<(Self, mpsc::Receiver<EncodedAudioFrame>), PlatformError>
    where
        F: FnOnce(Arc<CaptureSignal>) -> Result<(AudioStreamFormat, S), PlatformError> + Send + 'static,
        S: 'static,
    {
        Self::start_with_opener_and_pipeline_cancellable(config, None, opener, |format, _signal| {
            AudioCapturePipeline::new(format.sample_rate, format.channels)
        })
    }

    #[cfg(test)]
    fn start_with_opener_and_pipeline<F, P, S>(
        config: AudioCaptureConfig,
        opener: F,
        build_pipeline: P,
    ) -> Result<(Self, mpsc::Receiver<EncodedAudioFrame>), PlatformError>
    where
        F: FnOnce(Arc<CaptureSignal>) -> Result<(AudioStreamFormat, S), PlatformError> + Send + 'static,
        P: FnOnce(&AudioStreamFormat, &Arc<CaptureSignal>) -> Result<AudioCapturePipeline, PlatformError>
            + Send
            + 'static,
        S: 'static,
    {
        Self::start_with_opener_and_pipeline_cancellable(config, None, opener, build_pipeline)
    }

    fn start_with_opener_and_pipeline_cancellable<F, P, S>(
        config: AudioCaptureConfig,
        external_cancel: Option<Arc<AtomicBool>>,
        opener: F,
        build_pipeline: P,
    ) -> Result<(Self, mpsc::Receiver<EncodedAudioFrame>), PlatformError>
    where
        F: FnOnce(Arc<CaptureSignal>) -> Result<(AudioStreamFormat, S), PlatformError> + Send + 'static,
        P: FnOnce(&AudioStreamFormat, &Arc<CaptureSignal>) -> Result<AudioCapturePipeline, PlatformError>
            + Send
            + 'static,
        S: 'static,
    {
        if config.channel_capacity == 0 || config.channel_capacity > MAX_CAPTURE_CHANNEL_CAPACITY {
            return Err(PlatformError::Audio(format!(
                "capture channel capacity must be in 1..={MAX_CAPTURE_CHANNEL_CAPACITY} (got {})",
                config.channel_capacity
            )));
        }
        if config.startup_timeout.is_zero() {
            return Err(PlatformError::Audio("capture startup timeout must be non-zero".into()));
        }
        if external_cancel.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(PlatformError::Audio("audio input startup cancelled".into()));
        }
        let (frame_tx, frame_rx) = mpsc::channel(config.channel_capacity);
        let signal = Arc::new(CaptureSignal::new_with_cancel(external_cancel));
        let worker_signal = Arc::clone(&signal);
        let (ready_tx, ready_rx) = std_mpsc::sync_channel::<Result<AudioStreamFormat, PlatformError>>(1);

        let thread = thread::Builder::new()
            .name("opendyv-audio-capture".into())
            .spawn(move || {
                let (format, stream) = match opener(Arc::clone(&worker_signal)) {
                    Ok(opened) => opened,
                    Err(err) => {
                        worker_signal.finish_startup();
                        worker_signal.running.store(false, Ordering::Release);
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                if worker_signal.is_stopped() {
                    drop(stream);
                    worker_signal.finish_startup();
                    worker_signal.running.store(false, Ordering::Release);
                    if let Some(err) = worker_signal.last_error() {
                        let _ = ready_tx.send(Err(PlatformError::AudioUnavailable(format!(
                            "audio input stream failed during startup: {err}"
                        ))));
                    }
                    return;
                }
                let mut pipeline = match build_pipeline(&format, &worker_signal) {
                    Ok(pipeline) => pipeline,
                    Err(err) => {
                        drop(stream);
                        worker_signal.finish_startup();
                        worker_signal.running.store(false, Ordering::Release);
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                if !worker_signal.publish_ready(&ready_tx, format) {
                    drop(stream);
                    worker_signal.finish_startup();
                    worker_signal.running.store(false, Ordering::Release);
                    return;
                }
                worker_signal.finish_startup();

                let input_rate = u64::from(pipeline.resampler.input_rate());
                let mut next_sample_frame = 0;
                let mut gap_remainder = 0;
                let mut pending_gap = 0_u16;
                let mut reset_on_resume = false;
                let mut privacy_muted = false;
                let mut last_pipeline_captured_at: Option<Instant> = None;
                let mut pending_pcm_captured_at: Option<Instant> = None;
                let mut local_chunks: VecDeque<CaptureChunk> = VecDeque::new();
                'capture: loop {
                    if frame_tx.is_closed()
                        || worker_signal.is_cancelled()
                        || !worker_signal.running.load(Ordering::Acquire)
                    {
                        debug!("Outbound audio capture stopped or receiver dropped; stopping microphone stream");
                        break 'capture;
                    }
                    if local_chunks.is_empty() {
                        let mut queue = worker_signal.queue.lock().unwrap_or_else(|e| e.into_inner());
                        while !queue.stopped && queue.chunks.is_empty() {
                            if frame_tx.is_closed() || worker_signal.is_cancelled() {
                                break 'capture;
                            }
                            let (guard, _) = worker_signal
                                .condvar
                                .wait_timeout(queue, CAPTURE_RECEIVER_POLL_INTERVAL)
                                .unwrap_or_else(|e| e.into_inner());
                            queue = guard;
                        }
                        if queue.stopped || frame_tx.is_closed() || worker_signal.is_cancelled() {
                            break 'capture;
                        }
                        std::mem::swap(&mut queue.chunks, &mut local_chunks);
                    }

                    let Some(CaptureChunk { captured_at, first_sample_frame, stereo }) = local_chunks.pop_front()
                    else {
                        continue;
                    };
                    let missed = first_sample_frame.saturating_sub(next_sample_frame);
                    next_sample_frame = first_sample_frame + (stereo.len() / 2) as u64;
                    let gap = gap_remainder + missed * (1000 / OPUS_FRAME_DURATION_MS);
                    gap_remainder = gap % input_rate;
                    pending_gap = pending_gap.saturating_add(u16::try_from(gap / input_rate).unwrap_or(u16::MAX));
                    if config.privacy.as_ref().is_some_and(|p| !p.admits_microphone(captured_at)) {
                        worker_signal.privacy_discards.fetch_add(1, Ordering::Relaxed);
                        if !privacy_muted {
                            privacy_muted = true;
                            debug!(
                                target: "opendyv_platform::audio",
                                event = "capture_privacy_muted",
                                "Discarding microphone capture chunks while privacy policy mutes microphone"
                            );
                        }
                        last_pipeline_captured_at = None;
                        pending_pcm_captured_at = None;
                        pending_gap = 0;
                        gap_remainder = 0;
                        reset_on_resume = true;
                        continue;
                    }
                    let stale_pipeline = last_pipeline_captured_at
                        .is_some_and(|prev| config.privacy.as_ref().is_some_and(|p| !p.admits_microphone(prev)))
                        || pending_pcm_captured_at.is_some_and(|oldest| {
                            config.privacy.as_ref().is_some_and(|p| !p.admits_microphone(oldest))
                        });
                    if std::mem::take(&mut reset_on_resume) || stale_pipeline {
                        if pipeline.reset().is_err() {
                            worker_signal.fail("could not reset microphone encoder".into());
                            break 'capture;
                        }
                        pending_pcm_captured_at = None;
                        pending_gap = 0;
                        gap_remainder = 0;
                    }
                    if privacy_muted {
                        privacy_muted = false;
                        debug!(
                            target: "opendyv_platform::audio",
                            event = "capture_privacy_resumed",
                            "Resumed microphone capture encoding after privacy mute"
                        );
                    }
                    let first_frame_captured_at = pending_pcm_captured_at.unwrap_or(captured_at);
                    let result = pipeline.push_stereo_f32(&stereo);
                    last_pipeline_captured_at = Some(captured_at);
                    let emitted_any = result.as_ref().is_ok_and(|frames| !frames.is_empty());
                    pending_pcm_captured_at = if pipeline.pending_stereo_samples() == 0 {
                        None
                    } else if emitted_any {
                        Some(captured_at)
                    } else {
                        Some(first_frame_captured_at)
                    };
                    *worker_signal.frames.lock().unwrap_or_else(|e| e.into_inner()) = pipeline.diagnostics();
                    match result {
                        Ok(frames) => {
                            let mut frames = frames.into_iter().enumerate();
                            while let Some((idx, mut frame)) = frames.next() {
                                frame.captured_at = if idx == 0 { first_frame_captured_at } else { captured_at };
                                frame.prev_dropped_packets = frame.prev_dropped_packets.saturating_add(pending_gap);
                                match frame_tx.try_send(frame) {
                                    Ok(()) => pending_gap = 0,
                                    Err(mpsc::error::TrySendError::Full(frame)) => {
                                        pending_gap = frame.prev_dropped_packets.saturating_add(1);
                                        worker_signal.channel_drops.fetch_add(1, Ordering::Relaxed);
                                        debug!("Outbound audio capture queue full; dropping Opus frame");
                                    }
                                    Err(mpsc::error::TrySendError::Closed(_)) => {
                                        worker_signal
                                            .channel_drops
                                            .fetch_add(1 + frames.len() as u64, Ordering::Relaxed);
                                        debug!("Outbound audio capture receiver dropped; stopping microphone stream");
                                        break 'capture;
                                    }
                                }
                            }
                        }
                        Err(err) => {
                            warn!("Audio capture Opus encode error: {err}");
                        }
                    }
                }
                if !local_chunks.is_empty() {
                    worker_signal.callback_drops.fetch_add(local_chunks.len() as u64, Ordering::Relaxed);
                    local_chunks.clear();
                }

                worker_signal.stop();
                drop(stream);
            })
            .map_err(|err| PlatformError::Audio(format!("failed to spawn audio capture thread: {err}")))?;

        let startup_deadline = Instant::now() + config.startup_timeout;
        let wait_result = loop {
            if signal.is_cancelled() {
                break Err(StartupWaitExit::Cancelled);
            }
            let remaining = startup_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break Err(StartupWaitExit::Timeout);
            }
            let slice =
                if signal.has_external_cancel() { remaining.min(STARTUP_CANCEL_POLL_INTERVAL) } else { remaining };
            match ready_rx.recv_timeout(slice) {
                Ok(res) => break Ok(res),
                Err(std_mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std_mpsc::RecvTimeoutError::Disconnected) => break Err(StartupWaitExit::Disconnected),
            }
        };

        match wait_result {
            Ok(Ok(format)) => Ok((Self { format, signal, thread: Some(thread) }, frame_rx)),
            Ok(Err(err)) => {
                signal.stop();
                let _ = thread.join();
                Err(err)
            }
            Err(StartupWaitExit::Cancelled) => {
                let should_join = signal.cancel_for_timeout();
                drop(ready_rx);
                if should_join {
                    let _ = thread.join();
                }
                Err(PlatformError::Audio("audio input startup cancelled".into()))
            }
            Err(StartupWaitExit::Timeout) => {
                // Cancel atomically against `startup_phase`: if activation already began, join
                // the worker to guarantee active stream teardown; if still in `Preparing`, return
                // promptly while preventing activation even if a stalled backend unblocks later.
                let should_join = signal.cancel_for_timeout();
                drop(ready_rx);
                if should_join {
                    let _ = thread.join();
                }
                if let Some(err) = signal.last_error() {
                    return Err(PlatformError::AudioUnavailable(format!(
                        "audio input stream failed during startup: {err}"
                    )));
                }
                Err(PlatformError::Audio(format!(
                    "audio capture startup timed out after {} ms",
                    config.startup_timeout.as_millis()
                )))
            }
            Err(StartupWaitExit::Disconnected) => {
                signal.stop();
                let _ = thread.join();
                if let Some(err) = signal.last_error() {
                    return Err(PlatformError::AudioUnavailable(format!(
                        "audio input stream failed during startup: {err}"
                    )));
                }
                Err(PlatformError::Audio("audio capture thread exited before initializing".into()))
            }
        }
    }

    pub fn diagnostics(&self) -> AudioCaptureDiagnostics {
        self.signal.diagnostics()
    }

    pub fn format(&self) -> &AudioStreamFormat {
        &self.format
    }

    pub fn is_running(&self) -> bool {
        self.signal.running.load(Ordering::Acquire)
    }

    /// Returns the terminal runtime device error that stopped capture, if any.
    pub fn last_error(&self) -> Option<String> {
        self.signal.last_error()
    }

    /// Deterministically stops capture, drops the native audio stream, and joins the worker thread.
    pub fn stop(&mut self) {
        self.signal.stop();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioCaptureStream {
    fn drop(&mut self) {
        self.stop();
    }
}

struct PlaybackState {
    stopped: bool,
    last_error: Option<String>,
}

struct PlaybackSignal {
    failed: AtomicBool,
    state: Mutex<PlaybackState>,
    condvar: Condvar,
    running: AtomicBool,
    caller_cancelled: AtomicBool,
    external_cancel: Option<Arc<AtomicBool>>,
    external_clear_epoch: Option<Arc<AtomicU64>>,
    flush_notify: Arc<tokio::sync::Notify>,
    first_callback: AtomicBool,
    startup_phase: Mutex<StartupPhase>,
}

impl PlaybackSignal {
    #[cfg(test)]
    fn new() -> Self {
        Self::new_with_options(None, None)
    }

    fn new_with_options(
        external_cancel: Option<Arc<AtomicBool>>,
        external_clear_epoch: Option<Arc<AtomicU64>>,
    ) -> Self {
        Self {
            failed: AtomicBool::new(false),
            state: Mutex::new(PlaybackState { stopped: false, last_error: None }),
            condvar: Condvar::new(),
            running: AtomicBool::new(true),
            caller_cancelled: AtomicBool::new(false),
            external_cancel,
            external_clear_epoch,
            flush_notify: Arc::new(tokio::sync::Notify::new()),
            first_callback: AtomicBool::new(false),
            startup_phase: Mutex::new(StartupPhase::Preparing),
        }
    }

    fn has_external_cancel(&self) -> bool {
        self.external_cancel.is_some()
    }

    fn external_clear_epoch(&self) -> Option<Arc<AtomicU64>> {
        self.external_clear_epoch.clone()
    }

    #[cfg(target_os = "linux")]
    fn flush_notify(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.flush_notify)
    }

    fn notify_flush(&self) {
        self.flush_notify.notify_one();
    }

    fn begin_activation(&self) -> bool {
        let mut phase = self.startup_phase.lock().unwrap_or_else(|e| e.into_inner());
        if *phase != StartupPhase::Preparing || self.is_cancelled() {
            return false;
        }
        *phase = StartupPhase::Activating;
        true
    }

    fn revert_activation_to_preparing(&self) {
        let mut phase = self.startup_phase.lock().unwrap_or_else(|e| e.into_inner());
        if *phase == StartupPhase::Activating && !self.is_cancelled() {
            *phase = StartupPhase::Preparing;
        }
    }

    fn finish_startup(&self) {
        let mut phase = self.startup_phase.lock().unwrap_or_else(|e| e.into_inner());
        *phase = StartupPhase::Finished;
    }

    fn cancel_for_timeout(&self) -> bool {
        let mut phase = self.startup_phase.lock().unwrap_or_else(|e| e.into_inner());
        self.caller_cancelled.store(true, Ordering::Release);
        self.stop();
        match *phase {
            StartupPhase::Preparing => {
                *phase = StartupPhase::CancelledBeforeActivation;
                false
            }
            StartupPhase::Activating | StartupPhase::Finished => true,
            StartupPhase::CancelledBeforeActivation => false,
        }
    }

    fn mark_callback_seen(&self) {
        if !self.first_callback.load(Ordering::Relaxed) && !self.first_callback.swap(true, Ordering::AcqRel) {
            let _guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            self.condvar.notify_all();
        }
    }

    fn wait_for_first_callback(&self, deadline: Instant) -> Result<(), PlatformError> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while !self.first_callback.load(Ordering::Acquire) && !state.stopped && !self.is_cancelled() {
            let now = Instant::now();
            if now >= deadline {
                return Err(PlatformError::AudioUnavailable(
                    "audio output stream produced no callbacks before startup timeout".into(),
                ));
            }
            let remaining = deadline.saturating_duration_since(now);
            let wait = if self.has_external_cancel() { remaining.min(STARTUP_CANCEL_POLL_INTERVAL) } else { remaining };
            let (guard, _) = self.condvar.wait_timeout(state, wait).unwrap_or_else(|e| e.into_inner());
            state = guard;
        }
        if state.stopped || state.last_error.is_some() || !self.running.load(Ordering::Acquire) || self.is_cancelled() {
            let last_error = state.last_error.clone();
            drop(state);
            if self.is_cancelled() {
                return Err(PlatformError::Audio("audio output startup cancelled".into()));
            }
            return Err(match last_error {
                Some(err) => {
                    PlatformError::AudioUnavailable(format!("audio output stream failed during startup: {err}"))
                }
                None => PlatformError::Audio("audio output startup cancelled".into()),
            });
        }
        Ok(())
    }

    fn fail(&self, message: String) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.last_error.is_none() {
            state.last_error = Some(message);
            self.failed.store(true, Ordering::Release);
        }
        state.stopped = true;
        self.running.store(false, Ordering::Release);
        self.condvar.notify_all();
    }

    fn last_error(&self) -> Option<String> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).last_error.clone()
    }

    fn is_cancelled(&self) -> bool {
        self.caller_cancelled.load(Ordering::Acquire)
            || self.external_cancel.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire))
    }

    fn stop(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.stopped = true;
        self.running.store(false, Ordering::Release);
        self.condvar.notify_all();
    }

    /// Publishes playback readiness while holding `self.state`, serialized with `stop()` /
    /// `fail()`. If a terminal failure occurred before publication, emits
    /// `PlatformError::AudioUnavailable` instead of returning an already-failed sink.
    fn publish_ready(
        &self,
        ready_tx: &std_mpsc::SyncSender<Result<(AudioStreamFormat, AudioPlaybackBuffer), PlatformError>>,
        format: AudioStreamFormat,
        buffer: AudioPlaybackBuffer,
    ) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.stopped || state.last_error.is_some() || !self.running.load(Ordering::Acquire) || self.is_cancelled() {
            let err = state.last_error.clone();
            drop(state);
            if let Some(err) = err {
                let _ = ready_tx.send(Err(PlatformError::AudioUnavailable(format!(
                    "audio output stream failed during startup: {err}"
                ))));
            }
            return false;
        }
        let published = ready_tx.try_send(Ok((format, buffer))).is_ok();
        drop(state);
        published
    }
}

/// Live `cpal`-backed audio playback sink decoding inbound 48 kHz Opus packets to the default output device.
///
/// Calling `clear()` immediately flushes buffered audio for `audio_clear` interruption, and `stop()` / `Drop`
/// deterministically closes the OS audio stream and joins the owner thread before returning.
pub struct AudioPlaybackSink {
    format: AudioStreamFormat,
    buffer: AudioPlaybackBuffer,
    signal: Arc<PlaybackSignal>,
    thread: Option<JoinHandle<()>>,
}

impl AudioPlaybackSink {
    pub fn start_default() -> Result<Self, PlatformError> {
        Self::start(AudioPlaybackConfig::default())
    }

    pub fn start_default_cancellable(cancel: Arc<AtomicBool>) -> Result<Self, PlatformError> {
        Self::start_cancellable(AudioPlaybackConfig::default(), cancel)
    }

    pub fn start(config: AudioPlaybackConfig) -> Result<Self, PlatformError> {
        let startup_timeout = config.startup_timeout;
        Self::start_with_opener_and_before_publish_cancellable(
            config,
            None,
            move |max_dur, signal| open_default_cpal_output(max_dur, signal, startup_timeout),
            |_| {},
        )
    }

    pub fn start_cancellable(config: AudioPlaybackConfig, cancel: Arc<AtomicBool>) -> Result<Self, PlatformError> {
        let startup_timeout = config.startup_timeout;
        Self::start_with_opener_and_before_publish_cancellable(
            config,
            Some(cancel),
            move |max_dur, signal| open_default_cpal_output(max_dur, signal, startup_timeout),
            |_| {},
        )
    }

    #[cfg(test)]
    fn start_with_opener<F, S>(config: AudioPlaybackConfig, opener: F) -> Result<Self, PlatformError>
    where
        F: FnOnce(Duration, Arc<PlaybackSignal>) -> Result<(AudioStreamFormat, AudioPlaybackBuffer, S), PlatformError>
            + Send
            + 'static,
        S: 'static,
    {
        Self::start_with_opener_and_before_publish_cancellable(config, None, opener, |_| {})
    }

    #[cfg(test)]
    fn start_with_opener_and_before_publish<F, H, S>(
        config: AudioPlaybackConfig,
        opener: F,
        before_publish: H,
    ) -> Result<Self, PlatformError>
    where
        F: FnOnce(Duration, Arc<PlaybackSignal>) -> Result<(AudioStreamFormat, AudioPlaybackBuffer, S), PlatformError>
            + Send
            + 'static,
        H: FnOnce(&Arc<PlaybackSignal>) + Send + 'static,
        S: 'static,
    {
        Self::start_with_opener_and_before_publish_cancellable(config, None, opener, before_publish)
    }

    fn start_with_opener_and_before_publish_cancellable<F, H, S>(
        config: AudioPlaybackConfig,
        external_cancel: Option<Arc<AtomicBool>>,
        opener: F,
        before_publish: H,
    ) -> Result<Self, PlatformError>
    where
        F: FnOnce(Duration, Arc<PlaybackSignal>) -> Result<(AudioStreamFormat, AudioPlaybackBuffer, S), PlatformError>
            + Send
            + 'static,
        H: FnOnce(&Arc<PlaybackSignal>) + Send + 'static,
        S: 'static,
    {
        if config.max_buffer_duration.is_zero() {
            return Err(PlatformError::Audio("playback buffer duration must be non-zero".into()));
        }
        if config.startup_timeout.is_zero() {
            return Err(PlatformError::Audio("playback startup timeout must be non-zero".into()));
        }
        if external_cancel.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(PlatformError::Audio("audio output startup cancelled".into()));
        }
        let signal = Arc::new(PlaybackSignal::new_with_options(external_cancel, config.external_clear_epoch));
        let worker_signal = Arc::clone(&signal);
        let (ready_tx, ready_rx) =
            std_mpsc::sync_channel::<Result<(AudioStreamFormat, AudioPlaybackBuffer), PlatformError>>(1);
        let max_duration = config.max_buffer_duration;

        let thread = thread::Builder::new()
            .name("opendyv-audio-playback".into())
            .spawn(move || {
                let (format, buffer, stream) = match opener(max_duration, Arc::clone(&worker_signal)) {
                    Ok(opened) => opened,
                    Err(err) => {
                        worker_signal.finish_startup();
                        worker_signal.running.store(false, Ordering::Release);
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                before_publish(&worker_signal);
                if !worker_signal.publish_ready(&ready_tx, format, buffer.clone()) {
                    buffer.clear();
                    drop(stream);
                    worker_signal.finish_startup();
                    worker_signal.running.store(false, Ordering::Release);
                    return;
                }
                worker_signal.finish_startup();

                let mut state = worker_signal.state.lock().unwrap_or_else(|e| e.into_inner());
                while !state.stopped {
                    state = worker_signal.condvar.wait(state).unwrap_or_else(|e| e.into_inner());
                }
                drop(state);

                buffer.flush_for_shutdown();
                drop(stream);
                worker_signal.running.store(false, Ordering::Release);
            })
            .map_err(|err| PlatformError::Audio(format!("failed to spawn audio playback thread: {err}")))?;

        let startup_deadline = Instant::now() + config.startup_timeout;
        let wait_result = loop {
            if signal.is_cancelled() {
                break Err(StartupWaitExit::Cancelled);
            }
            let remaining = startup_deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                break Err(StartupWaitExit::Timeout);
            }
            let slice =
                if signal.has_external_cancel() { remaining.min(STARTUP_CANCEL_POLL_INTERVAL) } else { remaining };
            match ready_rx.recv_timeout(slice) {
                Ok(res) => break Ok(res),
                Err(std_mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std_mpsc::RecvTimeoutError::Disconnected) => break Err(StartupWaitExit::Disconnected),
            }
        };

        match wait_result {
            Ok(Ok((format, buffer))) => Ok(Self { format, buffer, signal, thread: Some(thread) }),
            Ok(Err(err)) => {
                signal.stop();
                let _ = thread.join();
                Err(err)
            }
            Err(StartupWaitExit::Cancelled) => {
                let should_join = signal.cancel_for_timeout();
                drop(ready_rx);
                if should_join {
                    let _ = thread.join();
                }
                Err(PlatformError::Audio("audio output startup cancelled".into()))
            }
            Err(StartupWaitExit::Timeout) => {
                let should_join = signal.cancel_for_timeout();
                drop(ready_rx);
                if should_join {
                    let _ = thread.join();
                }
                if let Some(err) = signal.last_error() {
                    return Err(PlatformError::AudioUnavailable(format!(
                        "audio output stream failed during startup: {err}"
                    )));
                }
                Err(PlatformError::Audio(format!(
                    "audio playback startup timed out after {} ms",
                    config.startup_timeout.as_millis()
                )))
            }
            Err(StartupWaitExit::Disconnected) => {
                signal.stop();
                let _ = thread.join();
                if let Some(err) = signal.last_error() {
                    return Err(PlatformError::AudioUnavailable(format!(
                        "audio output stream failed during startup: {err}"
                    )));
                }
                Err(PlatformError::Audio("audio playback thread exited before initializing".into()))
            }
        }
    }

    pub fn format(&self) -> &AudioStreamFormat {
        &self.format
    }

    pub fn is_running(&self) -> bool {
        self.signal.running.load(Ordering::Acquire)
    }

    pub fn snapshot(&self) -> AudioPlaybackSinkSnapshot {
        let state = if self.is_running() {
            AudioPlaybackSinkState::Running
        } else if self.signal.failed.load(Ordering::Acquire) {
            AudioPlaybackSinkState::Failed
        } else {
            AudioPlaybackSinkState::Stopped
        };
        AudioPlaybackSinkSnapshot { state, playback: self.buffer.snapshot() }
    }

    /// Returns the terminal runtime device error that stopped playback, if any.
    pub fn last_error(&self) -> Option<String> {
        self.signal.last_error()
    }

    fn stopped_error(&self) -> PlatformError {
        match self.last_error() {
            Some(err) => PlatformError::Audio(format!("audio playback sink stopped after device error: {err}")),
            None => PlatformError::Audio("audio playback sink is stopped".into()),
        }
    }

    /// Decodes an Opus packet and enqueues it for playback.
    pub fn push_opus(&self, opus_packet: &[u8]) -> Result<usize, PlatformError> {
        if !self.is_running() {
            return Err(self.stopped_error());
        }
        self.buffer.push_opus(opus_packet)
    }

    /// Decodes an Opus packet stamped with `expected_clear_epoch` and enqueues it only if
    /// neither `clear()` nor the shared external clear epoch advanced before enqueue.
    pub fn push_opus_for_epoch(&self, opus_packet: &[u8], expected_clear_epoch: u64) -> Result<usize, PlatformError> {
        if !self.is_running() {
            return Err(self.stopped_error());
        }
        self.buffer.push_opus_for_epoch(opus_packet, expected_clear_epoch)
    }

    /// Enqueues 48 kHz interleaved stereo `f32` PCM for playback.
    pub fn push_pcm_48k_stereo(&self, stereo_48k: &[f32]) -> Result<usize, PlatformError> {
        if !self.is_running() {
            return Err(self.stopped_error());
        }
        self.buffer.push_pcm_48k_stereo(stereo_48k)
    }

    /// Immediately flushes queued playback audio (used when `audio_clear` arrives) and notifies
    /// any backend supporting server-side queue flush (such as direct PulseAudio).
    pub fn clear(&self) {
        self.buffer.clear();
        self.signal.notify_flush();
    }

    pub fn notify_external_clear(&self) {
        if self.signal.external_clear_epoch.is_none() {
            self.buffer.clear();
        }
        self.signal.notify_flush();
    }

    pub fn buffered_samples(&self) -> usize {
        self.buffer.buffered_samples()
    }

    /// Stops playback and returns the pre-stop state and queued sample count with final
    /// callback totals. The clear count excludes the flushes performed by shutdown.
    pub fn stop_with_snapshot(&mut self) -> (AudioPlaybackSinkSnapshot, usize) {
        let running = self.is_running();
        let (queued, clears) = self.buffer.flush_for_shutdown();
        self.stop_worker();
        let mut snapshot = self.snapshot();
        if running && snapshot.state == AudioPlaybackSinkState::Stopped {
            snapshot.state = AudioPlaybackSinkState::Running;
        }
        snapshot.playback.buffer_clears = clears;
        (snapshot, queued)
    }

    /// Deterministically flushes playback audio, drops the native audio stream, and joins the worker thread.
    pub fn stop(&mut self) {
        self.buffer.flush_for_shutdown();
        self.stop_worker();
    }

    fn stop_worker(&mut self) {
        self.signal.stop();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AudioPlaybackSink {
    fn drop(&mut self) {
        self.stop();
    }
}

fn is_backend_unavailable_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("no such file or directory")
        || lower.contains("no such device")
        || lower.contains("enoent")
        || lower.contains("enodev")
        || lower.contains("connection refused")
        || lower.contains("host is down")
        || lower.contains("no default")
        || lower.contains("not available")
        || lower.contains("unavailable")
}

/// Transient input stream events. `ErrorKind::DeviceChanged` is intentionally NOT transient
/// for microphone capture so a mid-stream routing change cannot silently capture an unverified
/// or monitor source.
fn is_transient_input_stream_error(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::Xrun | ErrorKind::RealtimeDenied)
}

fn is_transient_output_stream_error(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::Xrun | ErrorKind::DeviceChanged | ErrorKind::RealtimeDenied)
}

fn map_cpal_startup_error(direction: &str, action: &str, err: cpal::Error) -> PlatformError {
    let msg = err.to_string();
    match err.kind() {
        ErrorKind::DeviceNotAvailable | ErrorKind::HostUnavailable | ErrorKind::UnsupportedOperation => {
            PlatformError::AudioUnavailable(format!("audio {direction} device unavailable: {msg}"))
        }
        _ if is_backend_unavailable_message(&msg) => {
            PlatformError::AudioUnavailable(format!("audio {direction} device unavailable: {msg}"))
        }
        _ => PlatformError::Audio(format!("failed to {action} audio {direction} stream: {msg}")),
    }
}

fn is_monitor_label(label: &str) -> bool {
    let lower = label.trim().to_ascii_lowercase();
    lower.ends_with(".monitor") || lower.contains(".monitor:") || lower.starts_with("monitor of ")
}

fn is_monitor_source(device_id: Option<&str>, display_name: Option<&str>) -> bool {
    device_id.is_some_and(is_monitor_label) || display_name.is_some_and(is_monitor_label)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PipeWireMetadataProbe {
    Source,
    /// Query `pactl info` and accept the result ONLY when the PulseAudio server is PipeWire-Pulse.
    SourceViaPactl,
    /// Query PipeWire's default audio sink (`default.audio.sink`) for sink pinning.
    Sink,
    /// Query `pactl info` for `Default Sink` ONLY when the PulseAudio server is PipeWire-Pulse.
    SinkViaPactl,
    /// Query `pactl info` for `Default Sink` on any active PulseAudio or PipeWire-Pulse server.
    PulseSink,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum BridgeProbeOutcome {
    /// Sound server responded with a concrete default source/sink name.
    Source(String),
    /// Sound server responded, but has no default source/sink configured.
    NoDefault,
    /// Query tool or sound server was unavailable or unreachable.
    Unavailable,
}

#[derive(Debug)]
enum CandidateOpenError {
    /// Stop trying further candidates immediately (e.g., confirmed monitor source).
    Fatal(PlatformError),
    /// Record this error and try the next candidate if one exists.
    TryNext(PlatformError),
}

fn normalize_resolved_source_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('@') {
        return None;
    }
    Some(trimmed.to_owned())
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_pactl_info_default_field(stdout: &str, field_name: &str, require_pipewire_server: bool) -> BridgeProbeOutcome {
    let mut is_pipewire = false;
    let mut default_val: Option<String> = None;
    for line in stdout.lines() {
        let trimmed = line.trim();
        let Some((key, value)) = trimmed.split_once(':') else {
            continue;
        };
        let key = key.trim();
        if key.eq_ignore_ascii_case("server name") && value.to_ascii_lowercase().contains("pipewire") {
            is_pipewire = true;
        } else if key.eq_ignore_ascii_case(field_name) {
            default_val = normalize_resolved_source_name(value);
        }
    }
    if require_pipewire_server && !is_pipewire {
        return BridgeProbeOutcome::Unavailable;
    }
    match default_val {
        Some(val) => BridgeProbeOutcome::Source(val),
        None => BridgeProbeOutcome::NoDefault,
    }
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_pactl_info_default_source(stdout: &str, require_pipewire_server: bool) -> BridgeProbeOutcome {
    parse_pactl_info_default_field(stdout, "default source", require_pipewire_server)
}

#[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
fn parse_pactl_info_default_sink(stdout: &str, require_pipewire_server: bool) -> BridgeProbeOutcome {
    parse_pactl_info_default_field(stdout, "default sink", require_pipewire_server)
}

#[cfg(target_os = "linux")]
fn parse_pw_metadata_default_key(stdout: &str, key_name: &str) -> BridgeProbeOutcome {
    #[derive(Deserialize)]
    struct PwDefaultNode {
        name: String,
    }

    let key_needle = format!("key:'{key_name}'");
    let mut resolved: Option<String> = None;
    for line in stdout.lines() {
        if !line.contains(&key_needle) {
            continue;
        }
        let Some(after_value) = line.split_once("value:'").map(|(_, rest)| rest) else {
            resolved = None;
            continue;
        };
        let Some((json_str, _)) = after_value.split_once('\'') else {
            resolved = None;
            continue;
        };
        resolved = serde_json::from_str::<PwDefaultNode>(json_str)
            .ok()
            .and_then(|node| normalize_resolved_source_name(&node.name));
    }
    match resolved {
        Some(source) => BridgeProbeOutcome::Source(source),
        None => BridgeProbeOutcome::NoDefault,
    }
}

#[cfg(target_os = "linux")]
fn parse_pw_metadata_default_source(stdout: &str) -> BridgeProbeOutcome {
    parse_pw_metadata_default_key(stdout, "default.audio.source")
}

#[cfg(target_os = "linux")]
fn run_source_probe_command(
    program: &str,
    args: &[&str],
    deadline: Instant,
    is_cancelled: &dyn Fn() -> bool,
) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};

    if is_cancelled() || Instant::now() >= deadline {
        return None;
    }
    let mut child = Command::new(program)
        .args(args)
        .env("LC_ALL", "C")
        .env("LANG", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;

    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                let mut buf = String::new();
                let _ = stdout.by_ref().take(16_384).read_to_string(&mut buf);
                return Some(buf);
            }
            Ok(None) => {
                if is_cancelled() || Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn probe_linux_bridge_source(
    probe: PipeWireMetadataProbe,
    deadline: Instant,
    is_cancelled: &dyn Fn() -> bool,
) -> BridgeProbeOutcome {
    match probe {
        PipeWireMetadataProbe::Source => match run_source_probe_command(
            "pw-metadata",
            &["-n", "default", "0", "default.audio.source"],
            deadline,
            is_cancelled,
        ) {
            Some(out) => parse_pw_metadata_default_source(&out),
            None => BridgeProbeOutcome::Unavailable,
        },
        PipeWireMetadataProbe::SourceViaPactl => {
            match run_source_probe_command("pactl", &["info"], deadline, is_cancelled) {
                Some(out) => parse_pactl_info_default_source(&out, true),
                None => BridgeProbeOutcome::Unavailable,
            }
        }
        PipeWireMetadataProbe::Sink => match run_source_probe_command(
            "pw-metadata",
            &["-n", "default", "0", "default.audio.sink"],
            deadline,
            is_cancelled,
        ) {
            Some(out) => parse_pw_metadata_default_key(&out, "default.audio.sink"),
            None => BridgeProbeOutcome::Unavailable,
        },
        PipeWireMetadataProbe::SinkViaPactl => {
            match run_source_probe_command("pactl", &["info"], deadline, is_cancelled) {
                Some(out) => parse_pactl_info_default_sink(&out, true),
                None => BridgeProbeOutcome::Unavailable,
            }
        }
        PipeWireMetadataProbe::PulseSink => {
            match run_source_probe_command("pactl", &["info"], deadline, is_cancelled) {
                Some(out) => parse_pactl_info_default_sink(&out, false),
                None => BridgeProbeOutcome::Unavailable,
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_linux_bridge_source(
    _probe: PipeWireMetadataProbe,
    _deadline: Instant,
    _is_cancelled: &dyn Fn() -> bool,
) -> BridgeProbeOutcome {
    BridgeProbeOutcome::Unavailable
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveLinuxSoundServers {
    pipewire: bool,
    pulseaudio: bool,
}

impl ActiveLinuxSoundServers {
    fn any(self) -> bool {
        self.pipewire || self.pulseaudio
    }
}

#[cfg(target_os = "linux")]
fn active_linux_sound_servers() -> ActiveLinuxSoundServers {
    use std::os::unix::net::UnixStream;

    let mut pipewire = std::env::var_os("PIPEWIRE_REMOTE").is_some_and(|v| !v.is_empty());
    let mut pulseaudio = std::env::var_os("PULSE_SERVER").is_some_and(|v| !v.is_empty());
    if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR") {
        let base = std::path::PathBuf::from(runtime_dir);
        // Probe live Unix sockets rather than static ALSA hints or stale socket files.
        if !pipewire && UnixStream::connect(base.join("pipewire-0")).is_ok() {
            pipewire = true;
        }
        if !pulseaudio && UnixStream::connect(base.join("pulse").join("native")).is_ok() {
            pulseaudio = true;
        }
    }
    ActiveLinuxSoundServers { pipewire, pulseaudio }
}

#[cfg(not(target_os = "linux"))]
fn active_linux_sound_servers() -> ActiveLinuxSoundServers {
    ActiveLinuxSoundServers { pipewire: false, pulseaudio: false }
}

fn validate_non_monitor_source(raw_source: &str) -> Result<String, PlatformError> {
    let Some(source) = normalize_resolved_source_name(raw_source) else {
        return Err(PlatformError::AudioUnavailable(
            "resolved audio capture source name was empty or symbolic; refusing to capture".into(),
        ));
    };
    if is_monitor_source(Some(&source), Some(&source)) {
        return Err(PlatformError::AudioUnavailable(format!(
            "default audio input source '{source}' is an output monitor; refusing to capture desktop playback"
        )));
    }
    Ok(source)
}

#[derive(Debug, Clone)]
struct PipeWireNodeMeta {
    id: String,
    node_name: String,
    display_name: Option<String>,
    direction: DeviceDirection,
}

fn is_pipewire_synthetic_device_id(id: &str) -> bool {
    let lower = id.trim().to_ascii_lowercase();
    let stripped = lower.strip_prefix("pipewire:").unwrap_or(&lower);
    matches!(stripped, "input_default" | "output_default" | "sink_default")
}

fn is_pipewire_fallback_null_sink(node_name: &str, display_name: Option<&str>) -> bool {
    let lower_node = node_name.trim().to_ascii_lowercase();
    if lower_node == "auto_null"
        || lower_node.starts_with("auto_null.")
        || lower_node == "null"
        || lower_node.ends_with(".null")
        || lower_node.contains("null-sink")
        || lower_node.contains("null_sink")
        || lower_node.contains("dummy")
    {
        return true;
    }
    if let Some(name) = display_name {
        let lower_name = name.trim().to_ascii_lowercase();
        if lower_name == "dummy output"
            || lower_name == "null output"
            || lower_name == "auto_null"
            || lower_name.contains("discard all samples")
        {
            return true;
        }
    }
    false
}

fn validate_non_null_sound_server_sink(
    server_label: &str,
    outcome: BridgeProbeOutcome,
) -> Result<String, PlatformError> {
    match outcome {
        BridgeProbeOutcome::Source(raw_sink) => {
            let Some(sink_name) = normalize_resolved_source_name(&raw_sink) else {
                return Err(PlatformError::AudioUnavailable(format!(
                    "resolved {server_label} default audio sink name was empty or symbolic"
                )));
            };
            if is_pipewire_fallback_null_sink(&sink_name, None) {
                return Err(PlatformError::AudioUnavailable(format!(
                    "{server_label} default output sink '{sink_name}' is a fallback null sink"
                )));
            }
            Ok(sink_name)
        }
        BridgeProbeOutcome::NoDefault => {
            Err(PlatformError::AudioUnavailable(format!("{server_label} has no default audio output sink configured")))
        }
        BridgeProbeOutcome::Unavailable => Err(PlatformError::AudioUnavailable(format!(
            "unable to verify {server_label} default audio output sink; refusing unverified ALSA bridge playback"
        ))),
    }
}

fn verify_alsa_sound_server_output_sink_with<F>(
    active: ActiveLinuxSoundServers,
    mut probe: F,
) -> Result<ActiveLinuxSoundServers, PlatformError>
where
    F: FnMut(PipeWireMetadataProbe) -> BridgeProbeOutcome,
{
    let mut verified = ActiveLinuxSoundServers { pipewire: false, pulseaudio: false };
    let mut pactl_verified_pipewire = false;

    if active.pipewire {
        let pw_outcome = match probe(PipeWireMetadataProbe::Sink) {
            BridgeProbeOutcome::Unavailable => {
                let via_pactl = probe(PipeWireMetadataProbe::SinkViaPactl);
                if matches!(via_pactl, BridgeProbeOutcome::Source(_)) {
                    pactl_verified_pipewire = true;
                }
                via_pactl
            }
            other => other,
        };
        validate_non_null_sound_server_sink("PipeWire", pw_outcome)?;
        verified.pipewire = true;
        if pactl_verified_pipewire {
            verified.pulseaudio = active.pulseaudio;
        }
    }

    if active.pulseaudio && !pactl_verified_pipewire {
        let pa_outcome = probe(PipeWireMetadataProbe::PulseSink);
        match pa_outcome {
            // If PipeWire was already verified via `pw-metadata` and `pactl` is simply absent,
            // do not fail PipeWire playback, but do not mark `pulse` as a verified bridge either.
            BridgeProbeOutcome::Unavailable if verified.pipewire => {}
            other => {
                validate_non_null_sound_server_sink("PulseAudio", other)?;
                verified.pulseaudio = true;
            }
        }
    }

    if !verified.any() {
        return Err(PlatformError::AudioUnavailable(
            "unable to verify active sound server default audio output sink".into(),
        ));
    }
    Ok(verified)
}

fn is_alsa_null_or_dummy_output(device_id: Option<&str>, display_name: Option<&str>) -> bool {
    if let Some(id) = device_id {
        let lower = id.trim().to_ascii_lowercase();
        let pcm = lower.strip_prefix("alsa:").unwrap_or(&lower);
        if pcm == "null"
            || pcm.starts_with("null:")
            || pcm.contains("card=dummy")
            || pcm.contains("card=null")
            || pcm.contains("card=loopback")
        {
            return true;
        }
    }
    if let Some(name) = display_name {
        let lower = name.trim().to_ascii_lowercase();
        if lower.contains("discard all samples")
            || lower.contains("dummy")
            || lower.contains("loopback")
            || lower == "null"
            || lower == "null output"
        {
            return true;
        }
    }
    false
}

#[cfg(any(target_os = "linux", test))]
fn validate_pulseaudio_input_source(raw_source: &str, display_name: Option<&str>) -> Result<String, PlatformError> {
    let source = validate_non_monitor_source(raw_source)?;
    if is_monitor_source(Some(&source), display_name) || is_pipewire_sink_node_name(&source, display_name) {
        return Err(PlatformError::AudioUnavailable(format!(
            "PulseAudio default input source '{source}' is an output monitor or null sink; refusing to capture desktop playback"
        )));
    }
    Ok(source)
}

#[cfg(any(target_os = "linux", test))]
fn validate_pulseaudio_output_sink(raw_sink: &str, display_name: Option<&str>) -> Result<String, PlatformError> {
    let Some(sink) = normalize_resolved_source_name(raw_sink) else {
        return Err(PlatformError::AudioUnavailable(
            "resolved PulseAudio default audio sink name was empty or symbolic".into(),
        ));
    };
    if is_pipewire_fallback_null_sink(&sink, display_name) {
        return Err(PlatformError::AudioUnavailable(format!(
            "PulseAudio default output sink '{sink}' is a fallback null sink"
        )));
    }
    Ok(sink)
}

fn select_alsa_sound_server_bridge_output_indices(
    devices: &[AlsaDirectDeviceMeta],
    allowed: ActiveLinuxSoundServers,
) -> Vec<usize> {
    devices
        .iter()
        .enumerate()
        .filter_map(|(idx, dev)| {
            // Match ONLY explicit ALSA bridge PCM IDs (`pipewire`/`pulse`), never display names
            // (which CPAL derives from ALSA hint descriptions independently of the PCM opened).
            let id = dev.id.trim().to_ascii_lowercase();
            let is_pipewire_bridge = matches!(id.as_str(), "alsa:pipewire" | "pipewire");
            let is_pulse_bridge = matches!(id.as_str(), "alsa:pulse" | "pulse");
            ((allowed.pipewire && is_pipewire_bridge) || (allowed.pulseaudio && is_pulse_bridge)).then_some(idx)
        })
        .collect()
}

fn is_pipewire_sink_node_name(node_name: &str, display_name: Option<&str>) -> bool {
    let lower = node_name.trim().to_ascii_lowercase();
    is_monitor_label(&lower)
        || is_pipewire_fallback_null_sink(&lower, display_name)
        || lower.starts_with("alsa_output.")
        || lower.starts_with("bluez_output.")
}

fn select_pipewire_input_node_index<F>(nodes: &[PipeWireNodeMeta], mut probe: F) -> Result<usize, PlatformError>
where
    F: FnMut(PipeWireMetadataProbe) -> BridgeProbeOutcome,
{
    let concrete: Vec<(usize, &PipeWireNodeMeta)> =
        nodes.iter().enumerate().filter(|(_, n)| !is_pipewire_synthetic_device_id(&n.id)).collect();
    if concrete.is_empty() {
        return Err(PlatformError::AudioUnavailable("no PipeWire audio input device available".into()));
    }

    let source_outcome = match probe(PipeWireMetadataProbe::Source) {
        BridgeProbeOutcome::Unavailable => probe(PipeWireMetadataProbe::SourceViaPactl),
        other => other,
    };

    match source_outcome {
        BridgeProbeOutcome::Source(raw_source) => {
            let source = validate_non_monitor_source(&raw_source)?;
            if is_pipewire_sink_node_name(&source, None) {
                return Err(PlatformError::AudioUnavailable(format!(
                    "PipeWire default input source '{source}' refers to an output sink; refusing to capture desktop playback"
                )));
            }
            let Some((idx, node)) = concrete.iter().find(|(_, n)| n.node_name == source) else {
                return Err(PlatformError::AudioUnavailable(format!(
                    "PipeWire default input source '{source}' was not found among capture nodes"
                )));
            };
            if is_monitor_source(Some(&node.id), node.display_name.as_deref())
                || is_pipewire_sink_node_name(&node.node_name, node.display_name.as_deref())
            {
                return Err(PlatformError::AudioUnavailable(format!(
                    "PipeWire input node '{}' is an output monitor or sink; refusing to capture desktop playback",
                    node.node_name
                )));
            }
            // CPAL 0.18.2 exposes PipeWire `Audio/Sink` nodes as `DeviceDirection::Duplex` and
            // sets `STREAM_CAPTURE_SINK=true` when opening them for input, whereas `Audio/Source`
            // nodes are strictly `DeviceDirection::Input`. Require `DeviceDirection::Input` so no
            // custom-named playback sink can ever be captured as a microphone.
            if node.direction != DeviceDirection::Input {
                return Err(PlatformError::AudioUnavailable(format!(
                    "PipeWire node '{}' is not a dedicated Audio/Source input (direction={:?}); refusing ambiguous capture",
                    node.node_name, node.direction
                )));
            }
            Ok(*idx)
        }
        BridgeProbeOutcome::NoDefault => {
            Err(PlatformError::AudioUnavailable("PipeWire has no default audio input source available".into()))
        }
        BridgeProbeOutcome::Unavailable => {
            let dedicated_sources: Vec<(usize, &PipeWireNodeMeta)> = concrete
                .into_iter()
                .filter(|(_, n)| {
                    n.direction == DeviceDirection::Input
                        && !is_monitor_source(Some(&n.id), n.display_name.as_deref())
                        && !is_pipewire_sink_node_name(&n.node_name, n.display_name.as_deref())
                })
                .collect();
            if dedicated_sources.len() == 1 {
                Ok(dedicated_sources[0].0)
            } else {
                Err(PlatformError::AudioUnavailable(
                    "unable to identify unambiguous PipeWire microphone source; refusing to capture".into(),
                ))
            }
        }
    }
}

fn select_pipewire_output_node_index<F>(nodes: &[PipeWireNodeMeta], mut probe: F) -> Result<usize, PlatformError>
where
    F: FnMut(PipeWireMetadataProbe) -> BridgeProbeOutcome,
{
    // CPAL 0.18.2 exposes PipeWire `Audio/Sink` and `Audio/Duplex` hardware nodes with
    // `DeviceDirection::Duplex`, while `Stream/Output/Audio` application streams are
    // `DeviceDirection::Output`. Restrict to concrete non-null hardware sinks so assistant audio
    // cannot be pinned to an unrelated stream or Dummy Output (`auto_null`).
    let real_sinks: Vec<(usize, &PipeWireNodeMeta)> = nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| {
            !is_pipewire_synthetic_device_id(&n.id)
                && n.direction == DeviceDirection::Duplex
                && !is_pipewire_fallback_null_sink(&n.node_name, n.display_name.as_deref())
        })
        .collect();
    if real_sinks.is_empty() {
        return Err(PlatformError::AudioUnavailable("no physical PipeWire audio output device available".into()));
    }

    let sink_outcome = match probe(PipeWireMetadataProbe::Sink) {
        BridgeProbeOutcome::Unavailable => probe(PipeWireMetadataProbe::SinkViaPactl),
        other => other,
    };

    match sink_outcome {
        BridgeProbeOutcome::Source(raw_sink) => {
            let Some(sink_name) = normalize_resolved_source_name(&raw_sink) else {
                return Err(PlatformError::AudioUnavailable(
                    "resolved PipeWire default audio sink name was empty or symbolic".into(),
                ));
            };
            if is_pipewire_fallback_null_sink(&sink_name, None) {
                return Err(PlatformError::AudioUnavailable(format!(
                    "PipeWire default output sink '{sink_name}' is a fallback null sink"
                )));
            }
            let Some((idx, _)) = real_sinks.iter().find(|(_, n)| n.node_name == sink_name) else {
                return Err(PlatformError::AudioUnavailable(format!(
                    "PipeWire default output sink '{sink_name}' did not match any eligible physical sink"
                )));
            };
            Ok(*idx)
        }
        BridgeProbeOutcome::NoDefault => {
            Err(PlatformError::AudioUnavailable("PipeWire has no default audio output sink configured".into()))
        }
        BridgeProbeOutcome::Unavailable => {
            if real_sinks.len() == 1 {
                Ok(real_sinks[0].0)
            } else {
                Err(PlatformError::AudioUnavailable(
                    "unable to determine default PipeWire output sink among multiple physical sinks".into(),
                ))
            }
        }
    }
}

#[derive(Debug, Clone)]
struct AlsaDirectDeviceMeta {
    id: String,
    display_name: Option<String>,
}

fn alsa_direct_pcm_priority_card_and_device(id: &str) -> Option<(u8, String, u32)> {
    let lower = id.trim().to_ascii_lowercase();
    let pcm = lower.strip_prefix("alsa:").unwrap_or(&lower);
    // Accept only explicit physical hardware PCM endpoints (`plughw:` / `hw:`). Unresolved
    // aliases like `sysdefault:CARD=X` can route to non-zero PCM devices (e.g., USB-Audio.conf
    // device 1) and must not fabricate a fictitious `DEV=0`.
    let (priority, rest) = if let Some(rest) = pcm.strip_prefix("plughw:") {
        (0u8, rest)
    } else {
        let rest = pcm.strip_prefix("hw:")?;
        (1u8, rest)
    };
    let parts: Vec<&str> = rest.split(',').map(str::trim).filter(|s| !s.is_empty()).collect();
    let card = parts
        .iter()
        .find_map(|part| part.strip_prefix("card="))
        .or_else(|| parts.first().copied())
        .map(str::trim)
        .filter(|s| !s.is_empty())?;
    if matches!(card, "loopback" | "dummy" | "null") {
        return None;
    }
    let dev = if let Some(dev_str) = parts.iter().find_map(|part| part.strip_prefix("dev=")) {
        dev_str.trim().parse::<u32>().ok()?
    } else if parts.len() >= 2 && !parts[1].contains('=') {
        parts[1].parse::<u32>().ok()?
    } else {
        0
    };
    Some((priority, card.to_owned(), dev))
}

#[cfg(target_os = "linux")]
fn resolve_linux_alsa_card_index(card_token: &str) -> Option<u32> {
    if let Ok(num) = card_token.parse::<u32>() {
        return Some(num);
    }
    let entries = std::fs::read_dir("/proc/asound").ok()?;
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(fname_str) = fname.to_str() else {
            continue;
        };
        let Some(num_str) = fname_str.strip_prefix("card") else {
            continue;
        };
        let Ok(card_idx) = num_str.parse::<u32>() else {
            continue;
        };
        if let Ok(id_text) = std::fs::read_to_string(entry.path().join("id"))
            && id_text.trim().eq_ignore_ascii_case(card_token)
        {
            return Some(card_idx);
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn resolve_linux_alsa_card_index(card_token: &str) -> Option<u32> {
    card_token.parse::<u32>().ok()
}

fn select_direct_alsa_only_pcm_index_with<F>(
    devices: &[AlsaDirectDeviceMeta],
    preferred_card_env: Option<&str>,
    preferred_device_env: Option<&str>,
    reject_monitors: bool,
    mut resolve_card_index: F,
) -> Option<usize>
where
    F: FnMut(&str) -> Option<u32>,
{
    #[derive(Debug, Clone, PartialEq, Eq)]
    enum CardKey {
        Physical(u32),
        Symbolic(String),
    }

    let mut raw_candidates: Vec<(usize, u8, CardKey, u32, bool)> = Vec::new();
    let mut has_physical = false;
    for (idx, dev) in devices.iter().enumerate() {
        if reject_monitors && is_monitor_source(Some(&dev.id), dev.display_name.as_deref()) {
            continue;
        }
        if is_alsa_null_or_dummy_output(Some(&dev.id), dev.display_name.as_deref()) {
            continue;
        }
        let Some((priority, card, pcm_dev)) = alsa_direct_pcm_priority_card_and_device(&dev.id) else {
            continue;
        };
        let key = match resolve_card_index(&card) {
            Some(num) => {
                has_physical = true;
                CardKey::Physical(num)
            }
            None => CardKey::Symbolic(card),
        };
        let is_physical = matches!(key, CardKey::Physical(_));
        raw_candidates.push((idx, priority, key, pcm_dev, is_physical));
    }
    if raw_candidates.is_empty() {
        return None;
    }

    // CPAL's ALSA enumerator always emits numeric `hw:CARD=<n>,DEV=<m>` / `plughw:CARD=<n>,DEV=<m>`
    // for every physical capture card alongside symbolic ALSA hint aliases (`CARD=USB`). When
    // physical numeric cards are present, drop unmapped symbolic aliases so a single physical card
    // appearing under both symbolic and numeric IDs never creates fake ambiguity.
    let candidates: Vec<(usize, u8, CardKey, u32)> = raw_candidates
        .into_iter()
        .filter(|(_, _, _, _, is_phys)| !has_physical || *is_phys)
        .map(|(idx, priority, key, pcm_dev, _)| (idx, priority, key, pcm_dev))
        .collect();
    if candidates.is_empty() {
        return None;
    }

    let preferred_key = preferred_card_env.map(str::trim).filter(|s| !s.is_empty()).map(|raw| {
        let lower = raw.to_ascii_lowercase();
        match resolve_card_index(&lower) {
            Some(num) => CardKey::Physical(num),
            None => CardKey::Symbolic(lower),
        }
    });

    let target_card = if let Some(pref) = preferred_key {
        if candidates.iter().any(|(_, _, c, _)| c == &pref) {
            pref
        } else {
            return None;
        }
    } else {
        let mut unique_cards: Vec<&CardKey> = Vec::new();
        for (_, _, card, _) in &candidates {
            if !unique_cards.contains(&card) {
                unique_cards.push(card);
            }
        }
        if unique_cards.len() == 1 {
            unique_cards[0].clone()
        } else {
            // Multiple capture cards without `ALSA_PCM_CARD`/`ALSA_CARD`: ALSA's
            // `defaults.pcm.card` may be configured via `/etc/asound.conf` or `~/.asoundrc`,
            // so fail closed rather than silently capturing card 0.
            return None;
        }
    };

    let card_candidates: Vec<(usize, u8, u32)> = candidates
        .into_iter()
        .filter(|(_, _, card, _)| card == &target_card)
        .map(|(idx, priority, _, pcm_dev)| (idx, priority, pcm_dev))
        .collect();

    let target_dev = if let Some(raw_dev) = preferred_device_env.map(str::trim).filter(|s| !s.is_empty()) {
        let parsed = raw_dev.parse::<u32>().ok()?;
        if card_candidates.iter().any(|(_, _, d)| *d == parsed) {
            parsed
        } else {
            return None;
        }
    } else {
        let mut unique_devs: Vec<u32> = Vec::new();
        for &(_, _, pcm_dev) in &card_candidates {
            if !unique_devs.contains(&pcm_dev) {
                unique_devs.push(pcm_dev);
            }
        }
        if unique_devs.len() == 1 {
            unique_devs[0]
        } else {
            // Multiple capture PCMs on the selected card without explicit ALSA_PCM_DEVICE:
            // fail closed rather than silently capturing the wrong input device.
            return None;
        }
    };

    card_candidates
        .into_iter()
        .filter(|(_, _, pcm_dev)| *pcm_dev == target_dev)
        .min_by_key(|(idx, priority, _)| (*priority, *idx))
        .map(|(idx, _, _)| idx)
}

fn select_direct_alsa_only_input_index_with<F>(
    devices: &[AlsaDirectDeviceMeta],
    preferred_card_env: Option<&str>,
    preferred_device_env: Option<&str>,
    resolve_card_index: F,
) -> Option<usize>
where
    F: FnMut(&str) -> Option<u32>,
{
    select_direct_alsa_only_pcm_index_with(devices, preferred_card_env, preferred_device_env, true, resolve_card_index)
}

fn select_direct_alsa_only_output_index_with<F>(
    devices: &[AlsaDirectDeviceMeta],
    preferred_card_env: Option<&str>,
    preferred_device_env: Option<&str>,
    resolve_card_index: F,
) -> Option<usize>
where
    F: FnMut(&str) -> Option<u32>,
{
    select_direct_alsa_only_pcm_index_with(devices, preferred_card_env, preferred_device_env, false, resolve_card_index)
}

fn host_prefers_fixed_low_latency_buffer(host: &cpal::Host) -> bool {
    #[cfg(target_os = "macos")]
    {
        host.id() != cpal::HostId::CoreAudio
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = host;
        true
    }
}

fn select_low_latency_stream_config(
    supported: &SupportedStreamConfig,
    target_duration: Duration,
    use_fixed_buffer: bool,
) -> StreamConfig {
    let mut config: StreamConfig = (*supported).into();
    if !use_fixed_buffer {
        return config;
    }
    if let SupportedBufferSize::Range { min, max } = supported.buffer_size()
        && *min <= *max
    {
        let target_frames = ((u128::from(config.sample_rate) * target_duration.as_nanos()) / 1_000_000_000)
            .clamp(1, u128::from(u32::MAX)) as u32;
        config.buffer_size = BufferSize::Fixed(target_frames.clamp(*min, *max));
    }
    config
}

fn open_candidates_with_cancellation<C, M, S, FCheck, FBeginAct, FRevertAct, FBuild, FPlay>(
    direction: &str,
    candidates: Vec<C>,
    is_cancelled: FCheck,
    begin_activation: FBeginAct,
    revert_activation: FRevertAct,
    mut build_candidate: FBuild,
    mut play_stream: FPlay,
) -> Result<(M, S), PlatformError>
where
    FCheck: Fn() -> bool,
    FBeginAct: Fn() -> bool,
    FRevertAct: Fn(),
    FBuild: FnMut(&C, &dyn Fn() -> bool) -> Result<(M, S), CandidateOpenError>,
    FPlay: FnMut(&S) -> Result<(), PlatformError>,
{
    let cancelled_err = || PlatformError::Audio(format!("audio {direction} startup cancelled"));
    if is_cancelled() {
        return Err(cancelled_err());
    }
    if candidates.is_empty() {
        return Err(PlatformError::AudioUnavailable(format!("no default audio {direction} device available")));
    }

    let mut last_err: Option<PlatformError> = None;
    for candidate in candidates {
        if is_cancelled() {
            return Err(cancelled_err());
        }
        let (meta, stream) = match build_candidate(&candidate, &is_cancelled) {
            Ok(built) => built,
            Err(CandidateOpenError::Fatal(err)) => {
                if is_cancelled() {
                    return Err(cancelled_err());
                }
                return Err(err);
            }
            Err(CandidateOpenError::TryNext(err)) => {
                if is_cancelled() {
                    return Err(cancelled_err());
                }
                last_err = Some(err);
                continue;
            }
        };
        // Atomically transition from Preparing -> Activating under `startup_phase` lock; if the
        // caller already timed out or cancelled before native start, drop the unactivated stream
        // immediately without invoking `play_stream()`.
        if !begin_activation() || is_cancelled() {
            drop(stream);
            return Err(cancelled_err());
        }
        if let Err(err) = play_stream(&stream) {
            drop(stream);
            revert_activation();
            if is_cancelled() {
                return Err(cancelled_err());
            }
            last_err = Some(err);
            continue;
        }
        if is_cancelled() {
            drop(stream);
            return Err(cancelled_err());
        }
        return Ok((meta, stream));
    }

    Err(last_err
        .unwrap_or_else(|| PlatformError::AudioUnavailable(format!("no usable audio {direction} device available"))))
}

fn is_pipewire_host(host: &cpal::Host) -> bool {
    #[cfg(target_os = "linux")]
    {
        host.id() == cpal::HostId::PipeWire
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = host;
        false
    }
}

fn is_alsa_host(host: &cpal::Host) -> bool {
    #[cfg(any(target_os = "linux", target_os = "dragonfly", target_os = "freebsd", target_os = "netbsd"))]
    {
        host.id() == cpal::HostId::Alsa
    }
    #[cfg(not(any(target_os = "linux", target_os = "dragonfly", target_os = "freebsd", target_os = "netbsd")))]
    {
        let _ = host;
        false
    }
}

fn collect_input_candidates(
    host: &cpal::Host,
    deadline: Instant,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Vec<(cpal::Device, Option<String>)>, PlatformError> {
    if is_pipewire_host(host) {
        let enumerated: Vec<cpal::Device> = host.input_devices().ok().map(|devs| devs.collect()).unwrap_or_default();
        let metas: Vec<PipeWireNodeMeta> = enumerated
            .iter()
            .map(|dev| {
                let id = dev.id().ok().map(|i| i.to_string()).unwrap_or_default();
                let node_name = id.strip_prefix("pipewire:").unwrap_or(&id).to_owned();
                let desc = dev.description().ok();
                PipeWireNodeMeta {
                    id,
                    node_name,
                    display_name: desc.as_ref().map(|d| d.name().to_owned()),
                    direction: desc.map_or(DeviceDirection::Unknown, |d| d.direction()),
                }
            })
            .collect();
        let probe_deadline = deadline.min(Instant::now() + Duration::from_secs(2));
        let idx = select_pipewire_input_node_index(&metas, |probe| {
            probe_linux_bridge_source(probe, probe_deadline, is_cancelled)
        })?;
        let display_name = metas[idx].display_name.clone();
        let device = enumerated.into_iter().nth(idx).ok_or_else(|| {
            PlatformError::AudioUnavailable("resolved PipeWire input node disappeared during startup".into())
        })?;
        return Ok(vec![(device, display_name)]);
    }

    if is_alsa_host(host) {
        // ALSA sound-server bridges (`default`, `pulse`, `pipewire`) cannot bind capture to a
        // verified non-monitor source or detect server-side stream moves to a monitor. Refuse
        // unpinned bridges whenever a sound server is actively running (not merely installed as
        // static ALSA PCM hints); PipeWire and direct PulseAudio handle sound-server capture
        // natively, and on ALSA-only hosts bind directly to the unambiguous physical capture PCM.
        if active_linux_sound_servers().any() {
            return Err(PlatformError::AudioUnavailable(
                "ALSA sound-server capture bridges cannot pin a verified non-monitor microphone; use PipeWire or PulseAudio"
                    .into(),
            ));
        }

        let enumerated: Vec<cpal::Device> = host.input_devices().ok().map(|devs| devs.collect()).unwrap_or_default();
        let metas: Vec<AlsaDirectDeviceMeta> = enumerated
            .iter()
            .map(|dev| AlsaDirectDeviceMeta {
                id: dev.id().ok().map(|i| i.to_string()).unwrap_or_default(),
                display_name: device_name(dev),
            })
            .collect();
        let preferred_card = std::env::var("ALSA_PCM_CARD").ok().or_else(|| std::env::var("ALSA_CARD").ok());
        let preferred_device = std::env::var("ALSA_PCM_DEVICE").ok();
        let Some(idx) = select_direct_alsa_only_input_index_with(
            &metas,
            preferred_card.as_deref(),
            preferred_device.as_deref(),
            resolve_linux_alsa_card_index,
        ) else {
            return Err(PlatformError::AudioUnavailable(
                "no unambiguous direct ALSA hardware microphone available".into(),
            ));
        };
        let display_name = metas[idx].display_name.clone();
        let device = enumerated.into_iter().nth(idx).ok_or_else(|| {
            PlatformError::AudioUnavailable("selected ALSA hardware capture device disappeared during startup".into())
        })?;
        return Ok(vec![(device, display_name)]);
    }

    let mut out = Vec::new();
    if let Some(default_dev) = host.default_input_device() {
        let name = device_name(&default_dev);
        out.push((default_dev, name));
    }
    Ok(out)
}

fn collect_output_candidates(
    host: &cpal::Host,
    deadline: Instant,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Vec<cpal::Device>, PlatformError> {
    if is_pipewire_host(host) {
        let enumerated: Vec<cpal::Device> = host.output_devices().ok().map(|devs| devs.collect()).unwrap_or_default();
        let metas: Vec<PipeWireNodeMeta> = enumerated
            .iter()
            .map(|dev| {
                let id = dev.id().ok().map(|i| i.to_string()).unwrap_or_default();
                let node_name = id.strip_prefix("pipewire:").unwrap_or(&id).to_owned();
                let desc = dev.description().ok();
                PipeWireNodeMeta {
                    id,
                    node_name,
                    display_name: desc.as_ref().map(|d| d.name().to_owned()),
                    direction: desc.map_or(DeviceDirection::Unknown, |d| d.direction()),
                }
            })
            .collect();
        let probe_deadline = deadline.min(Instant::now() + Duration::from_secs(2));
        let idx = select_pipewire_output_node_index(&metas, |probe| {
            probe_linux_bridge_source(probe, probe_deadline, is_cancelled)
        })?;
        let device = enumerated.into_iter().nth(idx).ok_or_else(|| {
            PlatformError::AudioUnavailable("resolved PipeWire output sink disappeared during startup".into())
        })?;
        return Ok(vec![device]);
    }

    if is_alsa_host(host) {
        let enumerated: Vec<cpal::Device> = host.output_devices().ok().map(|devs| devs.collect()).unwrap_or_default();
        let metas: Vec<AlsaDirectDeviceMeta> = enumerated
            .iter()
            .map(|dev| AlsaDirectDeviceMeta {
                id: dev.id().ok().map(|i| i.to_string()).unwrap_or_default(),
                display_name: device_name(dev),
            })
            .collect();

        let active = active_linux_sound_servers();
        if active.any() {
            let probe_deadline = deadline.min(Instant::now() + Duration::from_secs(2));
            let verified = verify_alsa_sound_server_output_sink_with(active, |probe| {
                probe_linux_bridge_source(probe, probe_deadline, is_cancelled)
            })?;
            // Open only the explicit verified sound-server bridge PCMs (`pipewire`/`pulse`),
            // never opaque `alsa:default` (which can silently route to `pcm.!default { type null }`).
            let bridge_indices = select_alsa_sound_server_bridge_output_indices(&metas, verified);
            if bridge_indices.is_empty() {
                return Err(PlatformError::AudioUnavailable(
                    "no verified ALSA sound-server output bridge available".into(),
                ));
            }
            let mut enumerated_opts: Vec<Option<cpal::Device>> = enumerated.into_iter().map(Some).collect();
            let mut out = Vec::with_capacity(bridge_indices.len());
            for idx in bridge_indices {
                if let Some(dev) = enumerated_opts[idx].take() {
                    out.push(dev);
                }
            }
            return Ok(out);
        }

        // ALSA-only host (no active PipeWire/PulseAudio server): bind directly to the unambiguous
        // physical ALSA playback hardware PCM (`plughw:`/`hw:`), never opaque `alsa:default`
        // (which can route to `pcm.!default { type null }` even when a physical card exists).
        let preferred_card = std::env::var("ALSA_PCM_CARD").ok().or_else(|| std::env::var("ALSA_CARD").ok());
        let preferred_device = std::env::var("ALSA_PCM_DEVICE").ok();
        let Some(idx) = select_direct_alsa_only_output_index_with(
            &metas,
            preferred_card.as_deref(),
            preferred_device.as_deref(),
            resolve_linux_alsa_card_index,
        ) else {
            return Err(PlatformError::AudioUnavailable(
                "no unambiguous physical ALSA audio output device available".into(),
            ));
        };
        let device = enumerated.into_iter().nth(idx).ok_or_else(|| {
            PlatformError::AudioUnavailable("selected ALSA hardware output device disappeared during startup".into())
        })?;
        return Ok(vec![device]);
    }

    let mut out = Vec::new();
    if let Some(default_dev) = host.default_output_device() {
        out.push(default_dev);
    }
    Ok(out)
}

fn build_cpal_input_stream<T: SizedSample>(
    device: &cpal::Device,
    stream_config: StreamConfig,
    channels: u16,
    signal: Arc<CaptureSignal>,
    timeout: Option<Duration>,
) -> Result<cpal::Stream, cpal::Error>
where
    f32: FromSample<T>,
{
    let err_signal = Arc::clone(&signal);
    let err_fn = move |err: cpal::Error| {
        if err_signal.is_cancelled() || !err_signal.running.load(Ordering::Acquire) {
            return;
        }
        if is_transient_input_stream_error(err.kind()) {
            debug!("Transient audio input stream event ({:?}): {err}", err.kind());
            return;
        }
        warn!("Terminal audio input stream error ({:?}): {err}", err.kind());
        err_signal.fail(err.to_string());
    };
    let rate = stream_config.sample_rate;
    device.build_input_stream(
        stream_config,
        move |data: &[T], info| {
            let now = Instant::now();
            let timestamp = info.timestamp();
            let delay = timestamp.callback.duration_since(timestamp.capture);
            let duration = Duration::from_secs_f64(data.len() as f64 / f64::from(channels) / f64::from(rate));
            let Some(captured_at) = now.checked_sub(delay.max(duration)) else { return };
            if !signal.running.load(Ordering::Acquire) || signal.is_cancelled() {
                return;
            }
            signal.mark_callback_seen();
            let mut stereo = Vec::new();
            mix_to_stereo_f32(data, channels, &mut stereo);
            signal.push_callback_chunk_at(captured_at, stereo);
        },
        err_fn,
        timeout,
    )
}

fn build_cpal_input_for_format(
    device: &cpal::Device,
    sample_format: SampleFormat,
    stream_config: StreamConfig,
    signal: &Arc<CaptureSignal>,
    timeout: Option<Duration>,
) -> Result<cpal::Stream, PlatformError> {
    let channels = stream_config.channels;
    let res = match sample_format {
        SampleFormat::I8 => build_cpal_input_stream::<i8>(device, stream_config, channels, Arc::clone(signal), timeout),
        SampleFormat::I16 => {
            build_cpal_input_stream::<i16>(device, stream_config, channels, Arc::clone(signal), timeout)
        }
        SampleFormat::I24 => {
            build_cpal_input_stream::<I24>(device, stream_config, channels, Arc::clone(signal), timeout)
        }
        SampleFormat::I32 => {
            build_cpal_input_stream::<i32>(device, stream_config, channels, Arc::clone(signal), timeout)
        }
        SampleFormat::I64 => {
            build_cpal_input_stream::<i64>(device, stream_config, channels, Arc::clone(signal), timeout)
        }
        SampleFormat::U8 => build_cpal_input_stream::<u8>(device, stream_config, channels, Arc::clone(signal), timeout),
        SampleFormat::U16 => {
            build_cpal_input_stream::<u16>(device, stream_config, channels, Arc::clone(signal), timeout)
        }
        SampleFormat::U24 => {
            build_cpal_input_stream::<U24>(device, stream_config, channels, Arc::clone(signal), timeout)
        }
        SampleFormat::U32 => {
            build_cpal_input_stream::<u32>(device, stream_config, channels, Arc::clone(signal), timeout)
        }
        SampleFormat::U64 => {
            build_cpal_input_stream::<u64>(device, stream_config, channels, Arc::clone(signal), timeout)
        }
        SampleFormat::F32 => {
            build_cpal_input_stream::<f32>(device, stream_config, channels, Arc::clone(signal), timeout)
        }
        SampleFormat::F64 => {
            build_cpal_input_stream::<f64>(device, stream_config, channels, Arc::clone(signal), timeout)
        }
        other => {
            return Err(PlatformError::Audio(format!("unsupported audio input sample format: {other:?}")));
        }
    };
    res.map_err(|err| map_cpal_startup_error("input", "build", err))
}

#[cfg(target_os = "linux")]
enum LinuxAudioBackend {
    Cpal(cpal::Host),
    DirectPulseAudio,
}

#[cfg(target_os = "linux")]
fn select_linux_audio_backend() -> Result<LinuxAudioBackend, PlatformError> {
    if cpal::available_hosts().contains(&cpal::HostId::PipeWire)
        && let Ok(host) = cpal::host_from_id(cpal::HostId::PipeWire)
    {
        return Ok(LinuxAudioBackend::Cpal(host));
    }
    if pulseaudio::socket_path_from_env().is_some() {
        return Ok(LinuxAudioBackend::DirectPulseAudio);
    }
    Ok(LinuxAudioBackend::Cpal(try_default_host()?))
}

#[cfg(target_os = "linux")]
struct PulseAudioClientGuard {
    client: Option<pulseaudio::Client>,
    shutdown_socket: std::os::unix::net::UnixStream,
}

#[cfg(target_os = "linux")]
impl PulseAudioClientGuard {
    fn connect_on_socket(
        socket: std::os::unix::net::UnixStream,
        cookie: Option<Vec<u8>>,
        io_timeout: Duration,
    ) -> Result<Self, PlatformError> {
        let bounded = io_timeout.max(Duration::from_millis(1));
        let _ = socket.set_read_timeout(Some(bounded));
        let _ = socket.set_write_timeout(Some(bounded));
        let shutdown_socket = socket.try_clone().map_err(|err| {
            PlatformError::AudioUnavailable(format!("failed to clone PulseAudio socket for teardown: {err}"))
        })?;
        match pulseaudio::Client::new_unix(c"opendyv", socket, cookie) {
            Ok(client) => Ok(Self { client: Some(client), shutdown_socket }),
            Err(err) => {
                let _ = shutdown_socket.shutdown(std::net::Shutdown::Both);
                Err(PlatformError::AudioUnavailable(format!("PulseAudio handshake failed: {err}")))
            }
        }
    }

    fn client(&self) -> &pulseaudio::Client {
        self.client.as_ref().expect("PulseAudio client still alive")
    }
}

#[cfg(target_os = "linux")]
impl Drop for PulseAudioClientGuard {
    fn drop(&mut self) {
        drop(self.client.take());
        // `pulseaudio` reactor blocks in `mio::Poll::poll(..., None)` without a wakeup on client
        // drop; shutting down the shared Unix socket wakes `poll` with EOF so the reactor exits
        // deterministically without leaking threads or file descriptors.
        let _ = self.shutdown_socket.shutdown(std::net::Shutdown::Both);
    }
}

#[cfg(target_os = "linux")]
fn probe_direct_pulseaudio_devices() -> Vec<AudioDeviceSummary> {
    use std::os::unix::net::UnixStream;

    let Some(socket_path) = pulseaudio::socket_path_from_env() else {
        return Vec::new();
    };
    let cookie = pulseaudio::cookie_path_from_env().and_then(|p| std::fs::read(p).ok());
    let Ok(socket) = UnixStream::connect(&socket_path) else {
        return Vec::new();
    };
    probe_direct_pulseaudio_devices_on_socket(socket, cookie)
}

#[cfg(target_os = "linux")]
fn probe_direct_pulseaudio_devices_on_socket(
    socket: std::os::unix::net::UnixStream,
    cookie: Option<Vec<u8>>,
) -> Vec<AudioDeviceSummary> {
    // Run the synchronous single-threaded Tokio runtime on a dedicated OS thread so callers
    // running inside `#[tokio::main]` (such as `opendyv doctor` or GUI startup) never panic
    // on nested `Runtime::block_on`.
    thread::Builder::new()
        .name("opendyv-pa-probe".into())
        .spawn(move || {
            use std::ffi::CString;

            let timeout = Duration::from_secs(2);
            let Ok(client_guard) = PulseAudioClientGuard::connect_on_socket(socket, cookie, timeout) else {
                return Vec::new();
            };
            let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_time().build() else {
                return Vec::new();
            };
            let client = client_guard.client();
            let default_in = CString::new(pulseaudio::protocol::DEFAULT_SOURCE.to_bytes())
                .ok()
                .and_then(|name| {
                    rt.block_on(async { tokio::time::timeout(timeout, client.source_info_by_name(name)).await })
                        .ok()
                        .and_then(Result::ok)
                })
                .map(|s| s.name);
            let default_out = CString::new(pulseaudio::protocol::DEFAULT_SINK.to_bytes())
                .ok()
                .and_then(|name| {
                    rt.block_on(async { tokio::time::timeout(timeout, client.sink_info_by_name(name)).await })
                        .ok()
                        .and_then(Result::ok)
                })
                .map(|s| s.name);

            let mut out = Vec::new();
            if let Ok(Ok(sources)) = rt.block_on(async { tokio::time::timeout(timeout, client.list_sources()).await }) {
                for s in sources {
                    let name = s
                        .description
                        .as_ref()
                        .map_or_else(|| s.name.to_string_lossy().into_owned(), |d| d.to_string_lossy().into_owned());
                    let is_default = default_in.as_ref().is_some_and(|def| def == &s.name);
                    out.push(AudioDeviceSummary { name, is_input: true, is_default });
                }
            }
            if let Ok(Ok(sinks)) = rt.block_on(async { tokio::time::timeout(timeout, client.list_sinks()).await }) {
                for s in sinks {
                    let name = s
                        .description
                        .as_ref()
                        .map_or_else(|| s.name.to_string_lossy().into_owned(), |d| d.to_string_lossy().into_owned());
                    let is_default = default_out.as_ref().is_some_and(|def| def == &s.name);
                    out.push(AudioDeviceSummary { name, is_input: false, is_default });
                }
            }
            out
        })
        .ok()
        .and_then(|handle| handle.join().ok())
        .unwrap_or_default()
}

#[allow(dead_code)]
enum ActiveInputStream {
    Cpal(cpal::Stream),
    #[cfg(target_os = "linux")]
    PulseAudio(PulseAudioCaptureStream),
}

#[allow(dead_code)]
enum ActiveOutputStream {
    Cpal(cpal::Stream),
    #[cfg(target_os = "linux")]
    PulseAudio(PulseAudioPlaybackStream),
}

#[cfg(target_os = "linux")]
struct PulseAudioCaptureStream {
    cancel: Arc<AtomicBool>,
    cancel_notify: Arc<tokio::sync::Notify>,
    monitor_thread: Option<JoinHandle<()>>,
    stream: Option<pulseaudio::RecordStream>,
    _client: PulseAudioClientGuard,
}

#[cfg(target_os = "linux")]
impl Drop for PulseAudioCaptureStream {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.cancel_notify.notify_waiters();
        if let Some(handle) = self.monitor_thread.take() {
            let _ = handle.join();
        }
        // Drop RecordStream before PulseAudioClientGuard so DeleteRecordStream is queued while
        // the reactor is still running, then PulseAudioClientGuard shuts down the socket.
        drop(self.stream.take());
    }
}

#[cfg(target_os = "linux")]
struct PulseAudioPlaybackStream {
    cancel: Arc<AtomicBool>,
    cancel_notify: Arc<tokio::sync::Notify>,
    monitor_thread: Option<JoinHandle<()>>,
    stream: Option<pulseaudio::PlaybackStream>,
    _client: PulseAudioClientGuard,
}

#[cfg(target_os = "linux")]
impl Drop for PulseAudioPlaybackStream {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Release);
        self.cancel_notify.notify_one();
        if let Some(handle) = self.monitor_thread.take() {
            let _ = handle.join();
        }
        // Drop PlaybackStream before PulseAudioClientGuard; never blocks waiting on `play_all()`
        // or server-side delete acknowledgment even if the server already removed the stream.
        drop(self.stream.take());
    }
}

/// Decodes an incoming PulseAudio `Float32Le` stereo byte slice into interleaved stereo `f32`
/// samples, preserving any partial trailing frame bytes across socket reads.
#[cfg(any(target_os = "linux", test))]
fn decode_pulseaudio_f32le_stereo_chunk(incoming: &[u8], leftover: &mut Vec<u8>) -> Vec<f32> {
    const FRAME_BYTES: usize = 8; // 2 channels * 4 bytes (f32le)

    let mut out = Vec::new();
    if leftover.is_empty() {
        let complete_bytes = (incoming.len() / FRAME_BYTES) * FRAME_BYTES;
        out.reserve(complete_bytes / 4);
        for &b in incoming[..complete_bytes].as_chunks::<4>().0 {
            out.push(sanitize_sample(f32::from_le_bytes(b)));
        }
        if complete_bytes < incoming.len() {
            leftover.extend_from_slice(&incoming[complete_bytes..]);
        }
        return out;
    }

    leftover.extend_from_slice(incoming);
    let complete_bytes = (leftover.len() / FRAME_BYTES) * FRAME_BYTES;
    if complete_bytes > 0 {
        out.reserve(complete_bytes / 4);
        for &b in leftover[..complete_bytes].as_chunks::<4>().0 {
            out.push(sanitize_sample(f32::from_le_bytes(b)));
        }
        leftover.drain(..complete_bytes);
    }
    out
}

#[cfg(target_os = "linux")]
fn validate_pulseaudio_source_info(
    source: &pulseaudio::protocol::SourceInfo,
) -> Result<(String, Option<String>), PlatformError> {
    if source.monitor_of_sink_index.is_some() || source.monitor_of_sink_name.is_some() {
        let name = source.name.to_string_lossy();
        return Err(PlatformError::AudioUnavailable(format!(
            "PulseAudio default input source '{name}' is a sink monitor; refusing to capture desktop playback"
        )));
    }
    let source_name = source.name.to_string_lossy().into_owned();
    let display_name = source.description.as_ref().map(|d| d.to_string_lossy().into_owned());
    let validated = validate_pulseaudio_input_source(&source_name, display_name.as_deref())?;
    Ok((validated, display_name))
}

#[cfg(target_os = "linux")]
fn validate_pulseaudio_sink_info(
    sink: &pulseaudio::protocol::SinkInfo,
) -> Result<(String, Option<String>), PlatformError> {
    let sink_name = sink.name.to_string_lossy().into_owned();
    let display_name = sink.description.as_ref().map(|d| d.to_string_lossy().into_owned());
    let validated = validate_pulseaudio_output_sink(&sink_name, display_name.as_deref())?;
    Ok((validated, display_name))
}

#[cfg(target_os = "linux")]
fn build_pulseaudio_record_stream_params(source_index: u32) -> pulseaudio::protocol::RecordStreamParams {
    use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
    use pulseaudio::protocol::{ChannelMap, ChannelPosition, RecordStreamParams, SampleFormat as PaFormat, SampleSpec};

    let sample_spec =
        SampleSpec { format: PaFormat::Float32Le, sample_rate: OPUS_SAMPLE_RATE, channels: OPUS_CHANNELS as u8 };
    let channel_map = ChannelMap::new([ChannelPosition::FrontLeft, ChannelPosition::FrontRight]);
    let fragment_bytes = (OPUS_FRAME_INTERLEAVED_SAMPLES * std::mem::size_of::<f32>()) as u32;
    RecordStreamParams {
        sample_spec,
        channel_map,
        source_index: Some(source_index),
        buffer_attr: BufferAttr {
            max_length: fragment_bytes.saturating_mul(2),
            fragment_size: fragment_bytes,
            ..Default::default()
        },
        flags: StreamFlags {
            // Start corked so activation happens strictly under `StartupPhase::Activating`,
            // forbid server-side rerouting to another source (e.g., a monitor), and ask PA for
            // low-latency 20 ms fragments.
            start_corked: true,
            no_move: true,
            adjust_latency: true,
            ..Default::default()
        },
        ..Default::default()
    }
}

#[cfg(target_os = "linux")]
fn build_pulseaudio_playback_stream_params(sink_index: u32) -> pulseaudio::protocol::PlaybackStreamParams {
    use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
    use pulseaudio::protocol::{
        ChannelMap, ChannelPosition, PlaybackStreamParams, SampleFormat as PaFormat, SampleSpec,
    };

    let sample_spec =
        SampleSpec { format: PaFormat::Float32Le, sample_rate: OPUS_SAMPLE_RATE, channels: OPUS_CHANNELS as u8 };
    let channel_map = ChannelMap::new([ChannelPosition::FrontLeft, ChannelPosition::FrontRight]);
    let fragment_bytes = (OPUS_FRAME_INTERLEAVED_SAMPLES * std::mem::size_of::<f32>()) as u32;
    let double_bytes = fragment_bytes.saturating_mul(2);
    PlaybackStreamParams {
        sample_spec,
        channel_map,
        sink_index: Some(sink_index),
        buffer_attr: BufferAttr {
            max_length: double_bytes,
            target_length: double_bytes,
            minimum_request_length: fragment_bytes,
            ..Default::default()
        },
        // Start corked so activation happens strictly under `StartupPhase::Activating`, pin
        // playback to the verified sink (`no_move`), and ask PA for low-latency 20-40 ms buffering.
        flags: StreamFlags { start_corked: true, no_move: true, adjust_latency: true, ..Default::default() },
        ..Default::default()
    }
}

#[cfg(target_os = "linux")]
fn open_direct_pulseaudio_input(
    signal: Arc<CaptureSignal>,
    startup_timeout: Duration,
) -> Result<(AudioStreamFormat, ActiveInputStream), PlatformError> {
    use std::os::unix::net::UnixStream;

    if signal.is_cancelled() {
        return Err(PlatformError::Audio("audio input startup cancelled".into()));
    }
    let socket_path = pulseaudio::socket_path_from_env()
        .ok_or_else(|| PlatformError::AudioUnavailable("PulseAudio server socket unavailable".into()))?;
    let cookie = pulseaudio::cookie_path_from_env().and_then(|p| std::fs::read(p).ok());
    let socket = UnixStream::connect(&socket_path)
        .map_err(|err| PlatformError::AudioUnavailable(format!("failed to connect to PulseAudio server: {err}")))?;
    open_direct_pulseaudio_input_on_socket(socket, cookie, signal, startup_timeout)
}

#[cfg(target_os = "linux")]
fn open_direct_pulseaudio_input_on_socket(
    socket: std::os::unix::net::UnixStream,
    cookie: Option<Vec<u8>>,
    signal: Arc<CaptureSignal>,
    startup_timeout: Duration,
) -> Result<(AudioStreamFormat, ActiveInputStream), PlatformError> {
    use std::ffi::CString;

    if signal.is_cancelled() {
        return Err(PlatformError::Audio("audio input startup cancelled".into()));
    }
    let readiness_deadline = startup_readiness_deadline(startup_timeout);
    let remaining = || -> Result<Duration, PlatformError> {
        if signal.is_cancelled() {
            return Err(PlatformError::Audio("audio input startup cancelled".into()));
        }
        let rem = readiness_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(PlatformError::AudioUnavailable("PulseAudio input startup timed out".into()));
        }
        Ok(rem.max(Duration::from_millis(1)))
    };

    let client_guard = PulseAudioClientGuard::connect_on_socket(socket, cookie, remaining()?)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|err| PlatformError::Audio(format!("failed to create PulseAudio runtime: {err}")))?;

    let default_source_name = CString::new(pulseaudio::protocol::DEFAULT_SOURCE.to_bytes())
        .map_err(|err| PlatformError::Audio(format!("invalid PulseAudio default source name: {err}")))?;
    let query_timeout = remaining()?;
    let source_info = rt
        .block_on(async {
            tokio::time::timeout(query_timeout, client_guard.client().source_info_by_name(default_source_name)).await
        })
        .map_err(|_| PlatformError::AudioUnavailable("timed out querying PulseAudio default input source".into()))?
        .map_err(|err| PlatformError::AudioUnavailable(format!("no PulseAudio audio input device available: {err}")))?;

    let (source_name, display_name) = validate_pulseaudio_source_info(&source_info)?;
    let params = build_pulseaudio_record_stream_params(source_info.index);

    let cb_signal = Arc::clone(&signal);
    let mut leftover = Vec::new();
    let mut partial_since = None;
    let callback = move |bytes: &[u8]| {
        if !cb_signal.running.load(Ordering::Acquire) || cb_signal.is_cancelled() {
            return;
        }
        let now = Instant::now();
        cb_signal.mark_callback_seen();
        let stereo = decode_pulseaudio_f32le_stereo_chunk(bytes, &mut leftover);
        let duration = Duration::from_secs_f64((stereo.len() / 2) as f64 / f64::from(OPUS_SAMPLE_RATE));
        let Some(start) = now.checked_sub(duration) else { return };
        let captured_at = partial_since.take().map_or(start, |previous| start.min(previous));
        if !leftover.is_empty() {
            partial_since = Some(if stereo.is_empty() { captured_at } else { start });
        }
        cb_signal.push_callback_chunk_at(captured_at, stereo);
    };

    let create_timeout = remaining()?;
    let stream = rt
        .block_on(async {
            tokio::time::timeout(create_timeout, client_guard.client().create_record_stream(params, callback)).await
        })
        .map_err(|_| PlatformError::AudioUnavailable("timed out creating PulseAudio input stream".into()))?
        .map_err(|err| PlatformError::AudioUnavailable(format!("failed to create PulseAudio input stream: {err}")))?;

    let attached_source = stream.sink();
    if attached_source != source_info.index {
        drop(stream);
        return Err(PlatformError::AudioUnavailable(format!(
            "PulseAudio attached capture stream to unexpected source index {attached_source} instead of verified source '{source_name}' ({})",
            source_info.index
        )));
    }

    if !signal.begin_activation() || signal.is_cancelled() {
        drop(stream);
        return Err(PlatformError::Audio("audio input startup cancelled".into()));
    }

    // Uncork inside `rt.block_on(async { timeout(...) })` and NEVER call `stream.started()`;
    // readiness is enforced by `wait_for_first_callback(readiness_deadline)` below so a silent or
    // suspended source returns `AudioUnavailable` promptly instead of hanging startup.
    let uncork_timeout = remaining()?;
    let uncork_res = rt.block_on(async { tokio::time::timeout(uncork_timeout, stream.uncork()).await });
    match uncork_res {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            drop(stream);
            signal.revert_activation_to_preparing();
            return Err(PlatformError::AudioUnavailable(format!("failed to start PulseAudio input stream: {err}")));
        }
        Err(_) => {
            drop(stream);
            signal.revert_activation_to_preparing();
            return Err(PlatformError::AudioUnavailable("timed out starting PulseAudio input stream".into()));
        }
    }

    let cancel = Arc::new(AtomicBool::new(false));
    let cancel_notify = Arc::new(tokio::sync::Notify::new());
    let monitor_cancel = Arc::clone(&cancel);
    let monitor_notify = Arc::clone(&cancel_notify);
    let monitor_signal = Arc::clone(&signal);
    let monitor_stream = stream.clone();
    let monitor_thread = match thread::Builder::new().name("opendyv-pa-in-mon".into()).spawn(move || {
        rt.block_on(async move {
            loop {
                if monitor_cancel.load(Ordering::Acquire) {
                    break;
                }
                let poll_res = tokio::select! {
                    biased;
                    () = monitor_notify.notified() => break,
                    res = tokio::time::timeout(Duration::from_secs(2), monitor_stream.timing_info()) => res,
                };
                match poll_res {
                    Ok(Ok(_)) => {}
                    Ok(Err(err)) => {
                        if !monitor_cancel.load(Ordering::Acquire) {
                            warn!("PulseAudio capture stream terminated: {err}");
                            monitor_signal.fail(format!("PulseAudio capture stream terminated: {err}"));
                        }
                        break;
                    }
                    Err(_) => {
                        if !monitor_cancel.load(Ordering::Acquire) {
                            warn!("PulseAudio capture stream health check timed out");
                            monitor_signal.fail("PulseAudio capture stream health check timed out".into());
                        }
                        break;
                    }
                }
                tokio::select! {
                    biased;
                    () = monitor_notify.notified() => break,
                    () = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
        });
    }) {
        Ok(handle) => handle,
        Err(err) => {
            drop(stream);
            return Err(PlatformError::Audio(format!("failed to spawn PulseAudio monitor thread: {err}")));
        }
    };

    let pa_stream = PulseAudioCaptureStream {
        cancel,
        cancel_notify,
        monitor_thread: Some(monitor_thread),
        stream: Some(stream),
        _client: client_guard,
    };

    if let Err(err) = signal.wait_for_first_callback(readiness_deadline) {
        drop(pa_stream);
        return Err(err);
    }

    Ok((
        AudioStreamFormat {
            sample_rate: OPUS_SAMPLE_RATE,
            channels: OPUS_CHANNELS,
            device_name: display_name.or(Some(source_name)),
        },
        ActiveInputStream::PulseAudio(pa_stream),
    ))
}

#[cfg(target_os = "linux")]
fn open_direct_pulseaudio_output(
    max_buffer_duration: Duration,
    signal: Arc<PlaybackSignal>,
    startup_timeout: Duration,
) -> Result<(AudioStreamFormat, AudioPlaybackBuffer, ActiveOutputStream), PlatformError> {
    use std::os::unix::net::UnixStream;

    if signal.is_cancelled() {
        return Err(PlatformError::Audio("audio output startup cancelled".into()));
    }
    let socket_path = pulseaudio::socket_path_from_env()
        .ok_or_else(|| PlatformError::AudioUnavailable("PulseAudio server socket unavailable".into()))?;
    let cookie = pulseaudio::cookie_path_from_env().and_then(|p| std::fs::read(p).ok());
    let socket = UnixStream::connect(&socket_path)
        .map_err(|err| PlatformError::AudioUnavailable(format!("failed to connect to PulseAudio server: {err}")))?;
    open_direct_pulseaudio_output_on_socket(socket, cookie, max_buffer_duration, signal, startup_timeout)
}

#[cfg(target_os = "linux")]
fn open_direct_pulseaudio_output_on_socket(
    socket: std::os::unix::net::UnixStream,
    cookie: Option<Vec<u8>>,
    max_buffer_duration: Duration,
    signal: Arc<PlaybackSignal>,
    startup_timeout: Duration,
) -> Result<(AudioStreamFormat, AudioPlaybackBuffer, ActiveOutputStream), PlatformError> {
    use std::ffi::CString;

    use pulseaudio::AsPlaybackSource;

    if signal.is_cancelled() {
        return Err(PlatformError::Audio("audio output startup cancelled".into()));
    }
    let readiness_deadline = startup_readiness_deadline(startup_timeout);
    let remaining = || -> Result<Duration, PlatformError> {
        if signal.is_cancelled() {
            return Err(PlatformError::Audio("audio output startup cancelled".into()));
        }
        let rem = readiness_deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(PlatformError::AudioUnavailable("PulseAudio output startup timed out".into()));
        }
        Ok(rem.max(Duration::from_millis(1)))
    };

    let client_guard = PulseAudioClientGuard::connect_on_socket(socket, cookie, remaining()?)?;
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
        .map_err(|err| PlatformError::Audio(format!("failed to create PulseAudio runtime: {err}")))?;

    let default_sink_name = CString::new(pulseaudio::protocol::DEFAULT_SINK.to_bytes())
        .map_err(|err| PlatformError::Audio(format!("invalid PulseAudio default sink name: {err}")))?;
    let query_timeout = remaining()?;
    let sink_info = rt
        .block_on(async {
            tokio::time::timeout(query_timeout, client_guard.client().sink_info_by_name(default_sink_name)).await
        })
        .map_err(|_| PlatformError::AudioUnavailable("timed out querying PulseAudio default output sink".into()))?
        .map_err(|err| {
            PlatformError::AudioUnavailable(format!("no PulseAudio audio output device available: {err}"))
        })?;

    let (sink_name, display_name) = validate_pulseaudio_sink_info(&sink_info)?;
    let buffer = AudioPlaybackBuffer::new_with_clear_epoch(
        OPUS_SAMPLE_RATE,
        OPUS_CHANNELS,
        max_buffer_duration,
        signal.external_clear_epoch(),
    )?;
    let mut last_flushed_epoch = buffer.current_epoch_pair();
    buffer.set_server_epoch(last_flushed_epoch);
    let params = build_pulseaudio_playback_stream_params(sink_info.index);

    let cancel = Arc::new(AtomicBool::new(false));
    let cb_cancel = Arc::clone(&cancel);
    let cb_signal = Arc::clone(&signal);
    let cb_buffer = buffer.clone();
    let mut sample_scratch = Vec::new();
    let callback = move |buf: &mut [u8]| -> usize {
        if cb_cancel.load(Ordering::Acquire) || !cb_signal.running.load(Ordering::Acquire) || cb_signal.is_cancelled() {
            return 0;
        }
        cb_signal.mark_callback_seen();
        cb_buffer.drain_into_f32le_bytes(&mut sample_scratch, buf)
    };

    let create_timeout = remaining()?;
    let stream = rt
        .block_on(async {
            tokio::time::timeout(
                create_timeout,
                client_guard.client().create_playback_stream(params, callback.as_playback_source()),
            )
            .await
        })
        .map_err(|_| PlatformError::AudioUnavailable("timed out creating PulseAudio output stream".into()))?
        .map_err(|err| PlatformError::AudioUnavailable(format!("failed to create PulseAudio output stream: {err}")))?;

    let attached_sink = stream.sink();
    if attached_sink != sink_info.index {
        drop(stream);
        return Err(PlatformError::AudioUnavailable(format!(
            "PulseAudio attached playback stream to unexpected sink index {attached_sink} instead of verified sink '{sink_name}' ({})",
            sink_info.index
        )));
    }

    if !signal.begin_activation() || signal.is_cancelled() {
        drop(stream);
        return Err(PlatformError::Audio("audio output startup cancelled".into()));
    }

    let uncork_timeout = remaining()?;
    let uncork_res = rt.block_on(async { tokio::time::timeout(uncork_timeout, stream.uncork()).await });
    match uncork_res {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            drop(stream);
            signal.revert_activation_to_preparing();
            return Err(PlatformError::AudioUnavailable(format!("failed to start PulseAudio output stream: {err}")));
        }
        Err(_) => {
            drop(stream);
            signal.revert_activation_to_preparing();
            return Err(PlatformError::AudioUnavailable("timed out starting PulseAudio output stream".into()));
        }
    }

    let cancel_notify = Arc::new(tokio::sync::Notify::new());
    let monitor_cancel = Arc::clone(&cancel);
    let monitor_notify = Arc::clone(&cancel_notify);
    let monitor_flush = signal.flush_notify();
    let monitor_buffer = buffer.clone();
    let monitor_signal = Arc::clone(&signal);
    let monitor_stream = stream.clone();
    let monitor_thread = match thread::Builder::new().name("opendyv-pa-out-mon".into()).spawn(move || {
        rt.block_on(async move {
            let mut next_health_check = tokio::time::Instant::now();
            loop {
                if monitor_cancel.load(Ordering::Acquire) {
                    break;
                }
                let current_epoch = monitor_buffer.current_epoch_pair();
                if current_epoch != last_flushed_epoch {
                    let flush = tokio::select! {
                        biased;
                        () = monitor_notify.notified() => break,
                        result = tokio::time::timeout(Duration::from_millis(250), monitor_stream.flush()) => result,
                    };
                    match flush {
                        Ok(Ok(())) => {
                            monitor_buffer.set_server_epoch(current_epoch);
                            last_flushed_epoch = current_epoch;
                        }
                        Ok(Err(err)) => {
                            monitor_signal.fail(format!("PulseAudio playback flush failed: {err}"));
                            break;
                        }
                        Err(_) => {
                            monitor_signal.fail("PulseAudio playback flush timed out".into());
                            break;
                        }
                    }
                    continue;
                }
                if tokio::time::Instant::now() >= next_health_check {
                    let poll_res = tokio::select! {
                        biased;
                        () = monitor_notify.notified() => break,
                        () = monitor_flush.notified() => continue,
                        res = tokio::time::timeout(Duration::from_secs(2), monitor_stream.timing_info()) => res,
                    };
                    match poll_res {
                        Ok(Ok(_)) => {
                            next_health_check = tokio::time::Instant::now() + Duration::from_millis(100);
                        }
                        Ok(Err(err)) => {
                            if !monitor_cancel.load(Ordering::Acquire) {
                                warn!("PulseAudio playback stream terminated: {err}");
                                monitor_signal.fail(format!("PulseAudio playback stream terminated: {err}"));
                            }
                            break;
                        }
                        Err(_) => {
                            if !monitor_cancel.load(Ordering::Acquire) {
                                warn!("PulseAudio playback stream health check timed out");
                                monitor_signal.fail("PulseAudio playback stream health check timed out".into());
                            }
                            break;
                        }
                    }
                }
                tokio::select! {
                    biased;
                    () = monitor_notify.notified() => break,
                    () = monitor_flush.notified() => continue,
                    () = tokio::time::sleep_until(next_health_check) => {}
                }
            }
        });
    }) {
        Ok(handle) => handle,
        Err(err) => {
            drop(stream);
            return Err(PlatformError::Audio(format!("failed to spawn PulseAudio playback monitor thread: {err}")));
        }
    };

    let pa_stream = PulseAudioPlaybackStream {
        cancel,
        cancel_notify,
        monitor_thread: Some(monitor_thread),
        stream: Some(stream),
        _client: client_guard,
    };

    if let Err(err) = signal.wait_for_first_callback(readiness_deadline) {
        drop(pa_stream);
        return Err(err);
    }

    Ok((
        AudioStreamFormat {
            sample_rate: OPUS_SAMPLE_RATE,
            channels: OPUS_CHANNELS,
            device_name: display_name.or(Some(sink_name)),
        },
        buffer,
        ActiveOutputStream::PulseAudio(pa_stream),
    ))
}

fn open_default_cpal_input(
    signal: Arc<CaptureSignal>,
    startup_timeout: Duration,
) -> Result<(AudioStreamFormat, ActiveInputStream), PlatformError> {
    if signal.is_cancelled() {
        return Err(PlatformError::Audio("audio input startup cancelled".into()));
    }
    let readiness_deadline = startup_readiness_deadline(startup_timeout);
    #[cfg(target_os = "linux")]
    let host = match select_linux_audio_backend()? {
        LinuxAudioBackend::DirectPulseAudio => return open_direct_pulseaudio_input(signal, startup_timeout),
        LinuxAudioBackend::Cpal(host) => host,
    };
    #[cfg(not(target_os = "linux"))]
    let host = try_default_host()?;
    let use_fixed_buffer = host_prefers_fixed_low_latency_buffer(&host);
    let candidates = collect_input_candidates(&host, readiness_deadline, &|| signal.is_cancelled())?;

    let (format, stream) = open_candidates_with_cancellation(
        "input",
        candidates,
        || signal.is_cancelled(),
        || signal.begin_activation(),
        || signal.revert_activation_to_preparing(),
        |(device, hint_name), is_cancelled| {
            let id_str = device.id().ok().map(|id| id.to_string());
            let name = device_name(device);
            if is_monitor_source(id_str.as_deref(), name.as_deref())
                || is_monitor_source(id_str.as_deref(), hint_name.as_deref())
            {
                return Err(CandidateOpenError::Fatal(PlatformError::AudioUnavailable(
                    "default audio input device is an output monitor source; refusing to capture desktop playback"
                        .into(),
                )));
            }
            if is_cancelled() {
                return Err(CandidateOpenError::Fatal(PlatformError::Audio("audio input startup cancelled".into())));
            }
            let supported = device
                .default_input_config()
                .map_err(|err| CandidateOpenError::TryNext(map_cpal_startup_error("input", "query config for", err)))?;
            let sample_format = supported.sample_format();
            let low_latency_config =
                select_low_latency_stream_config(&supported, LOW_LATENCY_BUFFER_DURATION, use_fixed_buffer);
            validate_sample_rate(low_latency_config.sample_rate, "capture")
                .and_then(|()| validate_channels(low_latency_config.channels, "capture"))
                .map_err(CandidateOpenError::TryNext)?;
            if is_cancelled() {
                return Err(CandidateOpenError::Fatal(PlatformError::Audio("audio input startup cancelled".into())));
            }
            let stream = match build_cpal_input_for_format(
                device,
                sample_format,
                low_latency_config,
                &signal,
                Some(startup_timeout),
            ) {
                Ok(stream) => stream,
                Err(first_err) if matches!(low_latency_config.buffer_size, BufferSize::Fixed(_)) => {
                    if is_cancelled() {
                        return Err(CandidateOpenError::Fatal(PlatformError::Audio(
                            "audio input startup cancelled".into(),
                        )));
                    }
                    let fallback_config: StreamConfig = supported.into();
                    build_cpal_input_for_format(device, sample_format, fallback_config, &signal, Some(startup_timeout))
                        .map_err(|_| CandidateOpenError::TryNext(first_err))?
                }
                Err(err) => return Err(CandidateOpenError::TryNext(err)),
            };
            Ok((
                AudioStreamFormat {
                    sample_rate: low_latency_config.sample_rate,
                    channels: low_latency_config.channels,
                    device_name: hint_name.clone().or(name),
                },
                stream,
            ))
        },
        |stream| {
            stream.play().map_err(|err| map_cpal_startup_error("input", "start", err))?;
            signal.wait_for_first_callback(readiness_deadline)
        },
    )?;
    Ok((format, ActiveInputStream::Cpal(stream)))
}

fn build_cpal_output_stream<T>(
    device: &cpal::Device,
    stream_config: StreamConfig,
    buffer: AudioPlaybackBuffer,
    signal: Arc<PlaybackSignal>,
    timeout: Option<Duration>,
) -> Result<cpal::Stream, cpal::Error>
where
    T: SizedSample + FromSample<f32>,
{
    let err_signal = Arc::clone(&signal);
    let err_fn = move |err: cpal::Error| {
        if err_signal.is_cancelled() || !err_signal.running.load(Ordering::Acquire) {
            return;
        }
        if is_transient_output_stream_error(err.kind()) {
            debug!("Transient audio output stream event ({:?}): {err}", err.kind());
            return;
        }
        warn!("Terminal audio output stream error ({:?}): {err}", err.kind());
        err_signal.fail(err.to_string());
    };
    device.build_output_stream(
        stream_config,
        move |data: &mut [T], _| {
            if !signal.running.load(Ordering::Acquire) || signal.is_cancelled() {
                data.fill(T::from_sample(0.0));
                return;
            }
            signal.mark_callback_seen();
            buffer.drain_into_output(data);
        },
        err_fn,
        timeout,
    )
}

fn build_cpal_output_for_format(
    device: &cpal::Device,
    sample_format: SampleFormat,
    stream_config: StreamConfig,
    buffer: &AudioPlaybackBuffer,
    signal: &Arc<PlaybackSignal>,
    timeout: Option<Duration>,
) -> Result<cpal::Stream, PlatformError> {
    let res = match sample_format {
        SampleFormat::I8 => {
            build_cpal_output_stream::<i8>(device, stream_config, buffer.clone(), Arc::clone(signal), timeout)
        }
        SampleFormat::I16 => {
            build_cpal_output_stream::<i16>(device, stream_config, buffer.clone(), Arc::clone(signal), timeout)
        }
        SampleFormat::I24 => {
            build_cpal_output_stream::<I24>(device, stream_config, buffer.clone(), Arc::clone(signal), timeout)
        }
        SampleFormat::I32 => {
            build_cpal_output_stream::<i32>(device, stream_config, buffer.clone(), Arc::clone(signal), timeout)
        }
        SampleFormat::I64 => {
            build_cpal_output_stream::<i64>(device, stream_config, buffer.clone(), Arc::clone(signal), timeout)
        }
        SampleFormat::U8 => {
            build_cpal_output_stream::<u8>(device, stream_config, buffer.clone(), Arc::clone(signal), timeout)
        }
        SampleFormat::U16 => {
            build_cpal_output_stream::<u16>(device, stream_config, buffer.clone(), Arc::clone(signal), timeout)
        }
        SampleFormat::U24 => {
            build_cpal_output_stream::<U24>(device, stream_config, buffer.clone(), Arc::clone(signal), timeout)
        }
        SampleFormat::U32 => {
            build_cpal_output_stream::<u32>(device, stream_config, buffer.clone(), Arc::clone(signal), timeout)
        }
        SampleFormat::U64 => {
            build_cpal_output_stream::<u64>(device, stream_config, buffer.clone(), Arc::clone(signal), timeout)
        }
        SampleFormat::F32 => {
            build_cpal_output_stream::<f32>(device, stream_config, buffer.clone(), Arc::clone(signal), timeout)
        }
        SampleFormat::F64 => {
            build_cpal_output_stream::<f64>(device, stream_config, buffer.clone(), Arc::clone(signal), timeout)
        }
        other => {
            return Err(PlatformError::Audio(format!("unsupported audio output sample format: {other:?}")));
        }
    };
    res.map_err(|err| map_cpal_startup_error("output", "build", err))
}

fn open_default_cpal_output(
    max_buffer_duration: Duration,
    signal: Arc<PlaybackSignal>,
    startup_timeout: Duration,
) -> Result<(AudioStreamFormat, AudioPlaybackBuffer, ActiveOutputStream), PlatformError> {
    if signal.is_cancelled() {
        return Err(PlatformError::Audio("audio output startup cancelled".into()));
    }
    let readiness_deadline = startup_readiness_deadline(startup_timeout);
    #[cfg(target_os = "linux")]
    let host = match select_linux_audio_backend()? {
        LinuxAudioBackend::DirectPulseAudio => {
            return open_direct_pulseaudio_output(max_buffer_duration, signal, startup_timeout);
        }
        LinuxAudioBackend::Cpal(host) => host,
    };
    #[cfg(not(target_os = "linux"))]
    let host = try_default_host()?;
    let use_fixed_buffer = host_prefers_fixed_low_latency_buffer(&host);
    let candidates = collect_output_candidates(&host, readiness_deadline, &|| signal.is_cancelled())?;

    let ((format, buffer), stream) = open_candidates_with_cancellation(
        "output",
        candidates,
        || signal.is_cancelled(),
        || signal.begin_activation(),
        || signal.revert_activation_to_preparing(),
        |device, is_cancelled| {
            let name = device_name(device);
            let supported = device.default_output_config().map_err(|err| {
                CandidateOpenError::TryNext(map_cpal_startup_error("output", "query config for", err))
            })?;
            let sample_format = supported.sample_format();
            let low_latency_config =
                select_low_latency_stream_config(&supported, LOW_LATENCY_BUFFER_DURATION, use_fixed_buffer);
            let buffer = AudioPlaybackBuffer::new_with_clear_epoch(
                low_latency_config.sample_rate,
                low_latency_config.channels,
                max_buffer_duration,
                signal.external_clear_epoch(),
            )
            .map_err(CandidateOpenError::TryNext)?;
            if is_cancelled() {
                return Err(CandidateOpenError::Fatal(PlatformError::Audio("audio output startup cancelled".into())));
            }
            let stream = match build_cpal_output_for_format(
                device,
                sample_format,
                low_latency_config,
                &buffer,
                &signal,
                Some(startup_timeout),
            ) {
                Ok(stream) => stream,
                Err(first_err) if matches!(low_latency_config.buffer_size, BufferSize::Fixed(_)) => {
                    if is_cancelled() {
                        return Err(CandidateOpenError::Fatal(PlatformError::Audio(
                            "audio output startup cancelled".into(),
                        )));
                    }
                    let fallback_config: StreamConfig = supported.into();
                    build_cpal_output_for_format(
                        device,
                        sample_format,
                        fallback_config,
                        &buffer,
                        &signal,
                        Some(startup_timeout),
                    )
                    .map_err(|_| CandidateOpenError::TryNext(first_err))?
                }
                Err(err) => return Err(CandidateOpenError::TryNext(err)),
            };
            Ok((
                (
                    AudioStreamFormat {
                        sample_rate: low_latency_config.sample_rate,
                        channels: low_latency_config.channels,
                        device_name: name,
                    },
                    buffer,
                ),
                stream,
            ))
        },
        |stream| {
            stream.play().map_err(|err| map_cpal_startup_error("output", "start", err))?;
            signal.wait_for_first_callback(readiness_deadline)
        },
    )?;
    Ok((format, buffer, ActiveOutputStream::Cpal(stream)))
}

#[cfg(test)]
mod tests {
    use std::f32::consts::TAU;
    use std::sync::Barrier;
    use std::sync::atomic::AtomicUsize;

    use super::*;

    fn stereo_sine_frames(sample_rate: u32, freq_hz: f32, num_frames: usize) -> Vec<f32> {
        let mut out = Vec::with_capacity(num_frames * 2);
        for i in 0..num_frames {
            let t = i as f32 / sample_rate as f32;
            let sample = 0.5 * (TAU * freq_hz * t).sin();
            out.push(sample);
            out.push(sample);
        }
        out
    }

    fn rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum_sq: f32 = samples.iter().map(|s| s * s).sum();
        (sum_sq / samples.len() as f32).sqrt()
    }

    fn estimate_frequency_from_zero_crossings(interleaved_stereo: &[f32], sample_rate: u32) -> f32 {
        let left: Vec<f32> = interleaved_stereo.as_chunks::<2>().0.iter().map(|f| f[0]).collect();
        let crossings = left.windows(2).filter(|w| w[0] <= 0.0 && w[1] > 0.0).count();
        crossings as f32 * sample_rate as f32 / left.len() as f32
    }

    fn wait_until(timeout: Duration, mut cond: impl FnMut() -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if cond() {
                return true;
            }
            thread::sleep(Duration::from_millis(5));
        }
        cond()
    }

    #[test]
    fn opus_roundtrips_48khz_stereo_20ms_frames() {
        let mut encoder = OpusAudioEncoder::new().unwrap();
        let mut decoder = OpusAudioDecoder::new().unwrap();

        let input = stereo_sine_frames(OPUS_SAMPLE_RATE, 440.0, OPUS_FRAME_SAMPLES_PER_CHANNEL * 8);
        let mut decoded_all = Vec::new();
        for chunk in input.as_chunks::<OPUS_FRAME_INTERLEAVED_SAMPLES>().0 {
            let encoded = encoder.encode_frame(chunk).unwrap();
            assert!(!encoded.opus.is_empty());
            assert_eq!(encoded.duration, OPUS_FRAME_DURATION);
            let decoded = decoder.decode_packet(&encoded.opus).unwrap();
            assert_eq!(decoded.len(), OPUS_FRAME_INTERLEAVED_SAMPLES);
            decoded_all.extend_from_slice(&decoded);
        }

        // Skip the initial Opus encoder lookahead frame before measuring decoded energy and pitch.
        let steady = &decoded_all[OPUS_FRAME_INTERLEAVED_SAMPLES * 2..];
        assert!(rms(steady) > 0.2, "decoded RMS too low: {}", rms(steady));
        let est_freq = estimate_frequency_from_zero_crossings(steady, OPUS_SAMPLE_RATE);
        assert!((est_freq - 440.0).abs() < 25.0, "expected ~440 Hz tone, estimated {est_freq} Hz");
    }

    #[test]
    fn opus_decoder_rejects_empty_oversized_and_corrupt_packets_and_clears_output() {
        let mut decoder = OpusAudioDecoder::new().unwrap();
        assert!(decoder.decode_packet(&[]).is_err());
        let oversized = vec![0u8; OPUS_MAX_PACKET_BYTES + 1];
        assert!(decoder.decode_packet(&oversized).is_err());

        let mut out = vec![0.5f32, -0.5];
        assert!(decoder.decode_packet_into(&[], &mut out).is_err());
        assert!(out.is_empty(), "decode_packet_into must clear `out` before rejecting empty packets");

        out.extend_from_slice(&[0.25, -0.25]);
        assert!(decoder.decode_packet_into(&oversized, &mut out).is_err());
        assert!(out.is_empty(), "decode_packet_into must clear `out` before rejecting oversized packets");

        // Code-3 Opus packet with invalid frame count 0 (0x03 0x00) fails decode cleanly and clears `out`.
        out.extend_from_slice(&[0.75, -0.75]);
        assert!(decoder.decode_packet_into(&[0x03, 0x00], &mut out).is_err());
        assert!(out.is_empty(), "decode_packet_into must clear `out` when decoding fails");
    }

    #[test]
    fn capture_stream_rejects_zero_and_oversized_channel_capacity_without_panicking() {
        for bad_cap in [0usize, MAX_CAPTURE_CHANNEL_CAPACITY + 1, usize::MAX] {
            let err = AudioCaptureStream::start_with_opener(
                AudioCaptureConfig { channel_capacity: bad_cap, ..AudioCaptureConfig::default() },
                |_| -> Result<(AudioStreamFormat, ()), PlatformError> {
                    unreachable!("opener must not run for invalid channel capacity")
                },
            )
            .err()
            .expect("expected invalid channel capacity error");
            assert!(matches!(err, PlatformError::Audio(_)), "cap={bad_cap}: {err:?}");
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_builds_native_pipewire_and_alsa_cpal_hosts() {
        assert!(cpal::ALL_HOSTS.contains(&cpal::HostId::PipeWire));
        assert!(cpal::ALL_HOSTS.contains(&cpal::HostId::Alsa));
    }

    #[test]
    fn monitor_sources_and_pipewire_probe_parsers_fail_closed() {
        assert!(is_monitor_source(Some("pulseaudio:alsa_output.pci-0000_00_1f.3.analog-stereo.monitor"), None));
        assert!(is_monitor_source(None, Some("Monitor of Built-in Audio Analog Stereo")));
        assert!(is_monitor_source(Some("Monitor of Built-in Audio Analog Stereo"), None));
        assert!(is_monitor_source(Some("alsa:default.monitor"), Some("Dummy")));
        assert!(!is_monitor_source(Some("pipewire:alsa_input.usb-Mic-00.mono-fallback"), Some("USB Microphone")));
        assert!(!is_monitor_source(Some("alsa:default"), Some("Default Audio Device")));

        assert!(matches!(
            validate_non_monitor_source("Monitor of Built-in Audio Analog Stereo"),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert!(matches!(
            validate_non_monitor_source("alsa_output.pci.analog-stereo.monitor"),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert!(matches!(validate_non_monitor_source("@DEFAULT_SOURCE@"), Err(PlatformError::AudioUnavailable(_))));
        assert_eq!(
            validate_non_monitor_source("alsa_input.usb-Mic-00.mono-fallback").unwrap(),
            "alsa_input.usb-Mic-00.mono-fallback"
        );

        assert_eq!(
            parse_pactl_info_default_source("Server Name: pulseaudio\nDefault Source: alsa_input.mic\n", true),
            BridgeProbeOutcome::Unavailable
        );
        assert_eq!(
            parse_pactl_info_default_source(
                "Server Name: PulseAudio (on PipeWire 1.2.0)\nDefault Source: alsa_input.mic\n",
                true
            ),
            BridgeProbeOutcome::Source("alsa_input.mic".into())
        );
        assert_eq!(parse_pactl_info_default_source("Server Name: pulseaudio\n", false), BridgeProbeOutcome::NoDefault);

        #[cfg(target_os = "linux")]
        {
            let pw_mic = "Found \"default\" metadata 42\n\
                update: id:0 key:'default.audio.sink' value:'{\"name\":\"alsa_output.sink\"}' type:'Spa:String:JSON'\n\
                update: id:0 key:'default.audio.source' value:'{\"name\":\"alsa_input.usb-Mic\"}' type:'Spa:String:JSON'\n";
            assert_eq!(
                parse_pw_metadata_default_source(pw_mic),
                BridgeProbeOutcome::Source("alsa_input.usb-Mic".into())
            );
            assert_eq!(
                parse_pw_metadata_default_source("Found \"default\" metadata 42\n"),
                BridgeProbeOutcome::NoDefault
            );
            let pw_cleared = "update: id:0 key:'default.audio.source' value:'{\"name\":\"alsa_input.usb-Mic\"}' type:'Spa:String:JSON'\n\
                update: id:0 key:'default.audio.source' value:'null' type:''\n";
            assert_eq!(parse_pw_metadata_default_source(pw_cleared), BridgeProbeOutcome::NoDefault);
        }
    }

    #[test]
    fn pipewire_selection_pins_dedicated_sources_and_excludes_sinks_monitors_and_dummy_outputs() {
        let nodes = vec![
            PipeWireNodeMeta {
                id: "pipewire:input_default".into(),
                node_name: "input_default".into(),
                display_name: Some("default_input".into()),
                direction: DeviceDirection::Input,
            },
            PipeWireNodeMeta {
                id: "pipewire:custom_virtual_sink".into(),
                node_name: "custom_virtual_sink".into(),
                display_name: Some("Custom Virtual Sink".into()),
                direction: DeviceDirection::Duplex,
            },
            PipeWireNodeMeta {
                id: "pipewire:alsa_input.usb-Mic-00.mono-fallback".into(),
                node_name: "alsa_input.usb-Mic-00.mono-fallback".into(),
                display_name: Some("USB Microphone".into()),
                direction: DeviceDirection::Input,
            },
        ];

        // Verified default Audio/Source pins to concrete node (index 2), never synthetic input_default (index 0).
        let idx = select_pipewire_input_node_index(&nodes, |probe| match probe {
            PipeWireMetadataProbe::Source => BridgeProbeOutcome::Source("alsa_input.usb-Mic-00.mono-fallback".into()),
            _ => BridgeProbeOutcome::Unavailable,
        })
        .unwrap();
        assert_eq!(idx, 2);

        // Even a custom-named non-default Audio/Sink (exposed by CPAL as Duplex with STREAM_CAPTURE_SINK)
        // configured as default.audio.source MUST be rejected.
        let duplex_sink_err = select_pipewire_input_node_index(&nodes, |probe| match probe {
            PipeWireMetadataProbe::Source => BridgeProbeOutcome::Source("custom_virtual_sink".into()),
            _ => BridgeProbeOutcome::Unavailable,
        })
        .unwrap_err();
        assert!(matches!(duplex_sink_err, PlatformError::AudioUnavailable(_)), "{duplex_sink_err:?}");

        // Monitor source configured as default is rejected with AudioUnavailable.
        let monitor_err = select_pipewire_input_node_index(&nodes, |probe| match probe {
            PipeWireMetadataProbe::Source => BridgeProbeOutcome::Source("alsa_output.pci.analog-stereo.monitor".into()),
            _ => BridgeProbeOutcome::Unavailable,
        })
        .unwrap_err();
        assert!(matches!(monitor_err, PlatformError::AudioUnavailable(_)), "{monitor_err:?}");

        // Playback-only PipeWire host (only synthetic defaults + Duplex sink node) fails closed.
        let playback_only = &nodes[..2];
        assert!(matches!(
            select_pipewire_input_node_index(playback_only, |_| BridgeProbeOutcome::NoDefault),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert!(matches!(
            select_pipewire_input_node_index(playback_only, |_| BridgeProbeOutcome::Unavailable),
            Err(PlatformError::AudioUnavailable(_))
        ));

        // Without metadata CLI, a single dedicated Input node is accepted, but multiple Input nodes fail closed.
        assert_eq!(select_pipewire_input_node_index(&nodes, |_| BridgeProbeOutcome::Unavailable).unwrap(), 2);
        let mut two_mics = nodes.clone();
        two_mics.push(PipeWireNodeMeta {
            id: "pipewire:alsa_input.second-mic".into(),
            node_name: "alsa_input.second-mic".into(),
            display_name: Some("Second Mic".into()),
            direction: DeviceDirection::Input,
        });
        assert!(matches!(
            select_pipewire_input_node_index(&two_mics, |_| BridgeProbeOutcome::Unavailable),
            Err(PlatformError::AudioUnavailable(_))
        ));

        // Headless PipeWire output containing only synthetic defaults, `Stream/Output/Audio`, and
        // WirePlumber's `auto_null` ("Dummy Output") MUST report AudioUnavailable.
        let headless_outputs = vec![
            PipeWireNodeMeta {
                id: "pipewire:output_default".into(),
                node_name: "output_default".into(),
                display_name: Some("default_output".into()),
                direction: DeviceDirection::Output,
            },
            PipeWireNodeMeta {
                id: "pipewire:app_stream_out".into(),
                node_name: "app_stream_out".into(),
                display_name: Some("Browser Audio".into()),
                direction: DeviceDirection::Output,
            },
            PipeWireNodeMeta {
                id: "pipewire:auto_null".into(),
                node_name: "auto_null".into(),
                display_name: Some("Dummy Output".into()),
                direction: DeviceDirection::Duplex,
            },
        ];
        assert!(matches!(
            select_pipewire_output_node_index(&headless_outputs, |_| BridgeProbeOutcome::Source("auto_null".into())),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert!(matches!(
            select_pipewire_output_node_index(&headless_outputs, |_| BridgeProbeOutcome::Unavailable),
            Err(PlatformError::AudioUnavailable(_))
        ));

        // Single eligible physical sink works even when metadata CLI is unavailable.
        let mut single_output = headless_outputs;
        single_output.push(PipeWireNodeMeta {
            id: "pipewire:alsa_output.pci.analog-stereo".into(),
            node_name: "alsa_output.pci.analog-stereo".into(),
            display_name: Some("Built-in Speakers".into()),
            direction: DeviceDirection::Duplex,
        });
        assert_eq!(select_pipewire_output_node_index(&single_output, |_| BridgeProbeOutcome::Unavailable).unwrap(), 3);

        // Multiple physical sinks (speakers + headphones): require verified default sink; fail closed
        // on unavailable or unmatched metadata so assistant audio never routes to the wrong output.
        let mut multi_outputs = single_output;
        multi_outputs.push(PipeWireNodeMeta {
            id: "pipewire:alsa_output.usb-headphones".into(),
            node_name: "alsa_output.usb-headphones".into(),
            display_name: Some("USB Headphones".into()),
            direction: DeviceDirection::Duplex,
        });
        assert_eq!(
            select_pipewire_output_node_index(&multi_outputs, |probe| match probe {
                PipeWireMetadataProbe::Sink => BridgeProbeOutcome::Source("alsa_output.usb-headphones".into()),
                _ => BridgeProbeOutcome::Unavailable,
            })
            .unwrap(),
            4
        );
        assert!(matches!(
            select_pipewire_output_node_index(&multi_outputs, |_| BridgeProbeOutcome::Unavailable),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert!(matches!(
            select_pipewire_output_node_index(&multi_outputs, |probe| match probe {
                PipeWireMetadataProbe::Sink => BridgeProbeOutcome::Source("alsa_output.unmatched".into()),
                _ => BridgeProbeOutcome::Unavailable,
            }),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert_eq!(
            parse_pactl_info_default_sink(
                "Server Name: PulseAudio (on PipeWire 1.2.0)\nDefault Sink: alsa_output.usb-headphones\n",
                true
            ),
            BridgeProbeOutcome::Source("alsa_output.usb-headphones".into())
        );
    }

    #[test]
    fn alsa_only_direct_hardware_selection_normalizes_card_and_device_without_guessing() {
        let resolver = |card: &str| match card {
            "0" | "pch" => Some(0),
            "1" | "usb" => Some(1),
            "2" | "usb2" => Some(2),
            _ => card.parse::<u32>().ok(),
        };

        // Single nonzero USB mic appearing alongside static pipewire/pulse hints AND both symbolic
        // (`CARD=USB`) and numeric (`CARD=1`) aliases collapses to ONE physical card/PCM.
        let aliased_single_usb = vec![
            AlsaDirectDeviceMeta { id: "alsa:default".into(), display_name: Some("Default Audio Device".into()) },
            AlsaDirectDeviceMeta { id: "alsa:pipewire".into(), display_name: Some("PipeWire Sound Server".into()) },
            AlsaDirectDeviceMeta { id: "alsa:sysdefault:CARD=USB".into(), display_name: Some("USB Mic".into()) },
            AlsaDirectDeviceMeta { id: "alsa:plughw:CARD=USB,DEV=0".into(), display_name: Some("USB Mic".into()) },
            AlsaDirectDeviceMeta { id: "alsa:hw:CARD=1,DEV=0".into(), display_name: Some("USB Mic".into()) },
            AlsaDirectDeviceMeta { id: "alsa:plughw:CARD=1,DEV=0".into(), display_name: Some("USB Mic".into()) },
        ];
        assert_eq!(select_direct_alsa_only_input_index_with(&aliased_single_usb, None, None, resolver), Some(3));
        assert_eq!(
            select_direct_alsa_only_input_index_with(&aliased_single_usb, None, None, |c| c.parse::<u32>().ok()),
            Some(5)
        );

        // Loopback / Dummy cards alone are rejected.
        let loopback_only = vec![
            AlsaDirectDeviceMeta {
                id: "alsa:plughw:CARD=Loopback,DEV=0".into(),
                display_name: Some("Loopback PCM".into()),
            },
            AlsaDirectDeviceMeta {
                id: "alsa:plughw:CARD=0,DEV=0".into(),
                display_name: Some("Dummy Audio Device".into()),
            },
        ];
        assert_eq!(select_direct_alsa_only_input_index_with(&loopback_only, None, None, resolver), None);

        // Multiple capture cards without ALSA_PCM_CARD/ALSA_CARD fail closed (since ALSA's
        // `defaults.pcm.card` may be overridden in `/etc/asound.conf` or `~/.asoundrc`);
        // explicit ALSA_CARD by index or symbolic name is honored.
        let dual_cards = vec![
            AlsaDirectDeviceMeta { id: "alsa:plughw:CARD=0,DEV=0".into(), display_name: Some("Built-in Mic".into()) },
            AlsaDirectDeviceMeta { id: "alsa:plughw:CARD=1,DEV=0".into(), display_name: Some("USB Mic".into()) },
        ];
        assert_eq!(select_direct_alsa_only_input_index_with(&dual_cards, None, None, resolver), None);
        assert_eq!(select_direct_alsa_only_input_index_with(&dual_cards, Some("0"), None, resolver), Some(0));
        assert_eq!(select_direct_alsa_only_input_index_with(&dual_cards, Some("1"), None, resolver), Some(1));
        assert_eq!(select_direct_alsa_only_input_index_with(&dual_cards, Some("USB"), None, resolver), Some(1));
        assert_eq!(select_direct_alsa_only_input_index_with(&dual_cards, Some("9"), None, resolver), None);

        // Multiple capture PCMs (`DEV=0` and `DEV=1`) on one card: reject when ALSA_PCM_DEVICE is
        // unset, honor ALSA_PCM_DEVICE when specified.
        let multi_pcm_card = vec![
            AlsaDirectDeviceMeta { id: "alsa:plughw:CARD=0,DEV=0".into(), display_name: Some("Mic 0".into()) },
            AlsaDirectDeviceMeta { id: "alsa:plughw:CARD=0,DEV=1".into(), display_name: Some("Mic 1".into()) },
        ];
        assert_eq!(select_direct_alsa_only_input_index_with(&multi_pcm_card, None, None, resolver), None);
        assert_eq!(select_direct_alsa_only_input_index_with(&multi_pcm_card, None, Some("0"), resolver), Some(0));
        assert_eq!(select_direct_alsa_only_input_index_with(&multi_pcm_card, None, Some("1"), resolver), Some(1));
        assert_eq!(select_direct_alsa_only_input_index_with(&multi_pcm_card, None, Some("9"), resolver), None);
        assert_eq!(select_direct_alsa_only_input_index_with(&multi_pcm_card, None, Some("abc"), resolver), None);

        // Single non-zero PCM (`DEV=1` only) on a card alongside an unresolved `sysdefault:` alias
        // remains unambiguous without ALSA_PCM_DEVICE (`sysdefault:` must not fabricate `DEV=0`).
        let single_dev1 = vec![
            AlsaDirectDeviceMeta {
                id: "alsa:sysdefault:CARD=USB".into(),
                display_name: Some("USB Mic Sysdefault Alias".into()),
            },
            AlsaDirectDeviceMeta { id: "alsa:hw:CARD=1,DEV=1".into(), display_name: Some("USB Mic Dev 1".into()) },
            AlsaDirectDeviceMeta { id: "alsa:plughw:CARD=1,DEV=1".into(), display_name: Some("USB Mic Dev 1".into()) },
        ];
        assert_eq!(select_direct_alsa_only_input_index_with(&single_dev1, None, None, resolver), Some(2));

        // Multiple non-0 cards without ALSA_CARD: refuses to guess an unrelated microphone.
        let ambiguous_non_zero = vec![
            AlsaDirectDeviceMeta { id: "alsa:plughw:CARD=1,DEV=0".into(), display_name: Some("USB Mic A".into()) },
            AlsaDirectDeviceMeta { id: "alsa:plughw:CARD=2,DEV=0".into(), display_name: Some("USB Mic B".into()) },
        ];
        assert_eq!(select_direct_alsa_only_input_index_with(&ambiguous_non_zero, None, None, resolver), None);
    }

    #[test]
    fn alsa_playback_rejects_headless_dummy_and_unverified_sound_server_sinks() {
        let pulse_only = ActiveLinuxSoundServers { pipewire: false, pulseaudio: true };
        // PulseAudio headless host with `auto_null` (Dummy Output) is rejected.
        assert!(matches!(
            verify_alsa_sound_server_output_sink_with(pulse_only, |probe| match probe {
                PipeWireMetadataProbe::PulseSink => BridgeProbeOutcome::Source("auto_null".into()),
                _ => BridgeProbeOutcome::Unavailable,
            }),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert!(matches!(
            verify_alsa_sound_server_output_sink_with(pulse_only, |probe| match probe {
                PipeWireMetadataProbe::PulseSink => BridgeProbeOutcome::Source("null".into()),
                _ => BridgeProbeOutcome::Unavailable,
            }),
            Err(PlatformError::AudioUnavailable(_))
        ));
        // Missing default sink or unavailable `pactl` fails closed on PulseAudio-only hosts.
        assert!(matches!(
            verify_alsa_sound_server_output_sink_with(pulse_only, |_| BridgeProbeOutcome::NoDefault),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert!(matches!(
            verify_alsa_sound_server_output_sink_with(pulse_only, |_| BridgeProbeOutcome::Unavailable),
            Err(PlatformError::AudioUnavailable(_))
        ));
        // Real PulseAudio physical sink is accepted.
        assert_eq!(
            verify_alsa_sound_server_output_sink_with(pulse_only, |probe| match probe {
                PipeWireMetadataProbe::PulseSink => {
                    BridgeProbeOutcome::Source("alsa_output.pci-0000_00_1f.3.analog-stereo".into())
                }
                _ => BridgeProbeOutcome::Unavailable,
            })
            .unwrap(),
            pulse_only
        );
        // Plain PulseAudio `pactl info` (non-PipeWire) parses default sink when require_pipewire_server=false.
        assert_eq!(
            parse_pactl_info_default_sink("Server Name: pulseaudio\nDefault Sink: auto_null\n", false),
            BridgeProbeOutcome::Source("auto_null".into())
        );

        // PipeWire + PulseAudio: if PipeWire is verified via `pw-metadata` and PulseAudio reports
        // `auto_null`, fail closed; if `pactl` is simply absent, allow PipeWire bridge only.
        let both = ActiveLinuxSoundServers { pipewire: true, pulseaudio: true };
        assert!(matches!(
            verify_alsa_sound_server_output_sink_with(both, |probe| match probe {
                PipeWireMetadataProbe::Sink => BridgeProbeOutcome::Source("alsa_output.usb-speakers".into()),
                PipeWireMetadataProbe::PulseSink => BridgeProbeOutcome::Source("auto_null".into()),
                _ => BridgeProbeOutcome::Unavailable,
            }),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert_eq!(
            verify_alsa_sound_server_output_sink_with(both, |probe| match probe {
                PipeWireMetadataProbe::Sink => BridgeProbeOutcome::Source("alsa_output.usb-speakers".into()),
                _ => BridgeProbeOutcome::Unavailable,
            })
            .unwrap(),
            ActiveLinuxSoundServers { pipewire: true, pulseaudio: false }
        );

        // Sound-server-backed ALSA bridge output selection NEVER includes opaque `alsa:default`
        // (even if its hint description says `Pulse` or `PipeWire`); only verified explicit
        // `pipewire`/`pulse` bridge IDs qualify.
        let bridge_devices = vec![
            AlsaDirectDeviceMeta { id: "alsa:default".into(), display_name: Some("Pulse".into()) },
            AlsaDirectDeviceMeta { id: "alsa:default".into(), display_name: Some("PipeWire".into()) },
            AlsaDirectDeviceMeta { id: "alsa:pipewire".into(), display_name: Some("PipeWire Sound Server".into()) },
            AlsaDirectDeviceMeta { id: "alsa:pulse".into(), display_name: Some("PulseAudio Sound Server".into()) },
        ];
        assert_eq!(select_alsa_sound_server_bridge_output_indices(&bridge_devices, pulse_only), vec![3]);
        assert_eq!(
            select_alsa_sound_server_bridge_output_indices(
                &bridge_devices,
                ActiveLinuxSoundServers { pipewire: true, pulseaudio: false }
            ),
            vec![2]
        );
        assert_eq!(select_alsa_sound_server_bridge_output_indices(&bridge_devices, both), vec![2, 3]);

        // ALSA-only host: skips opaque `alsa:default` (even when `pcm.!default { type null }`)
        // and `alsa:null`, binding directly to the unambiguous physical hardware PCM; rejects
        // dummy/null-only and ambiguous multi-card output configurations.
        let resolver = |card: &str| match card {
            "0" | "pch" => Some(0),
            "1" | "usb" => Some(1),
            _ => card.parse::<u32>().ok(),
        };
        let dummy_only = vec![
            AlsaDirectDeviceMeta { id: "alsa:default".into(), display_name: Some("Default Audio Device".into()) },
            AlsaDirectDeviceMeta { id: "alsa:null".into(), display_name: Some("Discard all samples".into()) },
            AlsaDirectDeviceMeta { id: "alsa:plughw:CARD=Dummy,DEV=0".into(), display_name: Some("Dummy PCM".into()) },
        ];
        assert_eq!(select_direct_alsa_only_output_index_with(&dummy_only, None, None, resolver), None);

        let real_card_with_null_default = vec![
            AlsaDirectDeviceMeta { id: "alsa:default".into(), display_name: Some("Default Audio Device".into()) },
            AlsaDirectDeviceMeta { id: "alsa:null".into(), display_name: Some("Discard all samples".into()) },
            AlsaDirectDeviceMeta { id: "alsa:plughw:CARD=0,DEV=0".into(), display_name: Some("USB Speakers".into()) },
        ];
        assert_eq!(
            select_direct_alsa_only_output_index_with(&real_card_with_null_default, None, None, resolver),
            Some(2)
        );

        let multi_output_cards = vec![
            AlsaDirectDeviceMeta { id: "alsa:default".into(), display_name: Some("Default Audio Device".into()) },
            AlsaDirectDeviceMeta { id: "alsa:plughw:CARD=0,DEV=0".into(), display_name: Some("Speakers".into()) },
            AlsaDirectDeviceMeta { id: "alsa:plughw:CARD=1,DEV=0".into(), display_name: Some("Headphones".into()) },
        ];
        assert_eq!(select_direct_alsa_only_output_index_with(&multi_output_cards, None, None, resolver), None);
        assert_eq!(
            select_direct_alsa_only_output_index_with(&multi_output_cards, Some("USB"), None, resolver),
            Some(2)
        );

        // Native PulseAudio host source/sink validation: accepts real microphones/sinks, rejects
        // sink monitors, symbolic defaults, and headless `auto_null` / `Dummy Output` sinks.
        assert_eq!(
            validate_pulseaudio_input_source(
                "alsa_input.pci-0000_00_1f.3.analog-stereo",
                Some("Built-in Audio Analog Stereo")
            )
            .unwrap(),
            "alsa_input.pci-0000_00_1f.3.analog-stereo"
        );
        assert!(matches!(
            validate_pulseaudio_input_source(
                "alsa_output.pci-0000_00_1f.3.analog-stereo.monitor",
                Some("Monitor of Built-in Audio Analog Stereo")
            ),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert!(matches!(
            validate_pulseaudio_input_source("custom_source", Some("Monitor of Speakers")),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert!(matches!(
            validate_pulseaudio_input_source("auto_null.monitor", Some("Monitor of Dummy Output")),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert!(matches!(
            validate_pulseaudio_input_source("@DEFAULT_SOURCE@", None),
            Err(PlatformError::AudioUnavailable(_))
        ));

        assert_eq!(
            validate_pulseaudio_output_sink(
                "alsa_output.pci-0000_00_1f.3.analog-stereo",
                Some("Built-in Audio Analog Stereo")
            )
            .unwrap(),
            "alsa_output.pci-0000_00_1f.3.analog-stereo"
        );
        assert!(matches!(
            validate_pulseaudio_output_sink("auto_null", Some("Dummy Output")),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert!(matches!(
            validate_pulseaudio_output_sink("custom_sink", Some("Dummy Output")),
            Err(PlatformError::AudioUnavailable(_))
        ));
        assert!(matches!(
            validate_pulseaudio_output_sink("@DEFAULT_SINK@", None),
            Err(PlatformError::AudioUnavailable(_))
        ));

        // Direct PulseAudio f32le stereo chunk decoder handles split unaligned byte chunks cleanly.
        let mut leftover = Vec::new();
        let mut raw = Vec::new();
        for s in [0.25f32, -0.5, 0.75, -0.25] {
            raw.extend_from_slice(&s.to_le_bytes());
        }
        let part1 = decode_pulseaudio_f32le_stereo_chunk(&raw[..5], &mut leftover);
        assert!(part1.is_empty());
        assert_eq!(leftover.len(), 5);
        let part2 = decode_pulseaudio_f32le_stereo_chunk(&raw[5..11], &mut leftover);
        assert_eq!(part2, vec![0.25, -0.5]);
        assert_eq!(leftover.len(), 3);
        let part3 = decode_pulseaudio_f32le_stereo_chunk(&raw[11..], &mut leftover);
        assert_eq!(part3, vec![0.75, -0.25]);
        assert!(leftover.is_empty());

        #[cfg(target_os = "linux")]
        {
            use std::ffi::CString;

            // Direct PulseAudio capture enforces `no_move = true` and pins `source_index`.
            let params = build_pulseaudio_record_stream_params(7);
            assert_eq!(params.source_index, Some(7));
            assert!(params.flags.no_move, "PulseAudio capture must forbid server-side source moves");
            assert!(params.flags.start_corked);
            assert!(params.flags.adjust_latency);

            // `SourceInfo` protocol-level `monitor_of_sink_index` rejects monitors even when the
            // source name and description contain no `.monitor` / `Monitor of` text.
            let hidden_monitor = pulseaudio::protocol::SourceInfo {
                index: 3,
                name: CString::new("custom_audio_in").unwrap(),
                description: Some(CString::new("Custom Audio").unwrap()),
                monitor_of_sink_index: Some(0),
                ..Default::default()
            };
            assert!(matches!(
                validate_pulseaudio_source_info(&hidden_monitor),
                Err(PlatformError::AudioUnavailable(_))
            ));

            let real_mic = pulseaudio::protocol::SourceInfo {
                index: 4,
                name: CString::new("alsa_input.usb-mic").unwrap(),
                description: Some(CString::new("USB Microphone").unwrap()),
                ..Default::default()
            };
            let (name, desc) = validate_pulseaudio_source_info(&real_mic).unwrap();
            assert_eq!(name, "alsa_input.usb-mic");
            assert_eq!(desc.as_deref(), Some("USB Microphone"));
        }
    }

    #[test]
    fn low_latency_stream_config_requests_bounded_20ms_buffer_within_device_range() {
        let supported_48k =
            SupportedStreamConfig::new(2, 48_000, SupportedBufferSize::Range { min: 64, max: 4096 }, SampleFormat::F32);
        assert_eq!(
            select_low_latency_stream_config(&supported_48k, LOW_LATENCY_BUFFER_DURATION, true).buffer_size,
            BufferSize::Fixed(960)
        );
        // CoreAudio / macOS keeps BufferSize::Default so shared device buffer settings are never mutated.
        assert_eq!(
            select_low_latency_stream_config(&supported_48k, LOW_LATENCY_BUFFER_DURATION, false).buffer_size,
            BufferSize::Default
        );

        let supported_44k =
            SupportedStreamConfig::new(2, 44_100, SupportedBufferSize::Range { min: 64, max: 512 }, SampleFormat::F32);
        assert_eq!(
            select_low_latency_stream_config(&supported_44k, LOW_LATENCY_BUFFER_DURATION, true).buffer_size,
            BufferSize::Fixed(512)
        );

        let supported_unknown = SupportedStreamConfig::new(2, 48_000, SupportedBufferSize::Unknown, SampleFormat::F32);
        assert_eq!(
            select_low_latency_stream_config(&supported_unknown, LOW_LATENCY_BUFFER_DURATION, true).buffer_size,
            BufferSize::Default
        );
    }

    #[test]
    fn capture_startup_timeout_bounds_stalled_prepare_and_joins_activating_streams() {
        struct LateStream {
            dropped: Arc<AtomicBool>,
        }
        impl Drop for LateStream {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Release);
            }
        }

        // Case 1: Backend stalls indefinitely during Preparing (e.g., WASAPI `default_format()`).
        // `start_with_opener` MUST return promptly at `startup_timeout` without blocking on the
        // stalled backend, and if the backend later unblocks it MUST never call `play()` and MUST
        // drop the unactivated stream immediately.
        let (release_tx, release_rx) = std_mpsc::sync_channel::<()>(1);
        let dropped = Arc::new(AtomicBool::new(false));
        let activated = Arc::new(AtomicBool::new(false));
        let build_calls = Arc::new(AtomicUsize::new(0));
        let dropped_flag = Arc::clone(&dropped);
        let activated_flag = Arc::clone(&activated);
        let build_calls_opener = Arc::clone(&build_calls);

        let started_at = Instant::now();
        let err = AudioCaptureStream::start_with_opener(
            AudioCaptureConfig { startup_timeout: Duration::from_millis(40), ..AudioCaptureConfig::default() },
            move |signal| {
                open_candidates_with_cancellation(
                    "input",
                    vec![0usize, 1usize],
                    || signal.is_cancelled(),
                    || signal.begin_activation(),
                    || signal.revert_activation_to_preparing(),
                    |candidate, _is_cancelled| {
                        build_calls_opener.fetch_add(1, Ordering::AcqRel);
                        if *candidate == 0 {
                            let _ = release_rx.recv();
                        }
                        Ok((
                            AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                            LateStream { dropped: Arc::clone(&dropped_flag) },
                        ))
                    },
                    |_stream| {
                        activated_flag.store(true, Ordering::Release);
                        Ok(())
                    },
                )
            },
        )
        .err()
        .expect("expected startup timeout error");
        assert!(err.to_string().contains("timed out"), "{err}");
        assert!(
            started_at.elapsed() < Duration::from_millis(500),
            "stalled Preparing backend must not block startup past startup_timeout"
        );

        // Now unblock the stalled backend; it must never activate and must drop the stream immediately.
        release_tx.send(()).unwrap();
        assert!(
            wait_until(Duration::from_secs(1), || dropped.load(Ordering::Acquire)),
            "late unactivated capture stream must be dropped immediately"
        );
        assert!(
            !activated.load(Ordering::Acquire),
            "delayed build after startup timeout must never reach stream activation (play)"
        );
        assert_eq!(build_calls.load(Ordering::Acquire), 1, "cancelled startup must not advance to fallback candidates");

        // Case 2: Non-cooperative delayed build failure after timeout must not retry subsequent candidates.
        let (release_tx2, release_rx2) = std_mpsc::sync_channel::<()>(1);
        let build_calls2 = Arc::new(AtomicUsize::new(0));
        let build_calls2_opener = Arc::clone(&build_calls2);
        let done_flag2 = Arc::new(AtomicBool::new(false));
        let done_flag2_opener = Arc::clone(&done_flag2);
        let err2 = AudioCaptureStream::start_with_opener(
            AudioCaptureConfig { startup_timeout: Duration::from_millis(40), ..AudioCaptureConfig::default() },
            move |signal| {
                let res = open_candidates_with_cancellation(
                    "input",
                    vec![0usize, 1usize],
                    || signal.is_cancelled(),
                    || signal.begin_activation(),
                    || signal.revert_activation_to_preparing(),
                    |_candidate, _is_cancelled| {
                        build_calls2_opener.fetch_add(1, Ordering::AcqRel);
                        let _ = release_rx2.recv();
                        Err::<(AudioStreamFormat, ()), _>(CandidateOpenError::TryNext(PlatformError::Audio(
                            "delayed build failure".into(),
                        )))
                    },
                    |_| Ok(()),
                );
                done_flag2_opener.store(true, Ordering::Release);
                res
            },
        )
        .err()
        .expect("expected startup timeout error");
        assert!(err2.to_string().contains("timed out"), "{err2}");
        release_tx2.send(()).unwrap();
        assert!(wait_until(Duration::from_secs(1), || done_flag2.load(Ordering::Acquire)));
        assert_eq!(
            build_calls2.load(Ordering::Acquire),
            1,
            "delayed failure after startup timeout must not retry the next candidate"
        );

        // Case 3: Non-cooperative activation (`play`) blocks past timeout without inspecting cancellation
        // (simulating ALSA/CoreAudio activation). Because `StartupPhase` is `Activating`, the caller
        // joins the worker and guarantees the active stream is dropped BEFORE returning.
        let dropped_on_play_cancel = Arc::new(AtomicBool::new(false));
        let dropped_play_flag = Arc::clone(&dropped_on_play_cancel);
        let err3 = AudioCaptureStream::start_with_opener(
            AudioCaptureConfig { startup_timeout: Duration::from_millis(30), ..AudioCaptureConfig::default() },
            move |signal| {
                open_candidates_with_cancellation(
                    "input",
                    vec![0usize],
                    || signal.is_cancelled(),
                    || signal.begin_activation(),
                    || signal.revert_activation_to_preparing(),
                    |_candidate, _is_cancelled| {
                        Ok((
                            AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                            LateStream { dropped: Arc::clone(&dropped_play_flag) },
                        ))
                    },
                    |_stream| {
                        thread::sleep(Duration::from_millis(120));
                        Ok(())
                    },
                )
            },
        )
        .err()
        .expect("expected startup timeout error");
        assert!(err3.to_string().contains("timed out"), "{err3}");
        assert!(
            dropped_on_play_cancel.load(Ordering::Acquire),
            "native stream must already be dropped before non-cooperative activation timeout returns"
        );
    }

    #[test]
    fn startup_readiness_failures_preserve_audio_unavailable_through_public_orchestration() {
        struct DropFlagStream(Arc<AtomicBool>);
        impl Drop for DropFlagStream {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        // Capture: terminal runtime device error during startup readiness wait preserves AudioUnavailable.
        let cap_fail_dropped = Arc::new(AtomicBool::new(false));
        let cap_fail_flag = Arc::clone(&cap_fail_dropped);
        let cap_timeout = Duration::from_millis(200);
        let cap_fail_err = AudioCaptureStream::start_with_opener(
            AudioCaptureConfig { startup_timeout: cap_timeout, ..AudioCaptureConfig::default() },
            move |signal| {
                let deadline = startup_readiness_deadline(cap_timeout);
                open_candidates_with_cancellation(
                    "input",
                    vec![0usize],
                    || signal.is_cancelled(),
                    || signal.begin_activation(),
                    || signal.revert_activation_to_preparing(),
                    |_, _| {
                        Ok((
                            AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                            DropFlagStream(Arc::clone(&cap_fail_flag)),
                        ))
                    },
                    |_| {
                        let sig = Arc::clone(&signal);
                        thread::spawn(move || {
                            thread::sleep(Duration::from_millis(10));
                            sig.fail("device unplugged".into());
                        });
                        signal.wait_for_first_callback(deadline)
                    },
                )
            },
        )
        .err()
        .expect("expected AudioUnavailable on startup device failure");
        assert!(matches!(cap_fail_err, PlatformError::AudioUnavailable(_)), "{cap_fail_err:?}");
        assert!(cap_fail_dropped.load(Ordering::Acquire));

        // Capture: terminal device failure firing IMMEDIATELY AFTER readiness (before ready_tx.send)
        // must still publish AudioUnavailable rather than Disconnected -> generic Audio.
        let cap_post_ready_dropped = Arc::new(AtomicBool::new(false));
        let cap_post_ready_flag = Arc::clone(&cap_post_ready_dropped);
        let cap_post_ready_err = AudioCaptureStream::start_with_opener(AudioCaptureConfig::default(), move |signal| {
            signal.fail("post-readiness capture disconnect".into());
            Ok((
                AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                DropFlagStream(Arc::clone(&cap_post_ready_flag)),
            ))
        })
        .err()
        .expect("expected AudioUnavailable on post-readiness capture failure");
        assert!(matches!(cap_post_ready_err, PlatformError::AudioUnavailable(_)), "{cap_post_ready_err:?}");
        assert!(cap_post_ready_err.to_string().contains("post-readiness capture disconnect"), "{cap_post_ready_err}");
        assert!(cap_post_ready_dropped.load(Ordering::Acquire));

        // Capture: terminal device failure firing DURING encoder construction (after opener and
        // first is_stopped() check, right before final readiness handoff) must still publish
        // AudioUnavailable rather than returning an already-failed stream.
        let cap_handoff_dropped = Arc::new(AtomicBool::new(false));
        let cap_handoff_flag = Arc::clone(&cap_handoff_dropped);
        let cap_handoff_err = AudioCaptureStream::start_with_opener_and_pipeline(
            AudioCaptureConfig::default(),
            move |_signal| {
                Ok((
                    AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                    DropFlagStream(Arc::clone(&cap_handoff_flag)),
                ))
            },
            |fmt, signal| {
                let pipeline = AudioCapturePipeline::new(fmt.sample_rate, fmt.channels)?;
                signal.fail("disconnect during capture handoff".into());
                Ok(pipeline)
            },
        )
        .err()
        .expect("expected AudioUnavailable on capture final-handoff failure");
        assert!(matches!(cap_handoff_err, PlatformError::AudioUnavailable(_)), "{cap_handoff_err:?}");
        assert!(cap_handoff_err.to_string().contains("disconnect during capture handoff"), "{cap_handoff_err}");
        assert!(cap_handoff_dropped.load(Ordering::Acquire));

        // Capture: silent/unlinked stream (zero callbacks) preserves AudioUnavailable without racing recv_timeout.
        let cap_silent_dropped = Arc::new(AtomicBool::new(false));
        let cap_silent_flag = Arc::clone(&cap_silent_dropped);
        let cap_silent_err = AudioCaptureStream::start_with_opener(
            AudioCaptureConfig { startup_timeout: Duration::from_millis(800), ..AudioCaptureConfig::default() },
            move |signal| {
                let deadline = startup_readiness_deadline(Duration::from_millis(800));
                open_candidates_with_cancellation(
                    "input",
                    vec![0usize],
                    || signal.is_cancelled(),
                    || signal.begin_activation(),
                    || signal.revert_activation_to_preparing(),
                    |_, _| {
                        Ok((
                            AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                            DropFlagStream(Arc::clone(&cap_silent_flag)),
                        ))
                    },
                    |_| signal.wait_for_first_callback(deadline),
                )
            },
        )
        .err()
        .expect("expected AudioUnavailable on silent capture stream");
        assert!(matches!(cap_silent_err, PlatformError::AudioUnavailable(_)), "{cap_silent_err:?}");
        assert!(cap_silent_dropped.load(Ordering::Acquire));

        // Playback: terminal error during startup, post-readiness error, and silent stream all preserve AudioUnavailable.
        let play_fail_dropped = Arc::new(AtomicBool::new(false));
        let play_fail_flag = Arc::clone(&play_fail_dropped);
        let play_fail_err = AudioPlaybackSink::start_with_opener(
            AudioPlaybackConfig { startup_timeout: Duration::from_millis(200), ..AudioPlaybackConfig::default() },
            move |max_dur, signal| {
                let deadline = startup_readiness_deadline(Duration::from_millis(200));
                let ((fmt, buf), stream) = open_candidates_with_cancellation(
                    "output",
                    vec![0usize],
                    || signal.is_cancelled(),
                    || signal.begin_activation(),
                    || signal.revert_activation_to_preparing(),
                    |_, _| {
                        let buf = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, max_dur)
                            .map_err(CandidateOpenError::TryNext)?;
                        Ok((
                            (AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None }, buf),
                            DropFlagStream(Arc::clone(&play_fail_flag)),
                        ))
                    },
                    |_| {
                        let sig = Arc::clone(&signal);
                        thread::spawn(move || {
                            thread::sleep(Duration::from_millis(10));
                            sig.fail("output disconnected".into());
                        });
                        signal.wait_for_first_callback(deadline)
                    },
                )?;
                Ok((fmt, buf, stream))
            },
        )
        .err()
        .expect("expected AudioUnavailable on playback startup failure");
        assert!(matches!(play_fail_err, PlatformError::AudioUnavailable(_)), "{play_fail_err:?}");
        assert!(play_fail_dropped.load(Ordering::Acquire));

        let play_post_ready_dropped = Arc::new(AtomicBool::new(false));
        let play_post_ready_flag = Arc::clone(&play_post_ready_dropped);
        let play_post_ready_err =
            AudioPlaybackSink::start_with_opener(AudioPlaybackConfig::default(), move |max_dur, signal| {
                let buf = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, max_dur)?;
                signal.fail("post-readiness playback disconnect".into());
                Ok((
                    AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                    buf,
                    DropFlagStream(Arc::clone(&play_post_ready_flag)),
                ))
            })
            .err()
            .expect("expected AudioUnavailable on post-readiness playback failure");
        assert!(matches!(play_post_ready_err, PlatformError::AudioUnavailable(_)), "{play_post_ready_err:?}");
        assert!(
            play_post_ready_err.to_string().contains("post-readiness playback disconnect"),
            "{play_post_ready_err}"
        );
        assert!(play_post_ready_dropped.load(Ordering::Acquire));

        // Playback: terminal device failure firing right before final readiness publication must
        // publish AudioUnavailable rather than returning an already-failed sink.
        let play_handoff_dropped = Arc::new(AtomicBool::new(false));
        let play_handoff_flag = Arc::clone(&play_handoff_dropped);
        let play_handoff_err = AudioPlaybackSink::start_with_opener_and_before_publish(
            AudioPlaybackConfig::default(),
            move |max_dur, _signal| {
                let buf = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, max_dur)?;
                Ok((
                    AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                    buf,
                    DropFlagStream(Arc::clone(&play_handoff_flag)),
                ))
            },
            |signal| {
                signal.fail("disconnect during playback handoff".into());
            },
        )
        .err()
        .expect("expected AudioUnavailable on playback final-handoff failure");
        assert!(matches!(play_handoff_err, PlatformError::AudioUnavailable(_)), "{play_handoff_err:?}");
        assert!(play_handoff_err.to_string().contains("disconnect during playback handoff"), "{play_handoff_err}");
        assert!(play_handoff_dropped.load(Ordering::Acquire));

        // Direct concurrency test: `fail()` records `last_error` and transitions to stopped under
        // the SAME mutex as `publish_ready()`, so it is impossible to observe `Ok` alongside a
        // pre-publication recorded failure.
        for _ in 0..32 {
            let sig = Arc::new(CaptureSignal::new());
            let sig_bg = Arc::clone(&sig);
            let barrier = Arc::new(Barrier::new(2));
            let barrier_bg = Arc::clone(&barrier);
            let (tx, rx) = std_mpsc::sync_channel(1);
            let fail_thread = thread::spawn(move || {
                barrier_bg.wait();
                sig_bg.fail("concurrent capture error".into());
            });
            barrier.wait();
            let published = sig.publish_ready(
                &tx,
                AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
            );
            fail_thread.join().unwrap();
            match rx.recv().unwrap() {
                Ok(_) => assert!(published, "publish_ready returned false despite sending Ok"),
                Err(PlatformError::AudioUnavailable(msg)) => {
                    assert!(!published);
                    assert!(msg.contains("concurrent capture error"), "{msg}");
                }
                Err(other) => panic!("unexpected error variant: {other:?}"),
            }

            let psig = Arc::new(PlaybackSignal::new());
            let psig_bg = Arc::clone(&psig);
            let pbarrier = Arc::new(Barrier::new(2));
            let pbarrier_bg = Arc::clone(&pbarrier);
            let (ptx, prx) = std_mpsc::sync_channel(1);
            let buf = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, Duration::from_secs(1)).unwrap();
            let pfail_thread = thread::spawn(move || {
                pbarrier_bg.wait();
                psig_bg.fail("concurrent playback error".into());
            });
            pbarrier.wait();
            let ppublished = psig.publish_ready(
                &ptx,
                AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                buf,
            );
            pfail_thread.join().unwrap();
            match prx.recv().unwrap() {
                Ok(_) => assert!(ppublished, "publish_ready returned false despite sending Ok"),
                Err(PlatformError::AudioUnavailable(msg)) => {
                    assert!(!ppublished);
                    assert!(msg.contains("concurrent playback error"), "{msg}");
                }
                Err(other) => panic!("unexpected error variant: {other:?}"),
            }
        }

        let play_silent_dropped = Arc::new(AtomicBool::new(false));
        let play_silent_flag = Arc::clone(&play_silent_dropped);
        let play_silent_err = AudioPlaybackSink::start_with_opener(
            AudioPlaybackConfig { startup_timeout: Duration::from_millis(800), ..AudioPlaybackConfig::default() },
            move |max_dur, signal| {
                let deadline = startup_readiness_deadline(Duration::from_millis(800));
                let ((fmt, buf), stream) = open_candidates_with_cancellation(
                    "output",
                    vec![0usize],
                    || signal.is_cancelled(),
                    || signal.begin_activation(),
                    || signal.revert_activation_to_preparing(),
                    |_, _| {
                        let buf = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, max_dur)
                            .map_err(CandidateOpenError::TryNext)?;
                        Ok((
                            (AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None }, buf),
                            DropFlagStream(Arc::clone(&play_silent_flag)),
                        ))
                    },
                    |_| signal.wait_for_first_callback(deadline),
                )?;
                Ok((fmt, buf, stream))
            },
        )
        .err()
        .expect("expected AudioUnavailable on silent playback stream");
        assert!(matches!(play_silent_err, PlatformError::AudioUnavailable(_)), "{play_silent_err:?}");
        assert!(play_silent_dropped.load(Ordering::Acquire));
    }

    #[test]
    fn stream_readiness_wait_rejects_silent_or_failed_streams_and_accepts_live_callbacks() {
        // Silent unconnected stream times out with AudioUnavailable.
        let silent_in = CaptureSignal::new();
        let err_in = silent_in.wait_for_first_callback(Instant::now() + Duration::from_millis(25)).unwrap_err();
        assert!(matches!(err_in, PlatformError::AudioUnavailable(_)), "{err_in:?}");

        let silent_out = PlaybackSignal::new();
        let err_out = silent_out.wait_for_first_callback(Instant::now() + Duration::from_millis(25)).unwrap_err();
        assert!(matches!(err_out, PlatformError::AudioUnavailable(_)), "{err_out:?}");

        // Terminal error during startup wakes immediately with AudioUnavailable.
        let failing_in = Arc::new(CaptureSignal::new());
        let failing_in_bg = Arc::clone(&failing_in);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            failing_in_bg.fail("device removed".into());
        });
        let fail_err = failing_in.wait_for_first_callback(Instant::now() + Duration::from_secs(1)).unwrap_err();
        assert!(matches!(fail_err, PlatformError::AudioUnavailable(_)), "{fail_err:?}");
        assert!(fail_err.to_string().contains("device removed"), "{fail_err}");

        // First audio callback unblocks readiness promptly for both capture and playback.
        let live_in = Arc::new(CaptureSignal::new());
        let live_in_bg = Arc::clone(&live_in);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            live_in_bg.mark_callback_seen();
        });
        live_in.wait_for_first_callback(Instant::now() + Duration::from_secs(1)).unwrap();

        let live_out = Arc::new(PlaybackSignal::new());
        let live_out_bg = Arc::clone(&live_out);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(10));
            live_out_bg.mark_callback_seen();
        });
        live_out.wait_for_first_callback(Instant::now() + Duration::from_secs(1)).unwrap();
    }

    #[test]
    fn capture_pipeline_resamples_mono_44100_and_16000_i16_into_20ms_opus_frames() {
        for (rate, channels) in [(44_100u32, 1u16), (16_000u32, 1u16), (96_000u32, 4u16)] {
            let mut pipeline = AudioCapturePipeline::new(rate, channels).unwrap();
            let mut decoder = OpusAudioDecoder::new().unwrap();
            let total_frames = (rate as usize) / 5; // 200 ms -> ~10 frames of 20 ms
            let mut raw = Vec::with_capacity(total_frames * usize::from(channels));
            for i in 0..total_frames {
                let t = i as f32 / rate as f32;
                let s = (0.5 * (TAU * 500.0 * t).sin() * i16::MAX as f32) as i16;
                raw.push(s);
                for extra in 1..channels {
                    raw.push(if extra == 1 { s } else { 0 });
                }
            }

            let mut packets = Vec::new();
            // Feed in irregular callback-sized chunks to test cross-chunk resampler continuity.
            for chunk in raw.chunks(137 * usize::from(channels)) {
                packets.extend(pipeline.push_interleaved_samples(chunk).unwrap());
            }
            assert!(
                (9..=10).contains(&packets.len()),
                "rate={rate} ch={channels}: expected 9..=10 20ms frames from 200ms audio, got {}",
                packets.len()
            );

            let mut decoded = Vec::new();
            for pkt in &packets {
                assert_eq!(pkt.duration, OPUS_FRAME_DURATION);
                decoded.extend_from_slice(&decoder.decode_packet(&pkt.opus).unwrap());
            }
            let steady = &decoded[OPUS_FRAME_INTERLEAVED_SAMPLES * 2..];
            assert!(rms(steady) > 0.15, "rate={rate} ch={channels}: decoded RMS too low ({})", rms(steady));
            let est_freq = estimate_frequency_from_zero_crossings(steady, OPUS_SAMPLE_RATE);
            assert!(
                (est_freq - 500.0).abs() < 35.0,
                "rate={rate} ch={channels}: expected ~500 Hz tone, estimated {est_freq} Hz"
            );
        }
    }

    #[test]
    fn resampler_is_chunk_size_independent_across_non_integer_ratio_and_295_frames() {
        for (in_rate, out_rate, frames, chunk_frames) in [
            (44_100u32, OPUS_SAMPLE_RATE, 295usize, 7usize),
            (44_100u32, OPUS_SAMPLE_RATE, 295usize, 1usize),
            (44_100u32, OPUS_SAMPLE_RATE, 2000usize, 7usize),
            (OPUS_SAMPLE_RATE, 16_000u32, 295usize, 7usize),
        ] {
            let input = stereo_sine_frames(in_rate, 600.0, frames);
            let mut whole_resampler = StereoResampler::new(in_rate, out_rate).unwrap();
            let mut whole_out = Vec::new();
            whole_resampler.process_interleaved(&input, &mut whole_out);

            let mut chunked_resampler = StereoResampler::new(in_rate, out_rate).unwrap();
            let mut chunked_out = Vec::new();
            for chunk in input.chunks(chunk_frames * 2) {
                chunked_resampler.process_interleaved(chunk, &mut chunked_out);
            }

            assert_eq!(
                whole_out.len(),
                chunked_out.len(),
                "rate {in_rate}->{out_rate} frames={frames} chunk={chunk_frames} length mismatch"
            );
            for (a, b) in whole_out.iter().zip(chunked_out.iter()) {
                assert!((a - b).abs() < 1e-6, "chunked resampling diverged: {a} vs {b}");
            }
        }
    }

    #[test]
    fn downsampling_attenuates_stopband_aliasing_while_preserving_passband() {
        // 48 kHz -> 16 kHz (output Nyquist = 8 kHz): 12 kHz input would alias to 4 kHz without LPF.
        let mut stopband_resampler = StereoResampler::new(OPUS_SAMPLE_RATE, 16_000).unwrap();
        let high_freq = stereo_sine_frames(OPUS_SAMPLE_RATE, 12_000.0, OPUS_SAMPLE_RATE as usize / 4);
        let mut stopband_out = Vec::new();
        stopband_resampler.process_interleaved(&high_freq, &mut stopband_out);
        // Skip initial filter transient (~20 ms = 320 frames = 640 interleaved samples).
        let stopband_steady = &stopband_out[640..];
        let stopband_rms = rms(stopband_steady);
        assert!(
            stopband_rms < 0.02,
            "12 kHz stopband tone aliased into 16 kHz output (RMS={stopband_rms}, expected < 0.02)"
        );

        let mut passband_resampler = StereoResampler::new(OPUS_SAMPLE_RATE, 16_000).unwrap();
        let low_freq = stereo_sine_frames(OPUS_SAMPLE_RATE, 1_000.0, OPUS_SAMPLE_RATE as usize / 4);
        let mut passband_out = Vec::new();
        passband_resampler.process_interleaved(&low_freq, &mut passband_out);
        let passband_steady = &passband_out[640..];
        let passband_rms = rms(passband_steady);
        assert!(passband_rms > 0.30, "1 kHz passband tone overly attenuated (RMS={passband_rms})");
        let est_freq = estimate_frequency_from_zero_crossings(passband_steady, 16_000);
        assert!((est_freq - 1_000.0).abs() < 25.0, "expected ~1000 Hz passband tone, got {est_freq} Hz");
    }

    #[test]
    fn capture_pipeline_keeps_packets_on_both_sides_of_an_encode_failure() {
        struct FailSecond(u8);
        impl FrameEncoder for FailSecond {
            fn encode_frame(&mut self, _: &[f32]) -> Result<EncodedAudioFrame, PlatformError> {
                self.0 += 1;
                if self.0 == 2 {
                    return Err(PlatformError::Audio("injected failure".into()));
                }
                Ok(EncodedAudioFrame::new(Bytes::from(vec![self.0])))
            }

            fn reset(&mut self) -> Result<(), PlatformError> {
                Ok(())
            }
        }

        let mut pipeline = AudioCapturePipeline::with_encoder(OPUS_SAMPLE_RATE, 2, FailSecond(0)).unwrap();
        let frames = pipeline.push_stereo_f32(&vec![0.5; OPUS_FRAME_INTERLEAVED_SAMPLES * 3]).unwrap();
        assert_eq!(frames.iter().map(|f| f.opus[0]).collect::<Vec<_>>(), [1, 3]);
        assert_eq!((frames[0].prev_dropped_packets, frames[1].prev_dropped_packets), (0, 1));
        let stats = pipeline.diagnostics();
        assert_eq!((stats.captured_frames, stats.encoded_packets, stats.encode_failures), (3, 2, 1));
    }

    #[test]
    fn capture_pipeline_consumes_failed_frame_and_bounds_pending_pcm() {
        struct FailingEncoder {
            attempts: usize,
            resets: usize,
        }
        impl FrameEncoder for FailingEncoder {
            fn encode_frame(&mut self, _stereo_48k_f32: &[f32]) -> Result<EncodedAudioFrame, PlatformError> {
                self.attempts += 1;
                Err(PlatformError::Audio("injected encode failure".into()))
            }
            fn reset(&mut self) -> Result<(), PlatformError> {
                self.resets += 1;
                Ok(())
            }
        }

        let mut pipeline =
            AudioCapturePipeline::with_encoder(OPUS_SAMPLE_RATE, 2, FailingEncoder { attempts: 0, resets: 0 }).unwrap();
        // Feed 2.25 frames (40 ms + 5 ms tail) per callback; all complete frames must be discarded
        // on failure while preserving only the sub-frame partial tail (< 1 frame).
        let multi_frame_chunk = vec![0.25f32; OPUS_FRAME_INTERLEAVED_SAMPLES * 2 + 480];
        for _ in 0..5 {
            assert!(pipeline.push_stereo_f32(&multi_frame_chunk).is_err());
            assert!(
                pipeline.pending_stereo_samples() < OPUS_FRAME_INTERLEAVED_SAMPLES,
                "failed multi-frame callback retained complete frames ({} samples)",
                pipeline.pending_stereo_samples()
            );
        }
        assert_eq!(pipeline.encoder.attempts, 11);
        assert_eq!(pipeline.encoder.resets, 11);
        assert_eq!(pipeline.diagnostics().encode_failures, 11);
        assert_eq!(pipeline.diagnostics().encoded_packets, 0);
    }

    #[test]
    fn playback_drain_clamps_full_scale_samples_without_wrapping_i24_or_u24() {
        let buffer = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, Duration::from_secs(1)).unwrap();

        buffer.push_pcm_48k_stereo(&[1.0, -1.0]).unwrap();
        let mut out_i24 = [I24::EQUILIBRIUM; 2];
        assert_eq!(buffer.drain_into_output(&mut out_i24), 2);
        assert_eq!(out_i24[0].inner(), 8_388_607, "positive full-scale +1.0 wrapped I24");
        assert_eq!(out_i24[1].inner(), -8_388_608);

        buffer.push_pcm_48k_stereo(&[1.0, -1.0]).unwrap();
        let mut out_u24 = [U24::EQUILIBRIUM; 2];
        assert_eq!(buffer.drain_into_output(&mut out_u24), 2);
        assert_eq!(out_u24[0].inner(), 16_777_215, "positive full-scale +1.0 wrapped U24");
        assert_eq!(out_u24[1].inner(), 0);

        buffer.push_pcm_48k_stereo(&[1.0, -1.0]).unwrap();
        let mut out_i16 = [0i16; 2];
        assert_eq!(buffer.drain_into_output(&mut out_i16), 2);
        assert_eq!(out_i16, [i16::MAX, i16::MIN]);

        buffer.push_pcm_48k_stereo(&[1.0, -1.0]).unwrap();
        let mut out_f32 = [0.0f32; 2];
        assert_eq!(buffer.drain_into_output(&mut out_f32), 2);
        assert_eq!(out_f32, [1.0, -1.0]);
    }

    #[test]
    fn playback_snapshot_counts_tone_only_when_delivered() {
        let mut encoder = OpusAudioEncoder::new().unwrap();
        let tone = stereo_sine_frames(OPUS_SAMPLE_RATE, 440.0, OPUS_FRAME_SAMPLES_PER_CHANNEL);
        let packet = encoder.encode_frame(&tone).unwrap();
        let buffer = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, Duration::from_secs(1)).unwrap();
        let written = buffer.push_opus(&packet.opus).unwrap();
        assert_eq!(buffer.snapshot(), AudioPlaybackSnapshot { decode_successes: 1, ..Default::default() });

        let mut out = vec![0.0f32; written + 8];
        assert_eq!(buffer.clone().drain_into_output(&mut out), written);
        let stats = buffer.snapshot();
        assert_eq!(stats.output_callbacks, 1);
        assert_eq!(stats.padding_samples, 8);
        assert_eq!(stats.silent_samples + stats.non_silent_samples, out.len() as u64);
        assert!(stats.non_silent_samples > written as u64 / 2);
        assert_eq!(stats.non_silent_samples, out.iter().filter(|s| s.abs() >= 1.0 / 32768.0).count() as u64);
    }

    #[test]
    fn playback_snapshot_distinguishes_opus_silence_from_an_empty_buffer() {
        let mut encoder = OpusAudioEncoder::new().unwrap();
        let silence = encoder.encode_frame(&[0.0; OPUS_FRAME_INTERLEAVED_SAMPLES]).unwrap();
        let buffer = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, Duration::from_secs(1)).unwrap();
        let written = buffer.push_opus(&silence.opus).unwrap();
        assert_eq!(written, OPUS_FRAME_INTERLEAVED_SAMPLES);
        let mut output = vec![1.0f32; written];
        assert_eq!(buffer.drain_into_output(&mut output), written);
        assert_eq!(
            buffer.snapshot(),
            AudioPlaybackSnapshot {
                decode_successes: 1,
                output_callbacks: 1,
                silent_samples: written as u64,
                ..Default::default()
            }
        );
        assert_eq!(buffer.drain_into_output(&mut output), 0);
        assert_eq!(buffer.snapshot().padding_samples, written as u64);
        assert_eq!(buffer.snapshot().silent_samples, 2 * written as u64);
    }

    #[test]
    fn playback_snapshot_separates_invalid_opus_from_stale_packets() {
        let buffer = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, Duration::from_secs(1)).unwrap();
        for invalid in [&[][..], &[0x03, 0x00], &[0; OPUS_MAX_PACKET_BYTES + 1]] {
            assert!(buffer.push_opus(invalid).is_err());
        }
        buffer.clear();
        assert_eq!(buffer.push_opus_with_epoch(&[], 0).unwrap(), 0);
        assert_eq!(
            buffer.snapshot(),
            AudioPlaybackSnapshot { decode_failures: 3, stale_decode_skips: 1, buffer_clears: 1, ..Default::default() }
        );
    }

    #[test]
    fn playback_snapshot_counts_replaced_and_truncated_samples() {
        let buffer = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, Duration::from_millis(1)).unwrap();
        let full = buffer.max_samples();
        buffer.push_pcm_48k_stereo(&[0.25; 6]).unwrap();
        buffer.push_pcm_48k_stereo(&vec![0.5; full + 4]).unwrap();
        assert_eq!(buffer.snapshot().overflow_samples, 10);
        buffer.push_pcm_48k_stereo(&[0.25; 2]).unwrap();
        assert_eq!(buffer.snapshot(), AudioPlaybackSnapshot { overflow_samples: 12, ..Default::default() });
        buffer.clear();
        assert_eq!(buffer.snapshot().overflow_samples, 12);
        assert_eq!(buffer.snapshot().buffer_clears, 1);
    }

    #[test]
    fn playback_buffer_flushes_immediately_on_clear_and_pads_silence() {
        let mut encoder = OpusAudioEncoder::new().unwrap();
        let pcm = stereo_sine_frames(OPUS_SAMPLE_RATE, 440.0, OPUS_FRAME_SAMPLES_PER_CHANNEL * 4);
        let packets: Vec<EncodedAudioFrame> = pcm
            .as_chunks::<OPUS_FRAME_INTERLEAVED_SAMPLES>()
            .0
            .iter()
            .map(|c| encoder.encode_frame(c).unwrap())
            .collect();

        let buffer = AudioPlaybackBuffer::new(44_100, 2, Duration::from_secs(1)).unwrap();
        for pkt in &packets {
            buffer.push_opus(&pkt.opus).unwrap();
        }
        assert!(buffer.buffered_samples() > 0);

        buffer.clear();
        assert_eq!(buffer.buffered_samples(), 0);
        assert_eq!(buffer.buffered_frames(), 0);

        let mut out = vec![1.0f32; 256];
        let drained = buffer.drain_into_output(&mut out);
        assert_eq!(drained, 0);
        assert!(out.iter().all(|&s| s == 0.0), "expected silence after clear()");

        // Pushing fresh packets after clear() still decodes and drains cleanly.
        let pushed = buffer.push_opus(&packets[3].opus).unwrap();
        assert!(pushed > 0);
        let drained_after = buffer.drain_into_output(&mut out);
        assert_eq!(drained_after, out.len());
    }

    #[test]
    fn playback_buffer_enforces_capacity_and_preserves_channel_alignment() {
        let buffer = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, Duration::from_millis(20)).unwrap();
        assert_eq!(buffer.max_samples(), OPUS_FRAME_INTERLEAVED_SAMPLES);

        // Push 40 ms of distinguishable L=+0.25, R=-0.75 stereo pairs; only the newest 20 ms must remain.
        let mut samples = Vec::with_capacity(OPUS_FRAME_INTERLEAVED_SAMPLES * 2);
        for i in 0..(OPUS_FRAME_SAMPLES_PER_CHANNEL * 2) {
            if i < OPUS_FRAME_SAMPLES_PER_CHANNEL {
                samples.push(0.1);
                samples.push(-0.1);
            } else {
                samples.push(0.25);
                samples.push(-0.75);
            }
        }
        buffer.push_pcm_48k_stereo(&samples).unwrap();
        assert_eq!(buffer.buffered_samples(), OPUS_FRAME_INTERLEAVED_SAMPLES);

        // Drain with an odd-length output slice; channel alignment must stay intact.
        let mut odd = vec![0.0f32; 5];
        assert_eq!(buffer.drain_into_output(&mut odd), 4);
        assert_eq!(odd, [0.25, -0.75, 0.25, -0.75, 0.0]);
        assert_eq!(buffer.buffered_samples() % 2, 0);
    }

    #[test]
    fn stale_pre_clear_push_does_not_roll_back_post_clear_decoder_state() {
        let mut encoder = OpusAudioEncoder::new().unwrap();
        let frame =
            encoder.encode_frame(&stereo_sine_frames(OPUS_SAMPLE_RATE, 440.0, OPUS_FRAME_SAMPLES_PER_CHANNEL)).unwrap();
        let buffer = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, Duration::from_secs(1)).unwrap();

        // Thread A snapshots epoch 0 before clear(), stalls on a barrier while Thread B runs clear()
        // and pushes a fresh post-clear packet (advancing state.last_epoch to 1 with reset_count == 1).
        let stale_epoch = buffer.inner.clear_epoch.load(Ordering::Acquire);
        let barrier = Arc::new(Barrier::new(2));
        let barrier_a = Arc::clone(&barrier);
        let buf_a = buffer.clone();
        let opus_a = frame.opus.clone();
        let stale_handle = thread::spawn(move || {
            barrier_a.wait();
            buf_a.push_opus_with_epoch(&opus_a, stale_epoch).unwrap()
        });

        buffer.clear();
        let fresh_pushed = buffer.push_opus(&frame.opus).unwrap();
        assert!(fresh_pushed > 0);
        assert_eq!(buffer.inner.decoder_state.lock().unwrap().reset_count, 1);

        barrier.wait();
        let stale_pushed = stale_handle.join().unwrap();
        assert_eq!(stale_pushed, 0, "stale pre-clear push must be discarded");

        // Post-clear decoder state must stay at epoch 1 with no extra reset on the next fresh packet.
        {
            let state = buffer.inner.decoder_state.lock().unwrap();
            assert_eq!(state.last_epoch, (1, 0));
            assert_eq!(state.reset_count, 1);
        }
        assert!(buffer.push_opus(&frame.opus).unwrap() > 0);
        assert_eq!(buffer.inner.decoder_state.lock().unwrap().reset_count, 1);

        // Verify clear() atomically advances clear_epoch and empties ring under the ring lock:
        // a concurrent push observing the post-clear epoch must not lose its samples to clear().
        let ring_guard = buffer.inner.ring.lock().unwrap();
        let before_epoch = buffer.inner.clear_epoch.load(Ordering::Acquire);
        let buf_clear = buffer.clone();
        let clear_thread = thread::spawn(move || buf_clear.clear());
        // Wait briefly for clear_thread to block on ring_guard; clear_epoch must NOT advance yet.
        thread::sleep(Duration::from_millis(20));
        assert_eq!(
            buffer.inner.clear_epoch.load(Ordering::Acquire),
            before_epoch,
            "clear() must not advance clear_epoch before acquiring ring lock"
        );
        drop(ring_guard);
        clear_thread.join().unwrap();
        assert_eq!(buffer.inner.clear_epoch.load(Ordering::Acquire), before_epoch + 1);
        assert_eq!(buffer.buffered_samples(), 0);
        assert!(buffer.push_opus(&frame.opus).unwrap() > 0);
        assert!(buffer.buffered_samples() > 0);
    }

    #[test]
    fn callback_diagnostics_count_contention_and_eviction_before_encoding() {
        let signal = CaptureSignal::new();
        assert_eq!(signal.diagnostics(), AudioCaptureDiagnostics::default());
        signal.push_callback_chunk(Vec::new());
        let queue = signal.queue.lock().unwrap();
        signal.push_callback_chunk(vec![0.25; 2]);
        assert_eq!(signal.diagnostics().callback_drops, 1);
        drop(queue);
        for _ in 0..=CAPTURE_CALLBACK_QUEUE_LIMIT {
            signal.push_callback_chunk(vec![0.25; 4]);
        }
        let stats = signal.diagnostics();
        assert_eq!(stats.callbacks, CAPTURE_CALLBACK_QUEUE_LIMIT as u64 + 3);
        assert_eq!(stats.input_sample_frames, 1 + 2 * (CAPTURE_CALLBACK_QUEUE_LIMIT as u64 + 1));
        assert_eq!(stats.callback_drops, 2);
        assert_eq!(stats.frames, AudioFrameDiagnostics::default());
        assert_eq!(signal.queue.lock().unwrap().chunks.len(), CAPTURE_CALLBACK_QUEUE_LIMIT);
        signal.fail("input stopped".into());
        signal.stop();
        assert_eq!(signal.diagnostics().callback_drops, stats.callbacks - 1);
    }

    #[test]
    fn callback_eviction_and_contention_preserve_the_gap_before_the_next_packet() {
        let (mut capture, mut rx) = AudioCaptureStream::start_with_opener(AudioCaptureConfig::default(), |signal| {
            let push = |frames: usize| signal.push_callback_chunk(vec![0.25; frames * 2]);
            push(441);
            push(883);
            {
                let _queue = signal.queue.lock().unwrap();
                push(441);
            }
            push(882 * 2);
            for _ in 2..CAPTURE_CALLBACK_QUEUE_LIMIT {
                push(1);
            }
            Ok((AudioStreamFormat { sample_rate: 44_100, channels: 2, device_name: None }, ()))
        })
        .unwrap();

        assert!(wait_until(Duration::from_secs(2), || rx.len() == 3));
        capture.stop();
        let gaps = std::array::from_fn::<_, 3, _>(|_| rx.try_recv().unwrap().prev_dropped_packets);
        assert_eq!(gaps, [0, 1, 0]);
        assert_eq!(capture.diagnostics().callback_drops, 2);
    }

    #[test]
    fn microphone_resume_discards_queued_samples_and_partial_packets() {
        use crate::privacy::{PolicyEdit, PolicyOrigin, Shield};
        let policy = PrivacyPolicyHandle::default();
        policy.update(PolicyEdit::SetShield(Shield::MuteMicOnCurtain, true), PolicyOrigin::Session).unwrap();
        let config = AudioCaptureConfig { privacy: Some(policy.clone()), ..Default::default() };
        let (mut capture, mut rx) = AudioCaptureStream::start_with_opener_and_pipeline(
            config,
            move |signal| {
                policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
                signal.push_callback_chunk(vec![0.5; OPUS_FRAME_INTERLEAVED_SAMPLES]);
                policy.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();
                signal.push_callback_chunk(vec![0.0; OPUS_FRAME_INTERLEAVED_SAMPLES]);
                Ok((AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None }, ()))
            },
            |format, _| {
                let mut pipeline = AudioCapturePipeline::new(format.sample_rate, format.channels)?;
                pipeline.push_stereo_f32(&vec![0.5; OPUS_FRAME_INTERLEAVED_SAMPLES / 2])?;
                Ok(pipeline)
            },
        )
        .unwrap();
        assert!(wait_until(Duration::from_secs(2), || !rx.is_empty()));
        let frame = rx.try_recv().unwrap();
        capture.stop();
        assert!(rx.try_recv().is_err());
        let stats = capture.diagnostics().frames;
        assert_eq!((stats.silent_frames, stats.non_silent_frames), (1, 0));
        assert_eq!(
            frame.opus,
            OpusAudioEncoder::new().unwrap().encode_frame(&[0.0; OPUS_FRAME_INTERLEAVED_SAMPLES]).unwrap().opus
        );
        assert_eq!(capture.diagnostics().privacy_discards, 1);
    }

    #[test]
    fn privacy_mute_counts_discards_and_does_not_leak_gap_across_resume() {
        use crate::privacy::{PolicyEdit, PolicyOrigin, Shield};
        let policy = PrivacyPolicyHandle::default();
        policy.update(PolicyEdit::SetShield(Shield::MuteMicOnCurtain, true), PolicyOrigin::Session).unwrap();
        let config = AudioCaptureConfig { privacy: Some(policy.clone()), ..Default::default() };
        let (mut capture, mut rx) = AudioCaptureStream::start_with_opener(config, move |signal| {
            policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
            // First callback establishes `first_callback` before simulating `queue.try_lock()` contention.
            signal.push_callback_chunk(vec![0.5; OPUS_FRAME_INTERLEAVED_SAMPLES]);
            {
                let _queue = signal.queue.lock().unwrap();
                signal.push_callback_chunk(vec![0.5; OPUS_FRAME_INTERLEAVED_SAMPLES]);
            }
            policy.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();
            signal.push_callback_chunk_at(
                Instant::now() + Duration::from_millis(1),
                vec![0.25; OPUS_FRAME_INTERLEAVED_SAMPLES],
            );
            Ok((AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None }, ()))
        })
        .unwrap();

        assert!(wait_until(Duration::from_secs(2), || !rx.is_empty()));
        let frame = rx.try_recv().unwrap();
        capture.stop();
        assert!(rx.try_recv().is_err());
        let stats = capture.diagnostics();
        assert_eq!(stats.callback_drops, 1);
        assert_eq!(stats.privacy_discards, 1);
        assert_eq!(stats.frames.encoded_packets, 1);
        assert_eq!(frame.prev_dropped_packets, 0, "callback drops during privacy mute must not leak a gap on resume");
    }

    #[test]
    fn brief_curtain_toggle_between_callbacks_discards_pre_curtain_partial_pcm() {
        use crate::privacy::{PolicyEdit, PolicyOrigin, Shield};
        let policy = PrivacyPolicyHandle::default();
        policy.update(PolicyEdit::SetShield(Shield::MuteMicOnCurtain, true), PolicyOrigin::Session).unwrap();
        let config = AudioCaptureConfig { privacy: Some(policy.clone()), ..Default::default() };
        let (mut capture, mut rx) = AudioCaptureStream::start_with_opener(config, move |signal| {
            // Half a 20 ms frame of loud audio leaves partial PCM buffered before the curtain toggles.
            signal.push_callback_chunk(vec![0.5; OPUS_FRAME_INTERLEAVED_SAMPLES / 2]);
            // Curtain toggles on and back off with zero callbacks arriving while it is up.
            policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
            policy.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();
            // Post-resume full silent frame must not mix in the pre-curtain half-frame.
            signal.push_callback_chunk_at(
                Instant::now() + Duration::from_millis(1),
                vec![0.0; OPUS_FRAME_INTERLEAVED_SAMPLES],
            );
            Ok((AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None }, ()))
        })
        .unwrap();

        assert!(wait_until(Duration::from_secs(2), || !rx.is_empty()));
        let frame = rx.try_recv().unwrap();
        capture.stop();
        assert!(rx.try_recv().is_err());
        let stats = capture.diagnostics().frames;
        assert_eq!((stats.silent_frames, stats.non_silent_frames), (1, 0));
        assert_eq!(
            frame.opus,
            OpusAudioEncoder::new().unwrap().encode_frame(&[0.0; OPUS_FRAME_INTERLEAVED_SAMPLES]).unwrap().opus
        );
    }

    #[test]
    fn brief_curtain_toggle_resets_resampled_pipeline_even_when_pending_pcm_empty() {
        use crate::privacy::{PolicyEdit, PolicyOrigin, Shield};
        // Test both upsampling (44.1 kHz -> 48 kHz, retains `resampler.prev_frame`) and
        // downsampling (96 kHz -> 48 kHz, also retains 6th-order Butterworth `low_pass` state).
        for sample_rate in [44_100_u32, 96_000_u32] {
            let policy = PrivacyPolicyHandle::default();
            policy.update(PolicyEdit::SetShield(Shield::MuteMicOnCurtain, true), PolicyOrigin::Session).unwrap();
            let config = AudioCaptureConfig { privacy: Some(policy.clone()), ..Default::default() };
            // Choose an exact pre-curtain chunk length that produces 1 Opus frame and leaves
            // `pending_pcm` completely empty while `resampler.prev_frame` (and `low_pass` at 96 kHz)
            // still holds non-zero pre-curtain audio.
            let pre_frames = if sample_rate == 44_100 { 883 } else { 1_921 };
            let mut probe = AudioCapturePipeline::new(sample_rate, 2).unwrap();
            let probe_frames = probe.push_stereo_f32(&vec![0.5; pre_frames * 2]).unwrap();
            assert_eq!(probe_frames.len(), 1, "rate={sample_rate}: expected 1 full frame");
            assert_eq!(
                probe.pending_stereo_samples(),
                0,
                "rate={sample_rate}: test requires empty pending_pcm so only resampler/filter/encoder state remains"
            );

            let (sig_tx, sig_rx) = std::sync::mpsc::channel();
            let (mut capture, mut rx) = AudioCaptureStream::start_with_opener(config, move |signal| {
                signal.push_callback_chunk(vec![0.5; pre_frames * 2]);
                sig_tx.send(signal).unwrap();
                Ok((AudioStreamFormat { sample_rate, channels: 2, device_name: None }, ()))
            })
            .unwrap();
            let signal = sig_rx.recv_timeout(Duration::from_secs(2)).unwrap();

            // Wait until the pre-curtain chunk has been encoded (leaving `pending_pcm` empty).
            assert!(wait_until(Duration::from_secs(2), || rx.len() == 1));
            let pre_frame = rx.try_recv().unwrap();

            // Curtain raises and lowers between callbacks with zero callbacks while up.
            policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
            policy.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();

            // Push a post-curtain silent chunk; the stale resampler/filter/encoder state must be
            // reset so zero pre-curtain sample energy enters the post-curtain frame.
            signal.push_callback_chunk_at(Instant::now() + Duration::from_millis(1), vec![0.0; pre_frames * 2]);
            assert!(wait_until(Duration::from_secs(2), || rx.len() == 1));
            let post_frame = rx.try_recv().unwrap();
            capture.stop();
            assert!(rx.try_recv().is_err());

            assert_ne!(pre_frame.opus, post_frame.opus);
            let stats = capture.diagnostics().frames;
            assert_eq!(stats.silent_frames, 1, "rate={sample_rate}: {stats:?}");
            assert_eq!(stats.non_silent_frames, 1, "rate={sample_rate}: {stats:?}");
            assert_eq!(stats.last_peak, Some(0.0), "rate={sample_rate}: {stats:?}");
            assert_eq!(
                post_frame.opus,
                OpusAudioEncoder::new().unwrap().encode_frame(&[0.0; OPUS_FRAME_INTERLEAVED_SAMPLES]).unwrap().opus,
                "rate={sample_rate}: pre-curtain resampler/filter/encoder state leaked into post-curtain frame"
            );
        }
    }

    #[test]
    fn capture_callback_queue_absorbs_high_frequency_burst_without_drops() {
        // 64 small 128-sample (2.67 ms @ 48 kHz) PipeWire-sized chunks = 8192 frames = 8 full 20 ms Opus frames.
        const BURST_CHUNKS: usize = 64;
        const CHUNK_FRAMES: usize = 128;
        let expected_opus = (BURST_CHUNKS * CHUNK_FRAMES) / OPUS_FRAME_SAMPLES_PER_CHANNEL;
        let (mut capture, mut rx) = AudioCaptureStream::start_with_opener(AudioCaptureConfig::default(), |signal| {
            for _ in 0..BURST_CHUNKS {
                signal.push_callback_chunk(vec![0.25; CHUNK_FRAMES * 2]);
            }
            Ok((AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None }, ()))
        })
        .unwrap();

        assert!(wait_until(Duration::from_secs(2), || rx.len() == expected_opus));
        capture.stop();
        let stats = capture.diagnostics();
        assert_eq!(stats.callback_drops, 0);
        assert_eq!(stats.channel_drops, 0);
        assert_eq!(stats.frames.encoded_packets, expected_opus as u64);
        for _ in 0..expected_opus {
            assert_eq!(rx.try_recv().unwrap().prev_dropped_packets, 0);
        }
    }

    #[test]
    fn capture_diagnostics_separate_silence_stalls_and_channel_drops() {
        let config = AudioCaptureConfig { channel_capacity: 1, ..Default::default() };
        let (mut capture, mut rx) = AudioCaptureStream::start_with_opener(config, |sig| {
            let mut samples = vec![0.0; OPUS_FRAME_INTERLEAVED_SAMPLES * 2];
            for pair in samples[OPUS_FRAME_INTERLEAVED_SAMPLES..].as_chunks_mut::<2>().0 {
                pair[0] = -0.5;
            }
            sig.push_callback_chunk(samples);
            Ok((
                AudioStreamFormat {
                    sample_rate: OPUS_SAMPLE_RATE,
                    channels: 2,
                    device_name: Some("device-canary".into()),
                },
                (),
            ))
        })
        .unwrap();
        assert!(wait_until(Duration::from_secs(2), || capture.diagnostics().channel_drops == 1));
        let stats = capture.diagnostics();
        assert_eq!((stats.callbacks, stats.callback_drops, stats.channel_drops), (1, 0, 1));
        assert_eq!(stats.input_sample_frames, 1920);
        let frames = stats.frames;
        assert_eq!((frames.captured_frames, frames.silent_frames, frames.non_silent_frames), (2, 1, 1));
        assert_eq!((frames.encoded_packets, frames.encode_failures), (2, 0));
        assert_eq!(frames.last_peak, Some(0.5));
        assert!((frames.last_rms.unwrap() - 0.5 / 2.0_f32.sqrt()).abs() < 1e-6);
        assert!(!format!("{stats:?}").contains("device-canary"));
        let age = stats.last_callback_age.unwrap();
        assert!(wait_until(Duration::from_secs(1), || capture.diagnostics().last_callback_age.unwrap() > age));
        assert_eq!(rx.blocking_recv().unwrap().prev_dropped_packets, 0);
        assert!(wait_until(Duration::from_secs(2), || {
            let before = capture.diagnostics().callback_drops;
            capture.signal.push_callback_chunk(vec![0.0; OPUS_FRAME_INTERLEAVED_SAMPLES]);
            capture.diagnostics().callback_drops == before
        }));
        assert!(wait_until(Duration::from_secs(2), || !rx.is_empty()));
        capture.stop();
        capture.signal.push_callback_chunk(vec![0.0; OPUS_FRAME_INTERLEAVED_SAMPLES]);
        let stopped = capture.diagnostics();
        assert_eq!(stopped.frames.encoded_packets, 3);
        assert_eq!(stopped.callbacks - stopped.callback_drops, 2);
        assert_eq!(stopped.channel_drops, 1);
        assert_eq!(u64::from(rx.blocking_recv().unwrap().prev_dropped_packets), 1 + stopped.callback_drops);
        assert!(rx.blocking_recv().is_none());
    }

    #[test]
    fn unavailable_capture_has_no_callback_or_frame_activity() {
        let (tx, rx) = std_mpsc::channel();
        let result = AudioCaptureStream::start_with_opener::<_, ()>(AudioCaptureConfig::default(), move |signal| {
            tx.send(signal).unwrap();
            Err(PlatformError::AudioUnavailable("no input".into()))
        });
        assert!(matches!(result, Err(PlatformError::AudioUnavailable(_))));
        let signal = rx.recv().unwrap();
        assert!(!signal.running.load(Ordering::Acquire));
        assert_eq!(signal.diagnostics(), AudioCaptureDiagnostics::default());
    }

    #[test]
    fn capture_stream_stops_on_stop_drop_receiver_cancel_and_runtime_device_error() {
        struct MockStream {
            dropped: Arc<AtomicBool>,
        }
        impl Drop for MockStream {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Release);
            }
        }

        // Case 1: explicit stop() drops the underlying stream and closes the frame channel.
        let dropped = Arc::new(AtomicBool::new(false));
        let dropped_flag = Arc::clone(&dropped);
        let (mut capture, mut rx) = AudioCaptureStream::start_with_opener(AudioCaptureConfig::default(), move |sig| {
            let pcm = stereo_sine_frames(OPUS_SAMPLE_RATE, 440.0, OPUS_FRAME_SAMPLES_PER_CHANNEL);
            sig.push_callback_chunk(pcm);
            Ok((
                AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: Some("mock-in".into()) },
                MockStream { dropped: dropped_flag },
            ))
        })
        .unwrap();
        let frame = rx.blocking_recv().expect("expected encoded Opus frame from mock capture");
        assert!(!frame.opus.is_empty());
        assert_eq!(frame.duration, OPUS_FRAME_DURATION);
        assert!(!dropped.load(Ordering::Acquire));

        capture.stop();
        assert!(dropped.load(Ordering::Acquire), "stop() must drop the underlying audio stream before returning");
        assert!(!capture.is_running());
        assert!(rx.blocking_recv().is_none(), "frame channel must close after stop()");

        // Case 2: Drop without explicit stop() still drops the underlying stream synchronously.
        let dropped_on_drop = Arc::new(AtomicBool::new(false));
        let flag2 = Arc::clone(&dropped_on_drop);
        let (capture2, _rx2) = AudioCaptureStream::start_with_opener(AudioCaptureConfig::default(), move |_| {
            Ok((
                AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                MockStream { dropped: flag2 },
            ))
        })
        .unwrap();
        drop(capture2);
        assert!(dropped_on_drop.load(Ordering::Acquire), "Drop must drop the underlying audio stream synchronously");

        // Case 3: Dropping the receiver while callbacks stall still closes the microphone promptly.
        let dropped_on_rx_cancel = Arc::new(AtomicBool::new(false));
        let flag3 = Arc::clone(&dropped_on_rx_cancel);
        let (mut capture3, rx3) = AudioCaptureStream::start_with_opener(AudioCaptureConfig::default(), move |_| {
            Ok((
                AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                MockStream { dropped: flag3 },
            ))
        })
        .unwrap();
        drop(rx3);
        assert!(
            wait_until(Duration::from_secs(1), || dropped_on_rx_cancel.load(Ordering::Acquire)
                && !capture3.is_running()),
            "dropping the capture receiver must release the microphone even when callbacks stall"
        );
        capture3.stop();

        // Case 4: Terminal runtime device error releases the stream, closes rx, and records last_error().
        let dropped_on_err = Arc::new(AtomicBool::new(false));
        let flag4 = Arc::clone(&dropped_on_err);
        let signal_slot: Arc<Mutex<Option<Arc<CaptureSignal>>>> = Arc::new(Mutex::new(None));
        let signal_slot_opener = Arc::clone(&signal_slot);
        let (mut capture4, mut rx4) =
            AudioCaptureStream::start_with_opener(AudioCaptureConfig::default(), move |sig| {
                *signal_slot_opener.lock().unwrap() = Some(sig);
                Ok((
                    AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                    MockStream { dropped: flag4 },
                ))
            })
            .unwrap();
        signal_slot.lock().unwrap().as_ref().unwrap().fail("microphone unplugged".into());
        assert!(
            wait_until(Duration::from_secs(1), || dropped_on_err.load(Ordering::Acquire) && !capture4.is_running()),
            "runtime device error must tear down capture stream promptly"
        );
        assert_eq!(capture4.last_error().as_deref(), Some("microphone unplugged"));
        assert!(rx4.blocking_recv().is_none(), "runtime device error must close capture frame receiver");
        capture4.stop();
    }

    #[test]
    fn failure_between_admission_and_decode_cannot_refill_the_shutdown_queue() {
        let mut encoder = OpusAudioEncoder::new().unwrap();
        let frame =
            encoder.encode_frame(&stereo_sine_frames(OPUS_SAMPLE_RATE, 440.0, OPUS_FRAME_SAMPLES_PER_CHANNEL)).unwrap();
        let mut sink = AudioPlaybackSink::start_with_opener(AudioPlaybackConfig::default(), |max_dur, _| {
            let buffer = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, max_dur)?;
            Ok((AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None }, buffer, ()))
        })
        .unwrap();

        // Pause the admitted push between the sink's running check and the buffer's epoch read.
        assert!(sink.is_running());
        sink.signal.fail("speaker disconnected".into());
        sink.thread.take().unwrap().join().unwrap();
        let accepted = sink.buffer.push_opus_for_epoch(&frame.opus, 0).unwrap();
        let (snapshot, queued) = sink.stop_with_snapshot();
        assert_eq!(snapshot.state, AudioPlaybackSinkState::Failed);
        assert_eq!((accepted, sink.buffered_samples(), queued), (0, 0, 0));
        assert_eq!(snapshot.playback.stale_after_decode, 1);
        assert_eq!(snapshot.playback.buffer_clears, 0);
    }

    #[test]
    fn terminal_snapshot_includes_callback_accounting_completed_during_stop() {
        struct FinishingCallback(AudioPlaybackBuffer);

        impl Drop for FinishingCallback {
            fn drop(&mut self) {
                self.0.inner.counters.record_output(64, 64, 64);
            }
        }

        let mut sink = AudioPlaybackSink::start_with_opener(AudioPlaybackConfig::default(), |max_dur, _| {
            let buffer = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, max_dur)?;
            Ok((
                AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                buffer.clone(),
                FinishingCallback(buffer),
            ))
        })
        .unwrap();
        sink.push_pcm_48k_stereo(&[0.5; 128]).unwrap();
        let (drained, non_silent, _) = sink.buffer.drain_into_output_with_epoch(&mut [0.0f32; 64]);
        assert_eq!((drained, non_silent), (64, 64));
        let (snapshot, queued) = sink.stop_with_snapshot();
        assert_eq!(snapshot.state, AudioPlaybackSinkState::Running);
        assert_eq!(queued, 64);
        assert_eq!(sink.buffered_samples(), 0);
        assert_eq!(snapshot.playback.buffer_clears, 0);
        assert_eq!(snapshot.playback.output_callbacks, 1);
        assert_eq!(snapshot.playback.non_silent_samples, 64);
    }

    #[test]
    fn playback_sink_clears_stops_drops_and_handles_runtime_device_failure_deterministically() {
        struct MockStream {
            dropped: Arc<AtomicBool>,
        }
        impl Drop for MockStream {
            fn drop(&mut self) {
                self.dropped.store(true, Ordering::Release);
            }
        }

        let mut encoder = OpusAudioEncoder::new().unwrap();
        let frame =
            encoder.encode_frame(&stereo_sine_frames(OPUS_SAMPLE_RATE, 440.0, OPUS_FRAME_SAMPLES_PER_CHANNEL)).unwrap();

        let dropped = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&dropped);
        let mut sink = AudioPlaybackSink::start_with_opener(AudioPlaybackConfig::default(), move |max_dur, _| {
            let buffer = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, max_dur)?;
            Ok((
                AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: Some("mock-out".into()) },
                buffer,
                MockStream { dropped: flag },
            ))
        })
        .unwrap();

        assert!(sink.push_opus(&frame.opus).unwrap() > 0);
        assert!(sink.buffered_samples() > 0);
        assert_eq!(
            sink.snapshot(),
            AudioPlaybackSinkSnapshot {
                state: AudioPlaybackSinkState::Running,
                playback: AudioPlaybackSnapshot { decode_successes: 1, ..Default::default() }
            }
        );
        sink.clear();
        assert_eq!(sink.snapshot().playback.buffer_clears, 1);
        assert_eq!(sink.buffered_samples(), 0);

        sink.stop();
        assert!(dropped.load(Ordering::Acquire), "stop() must drop the underlying playback stream before returning");
        assert!(!sink.is_running());
        assert!(sink.push_opus(&frame.opus).is_err(), "push_opus after stop() must return an error");
        assert_eq!(sink.snapshot().state, AudioPlaybackSinkState::Stopped);
        assert_eq!(sink.snapshot().playback.decode_failures, 0);

        // Drop without explicit stop() must also drop the underlying stream synchronously.
        let dropped2 = Arc::new(AtomicBool::new(false));
        let flag2 = Arc::clone(&dropped2);
        let sink2 = AudioPlaybackSink::start_with_opener(AudioPlaybackConfig::default(), move |max_dur, _| {
            let buffer = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, max_dur)?;
            Ok((
                AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                buffer,
                MockStream { dropped: flag2 },
            ))
        })
        .unwrap();
        drop(sink2);
        assert!(dropped2.load(Ordering::Acquire), "Drop must drop the underlying playback stream synchronously");

        // Runtime device failure tears down playback stream promptly, records last_error(), and rejects pushes.
        let dropped3 = Arc::new(AtomicBool::new(false));
        let flag3 = Arc::clone(&dropped3);
        let signal_slot: Arc<Mutex<Option<Arc<PlaybackSignal>>>> = Arc::new(Mutex::new(None));
        let signal_slot_opener = Arc::clone(&signal_slot);
        let mut sink3 = AudioPlaybackSink::start_with_opener(AudioPlaybackConfig::default(), move |max_dur, sig| {
            *signal_slot_opener.lock().unwrap() = Some(sig);
            let buffer = AudioPlaybackBuffer::new(OPUS_SAMPLE_RATE, 2, max_dur)?;
            Ok((
                AudioStreamFormat { sample_rate: OPUS_SAMPLE_RATE, channels: 2, device_name: None },
                buffer,
                MockStream { dropped: flag3 },
            ))
        })
        .unwrap();
        let pending = sink3.push_opus(&frame.opus).unwrap();
        assert!(pending > 0);
        signal_slot.lock().unwrap().as_ref().unwrap().fail("speaker disconnected".into());
        assert!(
            wait_until(Duration::from_secs(1), || dropped3.load(Ordering::Acquire) && !sink3.is_running()),
            "runtime output device error must tear down playback stream promptly"
        );
        assert_eq!(sink3.buffered_samples(), 0, "runtime failure must flush buffered playback samples");
        assert_eq!(sink3.last_error().as_deref(), Some("speaker disconnected"));
        let push_err = sink3.push_opus(&frame.opus).unwrap_err();
        assert!(push_err.to_string().contains("speaker disconnected"), "{push_err}");
        assert_eq!(sink3.snapshot().state, AudioPlaybackSinkState::Failed);
        let (failed, queued) = sink3.stop_with_snapshot();
        assert_eq!(queued, pending);
        assert_eq!(failed.playback.buffer_clears, 0);
        assert_eq!(failed.state, AudioPlaybackSinkState::Failed);
        assert_eq!(sink3.snapshot().state, AudioPlaybackSinkState::Failed);
        assert_eq!(sink3.snapshot().playback.decode_successes, 1);
    }

    #[test]
    fn unavailable_errors_and_transient_classification_work_cleanly() {
        let cap_err = AudioCaptureStream::start_with_opener(AudioCaptureConfig::default(), |_| {
            Err::<(AudioStreamFormat, ()), _>(PlatformError::AudioUnavailable("no mic".into()))
        })
        .err()
        .expect("expected unavailable error");
        assert!(matches!(cap_err, PlatformError::AudioUnavailable(_)), "{cap_err:?}");

        let play_err = AudioPlaybackSink::start_with_opener(AudioPlaybackConfig::default(), |_, _| {
            Err::<(AudioStreamFormat, AudioPlaybackBuffer, ()), _>(PlatformError::AudioUnavailable("no speaker".into()))
        })
        .err()
        .expect("expected unavailable error");
        assert!(matches!(play_err, PlatformError::AudioUnavailable(_)), "{play_err:?}");
        assert_eq!(
            AudioPlaybackSinkSnapshot::from_start_error(&play_err),
            AudioPlaybackSinkSnapshot {
                state: AudioPlaybackSinkState::Unavailable,
                playback: AudioPlaybackSnapshot::default()
            }
        );

        assert!(is_backend_unavailable_message("ALSA function 'snd_pcm_open' failed with error 'ENOENT'"));
        assert!(is_backend_unavailable_message("Connection refused"));
        assert!(!is_backend_unavailable_message("invalid sample rate"));

        assert!(is_transient_input_stream_error(ErrorKind::Xrun));
        assert!(!is_transient_input_stream_error(ErrorKind::DeviceChanged));
        assert!(is_transient_input_stream_error(ErrorKind::RealtimeDenied));
        assert!(!is_transient_input_stream_error(ErrorKind::DeviceNotAvailable));
        assert!(!is_transient_input_stream_error(ErrorKind::StreamInvalidated));

        assert!(is_transient_output_stream_error(ErrorKind::Xrun));
        assert!(is_transient_output_stream_error(ErrorKind::DeviceChanged));
        assert!(is_transient_output_stream_error(ErrorKind::RealtimeDenied));
        assert!(!is_transient_output_stream_error(ErrorKind::DeviceNotAvailable));
        assert!(!is_transient_output_stream_error(ErrorKind::StreamInvalidated));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn direct_pulseaudio_capture_and_playback_startup_silence_and_server_removal_teardown() {
        use std::ffi::CString;
        use std::io::{BufReader, Read, Write};
        use std::os::unix::net::UnixStream;
        use std::time::SystemTime;

        use pulseaudio::protocol::{
            AuthReply, ChannelMap, ChannelPosition, Command, CreatePlaybackStreamReply, CreateRecordStreamReply,
            Descriptor, DescriptorFlags, MAX_VERSION, PulseError, RecordLatency, Request, SampleFormat as PaFormat,
            SampleSpec, SetClientNameReply, SinkInfo, SourceInfo, read_descriptor, write_command_message,
            write_descriptor, write_reply_message,
        };

        let sample_spec =
            SampleSpec { format: PaFormat::Float32Le, sample_rate: OPUS_SAMPLE_RATE, channels: OPUS_CHANNELS as u8 };
        let channel_map = ChannelMap::new([ChannelPosition::FrontLeft, ChannelPosition::FrontRight]);

        // Helper: handle PulseAudio protocol commands on a mock server socket until client EOF.
        let run_mock_pa_capture_server = move |server_sock: UnixStream, send_audio_on_uncork: bool| {
            let saw_no_move = Arc::new(AtomicBool::new(false));
            let saw_eof = Arc::new(AtomicBool::new(false));
            let no_move_bg = Arc::clone(&saw_no_move);
            let eof_bg = Arc::clone(&saw_eof);
            let handle = thread::spawn(move || {
                let mut write_sock = server_sock.try_clone().unwrap();
                let mut reader = BufReader::new(server_sock);
                let ver = MAX_VERSION;
                let source_info = SourceInfo {
                    index: 7,
                    name: CString::new("alsa_input.mock-usb-mic").unwrap(),
                    description: Some(CString::new("Mock USB Mic").unwrap()),
                    sample_spec,
                    channel_map,
                    ..Default::default()
                };
                loop {
                    let desc = match read_descriptor(&mut reader) {
                        Ok(d) => d,
                        Err(_) => {
                            eof_bg.store(true, Ordering::Release);
                            break;
                        }
                    };
                    if desc.channel != u32::MAX {
                        let mut skip = vec![0u8; desc.length as usize];
                        if reader.read_exact(&mut skip).is_err() {
                            eof_bg.store(true, Ordering::Release);
                            break;
                        }
                        continue;
                    }
                    let mut payload = vec![0u8; desc.length as usize];
                    if reader.read_exact(&mut payload).is_err() {
                        eof_bg.store(true, Ordering::Release);
                        break;
                    }
                    let Ok((seq, cmd)) = Command::read_tag_prefixed(&mut std::io::Cursor::new(&payload), ver) else {
                        break;
                    };
                    match cmd {
                        Command::Auth(_) => {
                            let _ = write_reply_message(
                                &mut write_sock,
                                seq,
                                &AuthReply { version: ver, use_memfd: false, use_shm: false },
                                ver,
                            );
                        }
                        Command::SetClientName(_) => {
                            let _ =
                                write_reply_message(&mut write_sock, seq, &SetClientNameReply { client_id: 1 }, ver);
                        }
                        Command::GetSourceInfo(_) => {
                            let _ = write_reply_message(&mut write_sock, seq, &source_info, ver);
                        }
                        Command::CreateRecordStream(params) => {
                            if params.flags.no_move && params.source_index == Some(7) {
                                no_move_bg.store(true, Ordering::Release);
                            }
                            let reply = CreateRecordStreamReply {
                                channel: 0,
                                stream_index: 10,
                                buffer_attr: params.buffer_attr,
                                sample_spec,
                                channel_map,
                                sink_index: 7,
                                sink_name: Some(source_info.name.clone()),
                                ..Default::default()
                            };
                            let _ = write_reply_message(&mut write_sock, seq, &reply, ver);
                        }
                        Command::CorkRecordStream(_) => {
                            let _ = write_command_message(&mut write_sock, seq, &Command::Reply, ver);
                            if send_audio_on_uncork {
                                let pcm = stereo_sine_frames(OPUS_SAMPLE_RATE, 440.0, OPUS_FRAME_SAMPLES_PER_CHANNEL);
                                let mut bytes = Vec::with_capacity(pcm.len() * 4);
                                for s in pcm {
                                    bytes.extend_from_slice(&s.to_le_bytes());
                                }
                                let _ = write_descriptor(
                                    &mut write_sock,
                                    &Descriptor {
                                        length: bytes.len() as u32,
                                        channel: 0,
                                        offset: 0,
                                        flags: DescriptorFlags::empty(),
                                    },
                                );
                                let _ = write_sock.write_all(&bytes);
                                let _ = write_sock.flush();
                            }
                        }
                        Command::GetRecordLatency(_) => {
                            let now = SystemTime::now();
                            let _ = write_reply_message(
                                &mut write_sock,
                                seq,
                                &RecordLatency {
                                    sink_usec: 0,
                                    source_usec: 0,
                                    playing: true,
                                    local_time: now,
                                    remote_time: now,
                                    write_offset: 0,
                                    read_offset: 0,
                                },
                                ver,
                            );
                        }
                        Command::DeleteRecordStream(_) => {
                            let _ = write_command_message(&mut write_sock, seq, &Command::Reply, ver);
                        }
                        _ => {
                            let _ = write_command_message(&mut write_sock, seq, &Command::Reply, ver);
                        }
                    }
                }
            });
            (handle, saw_no_move, saw_eof)
        };

        // Case 1: Live direct PulseAudio capture starts cleanly (no Tokio timer panic!), enforces
        // `no_move = true`, delivers an encoded Opus frame, and shuts down its reactor socket on stop.
        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        let (server_handle, saw_no_move, saw_eof) = run_mock_pa_capture_server(server_sock, true);
        let (mut capture, mut rx) = AudioCaptureStream::start_with_opener(
            AudioCaptureConfig { startup_timeout: Duration::from_secs(2), ..AudioCaptureConfig::default() },
            move |signal| open_direct_pulseaudio_input_on_socket(client_sock, None, signal, Duration::from_secs(2)),
        )
        .expect("direct PulseAudio capture failed to start against mock server");
        assert!(saw_no_move.load(Ordering::Acquire), "CreateRecordStream did not set no_move=true");
        assert_eq!(capture.format().device_name.as_deref(), Some("Mock USB Mic"));
        let frame = rx.blocking_recv().expect("expected encoded Opus frame from direct PulseAudio capture");
        assert!(!frame.opus.is_empty());
        capture.stop();
        server_handle.join().unwrap();
        assert!(saw_eof.load(Ordering::Acquire), "PulseAudio capture teardown did not close reactor socket");

        // Case 2: Silent PulseAudio source (uncork acknowledged, zero bytes delivered) times out
        // promptly with AudioUnavailable instead of hanging.
        let (silent_client, silent_server) = UnixStream::pair().unwrap();
        let (silent_handle, _, silent_eof) = run_mock_pa_capture_server(silent_server, false);
        let started_at = Instant::now();
        let silent_err = AudioCaptureStream::start_with_opener(
            AudioCaptureConfig { startup_timeout: Duration::from_millis(150), ..AudioCaptureConfig::default() },
            move |signal| {
                open_direct_pulseaudio_input_on_socket(silent_client, None, signal, Duration::from_millis(150))
            },
        )
        .err()
        .expect("expected AudioUnavailable on silent PulseAudio source");
        assert!(matches!(silent_err, PlatformError::AudioUnavailable(_)), "{silent_err:?}");
        assert!(started_at.elapsed() < Duration::from_secs(1), "silent PulseAudio source hung startup");
        silent_handle.join().unwrap();
        assert!(silent_eof.load(Ordering::Acquire));

        // Case 3: Direct PulseAudio playback starts cleanly, then the server removes the playback
        // stream (returning `PulseError::NoEntity` to latency & delete commands) while keeping the
        // Unix connection alive. Teardown (`stop()` / `Drop`) must complete promptly without hanging.
        let (pb_client, pb_server) = UnixStream::pair().unwrap();
        let pb_eof = Arc::new(AtomicBool::new(false));
        let pb_eof_bg = Arc::clone(&pb_eof);
        let pb_server_handle = thread::spawn(move || {
            let mut write_sock = pb_server.try_clone().unwrap();
            let mut reader = BufReader::new(pb_server);
            let ver = MAX_VERSION;
            let sink_info = SinkInfo {
                index: 5,
                name: CString::new("alsa_output.mock-speakers").unwrap(),
                description: Some(CString::new("Mock Speakers").unwrap()),
                sample_spec,
                channel_map,
                ..Default::default()
            };
            loop {
                let desc = match read_descriptor(&mut reader) {
                    Ok(d) => d,
                    Err(_) => {
                        pb_eof_bg.store(true, Ordering::Release);
                        break;
                    }
                };
                if desc.channel != u32::MAX {
                    let mut skip = vec![0u8; desc.length as usize];
                    if reader.read_exact(&mut skip).is_err() {
                        pb_eof_bg.store(true, Ordering::Release);
                        break;
                    }
                    continue;
                }
                let mut payload = vec![0u8; desc.length as usize];
                if reader.read_exact(&mut payload).is_err() {
                    pb_eof_bg.store(true, Ordering::Release);
                    break;
                }
                let Ok((seq, cmd)) = Command::read_tag_prefixed(&mut std::io::Cursor::new(&payload), ver) else {
                    break;
                };
                match cmd {
                    Command::Auth(_) => {
                        let _ = write_reply_message(
                            &mut write_sock,
                            seq,
                            &AuthReply { version: ver, use_memfd: false, use_shm: false },
                            ver,
                        );
                    }
                    Command::SetClientName(_) => {
                        let _ = write_reply_message(&mut write_sock, seq, &SetClientNameReply { client_id: 2 }, ver);
                    }
                    Command::GetSinkInfo(_) => {
                        let _ = write_reply_message(&mut write_sock, seq, &sink_info, ver);
                    }
                    Command::CreatePlaybackStream(params) => {
                        let reply = CreatePlaybackStreamReply {
                            channel: 0,
                            stream_index: 12,
                            requested_bytes: 7680,
                            buffer_attr: params.buffer_attr,
                            sample_spec,
                            channel_map,
                            sink_index: 5,
                            sink_name: Some(sink_info.name.clone()),
                            ..Default::default()
                        };
                        let _ = write_reply_message(&mut write_sock, seq, &reply, ver);
                    }
                    Command::CorkPlaybackStream(_) => {
                        let _ = write_command_message(&mut write_sock, seq, &Command::Reply, ver);
                        // Request one buffer to trigger the first playback callback.
                        let _ = write_command_message(
                            &mut write_sock,
                            u32::MAX,
                            &Command::Request(Request { channel: 0, length: 7680 }),
                            ver,
                        );
                    }
                    // Simulate server-side stream removal while keeping the socket alive!
                    Command::GetPlaybackLatency(_) | Command::DeletePlaybackStream(_) => {
                        let _ = write_command_message(&mut write_sock, seq, &Command::Error(PulseError::NoEntity), ver);
                    }
                    _ => {
                        let _ = write_command_message(&mut write_sock, seq, &Command::Reply, ver);
                    }
                }
            }
        });

        let mut sink = AudioPlaybackSink::start_with_opener(
            AudioPlaybackConfig { startup_timeout: Duration::from_secs(2), ..AudioPlaybackConfig::default() },
            move |max_dur, signal| {
                open_direct_pulseaudio_output_on_socket(pb_client, None, max_dur, signal, Duration::from_secs(2))
            },
        )
        .expect("direct PulseAudio playback failed to start against mock server");
        assert_eq!(sink.format().device_name.as_deref(), Some("Mock Speakers"));

        // Wait for the health monitor to observe server-side stream removal (`NoEntity`) and tear
        // down the sink cleanly while the server socket remains open.
        assert!(
            wait_until(Duration::from_secs(2), || !sink.is_running() && sink.last_error().is_some()),
            "playback sink did not detect server-side stream removal promptly"
        );
        let stop_started = Instant::now();
        sink.stop();
        assert!(
            stop_started.elapsed() < Duration::from_secs(1),
            "playback stop() hung after server-side stream removal"
        );
        pb_server_handle.join().unwrap();
        assert!(pb_eof.load(Ordering::Acquire), "PulseAudio playback teardown did not close reactor socket");
    }

    #[test]
    fn parse_proc_asound_pcm_extracts_capture_and_playback_entries_and_node_access() {
        let sample = "\
00-03: HDMI 0 : HDMI 0 : playback 1
01-00: USB Audio : USB Audio : playback 1 : capture 1
02-00: Mic Only : Mic Only : capture 1
";
        let inv = parse_proc_asound_pcm_with_access(sample, |p| {
            p == std::path::Path::new("/dev/snd/pcmC1D0c") || p == std::path::Path::new("/dev/snd/pcmC1D0p")
        });
        assert_eq!(inv.devices.len(), 4);
        assert_eq!(inv.devices.iter().filter(|d| d.is_input).count(), 2);
        assert_eq!(inv.devices.iter().filter(|d| !d.is_input).count(), 2);
        assert_eq!(inv.accessible_input_nodes, 1);
        assert_eq!(inv.accessible_output_nodes, 1);
        assert!(inv.devices.iter().any(|d| d.name == "USB Audio (01-00)" && d.is_input));
        assert!(inv.devices.iter().any(|d| d.name == "USB Audio (01-00)" && !d.is_input));
        assert!(inv.devices.iter().any(|d| d.name == "HDMI 0 (00-03)" && !d.is_input));
        assert!(inv.devices.iter().any(|d| d.name == "Mic Only (02-00)" && d.is_input));

        // Container case: /proc/asound/pcm visible, but /dev/snd nodes absent/inaccessible.
        let container_inv = parse_proc_asound_pcm_with_access(sample, |_| false);
        assert_eq!(container_inv.devices.len(), 4);
        assert_eq!(container_inv.accessible_input_nodes, 0);
        assert_eq!(container_inv.accessible_output_nodes, 0);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn snd_node_is_accessible_rejects_regular_files_and_non_alsa_char_devices() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "opendyv-snd-node-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let fake_pcm = dir.join("pcmC0D0p");
        std::fs::write(&fake_pcm, b"").unwrap();
        std::fs::set_permissions(&fake_pcm, std::fs::Permissions::from_mode(0o666)).unwrap();

        assert!(!snd_node_is_accessible(&fake_pcm), "regular placeholder file must not count as ALSA PCM device");
        assert!(
            !snd_node_is_accessible(std::path::Path::new("/dev/null")),
            "non-ALSA character device (/dev/null, major 1) must not count as ALSA PCM device"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn direct_pulseaudio_device_probe_runs_safely_inside_active_tokio_runtime() {
        use std::ffi::CString;
        use std::io::{BufReader, Read};
        use std::os::unix::net::UnixStream;

        use pulseaudio::protocol::{
            AuthReply, ChannelMap, ChannelPosition, Command, MAX_VERSION, SampleFormat as PaFormat, SampleSpec,
            SetClientNameReply, SinkInfo, SourceInfo, read_descriptor, write_reply_message,
        };

        let (client_sock, server_sock) = UnixStream::pair().unwrap();
        let sample_spec =
            SampleSpec { format: PaFormat::Float32Le, sample_rate: OPUS_SAMPLE_RATE, channels: OPUS_CHANNELS as u8 };
        let channel_map = ChannelMap::new([ChannelPosition::FrontLeft, ChannelPosition::FrontRight]);
        let server_handle = thread::spawn(move || {
            let mut write_sock = server_sock.try_clone().unwrap();
            let mut reader = BufReader::new(server_sock);
            let ver = MAX_VERSION;
            let source = SourceInfo {
                index: 1,
                name: CString::new("alsa_input.probe-mic").unwrap(),
                description: Some(CString::new("Probe Mic").unwrap()),
                sample_spec,
                channel_map,
                ..Default::default()
            };
            let sink = SinkInfo {
                index: 2,
                name: CString::new("alsa_output.probe-spk").unwrap(),
                description: Some(CString::new("Probe Speakers").unwrap()),
                sample_spec,
                channel_map,
                ..Default::default()
            };
            while let Ok(desc) = read_descriptor(&mut reader) {
                let mut payload = vec![0u8; desc.length as usize];
                if reader.read_exact(&mut payload).is_err() {
                    break;
                }
                let Ok((seq, cmd)) = Command::read_tag_prefixed(&mut std::io::Cursor::new(&payload), ver) else {
                    break;
                };
                match cmd {
                    Command::Auth(_) => {
                        let _ = write_reply_message(
                            &mut write_sock,
                            seq,
                            &AuthReply { version: ver, use_memfd: false, use_shm: false },
                            ver,
                        );
                    }
                    Command::SetClientName(_) => {
                        let _ = write_reply_message(&mut write_sock, seq, &SetClientNameReply { client_id: 1 }, ver);
                    }
                    Command::GetSourceInfo(_) => {
                        let _ = write_reply_message(&mut write_sock, seq, &source, ver);
                    }
                    Command::GetSinkInfo(_) => {
                        let _ = write_reply_message(&mut write_sock, seq, &sink, ver);
                    }
                    Command::GetSourceInfoList => {
                        let _ = write_reply_message(&mut write_sock, seq, &vec![source.clone()], ver);
                    }
                    Command::GetSinkInfoList => {
                        let _ = write_reply_message(&mut write_sock, seq, &vec![sink.clone()], ver);
                    }
                    _ => break,
                }
            }
        });

        // Calling synchronous direct PulseAudio probe from inside `#[tokio::test]` must not panic.
        let devices = probe_direct_pulseaudio_devices_on_socket(client_sock, None);
        server_handle.join().unwrap();
        assert_eq!(devices.len(), 2);
        assert!(devices.iter().any(|d| d.name == "Probe Mic" && d.is_input && d.is_default));
        assert!(devices.iter().any(|d| d.name == "Probe Speakers" && !d.is_input && d.is_default));
    }

    #[test]
    fn external_cancel_before_activation_prevents_capture_and_playback_activation() {
        // 1. Capture paused in Preparing right before `begin_activation()`.
        let cap_cancel = Arc::new(AtomicBool::new(false));
        let cap_activated = Arc::new(AtomicBool::new(false));
        let (cap_paused_tx, cap_paused_rx) = std_mpsc::channel::<()>();
        let (cap_resume_tx, cap_resume_rx) = std_mpsc::channel::<()>();
        let cap_cancel_for_start = Arc::clone(&cap_cancel);
        let cap_activated_for_opener = Arc::clone(&cap_activated);

        let cap_handle = thread::spawn(move || {
            AudioCaptureStream::start_with_opener_and_pipeline_cancellable(
                AudioCaptureConfig { startup_timeout: Duration::from_secs(5), ..Default::default() },
                Some(cap_cancel_for_start),
                move |signal| {
                    let _ = cap_paused_tx.send(());
                    let _ = cap_resume_rx.recv();
                    if signal.begin_activation() {
                        cap_activated_for_opener.store(true, Ordering::Release);
                    }
                    Err::<(AudioStreamFormat, ()), PlatformError>(PlatformError::Audio(
                        "audio input startup cancelled".into(),
                    ))
                },
                |format, _| AudioCapturePipeline::new(format.sample_rate, format.channels),
            )
        });

        cap_paused_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cap_cancel.store(true, Ordering::Release);
        let _ = cap_resume_tx.send(());
        let cap_err = match cap_handle.join().unwrap() {
            Ok(_) => panic!("expected capture startup to be cancelled"),
            Err(err) => err,
        };
        assert!(matches!(cap_err, PlatformError::Audio(ref msg) if msg.contains("cancelled")), "{cap_err:?}");
        assert!(!cap_activated.load(Ordering::Acquire), "capture must never activate after external cancel");

        // 2. Playback paused in Preparing right before `begin_activation()`.
        let play_cancel = Arc::new(AtomicBool::new(false));
        let play_activated = Arc::new(AtomicBool::new(false));
        let (play_paused_tx, play_paused_rx) = std_mpsc::channel::<()>();
        let (play_resume_tx, play_resume_rx) = std_mpsc::channel::<()>();
        let play_cancel_for_start = Arc::clone(&play_cancel);
        let play_activated_for_opener = Arc::clone(&play_activated);

        let play_handle = thread::spawn(move || {
            AudioPlaybackSink::start_with_opener_and_before_publish_cancellable(
                AudioPlaybackConfig { startup_timeout: Duration::from_secs(5), ..Default::default() },
                Some(play_cancel_for_start),
                move |_max_dur, signal| {
                    let _ = play_paused_tx.send(());
                    let _ = play_resume_rx.recv();
                    if signal.begin_activation() {
                        play_activated_for_opener.store(true, Ordering::Release);
                    }
                    Err::<(AudioStreamFormat, AudioPlaybackBuffer, ()), PlatformError>(PlatformError::Audio(
                        "audio output startup cancelled".into(),
                    ))
                },
                |_| {},
            )
        });

        play_paused_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        play_cancel.store(true, Ordering::Release);
        let _ = play_resume_tx.send(());
        let play_err = match play_handle.join().unwrap() {
            Ok(_) => panic!("expected playback startup to be cancelled"),
            Err(err) => err,
        };
        assert!(matches!(play_err, PlatformError::Audio(ref msg) if msg.contains("cancelled")), "{play_err:?}");
        assert!(!play_activated.load(Ordering::Acquire), "playback must never activate after external cancel");
    }

    #[test]
    fn external_clear_epoch_discards_mid_decode_packet_and_silences_drain_immediately() {
        let mut encoder = OpusAudioEncoder::new().unwrap();
        let mut tone = vec![0.0f32; OPUS_FRAME_INTERLEAVED_SAMPLES];
        for i in 0..OPUS_FRAME_SAMPLES_PER_CHANNEL {
            let s = (2.0 * PI * 440.0 * (i as f64) / (OPUS_SAMPLE_RATE as f64)).sin() as f32 * 0.5;
            tone[i * 2] = s;
            tone[i * 2 + 1] = s;
        }
        let packet = encoder.encode_frame(&tone).unwrap();

        let ext_epoch = Arc::new(AtomicU64::new(0));
        let buffer = AudioPlaybackBuffer::new_with_clear_epoch(
            OPUS_SAMPLE_RATE,
            OPUS_CHANNELS,
            Duration::from_secs(1),
            Some(Arc::clone(&ext_epoch)),
        )
        .unwrap();

        // 1. Advancing `external_clear_epoch` while a pre-clear packet is decoding prevents enqueue.
        let ext_for_hook = Arc::clone(&ext_epoch);
        let written = buffer
            .push_opus_with_epoch_hook(&packet.opus, (0, 0), move || {
                ext_for_hook.fetch_add(1, Ordering::AcqRel);
            })
            .unwrap();
        assert_eq!(written, 0, "mid-decode external clear must discard pre-clear samples before enqueue");
        assert_eq!(
            buffer.snapshot(),
            AudioPlaybackSnapshot { decode_successes: 1, stale_after_decode: 1, ..Default::default() }
        );
        assert_eq!(buffer.buffered_samples(), 0);
        let mut out = vec![1.0f32; 256];
        assert_eq!(buffer.drain_into_output(&mut out), 0);
        assert!(out.iter().all(|&s| s == 0.0), "output callback must receive silence");

        // 2. Post-clear packet at epoch 1 enqueues and drains normally; bumping epoch to 2
        //    immediately silences `drain_into_output` even before `clear()` is called.
        let written_epoch1 = buffer.push_opus_for_epoch(&packet.opus, 1).unwrap();
        assert!(written_epoch1 > 0);
        assert_eq!(buffer.buffered_samples(), written_epoch1);

        ext_epoch.fetch_add(1, Ordering::AcqRel);
        assert_eq!(buffer.buffered_samples(), 0);
        let mut out2 = vec![1.0f32; 256];
        assert_eq!(buffer.drain_into_output(&mut out2), 0);
        assert!(out2.iter().all(|&s| s == 0.0), "drain must silence immediately on external epoch advance");
        assert_eq!(buffer.snapshot().buffer_clears, 2);
        assert_eq!(buffer.snapshot().non_silent_samples, 0);
    }

    #[test]
    fn cancel_between_activation_permission_and_play_skips_play_and_suppresses_callbacks() {
        let cancel = Arc::new(AtomicBool::new(false));
        let signal = Arc::new(CaptureSignal::new_with_cancel(Some(Arc::clone(&cancel))));
        let play_called = Arc::new(AtomicBool::new(false));

        let sig_for_cancel = Arc::clone(&signal);
        let sig_for_begin = Arc::clone(&signal);
        let cancel_for_begin = Arc::clone(&cancel);
        let sig_for_revert = Arc::clone(&signal);
        let play_flag = Arc::clone(&play_called);

        let err = open_candidates_with_cancellation(
            "input",
            vec!["mic-0"],
            || sig_for_cancel.is_cancelled(),
            || {
                let allowed = sig_for_begin.begin_activation();
                // Simulate shutdown setting the external cancel flag right after `begin_activation()`
                // granted permission and before `play_stream()` runs.
                cancel_for_begin.store(true, Ordering::Release);
                allowed
            },
            || sig_for_revert.revert_activation_to_preparing(),
            |_, _| Ok(("meta", ())),
            |_| {
                play_flag.store(true, Ordering::Release);
                Ok(())
            },
        )
        .unwrap_err();

        assert!(matches!(err, PlatformError::Audio(ref msg) if msg.contains("cancelled")), "{err:?}");
        assert!(!play_called.load(Ordering::Acquire), "play_stream must not run after external cancel");

        // Even while `running` is still true, callbacks must not record or queue PCM once cancelled.
        assert!(signal.running.load(Ordering::Acquire));
        signal.push_callback_chunk(vec![0.5, -0.5, 0.25, -0.25]);
        assert!(!signal.first_callback.load(Ordering::Acquire));
        assert!(signal.queue.lock().unwrap().chunks.is_empty());
    }

    #[test]
    fn pulseaudio_handoff_revalidates_clear_epoch_after_scratch_drain() {
        let mut encoder = OpusAudioEncoder::new().unwrap();
        let mut tone = vec![0.0f32; OPUS_FRAME_INTERLEAVED_SAMPLES];
        for i in 0..OPUS_FRAME_SAMPLES_PER_CHANNEL {
            let s = (2.0 * PI * 440.0 * (i as f64) / (OPUS_SAMPLE_RATE as f64)).sin() as f32 * 0.5;
            tone[i * 2] = s;
            tone[i * 2 + 1] = s;
        }
        let packet1 = encoder.encode_frame(&tone).unwrap();
        let packet2 = encoder.encode_frame(&tone).unwrap();

        let ext_epoch = Arc::new(AtomicU64::new(0));
        let buffer = AudioPlaybackBuffer::new_with_clear_epoch(
            OPUS_SAMPLE_RATE,
            OPUS_CHANNELS,
            Duration::from_secs(1),
            Some(Arc::clone(&ext_epoch)),
        )
        .unwrap();
        assert!(buffer.push_opus_for_epoch(&packet1.opus, 0).unwrap() > 0);
        assert!(buffer.push_opus_for_epoch(&packet2.opus, 0).unwrap() > 0);

        let mut scratch = Vec::new();
        let mut backend_buf = vec![0xAAu8; 4096];
        let ext_hook = Arc::clone(&ext_epoch);
        let written = buffer.drain_into_f32le_bytes_with_hook(&mut scratch, &mut backend_buf, move || {
            ext_hook.fetch_add(1, Ordering::AcqRel);
        });
        assert_eq!(written, backend_buf.len());
        assert_eq!(buffer.snapshot().non_silent_samples, 0);
        assert_eq!(buffer.snapshot().silent_samples, (written / 4) as u64);
        assert_eq!(buffer.snapshot().output_callbacks, 1);
        // Confirm scratch actually drained non-silent audio before the clear arrived, while the
        // backend buffer was zeroed at handoff.
        assert!(scratch.iter().any(|&s| s.abs() > 0.05));
        assert!(
            backend_buf.iter().all(|&b| b == 0),
            "audio_clear between scratch drain and backend handoff must zero the output buffer"
        );
        buffer.push_pcm_48k_stereo(&[0.5, -0.5]).unwrap();
        let mut bytes = [0u8; 16];
        buffer.drain_into_f32le_bytes(&mut scratch, &mut bytes);
        assert_eq!(buffer.snapshot().output_callbacks, 2);
        assert_eq!(buffer.snapshot().non_silent_samples, 2);
        assert_eq!(buffer.snapshot().padding_samples, (written / 4 + 2) as u64);
    }

    #[test]
    fn cancel_after_play_queued_waits_for_stream_drop_and_suppresses_callbacks() {
        struct DropTracker(Arc<AtomicBool>);
        impl Drop for DropTracker {
            fn drop(&mut self) {
                self.0.store(true, Ordering::Release);
            }
        }

        let cancel = Arc::new(AtomicBool::new(false));
        let stream_dropped = Arc::new(AtomicBool::new(false));
        let (play_queued_tx, play_queued_rx) = std_mpsc::channel::<()>();

        let cancel_for_start = Arc::clone(&cancel);
        let dropped_for_opener = Arc::clone(&stream_dropped);
        let handle = thread::spawn(move || {
            AudioCaptureStream::start_with_opener_and_pipeline_cancellable(
                AudioCaptureConfig { startup_timeout: Duration::from_secs(5), ..Default::default() },
                Some(cancel_for_start),
                move |signal| {
                    let (meta, stream) = open_candidates_with_cancellation(
                        "input",
                        vec!["mic-0"],
                        || signal.is_cancelled(),
                        || signal.begin_activation(),
                        || signal.revert_activation_to_preparing(),
                        |_, _| {
                            Ok((
                                AudioStreamFormat {
                                    sample_rate: OPUS_SAMPLE_RATE,
                                    channels: OPUS_CHANNELS,
                                    device_name: Some("queued-mic".into()),
                                },
                                DropTracker(Arc::clone(&dropped_for_opener)),
                            ))
                        },
                        |_| {
                            let _ = play_queued_tx.send(());
                            Ok(())
                        },
                    )?;
                    let readiness_deadline = Instant::now() + Duration::from_secs(4);
                    if let Err(err) = signal.wait_for_first_callback(readiness_deadline) {
                        drop(stream);
                        return Err(err);
                    }
                    Ok((meta, stream))
                },
                |format, _| AudioCapturePipeline::new(format.sample_rate, format.channels),
            )
        });

        // Cancel right after `play_stream()` queued activation and before any backend callback fires.
        play_queued_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cancel.store(true, Ordering::Release);
        let err = match handle.join().unwrap() {
            Ok(_) => panic!("expected cancellation after play() queued"),
            Err(err) => err,
        };
        assert!(matches!(err, PlatformError::Audio(ref msg) if msg.contains("cancelled")), "{err:?}");
        assert!(
            stream_dropped.load(Ordering::Acquire),
            "start_cancellable must wait for in-flight native stream drop before returning"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn direct_pulseaudio_playback_pins_sink_rejects_mismatch_and_flushes_server_on_clear() {
        use std::ffi::CString;
        use std::io::{BufReader, Read};
        use std::os::unix::net::UnixStream;

        use pulseaudio::protocol::{
            AuthReply, ChannelMap, ChannelPosition, Command, CreatePlaybackStreamReply, MAX_VERSION, PlaybackLatency,
            Request, SampleFormat as PaFormat, SampleSpec, SetClientNameReply, SinkInfo, read_descriptor,
            write_command_message, write_reply_message,
        };

        let sample_spec =
            SampleSpec { format: PaFormat::Float32Le, sample_rate: OPUS_SAMPLE_RATE, channels: OPUS_CHANNELS as u8 };
        let channel_map = ChannelMap::new([ChannelPosition::FrontLeft, ChannelPosition::FrontRight]);

        let run_mock_pb_server = |server_sock: UnixStream, reply_sink_index: u32| {
            let saw_no_move = Arc::new(AtomicBool::new(false));
            let saw_uncork = Arc::new(AtomicBool::new(false));
            let (flush_tx, flush_rx) = std_mpsc::channel();
            let (queued_tx, queued_rx) = std_mpsc::channel();
            let (pcm_tx, pcm_rx) = std_mpsc::channel();
            let no_move_bg = Arc::clone(&saw_no_move);
            let uncork_bg = Arc::clone(&saw_uncork);
            let handle = thread::spawn(move || {
                let mut write_sock = server_sock.try_clone().unwrap();
                let mut reader = BufReader::new(server_sock);
                let ver = MAX_VERSION;
                let sink_info = SinkInfo {
                    index: 5,
                    name: CString::new("alsa_output.mock-headphones").unwrap(),
                    description: Some(CString::new("Mock Headphones").unwrap()),
                    sample_spec,
                    channel_map,
                    ..Default::default()
                };
                let mut pending_ack = None;
                let mut request_after_ack = false;
                let mut expect_pcm = false;
                let request = Command::Request(Request { channel: 0, length: 7680 });
                while let Ok(desc) = read_descriptor(&mut reader) {
                    if desc.channel != u32::MAX {
                        let mut pcm = vec![0u8; desc.length as usize];
                        if reader.read_exact(&mut pcm).is_err() {
                            break;
                        }
                        if let Some(seq) = pending_ack.take() {
                            pcm_tx.send(pcm).unwrap();
                            write_command_message(&mut write_sock, seq, &Command::Reply, ver).unwrap();
                            request_after_ack = true;
                        } else if expect_pcm {
                            pcm_tx.send(pcm).unwrap();
                            expect_pcm = false;
                        }
                        continue;
                    }
                    let mut payload = vec![0u8; desc.length as usize];
                    if reader.read_exact(&mut payload).is_err() {
                        break;
                    }
                    let Ok((seq, cmd)) = Command::read_tag_prefixed(&mut std::io::Cursor::new(&payload), ver) else {
                        break;
                    };
                    match cmd {
                        Command::Auth(_) => {
                            let _ = write_reply_message(
                                &mut write_sock,
                                seq,
                                &AuthReply { version: ver, use_memfd: false, use_shm: false },
                                ver,
                            );
                        }
                        Command::SetClientName(_) => {
                            let _ =
                                write_reply_message(&mut write_sock, seq, &SetClientNameReply { client_id: 2 }, ver);
                        }
                        Command::GetSinkInfo(_) => {
                            let _ = write_reply_message(&mut write_sock, seq, &sink_info, ver);
                        }
                        Command::CreatePlaybackStream(params) => {
                            no_move_bg.store(params.flags.no_move, Ordering::Release);
                            let reply = CreatePlaybackStreamReply {
                                channel: 0,
                                stream_index: 12,
                                requested_bytes: 7680,
                                buffer_attr: params.buffer_attr,
                                sample_spec,
                                channel_map,
                                sink_index: reply_sink_index,
                                sink_name: Some(sink_info.name.clone()),
                                ..Default::default()
                            };
                            let _ = write_reply_message(&mut write_sock, seq, &reply, ver);
                        }
                        Command::CorkPlaybackStream(_) => {
                            uncork_bg.store(true, Ordering::Release);
                            let _ = write_command_message(&mut write_sock, seq, &Command::Reply, ver);
                            let _ = write_command_message(&mut write_sock, u32::MAX, &request, ver);
                        }
                        Command::GetPlaybackLatency(_) => {
                            let latency = PlaybackLatency {
                                sink_usec: 0,
                                source_usec: 0,
                                playing: true,
                                local_time: std::time::UNIX_EPOCH,
                                remote_time: std::time::UNIX_EPOCH,
                                write_offset: 0,
                                read_offset: 0,
                                underrun_for: 0,
                                playing_for: 0,
                            };
                            let _ = write_reply_message(&mut write_sock, seq, &latency, ver);
                            if request_after_ack {
                                request_after_ack = false;
                                expect_pcm = true;
                                write_command_message(&mut write_sock, u32::MAX, &request, ver).unwrap();
                            }
                        }
                        Command::FlushPlaybackStream(_) => {
                            if flush_tx.send(()).is_err() || queued_rx.recv_timeout(Duration::from_secs(2)).is_err() {
                                break;
                            }
                            pending_ack = Some(seq);
                            write_command_message(&mut write_sock, u32::MAX, &request, ver).unwrap();
                        }
                        _ => {
                            let _ = write_command_message(&mut write_sock, seq, &Command::Reply, ver);
                        }
                    }
                }
            });
            (handle, saw_no_move, saw_uncork, (flush_rx, queued_tx, pcm_rx))
        };

        // 1. Mismatched attached sink index is rejected before uncorking.
        let (bad_client, bad_server) = UnixStream::pair().unwrap();
        let (bad_handle, bad_no_move, bad_uncork, _) = run_mock_pb_server(bad_server, 99);
        let mismatch_err = match AudioPlaybackSink::start_with_opener(
            AudioPlaybackConfig { startup_timeout: Duration::from_secs(2), ..Default::default() },
            move |max_dur, signal| {
                open_direct_pulseaudio_output_on_socket(bad_client, None, max_dur, signal, Duration::from_secs(2))
            },
        ) {
            Ok(_) => panic!("expected sink mismatch rejection"),
            Err(err) => err,
        };
        bad_handle.join().unwrap();
        assert!(bad_no_move.load(Ordering::Acquire), "CreatePlaybackStream must set no_move=true");
        assert!(!bad_uncork.load(Ordering::Acquire), "mismatched playback sink must never be uncorked");
        assert!(matches!(mismatch_err, PlatformError::AudioUnavailable(_)), "{mismatch_err:?}");

        // 2. Verified sink starts cleanly with `no_move=true` and sends `FlushPlaybackStream` on `clear()`.
        let (ok_client, ok_server) = UnixStream::pair().unwrap();
        let (ok_handle, ok_no_move, _, (flush_rx, queued_tx, pcm_rx)) = run_mock_pb_server(ok_server, 5);
        let external = Arc::new(AtomicU64::new(0));
        let mut sink = AudioPlaybackSink::start_with_opener(
            AudioPlaybackConfig {
                startup_timeout: Duration::from_secs(2),
                external_clear_epoch: Some(Arc::clone(&external)),
                ..Default::default()
            },
            move |max_dur, signal| {
                open_direct_pulseaudio_output_on_socket(ok_client, None, max_dur, signal, Duration::from_secs(2))
            },
        )
        .expect("verified PulseAudio playback sink failed to start");
        assert!(ok_no_move.load(Ordering::Acquire));
        for local in [true, false] {
            if local {
                sink.clear();
            } else {
                external.fetch_add(1, Ordering::AcqRel);
            }
            flush_rx.recv_timeout(Duration::from_secs(2)).expect("missing server flush");
            sink.push_pcm_48k_stereo(&[0.5; 1920]).unwrap();
            sink.notify_external_clear();
            queued_tx.send(()).unwrap();
            let before = pcm_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let after = pcm_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(before.iter().all(|&byte| byte == 0));
            assert_eq!(&after[..4], &0.5f32.to_le_bytes());
            assert!(flush_rx.try_recv().is_err(), "duplicate server flush");
        }
        sink.stop();
        ok_handle.join().unwrap();
    }
}
