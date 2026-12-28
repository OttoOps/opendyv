use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context as _, Result, ensure};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use opendyv_lab::fiducial::{Cell, Pattern, Rgb};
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

use crate::capture::{Frame, cell_mean, color_delta, compare_cells_except, compare_cells_tolerant};
use crate::expect::LogTail;
use crate::input_verify::{self, InputSession, all_desktop_input_commands, assert_no_trailing_events_via_barrier};
use crate::supervisor::{Supervisor, ToolOutput, deadline, describe_status, process_group_empty};
use crate::{Context, H264_CELL_TOLERANCE, HEIGHT, WIDTH};

pub mod fork;
pub mod ghost;
pub mod interrupt;
pub mod mcp;
pub mod privacy;
pub mod privacy_controls;
pub mod privacy_live;
pub mod procedure;

pub(crate) fn synthetic_token() -> Result<String> {
    let exp = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs() + 3600;
    let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"none","typ":"JWT"}"#);
    let payload = URL_SAFE_NO_PAD.encode(json!({"exp": exp}).to_string());
    Ok(format!("{header}.{payload}."))
}

pub(crate) fn cli(supervisor: &mut Supervisor, context: &Context, args: &[&str], token: &str) -> Result<ToolOutput> {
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
    let (display, space, backend, overlay) = match session {
        DisplayServer::X11 => {
            ensure!(platform["linux"]["x11"]["xtest_available"] == true, "XTEST unavailable");
            ("x11", "physical", "enigo", "x11")
        }
        DisplayServer::Wayland => {
            ensure!(platform["linux"]["portal"]["libei_socket_reachable"] == true, "lab EIS unreachable");
            ("wayland", "logical", "linux_wayland_portal", "wlr-layer-shell")
        }
        _ => anyhow::bail!("unsupported lab session {session:?}"),
    };
    ensure!(
        platform["desktop_annotations"] == serde_json::json!({"status": "available", "backend": overlay}),
        "doctor did not find the {overlay} screen overlay: {}",
        platform["desktop_annotations"]
    );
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
    let tracking = &report["privacy"]["window_tracking"];
    let source = match session {
        DisplayServer::X11 => {
            ensure!(tracking.get("limits").is_none(), "X11 window tracking has no limits: {tracking}");
            "x11"
        }
        _ => {
            let limits = tracking["limits"].as_array().map_or(0, Vec::len);
            ensure!(limits == 2, "sway window tracking names its two limits: {tracking}");
            "sway"
        }
    };
    ensure!(
        tracking["capability"] == "full" && tracking["source"] == source,
        "doctor must report full {source} window tracking: {tracking}"
    );
    ensure!(
        report["auth"]["authenticated"] == true && report["auth"]["source"] == "env_var",
        "doctor did not recognize synthetic environment auth"
    );
    (context.say)(&format!(
        "e2e doctor: linux {display} {space} {WIDTH}x{HEIGHT}, capture, {backend} and auth ready, {source} window tracking full, {overlay} overlay"
    ));
    Ok(())
}

fn doctor_tracking(supervisor: &mut Supervisor, context: &Context) -> Result<Value> {
    let output = cli(supervisor, context, &["doctor", "--json"], &synthetic_token()?)?;
    ensure!(output.success(), "doctor failed ({}): {}", describe_status(output.status), output.stderr);
    let report: Value = serde_json::from_slice(&output.stdout).context("invalid doctor JSON")?;
    Ok(report["privacy"]["window_tracking"].clone())
}

