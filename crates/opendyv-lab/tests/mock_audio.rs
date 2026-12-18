use std::sync::Arc;
use std::time::Duration;

use opendyv_auth::{AuthSource, Credentials};
use opendyv_lab::mock::{
    AudioObservation, MOCK_OPUS_CHANNELS, MOCK_OPUS_FRAME_DURATION, MOCK_OPUS_FRAME_SAMPLES_PER_CHANNEL,
    MOCK_OPUS_SAMPLE_RATE, MockConfig, MockPeer, MockServer, PeerAction, PeerObservation, encode_synthetic_opus_tone,
};
use opendyv_platform::{AudioCapturePipeline, OPUS_FRAME_SAMPLES_PER_CHANNEL, OPUS_SAMPLE_RATE};
use opendyv_protocol::{ClientEvent, ServerEvent};
use opendyv_transceiver::{PeerConfig, SessionConfig, SkydiveSession};
use opus_pure::OpusDecoder;

const WAIT: Duration = Duration::from_secs(15);

fn creds() -> Credentials {
    Credentials {
        access_token: "synthetic-audio-token".into(),
        account_id: Some("acct-synthetic".into()),
        source: AuthSource::EnvVar,
    }
}

fn session_config(signaling_url: String, enable_audio: bool) -> SessionConfig {
    SessionConfig {
        signaling_url: Some(signaling_url),
        enable_audio,
        peer: PeerConfig { ice_servers: vec![], loopback_only: true, ..PeerConfig::default() },
        session_created_timeout: WAIT,
        ..SessionConfig::default()
    }
}

fn first_audio(observation: &PeerObservation) -> Option<&AudioObservation> {
    observation.audio.first()
}

