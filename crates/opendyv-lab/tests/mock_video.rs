use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use opendyv_auth::{AuthSource, Credentials};
use opendyv_lab::fiducial::{COLUMNS, Cell, Pattern, ROWS, cell_color};
use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerObservation, VideoObservation};
use opendyv_protocol::VIDEO_TRACK_ID;
use opendyv_transceiver::{PeerConfig, SessionConfig, SkydiveSession};
use openh264::OpenH264API;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, FrameType};
use openh264::formats::{RgbSliceU8, YUVBuffer};
use tokio::io::{AsyncBufReadExt, BufReader, Lines};
use tokio::process::{ChildStdout, Command};

const WAIT: Duration = Duration::from_secs(15);
const WIDTH: usize = 320;
const HEIGHT: usize = 180;
const FRAMES: usize = 12;
const FRAME_DURATION: Duration = Duration::from_millis(33);

fn creds() -> Credentials {
    Credentials {
        access_token: "synthetic-test-token".into(),
        account_id: Some("acct-synthetic".into()),
        source: AuthSource::EnvVar,
    }
}

fn session_config(signaling_url: String) -> SessionConfig {
    SessionConfig {
        signaling_url: Some(signaling_url),
        peer: PeerConfig { ice_servers: vec![], loopback_only: true, ..PeerConfig::default() },
        session_created_timeout: WAIT,
        ..SessionConfig::default()
    }
}

struct SyntheticFrame {
    annex_b: Bytes,
    keyframe: bool,
    mean_luma: f64,
}

/// A diagonal stripe pattern whose brightness rises frame by frame, encoded with OpenH264: an IDR first, and
/// another forced halfway through.
fn synthetic_frames() -> Vec<SyntheticFrame> {
    let config = EncoderConfig::new()
        .max_frame_rate(FrameRate::from_hz(30.0))
        .bitrate(BitRate::from_bps(4_000_000))
        .skip_frames(false);
    let mut encoder = Encoder::with_api_config(OpenH264API::from_source(), config).unwrap();
    (0..FRAMES)
        .map(|i| {
            let mut yuv = vec![128u8; WIDTH * HEIGHT * 3 / 2];
            for (n, y) in yuv[..WIDTH * HEIGHT].iter_mut().enumerate() {
                let stripe = if ((n % WIDTH + n / WIDTH) / 16).is_multiple_of(2) { 0 } else { 40 };
                *y = (40 + i * 8 + stripe) as u8;
            }
            let mean_luma = yuv[..WIDTH * HEIGHT].iter().map(|&y| f64::from(y)).sum::<f64>() / (WIDTH * HEIGHT) as f64;
            if i == FRAMES / 2 {
                encoder.force_intra_frame();
            }
            let encoded = encoder.encode(&YUVBuffer::from_vec(yuv, WIDTH, HEIGHT)).unwrap();
            SyntheticFrame {
                keyframe: matches!(encoded.frame_type(), FrameType::IDR),
                annex_b: Bytes::from(encoded.to_vec()),
                mean_luma,
            }
        })
        .collect()
}

/// Pushes each frame once the peer has handled the one before, so a burst never overflows the loopback socket's
/// receive buffer on a loaded host.
async fn push_in_step(session: &SkydiveSession, peer: &MockPeer, connection: u64, frames: &[SyntheticFrame]) {
    for (n, frame) in frames.iter().enumerate() {
        session.push_video_frame(frame.annex_b.clone(), FRAME_DURATION).await.unwrap();
        peer.wait_until(WAIT, |o| o.video.iter().any(|v| v.connection == connection && v.frames + v.error_count > n))
            .await
            .unwrap_or_else(|err| panic!("{err} after frame {n}: {:?}", peer.observation().video));
    }
}

fn screen_video(observation: &PeerObservation) -> Option<&VideoObservation> {
    observation.video.iter().find(|v| v.track_id == VIDEO_TRACK_ID)
}

