use std::fs;
use std::io;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use dbus::blocking::Connection;
use opendyv_lab::fiducial::Rgb;
use opendyv_lab::mock::{MockPeer, SIGNALING_PATH, TBO_PRIMARY_PATH};
use opendyv_protocol::{ClientEvent, CommandBody, CommandKind, CommandUpdate};
use serde::Deserialize;
use serde_json::Value;

use super::{FILL, LOGICAL, PHYSICAL, describe, devices, screenshot, touches_host};
use crate::capture::{Frame, color_delta};
use crate::e2e::{
    LiveSession, blend, callout_colored, callout_updates, check_requests, cli, count, eraser_updates, expect_closed,
    ready, results_complete, stroke_blue, synthetic_token, veil_updates, verdict, wait_frame, with_mock,
};
use crate::input_verify::InputSession;
use crate::supervisor::{Supervisor, deadline, describe_status, pause};
use crate::{Context, H264_CELL_TOLERANCE, HEIGHT, WIDTH};

const PER_PICTURE: u32 = PHYSICAL.0 / WIDTH;
const CLICK: (u32, u32) = (885, 700);
const PARK: (u32, u32) = (WIDTH - 1, HEIGHT - 1);
const CALLOUT: Area = Area { x: 720..1040, y: 600..HEIGHT };
const VEIL: Area = Area { x: 158..1122, y: 70..218 };
const VEIL_ALPHA: f64 = 128.0 / 255.0;
const SAMPLE_TOLERANCE: u8 = 2;
const STROKE_TOLERANCE: u8 = 48;
const HOLD: Duration = Duration::from_secs(3);
const SHOT_RETRY: Duration = Duration::from_millis(150);
const EXAMPLES: usize = 5;
const OPENED: &str = "Opened a window over the shared display for annotations (xwayland)";
const DREW: &str = "The desktop overlay window drew the annotations";
const OFF_SCREEN: &str = "Annotations stay off your screen (";
const VIDEO_ONLY: &str = "only the shared video shows them";

pub struct Desktop<'a> {
    pub bus: &'a Connection,
    pub baseline: &'a Frame,
    pub target_log: &'a Path,
    pub target_pid: i32,
}

#[derive(Clone)]
struct Area {
    x: Range<u32>,
    y: Range<u32>,
}

impl Area {
    fn contains(&self, x: u32, y: u32) -> bool {
        self.x.contains(&x) && self.y.contains(&y)
    }
}

#[derive(Debug, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
enum Target {
    Size,
    Motion { x: f64, y: f64 },
    Pressed { button: u32, x: f64, y: f64 },
    Released { button: u32, x: f64, y: f64 },
}

#[derive(Debug, Deserialize)]
struct PortalEvent {
    event: String,
    kind: Option<String>,
}

fn sample(frame: &Frame, x: u32, y: u32) -> Rgb {
    frame.pixel(x * PER_PICTURE + PER_PICTURE / 2, y * PER_PICTURE + PER_PICTURE / 2)
}

fn sampled(frame: &Frame, columns: Range<u32>, rows: Range<u32>, test: impl Fn(Rgb) -> bool) -> usize {
    rows.flat_map(|y| columns.clone().map(move |x| (x, y))).filter(|&(x, y)| test(sample(frame, x, y))).count()
}

fn off_fill(frame: &Frame, skip: &Area) -> (usize, Vec<(u32, u32, Rgb)>) {
    let scale = frame.width / WIDTH;
    let mut off = (0..frame.height)
        .flat_map(|y| (0..frame.width).map(move |x| (x, y)))
        .filter(|&(x, y)| !skip.contains(x / scale, y / scale))
        .map(|(x, y)| (x, y, frame.pixel(x, y)))
        .filter(|&(_, _, found)| found != FILL);
    let examples = off.by_ref().take(EXAMPLES).collect::<Vec<_>>();
    (examples.len() + off.count(), examples)
}

