use std::collections::HashSet;
use std::fs;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use opendyv_lab::fiducial::Pattern;
use opendyv_lab::mock::{
    Endpoint, Fault, MockConfig, MockPeer, MockServer, PeerAction, PeerObservation, RequestOutcome, SIGNALING_PATH,
    TBO_PRIMARY_PATH, USAGE_PATH,
};
use opendyv_lab::record::Button;
use opendyv_platform::DisplayServer;
use opendyv_protocol::{
    ClientEvent, CloseReason, CommandBody, CommandKind, CommandUpdate, CommandUpdateOp, VIDEO_TRACK_ID, parse_dsl_line,
};
use serde_json::{Value, json};
use tokio::runtime::Runtime;
use tokio::time::timeout;
use webrtc::peer_connection::RTCPeerConnectionState;

use crate::capture::compare_cells_tolerant;
use crate::expect::LogTail;
use crate::input_verify::{self, InputSession, all_desktop_input_commands, assert_no_trailing_events_via_barrier};
use crate::supervisor::{Supervisor, ToolOutput, deadline, describe_status, process_group_empty};
use crate::{Context, H264_CELL_TOLERANCE, HEIGHT, WIDTH};

pub mod fork;
pub mod ghost;
pub mod mcp;
pub mod procedure;

fn synthetic_token() -> Result<String> {
    let exp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 3600;
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(json!({"exp": exp}).to_string());
    Ok(format!("{header}.{payload}."))
}

fn cli(supervisor: &mut Supervisor, context: &Context, args: &[&str], token: &str) -> Result<ToolOutput> {
    let output = supervisor.try_run_named_with(
        args[0],
        context.app_bin,
        args,
        &[("OPENDYV_ACCESS_TOKEN", token)],
        deadline(context.timeout)?,
    )?;
    ensure!(
        !output.stdout_text().contains(token) && !output.stderr.contains(token),
        "{} exposed the synthetic access token",
        args[0]
    );
    Ok(output)
}

pub fn doctor(supervisor: &mut Supervisor, context: &Context, session: DisplayServer) -> Result<()> {
    let output = cli(supervisor, context, &["doctor", "--json"], &synthetic_token()?)?;
    ensure!(output.success(), "doctor failed ({}): {}", describe_status(output.status), output.stderr);
    let report: Value = serde_json::from_slice(&output.stdout).context("invalid doctor JSON")?;
    verify_doctor(context, session, &report)
}

fn verify_doctor(context: &Context, session: DisplayServer, report: &Value) -> Result<()> {
    let platform = &report["platform"];
    let (display, space, backend) = match session {
        DisplayServer::X11 => {
            ensure!(platform["linux"]["x11"]["xtest_available"] == true, "XTEST unavailable");
            ("x11", "physical", "enigo")
        }
        DisplayServer::Wayland => {
            ensure!(platform["linux"]["portal"]["libei_socket_reachable"] == true, "lab EIS unreachable");
            ("wayland", "logical", "linux_wayland_portal")
        }
        _ => anyhow::bail!("unsupported lab session {session:?}"),
    };
    ensure!(
        platform["os"] == "linux"
            && platform["display_server"] == display
            && platform["display_coordinate_space"] == space
            && platform["input_backend"] == backend,
        "unexpected doctor platform: {platform}"
    );
    let displays = platform["displays"].as_array().context("missing displays")?;
    ensure!(
        displays.len() == 1
            && displays[0]["width"] == WIDTH
            && displays[0]["height"] == HEIGHT
            && displays[0]["is_primary"] == true,
        "unexpected doctor displays: {displays:?}"
    );
    for check in ["capture", "input", "auth"] {
        let readiness = &report["readiness"][check];
        ensure!(readiness["status"] == "ready", "doctor {check} not ready: {readiness}");
    }
    ensure!(
        report["auth"]["authenticated"] == true && report["auth"]["source"] == "env_var",
        "doctor did not recognize synthetic environment auth"
    );
    (context.say)(&format!("e2e doctor: linux {display} {space} {WIDTH}x{HEIGHT}, capture, {backend} and auth ready"));
    Ok(())
}

