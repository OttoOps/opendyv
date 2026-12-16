use super::*;
use opendyv_platform::{AudioStreamFormat, OPUS_FRAME_DURATION, OPUS_FRAME_INTERLEAVED_SAMPLES};
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(10);

struct Loopback {
    server: MockServer,
    peer: MockPeer,
    session: SkydiveSession,
    audio: SessionAudio,
    summary: PlaybackResult,
    output: FakeAudioPlaybackSpy,
}

impl Loopback {
    async fn open(error: Option<PlatformError>) -> Self {
        let (server, peer, mut session) = connect_mock_lab(MockPeer::new()).await;
        let (sink, output) = FakeAudioPlayback::with_clear_epoch(Some(session.audio_clear_epoch_atomic()));
        let summary = PlaybackResult::default();
        let mut audio = start_session_audio_with::<FakeAudioCapture, _, _, _>(
            false,
            true,
            session.take_audio_receiver(),
            session.audio_clear_watcher(),
            Some(summary.clone()),
            |_| unreachable!(),
            move |_| match error {
                Some(err) => Err(err),
                None => Ok((sink, AudioStreamFormat { sample_rate: 48_000, channels: 2, device_name: None })),
            },
        );
        assert!(matches!(timeout(WAIT, audio.next_activity()).await.unwrap(), AudioActivity::Idle));
        Self { server, peer, session, audio, summary, output }
    }

    async fn queue_frame(&mut self, amplitude: f32) {
        self.peer.send_opus_tone(660.0, amplitude, 1).await.unwrap();
        timeout(WAIT, self.output.pushed_rx.changed()).await.unwrap().unwrap();
    }

    async fn finish(self, expected: &str) -> String {
        self.audio.stop_and_join().await;
        self.session.close().await.unwrap();
        let line = self.summary.get().unwrap().line(false, self.session.inbound_audio_snapshot());
        self.peer.shutdown().await;
        self.server.shutdown().await;
        assert!(line.starts_with(&format!("inbound_audio outcome={expected} ")), "{line}");
        assert_eq!(line.lines().count(), 1);
        assert!(!line.contains("synthetic"));
        line
    }
}

#[tokio::test]
async fn output_distinguishes_tone_silence_and_padding_without_media() {
    for (amplitude, outcome) in [(Some(0.4), "non-silent"), (Some(0.0), "decoded-silence"), (None, "absent")] {
        let mut lab = Loopback::open(None).await;
        let mut samples = [0.0f32; OPUS_FRAME_INTERLEAVED_SAMPLES];
        assert_eq!(lab.output.buffer.drain_into_output(&mut samples), 0);
        if let Some(amplitude) = amplitude {
            lab.queue_frame(amplitude).await;
            assert_eq!(lab.output.buffer.drain_into_output(&mut samples), samples.len());
        }
        let non_silent = samples.iter().filter(|s| s.abs() >= 1.0 / 32768.0).count();
        assert_eq!(non_silent > 0, outcome == "non-silent");
        let line = lab.finish(outcome).await;
        assert!(line.contains("sink=running recv=true") && line.contains("buffer_clears=0"), "{line}");
        let frames = usize::from(amplitude.is_some());
        assert!(line.contains(&format!("tracks={frames} rtp={frames} ")), "{line}");
        assert!(line.contains(&format!("decode_successes={frames} decode_failures=0")), "{line}");
        assert!(line.ends_with(&format!("padding_samples=1920 non_silent_samples={non_silent}")), "{line}");
    }
}

