use std::collections::HashMap;
use std::ffi::{CString, OsStr};
use std::fs;
use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
use opendyv_lab::record::{Button, Event, Modifiers, Record, ScrollUnit};
use opendyv_platform::{
    DesktopCommandExecutor, DisplayInfo, DisplayServer, ExecutorConfig, InputBackendKind, OverlayState,
    PlatformDiagnostics, collect_diagnostics, detect_display_server, detect_input_backend, list_displays_detailed,
    primary_display,
};
use opendyv_protocol::{
    ClientEvent, CommandBody, CommandExecutionResult, CommandKind, CommandPoint, CommandUpdate, CommandUpdateOp,
    parse_dsl_line,
};
use serde::{Deserialize, Serialize};

use crate::expect::LogTail;
use crate::supervisor::{Supervisor, check_interrupt, configure_child_isolation, deadline, pause};
use crate::{Context, HEIGHT, WIDTH};

static NEXT_SOCKET_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_BARRIER_ID: AtomicU64 = AtomicU64::new(1);
static NEXT_PROBE_ID: AtomicU64 = AtomicU64::new(1);

/// Sends an ordered barrier marker request to `opendyv-lab`'s `--barrier-sock` and waits until the
/// lab has queued the user event onto its main event loop.
pub fn send_lab_marker(sock: &Path, marker_id: u64) -> Result<()> {
    let mut stream = UnixStream::connect(sock)
        .with_context(|| format!("cannot connect to opendyv-lab barrier socket {}", sock.display()))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    writeln!(stream, "{marker_id}").context("cannot write marker id to barrier socket")?;
    stream.flush().context("cannot flush barrier socket")?;
    let mut reply = String::new();
    BufReader::new(stream).read_line(&mut reply).context("cannot read barrier acknowledgment")?;
    ensure!(reply.trim() == "ok", "unexpected opendyv-lab barrier acknowledgment: {:?}", reply.trim());
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbeReady {
    pub display_server: DisplayServer,
    pub detected_backend: Option<InputBackendKind>,
    pub executor_backend: InputBackendKind,
    pub display: DisplayInfo,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum ProbeRequest {
    Execute { id: String, cmd: Box<CommandBody> },
    ExecuteDsl { id: String, line: String },
    ReleaseAll,
    Shutdown,
    CancelDuringSleep { id: String, sleep_ms: u64, cancel_after_ms: u64 },
    DropAndExit,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ProbeResponse {
    Ready(ProbeReady),
    Result(CommandExecutionResult),
    Ok,
    Error { message: String },
}

pub fn parse_force_backend(raw: &str) -> Result<InputBackendKind> {
    match raw {
        "enigo" => Ok(InputBackendKind::Enigo),
        "linux_wayland_portal" => Ok(InputBackendKind::LinuxWaylandPortal),
        "linux_ydotool" => Ok(InputBackendKind::LinuxYdotool),
        "linux_perfuncted" => Ok(InputBackendKind::LinuxPerfuncted),
        "unavailable" => Ok(InputBackendKind::Unavailable),
        "dry_run" => Ok(InputBackendKind::DryRun),
        other => bail!("unknown force-backend value: {other}"),
    }
}

fn backend_cli_name(backend: InputBackendKind) -> &'static str {
    match backend {
        InputBackendKind::Enigo => "enigo",
        InputBackendKind::LinuxWaylandPortal => "linux_wayland_portal",
        InputBackendKind::LinuxYdotool => "linux_ydotool",
        InputBackendKind::LinuxPerfuncted => "linux_perfuncted",
        InputBackendKind::Unavailable => "unavailable",
        InputBackendKind::DryRun => "dry_run",
    }
}

/// Child-side entrypoint for `opendyv-lab-smoke probe-diagnostics`.
pub fn run_probe_diagnostics() -> ExitCode {
    let diag = collect_diagnostics();
    if let Err(err) = serde_json::to_writer(std::io::stdout(), &diag) {
        eprintln!("cannot serialize diagnostics probe: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

/// Parent-side helper to run `opendyv-lab-smoke probe-diagnostics` inside the isolated session env.
pub fn probe_diagnostics(supervisor: &mut Supervisor, until: Instant) -> Result<PlatformDiagnostics> {
    let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for diagnostics probe")?;
    let output = supervisor.run_named("probe-diagnostics", exe, ["probe-diagnostics"], until)?;
    serde_json::from_slice(&output.stdout).context("cannot parse diagnostics probe JSON")
}

/// Child-side entrypoint for `opendyv-lab-smoke probe-input`.
pub fn run_probe_input(control_socket: &Path, dry_run: bool, force_backend: Option<InputBackendKind>) -> ExitCode {
    match run_probe_input_inner(control_socket, dry_run, force_backend) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("probe-input failed: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_probe_input_inner(control_socket: &Path, dry_run: bool, force_backend: Option<InputBackendKind>) -> Result<()> {
    let stream = UnixStream::connect(control_socket)
        .with_context(|| format!("cannot connect to probe control socket {}", control_socket.display()))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut writer = stream;

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("cannot build Tokio runtime for probe-input")?;

    let display_server = detect_display_server();
    let detected_backend = (!dry_run).then(|| force_backend.unwrap_or_else(|| detect_input_backend(display_server)));
    let display = if dry_run {
        primary_display().unwrap_or(DisplayInfo {
            id: 0,
            name: "Fallback".into(),
            x: 0,
            y: 0,
            width: WIDTH,
            height: HEIGHT,
            scale_factor: 1.0,
            is_primary: true,
        })
    } else {
        list_displays_detailed()
            .context("list_displays_detailed failed in probe-input")?
            .primary_for_input_backend(detected_backend.expect("checked non-dry-run"))
            .context("primary_for_input_backend failed in probe-input")?
    };

    let overlay = Arc::new(OverlayState::new());
    let executor = DesktopCommandExecutor::new(
        ExecutorConfig { dry_run, display: display.clone(), force_backend: detected_backend },
        overlay,
    )
    .context("DesktopCommandExecutor::new failed in probe-input")?;

    let ready = ProbeResponse::Ready(ProbeReady {
        display_server,
        detected_backend,
        executor_backend: executor.backend(),
        display,
    });
    write_json_line(&mut writer, &ready)?;

    let mut executor = Some(executor);
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader.read_line(&mut line).context("cannot read request from control socket")?;
        if n == 0 {
            break;
        }
        let req: ProbeRequest =
            serde_json::from_str(line.trim_end()).with_context(|| format!("invalid probe request: {line}"))?;

        match req {
            ProbeRequest::Execute { id, cmd } => {
                let exec = executor.as_ref().context("executor already dropped")?;
                let res = rt.block_on(exec.execute(&id, &cmd));
                write_json_line(&mut writer, &ProbeResponse::Result(res))?;
            }
            ProbeRequest::ExecuteDsl { id, line } => {
                let resp = match parse_dsl_line(&line) {
                    Ok(cmd) => {
                        let exec = executor.as_ref().context("executor already dropped")?;
                        ProbeResponse::Result(rt.block_on(exec.execute(&id, &cmd)))
                    }
                    Err(err) => ProbeResponse::Error { message: err.to_string() },
                };
                write_json_line(&mut writer, &resp)?;
            }
            ProbeRequest::ReleaseAll => {
                let exec = executor.as_ref().context("executor already dropped")?;
                let resp = match rt.block_on(exec.release_all()) {
                    Ok(()) => ProbeResponse::Ok,
                    Err(err) => ProbeResponse::Error { message: err.to_string() },
                };
                write_json_line(&mut writer, &resp)?;
            }
            ProbeRequest::Shutdown => {
                let exec = executor.as_ref().context("executor already dropped")?;
                let resp = match rt.block_on(exec.shutdown()) {
                    Ok(()) => ProbeResponse::Ok,
                    Err(err) => ProbeResponse::Error { message: err.to_string() },
                };
                write_json_line(&mut writer, &resp)?;
            }
            ProbeRequest::CancelDuringSleep { id, sleep_ms, cancel_after_ms } => {
                let exec = executor.as_ref().context("executor already dropped")?;
                let mut cmd = CommandBody::empty(CommandKind::Sleep);
                cmd.ms = Some(sleep_ms);
                let res = rt.block_on(async {
                    let (tx, rx) = tokio::sync::watch::channel(false);
                    let trigger = tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(cancel_after_ms)).await;
                        let _ = tx.send(true);
                    });
                    let out = exec.execute_cancellable(&id, &cmd, Some(&rx)).await;
                    let _ = trigger.await;
                    out
                });
                write_json_line(&mut writer, &ProbeResponse::Result(res))?;
            }
            ProbeRequest::DropAndExit => {
                // Intentionally drop `DesktopCommandExecutor` without calling `release_all()` or
                // `shutdown()` so its `Drop` safety net must deterministically release held inputs.
                drop(executor.take());
                write_json_line(&mut writer, &ProbeResponse::Ok)?;
                break;
            }
        }
    }

    Ok(())
}

fn write_json_line<T: Serialize>(writer: &mut UnixStream, value: &T) -> Result<()> {
    let mut line = serde_json::to_string(value)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).context("cannot write to probe control socket")?;
    writer.flush().context("cannot flush probe control socket")
}

pub struct ProbeSession {
    pid: i32,
    socket_path: PathBuf,
    reader: BufReader<UnixStream>,
    writer: UnixStream,
    timeout: Duration,
    pub ready: ProbeReady,
}

impl ProbeSession {
    pub fn start(
        supervisor: &mut Supervisor,
        name: &str,
        dry_run: bool,
        force_backend: Option<InputBackendKind>,
        extra_env: &[(&str, &str)],
        timeout: Duration,
    ) -> Result<Self> {
        let runtime = PathBuf::from(supervisor.env("XDG_RUNTIME_DIR").context("no XDG_RUNTIME_DIR")?);
        let seq = NEXT_SOCKET_ID.fetch_add(1, Ordering::Relaxed);
        let socket_path = runtime.join(format!("input-probe-{seq}.sock"));
        let _ = fs::remove_file(&socket_path);
        let listener = UnixListener::bind(&socket_path)
            .with_context(|| format!("cannot bind probe control socket {}", socket_path.display()))?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for probe-input")?;
        let mut args: Vec<std::ffi::OsString> =
            vec!["probe-input".into(), "--control-socket".into(), socket_path.as_os_str().to_owned()];
        if dry_run {
            args.push("--dry-run".into());
        }
        if let Some(forced) = force_backend {
            args.push("--force-backend".into());
            args.push(backend_cli_name(forced).into());
        }
        let pid = supervisor.start_with(name, exe, args.iter().map(AsRef::<OsStr>::as_ref), extra_env, None)?;

        let stream = supervisor.wait_for(timeout, &format!("{name} to connect"), |_, _| match listener.accept() {
            Ok((stream, _)) => Ok(Some(stream)),
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(err) => Err(err).context("cannot accept probe control socket"),
        })?;
        drop(listener);
        stream.set_nonblocking(false)?;
        stream.set_read_timeout(Some(Duration::from_millis(50)))?;
        stream.set_write_timeout(Some(timeout))?;

        let reader = BufReader::new(stream.try_clone()?);
        let mut session = Self {
            pid,
            socket_path,
            reader,
            writer: stream,
            timeout,
            ready: ProbeReady {
                display_server: DisplayServer::Headless,
                detected_backend: None,
                executor_backend: InputBackendKind::DryRun,
                display: DisplayInfo {
                    id: 0,
                    name: String::new(),
                    x: 0,
                    y: 0,
                    width: 0,
                    height: 0,
                    scale_factor: 1.0,
                    is_primary: false,
                },
            },
        };
        let ready = match session.read_response(supervisor, &format!("{name} ready"))? {
            ProbeResponse::Ready(ready) => ready,
            other => bail!("unexpected initial response from {name}: {other:?}"),
        };
        session.ready = ready;
        Ok(session)
    }

    fn read_response(&mut self, supervisor: &mut Supervisor, what: &str) -> Result<ProbeResponse> {
        let until = deadline(self.timeout)?;
        let mut line = String::new();
        loop {
            check_interrupt()?;
            supervisor.check_daemons()?;
            if Instant::now() >= until {
                bail!("timed out waiting for {what}");
            }
            match self.reader.read_line(&mut line) {
                Ok(0) => bail!("probe-input closed control socket while waiting for {what}"),
                Ok(_) if line.ends_with('\n') => {
                    return serde_json::from_str(line.trim_end())
                        .with_context(|| format!("invalid JSON response for {what}: {line}"));
                }
                Ok(_) => {}
                Err(err) if matches!(err.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err).with_context(|| format!("error reading {what}")),
            }
        }
    }

    fn call(&mut self, supervisor: &mut Supervisor, req: &ProbeRequest, what: &str) -> Result<ProbeResponse> {
        write_json_line(&mut self.writer, req)?;
        self.read_response(supervisor, what)
    }

    pub fn execute(
        &mut self,
        supervisor: &mut Supervisor,
        id: &str,
        cmd: CommandBody,
    ) -> Result<CommandExecutionResult> {
        match self.call(supervisor, &ProbeRequest::Execute { id: id.to_owned(), cmd: Box::new(cmd) }, id)? {
            ProbeResponse::Result(res) => Ok(res),
            other => bail!("unexpected response for execute({id}): {other:?}"),
        }
    }

    pub fn execute_ok(&mut self, supervisor: &mut Supervisor, id: &str, cmd: CommandBody) -> Result<()> {
        let res = self.execute(supervisor, id, cmd)?;
        ensure!(res.ok, "command {id} failed: {:?}", res.error);
        Ok(())
    }

    pub fn execute_dsl(&mut self, supervisor: &mut Supervisor, id: &str, line: &str) -> Result<CommandExecutionResult> {
        match self.call(supervisor, &ProbeRequest::ExecuteDsl { id: id.to_owned(), line: line.to_owned() }, id)? {
            ProbeResponse::Result(res) => Ok(res),
            ProbeResponse::Error { message } => bail!("DSL parse error for {id} ({line:?}): {message}"),
            other => bail!("unexpected response for execute_dsl({id}): {other:?}"),
        }
    }

    pub fn execute_dsl_ok(&mut self, supervisor: &mut Supervisor, id: &str, line: &str) -> Result<()> {
        let res = self.execute_dsl(supervisor, id, line)?;
        ensure!(res.ok, "DSL command {id} ({line:?}) failed: {:?}", res.error);
        Ok(())
    }

    pub fn release_all(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        match self.call(supervisor, &ProbeRequest::ReleaseAll, "release_all")? {
            ProbeResponse::Ok => Ok(()),
            ProbeResponse::Error { message } => bail!("release_all failed: {message}"),
            other => bail!("unexpected response for release_all: {other:?}"),
        }
    }

    pub fn shutdown(&mut self, supervisor: &mut Supervisor) -> Result<()> {
        match self.call(supervisor, &ProbeRequest::Shutdown, "shutdown")? {
            ProbeResponse::Ok => Ok(()),
            ProbeResponse::Error { message } => bail!("shutdown failed: {message}"),
            other => bail!("unexpected response for shutdown: {other:?}"),
        }
    }

    pub fn cancel_during_sleep(
        &mut self,
        supervisor: &mut Supervisor,
        id: &str,
        sleep_ms: u64,
        cancel_after_ms: u64,
    ) -> Result<CommandExecutionResult> {
        match self.call(
            supervisor,
            &ProbeRequest::CancelDuringSleep { id: id.to_owned(), sleep_ms, cancel_after_ms },
            id,
        )? {
            ProbeResponse::Result(res) => Ok(res),
            other => bail!("unexpected response for cancel_during_sleep({id}): {other:?}"),
        }
    }

    pub fn drop_and_finish(mut self, supervisor: &mut Supervisor) -> Result<()> {
        // Mark this probe as expecting exit BEFORE sending `DropAndExit` so a fast child exit
        // cannot race `Supervisor::check_daemons()` while the parent reads the buffered `Ok` reply.
        let expected = supervisor.expect_daemon_exit(self.pid)?;
        let resp = self.call(supervisor, &ProbeRequest::DropAndExit, "drop_and_exit")?;
        ensure!(matches!(resp, ProbeResponse::Ok), "unexpected response for drop_and_exit: {resp:?}");
        let _ = self.writer.shutdown(std::net::Shutdown::Both);
        supervisor.finish_expected_daemon(expected, deadline(self.timeout)?)?;
        let _ = fs::remove_file(&self.socket_path);
        Ok(())
    }

    pub fn shutdown_and_finish(mut self, supervisor: &mut Supervisor) -> Result<()> {
        self.shutdown(supervisor)?;
        self.drop_and_finish(supervisor)
    }
}

impl Drop for ProbeSession {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn is_near(actual: f64, expected: f64) -> bool {
    (actual - expected).abs() <= 0.5
}

fn at_xy(x: Option<f64>, y: Option<f64>, ex: f64, ey: f64) -> bool {
    matches!((x, y), (Some(ax), Some(ay)) if is_near(ax, ex) && is_near(ay, ey))
}

fn is_modifier_code(code: &str) -> bool {
    matches!(
        code,
        "ShiftLeft"
            | "ShiftRight"
            | "ControlLeft"
            | "ControlRight"
            | "AltLeft"
            | "AltRight"
            | "SuperLeft"
            | "SuperRight"
            | "MetaLeft"
            | "MetaRight"
    )
}

fn assert_no_trailing_events_via_barrier(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    context: &str,
    request_marker: &mut dyn FnMut(&mut Supervisor, u64) -> Result<()>,
) -> Result<()> {
    let marker_id = NEXT_BARRIER_ID.fetch_add(1, Ordering::Relaxed);
    request_marker(supervisor, marker_id)?;
    let until = deadline(timeout)?;
    let what = format!("ordered marker #{marker_id} for {context}");
    let mut before_barrier = Vec::new();
    loop {
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("timed out after {timeout:?} waiting for {what} (observed {before_barrier:?})");
        }
        let rec = log.pop_next(supervisor, remaining, &what)?;
        if matches!(rec.event, Event::Marker { id } if id == marker_id) {
            break;
        }
        before_barrier.push(rec);
    }
    assert_no_synthetic_input(&before_barrier, context)
}

fn collect_until(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    what: &str,
    mut done: impl FnMut(&[Event]) -> bool,
) -> Result<Vec<Event>> {
    let until = deadline(timeout)?;
    let mut events = Vec::new();
    loop {
        let remaining = until.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            bail!("timed out after {timeout:?} waiting for {what} (observed {events:?})");
        }
        let rec = log.pop_next(supervisor, remaining, what)?;
        events.push(rec.event);
        if done(&events) {
            return Ok(events);
        }
    }
}

