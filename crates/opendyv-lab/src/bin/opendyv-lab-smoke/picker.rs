use std::ffi::OsStr;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::num::NonZeroU32;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::rc::Rc;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail, ensure};
use opendyv_platform::ghost::bridge::InputWorker;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use softbuffer::{Context as Drawing, Surface};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{ElementState, KeyEvent, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, EventLoop};
use winit::platform::wayland::WindowAttributesExtWayland;
use winit::window::{Window, WindowId};
use x11rb::connection::Connection;
use x11rb::protocol::Event as X11Event;
use x11rb::protocol::xproto::{
    self, AtomEnum, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode, GrabStatus, PropMode, WindowClass,
};
use x11rb::wrapper::ConnectionExt as _;

use crate::Context;
use crate::supervisor::{Supervisor, deadline, pause};
use crate::windows::{WindowsProbe, probe_windows};

const X11_ALPHA_CLASS: &str = "PickerAlpha";
const X11_BETA_CLASS: &str = "PickerBeta";
const SWAY_ALPHA_APP_ID: &str = "opendyv-picker-alpha";
const SWAY_BETA_APP_ID: &str = "opendyv-picker-beta";

const ALPHA_RECT: (i16, i16, u16, u16) = (160, 140, 320, 220);
const BETA_RECT: (i16, i16, u16, u16) = (640, 200, 320, 220);
const EMPTY_POINT: (i32, i32) = (30, 30);
const READY_MARKER: &str = "Click a window to target";

#[derive(Debug, Clone, Serialize, Deserialize)]
struct X11FixtureMeta {
    pid: u32,
    alpha: u32,
    beta: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct SwayFixtureMeta {
    pid: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TargetInputEvent {
    target: String,
    kind: String,
    detail: String,
}

fn events_path_for(out: &Path) -> PathBuf {
    out.with_extension("events.jsonl")
}

fn append_event(path: &Path, event: &TargetInputEvent) -> io::Result<()> {
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    serde_json::to_writer(&mut file, event)?;
    file.write_all(b"\n")?;
    file.flush()
}

fn read_events(path: &Path) -> Result<Vec<TargetInputEvent>> {
    match fs::read_to_string(path) {
        Ok(text) => text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).with_context(|| format!("bad fixture event line: {line}")))
            .collect(),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(err) => Err(err.into()),
    }
}

pub fn run_x11_fixture(out: Option<&Path>) -> ExitCode {
    let Some(out) = out else {
        eprintln!("picker-x11-fixture requires --fixture-out");
        return ExitCode::FAILURE;
    };
    match x11_fixture_main(out) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err:#}");
            ExitCode::FAILURE
        }
    }
}

fn x11_fixture_main(out: &Path) -> Result<()> {
    let events_log = events_path_for(out);
    let (conn, screen_num) = x11rb::connect(None).context("cannot connect to X11 for picker fixture")?;
    let screen = &conn.setup().roots[screen_num];
    let mask = EventMask::BUTTON_PRESS
        | EventMask::BUTTON_RELEASE
        | EventMask::KEY_PRESS
        | EventMask::KEY_RELEASE
        | EventMask::EXPOSURE;

    let create = |rect: (i16, i16, u16, u16), class: &[u8], title: &[u8], pixel: u32| -> Result<u32> {
        let win = conn.generate_id()?;
        let aux = CreateWindowAux::new().background_pixel(pixel).event_mask(mask);
        conn.create_window(
            x11rb::COPY_DEPTH_FROM_PARENT,
            win,
            screen.root,
            rect.0,
            rect.1,
            rect.2,
            rect.3,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &aux,
        )?;
        conn.change_property8(PropMode::REPLACE, win, AtomEnum::WM_CLASS, AtomEnum::STRING, class)?;
        conn.change_property8(PropMode::REPLACE, win, AtomEnum::WM_NAME, AtomEnum::STRING, title)?;
        conn.map_window(win)?;
        Ok(win)
    };

    let alpha = create(ALPHA_RECT, b"picker-alpha\0PickerAlpha\0", b"Picker Alpha Target", screen.white_pixel)?;
    let beta = create(BETA_RECT, b"picker-beta\0PickerBeta\0", b"Picker Beta Target", screen.white_pixel)?;
    conn.sync()?;

    let meta = X11FixtureMeta { pid: std::process::id(), alpha, beta };
    let partial = out.with_extension("partial");
    fs::write(&partial, serde_json::to_vec(&meta)?)?;
    fs::rename(&partial, out)?;

    let target_name = |window: u32| -> &'static str {
        if window == alpha {
            X11_ALPHA_CLASS
        } else if window == beta {
            X11_BETA_CLASS
        } else {
            "other"
        }
    };

    loop {
        let event = conn.wait_for_event().context("X11 picker fixture wait_for_event failed")?;
        let record = match event {
            X11Event::ButtonPress(ev) => Some(TargetInputEvent {
                target: target_name(ev.event).into(),
                kind: "button_press".into(),
                detail: ev.detail.to_string(),
            }),
            X11Event::ButtonRelease(ev) => Some(TargetInputEvent {
                target: target_name(ev.event).into(),
                kind: "button_release".into(),
                detail: ev.detail.to_string(),
            }),
            X11Event::KeyPress(ev) => Some(TargetInputEvent {
                target: target_name(ev.event).into(),
                kind: "key_press".into(),
                detail: ev.detail.to_string(),
            }),
            X11Event::KeyRelease(ev) => Some(TargetInputEvent {
                target: target_name(ev.event).into(),
                kind: "key_release".into(),
                detail: ev.detail.to_string(),
            }),
            _ => None,
        };
        if let Some(record) = record {
            append_event(&events_log, &record)?;
        }
    }
}