#[tokio::test]
async fn pushed_h264_frames_reach_the_peer_and_decode() {
    let frames = synthetic_frames();
    let keyframes = frames.iter().filter(|f| f.keyframe).count();
    assert_eq!(keyframes, 2, "the encoder should emit two IDR frames");
    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..MockConfig::default() }).await.unwrap();
    let session = SkydiveSession::connect(&creds(), session_config(server.signaling_url())).await.unwrap();

    push_in_step(&session, &peer, 0, &frames).await;

    let seen = peer
        .wait_until(WAIT, |o| screen_video(o).is_some_and(|v| v.frames + v.error_count >= FRAMES))
        .await
        .unwrap_or_else(|err| panic!("{err}: {:?}", peer.observation().video));
    assert_eq!(seen.video.len(), 1, "{:?}", seen.video);
    let video = screen_video(&seen).unwrap();
    assert!(video.errors.is_empty(), "{:?}", video.errors);
    assert_eq!(video.connection, 0);
    assert!(video.mime_type.eq_ignore_ascii_case("video/H264"), "{}", video.mime_type);
    assert_eq!(video.frames, FRAMES);
    assert_eq!(video.keyframes, keyframes);
    assert_eq!(video.dimensions, Some((WIDTH, HEIGHT)));
    let rgb = video.rgb.as_ref().unwrap();
    assert_eq!((rgb.width, rgb.height), (WIDTH as u32, HEIGHT as u32));
    let snapshot = seen.clone();
    assert!(Arc::ptr_eq(rgb, screen_video(&snapshot).unwrap().rgb.as_ref().unwrap()));
    let pixel = rgb.pixel(8, 4);
    assert!(pixel.r.abs_diff(pixel.g) <= 2 && pixel.g.abs_diff(pixel.b) <= 2, "{pixel:?}");
    assert!(pixel.r.abs_diff(130) < 10, "expected the last stripe frame, got {pixel:?}");
    let expected = frames.last().unwrap().mean_luma;
    let decoded = video.mean_luma.unwrap();
    assert!((decoded - expected).abs() < 3.0, "newest frame's mean luma {decoded}, encoded {expected}");

    session.close().await.unwrap();
    let seen = peer.wait_until(WAIT, |o| o.channel_closed && screen_video(o).is_some_and(|v| v.closed)).await.unwrap();
    assert!(screen_video(&seen).unwrap().errors.is_empty(), "{:?}", seen.video);
    peer.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn decoded_screen_matches_every_fiducial_color() {
    let pattern = Pattern::new(WIDTH as u32, HEIGHT as u32).unwrap();
    let mut pixels = vec![0; WIDTH * HEIGHT];
    pattern.fill_xrgb(&mut pixels);
    let rgb: Vec<_> = pixels.into_iter().flat_map(|p| [(p >> 16) as u8, (p >> 8) as u8, p as u8]).collect();
    let yuv = YUVBuffer::from_rgb_source(RgbSliceU8::new(&rgb, (WIDTH, HEIGHT)));
    let mut encoder = Encoder::new().unwrap();
    let frame = Bytes::from(encoder.encode(&yuv).unwrap().to_vec());
    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..MockConfig::default() }).await.unwrap();
    let session = SkydiveSession::connect(&creds(), session_config(server.signaling_url())).await.unwrap();
    session.push_video_frame(frame, FRAME_DURATION).await.unwrap();
    let seen = peer.wait_until(WAIT, |o| screen_video(o).is_some_and(|v| v.rgb.is_some())).await.unwrap();
    let decoded = screen_video(&seen).unwrap().rgb.as_ref().unwrap();
    for row in 0..ROWS {
        for column in 0..COLUMNS {
            let cell = Cell { column, row };
            let (x, y) = pattern.cell_bounds(cell).unwrap().center();
            let actual = decoded.pixel(x, y);
            let expected = cell_color(cell);
            assert!(
                actual.r.abs_diff(expected.r) <= 32
                    && actual.g.abs_diff(expected.g) <= 32
                    && actual.b.abs_diff(expected.b) <= 32,
                "{cell:?}: expected {expected:?}, got {actual:?}"
            );
        }
    }
    session.close().await.unwrap();
    peer.shutdown().await;
    server.shutdown().await;
}

