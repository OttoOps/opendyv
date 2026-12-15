use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, ensure};
use opendyv_lab::fiducial::Rgb;
use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
use opendyv_protocol::{ClientEvent, CommandUpdate, SafetyOutcome, ServerEvent};
use serde_json::{Value, json};
use tokio::time::timeout;

use crate::capture::Frame;
use crate::supervisor::{Supervisor, deadline, process_group_empty};
use crate::{Context, HEIGHT, WIDTH};

const PROMPT: &str = "Mark the lab preview";

fn initial_commands() -> [Value; 9] {
    [
        json!({"type":"move","at":{"x":10,"y":20}}),
        json!({"type":"box","x":0.05,"y":0.4,"size":[0.15,0.2]}),
        json!({"type":"rect","x":0.25,"y":0.4,"size":[0.15,0.2]}),
        json!({"type":"fill","x":0.1,"y":0.1,"size":[0.8,0.2],"style":{"color":"#ff00ff"}}),
        json!({"type":"circle","center":{"x":0.55,"y":0.5},"radius":0.1}),
        json!({"type":"line","from":{"x":0.7,"y":0.4},"to":{"x":0.9,"y":0.6}}),
        json!({"type":"polyline","points":[{"x":0.1,"y":0.7},{"x":0.2,"y":0.9},{"x":0.3,"y":0.7}]}),
        json!({"type":"ink","ink":{"tool":"pen","gesture":"stroke","points":[{"x":0.4,"y":0.8},{"x":0.6,"y":0.8}],"size":12}}),
        json!({"type":"label","at":{"x":0.7,"y":0.75},"text":"Lab"}),
    ]
}

async fn verify_batch(
    supervisor: &mut Supervisor,
    peer: &MockPeer,
    wait: Duration,
    batch: u64,
    commands: &[Value],
) -> Result<()> {
    let updates = commands
        .iter()
        .map(|command| {
            serde_json::from_value::<CommandUpdate>(json!({"op":"ready","id":command["type"],"command":command}))
        })
        .collect::<serde_json::Result<Vec<_>>>()?;
    timeout(wait, peer.act(vec![PeerAction::commands(batch, updates)])).await??;
    supervisor.wait_for(wait, &format!("GUI batch {batch} results"), |_, _| {
        let seen = peer.observation();
        let results: Vec<_> = seen
            .received
            .iter()
            .filter_map(|event| match event {
                ClientEvent::ComputerCommandResults { batch_seq: Some(seq), results } if *seq == batch => Some(results),
                _ => None,
            })
            .flatten()
            .collect();
        for result in &results {
            ensure!(result.ok, "GUI command failed: {result:?}");
            if result.command_id == "move" {
                ensure!(result.output.as_deref() == Some("dry-run"), "GUI did not simulate move: {result:?}");
            }
        }
        if results.len() < commands.len() {
            return Ok(None);
        }
        ensure!(
            results.len() == commands.len()
                && commands.iter().all(|cmd| results.iter().any(|r| cmd["type"] == r.command_id)),
            "unexpected GUI batch {batch} results: {results:?}"
        );
        Ok(Some(()))
    })
}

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
        let pid = supervisor.start_with(
            "opendyv-gui",
            context.app_bin,
            [
                "gui",
                "--dry-run",
                "--no-audio",
                "--no-ice-servers",
                "--no-discovery",
                "--signaling-url",
                &server.signaling_url(),
                PROMPT,
            ],
            &[("OPENDYV_ACCESS_TOKEN", "synthetic-lab-gui-token")],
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

        verify_batch(supervisor, &peer, wait, 1, &initial_commands()).await?;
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