pub fn run_sway_fixture(out: Option<&Path>) -> ExitCode {
    let Some(out) = out else {
        eprintln!("picker-sway-fixture requires --fixture-out");
        return ExitCode::FAILURE;
    };
    let result = EventLoop::new().map_err(anyhow::Error::from).and_then(|event_loop| {
        let mut app = SwayPickerFixture {
            out: out.to_owned(),
            events_log: events_path_for(out),
            windows: Vec::new(),
            written: false,
            failure: None,
        };
        event_loop.run_app(&mut app)?;
        app.failure.map_or(Ok(()), Err)
    });
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err:#}");
            ExitCode::FAILURE
        }
    }
}

struct SwayPainted {
    app_id: &'static str,
    window: Rc<Window>,
    surface: Surface<Rc<Window>, Rc<Window>>,
    color: u32,
    presented: bool,
}

struct SwayPickerFixture {
    out: PathBuf,
    events_log: PathBuf,
    windows: Vec<SwayPainted>,
    written: bool,
    failure: Option<anyhow::Error>,
}

impl SwayPickerFixture {
    fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<()> {
        for (app_id, title, color) in [
            (SWAY_ALPHA_APP_ID, "Picker Alpha Target", 0x0022_66cc),
            (SWAY_BETA_APP_ID, "Picker Beta Target", 0x0022_aa66),
        ] {
            let attributes = Window::default_attributes()
                .with_title(title)
                .with_name(app_id, "")
                .with_inner_size(LogicalSize::new(f64::from(ALPHA_RECT.2), f64::from(ALPHA_RECT.3)));
            let window = Rc::new(event_loop.create_window(attributes)?);
            let drawing = Drawing::new(window.clone()).map_err(|err| anyhow!("cannot draw {app_id}: {err}"))?;
            let surface =
                Surface::new(&drawing, window.clone()).map_err(|err| anyhow!("cannot draw {app_id}: {err}"))?;
            window.request_redraw();
            self.windows.push(SwayPainted { app_id, window, surface, color, presented: false });
        }
        Ok(())
    }

    fn paint(&mut self, id: WindowId) -> Result<()> {
        let Some(painted) = self.windows.iter_mut().find(|w| w.window.id() == id) else { return Ok(()) };
        let size = painted.window.inner_size();
        let (Some(width), Some(height)) = (NonZeroU32::new(size.width), NonZeroU32::new(size.height)) else {
            return Ok(());
        };
        painted.surface.resize(width, height).map_err(|err| anyhow!("resize failed: {err}"))?;
        let mut buffer = painted.surface.buffer_mut().map_err(|err| anyhow!("buffer map failed: {err}"))?;
        buffer.fill(painted.color);
        buffer.present().map_err(|err| anyhow!("present failed: {err}"))?;
        painted.presented = true;
        if !self.written && self.windows.iter().all(|w| w.presented) {
            let partial = self.out.with_extension("partial");
            fs::write(&partial, serde_json::to_vec(&SwayFixtureMeta { pid: std::process::id() })?)?;
            fs::rename(&partial, &self.out)?;
            self.written = true;
        }
        Ok(())
    }

    fn target_name(&self, id: WindowId) -> &'static str {
        self.windows.iter().find(|w| w.window.id() == id).map_or("other", |w| w.app_id)
    }

    fn record_input(&self, id: WindowId, kind: &str, detail: String) -> Result<()> {
        let target = self.target_name(id);
        append_event(&self.events_log, &TargetInputEvent { target: target.into(), kind: kind.into(), detail })?;
        Ok(())
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, err: anyhow::Error) {
        self.failure = Some(err);
        event_loop.exit();
    }
}

impl ApplicationHandler for SwayPickerFixture {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.windows.is_empty()
            && let Err(err) = self.open(event_loop)
        {
            self.fail(event_loop, err);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, id: WindowId, event: WindowEvent) {
        let result = match event {
            WindowEvent::RedrawRequested => self.paint(id),
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                if let Some(painted) = self.windows.iter().find(|w| w.window.id() == id) {
                    painted.window.request_redraw();
                }
                Ok(())
            }
            WindowEvent::CursorEntered { .. } => self.record_input(id, "cursor_enter", String::new()),
            WindowEvent::CursorMoved { position, .. } => {
                self.record_input(id, "cursor_moved", format!("{:.0},{:.0}", position.x, position.y))
            }
            WindowEvent::MouseInput { state, button, .. } => {
                let kind = match state {
                    ElementState::Pressed => "button_press",
                    ElementState::Released => "button_release",
                };
                let detail = match button {
                    MouseButton::Left => "1".into(),
                    MouseButton::Right => "3".into(),
                    other => format!("{other:?}"),
                };
                self.record_input(id, kind, detail)
            }
            WindowEvent::KeyboardInput { event: KeyEvent { state, logical_key, .. }, .. } => {
                let kind = match state {
                    ElementState::Pressed => "key_press",
                    ElementState::Released => "key_release",
                };
                self.record_input(id, kind, format!("{logical_key:?}"))
            }
            _ => Ok(()),
        };
        if let Err(err) = result {
            self.fail(event_loop, err);
        }
    }
}

