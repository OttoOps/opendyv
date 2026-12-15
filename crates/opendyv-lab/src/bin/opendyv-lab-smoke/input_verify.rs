use std::ffi::OsStr;
use std::fs;
use std::io::{BufRead, BufReader, Write as _};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail, ensure};
use opendyv_lab::record::{Button, Event, Modifiers, Record, ScrollUnit};
use opendyv_platform::{
    DesktopCommandExecutor, DisplayInfo, DisplayServer, ExecutorConfig, InputBackendKind, OverlayState,
    PlatformDiagnostics, collect_diagnostics, detect_display_server, detect_input_backend, list_displays_detailed,
    primary_display,
};
use opendyv_protocol::{CommandBody, CommandExecutionResult, CommandKind, CommandPoint, parse_dsl_line};
use serde::{Deserialize, Serialize};

use crate::expect::LogTail;
use crate::supervisor::{Supervisor, check_interrupt, deadline, pause};
use crate::{HEIGHT, WIDTH};

const SETTLE: Duration = Duration::from_millis(400);
static NEXT_SOCKET_ID: AtomicU64 = AtomicU64::new(1);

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
    // Match `opendyv exec`: under `--dry-run`, never invoke `detect_input_backend` so no OS
    // socket/portal/CLI probes run at all.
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
        let resp = self.call(supervisor, &ProbeRequest::DropAndExit, "drop_and_exit")?;
        ensure!(matches!(resp, ProbeResponse::Ok), "unexpected response for drop_and_exit: {resp:?}");
        let _ = self.writer.shutdown(std::net::Shutdown::Both);
        supervisor.finish_daemon(self.pid, deadline(self.timeout)?)?;
        let _ = fs::remove_file(&self.socket_path);
        Ok(())
    }

    pub fn shutdown_and_finish(mut self, supervisor: &mut Supervisor) -> Result<()> {
        let resp = self.call(supervisor, &ProbeRequest::Shutdown, "shutdown")?;
        ensure!(matches!(resp, ProbeResponse::Ok), "unexpected response for shutdown: {resp:?}");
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

fn wait_pointer_at(supervisor: &mut Supervisor, log: &mut LogTail, timeout: Duration, ex: f64, ey: f64) -> Result<()> {
    log.wait(
        supervisor,
        timeout,
        &format!("pointer at ({ex}, {ey})"),
        |event| matches!(event, Event::Enter { x, y } | Event::Motion { x, y } if is_near(*x, ex) && is_near(*y, ey)),
    )?;
    Ok(())
}

fn wait_pointer_at_without_buttons(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    ex: f64,
    ey: f64,
) -> Result<()> {
    let mut stray_button = None;
    log.wait(supervisor, timeout, &format!("pointer at ({ex}, {ey})"), |event| {
        if let Event::Button { .. } = event {
            stray_button.get_or_insert_with(|| event.clone());
        }
        matches!(event, Event::Enter { x, y } | Event::Motion { x, y } if is_near(*x, ex) && is_near(*y, ey))
    })?;
    ensure!(stray_button.is_none(), "unexpected extra button event before moving to ({ex}, {ey}): {stray_button:?}");
    Ok(())
}

fn wait_button_click(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    expected_button: Button,
    ex: f64,
    ey: f64,
    clicks: usize,
) -> Result<()> {
    for n in 1..=clicks {
        log.wait(
            supervisor,
            timeout,
            &format!("{expected_button:?} press {n}/{clicks} at ({ex}, {ey})"),
            |event| matches!(event, Event::Button { button, pressed: true, x, y } if *button == expected_button && at_xy(*x, *y, ex, ey)),
        )?;
        log.wait(
            supervisor,
            timeout,
            &format!("{expected_button:?} release {n}/{clicks} at ({ex}, {ey})"),
            |event| matches!(event, Event::Button { button, pressed: false, x, y } if *button == expected_button && at_xy(*x, *y, ex, ey)),
        )?;
    }
    Ok(())
}

fn wait_scroll_delta(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    expected_dx: f64,
    expected_dy: f64,
    at: (f64, f64),
) -> Result<()> {
    let mut acc_dx = 0.0f64;
    let mut acc_dy = 0.0f64;
    let mut count = 0usize;
    log.wait(
        supervisor,
        timeout,
        &format!("scroll delta ({expected_dx}, {expected_dy}) at ({}, {})", at.0, at.1),
        |event| {
            let Event::Scroll { unit, dx, dy, x, y } = event else {
                return false;
            };
            if *unit != ScrollUnit::Line || !at_xy(*x, *y, at.0, at.1) {
                return false;
            }
            acc_dx += *dx;
            acc_dy += *dy;
            count += 1;
            is_near(acc_dx, expected_dx) && is_near(acc_dy, expected_dy)
        },
    )?;
    pause(Duration::from_millis(120))?;
    let extra: Vec<Record> =
        log.drain(supervisor)?.into_iter().filter(|r| matches!(r.event, Event::Scroll { .. })).collect();
    ensure!(
        extra.is_empty(),
        "expected scroll delta ({expected_dx}, {expected_dy}) in {count} event(s), but got extra scroll event(s): {extra:?}"
    );
    Ok(())
}

fn wait_key_tap(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    expected_code: &str,
    expected_key: &str,
    expected_text: Option<&str>,
) -> Result<()> {
    log.wait(supervisor, timeout, &format!("key {expected_code} ({expected_key}) pressed"), |event| {
        matches!(
            event,
            Event::Key { key, code, text, pressed: true, repeat: false }
                if code == expected_code
                    && key == expected_key
                    && expected_text.is_none_or(|t| text.as_deref() == Some(t))
        )
    })?;
    log.wait(
        supervisor,
        timeout,
        &format!("key {expected_code} released"),
        |event| matches!(event, Event::Key { code, pressed: false, repeat: false, .. } if code == expected_code),
    )?;
    Ok(())
}

fn wait_all_released(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    expected_button: Button,
    expected_mod_code: &str,
    expected_key_code: &str,
    what: &str,
) -> Result<()> {
    let mut btn_up = false;
    let mut mod_up = false;
    let mut key_up = false;
    let mut mods_clear = false;
    log.wait(supervisor, timeout, what, |event| {
        match event {
            Event::Button { button, pressed: false, .. } if *button == expected_button => btn_up = true,
            Event::Key { code, pressed: false, repeat: false, .. } if code == expected_mod_code => mod_up = true,
            Event::Key { code, pressed: false, repeat: false, .. } if code == expected_key_code => key_up = true,
            Event::Modifiers(Modifiers { shift: false, ctrl: false, alt: false, super_key: false }) => {
                mods_clear = true
            }
            _ => {}
        }
        btn_up && mod_up && key_up && mods_clear
    })?;
    Ok(())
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
/// focused `opendyv-lab` target window, asserting exact pointer positions, buttons, scroll deltas,
/// keystrokes, modifiers, and held-state release in `lab.jsonl`.
pub fn verify_full_input_suite(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    expected_server: DisplayServer,
    expected_backend: InputBackendKind,
    timeout: Duration,
    say: &dyn Fn(&str),
) -> Result<()> {
    let label = format!("{expected_backend:?}");
    log.drain(supervisor)?;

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
    wait_pointer_at(supervisor, log, timeout, 320.0, 240.0)?;

    let mut move_norm = CommandBody::empty(CommandKind::Move);
    move_norm.x = Some(0.5);
    move_norm.y = Some(0.5);
    session.execute_ok(supervisor, "move-abs-norm", move_norm)?;
    wait_pointer_at(supervisor, log, timeout, 640.0, 360.0)?;

    let mut move_rel_1 = CommandBody::empty(CommandKind::Move);
    move_rel_1.x = Some(40.0);
    move_rel_1.y = Some(-30.0);
    move_rel_1.relative = Some(true);
    session.execute_ok(supervisor, "move-rel-pos-neg", move_rel_1)?;
    wait_pointer_at(supervisor, log, timeout, 680.0, 330.0)?;

    let mut move_rel_2 = CommandBody::empty(CommandKind::Move);
    move_rel_2.x = Some(-20.0);
    move_rel_2.y = Some(15.0);
    move_rel_2.relative = Some(true);
    session.execute_ok(supervisor, "move-rel-neg-pos", move_rel_2)?;
    wait_pointer_at(supervisor, log, timeout, 660.0, 345.0)?;

    session.execute_dsl_ok(supervisor, "dsl-move", "move 250,180")?;
    wait_pointer_at(supervisor, log, timeout, 250.0, 180.0)?;
    say(&format!("input ({label}): move abs (pixel + normalized) and rel verified"));

    // 2. Click (left/right/middle + single/double/triple).
    session.execute_dsl_ok(supervisor, "click-left-single", "click")?;
    wait_button_click(supervisor, log, timeout, Button::Left, 250.0, 180.0, 1)?;

    let mut click_right = CommandBody::empty(CommandKind::Click);
    click_right.button = Some("right".into());
    click_right.x = Some(260.0);
    click_right.y = Some(190.0);
    session.execute_ok(supervisor, "click-right-single", click_right)?;
    wait_pointer_at_without_buttons(supervisor, log, timeout, 260.0, 190.0)?;
    wait_button_click(supervisor, log, timeout, Button::Right, 260.0, 190.0, 1)?;

    let mut click_middle = CommandBody::empty(CommandKind::Click);
    click_middle.button = Some("middle".into());
    click_middle.x = Some(270.0);
    click_middle.y = Some(200.0);
    session.execute_ok(supervisor, "click-middle-single", click_middle)?;
    wait_pointer_at_without_buttons(supervisor, log, timeout, 270.0, 200.0)?;
    wait_button_click(supervisor, log, timeout, Button::Middle, 270.0, 200.0, 1)?;

    let mut click_double = CommandBody::empty(CommandKind::Click);
    click_double.button = Some("left".into());
    click_double.action = Some("double".into());
    click_double.x = Some(280.0);
    click_double.y = Some(210.0);
    session.execute_ok(supervisor, "click-left-double", click_double)?;
    wait_pointer_at_without_buttons(supervisor, log, timeout, 280.0, 210.0)?;
    wait_button_click(supervisor, log, timeout, Button::Left, 280.0, 210.0, 2)?;

    let mut click_triple = CommandBody::empty(CommandKind::Click);
    click_triple.button = Some("left".into());
    click_triple.action = Some("triple".into());
    click_triple.x = Some(290.0);
    click_triple.y = Some(220.0);
    session.execute_ok(supervisor, "click-left-triple", click_triple)?;
    wait_pointer_at_without_buttons(supervisor, log, timeout, 290.0, 220.0)?;
    wait_button_click(supervisor, log, timeout, Button::Left, 290.0, 220.0, 3)?;
    say(&format!("input ({label}): click left/right/middle and single/double/triple verified"));

    // 3. Drag (from -> to with left button held throughout motion).
    let mut drag = CommandBody::empty(CommandKind::Drag);
    drag.button = Some("left".into());
    drag.from = Some(CommandPoint { x: 300.0, y: 250.0 });
    drag.to = Some(CommandPoint { x: 420.0, y: 310.0 });
    session.execute_ok(supervisor, "drag-left", drag)?;
    wait_pointer_at_without_buttons(supervisor, log, timeout, 300.0, 250.0)?;
    log.wait(supervisor, timeout, "drag left press at (300, 250)", |event| {
        matches!(event, Event::Button { button: Button::Left, pressed: true, x, y } if at_xy(*x, *y, 300.0, 250.0))
    })?;
    wait_pointer_at(supervisor, log, timeout, 420.0, 310.0)?;
    log.wait(supervisor, timeout, "drag left release at (420, 310)", |event| {
        matches!(event, Event::Button { button: Button::Left, pressed: false, x, y } if at_xy(*x, *y, 420.0, 310.0))
    })?;
    say(&format!("input ({label}): drag (300,250) -> (420,310) verified"));

    // 4. Scroll (+/- dy and +/- dx).
    log.drain(supervisor)?;
    let mut scroll_up = CommandBody::empty(CommandKind::Scroll);
    scroll_up.dy = Some(-120.0);
    session.execute_ok(supervisor, "scroll-up", scroll_up)?;
    wait_scroll_delta(supervisor, log, timeout, 0.0, 1.0, (420.0, 310.0))?;

    let mut scroll_down = CommandBody::empty(CommandKind::Scroll);
    scroll_down.dy = Some(240.0);
    session.execute_ok(supervisor, "scroll-down-2", scroll_down)?;
    wait_scroll_delta(supervisor, log, timeout, 0.0, -2.0, (420.0, 310.0))?;

    let mut scroll_right = CommandBody::empty(CommandKind::Scroll);
    scroll_right.dx = Some(120.0);
    session.execute_ok(supervisor, "scroll-right", scroll_right)?;
    wait_scroll_delta(supervisor, log, timeout, -1.0, 0.0, (420.0, 310.0))?;

    let mut scroll_left = CommandBody::empty(CommandKind::Scroll);
    scroll_left.dx = Some(-120.0);
    session.execute_ok(supervisor, "scroll-left", scroll_left)?;
    wait_scroll_delta(supervisor, log, timeout, 1.0, 0.0, (420.0, 310.0))?;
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
        wait_key_tap(supervisor, log, timeout, code, key, text)?;
    }
    say(&format!("input ({label}): press (a, Delete, Backspace, Enter, Tab, ArrowLeft) verified"));

    // 6. Text ("Hi 42!"): uppercase, lowercase, space, digits, shifted punctuation.
    session.execute_dsl_ok(supervisor, "text-mixed", "type Hi 42!")?;
    for (code, expected_key, expected_text) in [
        ("KeyH", "H", Some("H")),
        ("KeyI", "i", Some("i")),
        ("Space", "Space", Some(" ")),
        ("Digit4", "4", Some("4")),
        ("Digit2", "2", Some("2")),
        ("Digit1", "!", Some("!")),
    ] {
        wait_key_tap(supervisor, log, timeout, code, expected_key, expected_text)?;
    }
    say(&format!("input ({label}): text \"Hi 42!\" verified"));

    // 7. Hold + release via DSL (verifies `hold left` presses Left mouse button, not ArrowLeft).
    log.drain(supervisor)?;
    session.execute_dsl_ok(supervisor, "dsl-hold-left", "hold left")?;
    let mut saw_arrow_left = false;
    log.wait(supervisor, timeout, "hold left button press", |event| {
        if matches!(event, Event::Key { code, .. } if code == "ArrowLeft") {
            saw_arrow_left = true;
        }
        matches!(event, Event::Button { button: Button::Left, pressed: true, .. })
    })?;
    ensure!(!saw_arrow_left, "`hold left` erroneously pressed ArrowLeft instead of Left mouse button");

    session.execute_dsl_ok(supervisor, "dsl-hold-shift", "hold shift")?;
    log.wait(supervisor, timeout, "hold shift modifier active", |event| {
        matches!(event, Event::Modifiers(Modifiers { shift: true, ctrl: false, alt: false, super_key: false }))
    })?;

    session.execute_dsl_ok(supervisor, "dsl-hold-b", "hold b")?;
    log.wait(supervisor, timeout, "hold key B pressed", |event| {
        matches!(event, Event::Key { code, key, pressed: true, repeat: false, .. } if code == "KeyB" && key == "B")
    })?;

    session.execute_dsl_ok(supervisor, "dsl-release", "release")?;
    wait_all_released(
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
    log.wait(supervisor, timeout, "hotkey shift active", |event| {
        matches!(event, Event::Modifiers(Modifiers { shift: true, ctrl: false, alt: false, super_key: false }))
    })?;
    log.wait(supervisor, timeout, "hotkey Shift+A key press", |event| {
        matches!(
            event,
            Event::Key { key, code, text, pressed: true, repeat: false }
                if code == "KeyA" && key == "A" && text.as_deref() == Some("A")
        )
    })?;
    let (mut a_up, mut shift_up) = (false, false);
    log.wait(supervisor, timeout, "hotkey shift+a released", |event| {
        a_up |= matches!(event, Event::Key { code, pressed: false, repeat: false, .. } if code == "KeyA");
        shift_up |=
            matches!(event, Event::Modifiers(Modifiers { shift: false, ctrl: false, alt: false, super_key: false }));
        a_up && shift_up
    })?;

    session.execute_dsl_ok(supervisor, "hotkey-ctrl-c", "hotkey ctrl+c")?;
    log.wait(supervisor, timeout, "hotkey ctrl active", |event| {
        matches!(event, Event::Modifiers(Modifiers { shift: false, ctrl: true, alt: false, super_key: false }))
    })?;
    log.wait(
        supervisor,
        timeout,
        "hotkey Ctrl+C key press",
        |event| matches!(event, Event::Key { code, pressed: true, repeat: false, .. } if code == "KeyC"),
    )?;
    let (mut c_up, mut ctrl_up) = (false, false);
    log.wait(supervisor, timeout, "hotkey ctrl+c released", |event| {
        c_up |= matches!(event, Event::Key { code, pressed: false, repeat: false, .. } if code == "KeyC");
        ctrl_up |=
            matches!(event, Event::Modifiers(Modifiers { shift: false, ctrl: false, alt: false, super_key: false }));
        c_up && ctrl_up
    })?;

    session.execute_dsl_ok(supervisor, "hotkey-cmd-z", "hotkey cmd+z")?;
    log.wait(supervisor, timeout, "hotkey cmd->ctrl active", |event| {
        matches!(event, Event::Modifiers(Modifiers { shift: false, ctrl: true, alt: false, super_key: false }))
    })?;
    log.wait(
        supervisor,
        timeout,
        "hotkey Cmd+Z key press",
        |event| matches!(event, Event::Key { code, pressed: true, repeat: false, .. } if code == "KeyZ"),
    )?;
    let (mut z_up, mut cmd_ctrl_up) = (false, false);
    log.wait(supervisor, timeout, "hotkey cmd+z released", |event| {
        z_up |= matches!(event, Event::Key { code, pressed: false, repeat: false, .. } if code == "KeyZ");
        cmd_ctrl_up |=
            matches!(event, Event::Modifiers(Modifiers { shift: false, ctrl: false, alt: false, super_key: false }));
        z_up && cmd_ctrl_up
    })?;
    say(&format!("input ({label}): hotkey (shift+a, ctrl+c, cmd+z) verified"));

    session.shutdown_and_finish(supervisor)?;
    Ok(())
}

/// Verifies deterministic release of held mouse buttons and keys on:
/// 1. explicit `DesktopCommandExecutor::release_all()`,
/// 2. command cancellation (`execute_cancellable` cancelled mid-command), and
/// 3. session exit / `Drop` of `DesktopCommandExecutor` without calling `release_all()`.
pub fn verify_teardown_release(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    expected_backend: InputBackendKind,
    timeout: Duration,
    say: &dyn Fn(&str),
) -> Result<()> {
    let label = format!("{expected_backend:?}");
    log.drain(supervisor)?;

    let mut session = ProbeSession::start(supervisor, "input-teardown", false, None, &[], timeout)?;
    ensure!(
        session.ready.executor_backend == expected_backend,
        "expected backend {expected_backend:?} in teardown probe, got {:?}",
        session.ready.executor_backend
    );

    // Move inside the window so button events are always logged at a deterministic coordinate.
    session.execute_dsl_ok(supervisor, "teardown-move", "move 350,260")?;
    wait_pointer_at(supervisor, log, timeout, 350.0, 260.0)?;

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
    wait_all_released(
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
    wait_all_released(
        supervisor,
        log,
        timeout,
        Button::Right,
        "ControlLeft",
        "KeyM",
        "cancel releasing KeyM, ControlLeft, and Right",
    )?;

    // (c) Dropping `DesktopCommandExecutor` on session exit without calling `release_all()`.
    session.execute_dsl_ok(supervisor, "hold-c-btn", "hold middle")?;
    log.wait(supervisor, timeout, "middle button held before drop", |event| {
        matches!(event, Event::Button { button: Button::Middle, pressed: true, .. })
    })?;
    session.execute_dsl_ok(supervisor, "hold-c-mod", "hold shift")?;
    log.wait(supervisor, timeout, "shift held before drop", |event| {
        matches!(event, Event::Modifiers(Modifiers { shift: true, .. }))
    })?;
    session.execute_dsl_ok(supervisor, "hold-c-key", "hold q")?;
    log.wait(
        supervisor,
        timeout,
        "KeyQ held before drop",
        |event| matches!(event, Event::Key { code, pressed: true, repeat: false, .. } if code == "KeyQ"),
    )?;
    session.drop_and_finish(supervisor)?;
    wait_all_released(
        supervisor,
        log,
        timeout,
        Button::Middle,
        "ShiftLeft",
        "KeyQ",
        "Drop releasing KeyQ, ShiftLeft, and Middle",
    )?;

    say(&format!("teardown ({label}): release_all, cancellation, and Drop released all held keys and buttons"));
    Ok(())
}

/// Verifies `--dry-run` executes every desktop command and DSL line cleanly while delivering zero
/// synthetic input events to `opendyv-lab`.
pub fn verify_dry_run_isolation(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    label: &str,
    extra_env: &[(&str, &str)],
    timeout: Duration,
    say: &dyn Fn(&str),
) -> Result<()> {
    pause(Duration::from_millis(100))?;
    log.drain(supervisor)?;

    let mut session = ProbeSession::start(supervisor, "input-dry-run", true, None, extra_env, timeout)?;
    ensure!(
        session.ready.executor_backend == InputBackendKind::DryRun,
        "expected InputBackendKind::DryRun in --dry-run probe, got {:?}",
        session.ready.executor_backend
    );

    let structured = all_desktop_input_commands();
    let structured_count = structured.len();
    for (id, cmd) in structured {
        let res = session.execute(supervisor, id, cmd)?;
        ensure!(
            res.ok && res.output.as_deref() == Some("dry-run"),
            "expected dry-run ok response for {id}, got {res:?}"
        );
    }
    for (id, line) in ALL_DSL_LINES {
        let res = session.execute_dsl(supervisor, id, line)?;
        ensure!(
            res.ok && res.output.as_deref() == Some("dry-run"),
            "expected dry-run ok response for {id} ({line:?}), got {res:?}"
        );
    }

    session.release_all(supervisor)?;
    session.drop_and_finish(supervisor)?;

    pause(SETTLE)?;
    let records = log.drain(supervisor)?;
    assert_no_synthetic_input(&records, label)?;

    say(&format!(
        "dry-run ({label}): {structured_count} structured commands + {} DSL lines produced 0 synthetic events",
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

    // Explicitly forced Portal backend without RemoteDesktop must fail cleanly (no hang, no ok: true).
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
        portal_err.contains("RemoteDesktop") || portal_err.contains("LinuxWaylandPortal"),
        "unexpected forced Portal error: {portal_err:?}"
    );
    portal_session.shutdown_and_finish(supervisor)?;

    // Explicitly forced ydotool backend without ydotoold socket must fail cleanly.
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
        ydotool_err.contains("ydotool") || ydotool_err.contains("ydotoold"),
        "unexpected forced ydotool error: {ydotool_err:?}"
    );
    ydotool_session.shutdown_and_finish(supervisor)?;

    pause(Duration::from_millis(150))?;
    let records = log.drain(supervisor)?;
    assert_no_synthetic_input(&records, "wayland unavailable")?;

    say(&format!(
        "input (wayland Unavailable): auto-detect reported Unavailable; all {count} commands + forced Portal/ydotool reported explicit errors with 0 events"
    ));
    Ok(())
}

/// Verifies hardened `ydotool` 1.x fallback auto-detection (`AF_UNIX/SOCK_DGRAM` socket + `--help`
/// probe), `--` CLI option termination, full command coverage, teardown release, and `--dry-run`
/// zero-invocation isolation inside the live Wayland session.
pub fn verify_wayland_ydotool_fallback(
    supervisor: &mut Supervisor,
    log: &mut LogTail,
    timeout: Duration,
    say: &dyn Fn(&str),
) -> Result<()> {
    let runtime = PathBuf::from(supervisor.env("XDG_RUNTIME_DIR").context("no XDG_RUNTIME_DIR")?);
    let sock_path = runtime.join("lab-ydotoold.sock");
    let _ = fs::remove_file(&sock_path);
    let _dgram_socket = std::os::unix::net::UnixDatagram::bind(&sock_path)
        .with_context(|| format!("cannot bind mock ydotoold SOCK_DGRAM socket {}", sock_path.display()))?;

    let bin_dir = supervisor.dir().join("fake-ydotool-bin");
    fs::create_dir_all(&bin_dir)?;
    let invocations_log = supervisor.dir().join("ydotool-invocations.jsonl");
    let stub_path = bin_dir.join("ydotool");
    let stub_script = r#"#!/usr/bin/env python3
import json, os, sys
args = sys.argv[1:]
log_path = os.environ["OPENDYV_YDOTOOL_LOG"]
with open(log_path, "a", encoding="utf-8") as f:
    f.write(json.dumps({"args": args, "socket": os.environ.get("YDOTOOL_SOCKET")}) + "\n")
if len(args) >= 2 and args[0] == "mousemove" and args[1] == "--help":
    print("Usage: mousemove [--absolute] [--wheel] [-x X] [-y Y] [-- DX DY]")
"#;
    fs::write(&stub_path, stub_script)?;
    fs::set_permissions(&stub_path, fs::Permissions::from_mode(0o755))?;

    let existing_path = supervisor.env("PATH").unwrap_or_default().to_string_lossy().into_owned();
    let test_path = format!("{}:{existing_path}", bin_dir.display());
    let sock_str = sock_path.to_string_lossy().into_owned();
    let log_str = invocations_log.to_string_lossy().into_owned();
    let extra_env = [
        ("PATH", test_path.as_str()),
        ("YDOTOOL_SOCKET", sock_str.as_str()),
        ("OPENDYV_YDOTOOL_LOG", log_str.as_str()),
    ];

    // 1. `--dry-run` must not invoke `ydotool` at all (not even `mousemove --help`).
    verify_dry_run_isolation(supervisor, log, "wayland ydotool env", &extra_env, timeout, say)?;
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

    // Move abs, move rel with negative deltas (`--` safety), clicks, drag, scrolls (`--` safety),
    // text with leading dash + backslash + newline, press delete, hold + release, hotkey, and
    // drop-time release of held button + key.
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

    // Unsupported ydotool commands must return explicit `ok: false` errors, never silent `ok: true`.
    let mut non_ascii_text = CommandBody::empty(CommandKind::Text);
    non_ascii_text.text = Some("café".into());
    let non_ascii_res = session.execute(supervisor, "ydo-non-ascii", non_ascii_text)?;
    ensure!(!non_ascii_res.ok, "ydotool must reject non-ASCII text, got {non_ascii_res:?}");

    let mut bad_drag = CommandBody::empty(CommandKind::Drag);
    bad_drag.to = Some(CommandPoint { x: 200.0, y: 200.0 });
    let bad_drag_res = session.execute(supervisor, "ydo-abs-drag-no-from", bad_drag)?;
    ensure!(!bad_drag_res.ok, "ydotool must reject absolute drag without 'from', got {bad_drag_res:?}");

    session.execute_dsl_ok(supervisor, "ydo-press-del", "press delete")?;
    session.execute_dsl_ok(supervisor, "ydo-hotkey", "hotkey ctrl+c")?;
    session.execute_dsl_ok(supervisor, "ydo-hold-btn", "hold middle")?;
    session.execute_dsl_ok(supervisor, "ydo-hold-key", "hold shift")?;
    session.drop_and_finish(supervisor)?;

    let raw = fs::read_to_string(&invocations_log).context("missing ydotool invocations log")?;
    let calls: Vec<Vec<String>> = raw
        .lines()
        .map(|line| {
            let v: serde_json::Value = serde_json::from_str(line)?;
            ensure!(v["socket"].as_str() == Some(sock_str.as_str()), "unexpected YDOTOOL_SOCKET in {v}");
            let args: Vec<String> = serde_json::from_value(v["args"].clone())?;
            Ok(args)
        })
        .collect::<Result<_>>()?;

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
    // Drag relative segment: (180 - 100, 90 - 120) = (80, -30) with `--`, bracketed by left down/up.
    ensure!(has(&["click", "--", "0x40"]), "expected drag left press (0x40), got {calls:?}");
    ensure!(has(&["mousemove", "--", "80", "-30"]), "expected `--`-terminated relative drag segment, got {calls:?}");
    ensure!(has(&["click", "--", "0x80"]), "expected drag left release (0x80), got {calls:?}");
    ensure!(
        has(&["mousemove", "--wheel", "--", "0", "1"]) && has(&["mousemove", "--wheel", "--", "-1", "0"]),
        "expected `--`-terminated vertical/horizontal wheel scrolls, got {calls:?}"
    );
    // Leading-dash text must be preceded by `--` and split around `\` and `\n`.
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
    // KEY_DELETE = 111, KEY_BACKSLASH = 43, KEY_ENTER = 28, KEY_LEFTCTRL = 29, KEY_C = 46,
    // KEY_LEFTSHIFT = 42, middle up = 0x82.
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
        "input (wayland LinuxYdotool fallback): auto-detected via SOCK_DGRAM + 1.x CLI probe; {} `--`-safe invocations + error rejection + LIFO teardown + dry-run verified",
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
}