#[tokio::test]
async fn corrupt_opus_counts_each_failure_without_packet_logs() {
    let (_guard, logs) = capture_logs();
    let lab = Loopback::open(None).await;
    for _ in 0..3 {
        lab.peer.send_audio_frame(vec![0x03, 0x00], OPUS_FRAME_DURATION).await.unwrap();
    }
    timeout(WAIT, async {
        while lab.output.buffer.snapshot().decode_failures < 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let line = lab.finish("decode-failure").await;
    assert!(!logs().contains("undecodable inbound Opus"));
    assert!(line.contains("tracks=1 rtp=3") && line.contains("decode_successes=0 decode_failures=3"), "{line}");
}

#[tokio::test]
async fn remote_clear_discards_queued_audio_before_output() {
    let mut lab = Loopback::open(None).await;
    lab.queue_frame(0.4).await;
    lab.peer.act(vec![PeerAction::audio_clear()]).await.unwrap();
    timeout(WAIT, lab.output.clear_rx.changed()).await.unwrap().unwrap();
    assert_eq!(lab.output.buffer.drain_into_output(&mut [0.0f32; 128]), 0);
    let line = lab.finish("cleared").await;
    assert!(
        line.contains(" clears=1 ") && line.contains("decode_successes=1 ") && line.ends_with("non_silent_samples=0"),
        "{line}"
    );
}

#[tokio::test]
async fn queue_overflow_and_clear_are_counted_separately() {
    let (server, peer, mut session) = connect_mock_lab(MockPeer::new()).await;
    let (sink, _output) = FakeAudioPlayback::with_clear_epoch(Some(session.audio_clear_epoch_atomic()));
    let summary = PlaybackResult::default();
    timeout(WAIT, async {
        let mut sent = 0;
        while session.inbound_audio_snapshot().channel_queue_drops == 0 {
            peer.send_opus_tone(660.0, 0.4, 8).await.unwrap();
            sent += 8;
            while session.inbound_audio_snapshot().rtp_packets < sent {
                tokio::task::yield_now().await;
            }
        }
        peer.act(vec![PeerAction::audio_clear()]).await.unwrap();
        while session.audio_clear_epoch() == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    let handle = AudioPlaybackHandle::spawn(
        sink,
        session.take_audio_receiver().unwrap(),
        session.audio_clear_watcher(),
        Some(summary.clone()),
    );
    timeout(WAIT, async {
        while session.inbound_audio_snapshot().receiver_clear_discards == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    handle.stop_and_join().await;
    session.close().await.unwrap();
    let line = summary.get().unwrap().line(false, session.inbound_audio_snapshot());
    assert!(
        line.contains("outcome=dropped")
            && line.contains("dropped=true")
            && !line.contains("channel_queue_drops=0 ")
            && !line.contains("receiver_clear_discards=0 "),
        "{line}"
    );
    peer.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn remote_rtp_still_counts_if_output_cannot_start() {
    for (error, outcome) in [
        (PlatformError::AudioUnavailable("synthetic device".into()), "unavailable"),
        (PlatformError::Audio("synthetic device".into()), "failed"),
    ] {
        let lab = Loopback::open(Some(error)).await;
        lab.peer.send_opus_tone(660.0, 0.4, 1).await.unwrap();
        timeout(WAIT, async {
            while lab.session.inbound_audio_snapshot().rtp_packets == 0 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        let line = lab.finish(outcome).await;
        assert!(line.contains("tracks=1 rtp=1") && line.contains("decode_successes=0 decode_failures=0"), "{line}");
    }
}

#[tokio::test]
async fn runtime_failure_preserves_stats_before_stop() {
    let mut lab = Loopback::open(None).await;
    lab.queue_frame(0.4).await;
    *lab.output.last_error.lock().unwrap() = Some("synthetic disconnect".into());
    lab.output.running.store(false, Ordering::Release);
    lab.peer.send_opus_tone(660.0, 0.4, 1).await.unwrap();
    timeout(WAIT, lab.output.stop_rx.changed()).await.unwrap().unwrap();
    let line = lab.finish("failed").await;
    assert!(
        line.contains("rtp=2") && line.contains("decode_successes=1 ") && line.contains("queued_samples=1920"),
        "{line}"
    );
}

#[tokio::test]
async fn no_callback_progress_with_queued_audio_is_a_stall() {
    let mut lab = Loopback::open(None).await;
    lab.queue_frame(0.4).await;
    lab.output.buffer.drain_into_output(&mut [0.0f32; 64]);
    tokio::time::pause();
    for _ in 0..4 {
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
    tokio::time::resume();
    let line = lab.finish("stalled").await;
    assert!(line.contains("sink=stalled") && line.contains("queued_samples=1856 callbacks=1"), "{line}");
    assert!(line.contains("stall_observed=true"), "{line}");
}

#[test]
fn no_receive_direction_is_distinct_from_no_rtp() {
    let line = PlaybackReport::default().line(false, Default::default());
    assert!(line.contains("outcome=not-negotiated sink=off recv=false"), "{line}");
}

#[tokio::test]
async fn callbacks_and_clear_reset_stall_detection() {
    let inbound = opendyv_transceiver::InboundAudioSnapshot {
        negotiated: opendyv_transceiver::NegotiatedAudio { send: false, recv: true },
        rtp_packets: 1,
        ..Default::default()
    };
    tokio::time::pause();
    for clear in [false, true] {
        let (sink, spy) = FakeAudioPlayback::new();
        let mut progress = CallbackProgress::default();
        spy.buffer.push_pcm_48k_stereo(&[0.5; 256]).unwrap();
        let first = progress.sample(&sink, 0, 0).line(false, inbound);
        assert!(first.contains("sink=running") && first.contains("stall_observed=false"), "{first}");
        tokio::time::advance(Duration::from_secs(3)).await;
        progress.sample(&sink, 0, 0);
        if clear {
            sink.clear();
            spy.buffer.push_pcm_48k_stereo(&[0.5; 256]).unwrap();
        } else {
            spy.buffer.drain_into_output(&mut [0.0f32; 32]);
        }
        let line = progress.sample(&sink, u64::from(clear), 1).line(false, inbound);
        assert!(line.contains("sink=running") && line.contains("runner_clear_discards=1 "), "{line}");
        assert!(line.contains("stall_observed=true"), "{line}");
    }
}

#[tokio::test]
async fn disconnect_while_opening_output_is_interrupted() {
    let (server, peer, mut session) = connect_mock_lab(MockPeer::new()).await;
    let summary = PlaybackResult::default();
    let (started, opening) = oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let mut audio = start_session_audio_with::<FakeAudioCapture, FakeAudioPlayback, _, _>(
        false,
        true,
        session.take_audio_receiver(),
        session.audio_clear_watcher(),
        Some(summary.clone()),
        |_| unreachable!(),
        move |cancel| {
            started.send(()).unwrap();
            wait.recv_timeout(WAIT).unwrap();
            assert!(cancel.load(Ordering::Acquire));
            Err(PlatformError::Audio("audio output startup cancelled".into()))
        },
    );
    timeout(WAIT, opening).await.unwrap().unwrap();
    audio.signal_stop();
    release.send(()).unwrap();
    audio.stop_and_join().await;
    session.close().await.unwrap();
    let line = summary.get().copied().unwrap_or_default().line(false, session.inbound_audio_snapshot());
    assert!(line.contains("sink=interrupted"), "{line}");
    peer.shutdown().await;
    server.shutdown().await;
}