fn video_off(frame: &Frame, skip: &[&Area]) -> usize {
    (0..frame.height)
        .flat_map(|y| (0..frame.width).map(move |x| (x, y)))
        .filter(|&(x, y)| !skip.iter().any(|area| area.contains(x, y)))
        .filter(|&(x, y)| color_delta(frame.pixel(x, y), FILL) > H264_CELL_TOLERANCE)
        .count()
}

fn differences(frame: &Frame, baseline: &Frame) -> (usize, Vec<(u32, u32, Rgb)>) {
    if (frame.width, frame.height) != (baseline.width, baseline.height) {
        return (usize::MAX, Vec::new());
    }
    let mut off = (0..frame.height)
        .flat_map(|y| (0..frame.width).map(move |x| (x, y)))
        .map(|(x, y)| (x, y, frame.pixel(x, y)))
        .filter(|&(x, y, found)| found != baseline.pixel(x, y));
    let examples = off.by_ref().take(EXAMPLES).collect::<Vec<_>>();
    (examples.len() + off.count(), examples)
}

fn pointer_area(pointer: (u32, u32)) -> Area {
    Area { x: pointer.0.saturating_sub(4)..pointer.0 + 16, y: pointer.1.saturating_sub(4)..pointer.1 + 20 }
}

fn stroke_neighbours() -> impl Iterator<Item = (u32, u32)> {
    (856..915).step_by(4).flat_map(|x| [(x, 692), (x, 700), (x, 708)])
}

fn veil_samples() -> impl Iterator<Item = (u32, u32)> {
    (200..1081).step_by(40).flat_map(|x| (100..201).step_by(20).map(move |y| (x, y)))
}

fn blended_once(found: Rgb, tolerance: u8) -> bool {
    let once = blend(FILL, Rgb::GREEN, VEIL_ALPHA);
    let twice = blend(once, Rgb::GREEN, VEIL_ALPHA);
    color_delta(found, once) <= tolerance && color_delta(found, once) < color_delta(found, twice)
}

fn desktop_callout(frame: &Frame) -> Result<String, String> {
    let stroke = sampled(frame, 856..915, 700..701, stroke_blue);
    let text = sampled(frame, 850..960, 660..684, callout_colored);
    let (off, examples) = off_fill(frame, &CALLOUT);
    let report = format!(
        "{stroke}/59 stroke samples blue on y=700, {text} callout samples at (850, 660), \
         {off} pixels off the fill elsewhere {examples:?}"
    );
    verdict(stroke == 59 && text >= 40 && off == 0, report)
}

fn desktop_erased(frame: &Frame) -> Result<String, String> {
    let stroke = sampled(frame, 850..925, 696..705, stroke_blue);
    let changed = stroke_neighbours().filter(|&(x, y)| sample(frame, x, y) != FILL).count();
    let text = sampled(frame, 850..960, 660..684, callout_colored);
    let (off, examples) = off_fill(frame, &CALLOUT);
    let report = format!(
        "after erasing, {stroke} stroke samples left, {changed} samples off the fill on and beside the stroke row, \
         {text} callout samples at (850, 660), {off} pixels off the fill elsewhere {examples:?}"
    );
    verdict(stroke == 0 && changed == 0 && text >= 40 && off == 0, report)
}

fn veil_misses(read: impl Fn(u32, u32) -> Rgb, tolerance: u8) -> (usize, usize, Vec<(u32, u32, Rgb)>) {
    let mut wrong =
        veil_samples().map(|(x, y)| (x, y, read(x, y))).filter(|&(_, _, found)| !blended_once(found, tolerance));
    let examples = wrong.by_ref().take(EXAMPLES).collect::<Vec<_>>();
    let missed = examples.len() + wrong.count();
    (veil_samples().count() - missed, missed, examples)
}

fn desktop_veil(frame: &Frame) -> Result<String, String> {
    let (blended, missed, wrong) = veil_misses(|x, y| sample(frame, x, y), SAMPLE_TOLERANCE);
    let (off, examples) = off_fill(frame, &VEIL);
    let report = format!(
        "{blended} of {} veil samples blended once {wrong:?}, {off} pixels off the fill elsewhere {examples:?}",
        blended + missed
    );
    verdict(missed == 0 && off == 0, report)
}