fn verify_move_events(events: &[Event], ex: f64, ey: f64) -> Result<()> {
    let mut saw_target = false;
    for ev in events {
        match ev {
            Event::Enter { x, y } | Event::Motion { x, y } => {
                if is_near(*x, ex) && is_near(*y, ey) {
                    saw_target = true;
                }
            }
            Event::Presented { .. } | Event::Modifiers(_) => {}
            other => bail!("unexpected non-pointer event during move to ({ex}, {ey}): {other:?}"),
        }
    }
    ensure!(saw_target, "pointer never reached ({ex}, {ey}); events={events:?}");
    Ok(())
}

fn expect_move(supervisor: &mut Supervisor, log: &mut LogTail, timeout: Duration, ex: f64, ey: f64) -> Result<()> {
    let events = collect_until(supervisor, log, timeout, &format!("pointer at ({ex}, {ey})"), |evs| {
        evs.last().is_some_and(
            |ev| matches!(ev, Event::Enter { x, y } | Event::Motion { x, y } if is_near(*x, ex) && is_near(*y, ey)),
        )
    })?;
    verify_move_events(&events, ex, ey)
}

fn verify_click_events(events: &[Event], expected_button: Button, ex: f64, ey: f64, clicks: usize) -> Result<()> {
    let mut buttons = Vec::new();
    for ev in events {
        match ev {
            Event::Button { button, pressed, x, y } => buttons.push((*button, *pressed, *x, *y)),
            Event::Enter { .. } | Event::Motion { .. } | Event::Presented { .. } | Event::Modifiers(_) => {}
            other => bail!("unexpected non-button event during click {expected_button:?}: {other:?}"),
        }
    }
    ensure!(
        buttons.len() == clicks * 2,
        "expected exactly {} button transitions ({clicks} clicks) for {expected_button:?} at ({ex}, {ey}), got {}: {buttons:?}",
        clicks * 2,
        buttons.len()
    );
    for (idx, (button, pressed, x, y)) in buttons.iter().enumerate() {
        let expect_pressed = idx % 2 == 0;
        ensure!(
            *button == expected_button && *pressed == expect_pressed && at_xy(*x, *y, ex, ey),
            "unexpected button event #{idx} during click: got ({button:?}, pressed={pressed}, x={x:?}, y={y:?}), expected ({expected_button:?}, pressed={expect_pressed}, {ex}, {ey})"
        );
    }
    Ok(())
}

fn expect_click(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    expected_button: Button,
    ex: f64,
    ey: f64,
    clicks: usize,
) -> Result<()> {
    let target_transitions = clicks * 2;
    let events = collect_until(
        supervisor,
        log,
        timeout,
        &format!("{clicks} {expected_button:?} click(s) at ({ex}, {ey})"),
        |evs| {
            let count = evs.iter().filter(|e| matches!(e, Event::Button { .. })).count();
            count >= target_transitions
        },
    )?;
    verify_click_events(&events, expected_button, ex, ey, clicks)
}

fn verify_drag_events(events: &[Event], expected_button: Button, from: (f64, f64), to: (f64, f64)) -> Result<()> {
    let mut press_idx = None;
    let mut release_idx = None;
    let mut from_before_press = false;
    let mut to_between = false;
    let mut button_events = Vec::new();

    for (idx, ev) in events.iter().enumerate() {
        match ev {
            Event::Enter { x, y } | Event::Motion { x, y } => {
                if press_idx.is_none() && is_near(*x, from.0) && is_near(*y, from.1) {
                    from_before_press = true;
                }
                if press_idx.is_some() && release_idx.is_none() && is_near(*x, to.0) && is_near(*y, to.1) {
                    to_between = true;
                }
            }
            Event::Button { button, pressed, x, y } => {
                button_events.push((*button, *pressed, *x, *y));
                if press_idx.is_none() {
                    press_idx = Some(idx);
                } else if release_idx.is_none() {
                    release_idx = Some(idx);
                }
            }
            Event::Presented { .. } | Event::Modifiers(_) => {}
            other => bail!("unexpected event during drag: {other:?}"),
        }
    }

    ensure!(
        button_events.len() == 2
            && button_events[0].0 == expected_button
            && button_events[0].1
            && at_xy(button_events[0].2, button_events[0].3, from.0, from.1)
            && button_events[1].0 == expected_button
            && !button_events[1].1
            && at_xy(button_events[1].2, button_events[1].3, to.0, to.1),
        "unexpected drag button sequence (expected press at {from:?} then release at {to:?}): {button_events:?}"
    );
    ensure!(from_before_press, "pointer did not reach drag origin {from:?} before button press: {events:?}");
    ensure!(to_between, "pointer did not move to drag destination {to:?} while button was held: {events:?}");
    Ok(())
}

fn expect_drag(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    expected_button: Button,
    from: (f64, f64),
    to: (f64, f64),
) -> Result<()> {
    let events = collect_until(supervisor, log, timeout, &format!("drag {from:?} -> {to:?}"), |evs| {
        evs.iter().filter(|e| matches!(e, Event::Button { .. })).count() >= 2
    })?;
    verify_drag_events(&events, expected_button, from, to)
}

fn verify_scroll_events(events: &[Event], expected_dx: f64, expected_dy: f64, at: (f64, f64)) -> Result<()> {
    let mut acc_dx = 0.0f64;
    let mut acc_dy = 0.0f64;
    let mut count = 0usize;
    for ev in events {
        match ev {
            Event::Scroll { unit, dx, dy, x, y } => {
                ensure!(*unit == ScrollUnit::Line, "expected ScrollUnit::Line, got {ev:?}");
                ensure!(at_xy(*x, *y, at.0, at.1), "scroll at wrong coordinates (expected {at:?}): {ev:?}");
                if expected_dx == 0.0 {
                    ensure!(is_near(*dx, 0.0), "unexpected horizontal scroll during vertical scroll: {ev:?}");
                } else {
                    ensure!(*dx * expected_dx >= 0.0, "opposing horizontal scroll sign: {ev:?}");
                }
                if expected_dy == 0.0 {
                    ensure!(is_near(*dy, 0.0), "unexpected vertical scroll during horizontal scroll: {ev:?}");
                } else {
                    ensure!(*dy * expected_dy >= 0.0, "opposing vertical scroll sign: {ev:?}");
                }
                acc_dx += *dx;
                acc_dy += *dy;
                count += 1;
            }
            Event::Presented { .. } | Event::Modifiers(_) => {}
            other => bail!("unexpected non-scroll event during scroll ({expected_dx}, {expected_dy}): {other:?}"),
        }
    }
    ensure!(
        count > 0 && is_near(acc_dx, expected_dx) && is_near(acc_dy, expected_dy),
        "expected cumulative scroll ({expected_dx}, {expected_dy}), got ({acc_dx}, {acc_dy}) across {count} event(s): {events:?}"
    );
    Ok(())
}

fn expect_scroll_delta(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    expected_dx: f64,
    expected_dy: f64,
    at: (f64, f64),
) -> Result<()> {
    let mut events = collect_until(
        supervisor,
        log,
        timeout,
        &format!("scroll delta ({expected_dx}, {expected_dy}) at ({}, {})", at.0, at.1),
        |evs| {
            let (mut dx_sum, mut dy_sum) = (0.0, 0.0);
            for ev in evs {
                if let Event::Scroll { dx, dy, .. } = ev {
                    dx_sum += *dx;
                    dy_sum += *dy;
                }
            }
            is_near(dx_sum, expected_dx) && is_near(dy_sum, expected_dy)
        },
    )?;
    pause(Duration::from_millis(120))?;
    events.extend(log.drain(supervisor)?.into_iter().map(|r| r.event));
    verify_scroll_events(&events, expected_dx, expected_dy, at)
}

fn verify_key_tap_events(
    events: &[Event],
    expected_code: &str,
    expected_key: &str,
    expected_text: Option<&str>,
) -> Result<()> {
    let mut keys = Vec::new();
    for ev in events {
        match ev {
            Event::Key { key, code, text, pressed, repeat } => {
                keys.push((key.as_str(), code.as_str(), text.as_deref(), *pressed, *repeat));
            }
            Event::Presented { .. } | Event::Modifiers(_) => {}
            other => bail!("unexpected non-key event during key tap {expected_code}: {other:?}"),
        }
    }
    ensure!(
        keys.len() == 2
            && keys[0].1 == expected_code
            && keys[0].0 == expected_key
            && expected_text.is_none_or(|t| keys[0].2 == Some(t))
            && keys[0].3
            && !keys[0].4
            && keys[1].1 == expected_code
            && !keys[1].3
            && !keys[1].4,
        "expected exact press+release for {expected_code} ({expected_key}, text={expected_text:?}), got {keys:?}"
    );
    Ok(())
}

fn expect_key_tap(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    expected_code: &str,
    expected_key: &str,
    expected_text: Option<&str>,
) -> Result<()> {
    let events = collect_until(supervisor, log, timeout, &format!("key tap {expected_code}"), |evs| {
        evs.iter().any(|ev| matches!(ev, Event::Key { code, pressed: false, .. } if code == expected_code))
    })?;
    verify_key_tap_events(&events, expected_code, expected_key, expected_text)
}