pub(crate) struct PickerRunOutput {
    pub(crate) success: bool,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

fn make_isolated_config_dir(base: &Path, name: &str) -> Result<PathBuf> {
    let dir = base.join(name);
    fs::create_dir_all(&dir)?;
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    Ok(dir)
}

pub(crate) fn run_picker_interactive<F>(
    supervisor: &mut Supervisor,
    context: &Context,
    config_dir: &Path,
    args: &[&str],
    interact: F,
) -> Result<PickerRunOutput>
where
    F: FnOnce(&mut Supervisor, u32) -> Result<()>,
{
    let mut cmd = Command::new(context.app_bin);
    cmd.args(args)
        .env_clear()
        .envs(supervisor.env_vars())
        .env("OPENDYV_CONFIG_DIR", config_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crate::supervisor::configure_child_isolation(&mut cmd, std::process::id() as i32, None);

    let mut child = cmd.spawn().with_context(|| format!("failed to spawn {:?}", context.app_bin))?;
    let child_pid = child.id();
    let mut stdout_pipe = child.stdout.take().expect("piped stdout");
    let stderr_pipe = child.stderr.take().expect("piped stderr");

    let (ready_tx, ready_rx) = mpsc::channel::<()>();
    let stderr_thread = thread::spawn(move || {
        let mut reader = BufReader::new(stderr_pipe);
        let mut all = String::new();
        let mut line = String::new();
        let mut signaled = false;
        while let Ok(n) = reader.read_line(&mut line) {
            if n == 0 {
                break;
            }
            if !signaled && line.contains(READY_MARKER) {
                let _ = ready_tx.send(());
                signaled = true;
            }
            all.push_str(&line);
            line.clear();
        }
        all
    });
    let stdout_thread = thread::spawn(move || {
        let mut out = String::new();
        let _ = stdout_pipe.read_to_string(&mut out);
        out
    });

    if ready_rx.recv_timeout(context.timeout).is_err() {
        // SAFETY: child_pid is a direct child whose exit is reaped via supervisor.take_exit_status.
        unsafe { libc::kill(child_pid as i32, libc::SIGKILL) };
        let kill_until = Instant::now() + Duration::from_secs(2);
        while supervisor.take_exit_status(child_pid as i32).is_none() && Instant::now() < kill_until {
            let _ = pause(Duration::from_millis(10));
        }
        let stdout = stdout_thread.join().unwrap_or_default();
        let stderr = stderr_thread.join().unwrap_or_default();
        bail!("timed out waiting for `opendyv privacy pick` to arm; stdout={stdout:?} stderr={stderr:?}");
    }

    let interact_result = interact(supervisor, child_pid);

    let wait_until = Instant::now() + context.timeout;
    let raw_status = loop {
        if let Some(status) = supervisor.take_exit_status(child_pid as i32) {
            break status;
        }
        if Instant::now() >= wait_until {
            // SAFETY: child_pid is a direct child whose exit is reaped via supervisor.take_exit_status.
            unsafe { libc::kill(child_pid as i32, libc::SIGKILL) };
            let kill_until = Instant::now() + Duration::from_secs(2);
            while supervisor.take_exit_status(child_pid as i32).is_none() && Instant::now() < kill_until {
                let _ = pause(Duration::from_millis(10));
            }
            let stdout = stdout_thread.join().unwrap_or_default();
            let stderr = stderr_thread.join().unwrap_or_default();
            bail!("`opendyv privacy pick` hung after interaction; stdout={stdout:?} stderr={stderr:?}");
        }
        pause(Duration::from_millis(15))?;
    };
    drop(child);

    let stdout = stdout_thread.join().unwrap_or_default();
    let stderr = stderr_thread.join().unwrap_or_default();
    interact_result?;
    let success = libc::WIFEXITED(raw_status) && libc::WEXITSTATUS(raw_status) == 0;
    Ok(PickerRunOutput { success, stdout, stderr })
}

fn center_of(bounds: (i32, i32, u32, u32)) -> (i32, i32) {
    (bounds.0 + (bounds.2 as i32) / 2, bounds.1 + (bounds.3 as i32) / 2)
}

pub fn run_probe_x11_grabs() -> ExitCode {
    match probe_x11_grabs_inner() {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("{err:#}");
            ExitCode::FAILURE
        }
    }
}

fn probe_x11_grabs_inner() -> Result<()> {
    let (conn, screen_num) = x11rb::connect(None).context("cannot connect to X11 to verify grabs")?;
    let root = conn.setup().roots[screen_num].root;
    let ptr = conn
        .grab_pointer(
            false,
            root,
            EventMask::NO_EVENT,
            GrabMode::ASYNC,
            GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )?
        .reply()?;
    if ptr.status == GrabStatus::SUCCESS {
        conn.ungrab_pointer(x11rb::CURRENT_TIME)?;
    }
    let kb =
        xproto::grab_keyboard(&conn, false, root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)?.reply()?;
    if kb.status == GrabStatus::SUCCESS {
        conn.ungrab_keyboard(x11rb::CURRENT_TIME)?;
    }
    conn.sync()?;
    ensure!(ptr.status == GrabStatus::SUCCESS, "X11 pointer grab was left held ({:?})", ptr.status);
    ensure!(kb.status == GrabStatus::SUCCESS, "X11 keyboard grab was left held ({:?})", kb.status);
    Ok(())
}

pub(crate) fn verify_x11_grabs_free(supervisor: &mut Supervisor, timeout: Duration) -> Result<()> {
    let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for X11 grab probe")?;
    supervisor.run_named("probe-x11-grabs", exe, ["probe-x11-grabs"], deadline(timeout)?)?;
    Ok(())
}

fn wait_for_event_increase(
    supervisor: &mut Supervisor,
    timeout: Duration,
    events_log: &Path,
    before_len: usize,
    target: &str,
    expected_kind: &str,
) -> Result<usize> {
    supervisor.wait_for(timeout, &format!("recovery {expected_kind} on {target}"), |_, _| {
        let events = read_events(events_log)?;
        let matched = events[before_len..].iter().any(|ev| ev.target == target && ev.kind == expected_kind);
        Ok(matched.then_some(events.len()))
    })
}

fn xdotool_click(supervisor: &mut Supervisor, timeout: Duration, (x, y): (i32, i32), button: &str) -> Result<()> {
    supervisor.run("xdotool", ["mousemove", "--sync", &x.to_string(), &y.to_string()], deadline(timeout)?)?;
    supervisor.run("xdotool", ["click", button], deadline(timeout)?)?;
    Ok(())
}

fn xdotool_key(supervisor: &mut Supervisor, timeout: Duration, key: &str) -> Result<()> {
    supervisor.run("xdotool", ["key", key], deadline(timeout)?)?;
    Ok(())
}

pub fn verify_x11(supervisor: &mut Supervisor, context: &Context) -> Result<()> {
    let out = supervisor.dir().join("picker-x11.json");
    let events_log = events_path_for(&out);
    let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for X11 picker fixture")?;
    let daemon = supervisor.start(
        "picker-x11-fixture",
        &exe,
        [OsStr::new("picker-x11-fixture"), OsStr::new("--fixture-out"), out.as_os_str()],
    )?;

    let meta: X11FixtureMeta =
        supervisor.wait_for(context.timeout, "X11 picker fixture windows", |_, _| match fs::read(&out) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        })?;