fn desktop_baseline(frame: &Frame, baseline: &Frame) -> Result<String, String> {
    match differences(frame, baseline) {
        (0, _) => Ok(format!("{}x{} frame pixel-identical to the baseline", frame.width, frame.height)),
        (off, examples) => Err(format!("{off} pixels differ from the baseline {examples:?}")),
    }
}

fn video_clean(frame: &Frame, pointer: &Area) -> Result<String, String> {
    let off = video_off(frame, &[pointer]);
    verdict(off == 0, format!("{off} pixels off the fill, pointer excluded"))
}

fn video_callout(frame: &Frame, pointer: &Area) -> Result<String, String> {
    let stroke = count(frame, 856..915, 700..701, stroke_blue);
    let text = count(frame, 850..960, 660..684, callout_colored);
    let stray = count(frame, 780..848, 640..700, callout_colored) + count(frame, 850..960, 620..656, callout_colored);
    let off = video_off(frame, &[&CALLOUT, pointer]);
    let report = format!(
        "{stroke}/59 stroke pixels blue on y=700, {text} callout pixels at (850, 660), {stray} outside it, \
         {off} pixels off the fill elsewhere"
    );
    verdict(stroke == 59 && text >= 40 && stray == 0 && off == 0, report)
}

fn video_erased(frame: &Frame, pointer: &Area) -> Result<String, String> {
    let stroke = count(frame, 850..925, 696..705, stroke_blue);
    let changed = stroke_neighbours().filter(|&(x, y)| color_delta(frame.pixel(x, y), FILL) > STROKE_TOLERANCE).count();
    let text = count(frame, 850..960, 660..684, callout_colored);
    let off = video_off(frame, &[&CALLOUT, pointer]);
    let report = format!(
        "after erasing, {stroke} stroke pixels left, {changed} changed pixels on and beside the stroke row, \
         {text} callout pixels at (850, 660), {off} pixels off the fill elsewhere"
    );
    verdict(stroke == 0 && changed == 0 && text >= 40 && off == 0, report)
}

fn video_veil(frame: &Frame, pointer: &Area) -> Result<String, String> {
    let (blended, missed, wrong) = veil_misses(|x, y| frame.pixel(x, y), H264_CELL_TOLERANCE);
    let off = video_off(frame, &[&VEIL, pointer]);
    let report = format!(
        "{blended} of {} veil pixels blended once {wrong:?}, {off} pixels off the fill elsewhere",
        blended + missed
    );
    verdict(missed == 0 && off == 0, report)
}

fn grab(bus: &Connection, path: &Path) -> Result<Frame> {
    match fs::remove_file(path) {
        Err(error) if error.kind() != io::ErrorKind::NotFound => return Err(error.into()),
        _ => {}
    }
    let frame = screenshot(bus, path)?;
    ensure!((frame.width, frame.height) == PHYSICAL, "Shell.Screenshot returned {}x{}", frame.width, frame.height);
    Ok(frame)
}

fn wait_desktop(
    supervisor: &mut Supervisor,
    context: &Context,
    desktop: &Desktop,
    what: &str,
    check: &dyn Fn(&Frame) -> Result<String, String>,
) -> Result<String> {
    let path = supervisor.dir().join("desktop.png");
    let mut last = String::from("no screenshot yet");
    let found = supervisor.wait_for(context.timeout, what, |_, _| {
        Ok(match check(&grab(desktop.bus, &path)?) {
            Ok(report) => Some(report),
            Err(mismatch) => {
                last = mismatch;
                pause(SHOT_RETRY)?;
                None
            }
        })
    });
    let report = found.with_context(|| format!("last screenshot: {last} (saved at {})", path.display()))?;
    (context.say)(&format!("desktop (Shell.Screenshot): {report}"));
    Ok(report)
}