fn verify_text_events(events: &[Event], expected: &[(&str, &str, Option<&str>)]) -> Result<()> {
    let mut expected_idx = 0usize;
    let mut pending_release: Option<&str> = None;
    let mut last_mods: Option<Modifiers> = None;

    for ev in events {
        match ev {
            Event::Key { key, code, text, pressed, repeat } => {
                ensure!(!repeat, "unexpected key repeat during text entry: {ev:?}");
                if !is_modifier_code(code) {
                    if *pressed {
                        ensure!(
                            pending_release.is_none(),
                            "key {code} pressed before previous key {:?} was released: {events:?}",
                            pending_release
                        );
                        let Some(want) = expected.get(expected_idx) else {
                            bail!("unexpected extra text key press {code} ({key}): {events:?}");
                        };
                        ensure!(
                            code == want.0 && key == want.1 && want.2.is_none_or(|t| text.as_deref() == Some(t)),
                            "text key #{expected_idx} mismatch: got ({code:?}, {key:?}, {text:?}), expected {want:?}"
                        );
                        pending_release = Some(want.0);
                    } else {
                        let Some(want_code) = pending_release.take() else {
                            bail!("unexpected text key release {code} with no key pressed: {events:?}");
                        };
                        ensure!(
                            code == want_code,
                            "expected release of {want_code} for text key #{expected_idx}, got {code}: {events:?}"
                        );
                        expected_idx += 1;
                    }
                }
            }
            Event::Modifiers(m) => last_mods = Some(*m),
            Event::Presented { .. } => {}
            other => bail!("unexpected non-keyboard event during text entry: {other:?}"),
        }
    }

    ensure!(
        expected_idx == expected.len() && pending_release.is_none(),
        "incomplete text sequence: completed {expected_idx}/{} keys, pending_release={pending_release:?}, events={events:?}",
        expected.len()
    );
    if let Some(mods) = last_mods {
        ensure!(
            mods == Modifiers { shift: false, ctrl: false, alt: false, super_key: false },
            "modifiers remained active after text entry: {mods:?}"
        );
    }
    Ok(())
}

fn verify_hotkey_events(
    events: &[Event],
    expected_mod_code: &str,
    expected_key_code: &str,
    expected_key_name: Option<&str>,
    expected_text: Option<&str>,
    check_mod_active: impl Fn(Modifiers) -> bool,
) -> Result<()> {
    let mut active_mods = Modifiers { shift: false, ctrl: false, alt: false, super_key: false };
    let mut key_transitions = Vec::new();
    let mut non_mod_downs = Vec::new();
    let mut saw_mod_active_at_press = false;

    for ev in events {
        match ev {
            Event::Modifiers(m) => active_mods = *m,
            Event::Key { key, code, text, pressed, repeat } => {
                ensure!(!repeat, "unexpected key repeat during hotkey: {ev:?}");
                key_transitions.push((code.as_str(), *pressed));
                if code == expected_mod_code {
                    // Validated by the ordered `key_transitions` check below.
                } else if is_modifier_code(code) {
                    bail!("unexpected modifier {code} during hotkey (expected {expected_mod_code}): {events:?}");
                } else if *pressed {
                    saw_mod_active_at_press = check_mod_active(active_mods);
                    non_mod_downs.push((code.as_str(), key.as_str(), text.as_deref()));
                }
            }
            Event::Presented { .. } => {}
            other => bail!("unexpected non-keyboard event during hotkey: {other:?}"),
        }
    }

    ensure!(
        key_transitions
            == [
                (expected_mod_code, true),
                (expected_key_code, true),
                (expected_key_code, false),
                (expected_mod_code, false),
            ],
        "expected exact hotkey key sequence [({expected_mod_code}, true), ({expected_key_code}, true), ({expected_key_code}, false), ({expected_mod_code}, false)], got {key_transitions:?}"
    );
    ensure!(saw_mod_active_at_press, "expected modifier active when {expected_key_code} was pressed: {events:?}");
    ensure!(
        non_mod_downs.len() == 1
            && non_mod_downs[0].0 == expected_key_code
            && expected_key_name.is_none_or(|k| non_mod_downs[0].1 == k)
            && expected_text.is_none_or(|t| non_mod_downs[0].2 == Some(t)),
        "expected single hotkey press {expected_key_code}, got {non_mod_downs:?}"
    );
    ensure!(
        active_mods == Modifiers { shift: false, ctrl: false, alt: false, super_key: false },
        "modifiers remained active after hotkey: {active_mods:?}"
    );
    Ok(())
}

fn verify_release_events(
    events: &[Event],
    expected_button: Button,
    expected_mod_code: &str,
    expected_key_code: &str,
) -> Result<()> {
    let mut btn_ups = Vec::new();
    let mut key_ups = Vec::new();
    let mut last_mods: Option<Modifiers> = None;

    for ev in events {
        match ev {
            Event::Button { button, pressed, .. } => {
                ensure!(!pressed, "unexpected button press during release: {ev:?}");
                btn_ups.push(*button);
            }
            Event::Key { code, pressed, repeat, .. } => {
                ensure!(!pressed && !repeat, "unexpected key press/repeat during release: {ev:?}");
                key_ups.push(code.as_str());
            }
            Event::Modifiers(m) => last_mods = Some(*m),
            Event::Presented { .. } => {}
            other => bail!("unexpected event during release: {other:?}"),
        }
    }

    ensure!(btn_ups == [expected_button], "expected release of {expected_button:?}, got {btn_ups:?}");
    ensure!(
        key_ups.len() == 2 && key_ups.contains(&expected_mod_code) && key_ups.contains(&expected_key_code),
        "expected releases of [{expected_key_code}, {expected_mod_code}], got {key_ups:?}"
    );
    ensure!(
        last_mods == Some(Modifiers { shift: false, ctrl: false, alt: false, super_key: false }),
        "expected cleared modifiers after release, got {last_mods:?}"
    );
    Ok(())
}

fn expect_all_released(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    expected_button: Button,
    expected_mod_code: &str,
    expected_key_code: &str,
    what: &str,
) -> Result<()> {
    let events = collect_until(supervisor, log, timeout, what, |evs| {
        let btn_up =
            evs.iter().any(|e| matches!(e, Event::Button { button, pressed: false, .. } if *button == expected_button));
        let mod_up =
            evs.iter().any(|e| matches!(e, Event::Key { code, pressed: false, .. } if code == expected_mod_code));
        let key_up =
            evs.iter().any(|e| matches!(e, Event::Key { code, pressed: false, .. } if code == expected_key_code));
        let mods_clear = evs.iter().any(|e| {
            matches!(e, Event::Modifiers(Modifiers { shift: false, ctrl: false, alt: false, super_key: false }))
        });
        btn_up && mod_up && key_up && mods_clear
    })?;
    verify_release_events(&events, expected_button, expected_mod_code, expected_key_code)
}

fn assert_no_synthetic_input(records: &[Record], label: &str) -> Result<()> {
    let input_events: Vec<&Record> = records
        .iter()
        .filter(|r| {
            matches!(
                r.event,
                Event::Enter { .. }
                    | Event::Motion { .. }
                    | Event::Button { .. }
                    | Event::Scroll { .. }
                    | Event::Key { .. }
                    | Event::Modifiers(_)
            )
        })
        .collect();
    ensure!(
        input_events.is_empty(),
        "{label}: expected zero synthetic input events, but target window logged {}: {input_events:?}",
        input_events.len()
    );
    Ok(())
}

/// Builds the full suite of structured desktop commands covering every `CommandKind` input action.
pub fn all_desktop_input_commands() -> Vec<(&'static str, CommandBody)> {
    let mut cmds = Vec::new();

    let mut move_abs = CommandBody::empty(CommandKind::Move);
    move_abs.x = Some(320.0);
    move_abs.y = Some(240.0);
    cmds.push(("move-abs-px", move_abs));

    let mut move_norm = CommandBody::empty(CommandKind::Move);
    move_norm.x = Some(0.5);
    move_norm.y = Some(0.5);
    cmds.push(("move-abs-norm", move_norm));

    let mut move_rel = CommandBody::empty(CommandKind::Move);
    move_rel.x = Some(40.0);
    move_rel.y = Some(-30.0);
    move_rel.relative = Some(true);
    cmds.push(("move-rel", move_rel));

    for (id, button, action, x, y) in [
        ("click-left", "left", None, 250.0, 180.0),
        ("click-right", "right", None, 260.0, 190.0),
        ("click-middle", "middle", None, 270.0, 200.0),
        ("click-double", "left", Some("double"), 280.0, 210.0),
        ("click-triple", "left", Some("triple"), 290.0, 220.0),
    ] {
        let mut click = CommandBody::empty(CommandKind::Click);
        click.button = Some(button.into());
        click.action = action.map(Into::into);
        click.x = Some(x);
        click.y = Some(y);
        cmds.push((id, click));
    }

    let mut drag = CommandBody::empty(CommandKind::Drag);
    drag.button = Some("left".into());
    drag.from = Some(CommandPoint { x: 300.0, y: 250.0 });
    drag.to = Some(CommandPoint { x: 420.0, y: 310.0 });
    cmds.push(("drag", drag));

    let mut scroll_up = CommandBody::empty(CommandKind::Scroll);
    scroll_up.dy = Some(-120.0);
    cmds.push(("scroll-up", scroll_up));

    let mut scroll_down = CommandBody::empty(CommandKind::Scroll);
    scroll_down.dy = Some(240.0);
    cmds.push(("scroll-down", scroll_down));

    let mut scroll_right = CommandBody::empty(CommandKind::Scroll);
    scroll_right.dx = Some(120.0);
    cmds.push(("scroll-right", scroll_right));

    let mut scroll_left = CommandBody::empty(CommandKind::Scroll);
    scroll_left.dx = Some(-120.0);
    cmds.push(("scroll-left", scroll_left));

    let mut text = CommandBody::empty(CommandKind::Text);
    text.text = Some("Hi 42!".into());
    cmds.push(("text", text));

    let mut press = CommandBody::empty(CommandKind::Press);
    press.key = Some("delete".into());
    cmds.push(("press-delete", press));

    let mut hold_btn = CommandBody::empty(CommandKind::Hold);
    hold_btn.button = Some("left".into());
    cmds.push(("hold-btn", hold_btn));

    let mut hold_key = CommandBody::empty(CommandKind::Hold);
    hold_key.key = Some("shift".into());
    cmds.push(("hold-key", hold_key));

    let mut hotkey = CommandBody::empty(CommandKind::Hotkey);
    hotkey.name = Some("ctrl+c".into());
    cmds.push(("hotkey", hotkey));

    cmds.push(("release", CommandBody::empty(CommandKind::Release)));

    cmds
}

pub const ALL_DSL_LINES: &[(&str, &str)] = &[
    ("dsl-move", "move 120,240"),
    ("dsl-click", "click"),
    ("dsl-click-xy", "click 200,150"),
    ("dsl-click-right", "click right"),
    ("dsl-scroll-up", "scroll -120,0"),
    ("dsl-scroll-down", "scroll 120,-120"),
    ("dsl-press-a", "press a"),
    ("dsl-press-delete", "press delete"),
    ("dsl-press-backspace", "press backspace"),
    ("dsl-hold-left", "hold left"),
    ("dsl-hold-shift", "hold shift"),
    ("dsl-hotkey-shift-a", "hotkey shift+a"),
    ("dsl-hotkey-ctrl-c", "hotkey ctrl+c"),
    ("dsl-type", "type dry run 123!"),
    ("dsl-release", "release"),
];