    let probe: WindowsProbe =
        supervisor.wait_for(context.timeout, "X11 tracker to see picker windows", |sup, until| {
            let probe = probe_windows(sup, until)?;
            let has_alpha = probe.windows.iter().any(|w| w.id == u64::from(meta.alpha) && w.is_visible);
            let has_beta = probe.windows.iter().any(|w| w.id == u64::from(meta.beta) && w.is_visible);
            Ok((has_alpha && has_beta).then_some(probe))
        })?;
    let alpha_bounds = probe.windows.iter().find(|w| w.id == u64::from(meta.alpha)).unwrap().bounds;
    let beta_bounds = probe.windows.iter().find(|w| w.id == u64::from(meta.beta)).unwrap().bounds;
    let alpha_center = center_of(alpha_bounds);
    let beta_center = center_of(beta_bounds);

    let persist_cfg = make_isolated_config_dir(supervisor.dir(), "picker-x11-persist")?;

    // 1. --block selection resolves PickerAlpha WM_CLASS, consumes click, persists rule, and recovers.
    let before = read_events(&events_log)?.len();
    let res = run_picker_interactive(
        supervisor,
        context,
        &persist_cfg,
        &["privacy", "pick", "--block", "--json"],
        |sup, _| xdotool_click(sup, context.timeout, alpha_center, "1"),
    )?;
    ensure!(res.success, "X11 pick --block failed: stdout={} stderr={}", res.stdout, res.stderr);
    let json: Value = serde_json::from_str(&res.stdout).context("parse X11 pick --block JSON")?;
    ensure!(json["outcome"] == "picked" && json["saved"] == true, "unexpected JSON: {json}");
    ensure!(json["window"]["wm_class"] == X11_ALPHA_CLASS, "wrong X11 wm_class: {json}");
    ensure!(json["rule"]["mode"] == "deny", "expected deny rule: {json}");

    let after = read_events(&events_log)?;
    ensure!(
        after.len() == before,
        "target window received picker click during X11 pick --block: {:?}",
        &after[before..]
    );
    verify_x11_grabs_free(supervisor, context.timeout)?;

    let prefs_path = persist_cfg.join("preferences.json");
    let perms = fs::metadata(&prefs_path)?.permissions().mode() & 0o777;
    ensure!(perms == 0o600, "preferences.json mode was {perms:o}, expected 0600");
    let saved_doc: Value = serde_json::from_str(&fs::read_to_string(&prefs_path)?)?;
    let rules = saved_doc["profiles"]["Default"]["app_rules"].as_array().context("app_rules array")?;
    ensure!(
        rules.len() == 1
            && rules[0]["mode"] == "deny"
            && rules[0]["label"] == ""
            && rules[0]["match"]["wm_class"] == X11_ALPHA_CLASS,
        "unexpected saved block rule: {saved_doc}"
    );

    // Recovery: a subsequent click reaches PickerAlpha normally.
    xdotool_click(supervisor, context.timeout, alpha_center, "1")?;
    let after_recovery =
        wait_for_event_increase(supervisor, context.timeout, &events_log, before, X11_ALPHA_CLASS, "button_press")?;

    // 2. --allow selection resolves PickerBeta, consumes click, and appends allow rule.
    let res = run_picker_interactive(
        supervisor,
        context,
        &persist_cfg,
        &["privacy", "pick", "--allow", "--json"],
        |sup, _| xdotool_click(sup, context.timeout, beta_center, "1"),
    )?;
    ensure!(res.success, "X11 pick --allow failed: stdout={} stderr={}", res.stdout, res.stderr);
    let json: Value = serde_json::from_str(&res.stdout)?;
    ensure!(
        json["outcome"] == "picked"
            && json["saved"] == true
            && json["window"]["wm_class"] == X11_BETA_CLASS
            && json["rule"]["mode"] == "allow",
        "unexpected allow JSON: {json}"
    );
    let after_allow = read_events(&events_log)?;
    ensure!(
        after_allow[after_recovery..].iter().all(|e| e.target != X11_BETA_CLASS),
        "PickerBeta received picker click: {:?}",
        &after_allow[after_recovery..]
    );
    let saved_doc2: Value = serde_json::from_str(&fs::read_to_string(&prefs_path)?)?;
    let rules2 = saved_doc2["profiles"]["Default"]["app_rules"].as_array().context("app_rules array")?;
    ensure!(rules2.len() == 2, "expected both deny and allow rules: {saved_doc2}");