fn never_on_desktop(
    supervisor: &mut Supervisor,
    desktop: &Desktop,
    check: &dyn Fn(&Frame) -> Result<String, String>,
) -> Result<(usize, String)> {
    let path = supervisor.dir().join("desktop.png");
    let until = Instant::now() + HOLD;
    let mut shots = 0;
    let mut last = String::new();
    while Instant::now() < until || shots == 0 {
        supervisor.check_daemons()?;
        let frame = grab(desktop.bus, &path)?;
        shots += 1;
        match check(&frame) {
            Ok(report) => bail!("the desktop check passed without a desktop overlay: {report}"),
            Err(mismatch) => last = mismatch,
        }
        desktop_baseline(&frame, desktop.baseline).map_err(|report| {
            anyhow::anyhow!("the screen changed without a desktop overlay: {report} (saved at {})", path.display())
        })?;
        pause(SHOT_RETRY)?;
    }
    Ok((shots, last))
}

fn video(
    supervisor: &mut Supervisor,
    context: &Context,
    peer: &MockPeer,
    pointer: (u32, u32),
    what: &str,
    check: fn(&Frame, &Area) -> Result<String, String>,
) -> Result<()> {
    let area = pointer_area(pointer);
    wait_frame(supervisor, context, peer, what, &|frame| {
        ensure!((frame.width, frame.height) == (WIDTH, HEIGHT), "decoded {}x{}", frame.width, frame.height);
        Ok(check(frame, &area))
    })
}

fn target_events(log: &Path) -> Result<Vec<Target>> {
    let text = match fs::read_to_string(log) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error.into()),
    };
    text.split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n'))
        .map(|line| serde_json::from_str(line).with_context(|| format!("cannot parse target event {line}")))
        .collect()
}

fn logical(point: (u32, u32)) -> (f64, f64) {
    let per = f64::from(LOGICAL.0) / f64::from(WIDTH);
    (f64::from(point.0) * per, f64::from(point.1) * per)
}

fn near(x: f64, y: f64, at: (f64, f64)) -> bool {
    (x - at.0).abs() <= 1.0 && (y - at.1).abs() <= 1.0
}

fn wait_motion(
    supervisor: &mut Supervisor,
    context: &Context,
    log: &Path,
    seen: usize,
    point: (u32, u32),
) -> Result<usize> {
    let at = logical(point);
    supervisor.wait_for(context.timeout, &format!("the target to see the pointer at {at:?}"), |_, _| {
        let events = target_events(log)?;
        let arrived = events[seen..].iter().any(|event| matches!(*event, Target::Motion { x, y } if near(x, y, at)));
        Ok(arrived.then_some(events.len()))
    })
}

fn wait_click(supervisor: &mut Supervisor, context: &Context, log: &Path, seen: usize, at: (f64, f64)) -> Result<()> {
    supervisor.wait_for(context.timeout, &format!("the target to see a left click at {at:?}"), |_, _| {
        let events = target_events(log)?;
        let clicks: Vec<_> = events[seen..]
            .iter()
            .filter(|event| matches!(event, Target::Pressed { .. } | Target::Released { .. }))
            .collect();
        match clicks.as_slice() {
            [] | [Target::Pressed { .. }] => Ok(None),
            [Target::Pressed { button: 1, x: px, y: py }, Target::Released { button: 1, x: rx, y: ry }]
                if near(*px, *py, at) && near(*rx, *ry, at) =>
            {
                Ok(Some(()))
            }
            other => bail!("expected one left press and release at {at:?} on the target, got {other:?}"),
        }
    })
}

fn focus_unchanged(desktop: &Desktop) -> Result<String> {
    let shell = describe(desktop.bus)?.context("GNOME Shell stopped answering")?;
    let window = shell.focus.context("no window has focus")?;
    ensure!(
        window.pid == desktop.target_pid
            && window.client == "wayland"
            && window.fullscreen
            && (window.x, window.y, window.width, window.height) == (0, 0, LOGICAL.0, LOGICAL.1),
        "focus moved off the target: {window:?}"
    );
    Ok(window.title.unwrap_or_default())
}