/// A Wayland session without sway IPC reads no windows, the same way every time, and never falls
/// back to X11. A `$SWAYSOCK` that another process serves is refused.
pub fn doctor_without_sway_ipc(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let swaysock = supervisor.remove_env("SWAYSOCK").context("the sway session has no $SWAYSOCK")?;
    let first = doctor_tracking(supervisor, context);
    let second = doctor_tracking(supervisor, context);
    let stray = supervisor.dir().join("stray-sway-ipc.sock");
    let listener = std::os::unix::net::UnixListener::bind(&stray).context("cannot bind a stray sway socket")?;
    supervisor.set_env("SWAYSOCK", &stray);
    let foreign = doctor_tracking(supervisor, context);
    supervisor.set_env("SWAYSOCK", swaysock);
    drop(listener);
    let (first, second, foreign) = (first?, second?, foreign?);
    ensure!(first == second, "window tracking must answer the same way twice: {first} then {second}");
    ensure!(
        first["capability"] == "unavailable"
            && first.get("source").is_none()
            && first["reason"].as_str().is_some_and(|reason| reason.contains("--ghost")),
        "a Wayland session without a geometry IPC must report unavailable with the alternatives: {first}"
    );
    ensure!(
        foreign["capability"] == "unavailable"
            && foreign["source"] == "sway"
            && foreign["reason"].as_str().is_some_and(|reason| reason.contains("another compositor")),
        "a $SWAYSOCK served by another process must be refused: {foreign}"
    );
    (context.say)(
        "e2e doctor: without $SWAYSOCK window tracking is unavailable and names the alternatives, the same both times; a stray $SWAYSOCK is refused",
    );
    Ok(())
}

pub(crate) fn check_requests(server: &MockServer, start: usize, expected: &[(&str, u16)]) -> Result<()> {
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
    ready_json(&command["type"], command)
}

fn ready_json(id: &Value, command: &Value) -> serde_json::Result<CommandUpdate> {
    serde_json::from_value(json!({"op":"ready", "id":id, "command":command}))
}

pub(crate) fn callout_updates() -> serde_json::Result<Vec<CommandUpdate>> {
    [
        ("callout", json!({"type":"ink","ink":{"tool":"text1","gesture":"stroke","points":[{"x":850,"y":660}],"text":"Click here"}})),
        (
            "pen",
            json!({"type":"ink","ink":{"tool":"pen","gesture":"stroke","points":[{"x":850,"y":700},{"x":920,"y":700}],"color":"#0000ff"}}),
        ),
    ]
    .iter()
    .map(|(id, command)| ready_json(&json!(id), command))
    .collect()
}

pub(crate) fn veil_updates() -> serde_json::Result<Vec<CommandUpdate>> {
    let veil = json!({"type":"fill","x":0.125,"y":0.1,"size":[0.75,0.2],"style":{"color":"#00ff0080"}});
    Ok(vec![ready_json(&json!("veil"), &veil)?])
}

pub(crate) fn eraser_updates() -> serde_json::Result<Vec<CommandUpdate>> {
    let eraser =
        json!({"type":"ink","ink":{"tool":"eraser","gesture":"stroke","points":[{"x":840,"y":700},{"x":930,"y":700}]}});
    Ok(vec![ready_json(&json!("eraser"), &eraser)?])
}