/// Verifies every desktop input command end-to-end through `DesktopCommandExecutor` against the
/// focused `opendyv-lab` target window, asserting exact pointer positions, button sequences, scroll
/// deltas, keystrokes, modifiers, and held-state release in `lab.jsonl`.
pub fn verify_full_input_suite(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    expected_server: DisplayServer,
    expected_backend: InputBackendKind,
    timeout: Duration,
    say: &dyn Fn(&str),
    request_marker: &mut dyn FnMut(&mut Supervisor, u64) -> Result<()>,
) -> Result<()> {
    let label = format!("{expected_backend:?}");
    let pending = log.drain(supervisor)?;
    assert_no_synthetic_input(&pending, &format!("events pending before {label} full suite"))?;

    let mut session = ProbeSession::start(supervisor, "input-full", false, None, &[], timeout)?;
    ensure!(
        session.ready.display_server == expected_server,
        "expected display server {expected_server:?}, got {:?}",
        session.ready.display_server
    );
    ensure!(
        session.ready.executor_backend == expected_backend,
        "expected input backend {expected_backend:?}, got {:?}",
        session.ready.executor_backend
    );

    // 1. Move (absolute pixel, absolute normalized, relative +/-, and DSL move).
    let mut move_px = CommandBody::empty(CommandKind::Move);
    move_px.x = Some(320.0);
    move_px.y = Some(240.0);
    session.execute_ok(supervisor, "move-abs-px", move_px)?;
    expect_move(supervisor, log, timeout, 320.0, 240.0)?;

    let mut move_norm = CommandBody::empty(CommandKind::Move);
    move_norm.x = Some(0.5);
    move_norm.y = Some(0.5);
    session.execute_ok(supervisor, "move-abs-norm", move_norm)?;
    expect_move(supervisor, log, timeout, 640.0, 360.0)?;

    let mut move_rel_1 = CommandBody::empty(CommandKind::Move);
    move_rel_1.x = Some(40.0);
    move_rel_1.y = Some(-30.0);
    move_rel_1.relative = Some(true);
    session.execute_ok(supervisor, "move-rel-pos-neg", move_rel_1)?;
    expect_move(supervisor, log, timeout, 680.0, 330.0)?;

    let mut move_rel_2 = CommandBody::empty(CommandKind::Move);
    move_rel_2.x = Some(-20.0);
    move_rel_2.y = Some(15.0);
    move_rel_2.relative = Some(true);
    session.execute_ok(supervisor, "move-rel-neg-pos", move_rel_2)?;
    expect_move(supervisor, log, timeout, 660.0, 345.0)?;

    session.execute_dsl_ok(supervisor, "dsl-move", "move 250,180")?;
    expect_move(supervisor, log, timeout, 250.0, 180.0)?;
    say(&format!("input ({label}): move abs (pixel + normalized) and rel verified"));

    // 2. Click (left/right/middle + single/double/triple).
    session.execute_dsl_ok(supervisor, "click-left-single", "click")?;
    expect_click(supervisor, log, timeout, Button::Left, 250.0, 180.0, 1)?;

    let mut click_right = CommandBody::empty(CommandKind::Click);
    click_right.button = Some("right".into());
    click_right.x = Some(260.0);
    click_right.y = Some(190.0);
    session.execute_ok(supervisor, "click-right-single", click_right)?;
    expect_click(supervisor, log, timeout, Button::Right, 260.0, 190.0, 1)?;

    let mut click_middle = CommandBody::empty(CommandKind::Click);
    click_middle.button = Some("middle".into());
    click_middle.x = Some(270.0);
    click_middle.y = Some(200.0);
    session.execute_ok(supervisor, "click-middle-single", click_middle)?;
    expect_click(supervisor, log, timeout, Button::Middle, 270.0, 200.0, 1)?;

    let mut click_double = CommandBody::empty(CommandKind::Click);
    click_double.button = Some("left".into());
    click_double.action = Some("double".into());
    click_double.x = Some(280.0);
    click_double.y = Some(210.0);
    session.execute_ok(supervisor, "click-left-double", click_double)?;
    expect_click(supervisor, log, timeout, Button::Left, 280.0, 210.0, 2)?;

    let mut click_triple = CommandBody::empty(CommandKind::Click);
    click_triple.button = Some("left".into());
    click_triple.action = Some("triple".into());
    click_triple.x = Some(290.0);
    click_triple.y = Some(220.0);
    session.execute_ok(supervisor, "click-left-triple", click_triple)?;
    expect_click(supervisor, log, timeout, Button::Left, 290.0, 220.0, 3)?;
    say(&format!("input ({label}): click left/right/middle and single/double/triple verified"));

    // 3. Drag (from -> to with left button held throughout motion).
    let mut drag = CommandBody::empty(CommandKind::Drag);
    drag.button = Some("left".into());
    drag.from = Some(CommandPoint { x: 300.0, y: 250.0 });
    drag.to = Some(CommandPoint { x: 420.0, y: 310.0 });
    session.execute_ok(supervisor, "drag-left", drag)?;
    expect_drag(supervisor, log, timeout, Button::Left, (300.0, 250.0), (420.0, 310.0))?;
    say(&format!("input ({label}): drag (300,250) -> (420,310) verified"));

    // 4. Scroll (+/- dy and +/- dx).
    let mut scroll_up = CommandBody::empty(CommandKind::Scroll);
    scroll_up.dy = Some(-120.0);
    session.execute_ok(supervisor, "scroll-up", scroll_up)?;
    expect_scroll_delta(supervisor, log, timeout, 0.0, 1.0, (420.0, 310.0))?;

    let mut scroll_down = CommandBody::empty(CommandKind::Scroll);
    scroll_down.dy = Some(240.0);
    session.execute_ok(supervisor, "scroll-down-2", scroll_down)?;
    expect_scroll_delta(supervisor, log, timeout, 0.0, -2.0, (420.0, 310.0))?;

    let mut scroll_right = CommandBody::empty(CommandKind::Scroll);
    scroll_right.dx = Some(120.0);
    session.execute_ok(supervisor, "scroll-right", scroll_right)?;
    expect_scroll_delta(supervisor, log, timeout, -1.0, 0.0, (420.0, 310.0))?;

    let mut scroll_left = CommandBody::empty(CommandKind::Scroll);
    scroll_left.dx = Some(-120.0);
    session.execute_ok(supervisor, "scroll-left", scroll_left)?;
    expect_scroll_delta(supervisor, log, timeout, 1.0, 0.0, (420.0, 310.0))?;
    say(&format!("input ({label}): scroll +/-dy and +/-dx verified"));

    // 5. Press (letters + Delete vs Backspace regression + Enter, Tab, ArrowLeft).
    for (id, line, code, key, text) in [
        ("press-a", "press a", "KeyA", "a", Some("a")),
        ("press-delete", "press delete", "Delete", "Delete", None),
        ("press-backspace", "press backspace", "Backspace", "Backspace", None),
        ("press-enter", "press enter", "Enter", "Enter", None),
        ("press-tab", "press tab", "Tab", "Tab", None),
        ("press-arrowleft", "press arrowleft", "ArrowLeft", "ArrowLeft", None),
    ] {
        session.execute_dsl_ok(supervisor, id, line)?;
        expect_key_tap(supervisor, log, timeout, code, key, text)?;
    }
    say(&format!("input ({label}): press (a, Delete, Backspace, Enter, Tab, ArrowLeft) verified"));

    // 6. Text ("Hi 42!"): exact non-modifier keystroke sequence with zero extra keys.
    let expected_text_keys = [
        ("KeyH", "H", Some("H")),
        ("KeyI", "i", Some("i")),
        ("Space", "Space", Some(" ")),
        ("Digit4", "4", Some("4")),
        ("Digit2", "2", Some("2")),
        ("Digit1", "!", Some("!")),
    ];
    session.execute_dsl_ok(supervisor, "text-mixed", "type Hi 42!")?;
    let mut text_events = collect_until(supervisor, log, timeout, "text \"Hi 42!\" completion", |evs| {
        let saw_bang_up = evs.iter().any(|e| matches!(e, Event::Key { code, pressed: false, .. } if code == "Digit1"));
        let mods_clear = evs
            .iter()
            .rev()
            .find_map(|e| match e {
                Event::Modifiers(m) => {
                    Some(*m == Modifiers { shift: false, ctrl: false, alt: false, super_key: false })
                }
                _ => None,
            })
            .unwrap_or(false);
        saw_bang_up && mods_clear
    })?;
    pause(Duration::from_millis(80))?;
    text_events.extend(log.drain(supervisor)?.into_iter().map(|r| r.event));
    verify_text_events(&text_events, &expected_text_keys)?;
    say(&format!("input ({label}): text \"Hi 42!\" verified"));

    // 7. Hold + release via DSL (verifies `hold left` presses Left mouse button, not ArrowLeft).
    session.execute_dsl_ok(supervisor, "dsl-hold-left", "hold left")?;
    let hold_btn_events = collect_until(supervisor, log, timeout, "hold left button press", |evs| {
        evs.iter().any(|e| matches!(e, Event::Button { button: Button::Left, pressed: true, .. }))
    })?;
    ensure!(
        hold_btn_events.iter().all(|e| !matches!(e, Event::Key { .. })),
        "`hold left` erroneously emitted key event(s): {hold_btn_events:?}"
    );
    ensure!(
        hold_btn_events.iter().filter(|e| matches!(e, Event::Button { .. })).count() == 1,
        "expected exactly one button event for `hold left`, got {hold_btn_events:?}"
    );

    session.execute_dsl_ok(supervisor, "dsl-hold-shift", "hold shift")?;
    let hold_shift_events = collect_until(supervisor, log, timeout, "hold shift modifier active", |evs| {
        let key_down = evs.iter().any(|e| matches!(e, Event::Key { code, pressed: true, .. } if code == "ShiftLeft"));
        let mod_on = evs.iter().any(|e| {
            matches!(e, Event::Modifiers(Modifiers { shift: true, ctrl: false, alt: false, super_key: false }))
        });
        key_down && mod_on
    })?;
    ensure!(
        hold_shift_events.iter().all(|e| !matches!(e, Event::Button { .. })),
        "unexpected button event during `hold shift`: {hold_shift_events:?}"
    );

    session.execute_dsl_ok(supervisor, "dsl-hold-b", "hold b")?;
    let hold_b_events = collect_until(supervisor, log, timeout, "hold key B pressed", |evs| {
        evs.iter().any(
            |e| matches!(e, Event::Key { code, key, pressed: true, repeat: false, .. } if code == "KeyB" && key == "B"),
        )
    })?;
    ensure!(
        hold_b_events.iter().filter(|e| matches!(e, Event::Key { .. })).count() == 1,
        "expected exactly one key event for `hold b`, got {hold_b_events:?}"
    );

    session.execute_dsl_ok(supervisor, "dsl-release", "release")?;
    expect_all_released(
        supervisor,
        log,
        timeout,
        Button::Left,
        "ShiftLeft",
        "KeyB",
        "DSL release of KeyB, ShiftLeft, and Left button",
    )?;
    say(&format!("input ({label}): hold (left button + shift + b) and release verified"));

    // 8. Hotkey (shift+a, ctrl+c, cmd+z -> Control+Z on Linux).
    session.execute_dsl_ok(supervisor, "hotkey-shift-a", "hotkey shift+a")?;
    let hk_shift = collect_until(supervisor, log, timeout, "hotkey shift+a completed", |evs| {
        let key_up = evs.iter().any(|e| matches!(e, Event::Key { code, pressed: false, .. } if code == "KeyA"));
        let mod_up = evs.iter().any(|e| matches!(e, Event::Key { code, pressed: false, .. } if code == "ShiftLeft"));
        let cleared = evs
            .iter()
            .rev()
            .find_map(|e| match e {
                Event::Modifiers(m) => {
                    Some(*m == Modifiers { shift: false, ctrl: false, alt: false, super_key: false })
                }
                _ => None,
            })
            .unwrap_or(false);
        key_up && mod_up && cleared
    })?;
    verify_hotkey_events(&hk_shift, "ShiftLeft", "KeyA", Some("A"), Some("A"), |m| m.shift && !m.ctrl && !m.alt)?;

    session.execute_dsl_ok(supervisor, "hotkey-ctrl-c", "hotkey ctrl+c")?;
    let hk_ctrl = collect_until(supervisor, log, timeout, "hotkey ctrl+c completed", |evs| {
        let key_up = evs.iter().any(|e| matches!(e, Event::Key { code, pressed: false, .. } if code == "KeyC"));
        let mod_up = evs.iter().any(|e| matches!(e, Event::Key { code, pressed: false, .. } if code == "ControlLeft"));
        let cleared = evs
            .iter()
            .rev()
            .find_map(|e| match e {
                Event::Modifiers(m) => {
                    Some(*m == Modifiers { shift: false, ctrl: false, alt: false, super_key: false })
                }
                _ => None,
            })
            .unwrap_or(false);
        key_up && mod_up && cleared
    })?;
    verify_hotkey_events(&hk_ctrl, "ControlLeft", "KeyC", None, None, |m| m.ctrl && !m.shift && !m.alt)?;

    session.execute_dsl_ok(supervisor, "hotkey-cmd-z", "hotkey cmd+z")?;
    let hk_cmd = collect_until(supervisor, log, timeout, "hotkey cmd+z completed", |evs| {
        let key_up = evs.iter().any(|e| matches!(e, Event::Key { code, pressed: false, .. } if code == "KeyZ"));
        let mod_up = evs.iter().any(|e| matches!(e, Event::Key { code, pressed: false, .. } if code == "ControlLeft"));
        let cleared = evs
            .iter()
            .rev()
            .find_map(|e| match e {
                Event::Modifiers(m) => {
                    Some(*m == Modifiers { shift: false, ctrl: false, alt: false, super_key: false })
                }
                _ => None,
            })
            .unwrap_or(false);
        key_up && mod_up && cleared
    })?;
    verify_hotkey_events(&hk_cmd, "ControlLeft", "KeyZ", None, None, |m| m.ctrl && !m.shift && !m.alt)?;
    say(&format!("input ({label}): hotkey (shift+a, ctrl+c, cmd+z) verified"));

    session.shutdown_and_finish(supervisor)?;
    assert_no_trailing_events_via_barrier(
        supervisor,
        log,
        timeout,
        &format!("trailing events after {label} full suite"),
        request_marker,
    )?;
    Ok(())
}