fn pointer(desktop: &Desktop) -> Result<(u32, u32)> {
    let shell = describe(desktop.bus)?.context("GNOME Shell stopped answering")?;
    let (x, y) = shell.pointer.context("the lab script has no virtual pointer")?;
    let per = f64::from(LOGICAL.0) / f64::from(WIDTH);
    Ok(((x / per).floor() as u32, (y / per).floor() as u32))
}

fn isolated(context: &Context, when: &str) -> Result<()> {
    let opened = devices()?;
    let host: Vec<_> = opened.iter().filter(|path| touches_host(path)).collect();
    ensure!(host.is_empty(), "{when}, the session holds host input or display devices open: {host:?}");
    (context.say)(&format!("isolation: {when}, no session process holds an input or KMS device open"));
    Ok(())
}

fn again(updates: Vec<CommandUpdate>) -> Vec<CommandUpdate> {
    updates.into_iter().map(|update| CommandUpdate { id: format!("{}-again", update.id), ..update }).collect()
}

fn session_log(supervisor: &Supervisor, name: &str, token: &str) -> Result<String> {
    let log = fs::read_to_string(supervisor.dir().join("logs").join(format!("{name}.log")))?;
    ensure!(!log.contains(token), "{name} exposed the synthetic access token");
    Ok(log)
}

fn all_succeeded(peer: &MockPeer, ids: &[String]) -> Result<usize> {
    let seen = peer.observation();
    ensure!(results_complete(&seen, 0, ids)?, "missing command results");
    for event in &seen.received {
        if let ClientEvent::ComputerCommandResults { results, .. } = event {
            ensure!(results.iter().all(|r| r.ok), "unsuccessful command: {results:?}");
        }
    }
    Ok(ids.len())
}

fn start_session(
    supervisor: &mut Supervisor,
    context: &Context,
    name: &str,
    base: &str,
    token: &str,
    without_xwayland: bool,
) -> Result<i32> {
    let args = ["run", "--no-audio", "--no-ice-servers", "--backend-url", base];
    let display = if without_xwayland { supervisor.remove_env("DISPLAY") } else { None };
    let started = supervisor.start_with(name, context.app_bin, args, &[("OPENDYV_ACCESS_TOKEN", token)], None);
    if let Some(display) = display {
        supervisor.set_env("DISPLAY", display);
    }
    started
}

fn stop(
    supervisor: &mut Supervisor,
    session: &mut LiveSession,
    peer: &MockPeer,
    pid: i32,
    wait: Duration,
) -> Result<()> {
    let child = supervisor.expect_daemon_exit(pid)?;
    let until = deadline(wait)?;
    session.send_commands(vec![ready("stop", CommandBody::empty(CommandKind::Stop))])?;
    supervisor.finish_expected_daemon(child, until)?;
    expect_closed(supervisor, peer, pid, until)
}