pub(crate) fn ready(id: &str, command: CommandBody) -> CommandUpdate {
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

pub(crate) fn results_complete(seen: &PeerObservation, start: usize, ids: &[String]) -> Result<bool> {
    results_complete_with_confirm_ids(seen, start, ids, &HashSet::new())
}

pub(crate) fn results_complete_with_confirm_ids(
    seen: &PeerObservation,
    start: usize,
    ids: &[String],
    confirm_ids: &HashSet<String>,
) -> Result<bool> {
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
            let expected = if confirm_ids.contains(id) {
                json!({"command_id": id, "status": "succeeded", "output": {"review": "continued"}})
            } else {
                json!({"command_id": id, "status": "succeeded"})
            };
            ensure!(*result == expected, "unexpected wire result: {result}");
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

pub(crate) type FrameCheck<'a> = &'a dyn Fn(&Frame) -> Result<Result<String, String>>;

pub(crate) fn wait_frame(
    supervisor: &mut Supervisor,
    context: &Context,
    peer: &MockPeer,
    what: &str,
    check: FrameCheck,
) -> Result<()> {
    let mut checked = peer.observation().video.first().map_or(0, |v| v.frames);
    let mut last = format!("no decoded frame after frame {checked}");
    let found = supervisor.wait_for(context.timeout, what, |_, _| {
        let seen = peer.observation();
        let Some(video) = seen.video.first() else { return Ok(None) };
        ensure!(
            seen.video.len() == 1 && video.track_id == VIDEO_TRACK_ID && !video.closed,
            "expected one live screen track"
        );
        ensure!(video.error_count == 0, "screen decode failed: {:?}", video.errors);
        if video.frames <= checked {
            return Ok(None);
        }
        checked = video.frames;
        ensure!(video.mime_type.eq_ignore_ascii_case("video/H264"), "unexpected codec {}", video.mime_type);
        let frame = video.rgb.as_ref().context("missing decoded RGB")?;
        Ok(match check(frame)? {
            Ok(report) => Some((video.frames, report)),
            Err(mismatch) => {
                last = format!("last frame {}: {mismatch}", video.frames);
                None
            }
        })
    });
    let (frame_number, report) = found.with_context(|| last.clone())?;
    (context.say)(&format!("e2e H.264 frame {frame_number}: {report}"));
    Ok(())
}

pub(crate) fn verdict(matches: bool, report: String) -> Result<String, String> {
    if matches { Ok(report) } else { Err(report) }
}

fn verify_frame(supervisor: &mut Supervisor, context: &Context, peer: &MockPeer) -> Result<()> {
    let pattern = Pattern::new(WIDTH, HEIGHT).unwrap();
    wait_frame(supervisor, context, peer, "a decoded screen frame matching the fiducial", &|frame| {
        let comparison = compare_cells_tolerant(frame, &pattern, H264_CELL_TOLERANCE)?;
        Ok(verdict(comparison.matches(), comparison.to_string()))
    })
}

fn verify_drawings(supervisor: &mut Supervisor, context: &Context, peer: &MockPeer) -> Result<()> {
    let pattern = Pattern::new(WIDTH, HEIGHT).unwrap();
    let magenta = Rgb::new(255, 0, 255);
    wait_frame(supervisor, context, peer, "the drawn fill in a decoded screen frame", &|frame| {
        let filled = (1..=2).flat_map(|row| (2..=13).map(move |column| Cell { column, row }));
        let off: Vec<_> = filled
            .map(|cell| (cell, cell_mean(frame, &pattern, cell)))
            .filter(|(_, found)| color_delta(*found, magenta) > H264_CELL_TOLERANCE)
            .collect();
        Ok(verdict(off.is_empty(), format!("{} of 24 fill cells off magenta {off:?}", off.len())))
    })
}

pub(crate) fn count(
    frame: &Frame,
    columns: std::ops::Range<u32>,
    rows: std::ops::Range<u32>,
    test: impl Fn(Rgb) -> bool,
) -> usize {
    rows.flat_map(|y| columns.clone().map(move |x| (x, y))).filter(|&(x, y)| test(frame.pixel(x, y))).count()
}

pub(crate) fn stroke_blue(p: Rgb) -> bool {
    p.b > 160 && p.r < 100 && p.g < 100
}

pub(crate) fn callout_colored(p: Rgb) -> bool {
    p.b > 150 && p.g > 100 && p.r < 140
}

fn verify_callout(supervisor: &mut Supervisor, context: &Context, peer: &MockPeer) -> Result<()> {
    let pattern = Pattern::new(WIDTH, HEIGHT).unwrap();
    let touched = |cell: Cell| cell.row >= 8 && (9..=12).contains(&cell.column);
    wait_frame(supervisor, context, peer, "the #216 callout and pen stroke in a decoded screen frame", &|frame| {
        let stroke = count(frame, 856..915, 700..701, stroke_blue);
        let near: Vec<_> = (856..915)
            .step_by(4)
            .flat_map(|x| [(x, 692), (x, 708)])
            .filter(|&(x, y)| color_delta(frame.pixel(x, y), pattern.color_at(x, y).unwrap()) > 48)
            .collect();
        let text = count(frame, 850..960, 660..684, callout_colored);
        let stray =
            count(frame, 780..848, 640..700, callout_colored) + count(frame, 850..960, 620..656, callout_colored);
        let rest = compare_cells_except(frame, &pattern, H264_CELL_TOLERANCE, touched)?;
        let report = format!(
            "{stroke}/59 stroke pixels blue on y=700, {} changed pixels beside it, {text} callout pixels at (850, 660), \
             {stray} outside it, {rest}",
            near.len()
        );
        Ok(verdict(stroke == 59 && near.is_empty() && text >= 40 && stray == 0 && rest.matches(), report))
    })
}

pub type ScreenCapture = fn(&mut Supervisor, Instant, &Path) -> Result<Frame>;

fn verify_desktop_callout(supervisor: &mut Supervisor, context: &Context, screen: ScreenCapture) -> Result<()> {
    let path = supervisor.dir().join("desktop-callout.ppm");
    let mut last = String::new();
    let report = supervisor
        .wait_for(context.timeout, "the #216 callout and pen stroke on the local screen", |supervisor, until| {
            let frame = screen(supervisor, until, &path)?;
            let stroke = count(&frame, 856..915, 700..701, stroke_blue);
            let text = count(&frame, 850..960, 660..684, callout_colored);
            last = format!("{stroke}/59 stroke pixels blue on y=700, {text} callout pixels at (850, 660)");
            Ok((stroke == 59 && text >= 40).then(|| last.clone()))
        })
        .with_context(|| format!("last screen: {last}"))?;
    (context.say)(&format!("desktop overlay: {report} on the local screen"));
    Ok(())
}

pub(crate) fn blend(base: Rgb, paint: Rgb, alpha: f64) -> Rgb {
    let mix = |b: u8, p: u8| (f64::from(b) * (1.0 - alpha) + f64::from(p) * alpha).round() as u8;
    Rgb::new(mix(base.r, paint.r), mix(base.g, paint.g), mix(base.b, paint.b))
}

fn verify_veil_once(supervisor: &mut Supervisor, context: &Context, peer: &MockPeer) -> Result<()> {
    let pattern = Pattern::new(WIDTH, HEIGHT).unwrap();
    let alpha = 128.0 / 255.0;
    wait_frame(supervisor, context, peer, "the half-transparent veil drawn once in a decoded screen frame", &|frame| {
        let cells = (1..=2).flat_map(|row| (2..=13).map(move |column| Cell { column, row }));
        let mut off = Vec::new();
        let mut checked = 0;
        for cell in cells.filter(|&cell| pattern.cell_color(cell) != Rgb::GREEN) {
            checked += 1;
            let found = cell_mean(frame, &pattern, cell);
            let once = blend(pattern.cell_color(cell), Rgb::GREEN, alpha);
            let twice = blend(once, Rgb::GREEN, alpha);
            if color_delta(found, once) > H264_CELL_TOLERANCE || color_delta(found, once) >= color_delta(found, twice) {
                off.push((cell, found, once));
            }
        }
        Ok(verdict(off.is_empty(), format!("{} of {checked} veiled cells not blended once {off:?}", off.len())))
    })
}

fn verify_stroke_erased(supervisor: &mut Supervisor, context: &Context, peer: &MockPeer) -> Result<()> {
    let pattern = Pattern::new(WIDTH, HEIGHT).unwrap();
    let touched = |cell: Cell| cell.row >= 8 && (9..=12).contains(&cell.column);
    wait_frame(
        supervisor,
        context,
        peer,
        "the #216 pen stroke erased beside its callout in a decoded screen frame",
        &|frame| {
            let stroke = count(frame, 850..925, 696..705, stroke_blue);
            let changed: Vec<_> = (856..915)
                .step_by(4)
                .flat_map(|x| [(x, 692), (x, 700), (x, 708)])
                .filter(|&(x, y)| color_delta(frame.pixel(x, y), pattern.color_at(x, y).unwrap()) > 48)
                .collect();
            let text = count(frame, 850..960, 660..684, callout_colored);
            let rest = compare_cells_except(frame, &pattern, H264_CELL_TOLERANCE, touched)?;
            let report = format!(
                "after erasing, {stroke} stroke pixels left, {} changed pixels on and beside the stroke row, \
             {text} callout pixels at (850, 660), {rest}",
                changed.len()
            );
            Ok(verdict(stroke == 0 && changed.is_empty() && text >= 40 && rest.matches(), report))
        },
    )
}

fn verify_callout_cleared(supervisor: &mut Supervisor, context: &Context, peer: &MockPeer) -> Result<()> {
    let pattern = Pattern::new(WIDTH, HEIGHT).unwrap();
    wait_frame(
        supervisor,
        context,
        peer,
        "the #216 callout and pen stroke cleared from a decoded screen frame",
        &|frame| {
            let stroke = count(frame, 850..925, 696..705, stroke_blue);
            let text = count(frame, 780..960, 620..700, callout_colored);
            let grid = compare_cells_tolerant(frame, &pattern, H264_CELL_TOLERANCE)?;
            let report = format!("after clear, {stroke} stroke pixels and {text} callout pixels left, {grid}");
            Ok(verdict(stroke == 0 && text == 0 && grid.matches(), report))
        },
    )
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

pub(crate) fn with_mock<T>(
    wait: Duration,
    peer: MockPeer,
    account: Option<&str>,
    run: impl FnOnce(&Runtime, &MockServer, &MockPeer, &str) -> Result<T>,
) -> Result<T> {
    with_mocks(wait, std::slice::from_ref(&peer), account, |runtime, servers, token| {
        run(runtime, &servers[0], &peer, token)
    })
}

fn with_mocks<T>(
    wait: Duration,
    peers: &[MockPeer],
    account: Option<&str>,
    run: impl FnOnce(&Runtime, &[MockServer], &str) -> Result<T>,
) -> Result<T> {
    let token = synthetic_token()?;
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build()?;
    let mut servers = Vec::new();
    for peer in peers {
        servers.push(runtime.block_on(MockServer::start(MockConfig {
            answerer: Arc::new(peer.clone()),
            expected_token: Some(token.clone()),
            expected_account_id: account.map(str::to_owned),
            ..Default::default()
        }))?);
    }
    let outcome = run(&runtime, &servers, &token);
    let shutdown = runtime.block_on(async {
        timeout(wait, async {
            for (peer, server) in peers.iter().zip(servers) {
                peer.shutdown().await;
                server.shutdown().await;
            }
        })
        .await
    });
    runtime.shutdown_timeout(wait);
    shutdown.context("timed out shutting down session mock")?;
    outcome
}

pub(crate) fn expect_closed(supervisor: &mut Supervisor, peer: &MockPeer, pid: i32, until: Instant) -> Result<()> {
    supervisor.wait_for(
        until.saturating_duration_since(Instant::now()),
        "workers to exit and WebRTC to close",
        |_, _| {
            let seen = peer.observation();
            ensure!(!seen.connection_failed, "WebRTC connection failed before peer cleanup");
            ensure!(
                seen.video.iter().all(|v| v.error_count == 0),
                "video decode or frame check failed during shutdown: {:?}",
                seen.video.iter().filter(|v| v.error_count > 0).map(|v| &v.errors).collect::<Vec<_>>()
            );
            Ok((process_group_empty(pid)?
                && seen.channel_closed
                && seen.connection_state == Some(RTCPeerConnectionState::Closed)
                && seen.video.iter().all(|v| v.closed))
            .then_some(()))
        },
    )
}

pub(crate) struct LiveSession<'a> {
    runtime: &'a Runtime,
    peer: &'a MockPeer,
    wait: Duration,
    batch: u64,
    pub(crate) ids: Vec<String>,
    confirm_ids: HashSet<String>,
}

impl<'a> LiveSession<'a> {
    pub(crate) fn new(runtime: &'a Runtime, peer: &'a MockPeer, wait: Duration) -> Self {
        Self { runtime, peer, wait, batch: 0, ids: Vec::new(), confirm_ids: HashSet::new() }
    }

    pub(crate) fn send(&self, action: PeerAction) -> Result<()> {
        self.runtime.block_on(async { timeout(self.wait, self.peer.act(vec![action])).await? })
    }

    pub(crate) fn send_commands(&mut self, updates: Vec<CommandUpdate>) -> Result<()> {
        self.batch += 1;
        for update in &updates {
            if update.command.as_ref().is_some_and(|cmd| cmd.kind == CommandKind::Confirm) {
                self.confirm_ids.insert(update.id.clone());
            }
        }
        self.ids.extend(updates.iter().map(|u| u.id.clone()));
        self.send(PeerAction::commands(self.batch, updates))
    }

    pub(crate) fn commands(&mut self, supervisor: &mut Supervisor, updates: Vec<CommandUpdate>) -> Result<()> {
        self.send_commands(updates)?;
        self.wait_results(supervisor)
    }

    pub(crate) fn results_complete(&self, seen: &PeerObservation) -> Result<bool> {
        results_complete_with_confirm_ids(seen, 0, &self.ids, &self.confirm_ids)
    }

    fn wait_results(&self, supervisor: &mut Supervisor) -> Result<()> {
        supervisor.wait_for(self.wait, "live command results", |_, _| {
            Ok(self.results_complete(&self.peer.observation())?.then_some(()))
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
    screen: ScreenCapture,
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
            let mut session = LiveSession::new(runtime, peer, wait);
            if scenario == Scenario::Live {
                input_verify::verify_input_commands(supervisor, log, &mut session, wait, "live", context.say)?;
                session.commands(supervisor, drawing_updates()?)?;
                verify_drawings(supervisor, context, peer)?;
                assert_no_trailing_events_via_barrier(supervisor, log, wait, "live drawings", request_marker)?;
                session.execute_ok(supervisor, "clear", CommandBody::empty(CommandKind::ClearAnnotations))?;
                verify_frame(supervisor, context, peer)?;
                session.commands(supervisor, callout_updates()?)?;
                verify_callout(supervisor, context, peer)?;
                verify_desktop_callout(supervisor, context, screen)?;
                session.execute_dsl_ok(supervisor, "move-over-callout", "move 885,700")?;
                input_verify::expect_move(supervisor, log, wait, 885.0, 700.0)?;
                session.execute_dsl_ok(supervisor, "click-through-callout", "click")?;
                input_verify::expect_click(supervisor, log, wait, Button::Left, 885.0, 700.0, 1)?;
                (context.say)(
                    "desktop overlay: a click on the pen stroke at (885, 700) reached opendyv-lab beneath it",
                );
                session.commands(supervisor, eraser_updates()?)?;
                verify_stroke_erased(supervisor, context, peer)?;
                session.execute_ok(supervisor, "clear-callout", CommandBody::empty(CommandKind::ClearAnnotations))?;
                verify_callout_cleared(supervisor, context, peer)?;
                session.commands(supervisor, veil_updates()?)?;
                verify_veil_once(supervisor, context, peer)?;
                session.execute_ok(supervisor, "clear-veil", CommandBody::empty(CommandKind::ClearAnnotations))?;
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
            if scenario == Scenario::Live {
                ensure!(
                    output.contains("Opened a window over the shared display for annotations")
                        && output.contains("The desktop overlay window drew the annotations"),
                    "the live session did not hand its annotations to the desktop overlay window"
                );
            }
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
            json!({"command_id":"move","status":"succeeded","output":{"review":"continued"}}),
            json!({"command_id":"move","status":"failed"}),
        ] {
            assert!(results_complete(&observation(json!([result])), 0, &["move".into()]).is_err());
        }
    }

    #[test]
    fn wire_results_require_review_continued_only_on_confirm_commands() {
        let confirm_ids: HashSet<String> = ["ask".into()].into_iter().collect();
        let ids = ["ask".into(), "move".into()];
        let valid = json!([
            {"command_id": "ask", "status": "succeeded", "output": {"review": "continued"}},
            {"command_id": "move", "status": "succeeded"}
        ]);
        assert!(results_complete_with_confirm_ids(&observation(valid), 0, &ids, &confirm_ids).unwrap());

        for bad in [
            json!([
                {"command_id": "ask", "status": "succeeded"},
                {"command_id": "move", "status": "succeeded"}
            ]),
            json!([
                {"command_id": "ask", "status": "succeeded", "output": {"approved": true}},
                {"command_id": "move", "status": "succeeded"}
            ]),
            json!([
                {"command_id": "ask", "status": "succeeded", "output": {"review": "continued"}},
                {"command_id": "move", "status": "succeeded", "output": {"review": "continued"}}
            ]),
        ] {
            assert!(results_complete_with_confirm_ids(&observation(bad), 0, &ids, &confirm_ids).is_err());
        }
    }
}