/// Verifies deterministic release of held mouse buttons and keys on:
/// 1. explicit `DesktopCommandExecutor::release_all()`,
/// 2. command cancellation (`execute_cancellable` cancelled mid-command),
/// 3. explicit `DesktopCommandExecutor::shutdown()` BEFORE dropping the executor, and
/// 4. session exit / `Drop` of `DesktopCommandExecutor` without calling `release_all()` or `shutdown()`.
pub fn verify_teardown_release(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    expected_backend: InputBackendKind,
    timeout: Duration,
    say: &dyn Fn(&str),
    request_marker: &mut dyn FnMut(&mut Supervisor, u64) -> Result<()>,
) -> Result<()> {
    let label = format!("{expected_backend:?}");
    let pending = log.drain(supervisor)?;
    assert_no_synthetic_input(&pending, &format!("events pending before {label} teardown"))?;

    let mut session = ProbeSession::start(supervisor, "input-teardown", false, None, &[], timeout)?;
    ensure!(
        session.ready.executor_backend == expected_backend,
        "expected backend {expected_backend:?} in teardown probe, got {:?}",
        session.ready.executor_backend
    );

    session.execute_dsl_ok(supervisor, "teardown-move", "move 350,260")?;
    expect_move(supervisor, log, timeout, 350.0, 260.0)?;

    // (a) Explicit `release_all()`.
    session.execute_dsl_ok(supervisor, "hold-a-btn", "hold left")?;
    log.wait(supervisor, timeout, "left button held before release_all", |event| {
        matches!(event, Event::Button { button: Button::Left, pressed: true, .. })
    })?;
    session.execute_dsl_ok(supervisor, "hold-a-mod", "hold shift")?;
    log.wait(supervisor, timeout, "shift held before release_all", |event| {
        matches!(event, Event::Modifiers(Modifiers { shift: true, .. }))
    })?;
    session.execute_dsl_ok(supervisor, "hold-a-key", "hold k")?;
    log.wait(
        supervisor,
        timeout,
        "KeyK held before release_all",
        |event| matches!(event, Event::Key { code, pressed: true, repeat: false, .. } if code == "KeyK"),
    )?;
    session.release_all(supervisor)?;
    expect_all_released(
        supervisor,
        log,
        timeout,
        Button::Left,
        "ShiftLeft",
        "KeyK",
        "release_all releasing KeyK, ShiftLeft, and Left",
    )?;

    // (b) Command cancellation releases every held input.
    session.execute_dsl_ok(supervisor, "hold-b-btn", "hold right")?;
    log.wait(supervisor, timeout, "right button held before cancel", |event| {
        matches!(event, Event::Button { button: Button::Right, pressed: true, .. })
    })?;
    session.execute_dsl_ok(supervisor, "hold-b-mod", "hold ctrl")?;
    log.wait(supervisor, timeout, "ctrl held before cancel", |event| {
        matches!(event, Event::Modifiers(Modifiers { ctrl: true, .. }))
    })?;
    session.execute_dsl_ok(supervisor, "hold-b-key", "hold m")?;
    log.wait(
        supervisor,
        timeout,
        "KeyM held before cancel",
        |event| matches!(event, Event::Key { code, pressed: true, repeat: false, .. } if code == "KeyM"),
    )?;
    let cancel_res = session.cancel_during_sleep(supervisor, "cancel-sleep", 5_000, 30)?;
    ensure!(
        !cancel_res.ok && cancel_res.error.as_deref().is_some_and(|e| e.to_lowercase().contains("cancel")),
        "expected cancelled command error, got {cancel_res:?}"
    );
    expect_all_released(
        supervisor,
        log,
        timeout,
        Button::Right,
        "ControlLeft",
        "KeyM",
        "cancel releasing KeyM, ControlLeft, and Right",
    )?;

    // (c) Explicit `shutdown()` releases every held input BEFORE the executor is dropped.
    session.execute_dsl_ok(supervisor, "hold-c-btn", "hold left")?;
    log.wait(supervisor, timeout, "left button held before shutdown", |event| {
        matches!(event, Event::Button { button: Button::Left, pressed: true, .. })
    })?;
    session.execute_dsl_ok(supervisor, "hold-c-mod", "hold ctrl")?;
    log.wait(supervisor, timeout, "ctrl held before shutdown", |event| {
        matches!(event, Event::Modifiers(Modifiers { ctrl: true, .. }))
    })?;
    session.execute_dsl_ok(supervisor, "hold-c-key", "hold p")?;
    log.wait(
        supervisor,
        timeout,
        "KeyP held before shutdown",
        |event| matches!(event, Event::Key { code, pressed: true, repeat: false, .. } if code == "KeyP"),
    )?;
    session.shutdown(supervisor)?;
    expect_all_released(
        supervisor,
        log,
        timeout,
        Button::Left,
        "ControlLeft",
        "KeyP",
        "shutdown() releasing KeyP, ControlLeft, and Left before Drop",
    )?;
    session.drop_and_finish(supervisor)?;

    // (d) Dropping a fresh `DesktopCommandExecutor` on session exit without calling `release_all()`
    // or `shutdown()`.
    let mut drop_session = ProbeSession::start(supervisor, "input-teardown-drop", false, None, &[], timeout)?;
    ensure!(
        drop_session.ready.executor_backend == expected_backend,
        "expected backend {expected_backend:?} in Drop teardown probe, got {:?}",
        drop_session.ready.executor_backend
    );
    drop_session.execute_dsl_ok(supervisor, "hold-d-btn", "hold middle")?;
    log.wait(supervisor, timeout, "middle button held before drop", |event| {
        matches!(event, Event::Button { button: Button::Middle, pressed: true, .. })
    })?;
    drop_session.execute_dsl_ok(supervisor, "hold-d-mod", "hold shift")?;
    log.wait(supervisor, timeout, "shift held before drop", |event| {
        matches!(event, Event::Modifiers(Modifiers { shift: true, .. }))
    })?;
    drop_session.execute_dsl_ok(supervisor, "hold-d-key", "hold q")?;
    log.wait(
        supervisor,
        timeout,
        "KeyQ held before drop",
        |event| matches!(event, Event::Key { code, pressed: true, repeat: false, .. } if code == "KeyQ"),
    )?;
    drop_session.drop_and_finish(supervisor)?;
    expect_all_released(
        supervisor,
        log,
        timeout,
        Button::Middle,
        "ShiftLeft",
        "KeyQ",
        "Drop releasing KeyQ, ShiftLeft, and Middle",
    )?;
    assert_no_trailing_events_via_barrier(
        supervisor,
        log,
        timeout,
        &format!("trailing events after {label} teardown"),
        request_marker,
    )?;

    say(&format!(
        "teardown ({label}): release_all, cancellation, shutdown(), and Drop released all held keys and buttons"
    ));
    Ok(())
}

/// Runs the real `opendyv run --dry-run` against an in-process `MockServer` + `MockPeer`, sending
/// every structured desktop input command over WebRTC DataChannel, waiting for `MockPeer` to
/// record every batch-1 result before sending `Stop`, and verifying every result reports
/// `ok: true, output: "dry-run"`.
fn run_app_dry_run_session(
    supervisor: &mut Supervisor,
    app_bin: &Path,
    extra_env: &[(&str, &str)],
    timeout: Duration,
) -> Result<usize> {
    let structured = all_desktop_input_commands();
    let expected_ids: Vec<&'static str> = structured.iter().map(|(id, _)| *id).collect();
    let updates: Vec<CommandUpdate> = structured
        .into_iter()
        .map(|(id, body)| CommandUpdate {
            op: CommandUpdateOp::Ready,
            id: id.into(),
            input_video_capture_ntp_ms: None,
            command: Some(body),
            preview: None,
            append: None,
            field: None,
            command_type: None,
        })
        .collect();
    let stop_update = CommandUpdate {
        op: CommandUpdateOp::Ready,
        id: "stop-dry-run".into(),
        input_video_capture_ntp_ms: None,
        command: Some(CommandBody::empty(CommandKind::Stop)),
        preview: None,
        append: None,
        field: None,
        command_type: None,
    };

    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("cannot build Tokio runtime for dry-run mock server")?;

    let peer = MockPeer::with_open_script(vec![PeerAction::SessionCreated, PeerAction::commands(1, updates)]);
    let server = rt
        .block_on(MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..MockConfig::default() }))
        .context("cannot start local mock server for opendyv run --dry-run")?;
    let signaling_url = server.signaling_url();

    let mut run_env: Vec<(&str, &str)> = Vec::with_capacity(extra_env.len() + 1);
    run_env.extend_from_slice(extra_env);
    run_env.push(("OPENDYV_ACCESS_TOKEN", "synthetic-lab-dry-run-token"));

    let outcome = (|| -> Result<usize> {
        let pid = supervisor.start_with(
            "opendyv-run-dry-run",
            app_bin,
            [
                "run",
                "--dry-run",
                "--no-video",
                "--no-audio",
                "--no-ice-servers",
                "--no-discovery",
                "--signaling-url",
                signaling_url.as_str(),
            ],
            &run_env,
            None,
        )?;

        // Wait until `MockPeer` has recorded every batch-1 command result while `supervisor` still
        // monitors `opendyv run` for any premature exit or crash.
        let batch1_results =
            supervisor.wait_for(timeout, "opendyv run --dry-run batch 1 command results", |_, _| {
                let obs = peer.observation();
                let mut by_id: HashMap<String, CommandExecutionResult> = HashMap::new();
                for ev in &obs.received {
                    if let ClientEvent::ComputerCommandResults { batch_seq: Some(1), results } = ev {
                        for res in results {
                            by_id.insert(res.command_id.clone(), res.clone());
                        }
                    }
                }
                Ok(expected_ids.iter().all(|id| by_id.contains_key(*id)).then_some(by_id))
            })?;

        for id in &expected_ids {
            let res = &batch1_results[*id];
            ensure!(
                res.ok && res.output.as_deref() == Some("dry-run"),
                "opendyv run --dry-run returned unexpected result for {id}: {res:?}"
            );
        }

        // Now mark `opendyv run` as expecting clean exit, send `Stop` as batch 2, and wait for exit 0.
        let expected_exit = supervisor.expect_daemon_exit(pid)?;
        rt.block_on(peer.act(vec![PeerAction::commands(2, vec![stop_update])]))
            .context("cannot send Stop command to opendyv run --dry-run")?;
        supervisor.finish_expected_daemon(expected_exit, deadline(timeout)?)?;

        // Wait within a bounded window for `MockPeer` to record the batch-2 `stop-dry-run` result
        // as well, catching cases where `runner` fails to send the Stop result before exiting 0.
        let stop_res = supervisor.wait_for(timeout, "opendyv run --dry-run batch 2 stop-dry-run result", |_, _| {
            let obs = peer.observation();
            for ev in &obs.received {
                if let ClientEvent::ComputerCommandResults { batch_seq: Some(2), results } = ev
                    && let Some(res) = results.iter().find(|r| r.command_id == "stop-dry-run")
                {
                    return Ok(Some(res.clone()));
                }
            }
            Ok(None)
        })?;
        ensure!(
            stop_res.ok && stop_res.output.as_deref() == Some("Stop"),
            "opendyv run --dry-run returned unexpected Stop result: {stop_res:?}"
        );
        Ok(expected_ids.len())
    })();

    rt.block_on(async {
        peer.shutdown().await;
        server.shutdown().await;
    });
    outcome
}

/// Verifies `--dry-run` through the real `opendyv` application binary (`opendyv exec --dry-run` for
/// every DSL line and `opendyv run --dry-run` over loopback WebRTC for every structured desktop
/// command), asserting zero synthetic input events reach `opendyv-lab`.
pub fn verify_dry_run_isolation(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    context: &Context,
    label: &str,
    extra_env: &[(&str, &str)],
    request_marker: &mut dyn FnMut(&mut Supervisor, u64) -> Result<()>,
) -> Result<()> {
    pause(Duration::from_millis(100))?;
    log.drain(supervisor)?;

    for (id, line) in ALL_DSL_LINES {
        let output = supervisor.run_named_with(
            "opendyv-exec-dry-run",
            context.app_bin,
            ["exec", "--dry-run", line],
            extra_env,
            deadline(context.timeout)?,
        )?;
        let res: CommandExecutionResult = serde_json::from_slice(&output.stdout)
            .with_context(|| format!("cannot parse `opendyv exec --dry-run` JSON for {id} ({line:?})"))?;
        ensure!(
            res.ok && res.output.as_deref() == Some("dry-run"),
            "expected dry-run ok response from `opendyv exec --dry-run {line:?}`, got {res:?}"
        );
    }

    let structured_count = run_app_dry_run_session(supervisor, context.app_bin, extra_env, context.timeout)?;

    assert_no_trailing_events_via_barrier(supervisor, log, context.timeout, label, request_marker)?;

    (context.say)(&format!(
        "dry-run ({label}): opendyv run --dry-run ({structured_count} structured commands) + opendyv exec --dry-run ({} DSL lines) produced 0 synthetic events",
        ALL_DSL_LINES.len()
    ));
    Ok(())
}

/// Verifies that in a Wayland session with neither Portal RemoteDesktop/EIS nor `ydotoold`,
/// `opendyv` reports `InputBackendKind::Unavailable` and returns explicit `ok: false` errors for
/// every desktop input command (never silently succeeding or injecting events).
pub fn verify_wayland_unavailable(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    say: &dyn Fn(&str),
    request_marker: &mut dyn FnMut(&mut Supervisor, u64) -> Result<()>,
) -> Result<()> {
    log.drain(supervisor)?;

    let diag = probe_diagnostics(supervisor, deadline(timeout)?)?;
    ensure!(
        diag.display_server == DisplayServer::Wayland,
        "expected DisplayServer::Wayland in diagnostics, got {:?}",
        diag.display_server
    );
    ensure!(
        diag.input_backend == InputBackendKind::Unavailable,
        "expected InputBackendKind::Unavailable without EIS/RemoteDesktop/ydotoold, got {:?}",
        diag.input_backend
    );
    ensure!(
        diag.notes.iter().any(|n| n.contains("No Wayland input backend available")),
        "expected actionable Wayland unavailability note in diagnostics, got {:?}",
        diag.notes
    );

    let mut session = ProbeSession::start(supervisor, "input-wayland-unavail", false, None, &[], timeout)?;
    ensure!(
        session.ready.executor_backend == InputBackendKind::Unavailable,
        "expected executor backend Unavailable, got {:?}",
        session.ready.executor_backend
    );
    let commands = all_desktop_input_commands();
    let count = commands.len();
    for (id, cmd) in commands {
        let res = session.execute(supervisor, id, cmd)?;
        ensure!(!res.ok, "Unavailable backend must fail {id}, but returned ok: true");
        let err = res.error.as_deref().unwrap_or("");
        ensure!(err.contains("no Wayland input backend available"), "unexpected Unavailable error for {id}: {err:?}");
    }
    session.shutdown_and_finish(supervisor)?;

    // Explicitly forced Portal backend without RemoteDesktop must fail with a specific portal
    // initialization reason, not merely a generic backend-name wrapper.
    let mut portal_session = ProbeSession::start(
        supervisor,
        "input-wayland-portal-missing",
        false,
        Some(InputBackendKind::LinuxWaylandPortal),
        &[],
        timeout,
    )?;
    let mut move_cmd = CommandBody::empty(CommandKind::Move);
    move_cmd.x = Some(100.0);
    move_cmd.y = Some(100.0);
    let portal_res = portal_session.execute(supervisor, "forced-portal-move", move_cmd.clone())?;
    ensure!(!portal_res.ok, "forced Portal backend without RemoteDesktop must fail, got {portal_res:?}");
    let portal_err = portal_res.error.as_deref().unwrap_or("");
    ensure!(
        is_actionable_missing_portal_error(portal_err),
        "expected actionable missing-interface or unsupported-version RemoteDesktop portal error, got {portal_err:?}"
    );
    portal_session.shutdown_and_finish(supervisor)?;

    // Explicitly forced ydotool backend without ydotoold socket must report the unreachable socket.
    let mut ydotool_session = ProbeSession::start(
        supervisor,
        "input-wayland-ydotool-missing",
        false,
        Some(InputBackendKind::LinuxYdotool),
        &[],
        timeout,
    )?;
    let ydotool_res = ydotool_session.execute(supervisor, "forced-ydotool-move", move_cmd)?;
    ensure!(!ydotool_res.ok, "forced ydotool backend without ydotoold must fail, got {ydotool_res:?}");
    let ydotool_err = ydotool_res.error.as_deref().unwrap_or("");
    ensure!(
        ydotool_err.contains("ydotoold 1.x datagram socket is not reachable"),
        "expected actionable unreachable ydotoold socket error, got {ydotool_err:?}"
    );
    ydotool_session.shutdown_and_finish(supervisor)?;

    assert_no_trailing_events_via_barrier(supervisor, log, timeout, "wayland unavailable", request_marker)?;

    say(&format!(
        "input (wayland Unavailable): auto-detect reported Unavailable; all {count} commands + forced Portal/ydotool reported actionable errors with 0 events"
    ));
    Ok(())
}