/// Draws through the XWayland overlay window and checks the screen, the shared video and the
/// target beneath the drawings.
pub fn overlay(supervisor: &mut Supervisor, context: &Context, desktop: &Desktop) -> Result<()> {
    let wait = context.timeout;
    let name = "opendyv-gnome-overlay";
    with_mock(wait, MockPeer::new(), None, |runtime, server, peer, token| {
        let base = server.backend_base_url();
        let pid = start_session(supervisor, context, name, &base, token, false)?;
        supervisor.wait_for(wait, "live DataChannel", |_, _| Ok(peer.observation().channel_opened.then_some(())))?;
        check_requests(server, 0, &[(TBO_PRIMARY_PATH, 200), (SIGNALING_PATH, 200)])?;
        let parked = pointer(desktop)?;
        video(supervisor, context, peer, parked, "the target fill in a decoded screen frame", video_clean)?;
        let mut session = LiveSession::new(runtime, peer, wait);

        session.commands(supervisor, callout_updates()?)?;
        video(
            supervisor,
            context,
            peer,
            parked,
            "the #216 callout and pen stroke in a decoded screen frame",
            video_callout,
        )?;
        wait_desktop(supervisor, context, desktop, "the #216 callout and pen stroke on the screen", &desktop_callout)?;
        focus_unchanged(desktop)?;

        let seen = target_events(desktop.target_log)?.len();
        session.execute_dsl_ok(supervisor, "move-over-callout", &format!("move {},{}", CLICK.0, CLICK.1))?;
        let seen = wait_motion(supervisor, context, desktop.target_log, seen, CLICK)?;
        session.execute_dsl_ok(supervisor, "click-through-callout", "click")?;
        wait_click(supervisor, context, desktop.target_log, seen, logical(CLICK))?;
        let title = focus_unchanged(desktop)?;
        let at = logical(CLICK);
        (context.say)(&format!(
            "click-through: a left click on the pen stroke at ({}, {}) reached {title} beneath it at ({}, {}) logical; \
             it kept focus",
            CLICK.0, CLICK.1, at.0, at.1
        ));
        isolated(context, "with the overlay window and portal input live")?;
        let seen = target_events(desktop.target_log)?.len();
        session.execute_dsl_ok(supervisor, "park-pointer", &format!("move {},{}", PARK.0, PARK.1))?;
        wait_motion(supervisor, context, desktop.target_log, seen, PARK)?;
        let parked = pointer(desktop)?;

        session.commands(supervisor, eraser_updates()?)?;
        video(
            supervisor,
            context,
            peer,
            parked,
            "the #216 pen stroke erased beside its callout in a decoded screen frame",
            video_erased,
        )?;
        wait_desktop(
            supervisor,
            context,
            desktop,
            "the #216 pen stroke erased beside its callout on the screen",
            &desktop_erased,
        )?;

        session.execute_ok(supervisor, "clear-callout", CommandBody::empty(CommandKind::ClearAnnotations))?;
        video(supervisor, context, peer, parked, "a cleared decoded screen frame", video_clean)?;
        wait_desktop(supervisor, context, desktop, "the screen cleared to the baseline", &|frame| {
            desktop_baseline(frame, desktop.baseline)
        })?;

        session.commands(supervisor, veil_updates()?)?;
        video(
            supervisor,
            context,
            peer,
            parked,
            "the half-transparent veil blended once in a decoded screen frame",
            video_veil,
        )?;
        wait_desktop(
            supervisor,
            context,
            desktop,
            "the half-transparent veil blended once on the screen",
            &desktop_veil,
        )?;
        session.execute_ok(supervisor, "clear-veil", CommandBody::empty(CommandKind::ClearAnnotations))?;
        wait_desktop(supervisor, context, desktop, "the screen cleared to the baseline", &|frame| {
            desktop_baseline(frame, desktop.baseline)
        })?;

        session.commands(supervisor, again(callout_updates()?))?;
        wait_desktop(supervisor, context, desktop, "the #216 callout drawn again before shutdown", &desktop_callout)?;
        stop(supervisor, &mut session, peer, pid, wait)?;
        let results = all_succeeded(peer, &session.ids)?;
        let log = session_log(supervisor, name, token)?;
        ensure!(
            log.contains(OPENED) && log.contains(DREW),
            "the session did not hand its annotations to the XWayland overlay window"
        );
        wait_desktop(supervisor, context, desktop, "the screen back to the baseline after shutdown", &|frame| {
            desktop_baseline(frame, desktop.baseline)
        })?;
        (context.say)(&format!(
            "overlay session: {results} results succeeded, the xwayland window opened, drew and closed with the session, \
             peer and video closed, no workers"
        ));
        Ok(())
    })
}

