use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context as _, Result};
use clap::Parser;
use opendyv_lab::mock::{
    CannedAnswerer, DEFAULT_SESSION_ID, MOCK_OPUS_FRAME_DURATION, MockConfig, MockPeer, MockServer, PeerAction,
    PeerObservation, encode_synthetic_opus_tone,
};
use serde_json::Value;
use tokio::sync::watch;

const REPORT_INTERVAL: Duration = Duration::from_millis(500);

#[derive(Debug, Parser)]
#[command(
    name = "opendyv-mock",
    about = "Mock Skydive backend and signaling server on 127.0.0.1 for offline opendyv testing"
)]
struct Args {
    #[arg(long, default_value_t = 0, help = "Port to bind on 127.0.0.1; 0 picks a free one")]
    port: u16,

    #[arg(long, help = "JSON file served from GET /backend-api/tbo/primary")]
    tbo_json: Option<PathBuf>,

    #[arg(long, help = "JSON file served from GET /backend-api/wham/usage")]
    usage_json: Option<PathBuf>,

    #[arg(long, help = "SDP file returned as the answer to every POST /realtime/sd offer")]
    answer_sdp: Option<PathBuf>,

    #[arg(
        long,
        conflicts_with = "answer_sdp",
        help = "Answer offers with a real loopback WebRTC peer that sends session.created, records client events \
                and decodes the client's H.264 screen video"
    )]
    peer: bool,

    #[arg(long, default_value = DEFAULT_SESSION_ID, help = "Session ID carried by every answer")]
    session_id: String,

    #[arg(
        long,
        default_value_t = 0,
        requires = "peer",
        help = "Send N synthetic 440 Hz stereo 20 ms Opus tone frames on the outbound audio track when a peer connects"
    )]
    send_audio_frames: usize,
}

fn read_json(path: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let mut config = MockConfig { session_id: args.session_id, ..MockConfig::default() };
    if let Some(path) = &args.tbo_json {
        config.tbo_primary = Some(read_json(path)?);
    }
    if let Some(path) = &args.usage_json {
        config.usage = read_json(path)?;
    }
    if let Some(path) = &args.answer_sdp {
        let sdp = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        config.answerer = Arc::new(CannedAnswerer::new(sdp));
    }
    let peer = if args.peer {
        let mut open_script = vec![PeerAction::SessionCreated];
        if args.send_audio_frames > 0 {
            let frames = encode_synthetic_opus_tone(440.0, 0.35, args.send_audio_frames)
                .context("encoding synthetic outbound Opus tone frames")?;
            for opus in frames {
                open_script.push(PeerAction::audio_frame(opus, MOCK_OPUS_FRAME_DURATION));
            }
        }
        Some(MockPeer::with_open_script(open_script))
    } else {
        None
    };
    if let Some(peer) = &peer {
        config.answerer = Arc::new(peer.clone());
    }

    let server = MockServer::start_on(config, args.port).await.context("binding the mock server")?;
    println!("opendyv-mock listening on {}", server.addr());
    println!("backend base: {}", server.backend_base_url());
    println!("signaling:    {}", server.signaling_url());
    println!("answerer:     {}", if peer.is_some() { "loopback WebRTC peer" } else { "canned SDP" });
    let reporter = peer.as_ref().map(|peer| tokio::spawn(report(peer.subscribe())));

    tokio::signal::ctrl_c().await.context("waiting for Ctrl-C")?;
    if let Some(peer) = peer {
        peer.shutdown().await;
        if let Some(reporter) = reporter {
            reporter.abort();
        }
        for line in summary(&peer.observation()) {
            println!("{line}");
        }
    }
    server.shutdown().await;
    println!("opendyv-mock stopped");
    Ok(())
}

/// Prints the peer's summary whenever it changes, at most once per `REPORT_INTERVAL`.
async fn report(mut observed: watch::Receiver<PeerObservation>) {
    let mut printed = Vec::new();
    while observed.changed().await.is_ok() {
        let lines = summary(&observed.borrow_and_update());
        for line in lines.iter().filter(|line| !printed.contains(*line)) {
            println!("{line}");
        }
        printed = lines;
        tokio::time::sleep(REPORT_INTERVAL).await;
    }
}

fn summary(observed: &PeerObservation) -> Vec<String> {
    let mut lines = vec![format!(
        "peer: answered={} channel_opened={} events={} unparsed={} send_errors={}",
        observed.answered,
        observed.channel_opened,
        observed.received.len(),
        observed.unparsed.len(),
        observed.send_errors.len()
    )];
    for video in &observed.video {
        let size = video.dimensions.map_or_else(|| "none".to_string(), |(w, h)| format!("{w}x{h}"));
        lines.push(format!(
            "video: connection={} track={} codec={} packets={} frames={} keyframes={} size={size} errors={}",
            video.connection,
            video.track_id,
            video.mime_type,
            video.rtp_packets,
            video.frames,
            video.keyframes,
            video.error_count
        ));
        for error in &video.errors {
            lines.push(format!("video error: connection={} {error}", video.connection));
        }
    }
    for audio in &observed.audio {
        lines.push(format!(
            "audio: connection={} track={} codec={} packets={} frames={} samples={} dropped={} errors={}",
            audio.connection,
            audio.track_id,
            audio.mime_type,
            audio.rtp_packets,
            audio.frames,
            audio.decoded_samples_per_channel,
            audio.dropped_packets,
            audio.error_count
        ));
        for error in &audio.errors {
            lines.push(format!("audio error: connection={} {error}", audio.connection));
        }
    }
    lines
}