fn is_actionable_missing_portal_error(err: &str) -> bool {
    err.contains("RemoteDesktop")
        && (err.contains("No such interface")
            || err.contains("UnknownInterface")
            || err.contains("UnknownMethod")
            || err.contains("ServiceUnknown")
            || err.contains("NotSupported")
            || (err.contains("A portal frontend implementing") && err.contains("was not found"))
            || err.contains("This interface requires version")
            || err.contains("does not support ConnectToEIS"))
}

fn read_ydotool_calls(path: &Path, expected_socket: &str) -> Result<Vec<Vec<String>>> {
    let raw = fs::read_to_string(path).with_context(|| format!("missing ydotool log {}", path.display()))?;
    raw.lines()
        .map(|line| {
            let v: serde_json::Value = serde_json::from_str(line)?;
            ensure!(v["socket"].as_str() == Some(expected_socket), "unexpected YDOTOOL_SOCKET in {v}");
            let args: Vec<String> = serde_json::from_value(v["args"].clone())?;
            Ok(args)
        })
        .collect()
}

/// Matches `opendyv_platform::ydotool::YDOTOOL_HELP_PROBE_TIMEOUT` so interpreter qualification
/// rejects launchers too slow to pass the live `ydotool mousemove --help` probe.
const YDOTOOL_HELP_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

struct RemoveDirOnDrop(PathBuf);