    // 3. Escape cancels cleanly without forwarding key, without leftover grab, and without edits.
    let esc_cfg = make_isolated_config_dir(supervisor.dir(), "picker-x11-esc")?;
    let before_esc = read_events(&events_log)?.len();
    let res =
        run_picker_interactive(supervisor, context, &esc_cfg, &["privacy", "pick", "--block", "--json"], |sup, _| {
            xdotool_key(sup, context.timeout, "Escape")
        })?;
    ensure!(!res.success, "X11 Esc cancel must exit nonzero");
    let json: Value = serde_json::from_str(&res.stdout)?;
    ensure!(
        json["outcome"] == "cancelled" && json["cancellation"] == "escape" && json["saved"] == false,
        "unexpected Esc JSON: {json}"
    );
    ensure!(!esc_cfg.join("preferences.json").exists(), "Esc cancel must not create preferences.json");
    verify_x11_grabs_free(supervisor, context.timeout)?;
    let after_esc = read_events(&events_log)?;
    ensure!(after_esc.len() == before_esc, "target received Escape event: {:?}", &after_esc[before_esc..]);
    xdotool_click(supervisor, context.timeout, alpha_center, "1")?;
    let after_esc_rec =
        wait_for_event_increase(supervisor, context.timeout, &events_log, before_esc, X11_ALPHA_CLASS, "button_press")?;

    // 4. Right-click cancels cleanly without forwarding click and without edits.
    let rclick_cfg = make_isolated_config_dir(supervisor.dir(), "picker-x11-rclick")?;
    let res = run_picker_interactive(
        supervisor,
        context,
        &rclick_cfg,
        &["privacy", "pick", "--allow", "--json"],
        |sup, _| xdotool_click(sup, context.timeout, alpha_center, "3"),
    )?;
    ensure!(!res.success, "X11 right-click cancel must exit nonzero");
    let json: Value = serde_json::from_str(&res.stdout)?;
    ensure!(
        json["outcome"] == "cancelled" && json["cancellation"] == "right_click" && json["saved"] == false,
        "unexpected right-click JSON: {json}"
    );
    ensure!(!rclick_cfg.join("preferences.json").exists(), "right-click cancel must not edit preferences");
    verify_x11_grabs_free(supervisor, context.timeout)?;
    let after_rclick = read_events(&events_log)?;
    ensure!(
        after_rclick[after_esc_rec..].iter().all(|e| e.detail != "3"),
        "target received right-click during cancellation: {:?}",
        &after_rclick[after_esc_rec..]
    );

    // 5. Clicking empty desktop returns no_target and makes no edits.
    let empty_cfg = make_isolated_config_dir(supervisor.dir(), "picker-x11-empty")?;
    let res = run_picker_interactive(
        supervisor,
        context,
        &empty_cfg,
        &["privacy", "pick", "--block", "--json"],
        |sup, _| xdotool_click(sup, context.timeout, EMPTY_POINT, "1"),
    )?;
    ensure!(!res.success, "X11 empty background click must exit nonzero");
    let json: Value = serde_json::from_str(&res.stdout)?;
    ensure!(json["outcome"] == "no_target" && json["saved"] == false, "unexpected empty click JSON: {json}");
    ensure!(!empty_cfg.join("preferences.json").exists(), "no_target must not edit preferences");
    verify_x11_grabs_free(supervisor, context.timeout)?;

    // 6. SIGINT interruption releases grabs cleanly and makes no edits.
    let int_cfg = make_isolated_config_dir(supervisor.dir(), "picker-x11-int")?;
    let res =
        run_picker_interactive(supervisor, context, &int_cfg, &["privacy", "pick", "--block", "--json"], |_, pid| {
            // SAFETY: pid is the live child spawned by run_picker_interactive.
            if unsafe { libc::kill(pid as i32, libc::SIGINT) } != 0 {
                return Err(io::Error::last_os_error()).context("failed to SIGINT picker");
            }
            Ok(())
        })?;
    ensure!(!res.success, "X11 SIGINT must exit nonzero");
    let json: Value = serde_json::from_str(&res.stdout)?;
    ensure!(
        json["outcome"] == "cancelled" && json["cancellation"] == "interrupted" && json["saved"] == false,
        "unexpected SIGINT JSON: {json}"
    );
    ensure!(!int_cfg.join("preferences.json").exists(), "SIGINT must not edit preferences");
    verify_x11_grabs_free(supervisor, context.timeout)?;

    (context.say)(
        "window picker (x11): verified WM_CLASS block/allow persistence, click consumption, Esc/right-click/SIGINT cancel, empty-space no_target, and clean grab release",
    );
    supervisor.kill_daemon(daemon, deadline(context.timeout)?)
}

fn swaymsg(supervisor: &mut Supervisor, context: &Context, command: &str) -> Result<()> {
    supervisor.run("swaymsg", ["--raw", command], deadline(context.timeout)?)?;
    Ok(())
}