fn check_requests(server: &MockServer, start: usize, expected: &[(&str, u16)]) -> Result<()> {
    let requests = server.requests();
    let actual: Vec<_> = requests[start..].iter().map(|r| (r.path.as_str(), r.outcome)).collect();
    ensure!(
        actual.iter().copied().eq(expected.iter().map(|&(path, status)| (path, RequestOutcome::Responded(status)))),
        "expected requests {expected:?}, observed {actual:?}"
    );
    Ok(())
}

fn probe(supervisor: &mut Supervisor, context: &Context, server: &MockServer, token: &str) -> Result<()> {
    let args = ["probe", "--backend-url", &server.backend_base_url()];
    let healthy = cli(supervisor, context, &args, token)?;
    check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (USAGE_PATH, 200)])?;
    let report = healthy.stdout_text();
    ensure!(
        healthy.success()
            && report.contains("tbo/primary OK:")
            && report.contains("synthetic-model")
            && report.contains("wham/usage OK:")
            && report.contains("Plan          : synthetic"),
        "unexpected probe success report: {report}"
    );
    for (endpoint, name) in [(Endpoint::TboPrimary, "tbo/primary"), (Endpoint::Usage, "wham/usage")] {
        for (status, hint) in [(401, "opendyv auth login"), (403, "OPENDYV_ACCOUNT_ID"), (429, "Wait before retrying")]
        {
            let start = server.requests().len();
            server.push_fault(endpoint, Fault::Status(status));
            let output = cli(supervisor, context, &args, token)?;
            let (primary, usage) = if endpoint == Endpoint::TboPrimary { (status, 200) } else { (200, status) };
            check_requests(server, start, &[(TBO_PRIMARY_PATH, primary), (USAGE_PATH, usage)])?;
            ensure!(
                libc::WIFEXITED(output.status) && !output.success(),
                "probe {name} {status}: expected failure, got {}",
                describe_status(output.status)
            );
            let report = output.stdout_text();
            ensure!(
                report.lines().any(|line| line.starts_with(&format!("{name} error:"))
                    && line.contains(&status.to_string())
                    && line.contains(hint)),
                "missing actionable {name} {status} error: {report}"
            );
        }
    }
    (context.say)("e2e probe: tbo/primary and wham/usage each verified for 200, 401, 403 and 429");
    Ok(())
}