impl Drop for RemoveDirOnDrop {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn is_executable_by_current_process(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        return false;
    };
    // SAFETY: `c_path` is a NUL-terminated path passed to `faccessat(AT_FDCWD, ..., X_OK, AT_EACCESS)`.
    unsafe { libc::faccessat(libc::AT_FDCWD, c_path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
}

fn kill_unreaped_probe_group(child: &mut std::process::Child) {
    let pid = child.id() as i32;
    if pid > 0 && matches!(child.try_wait(), Ok(None)) {
        // SAFETY: `child` was placed into its own process group (`setpgid(0, 0)`) by
        // `configure_child_isolation` and has not been reaped yet.
        unsafe { libc::kill(-pid, libc::SIGKILL) };
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Qualifies `python3` by generating the real `ydotool` stub wrapper against a disposable log and
/// running `mousemove --help` under the same cleared environment and 500 ms timeout as
/// `opendyv_platform::ydotool::is_supported_ydotool_cli_at`, using the supervisor's process
/// isolation (`setpgid`, unblocked signals, `PR_SET_PDEATHSIG`) and interrupt polling.
fn qualify_python3_candidate(python3: &Path, probe_parent: &Path, timeout: Duration) -> Result<bool> {
    check_interrupt()?;
    if !is_executable_by_current_process(python3) {
        return Ok(false);
    }

    fs::create_dir_all(probe_parent)?;
    let probe_id = NEXT_PROBE_ID.fetch_add(1, Ordering::Relaxed);
    let probe_dir = probe_parent.join(format!(".ydotool-python-probe-{}-{probe_id}", std::process::id()));
    let _cleanup = RemoveDirOnDrop(probe_dir.clone());
    let probe_bin = probe_dir.join("bin");
    let probe_log = probe_dir.join("probe.jsonl");
    let probe_out_path = probe_dir.join("probe.out");
    let probe_sock = "/tmp/opendyv-ydotool-probe.sock";

    let probe_stub = write_ydotool_stub_files(&probe_bin, &probe_dir, &probe_log, python3)?;
    let out_file = fs::File::create(&probe_out_path)?;

    let mut cmd = std::process::Command::new(&probe_stub);
    cmd.args(["mousemove", "--help"])
        .env_clear()
        .env("YDOTOOL_SOCKET", probe_sock)
        .env("LC_ALL", "C")
        .stdin(std::process::Stdio::null())
        .stdout(out_file)
        .stderr(std::process::Stdio::null());
    configure_child_isolation(&mut cmd, std::process::id() as i32, None);

    let Ok(mut child) = cmd.spawn() else {
        return Ok(false);
    };
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Err(err) = check_interrupt() {
            kill_unreaped_probe_group(&mut child);
            return Err(err);
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                if Instant::now() >= deadline {
                    kill_unreaped_probe_group(&mut child);
                    return Ok(false);
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(_) => {
                kill_unreaped_probe_group(&mut child);
                return Ok(false);
            }
        }
    };
    if !status.success() {
        return Ok(false);
    }
    let stdout = fs::read_to_string(&probe_out_path).unwrap_or_default();
    if !(stdout.contains("--absolute") && stdout.contains("--wheel")) {
        return Ok(false);
    }
    let Ok(calls) = read_ydotool_calls(&probe_log, probe_sock) else {
        return Ok(false);
    };
    Ok(calls == [vec!["mousemove".to_string(), "--help".to_string()]])
}

fn resolve_python3_path(path_env: &OsStr, probe_parent: &Path) -> Result<PathBuf> {
    let cwd = std::env::current_dir().context("cannot determine current directory for python3 lookup")?;
    for dir in std::env::split_paths(path_env) {
        let candidate = if dir.as_os_str().is_empty() { cwd.join("python3") } else { dir.join("python3") };
        let abs = if candidate.is_absolute() { candidate } else { cwd.join(candidate) };
        if qualify_python3_candidate(&abs, probe_parent, YDOTOOL_HELP_PROBE_TIMEOUT)? {
            return Ok(abs);
        }
    }
    for fallback in ["/usr/bin/python3", "/bin/python3"] {
        let path = PathBuf::from(fallback);
        if qualify_python3_candidate(&path, probe_parent, YDOTOOL_HELP_PROBE_TIMEOUT)? {
            return Ok(path);
        }
    }
    bail!(
        "usable python3 executable (passing the cleared-env {} ms help probe) not found in PATH or standard locations (/usr/bin/python3, /bin/python3)",
        YDOTOOL_HELP_PROBE_TIMEOUT.as_millis()
    )
}

fn sh_single_quote_bytes(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 2);
    out.push(b'\'');
    for &b in raw {
        if b == b'\'' {
            out.extend_from_slice(b"'\\''");
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
    out
}

fn write_ydotool_stub_files(bin_dir: &Path, abs_stub_dir: &Path, abs_log: &Path, python3: &Path) -> Result<PathBuf> {
    fs::create_dir_all(bin_dir)?;
    fs::create_dir_all(abs_stub_dir)?;

    let stub_py = abs_stub_dir.join("ydotool-stub.py");
    let log_bytes = format!("{:?}", abs_log.as_os_str().as_bytes());
    let python_script = format!(
        r#"import json, os, sys
args = sys.argv[1:]
default_log_path = os.fsdecode(bytes({log_bytes}))
log_path = os.environ.get("OPENDYV_YDOTOOL_LOG") or default_log_path
with open(log_path, "a", encoding="utf-8") as f:
    f.write(json.dumps({{"args": args, "socket": os.environ.get("YDOTOOL_SOCKET")}}) + "\n")
if len(args) >= 2 and args[0] == "mousemove" and args[1] == "--help":
    print("Usage: mousemove [--absolute] [--wheel] [-x X] [-y Y] [-- DX DY]")
"#
    );
    fs::write(&stub_py, python_script)?;

    let stub_path = bin_dir.join("ydotool");
    let mut wrapper = Vec::new();
    wrapper.extend_from_slice(b"#!/bin/sh\nexec ");
    wrapper.extend_from_slice(&sh_single_quote_bytes(python3.as_os_str().as_bytes()));
    wrapper.push(b' ');
    wrapper.extend_from_slice(&sh_single_quote_bytes(stub_py.as_os_str().as_bytes()));
    wrapper.extend_from_slice(b" \"$@\"\n");
    fs::write(&stub_path, wrapper)?;
    fs::set_permissions(&stub_path, fs::Permissions::from_mode(0o755))?;
    Ok(stub_path)
}

/// Writes an executable `ydotool` stub into `bin_dir` backed by a Python script in `stub_dir`.
///
/// The wrapper uses `/bin/sh` with an absolute `python3` path qualified against the cleared-env
/// 500 ms `mousemove --help` probe and embeds `invocations_log` as the default log path so
/// `opendyv_platform::ydotool`'s env-cleared probe still executes and records invocations
/// (preserving `--dry-run` zero-invocation checks).
fn write_ydotool_stub(bin_dir: &Path, stub_dir: &Path, invocations_log: &Path, path_env: &OsStr) -> Result<PathBuf> {
    let cwd = std::env::current_dir().context("cannot determine current directory for ydotool stub")?;
    let abs_stub_dir = if stub_dir.is_absolute() { stub_dir.to_path_buf() } else { cwd.join(stub_dir) };
    let abs_log = if invocations_log.is_absolute() { invocations_log.to_path_buf() } else { cwd.join(invocations_log) };
    let python3 = resolve_python3_path(path_env, &abs_stub_dir)?;
    write_ydotool_stub_files(bin_dir, &abs_stub_dir, &abs_log, &python3)
}

/// Verifies hardened `ydotool` 1.x fallback auto-detection (`AF_UNIX/SOCK_DGRAM` socket + `--help`
/// probe), `--` CLI option termination, full command coverage (including explicit `release`),
/// rejection of unsupported inputs with 0 CLI calls, LIFO Drop teardown, and `--dry-run`
/// zero-invocation isolation inside the live Wayland session.
pub fn verify_wayland_ydotool_fallback(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    context: &Context,
    request_marker: &mut dyn FnMut(&mut Supervisor, u64) -> Result<()>,
) -> Result<()> {
    let timeout = context.timeout;
    let say = context.say;
    let runtime = PathBuf::from(supervisor.env("XDG_RUNTIME_DIR").context("no XDG_RUNTIME_DIR")?);
    let sock_path = runtime.join("lab-ydotoold.sock");
    let _ = fs::remove_file(&sock_path);
    let _dgram_socket = std::os::unix::net::UnixDatagram::bind(&sock_path)
        .with_context(|| format!("cannot bind mock ydotoold SOCK_DGRAM socket {}", sock_path.display()))?;

    let bin_dir = supervisor.dir().join("fake-ydotool-bin");
    let invocations_log = supervisor.dir().join("ydotool-invocations.jsonl");
    let existing_path_os = supervisor.env("PATH").unwrap_or_default();
    write_ydotool_stub(&bin_dir, supervisor.dir(), &invocations_log, existing_path_os)?;

    let existing_path = existing_path_os.to_string_lossy().into_owned();
    let test_path = format!("{}:{existing_path}", bin_dir.display());
    let sock_str = sock_path.to_string_lossy().into_owned();
    let log_str = invocations_log.to_string_lossy().into_owned();
    let extra_env = [
        ("PATH", test_path.as_str()),
        ("YDOTOOL_SOCKET", sock_str.as_str()),
        ("OPENDYV_YDOTOOL_LOG", log_str.as_str()),
    ];

    // 1. Real `opendyv exec --dry-run` and `opendyv run --dry-run` must not invoke `ydotool` at all
    //    (not even `mousemove --help`).
    verify_dry_run_isolation(supervisor, log, context, "wayland ydotool env", &extra_env, request_marker)?;
    ensure!(
        !invocations_log.exists(),
        "ydotool stub was invoked during --dry-run: {:?}",
        fs::read_to_string(&invocations_log)
    );

    // 2. Live auto-detection selects `LinuxYdotool` and executes the full command set safely.
    let mut session = ProbeSession::start(supervisor, "input-ydotool-fallback", false, None, &extra_env, timeout)?;
    ensure!(
        session.ready.executor_backend == InputBackendKind::LinuxYdotool,
        "expected auto-detected InputBackendKind::LinuxYdotool, got {:?}",
        session.ready.executor_backend
    );

    let mut move_abs = CommandBody::empty(CommandKind::Move);
    move_abs.x = Some(320.0);
    move_abs.y = Some(240.0);
    session.execute_ok(supervisor, "ydo-move-abs", move_abs)?;

    let mut move_rel_neg = CommandBody::empty(CommandKind::Move);
    move_rel_neg.x = Some(-25.0);
    move_rel_neg.y = Some(-15.0);
    move_rel_neg.relative = Some(true);
    session.execute_ok(supervisor, "ydo-move-rel-neg", move_rel_neg)?;

    let mut click_double = CommandBody::empty(CommandKind::Click);
    click_double.button = Some("right".into());
    click_double.action = Some("double".into());
    session.execute_ok(supervisor, "ydo-click-double", click_double)?;

    let mut drag = CommandBody::empty(CommandKind::Drag);
    drag.button = Some("left".into());
    drag.from = Some(CommandPoint { x: 100.0, y: 120.0 });
    drag.to = Some(CommandPoint { x: 180.0, y: 90.0 });
    session.execute_ok(supervisor, "ydo-drag", drag)?;

    let mut scroll_neg = CommandBody::empty(CommandKind::Scroll);
    scroll_neg.dy = Some(-120.0);
    scroll_neg.dx = Some(-120.0);
    session.execute_ok(supervisor, "ydo-scroll-neg", scroll_neg)?;

    let mut text = CommandBody::empty(CommandKind::Text);
    text.text = Some("-v\\ok\n".into());
    session.execute_ok(supervisor, "ydo-text", text)?;

    // Unsupported commands must fail with actionable reasons AND add 0 CLI invocations.
    let calls_before_rejects = read_ydotool_calls(&invocations_log, &sock_str)?.len();

    let mut non_ascii_text = CommandBody::empty(CommandKind::Text);
    non_ascii_text.text = Some("café".into());
    let non_ascii_res = session.execute(supervisor, "ydo-non-ascii", non_ascii_text)?;
    ensure!(
        !non_ascii_res.ok && non_ascii_res.error.as_deref().is_some_and(|e| e.to_ascii_lowercase().contains("ascii")),
        "expected ASCII restriction error from ydotool text, got {non_ascii_res:?}"
    );
    let calls_after_non_ascii = read_ydotool_calls(&invocations_log, &sock_str)?.len();
    ensure!(
        calls_after_non_ascii == calls_before_rejects,
        "rejected non-ASCII text invoked ydotool {} time(s)",
        calls_after_non_ascii - calls_before_rejects
    );

    let mut bad_drag = CommandBody::empty(CommandKind::Drag);
    bad_drag.to = Some(CommandPoint { x: 200.0, y: 200.0 });
    let bad_drag_res = session.execute(supervisor, "ydo-abs-drag-no-from", bad_drag)?;
    ensure!(
        !bad_drag_res.ok
            && bad_drag_res.error.as_deref().is_some_and(|e| e.contains("without an explicit start point")),
        "expected explicit missing-start-point drag error from ydotool, got {bad_drag_res:?}"
    );
    let calls_after_bad_drag = read_ydotool_calls(&invocations_log, &sock_str)?.len();
    ensure!(
        calls_after_bad_drag == calls_before_rejects,
        "rejected absolute drag without 'from' invoked ydotool {} time(s)",
        calls_after_bad_drag - calls_before_rejects
    );

    session.execute_dsl_ok(supervisor, "ydo-press-del", "press delete")?;
    session.execute_dsl_ok(supervisor, "ydo-hotkey", "hotkey ctrl+c")?;

    // Explicit `release` command: verify holds emit only presses, then `release` itself emits
    // exact LIFO Ctrl-up followed by Left-up.
    let calls_before_holds = read_ydotool_calls(&invocations_log, &sock_str)?.len();
    session.execute_dsl_ok(supervisor, "ydo-hold-left", "hold left")?;
    session.execute_dsl_ok(supervisor, "ydo-hold-ctrl", "hold ctrl")?;
    let calls_after_holds = read_ydotool_calls(&invocations_log, &sock_str)?;
    let hold_slice = &calls_after_holds[calls_before_holds..];
    ensure!(
        hold_slice == [vec!["click", "--", "0x40"], vec!["key", "--", "29:1"]],
        "expected hold phase to emit only Left-down and Ctrl-down, got {hold_slice:?}"
    );
    let calls_before_release = calls_after_holds.len();
    session.execute_dsl_ok(supervisor, "ydo-explicit-release", "release")?;
    let calls_after_release = read_ydotool_calls(&invocations_log, &sock_str)?;
    let release_slice = &calls_after_release[calls_before_release..];
    ensure!(
        release_slice == [vec!["key", "--", "29:0"], vec!["click", "--", "0x80"]],
        "expected explicit `release` alone to emit LIFO Ctrl-up (29:0) then Left-up (0x80), got {release_slice:?}"
    );

    // Fresh holds released via Drop teardown on process exit.
    session.execute_dsl_ok(supervisor, "ydo-hold-btn", "hold middle")?;
    session.execute_dsl_ok(supervisor, "ydo-hold-key", "hold shift")?;
    session.drop_and_finish(supervisor)?;

    let calls = read_ydotool_calls(&invocations_log, &sock_str)?;
    let has = |expected: &[&str]| calls.iter().any(|c| c.iter().map(String::as_str).eq(expected.iter().copied()));
    ensure!(has(&["mousemove", "--help"]), "expected ydotool 1.x CLI capability probe");
    ensure!(
        has(&["mousemove", "--absolute", "--", "320", "240"]),
        "expected `--`-terminated absolute mousemove, got {calls:?}"
    );
    ensure!(has(&["mousemove", "--", "-25", "-15"]), "expected `--`-terminated negative relative move, got {calls:?}");
    let right_down = calls.iter().filter(|c| c.iter().map(String::as_str).eq(["click", "--", "0x41"])).count();
    let right_up = calls.iter().filter(|c| c.iter().map(String::as_str).eq(["click", "--", "0x81"])).count();
    ensure!(right_down == 2 && right_up == 2, "expected 2 right click pairs, got down={right_down} up={right_up}");
    ensure!(has(&["click", "--", "0x40"]), "expected drag left press (0x40), got {calls:?}");
    ensure!(has(&["mousemove", "--", "80", "-30"]), "expected `--`-terminated relative drag segment, got {calls:?}");
    ensure!(has(&["click", "--", "0x80"]), "expected drag left release (0x80), got {calls:?}");
    ensure!(
        has(&["mousemove", "--wheel", "--", "0", "1"]) && has(&["mousemove", "--wheel", "--", "-1", "0"]),
        "expected `--`-terminated vertical/horizontal wheel scrolls, got {calls:?}"
    );
    ensure!(
        calls.iter().any(
            |c| c.first().map(String::as_str) == Some("type") && c.windows(2).any(|w| w[0] == "--" && w[1] == "-v")
        ),
        "expected `--`-terminated `type -- -v` chunk, got {calls:?}"
    );
    ensure!(
        calls.iter().any(
            |c| c.first().map(String::as_str) == Some("type") && c.windows(2).any(|w| w[0] == "--" && w[1] == "ok")
        ),
        "expected `--`-terminated `type -- ok` chunk after backslash split, got {calls:?}"
    );
    ensure!(has(&["key", "--", "111:1"]), "expected Delete press (evdev 111), got {calls:?}");
    ensure!(has(&["key", "--", "111:0"]), "expected Delete release (evdev 111), got {calls:?}");
    ensure!(has(&["key", "--", "29:1"]) && has(&["key", "--", "29:0"]), "expected Ctrl hotkey press/release");
    ensure!(has(&["key", "--", "46:1"]) && has(&["key", "--", "46:0"]), "expected C hotkey press/release");
    ensure!(has(&["key", "--", "43:1", "43:0"]), "expected backslash key split (evdev 43), got {calls:?}");
    ensure!(has(&["key", "--", "28:1", "28:0"]), "expected newline key split (evdev 28), got {calls:?}");
    let shift_rel_pos = calls.iter().rposition(|c| c.iter().map(String::as_str).eq(["key", "--", "42:0"]));
    let mid_rel_pos = calls.iter().rposition(|c| c.iter().map(String::as_str).eq(["click", "--", "0x82"]));
    ensure!(
        matches!((shift_rel_pos, mid_rel_pos), (Some(s), Some(m)) if s < m),
        "expected Drop teardown LIFO release: Shift (42:0) before middle button (0x82), got {calls:?}"
    );

    let _ = fs::remove_file(&sock_path);
    say(&format!(
        "input (wayland LinuxYdotool fallback): auto-detected via SOCK_DGRAM + 1.x CLI probe; {} `--`-safe invocations + error rejection + explicit release + LIFO Drop teardown + dry-run verified",
        calls.len()
    ));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn force_backend_parser_handles_all_variants() {
        for (raw, expected) in [
            ("enigo", InputBackendKind::Enigo),
            ("linux_wayland_portal", InputBackendKind::LinuxWaylandPortal),
            ("linux_ydotool", InputBackendKind::LinuxYdotool),
            ("linux_perfuncted", InputBackendKind::LinuxPerfuncted),
            ("unavailable", InputBackendKind::Unavailable),
            ("dry_run", InputBackendKind::DryRun),
        ] {
            assert_eq!(parse_force_backend(raw).unwrap(), expected);
            assert_eq!(backend_cli_name(expected), raw);
        }
        assert!(parse_force_backend("unknown").is_err());
    }

    #[test]
    fn input_suites_cover_every_desktop_input_command_and_valid_dsl_lines() {
        let commands = all_desktop_input_commands();
        for expected_kind in [
            CommandKind::Move,
            CommandKind::Click,
            CommandKind::Drag,
            CommandKind::Scroll,
            CommandKind::Text,
            CommandKind::Press,
            CommandKind::Hold,
            CommandKind::Hotkey,
            CommandKind::Release,
        ] {
            assert!(
                commands.iter().any(|(_, cmd)| cmd.kind == expected_kind),
                "missing {expected_kind:?} in all_desktop_input_commands()"
            );
        }
        for (id, line) in ALL_DSL_LINES {
            parse_dsl_line(line).unwrap_or_else(|e| panic!("DSL line {id} ({line:?}) failed to parse: {e}"));
        }
    }

    #[test]
    fn dry_run_event_filter_allows_presented_and_rejects_any_input() {
        let presented = Record { t_us: 1, event: Event::Presented { width: 1280, height: 720, scale: 1.0 } };
        assert_no_synthetic_input(std::slice::from_ref(&presented), "ok").unwrap();
        let motion = Record { t_us: 2, event: Event::Motion { x: 10.0, y: 20.0 } };
        assert!(assert_no_synthetic_input(&[presented, motion], "fail").is_err());
    }

    #[test]
    fn strict_event_verifiers_reject_stray_clicks_extra_keys_early_drag_release_and_bad_scroll() {
        // Extra right click mixed into a left click must fail.
        let stray_click = [
            Event::Button { button: Button::Right, pressed: true, x: Some(250.0), y: Some(180.0) },
            Event::Button { button: Button::Left, pressed: true, x: Some(250.0), y: Some(180.0) },
            Event::Button { button: Button::Left, pressed: false, x: Some(250.0), y: Some(180.0) },
        ];
        assert!(verify_click_events(&stray_click, Button::Left, 250.0, 180.0, 1).is_err());

        // Extra 'X' in "HiX 42!" must fail text verification.
        let key_ev = |code: &str, key: &str, text: Option<&str>, pressed| Event::Key {
            key: key.into(),
            code: code.into(),
            text: text.map(Into::into),
            pressed,
            repeat: false,
        };
        let extra_text = [
            key_ev("KeyH", "H", Some("H"), true),
            key_ev("KeyH", "h", Some("h"), false),
            key_ev("KeyI", "i", Some("i"), true),
            key_ev("KeyI", "i", Some("i"), false),
            key_ev("KeyX", "X", Some("X"), true),
            key_ev("KeyX", "x", Some("x"), false),
            key_ev("Space", "Space", Some(" "), true),
            key_ev("Space", "Space", Some(" "), false),
            key_ev("Digit4", "4", Some("4"), true),
            key_ev("Digit4", "4", Some("4"), false),
            key_ev("Digit2", "2", Some("2"), true),
            key_ev("Digit2", "2", Some("2"), false),
            key_ev("Digit1", "!", Some("!"), true),
            key_ev("Digit1", "1", Some("1"), false),
        ];
        let expected = [
            ("KeyH", "H", Some("H")),
            ("KeyI", "i", Some("i")),
            ("Space", "Space", Some(" ")),
            ("Digit4", "4", Some("4")),
            ("Digit2", "2", Some("2")),
            ("Digit1", "!", Some("!")),
        ];
        assert!(verify_text_events(&extra_text, &expected).is_err());

        // Interleaved press-all-then-release-all must be rejected by text verifier.
        let un_interleaved_text = [
            key_ev("KeyH", "H", Some("H"), true),
            key_ev("KeyI", "i", Some("i"), true),
            key_ev("KeyH", "h", Some("h"), false),
            key_ev("KeyI", "i", Some("i"), false),
        ];
        assert!(
            verify_text_events(&un_interleaved_text, &[("KeyH", "H", Some("H")), ("KeyI", "i", Some("i"))]).is_err()
        );

        // Drag releasing before reaching destination must fail.
        let early_release_drag = [
            Event::Motion { x: 300.0, y: 250.0 },
            Event::Button { button: Button::Left, pressed: true, x: Some(300.0), y: Some(250.0) },
            Event::Button { button: Button::Left, pressed: false, x: Some(300.0), y: Some(250.0) },
            Event::Motion { x: 420.0, y: 310.0 },
        ];
        assert!(verify_drag_events(&early_release_drag, Button::Left, (300.0, 250.0), (420.0, 310.0)).is_err());

        // Scroll with wrong unit or opposing direction wiggle must fail.
        let pixel_scroll =
            [Event::Scroll { unit: ScrollUnit::Pixel, dx: 0.0, dy: 1.0, x: Some(420.0), y: Some(310.0) }];
        assert!(verify_scroll_events(&pixel_scroll, 0.0, 1.0, (420.0, 310.0)).is_err());
        let wiggle_scroll = [
            Event::Scroll { unit: ScrollUnit::Line, dx: 0.0, dy: 2.0, x: Some(420.0), y: Some(310.0) },
            Event::Scroll { unit: ScrollUnit::Line, dx: 0.0, dy: -1.0, x: Some(420.0), y: Some(310.0) },
        ];
        assert!(verify_scroll_events(&wiggle_scroll, 0.0, 1.0, (420.0, 310.0)).is_err());

        // Hotkey releasing modifier early or containing an extra leading modifier tap must fail.
        let ctrl_on = Event::Modifiers(Modifiers { shift: false, ctrl: true, alt: false, super_key: false });
        let mods_off = Event::Modifiers(Modifiers { shift: false, ctrl: false, alt: false, super_key: false });
        let early_mod_up = [
            key_ev("ControlLeft", "Control", None, true),
            ctrl_on.clone(),
            key_ev("KeyC", "c", Some("\u{3}"), true),
            key_ev("ControlLeft", "Control", None, false),
            mods_off.clone(),
            key_ev("KeyC", "c", None, false),
        ];
        assert!(verify_hotkey_events(&early_mod_up, "ControlLeft", "KeyC", None, None, |m| m.ctrl).is_err());
        let extra_mod_tap = [
            key_ev("ControlLeft", "Control", None, true),
            ctrl_on.clone(),
            key_ev("ControlLeft", "Control", None, false),
            mods_off.clone(),
            key_ev("ControlLeft", "Control", None, true),
            ctrl_on,
            key_ev("KeyC", "c", Some("\u{3}"), true),
            key_ev("KeyC", "c", None, false),
            key_ev("ControlLeft", "Control", None, false),
            mods_off,
        ];
        assert!(verify_hotkey_events(&extra_mod_tap, "ControlLeft", "KeyC", None, None, |m| m.ctrl).is_err());
    }

    #[test]
    fn portal_missing_error_matcher_requires_concrete_reason() {
        assert!(!is_actionable_missing_portal_error(
            "LinuxWaylandPortal input backend unavailable: RemoteDesktop CreateSession failed: timeout"
        ));
        assert!(!is_actionable_missing_portal_error(
            "LinuxWaylandPortal input backend unavailable: RemoteDesktop Start denied or cancelled"
        ));
        assert!(is_actionable_missing_portal_error(
            "LinuxWaylandPortal input backend unavailable: XDG Desktop Portal RemoteDesktop unavailable: ZBus Error: org.freedesktop.DBus.Error.InvalidArgs: No such interface \"org.freedesktop.portal.RemoteDesktop\""
        ));
        assert!(is_actionable_missing_portal_error(
            "LinuxWaylandPortal input backend unavailable: RemoteDesktop CreateSession failed: org.freedesktop.DBus.Error.UnknownInterface"
        ));
        assert!(is_actionable_missing_portal_error(
            "LinuxWaylandPortal input backend unavailable: XDG Desktop Portal RemoteDesktop unavailable: A portal frontend implementing `org.freedesktop.portal.RemoteDesktop` was not found"
        ));
        assert!(is_actionable_missing_portal_error(
            "LinuxWaylandPortal input backend unavailable: XDG Desktop Portal RemoteDesktop unavailable: This interface requires version 2, but 1 is available"
        ));
        assert!(is_actionable_missing_portal_error(
            "LinuxWaylandPortal input backend unavailable: XDG Desktop Portal RemoteDesktop v1 does not support ConnectToEIS (requires v2+)"
        ));
    }

    #[test]
    fn ordered_barrier_catches_late_stray_event_before_marker() {
        let dir = crate::TestDir::new();
        let log_path = dir.join("lab.jsonl");
        fs::write(&log_path, "").unwrap();
        let mut supervisor = Supervisor::new(&dir, Default::default()).unwrap();
        let mut log = LogTail::new(&log_path);

        // Clean stream: only the ordered recorder marker arrives.
        let p1 = log_path.clone();
        let mut clean_barrier = move |_sup: &mut Supervisor, id: u64| -> Result<()> {
            let mut f = fs::OpenOptions::new().append(true).open(&p1)?;
            f.write_all(Record { t_us: 10, event: Event::Marker { id } }.to_line().as_bytes())?;
            f.flush()?;
            Ok(())
        };
        assert_no_trailing_events_via_barrier(
            &mut supervisor,
            &mut log,
            Duration::from_secs(1),
            "clean barrier",
            &mut clean_barrier,
        )
        .unwrap();

        // Late stray motion at any coordinate before the marker must fail (cannot spoof barrier).
        let p2 = log_path.clone();
        let mut motion_barrier = move |_sup: &mut Supervisor, id: u64| -> Result<()> {
            let mut f = fs::OpenOptions::new().append(true).open(&p2)?;
            f.write_all(Record { t_us: 20, event: Event::Motion { x: 11.0, y: 13.0 } }.to_line().as_bytes())?;
            f.write_all(Record { t_us: 30, event: Event::Marker { id } }.to_line().as_bytes())?;
            f.flush()?;
            Ok(())
        };
        let motion_err = assert_no_trailing_events_via_barrier(
            &mut supervisor,
            &mut log,
            Duration::from_secs(1),
            "stray motion barrier",
            &mut motion_barrier,
        )
        .unwrap_err();
        assert!(motion_err.to_string().contains("Motion"), "unexpected error: {motion_err:#}");

        // Late stray click flushed before the barrier marker must fail.
        let p3 = log_path.clone();
        let mut click_barrier = move |_sup: &mut Supervisor, id: u64| -> Result<()> {
            let mut f = fs::OpenOptions::new().append(true).open(&p3)?;
            f.write_all(
                Record {
                    t_us: 40,
                    event: Event::Button { button: Button::Right, pressed: true, x: Some(100.0), y: Some(100.0) },
                }
                .to_line()
                .as_bytes(),
            )?;
            f.write_all(Record { t_us: 50, event: Event::Marker { id } }.to_line().as_bytes())?;
            f.flush()?;
            Ok(())
        };
        let click_err = assert_no_trailing_events_via_barrier(
            &mut supervisor,
            &mut log,
            Duration::from_secs(1),
            "dirty barrier",
            &mut click_barrier,
        )
        .unwrap_err();
        assert!(click_err.to_string().contains("Button"), "unexpected error: {click_err:#}");
    }

    #[test]
    fn ydotool_stub_works_and_logs_under_cleared_env() {
        let _serial = crate::supervisor::TEST_PROCESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = crate::TestDir::new();
        let root = dir.join("ydo'stub dir");
        let bin_dir = root.join("fake-ydotool-bin");
        let invocations_log = root.join("ydotool-invocations.jsonl");
        let sock_str = root.join("lab-ydotoold.sock").to_string_lossy().into_owned();
        let path_env = std::env::var_os("PATH").unwrap_or_default();

        let stub_path = write_ydotool_stub(&bin_dir, &root, &invocations_log, path_env.as_os_str()).unwrap();
        assert!(!invocations_log.exists(), "creating stub must not create log");

        // Mirror `opendyv_platform::ydotool::is_supported_ydotool_cli_at`'s env-cleared probe
        // (no `PATH`, no `OPENDYV_YDOTOOL_LOG`, only `YDOTOOL_SOCKET` and `LC_ALL=C`).
        let help_out = std::process::Command::new(&stub_path)
            .args(["mousemove", "--help"])
            .env_clear()
            .env("YDOTOOL_SOCKET", &sock_str)
            .env("LC_ALL", "C")
            .output()
            .expect("run ydotool stub with cleared env");
        assert!(
            help_out.status.success(),
            "env-cleared help probe failed: status={:?} stdout={:?} stderr={:?}",
            help_out.status,
            String::from_utf8_lossy(&help_out.stdout),
            String::from_utf8_lossy(&help_out.stderr)
        );
        let stdout = String::from_utf8_lossy(&help_out.stdout);
        assert!(stdout.contains("--absolute") && stdout.contains("--wheel"), "unexpected help output: {stdout:?}");

        // Live command invocation with `OPENDYV_YDOTOOL_LOG` set also records cleanly.
        let move_out = std::process::Command::new(&stub_path)
            .args(["mousemove", "--absolute", "--", "320", "240"])
            .env("YDOTOOL_SOCKET", &sock_str)
            .env("OPENDYV_YDOTOOL_LOG", &invocations_log)
            .output()
            .expect("run ydotool stub for live move");
        assert!(move_out.status.success());

        let calls = read_ydotool_calls(&invocations_log, &sock_str).unwrap();
        assert_eq!(
            calls,
            vec![
                vec!["mousemove".to_string(), "--help".to_string()],
                vec![
                    "mousemove".to_string(),
                    "--absolute".to_string(),
                    "--".to_string(),
                    "320".to_string(),
                    "240".to_string(),
                ],
            ]
        );
    }

    #[test]
    fn resolve_python3_skips_inaccessible_env_dependent_and_slow_candidates() {
        let _serial = crate::supervisor::TEST_PROCESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = crate::TestDir::new();
        let probe_dir = dir.join("probes");
        let bad_perm_dir = dir.join("bad-perm-bin");
        let bad_env_dir = dir.join("bad-env-bin");
        let slow_dir = dir.join("slow-bin");
        let good_dir = dir.join("good-bin");
        fs::create_dir_all(&bad_perm_dir).unwrap();
        fs::create_dir_all(&bad_env_dir).unwrap();
        fs::create_dir_all(&slow_dir).unwrap();
        fs::create_dir_all(&good_dir).unwrap();

        let real_python = resolve_python3_path(OsStr::new(""), &probe_dir).unwrap();

        let bad_perm_py = bad_perm_dir.join("python3");
        fs::write(&bad_perm_py, format!("#!/bin/sh\nexec '{}' \"$@\"\n", real_python.display())).unwrap();
        // Mode 0o010 sets an execute bit (`mode & 0o111 != 0`) while denying execute to the owner.
        fs::set_permissions(&bad_perm_py, fs::Permissions::from_mode(0o010)).unwrap();

        // Simulates a PATH-dependent launcher (e.g. pyenv/mise) that finds its interpreter via
        // a custom directory on caller PATH, so it works with caller PATH but fails once
        // `env_clear()` resets PATH.
        let custom_interp = bad_env_dir.join("custom-py-interp");
        fs::write(&custom_interp, format!("#!/bin/sh\nexec '{}' \"$@\"\n", real_python.display())).unwrap();
        fs::set_permissions(&custom_interp, fs::Permissions::from_mode(0o700)).unwrap();
        let bad_env_py = bad_env_dir.join("python3");
        fs::write(&bad_env_py, "#!/bin/sh\nexec custom-py-interp \"$@\"\n").unwrap();
        fs::set_permissions(&bad_env_py, fs::Permissions::from_mode(0o700)).unwrap();

        // Simulates a slow launcher that exceeds `YDOTOOL_HELP_PROBE_TIMEOUT` (500 ms).
        let slow_py = slow_dir.join("python3");
        fs::write(&slow_py, format!("#!/bin/sh\nsleep 0.8\nexec '{}' \"$@\"\n", real_python.display())).unwrap();
        fs::set_permissions(&slow_py, fs::Permissions::from_mode(0o700)).unwrap();

        let good_py = good_dir.join("python3");
        fs::write(&good_py, format!("#!/bin/sh\nexec '{}' \"$@\"\n", real_python.display())).unwrap();
        fs::set_permissions(&good_py, fs::Permissions::from_mode(0o700)).unwrap();

        let joined = std::env::join_paths([&bad_perm_dir, &bad_env_dir, &slow_dir, &good_dir]).unwrap();
        let resolved = resolve_python3_path(joined.as_os_str(), &probe_dir).unwrap();
        // Running as root bypasses owner execute bits; non-root must skip all three bad candidates.
        if unsafe { libc::geteuid() } != 0 {
            assert_eq!(resolved, good_py);
        } else {
            assert!(resolved == bad_perm_py || resolved == good_py);
        }

        // Also verify falling back to system python3 when every PATH candidate is env-dependent or slow.
        let bad_only = std::env::join_paths([&bad_env_dir, &slow_dir]).unwrap();
        let fallback_resolved = resolve_python3_path(bad_only.as_os_str(), &probe_dir).unwrap();
        assert_ne!(fallback_resolved, bad_env_py);
        assert_ne!(fallback_resolved, slow_py);
        assert!(fallback_resolved == Path::new("/usr/bin/python3") || fallback_resolved == Path::new("/bin/python3"));
    }

    #[test]
    fn python3_candidate_probe_isolates_process_group_and_unblocks_sigterm() {
        let _serial = crate::supervisor::TEST_PROCESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = crate::TestDir::new();
        let probe_dir = dir.join("probes");
        let real_python = resolve_python3_path(OsStr::new(""), &probe_dir).unwrap();
        let inspector = dir.join("inspect-python3");
        let report_path = dir.join("isolation.json");
        let parent_pgid = unsafe { libc::getpgrp() };

        // Candidate records its own pid/pgid/blocked-signal mask before forwarding to real Python.
        let script = format!(
            "#!/bin/sh\nexec '{}' -c 'import json, os, signal, sys\nwith open({:?}, \"w\", encoding=\"utf-8\") as f:\n    json.dump({{\"pid\": os.getpid(), \"pgid\": os.getpgrp(), \"sigterm_blocked\": int(signal.SIGTERM) in signal.pthread_sigmask(signal.SIG_BLOCK, set())}}, f)\nos.execv({:?}, [{:?}] + sys.argv[1:])' \"$@\"\n",
            real_python.display(),
            report_path.to_string_lossy(),
            real_python.to_string_lossy(),
            real_python.to_string_lossy(),
        );
        fs::write(&inspector, script).unwrap();
        fs::set_permissions(&inspector, fs::Permissions::from_mode(0o700)).unwrap();

        // Temporarily block SIGTERM on this thread (mirroring `take_over_signals_and_orphans`),
        // verify the probe child still sees SIGTERM unblocked and its own process group.
        let mut block_term: libc::sigset_t = unsafe { std::mem::zeroed() };
        let mut prev_mask: libc::sigset_t = unsafe { std::mem::zeroed() };
        unsafe {
            libc::sigemptyset(&mut block_term);
            libc::sigaddset(&mut block_term, libc::SIGTERM);
            assert_eq!(libc::pthread_sigmask(libc::SIG_BLOCK, &block_term, &mut prev_mask), 0);
        }
        let ok = qualify_python3_candidate(&inspector, &probe_dir, YDOTOOL_HELP_PROBE_TIMEOUT);
        unsafe {
            libc::pthread_sigmask(libc::SIG_SETMASK, &prev_mask, std::ptr::null_mut());
        }
        assert!(ok.unwrap(), "inspector candidate should qualify cleanly");

        let report: serde_json::Value = serde_json::from_str(&fs::read_to_string(&report_path).unwrap()).unwrap();
        assert_eq!(report["pid"], report["pgid"], "probe child must lead its own process group: {report}");
        assert_ne!(
            report["pgid"].as_i64(),
            Some(i64::from(parent_pgid)),
            "probe child must leave parent pgid: {report}"
        );
        assert_eq!(report["sigterm_blocked"], serde_json::json!(false), "probe child must unblock SIGTERM: {report}");
    }
}