/// Without XWayland the overlay has no backend: the video still carries the drawings, every ink
/// command still succeeds, and the desktop check must fail.
pub fn missing_backend(supervisor: &mut Supervisor, context: &Context, desktop: &Desktop) -> Result<()> {
    let wait = context.timeout;
    let name = "opendyv-gnome-no-overlay";
    with_mock(wait, MockPeer::new(), None, |runtime, server, peer, token| {
        let base = server.backend_base_url();
        let pid = start_session(supervisor, context, name, &base, token, true)?;
        supervisor.wait_for(wait, "live DataChannel", |_, _| Ok(peer.observation().channel_opened.then_some(())))?;
        let parked = pointer(desktop)?;
        video(supervisor, context, peer, parked, "the target fill in a decoded screen frame", video_clean)?;
        let mut session = LiveSession::new(runtime, peer, wait);
        session.commands(supervisor, callout_updates()?)?;
        let acknowledged = session.ids.len();
        video(
            supervisor,
            context,
            peer,
            parked,
            "the #216 callout and pen stroke painted into a decoded screen frame",
            video_callout,
        )?;
        let (shots, last) = never_on_desktop(supervisor, desktop, &desktop_callout)?;
        (context.say)(&format!(
            "missing backend: {acknowledged}/{acknowledged} ink commands acknowledged and the video carries the drawings, \
             but the desktop check failed on all {shots} screenshots over {HOLD:?} as it must: {last}"
        ));
        stop(supervisor, &mut session, peer, pid, wait)?;
        all_succeeded(peer, &session.ids)?;
        let log = session_log(supervisor, name, token)?;
        let line = log
            .lines()
            .find(|line| line.contains(OFF_SCREEN))
            .context("the session did not say why the drawings stay off the screen")?;
        ensure!(
            line.contains(VIDEO_ONLY) && !log.contains(OPENED) && !log.contains(DREW),
            "the session without XWayland claims a desktop overlay: {line}"
        );
        (context.say)(&format!(
            "missing backend: the session logged {:?}",
            &line[line.find(OFF_SCREEN).unwrap_or(0)..]
        ));
        Ok(())
    })
}

pub fn doctor(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let output = cli(supervisor, context, &["doctor", "--json"], &synthetic_token()?)?;
    ensure!(output.success(), "doctor failed ({}): {}", describe_status(output.status), output.stderr);
    let report: Value = serde_json::from_slice(&output.stdout).context("invalid doctor JSON")?;
    let platform = &report["platform"];
    ensure!(
        platform["desktop_annotations"] == serde_json::json!({"status": "available", "backend": "xwayland"}),
        "doctor did not find the xwayland screen overlay: {}",
        platform["desktop_annotations"]
    );
    ensure!(
        platform["os"] == "linux"
            && platform["display_server"] == "wayland"
            && platform["display_coordinate_space"] == "logical"
            && platform["input_backend"] == "linux_wayland_portal",
        "unexpected doctor platform: {platform}"
    );
    let displays = platform["displays"].as_array().context("missing displays")?;
    ensure!(
        displays.len() == 1
            && displays[0]["width"] == LOGICAL.0
            && displays[0]["height"] == LOGICAL.1
            && displays[0]["is_primary"] == true,
        "unexpected doctor displays: {displays:?}"
    );
    for check in ["capture", "input"] {
        let readiness = &report["readiness"][check];
        ensure!(readiness["status"] == "ready", "doctor {check} not ready: {readiness}");
    }
    (context.say)(&format!(
        "doctor: linux wayland logical {}x{}, portal capture and linux_wayland_portal input ready, xwayland overlay",
        LOGICAL.0, LOGICAL.1
    ));
    Ok(())
}