#[tokio::test]
async fn capture_levels_and_local_writes_match_decoded_silence_and_mono_tone() {
    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..MockConfig::default() }).await.unwrap();
    let session = SkydiveSession::connect(&creds(), session_config(server.signaling_url(), true)).await.unwrap();
    let mut pipeline = AudioCapturePipeline::new(OPUS_SAMPLE_RATE, 1).unwrap();
    let initial = session.audio_send_diagnostics();
    assert!(initial.enabled && initial.negotiated.send);
    assert_eq!(initial.successful_writes, 0);
    assert!(peer.observation().audio.is_empty());

    for amplitude in [0.0_f32, 0.5] {
        let mono: Vec<_> = (0..OPUS_FRAME_SAMPLES_PER_CHANNEL * 8)
            .map(|i| amplitude * (std::f32::consts::TAU * 500.0 * i as f32 / OPUS_SAMPLE_RATE as f32).sin())
            .collect();
        for chunk in mono.chunks(295) {
            for frame in pipeline.push_interleaved_f32(chunk).unwrap() {
                session
                    .push_audio_frame_with_gap(frame.opus, frame.duration, frame.prev_dropped_packets)
                    .await
                    .unwrap();
            }
        }
        let input = pipeline.diagnostics();
        let send = session.audio_send_diagnostics();
        let total = if amplitude == 0.0 { 8 } else { 16 };
        assert_eq!((input.captured_frames, input.silent_frames, input.non_silent_frames), (total, 8, total - 8));
        assert_eq!((input.encoded_packets, input.encode_failures), (total, 0));
        assert_eq!(send.successful_writes, input.encoded_packets);
        assert_eq!(send.canceled_writes, 0);
        assert_eq!((send.disabled_sends, send.unaccepted_sends, send.write_failures), (0, 0, 0));
        let seen = peer
            .wait_until(WAIT, |o| first_audio(o).is_some_and(|a| a.frames + a.error_count >= total as usize))
            .await
            .unwrap_or_else(|err| panic!("{err}: {:?}", peer.observation().audio));
        let decoded = first_audio(&seen).unwrap();
        assert_eq!((decoded.error_count, decoded.dropped_packets), (0, 0));
        assert_eq!(decoded.frames as u64, send.successful_writes);
        assert_eq!(decoded.rtp_packets, decoded.frames);
        assert_eq!(decoded.decoded_samples_per_channel, decoded.frames * OPUS_FRAME_SAMPLES_PER_CHANNEL);
        let peak = input.last_peak.unwrap();
        let rms = input.last_rms.unwrap();
        assert!((peak - amplitude).abs() < 0.0001);
        assert!((rms - amplitude / 2.0_f32.sqrt()).abs() < 0.0001);
        let tolerance = if amplitude == 0.0 { 0.001 } else { 0.06 };
        assert!((decoded.last_peak_amplitude.unwrap() - peak).abs() < tolerance, "{decoded:?}");
        assert!((decoded.last_rms.unwrap() - rms).abs() < tolerance, "{decoded:?}");
    }

    assert!(session.push_audio_frame(bytes::Bytes::new(), MOCK_OPUS_FRAME_DURATION).await.is_err());
    assert_eq!(session.audio_send_diagnostics().write_failures, 1);
    session.close().await.unwrap();
    let valid = encode_synthetic_opus_tone(440.0, 0.5, 1).unwrap().pop().unwrap();
    assert!(session.push_audio_frame(valid, MOCK_OPUS_FRAME_DURATION).await.is_err());
    let final_stats = session.audio_send_diagnostics();
    assert_eq!((final_stats.successful_writes, final_stats.write_failures), (16, 2));
    let seen = peer.wait_until(WAIT, |o| first_audio(o).is_some_and(|a| a.closed)).await.unwrap();
    assert_eq!(first_audio(&seen).unwrap().frames, 16);
    peer.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn outbound_and_inbound_opus_frames_round_trip_through_mock_peer() {
    let client_frames = encode_synthetic_opus_tone(440.0, 0.5, 8).unwrap();
    let server_frames = encode_synthetic_opus_tone(880.0, 0.4, 6).unwrap();

    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..MockConfig::default() }).await.unwrap();
    let mut session = SkydiveSession::connect(&creds(), session_config(server.signaling_url(), true)).await.unwrap();
    assert!(session.audio_enabled());
    let mut inbound_audio = session.take_audio_receiver().expect("audio receiver should be present");
    assert!(session.take_audio_receiver().is_none());

    let seen = peer.wait_until(WAIT, |o| o.channel_opened && o.answered == 1).await.unwrap();
    assert_eq!(seen.offered_audio, vec![true]);

    // 1. Client -> MockPeer outbound Opus delivery.
    for (idx, opus) in client_frames.iter().enumerate() {
        session.push_audio_frame(opus.clone(), MOCK_OPUS_FRAME_DURATION).await.unwrap();
        peer.wait_until(WAIT, |o| first_audio(o).is_some_and(|a| a.frames + a.error_count > idx))
            .await
            .unwrap_or_else(|err| panic!("{err} after outbound audio frame {idx}: {:?}", peer.observation().audio));
    }

    let seen = peer.observation();
    assert_eq!(seen.audio.len(), 1, "{:?}", seen.audio);
    let audio = first_audio(&seen).unwrap();
    assert!(audio.errors.is_empty(), "{:?}", audio.errors);
    assert_eq!(audio.connection, 0);
    assert!(audio.mime_type.eq_ignore_ascii_case("audio/opus"), "{}", audio.mime_type);
    assert_eq!(audio.frames, client_frames.len());
    assert_eq!(audio.decoded_samples_per_channel, client_frames.len() * MOCK_OPUS_FRAME_SAMPLES_PER_CHANNEL);
    assert!(
        audio.last_peak_amplitude.is_some_and(|peak| peak > 0.25),
        "expected audible decoded sine peak, got {:?}",
        audio.last_peak_amplitude
    );
    assert!(audio.last_rms.is_some_and(|rms| rms > 0.15), "expected audible RMS, got {:?}", audio.last_rms);

    // 2. MockPeer -> Client inbound Opus delivery.
    let mut decoder = OpusDecoder::new(MOCK_OPUS_SAMPLE_RATE as i32, MOCK_OPUS_CHANNELS).unwrap();
    let mut pcm_buf = vec![0.0f32; 5_760 * MOCK_OPUS_CHANNELS];
    for expected in &server_frames {
        peer.send_audio_frame(expected.clone(), MOCK_OPUS_FRAME_DURATION).await.unwrap();
        let received = tokio::time::timeout(WAIT, inbound_audio.recv())
            .await
            .expect("timed out waiting for inbound Opus frame from MockPeer")
            .expect("inbound audio receiver closed unexpectedly");
        assert_eq!(&received.opus, expected);
        let decoded_samples = decoder.decode(&received.opus, 5_760, &mut pcm_buf).unwrap();
        assert_eq!(decoded_samples, MOCK_OPUS_FRAME_SAMPLES_PER_CHANNEL);
    }

    // 3. Deterministic teardown closes the observed audio track cleanly.
    session.close().await.unwrap();
    let seen = peer.wait_until(WAIT, |o| o.channel_closed && first_audio(o).is_some_and(|a| a.closed)).await.unwrap();
    assert!(first_audio(&seen).unwrap().errors.is_empty(), "{:?}", seen.audio);
    assert!(tokio::time::timeout(WAIT, inbound_audio.recv()).await.unwrap().is_none());

    peer.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn no_audio_session_negotiates_without_audio_track() {
    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..MockConfig::default() }).await.unwrap();
    let mut session = SkydiveSession::connect(&creds(), session_config(server.signaling_url(), false)).await.unwrap();

    assert!(!session.audio_enabled());
    assert!(session.take_audio_receiver().is_none());

    let seen = peer.wait_until(WAIT, |o| o.channel_opened && o.answered == 1).await.unwrap();
    assert_eq!(seen.offered_audio, vec![false]);
    assert!(seen.audio.is_empty(), "expected no inbound audio track: {:?}", seen.audio);

    let frame = encode_synthetic_opus_tone(440.0, 0.3, 1).unwrap().pop().unwrap();
    session.push_audio_frame(frame.clone(), MOCK_OPUS_FRAME_DURATION).await.unwrap();
    let send = session.audio_send_diagnostics();
    assert!(!send.enabled && !send.negotiated.send);
    assert_eq!((send.disabled_sends, send.unaccepted_sends, send.successful_writes, send.write_failures), (1, 0, 0, 0));
    let err = peer
        .send_audio_frame(frame, MOCK_OPUS_FRAME_DURATION)
        .await
        .expect_err("sending audio on a --no-audio connection must fail");
    assert!(err.to_string().contains("without audio"), "{err}");

    session.send_text("headless text prompt").await.unwrap();
    let received = peer.wait_for_received(1, WAIT).await.unwrap();
    assert!(matches!(received, ClientEvent::InputTextAppend { text, .. } if text == "headless text prompt"));

    session.close().await.unwrap();
    assert!(peer.observation().audio.is_empty());
    assert_eq!(session.audio_send_diagnostics(), send);
    assert!(session.push_audio_frame(bytes::Bytes::from_static(&[0xf8]), MOCK_OPUS_FRAME_DURATION).await.is_err());
    let closed = session.audio_send_diagnostics();
    assert_eq!((closed.disabled_sends, closed.write_failures, closed.canceled_writes), (1, 1, 0));
    peer.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn server_and_client_audio_clear_advance_epoch_and_filter_pre_clear_packets() {
    let frames = encode_synthetic_opus_tone(520.0, 0.4, 6).unwrap();

    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..MockConfig::default() }).await.unwrap();
    let mut session = SkydiveSession::connect(&creds(), session_config(server.signaling_url(), true)).await.unwrap();
    let mut inbound_audio = session.take_audio_receiver().unwrap();
    let mut clear_watcher = session.audio_clear_watcher();
    assert_eq!(*clear_watcher.borrow(), 0);

    peer.wait_until(WAIT, |o| o.channel_opened).await.unwrap();

    // Queue pre-clear frames without reading them yet, then send server audio_clear.
    peer.send_audio_frame(frames[0].clone(), MOCK_OPUS_FRAME_DURATION).await.unwrap();
    peer.send_audio_frame(frames[1].clone(), MOCK_OPUS_FRAME_DURATION).await.unwrap();
    let first = tokio::time::timeout(WAIT, inbound_audio.recv()).await.unwrap().unwrap();
    assert_eq!(first.clear_epoch, 0);

    // Server issues audio_clear -> epoch advances to 1.
    peer.act(vec![PeerAction::audio_clear()]).await.unwrap();
    tokio::time::timeout(WAIT, clear_watcher.wait_for(|&e| e >= 1)).await.unwrap().unwrap();
    let ev = tokio::time::timeout(WAIT, session.next_event()).await.unwrap().unwrap();
    assert!(matches!(ev, ServerEvent::AudioClear {}), "{ev:?}");
    inbound_audio.advance_min_clear_epoch(session.audio_clear_epoch());

    // Wait briefly so the reader task observes the new epoch before the post-clear packet arrives.
    tokio::time::sleep(Duration::from_millis(25)).await;
    peer.send_audio_frame(frames[2].clone(), MOCK_OPUS_FRAME_DURATION).await.unwrap();
    let after_server_clear = tokio::time::timeout(WAIT, inbound_audio.recv()).await.unwrap().unwrap();
    assert_eq!(after_server_clear.opus, frames[2]);
    assert!(after_server_clear.clear_epoch >= 1);

    // Client initiates audio_clear -> epoch advances to 2 and ClientEvent::AudioClear reaches MockPeer.
    session.clear_audio().await.unwrap();
    tokio::time::timeout(WAIT, clear_watcher.wait_for(|&e| e >= 2)).await.unwrap().unwrap();
    inbound_audio.advance_min_clear_epoch(session.audio_clear_epoch());

    let seen_clear = peer.wait_for_received(1, WAIT).await.unwrap();
    assert!(matches!(seen_clear, ClientEvent::AudioClear {}), "{seen_clear:?}");

    tokio::time::sleep(Duration::from_millis(25)).await;
    peer.send_audio_frame(frames[3].clone(), MOCK_OPUS_FRAME_DURATION).await.unwrap();
    let after_client_clear = tokio::time::timeout(WAIT, inbound_audio.recv()).await.unwrap().unwrap();
    assert_eq!(after_client_clear.opus, frames[3]);
    assert!(after_client_clear.clear_epoch >= 2);

    session.close().await.unwrap();
    peer.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn outbound_audio_diagnostics_report_gaps_and_webrtc_rtp_stats() {
    let frames = encode_synthetic_opus_tone(440.0, 0.5, 4).unwrap();
    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..MockConfig::default() }).await.unwrap();
    let session = SkydiveSession::connect(&creds(), session_config(server.signaling_url(), true)).await.unwrap();
    peer.wait_until(WAIT, |o| o.channel_opened).await.unwrap();

    for (idx, opus) in frames.iter().enumerate() {
        let gap = if idx == 2 { 3 } else { 0 };
        session.push_audio_frame_with_gap(opus.clone(), MOCK_OPUS_FRAME_DURATION, gap).await.unwrap();
    }
    let seen = peer.wait_until(WAIT, |o| first_audio(o).is_some_and(|a| a.frames >= frames.len())).await.unwrap();
    let decoded = first_audio(&seen).unwrap();
    assert_eq!((decoded.frames, decoded.error_count), (frames.len(), 0));

    let send = session.audio_send_diagnostics();
    assert_eq!((send.successful_writes, send.gap_events, send.gap_packets), (4, 1, 3));

    let transport = session.audio_transport_stats().await.expect("expected WebRTC outbound audio transport stats");
    assert_eq!(transport.packets_sent, frames.len() as u64);
    assert!(transport.bytes_sent > 0);

    session.close().await.unwrap();
    peer.shutdown().await;
    server.shutdown().await;

    // Without audio enabled, transport stats report `None`.
    let peer2 = MockPeer::new();
    let server2 =
        MockServer::start(MockConfig { answerer: Arc::new(peer2.clone()), ..MockConfig::default() }).await.unwrap();
    let session2 = SkydiveSession::connect(&creds(), session_config(server2.signaling_url(), false)).await.unwrap();
    assert!(session2.audio_transport_stats().await.is_none());
    session2.close().await.unwrap();
    peer2.shutdown().await;
    server2.shutdown().await;
}