#[tokio::test]
async fn each_connection_reports_its_own_video() {
    let frames = synthetic_frames();
    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..MockConfig::default() }).await.unwrap();
    let first = SkydiveSession::connect(&creds(), session_config(server.signaling_url())).await.unwrap();
    let second = SkydiveSession::connect(&creds(), session_config(server.signaling_url())).await.unwrap();

    push_in_step(&first, &peer, 0, &frames).await;
    push_in_step(&second, &peer, 1, &frames[..FRAMES / 2]).await;

    let seen = peer
        .wait_until(WAIT, |o| {
            o.video.len() == 2 && o.video.iter().map(|v| v.frames + v.error_count).sum::<usize>() >= FRAMES * 3 / 2
        })
        .await
        .unwrap_or_else(|err| panic!("{err}: {:?}", peer.observation().video));
    let mut by_connection: Vec<_> =
        seen.video.iter().map(|v| (v.connection, v.frames, v.keyframes, v.error_count)).collect();
    by_connection.sort();
    assert_eq!(by_connection, [(0, FRAMES, 2, 0), (1, FRAMES / 2, 1, 0)]);

    first.close().await.unwrap();
    second.close().await.unwrap();
    peer.shutdown().await;
    server.shutdown().await;
}

async fn wait_for_line(lines: &mut Lines<BufReader<ChildStdout>>, matches: impl Fn(&str) -> bool) -> String {
    let mut seen = Vec::new();
    let found = tokio::time::timeout(WAIT, async {
        while let Some(line) = lines.next_line().await.unwrap() {
            if matches(&line) {
                return Some(line);
            }
            seen.push(line);
        }
        None
    })
    .await;
    match found {
        Ok(Some(line)) => line,
        Ok(None) => panic!("opendyv-mock exited first; it printed {seen:#?}"),
        Err(_) => panic!("timed out; opendyv-mock printed {seen:#?}"),
    }
}

#[tokio::test]
async fn the_standalone_mock_serves_the_real_peer_on_loopback() {
    let frames = synthetic_frames();
    let mut mock = Command::new(env!("CARGO_BIN_EXE_opendyv-mock"))
        .arg("--peer")
        .stdout(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(mock.stdout.take().unwrap()).lines();
    let signaling = wait_for_line(&mut lines, |line| line.starts_with("signaling:")).await;
    let signaling_url = signaling.trim_start_matches("signaling:").trim().to_string();
    assert!(signaling_url.starts_with("http://127.0.0.1:"), "{signaling_url}");

    let session = SkydiveSession::connect(&creds(), session_config(signaling_url)).await.unwrap();
    session.send_text("synthetic prompt").await.unwrap();
    for frame in &frames {
        session.push_video_frame(frame.annex_b.clone(), FRAME_DURATION).await.unwrap();
        tokio::time::sleep(FRAME_DURATION).await;
    }

    let decoded = format!("frames={FRAMES} keyframes=2 size={WIDTH}x{HEIGHT} errors=0");
    wait_for_line(&mut lines, |line| line.starts_with("video: connection=0 track=screen") && line.ends_with(&decoded))
        .await;
    session.close().await.unwrap();

    #[cfg(target_os = "linux")]
    {
        let pid = i32::try_from(mock.id().unwrap()).unwrap();
        assert_eq!(unsafe { libc::kill(pid, libc::SIGINT) }, 0);
        let summary = wait_for_line(&mut lines, |line| line.starts_with("peer: ")).await;
        assert!(summary.contains("answered=1 channel_opened=true events=1"), "{summary}");
        wait_for_line(&mut lines, |line| line == "opendyv-mock stopped").await;
        let status = tokio::time::timeout(WAIT, mock.wait()).await.unwrap().unwrap();
        assert!(status.success(), "{status}");
    }
}