pub fn picker_fallback(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let config_dir = supervisor.dir().join("gnome-picker-config");
    fs::create_dir_all(&config_dir)?;
    let config_env = config_dir.to_string_lossy().into_owned();
    let until = deadline(context.timeout)?;
    let output = supervisor.try_run_named_with(
        "privacy-pick-gnome",
        context.app_bin,
        ["privacy", "pick", "--block", "--json"],
        &[("OPENDYV_CONFIG_DIR", &config_env)],
        until,
    )?;
    ensure!(
        !output.success(),
        "expected GNOME Wayland `privacy pick` to exit nonzero with unsupported fallback, got success: {}",
        output.stdout_text()
    );
    let report: Value = serde_json::from_slice(&output.stdout).context("invalid privacy pick JSON on GNOME")?;
    ensure!(report["outcome"] == "unsupported", "unexpected GNOME pick outcome: {report}");
    ensure!(report["saved"] == false, "GNOME unsupported pick must not save preferences: {report}");
    let fallback = &report["fallback"];
    let portal = &fallback["portal_window_lens"];
    ensure!(
        portal["command"] == "opendyv run --app-lens portal",
        "unexpected portal fallback command on GNOME: {portal}"
    );
    ensure!(
        portal["note"].as_str().is_some_and(|note| !note.is_empty()),
        "expected GNOME ScreenCast portal fallback note: {portal}"
    );
    let apps = fallback["apps"].as_array().context("missing fallback apps array on GNOME")?;
    ensure!(!apps.is_empty(), "expected local running/desktop fallback apps on GNOME");
    ensure!(!config_dir.join("preferences.json").exists(), "GNOME unsupported pick must not create preferences.json");
    (context.say)(&format!(
        "picker (gnome): exited promptly with unsupported fallback (portal_available={}, apps={}) and zero preference edits",
        portal["available"],
        apps.len()
    ));
    Ok(())
}

/// Every portal session the runs opened was closed by the time they ended.
pub fn portal_closed(supervisor: &mut Supervisor, context: &Context, log: &PathBuf) -> Result<()> {
    let events = supervisor.wait_for(context.timeout, "the lab portal to close every session", |_, _| {
        let events =
            fs::read_to_string(log)?.lines().map(serde_json::from_str::<PortalEvent>).collect::<Result<Vec<_>, _>>()?;
        let opened = events.iter().filter(|e| e.event == "created").count();
        let closed = events.iter().filter(|e| e.event == "closed").count();
        Ok((opened > 0 && opened == closed).then_some(events))
    })?;
    let errors: Vec<_> = events.iter().filter(|e| e.event == "error").collect();
    ensure!(errors.is_empty(), "the lab portal failed requests: {errors:?}");
    let count = |kind: &str| events.iter().filter(|e| e.event == "closed" && e.kind.as_deref() == Some(kind)).count();
    (context.say)(&format!(
        "portal: {} screen cast and {} remote desktop sessions opened through xdg-desktop-portal, all closed",
        count("screencast"),
        count("remote-desktop")
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(width: u32, height: u32, paint: impl Fn(u32, u32) -> Rgb) -> Frame {
        let pixels = (0..height).flat_map(|y| (0..width).map(move |x| (x, y))).map(|(x, y)| paint(x, y)).collect();
        Frame::new(width, height, pixels).unwrap()
    }

    #[test]
    fn a_picture_pixel_is_read_from_the_middle_of_its_physical_block() {
        let screen = frame(PHYSICAL.0, PHYSICAL.1, |x, y| if (x, y) == (2656, 2101) { Rgb::BLUE } else { FILL });
        assert_eq!(sample(&screen, 885, 700), Rgb::BLUE);
        assert_eq!(logical(CLICK), (2124.0, 1680.0));
    }

    #[test]
    fn a_blank_screen_fails_the_desktop_callout_check() {
        let screen = frame(PHYSICAL.0, PHYSICAL.1, |_, _| FILL);
        let report = desktop_callout(&screen).unwrap_err();
        assert!(report.starts_with("0/59 stroke samples blue"), "{report}");
        assert!(desktop_baseline(&screen, &screen).is_ok());
    }

    #[test]
    fn a_veil_painted_twice_is_not_blended_once() {
        let once = blend(FILL, Rgb::GREEN, VEIL_ALPHA);
        assert!(blended_once(once, SAMPLE_TOLERANCE));
        assert!(!blended_once(blend(once, Rgb::GREEN, VEIL_ALPHA), H264_CELL_TOLERANCE));
        assert!(!blended_once(FILL, H264_CELL_TOLERANCE));
    }

    #[test]
    fn a_missing_veil_counts_every_sample_as_missed() {
        let screen = frame(PHYSICAL.0, PHYSICAL.1, |_, _| FILL);
        let report = desktop_veil(&screen).unwrap_err();
        assert!(report.starts_with("0 of 138 veil samples blended once"), "{report}");
    }
}