pub fn overlay_commands() -> [Value; 8] {
    [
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

fn update(command: &Value) -> serde_json::Result<CommandUpdate> {
    serde_json::from_value(json!({"op":"ready", "id":command["type"], "command":command}))
}

fn ready(id: &str, command: CommandBody) -> CommandUpdate {
    CommandUpdate {
        op: CommandUpdateOp::Ready,
        id: id.into(),
        command: Some(command),
        input_video_capture_ntp_ms: None,
        preview: None,
        append: None,
        field: None,
        command_type: None,
    }
}

fn drawing_updates() -> serde_json::Result<Vec<CommandUpdate>> {
    overlay_commands().iter().map(update).collect()
}

fn results_complete(seen: &PeerObservation, start: usize, ids: &[String]) -> Result<bool> {
    ensure!(seen.unparsed.is_empty() && seen.send_errors.is_empty(), "invalid or unsent DataChannel event");
    let mut missing: HashSet<_> = ids.iter().map(String::as_str).collect();
    ensure!(missing.len() == ids.len(), "duplicate scripted command ID");
    for message in &seen.command_result_messages[start..] {
        let event: Value = serde_json::from_slice(message)?;
        ensure!(
            event["type"] == "computer.command.results"
                && event["event_id"].as_str().is_some_and(|id| !id.is_empty())
                && event.get("batch_seq").is_none()
                && event.get("held_modifiers").is_none_or(|held| held == &json!([])),
            "unexpected results envelope: {event}"
        );
        let results = event["results"].as_array().context("missing command results")?;
        ensure!(!results.is_empty(), "empty command results");
        for result in results {
            let id = result["command_id"].as_str().context("missing command ID")?;
            ensure!(missing.remove(id), "unexpected or repeated result for {id}");
            ensure!(*result == json!({"command_id": id, "status": "succeeded"}), "unexpected wire result: {result}");
        }
    }
    Ok(missing.is_empty())
}

pub async fn verify_batch(
    supervisor: &mut Supervisor,
    peer: &MockPeer,
    wait: Duration,
    batch: u64,
    commands: &[Value],
) -> Result<()> {
    let updates = commands.iter().map(update).collect::<serde_json::Result<Vec<_>>>()?;
    let start = peer.observation().command_result_messages.len();
    let ids: Vec<_> = updates.iter().map(|update| update.id.clone()).collect();
    timeout(wait, peer.act(vec![PeerAction::commands(batch, updates)])).await??;
    supervisor.wait_for(wait, &format!("batch {batch} results"), |_, _| {
        Ok(results_complete(&peer.observation(), start, &ids)?.then_some(()))
    })
}

fn verify_frame(supervisor: &mut Supervisor, context: &Context, peer: &MockPeer) -> Result<()> {
    let previous = peer.observation().video.first().map_or(0, |v| v.frames);
    let pattern = Pattern::new(WIDTH, HEIGHT).unwrap();

    let video = supervisor.wait_for(context.timeout, "a new decoded screen frame", |_, _| {
        let seen = peer.observation();
        let Some(video) = seen.video.first() else { return Ok(None) };
        ensure!(
            seen.video.len() == 1 && video.track_id == VIDEO_TRACK_ID && !video.closed,
            "expected one live screen track"
        );
        ensure!(video.error_count == 0, "screen decode failed: {:?}", video.errors);
        Ok((video.frames > previous).then(|| video.clone()))
    })?;
    let frame_number = video.frames;
    ensure!(video.mime_type.eq_ignore_ascii_case("video/H264"), "unexpected codec {}", video.mime_type);
    let frame = video.rgb.as_ref().context("missing decoded RGB")?;
    let comparison = compare_cells_tolerant(frame, &pattern, H264_CELL_TOLERANCE)?;
    ensure!(comparison.matches(), "screen frame {frame_number}: {comparison}");
    (context.say)(&format!("e2e H.264 frame {frame_number}: {comparison}"));
    Ok(())
}

pub fn verify(
    supervisor: &mut Supervisor,
    context: &Context,
    log: &mut LogTail,
    request_marker: &mut dyn FnMut(&mut Supervisor, u64) -> Result<()>,
) -> Result<()> {
    let count = dry_run(supervisor, context, &[], true)?;
    assert_no_trailing_events_via_barrier(supervisor, log, context.timeout, "e2e dry-run", request_marker)?;
    (context.say)(&format!("e2e dry-run: {count} input and overlay commands, 0 target events, clean stop"));
    Ok(())
}

pub fn verify_without_video(supervisor: &mut Supervisor, context: &Context, env: &[(&str, &str)]) -> Result<usize> {
    dry_run(supervisor, context, env, false)
}

fn dry_run(supervisor: &mut Supervisor, context: &Context, env: &[(&str, &str)], video: bool) -> Result<usize> {
    let wait = context.timeout;
    let mut updates: Vec<_> = all_desktop_input_commands().into_iter().map(|(id, cmd)| ready(id, cmd)).collect();
    if video {
        updates.extend(drawing_updates()?);
        updates.push(ready("clear", CommandBody::empty(CommandKind::ClearAnnotations)));
    }
    let mut ids: Vec<_> = updates.iter().map(|u| u.id.clone()).collect();
    let peer = MockPeer::with_open_script(vec![PeerAction::SessionCreated, PeerAction::commands(1, updates)]);
    with_mock(wait, peer, None, |runtime, server, peer, token| {
        let mut run_env = env.to_vec();
        run_env.push(("OPENDYV_ACCESS_TOKEN", token));
        let mut args = vec!["run", "--dry-run", "--no-audio", "--no-ice-servers"];
        let backend = server.backend_base_url();
        let signaling = server.signaling_url();
        if video {
            probe(supervisor, context, server, token)?;
            args.extend(["--backend-url", &backend]);
        } else {
            args.extend(["--no-video", "--no-discovery", "--signaling-url", &signaling]);
        }
        let start = server.requests().len();
        let name = if video { "opendyv-e2e-dry-run" } else { "opendyv-run-dry-run" };
        let pid = supervisor.start_with(name, context.app_bin, args, &run_env, None)?;
        supervisor.wait_for(wait, "dry-run command results", |_, _| {
            Ok(results_complete(&peer.observation(), 0, &ids)?.then_some(()))
        })?;
        if video {
            check_requests(server, start, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;
            verify_frame(supervisor, context, peer)?;
            verify_frame(supervisor, context, peer)?;
        }
        ensure!(peer.observation().offered_audio == [false], "unexpected audio negotiation");
        let stop = ready("stop-dry-run", CommandBody::empty(CommandKind::Stop));
        ids.push(stop.id.clone());
        let child = supervisor.expect_daemon_exit(pid)?;
        let until = deadline(wait)?;
        runtime.block_on(async { timeout(wait, peer.act(vec![PeerAction::commands(2, vec![stop])])).await })??;
        supervisor.finish_expected_daemon(child, until)?;
        expect_closed(supervisor, peer, pid, until)?;
        ensure!(results_complete(&peer.observation(), 0, &ids)?, "missing dry-run stop result");
        let log = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
        ensure!(!log.contains(token), "dry-run exposed the synthetic access token");
        Ok(ids.len() - 1)
    })
}

fn with_mock<T>(
    wait: Duration,
    peer: MockPeer,
    account: Option<&str>,
    run: impl FnOnce(&Runtime, &MockServer, &MockPeer, &str) -> Result<T>,
) -> Result<T> {
    let token = synthetic_token()?;
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let server = runtime.block_on(MockServer::start(MockConfig {
        answerer: Arc::new(peer.clone()),
        expected_token: Some(token.clone()),
        expected_account_id: account.map(str::to_owned),
        ..Default::default()
    }))?;
    let outcome = run(&runtime, &server, &peer, &token);
    let shutdown = runtime.block_on(async {
        timeout(wait, async {
            peer.shutdown().await;
            server.shutdown().await;
        })
        .await
    });
    runtime.shutdown_timeout(wait);
    shutdown.context("timed out shutting down session mock")?;
    outcome
}

fn expect_closed(supervisor: &mut Supervisor, peer: &MockPeer, pid: i32, until: Instant) -> Result<()> {
    supervisor.wait_for(
        until.saturating_duration_since(Instant::now()),
        "workers to exit and WebRTC to close",
        |_, _| {
            let seen = peer.observation();
            ensure!(!seen.connection_failed, "WebRTC connection failed before peer cleanup");
            ensure!(seen.video.iter().all(|v| v.error_count == 0), "video decode failed during shutdown");
            Ok((process_group_empty(pid)?
                && seen.channel_closed
                && seen.connection_state == Some(RTCPeerConnectionState::Closed)
                && seen.video.iter().all(|v| v.closed))
            .then_some(()))
        },
    )
}

struct LiveSession<'a> {
    runtime: &'a Runtime,
    peer: &'a MockPeer,
    wait: Duration,
    batch: u64,
    ids: Vec<String>,
}

impl LiveSession<'_> {
    fn send(&self, action: PeerAction) -> Result<()> {
        self.runtime.block_on(async { timeout(self.wait, self.peer.act(vec![action])).await? })
    }

    fn send_commands(&mut self, updates: Vec<CommandUpdate>) -> Result<()> {
        self.batch += 1;
        self.ids.extend(updates.iter().map(|u| u.id.clone()));
        self.send(PeerAction::commands(self.batch, updates))
    }

    fn commands(&mut self, supervisor: &mut Supervisor, updates: Vec<CommandUpdate>) -> Result<()> {
        self.send_commands(updates)?;
        self.wait_results(supervisor)
    }

    fn wait_results(&self, supervisor: &mut Supervisor) -> Result<()> {
        supervisor.wait_for(self.wait, "live command results", |_, _| {
            Ok(results_complete(&self.peer.observation(), 0, &self.ids)?.then_some(()))
        })
    }
}

impl InputSession for LiveSession<'_> {
    fn execute_ok(&mut self, supervisor: &mut Supervisor, id: &str, cmd: CommandBody) -> Result<()> {
        self.commands(supervisor, vec![ready(id, cmd)]).with_context(|| format!("live command {id}"))
    }

    fn execute_dsl_ok(&mut self, supervisor: &mut Supervisor, id: &str, line: &str) -> Result<()> {
        self.execute_ok(supervisor, id, parse_dsl_line(line)?)
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Scenario {
    Live,
    Stop,
    Hangup,
    SessionClosed,
    Sigint,
    CancelRecording,
}

pub fn verify_live(
    supervisor: &mut Supervisor,
    context: &Context,
    log: &mut LogTail,
    request_marker: &mut dyn FnMut(&mut Supervisor, u64) -> Result<()>,
    mut after_exit: impl FnMut(&mut Supervisor, Instant) -> Result<()>,
) -> Result<()> {
    let wait = context.timeout;
    for scenario in [
        Scenario::Live,
        Scenario::Stop,
        Scenario::Hangup,
        Scenario::SessionClosed,
        Scenario::Sigint,
        Scenario::CancelRecording,
    ] {
        let name = format!("opendyv-e2e-{scenario:?}");
        with_mock(wait, MockPeer::new(), None, |runtime, server, peer, token| {
            let base = server.backend_base_url();
            let mut args = vec!["run", "--no-audio", "--no-ice-servers", "--backend-url", &base];
            let draft = supervisor.dir().join("cancelled.json");
            if scenario == Scenario::CancelRecording {
                args.extend(["--record-procedure", "--save-as-procedure", draft.to_str().context("draft path")?]);
            }
            let pid = supervisor.start_with(&name, context.app_bin, args, &[("OPENDYV_ACCESS_TOKEN", token)], None)?;
            supervisor
                .wait_for(wait, "live DataChannel", |_, _| Ok(peer.observation().channel_opened.then_some(())))?;
            check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;
            verify_frame(supervisor, context, peer)?;
            let mut session = LiveSession { runtime, peer, wait, batch: 0, ids: Vec::new() };
            if scenario == Scenario::Live {
                input_verify::verify_input_commands(supervisor, log, &mut session, wait, "live", context.say)?;
                session.commands(supervisor, drawing_updates()?)?;
                verify_frame(supervisor, context, peer)?;
                assert_no_trailing_events_via_barrier(supervisor, log, wait, "live drawings", request_marker)?;
                session.execute_ok(supervisor, "clear", CommandBody::empty(CommandKind::ClearAnnotations))?;
            } else {
                let holds = [("button", "hold left"), ("shift", "hold shift"), ("control", "hold ctrl")];
                let updates =
                    holds.into_iter().map(|(id, line)| Ok(ready(id, parse_dsl_line(line)?))).collect::<Result<_>>()?;
                session.commands(supervisor, updates)?;
                input_verify::expect_shutdown_holds(supervisor, log, wait)?;
            }
            verify_frame(supervisor, context, peer)?;
            assert_no_trailing_events_via_barrier(supervisor, log, wait, "before live shutdown", request_marker)?;
            let seen = peer.observation();
            ensure!(seen.offered_audio == [false] && seen.video.len() == 1, "unexpected media negotiation");
            ensure!(
                !seen.channel_closed
                    && !seen.video[0].closed
                    && seen.connection_state == Some(RTCPeerConnectionState::Connected),
                "peer or video closed before {scenario:?}"
            );
            supervisor.check_daemons()?;
            let until = deadline(wait)?;
            let child = supervisor.expect_daemon_exit(pid)?;
            match scenario {
                Scenario::Live | Scenario::Stop => {
                    session.send_commands(vec![ready("stop", CommandBody::empty(CommandKind::Stop))])?
                }
                Scenario::Hangup => {
                    session.send_commands(vec![ready("hangup", CommandBody::empty(CommandKind::Hangup))])?
                }
                Scenario::SessionClosed => {
                    session.send(PeerAction::session_closed(CloseReason::ServerClosed, "lab complete"))?
                }
                Scenario::Sigint | Scenario::CancelRecording => child.interrupt()?,
            }
            if scenario == Scenario::CancelRecording {
                supervisor.finish_rejected(child, until)?;
                ensure!(!draft.try_exists()?, "cancelled recording saved a draft");
            } else {
                supervisor.finish_expected_daemon(child, until)?;
            }
            expect_closed(supervisor, peer, pid, until)?;
            let seen = peer.observation();
            ensure!(results_complete(&seen, 0, &session.ids)?, "missing live command result");
            for event in &seen.received {
                if let ClientEvent::ComputerCommandResults { results, .. } = event {
                    ensure!(results.iter().all(|r| r.ok), "unsuccessful live command: {results:?}");
                }
            }
            let output = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
            ensure!(!output.contains(token), "live session exposed the synthetic access token");
            let remaining = || until.saturating_duration_since(Instant::now());
            after_exit(supervisor, until)?;
            if scenario != Scenario::Live {
                input_verify::expect_all_released(
                    supervisor,
                    log,
                    remaining(),
                    Button::Left,
                    "ShiftLeft",
                    "ControlLeft",
                    "shutdown releases",
                )?;
            }
            assert_no_trailing_events_via_barrier(supervisor, log, remaining(), "after live shutdown", request_marker)?;
            ensure!(Instant::now() < until, "timed out checking shutdown after {scenario:?}");
            (context.say)(&format!(
                "e2e {scenario:?}: {} results, inputs released, peer and video closed, no workers",
                session.ids.len()
            ));
            Ok(())
        })
        .with_context(|| format!("live scenario {scenario:?}"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observation(results: Value) -> PeerObservation {
        let event = json!({"type":"computer.command.results","event_id":"event1","results":results});
        PeerObservation { command_result_messages: vec![event.to_string().into()], ..Default::default() }
    }

    #[test]
    fn wire_results_require_each_command_id_exactly_once() {
        let ids = ["move".into(), "clear".into()];
        let first = json!({"command_id":"move","status":"succeeded"});
        let second = json!({"command_id":"clear","status":"succeeded"});
        assert!(!results_complete(&observation(json!([first])), 0, &ids).unwrap());
        assert!(results_complete(&observation(json!([second, first])), 0, &ids).unwrap());
        assert!(results_complete(&observation(json!([first, first])), 0, &ids).is_err());
    }

    #[test]
    fn wire_results_reject_legacy_success_and_plain_diagnostic_output() {
        for result in [
            json!({"command_id":"move","ok":true}),
            json!({"command_id":"move","status":"succeeded","output":"dry-run"}),
            json!({"command_id":"move","status":"failed"}),
        ] {
            assert!(results_complete(&observation(json!([result])), 0, &["move".into()]).is_err());
        }
    }
}
