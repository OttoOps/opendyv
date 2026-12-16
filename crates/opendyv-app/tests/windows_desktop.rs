#![cfg(windows)]

use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
use opendyv_protocol::CloseReason;
use tokio::process::Command;
use tokio::time::timeout;

#[tokio::test]
#[ignore = "captures the primary display, run only on a disposable Windows desktop"]
async fn windows_desktop_streams_decodable_video_and_stops() {
    let wait = Duration::from_secs(30);
    let peer = MockPeer::new();
    let server =
        MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_opendyv"))
        .args([
            "run",
            "--dry-run",
            "--no-audio",
            "--no-ice-servers",
            "--max-width",
            "640",
            "--signaling-url",
            &server.signaling_url(),
        ])
        .env("OPENDYV_ACCESS_TOKEN", "synthetic-windows-test")
        .env("OPENDYV_ACCOUNT_ID", "synthetic")
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();

    let seen = peer
        .wait_until(wait, |o| o.channel_opened && o.video.first().is_some_and(|v| v.frames >= 2))
        .await
        .expect("Windows capture did not deliver two decoded frames");
    assert_eq!(seen.video.len(), 1);
    let video = &seen.video[0];
    assert!(video.mime_type.eq_ignore_ascii_case("video/H264"));
    assert!(video.keyframes > 0);
    assert_eq!(video.error_count, 0);
    assert!(video.dimensions.is_some_and(|(w, h)| (1..=640).contains(&w) && h > 0));
    assert!(seen.audio.is_empty());

    peer.act(vec![PeerAction::session_closed(CloseReason::ServerClosed, "done")]).await.unwrap();
    assert!(timeout(wait, child.wait()).await.unwrap().unwrap().success());
    peer.wait_until(wait, |o| o.channel_closed && o.video[0].closed).await.unwrap();
    peer.shutdown().await;
    server.shutdown().await;
}
