use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use anyhow::{Context as _, Result, ensure};
use opendyv_lab::fiducial::Rgb;
use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
use opendyv_protocol::{ClientEvent, SafetyOutcome, ServerEvent};
use serde_json::json;
use tokio::time::timeout;

use crate::capture::Frame;
use crate::e2e::{overlay_commands, verify_batch};
use crate::supervisor::{Supervisor, deadline, process_group_empty};
use crate::{Context, HEIGHT, WIDTH};

const PROMPT: &str = "Mark the lab preview";

fn fill_position(frame: &Frame) -> Option<(u32, u32)> {
    for y in 0..frame.height {
        let mut run = 0;
        for x in 0..frame.width {
            let Rgb { r, g, b } = frame.pixel(x, y);
            if r > 240 && g < 16 && b > 240 {
                run += 1;
                if run == 32 {
                    return Some((x, y));
                }
            } else {
                run = 0;
            }
        }
    }
    None
}

pub fn verify(
    supervisor: &mut Supervisor,
    context: &Context,
    capture: fn(&mut Supervisor, Instant, &Path) -> Result<Frame>,
    close: fn(&mut Supervisor, i32, Instant) -> Result<()>,
) -> Result<()> {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let peer = MockPeer::new();
    let server =
        runtime.block_on(MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }))?;
    let wait = context.timeout;
    let outcome = runtime.block_on(async {
        let screen = |sup: &mut Supervisor, until: Instant, path: &Path| {
            let frame = capture(sup, until, path)?;
            ensure!((frame.width, frame.height) == (WIDTH, HEIGHT), "unexpected GUI capture dimensions");
            Ok(frame)
        };
        let config_dir = supervisor.dir().join("gui-config");
        std::fs::create_dir_all(&config_dir)?;
        let config_env = config_dir.to_string_lossy().into_owned();
        let pid = supervisor.start_with(
            "opendyv-gui",
            context.app_bin,
            [
                "gui",
                "--dry-run",
                "--no-audio",
                "--no-desktop-overlay",
                "--no-ice-servers",
                "--no-discovery",
                "--signaling-url",
                &server.signaling_url(),
                PROMPT,
            ],
            &[("OPENDYV_ACCESS_TOKEN", "synthetic-lab-gui-token"), ("OPENDYV_CONFIG_DIR", &config_env)],
            None,
        )?;
        supervisor.wait_for(wait, "GUI input.text.append", |_, _| {
            let seen = peer.observation();
            Ok(seen
                .received
                .iter()
                .any(|event| matches!(event, ClientEvent::InputTextAppend { text, .. } if text == PROMPT))
                .then_some(()))
        })?;
        supervisor.wait_for(wait, "GUI video frame at the mock peer", |_, _| {
            let seen = peer.observation();
            Ok(seen
                .video
                .iter()
                .any(|v| v.frames > 0 && v.dimensions == Some((WIDTH as usize, HEIGHT as usize)))
                .then_some(()))
        })?;
        (context.say)("gui: mock peer received the initial prompt and decoded a desktop frame");

        let mut commands = vec![json!({"type":"move","at":{"x":10,"y":20}})];
        commands.extend(overlay_commands());
        verify_batch(supervisor, &peer, wait, 1, &commands).await?;
        let drawn = supervisor.dir().join("gui-drawn");
        let mut position = supervisor
            .wait_for(wait, "GUI preview fill", |sup, until| Ok(fill_position(&screen(sup, until, &drawn)?)))?;
        for (label, event) in [
            ("status", ServerEvent::ComputerLabelUpdated { label_id: None, title: Some("Inspecting".into()) }),
            (
                "safety",
                ServerEvent::ComputerSafetyFinished {
                    check_id: None,
                    outcome: SafetyOutcome::Allowed,
                    explanation: Some("Lab session".into()),
                },
            ),
        ] {
            timeout(wait, peer.act(vec![PeerAction::Event(event)])).await??;
            position = supervisor.wait_for(wait, &format!("GUI {label} row above the preview"), |sup, until| {
                Ok(fill_position(&screen(sup, until, &drawn)?).filter(|&(_, y)| y > position.1 + 4))
            })?;
        }

        verify_batch(supervisor, &peer, wait, 2, &[json!({"type":"annotations.clear"})]).await?;
        let cleared = supervisor.dir().join("gui-cleared");
        supervisor.wait_for(wait, "GUI preview to clear", |sup, until| {
            let frame = screen(sup, until, &cleared)?;
            let (x, y) = position;
            Ok((fill_position(&frame).is_none() && frame.pixel(x, y) == Rgb::new(10, 13, 19)).then_some(()))
        })?;
        (context.say)("gui: dry-run move, status, safety, eight drawing commands and preview clear verified");

        supervisor.check_daemons()?;
        ensure!(!peer.observation().channel_closed, "GUI peer disconnected before window close");
        let until = deadline(wait)?;
        close(supervisor, pid, until)?;
        let child = supervisor.expect_daemon_exit(pid)?;
        supervisor.finish_expected_daemon(child, until)?;
        supervisor.wait_for(wait, "GUI peer to close", |_, _| Ok(peer.observation().channel_closed.then_some(())))?;
        supervisor.wait_for(wait, "GUI video track to close", |_, _| {
            Ok(peer.observation().video.iter().all(|v| v.closed).then_some(()))
        })?;
        supervisor.wait_for(wait, "GUI workers to exit", |_, _| Ok(process_group_empty(pid)?.then_some(())))?;
        (context.say)("gui: desktop closed the window, process exited 0, peer closed and no workers remain");
        Ok(())
    });
    let shutdown = runtime.block_on(async {
        timeout(wait, async {
            peer.shutdown().await;
            server.shutdown().await;
        })
        .await
    });
    runtime.shutdown_timeout(wait);
    shutdown.context("timed out shutting down GUI mock")?;
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_fill_requires_a_continuous_strip_in_one_row() {
        let mut pixels = vec![Rgb::BLACK; 80];
        pixels[24..56].fill(Rgb::new(255, 0, 255));
        assert_eq!(fill_position(&Frame::new(40, 2, pixels.clone()).unwrap()), None);
        pixels[40..72].fill(Rgb::new(252, 3, 251));
        assert_eq!(fill_position(&Frame::new(40, 2, pixels).unwrap()), Some((31, 1)));
    }
}