pub fn verify_sway(supervisor: &mut Supervisor, context: &Context, input: &mut InputWorker) -> Result<()> {
    // Sway's minimal lab config leaves floating_modifier unset (0), which makes bare clicks on
    // floating windows start a window move instead of reaching the client.
    swaymsg(supervisor, context, "floating_modifier Mod4")?;
    for (app_id, (x, y, _, _)) in [(SWAY_ALPHA_APP_ID, ALPHA_RECT), (SWAY_BETA_APP_ID, BETA_RECT)] {
        swaymsg(
            supervisor,
            context,
            &format!(r#"for_window [app_id="^{app_id}$"] "floating enable, border pixel 2, move position {x} {y}""#),
        )?;
    }

    let out = supervisor.dir().join("picker-sway.json");
    let events_log = events_path_for(&out);
    let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for Sway picker fixture")?;
    let daemon = supervisor.start(
        "picker-sway-fixture",
        &exe,
        [OsStr::new("picker-sway-fixture"), OsStr::new("--fixture-out"), out.as_os_str()],
    )?;

    let _meta: SwayFixtureMeta =
        supervisor.wait_for(context.timeout, "Sway picker fixture windows", |_, _| match fs::read(&out) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err.into()),
        })?;

    let _probe: WindowsProbe =
        supervisor.wait_for(context.timeout, "Sway tracker to see picker windows", |sup, until| {
            let probe = probe_windows(sup, until)?;
            let alpha = probe.windows.iter().find(|w| w.app_id.as_deref() == Some(SWAY_ALPHA_APP_ID) && w.is_visible);
            let beta = probe.windows.iter().find(|w| w.app_id.as_deref() == Some(SWAY_BETA_APP_ID) && w.is_visible);
            Ok((alpha.is_some() && beta.is_some()).then_some(probe))
        })?;
    // Focus Alpha up front so picker click consumption, Esc cancellation, and recovery all run
    // against a focused target window without focus-steal clicks muddying the assertion.
    swaymsg(supervisor, context, &format!(r#"[app_id="^{SWAY_ALPHA_APP_ID}$"] focus"#))?;
    let probe: WindowsProbe = supervisor.wait_for(context.timeout, "Sway to focus picker Alpha", |sup, until| {
        let probe = probe_windows(sup, until)?;
        Ok(probe.app(SWAY_ALPHA_APP_ID).is_ok_and(|alpha| alpha.is_focused).then_some(probe))
    })?;
    let alpha_bounds = probe.app(SWAY_ALPHA_APP_ID)?.bounds;
    let beta_bounds = probe.app(SWAY_BETA_APP_ID)?.bounds;
    let alpha_center = center_of(alpha_bounds);
    let beta_center = center_of(beta_bounds);

    let wait_pointer_on_alpha = |supervisor: &mut Supervisor, before_len: usize| -> Result<usize> {
        supervisor.wait_for(context.timeout, "Sway pointer enter/motion on Alpha", |_, _| {
            let events = read_events(&events_log)?;
            let matched = events[before_len..].iter().any(|ev| {
                ev.target == SWAY_ALPHA_APP_ID && matches!(ev.kind.as_str(), "cursor_enter" | "cursor_moved")
            });
            Ok(matched.then_some(events.len()))
        })
    };

    // Baseline check: wait for Alpha's surface to enter/receive motion, then verify a normal click lands.
    input.send(supervisor, move |v| v.pointer_to(f64::from(alpha_center.0 - 4), f64::from(alpha_center.1 - 4)))?;
    let after_move = wait_pointer_on_alpha(supervisor, 0)?;
    input.send(supervisor, |v| v.click_left())?;
    let _baseline = wait_for_event_increase(
        supervisor,
        context.timeout,
        &events_log,
        after_move,
        SWAY_ALPHA_APP_ID,
        "button_press",
    )?;

    let persist_cfg = make_isolated_config_dir(supervisor.dir(), "picker-sway-persist")?;

    // 1. --block selection resolves opendyv-picker-alpha app_id, consumes click, persists rule, and recovers.
    let before = read_events(&events_log)?.len();
    let res = run_picker_interactive(
        supervisor,
        context,
        &persist_cfg,
        &["privacy", "pick", "--block", "--json"],
        |sup, _| {
            input.send(sup, move |v| v.pointer_to(f64::from(alpha_center.0), f64::from(alpha_center.1)))?;
            input.send(sup, |v| v.click_left())
        },
    )?;
    ensure!(res.success, "Sway pick --block failed: stdout={} stderr={}", res.stdout, res.stderr);
    let json: Value = serde_json::from_str(&res.stdout).context("parse Sway pick --block JSON")?;
    ensure!(json["outcome"] == "picked" && json["saved"] == true, "unexpected Sway JSON: {json}");
    ensure!(json["window"]["app_id"] == SWAY_ALPHA_APP_ID, "wrong Sway app_id: {json}");
    ensure!(json["rule"]["mode"] == "deny", "expected deny rule: {json}");

    let after = read_events(&events_log)?;
    let leaked: Vec<_> =
        after[before..].iter().filter(|e| !matches!(e.kind.as_str(), "cursor_enter" | "cursor_moved")).collect();
    ensure!(leaked.is_empty(), "Sway target window received picker click: {leaked:?}");

    let prefs_path = persist_cfg.join("preferences.json");
    let perms = fs::metadata(&prefs_path)?.permissions().mode() & 0o777;
    ensure!(perms == 0o600, "preferences.json mode was {perms:o}, expected 0600");
    let saved_doc: Value = serde_json::from_str(&fs::read_to_string(&prefs_path)?)?;
    let rules = saved_doc["profiles"]["Default"]["app_rules"].as_array().context("app_rules array")?;
    ensure!(
        rules.len() == 1
            && rules[0]["mode"] == "deny"
            && rules[0]["label"] == ""
            && rules[0]["match"]["app_id"] == SWAY_ALPHA_APP_ID,
        "unexpected Sway block rule: {saved_doc}"
    );

    // Recovery: a subsequent click reaches Alpha normally (overlay is gone).
    let before_rec = read_events(&events_log)?.len();
    input.send(supervisor, move |v| v.pointer_to(f64::from(alpha_center.0 + 4), f64::from(alpha_center.1 + 4)))?;
    let after_rec_move = wait_pointer_on_alpha(supervisor, before_rec)?;
    input.send(supervisor, |v| v.click_left())?;
    let after_recovery = wait_for_event_increase(
        supervisor,
        context.timeout,
        &events_log,
        after_rec_move,
        SWAY_ALPHA_APP_ID,
        "button_press",
    )?;

    // 2. --allow selection resolves opendyv-picker-beta, consumes click, and appends allow rule.
    let res = run_picker_interactive(
        supervisor,
        context,
        &persist_cfg,
        &["privacy", "pick", "--allow", "--json"],
        |sup, _| {
            input.send(sup, move |v| v.pointer_to(f64::from(beta_center.0), f64::from(beta_center.1)))?;
            input.send(sup, |v| v.click_left())
        },
    )?;
    ensure!(res.success, "Sway pick --allow failed: stdout={} stderr={}", res.stdout, res.stderr);
    let json: Value = serde_json::from_str(&res.stdout)?;
    ensure!(
        json["outcome"] == "picked"
            && json["saved"] == true
            && json["window"]["app_id"] == SWAY_BETA_APP_ID
            && json["rule"]["mode"] == "allow",
        "unexpected Sway allow JSON: {json}"
    );
    let after_allow = read_events(&events_log)?;
    ensure!(
        after_allow[after_recovery..]
            .iter()
            .all(|e| e.target != SWAY_BETA_APP_ID || matches!(e.kind.as_str(), "cursor_enter" | "cursor_moved")),
        "Sway Beta received picker click: {:?}",
        &after_allow[after_recovery..]
    );
    let saved_doc2: Value = serde_json::from_str(&fs::read_to_string(&prefs_path)?)?;
    let rules2 = saved_doc2["profiles"]["Default"]["app_rules"].as_array().context("app_rules array")?;
    ensure!(rules2.len() == 2, "expected both deny and allow rules on Sway: {saved_doc2}");

    // 3. Escape cancels cleanly without forwarding key, without leftover overlay, and without edits.
    let esc_cfg = make_isolated_config_dir(supervisor.dir(), "picker-sway-esc")?;
    let before_esc = read_events(&events_log)?.len();
    let res =
        run_picker_interactive(supervisor, context, &esc_cfg, &["privacy", "pick", "--block", "--json"], |sup, _| {
            input.send(sup, |v| v.tap_escape())
        })?;
    ensure!(!res.success, "Sway Esc cancel must exit nonzero");
    let json: Value = serde_json::from_str(&res.stdout)?;
    ensure!(
        json["outcome"] == "cancelled" && json["cancellation"] == "escape" && json["saved"] == false,
        "unexpected Sway Esc JSON: {json}"
    );
    ensure!(!esc_cfg.join("preferences.json").exists(), "Sway Esc cancel must not create preferences.json");
    let after_esc = read_events(&events_log)?;
    let leaked_esc: Vec<_> = after_esc[before_esc..]
        .iter()
        .filter(|e| !matches!(e.kind.as_str(), "cursor_enter" | "cursor_moved"))
        .collect();
    ensure!(leaked_esc.is_empty(), "Sway target received Escape: {leaked_esc:?}");
    let before_esc_rec = after_esc.len();
    input.send(supervisor, move |v| v.pointer_to(f64::from(alpha_center.0 + 6), f64::from(alpha_center.1 + 6)))?;
    let after_esc_move = wait_pointer_on_alpha(supervisor, before_esc_rec)?;
    input.send(supervisor, |v| v.click_left())?;
    let after_esc_rec = wait_for_event_increase(
        supervisor,
        context.timeout,
        &events_log,
        after_esc_move,
        SWAY_ALPHA_APP_ID,
        "button_press",
    )?;

    // 4. Right-click cancels cleanly without forwarding click and without edits.
    let rclick_cfg = make_isolated_config_dir(supervisor.dir(), "picker-sway-rclick")?;
    let res = run_picker_interactive(
        supervisor,
        context,
        &rclick_cfg,
        &["privacy", "pick", "--allow", "--json"],
        |sup, _| {
            input.send(sup, move |v| v.pointer_to(f64::from(alpha_center.0), f64::from(alpha_center.1)))?;
            input.send(sup, |v| v.click_right())
        },
    )?;
    ensure!(!res.success, "Sway right-click cancel must exit nonzero");
    let json: Value = serde_json::from_str(&res.stdout)?;
    ensure!(
        json["outcome"] == "cancelled" && json["cancellation"] == "right_click" && json["saved"] == false,
        "unexpected Sway right-click JSON: {json}"
    );
    ensure!(!rclick_cfg.join("preferences.json").exists(), "Sway right-click cancel must not edit preferences");
    let after_rclick = read_events(&events_log)?;
    ensure!(
        after_rclick[after_esc_rec..].iter().all(|e| e.detail != "3"),
        "Sway target received right-click: {:?}",
        &after_rclick[after_esc_rec..]
    );

    // 5. Clicking empty desktop returns no_target and makes no edits.
    let empty_cfg = make_isolated_config_dir(supervisor.dir(), "picker-sway-empty")?;
    let res = run_picker_interactive(
        supervisor,
        context,
        &empty_cfg,
        &["privacy", "pick", "--block", "--json"],
        |sup, _| {
            input.send(sup, |v| v.pointer_to(f64::from(EMPTY_POINT.0), f64::from(EMPTY_POINT.1)))?;
            input.send(sup, |v| v.click_left())
        },
    )?;
    ensure!(!res.success, "Sway empty background click must exit nonzero");
    let json: Value = serde_json::from_str(&res.stdout)?;
    ensure!(json["outcome"] == "no_target" && json["saved"] == false, "unexpected Sway empty JSON: {json}");
    ensure!(!empty_cfg.join("preferences.json").exists(), "Sway no_target must not edit preferences");

    // 6. SIGINT interruption tears down overlay cleanly and makes no edits.
    let int_cfg = make_isolated_config_dir(supervisor.dir(), "picker-sway-int")?;
    let res =
        run_picker_interactive(supervisor, context, &int_cfg, &["privacy", "pick", "--block", "--json"], |_, pid| {
            // SAFETY: pid is the live child spawned by run_picker_interactive.
            if unsafe { libc::kill(pid as i32, libc::SIGINT) } != 0 {
                return Err(io::Error::last_os_error()).context("failed to SIGINT Sway picker");
            }
            Ok(())
        })?;
    ensure!(!res.success, "Sway SIGINT must exit nonzero");
    let json: Value = serde_json::from_str(&res.stdout)?;
    ensure!(
        json["outcome"] == "cancelled" && json["cancellation"] == "interrupted" && json["saved"] == false,
        "unexpected Sway SIGINT JSON: {json}"
    );
    ensure!(!int_cfg.join("preferences.json").exists(), "Sway SIGINT must not edit preferences");
    let before_int_rec = read_events(&events_log)?.len();
    input.send(supervisor, move |v| v.pointer_to(f64::from(alpha_center.0 + 8), f64::from(alpha_center.1 + 8)))?;
    let after_int_move = wait_pointer_on_alpha(supervisor, before_int_rec)?;
    input.send(supervisor, |v| v.click_left())?;
    let _ = wait_for_event_increase(
        supervisor,
        context.timeout,
        &events_log,
        after_int_move,
        SWAY_ALPHA_APP_ID,
        "button_press",
    )?;

    // 7. Unsupported Wayland fallback (SWAYSOCK unset) returns immediately with portal & app list.
    let unsup_cfg = make_isolated_config_dir(supervisor.dir(), "picker-sway-unsup")?;
    let mut unsup_cmd = Command::new(context.app_bin);
    unsup_cmd
        .args(["privacy", "pick", "--block", "--json"])
        .env_clear()
        .envs(supervisor.env_vars())
        .env_remove("SWAYSOCK")
        .env("OPENDYV_CONFIG_DIR", &unsup_cfg)
        .stdin(Stdio::null());
    crate::supervisor::configure_child_isolation(&mut unsup_cmd, std::process::id() as i32, None);
    let unsup_out = unsup_cmd.output().context("failed to run unsupported Wayland pick")?;
    ensure!(!unsup_out.status.success(), "unsupported Wayland pick must exit nonzero");
    let unsup_json: Value = serde_json::from_slice(&unsup_out.stdout).context("parse unsupported Wayland JSON")?;
    ensure!(
        unsup_json["outcome"] == "unsupported"
            && unsup_json["saved"] == false
            && unsup_json["fallback"]["portal_window_lens"]["command"] == "opendyv run --app-lens portal",
        "unexpected unsupported Wayland JSON: {unsup_json}"
    );
    ensure!(!unsup_cfg.join("preferences.json").exists(), "unsupported pick must not edit preferences");

    // 8. Stale SWAYSOCK on a live Wayland session also degrades cleanly to unsupported fallback.
    let stale_cfg = make_isolated_config_dir(supervisor.dir(), "picker-sway-stale")?;
    let mut stale_cmd = Command::new(context.app_bin);
    stale_cmd
        .args(["privacy", "pick", "--block", "--json"])
        .env_clear()
        .envs(supervisor.env_vars())
        .env("SWAYSOCK", supervisor.dir().join("nonexistent-stale-sway.sock"))
        .env("OPENDYV_CONFIG_DIR", &stale_cfg)
        .stdin(Stdio::null());
    crate::supervisor::configure_child_isolation(&mut stale_cmd, std::process::id() as i32, None);
    let stale_out = stale_cmd.output().context("failed to run stale SWAYSOCK pick")?;
    ensure!(!stale_out.status.success(), "stale SWAYSOCK pick must exit nonzero");
    let stale_json: Value = serde_json::from_slice(&stale_out.stdout).context("parse stale SWAYSOCK JSON")?;
    ensure!(
        stale_json["outcome"] == "unsupported"
            && stale_json["saved"] == false
            && stale_json["fallback"]["portal_window_lens"]["command"] == "opendyv run --app-lens portal",
        "unexpected stale SWAYSOCK JSON: {stale_json}"
    );
    ensure!(!stale_cfg.join("preferences.json").exists(), "stale SWAYSOCK pick must not edit preferences");

    (context.say)(
        "window picker (sway): verified app_id block/allow persistence, click consumption, Esc/right-click/SIGINT cancel, empty-space no_target, unsupported/stale-SWAYSOCK Wayland fallback, and overlay teardown recovery",
    );
    supervisor.kill_daemon(daemon, deadline(context.timeout)?)
}
