use std::sync::{Arc, OnceLock};
use std::time::Duration;

use opendyv_platform::{AudioPlaybackSinkSnapshot, AudioPlaybackSinkState};
use opendyv_transceiver::InboundAudioSnapshot;
use tokio::time::Instant;

use super::AudioPlaybackControl;

pub(super) type PlaybackResult = Arc<OnceLock<PlaybackReport>>;

#[derive(Clone, Copy, Default)]
pub(super) struct PlaybackReport {
    sink: Option<AudioPlaybackSinkSnapshot>,
    runner_clear_discards: u64,
    queued: usize,
    stalled: bool,
    stall_observed: bool,
}

#[derive(Default)]
pub(super) struct CallbackProgress {
    waiting: Option<(u64, u64, Instant)>,
    stall_observed: bool,
}

impl CallbackProgress {
    pub fn sample(&mut self, sink: &impl AudioPlaybackControl, epoch: u64, discards: u64) -> PlaybackReport {
        self.record(sink.snapshot(), sink.buffered_samples(), epoch, discards, Instant::now())
    }

    pub fn record(
        &mut self,
        snapshot: AudioPlaybackSinkSnapshot,
        queued: usize,
        epoch: u64,
        discards: u64,
        now: Instant,
    ) -> PlaybackReport {
        let callbacks = snapshot.playback.output_callbacks;
        let stalled = match self.waiting {
            _ if queued == 0 || snapshot.state != AudioPlaybackSinkState::Running => {
                self.waiting = None;
                false
            }
            Some((last, clear, since)) if last == callbacks && clear == epoch => {
                now.duration_since(since) >= Duration::from_secs(2)
            }
            _ => {
                self.waiting = Some((callbacks, epoch, now));
                false
            }
        };
        self.stall_observed |= stalled;
        PlaybackReport {
            sink: Some(snapshot),
            runner_clear_discards: discards,
            queued,
            stalled,
            stall_observed: self.stall_observed,
        }
    }
}

impl PlaybackReport {
    pub fn from_start_error(error: &opendyv_platform::PlatformError) -> Self {
        Self { sink: Some(AudioPlaybackSinkSnapshot::from_start_error(error)), ..Self::default() }
    }

    pub fn line(&self, disabled: bool, inbound: InboundAudioSnapshot) -> String {
        let playback = self.sink.map(|s| s.playback).unwrap_or_default();
        let sink = match self.sink.map(|s| s.state) {
            None if disabled || !inbound.negotiated.recv => "off",
            None => "interrupted",
            Some(AudioPlaybackSinkState::Unavailable) => "unavailable",
            Some(AudioPlaybackSinkState::Failed) => "failed",
            Some(AudioPlaybackSinkState::Stopped) => "stopped",
            Some(AudioPlaybackSinkState::Running) if self.stalled => "stalled",
            Some(AudioPlaybackSinkState::Running) => "running",
        };
        let dropped = inbound.unsupported_codec_drops > 0
            || inbound.oversized_drops > 0
            || inbound.depacketization_failures > 0
            || inbound.pending_queue_drops > 0
            || inbound.channel_queue_drops > 0
            || playback.overflow_samples > 0;
        let outcome = if disabled {
            "disabled"
        } else if !inbound.negotiated.recv {
            "not-negotiated"
        } else if inbound.rtp_packets == 0 {
            "absent"
        } else if sink != "running" {
            sink
        } else if playback.non_silent_samples > 0 {
            "non-silent"
        } else if playback.silent_samples > playback.padding_samples {
            "decoded-silence"
        } else if self.queued > 0 {
            "queued"
        } else if playback.decode_failures > 0 {
            "decode-failure"
        } else if dropped {
            "dropped"
        } else if inbound.track_clear_discards > 0
            || inbound.receiver_clear_discards > 0
            || self.runner_clear_discards > 0
            || playback.stale_decode_skips > 0
            || playback.stale_after_decode > 0
            || (inbound.clears > 0 && playback.decode_successes > 0)
        {
            "cleared"
        } else {
            "undelivered"
        };
        let recv = inbound.negotiated.recv;
        let tracks = inbound.remote_audio_tracks;
        let rtp = inbound.rtp_packets;
        let codec_drops = inbound.unsupported_codec_drops;
        let runner_clear_discards = self.runner_clear_discards;
        let queued_samples = self.queued;
        let stall_observed = self.stall_observed;
        let callbacks = playback.output_callbacks;
        let InboundAudioSnapshot {
            oversized_drops,
            depacketization_failures,
            pending_queue_drops,
            channel_queue_drops,
            clears,
            track_clear_discards,
            receiver_clear_discards,
            ..
        } = inbound;
        let opendyv_platform::AudioPlaybackSnapshot {
            stale_decode_skips,
            stale_after_decode,
            decode_successes,
            decode_failures,
            buffer_clears,
            overflow_samples,
            silent_samples,
            padding_samples,
            non_silent_samples,
            ..
        } = playback;
        format!(
            "inbound_audio outcome={outcome} sink={sink} recv={recv} tracks={tracks} rtp={rtp} dropped={dropped} \
             codec_drops={codec_drops} oversized_drops={oversized_drops} depacketization_failures={depacketization_failures} \
             pending_queue_drops={pending_queue_drops} channel_queue_drops={channel_queue_drops} clears={clears} \
             track_clear_discards={track_clear_discards} receiver_clear_discards={receiver_clear_discards} \
             runner_clear_discards={runner_clear_discards} stale_decode_skips={stale_decode_skips} \
             stale_after_decode={stale_after_decode} decode_successes={decode_successes} decode_failures={decode_failures} \
             buffer_clears={buffer_clears} overflow_samples={overflow_samples} queued_samples={queued_samples} \
             callbacks={callbacks} stall_observed={stall_observed} silent_samples={silent_samples} \
             padding_samples={padding_samples} non_silent_samples={non_silent_samples}"
        )
    }
}
