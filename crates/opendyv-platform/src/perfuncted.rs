//! Linux input through the published Perfuncted CLI.
use std::ffi::{CStr, OsString};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};

use opendyv_protocol::{CommandBody, CommandKind};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, OnceCell};

use crate::capture::X11InputSnapshot;
use crate::input::{CommandCancellation, wait_for_command_cancellation};
use crate::{DisplayInfo, DisplayServer, PlatformError};

mod script;
use script::Script;

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESPONSE_BYTES: u64 = 16 * 1024;
const MAX_TEXT_BYTES: usize = 4096;
const MAX_SCROLL_CLICKS: u32 = 120;
const X11_LAYOUT_TIMEOUT: Duration = Duration::from_secs(2);

type X11Layout = Arc<dyn Fn(String, u32, Instant) -> Result<X11InputSnapshot, PlatformError> + Send + Sync>;

pub(crate) struct Perfuncted {
    executable: PathBuf,
    executable_id: FileIdentity,
    target: Target,
    modern: OnceCell<bool>,
    selected_output: std::sync::OnceLock<Output>,
    script: Mutex<Option<Script>>,
    x11_layout: X11Layout,
    uinput: &'static CStr,
}

enum Target {
    X11(OsString),
    Wayland(PathBuf, FileIdentity),
}

impl Perfuncted {
    pub(crate) fn new(server: DisplayServer) -> Result<Self, PlatformError> {
        let target = match server {
            DisplayServer::X11 => {
                Target::X11(nonempty_env("DISPLAY").ok_or_else(|| input_error("Perfuncted X11 requires DISPLAY"))?)
            }
            DisplayServer::Wayland => {
                // A numeric WAYLAND_SOCKET identifies a process-owned fd, not
                // a pathname we can safely pass through another executable.
                if nonempty_env("WAYLAND_SOCKET").is_some() {
                    return Err(input_error("Perfuncted Wayland requires a named socket, not WAYLAND_SOCKET"));
                }
                let mut socket = PathBuf::from(
                    nonempty_env("WAYLAND_DISPLAY")
                        .ok_or_else(|| input_error("Perfuncted Wayland requires WAYLAND_DISPLAY"))?,
                );
                if !socket.is_absolute() {
                    let runtime = nonempty_env("XDG_RUNTIME_DIR")
                        .map(PathBuf::from)
                        .filter(|dir| dir.is_absolute())
                        .ok_or_else(|| input_error("Perfuncted Wayland requires an absolute XDG_RUNTIME_DIR"))?;
                    socket = runtime.join(socket);
                }
                let identity = socket_identity(&socket)
                    .ok_or_else(|| input_error("Perfuncted Wayland display socket is unavailable"))?;
                Target::Wayland(socket, identity)
            }
            _ => return Err(input_error("Perfuncted requires an X11 or native Wayland session")),
        };
        let executable = std::env::var_os("PATH")
            .into_iter()
            .flat_map(|path| std::env::split_paths(&path).collect::<Vec<_>>())
            .map(|dir| dir.join("pf"))
            .find_map(|path| {
                let attrs = path.metadata().ok()?;
                if attrs.is_file() && attrs.permissions().mode() & 0o111 != 0 { path.canonicalize().ok() } else { None }
            })
            .ok_or_else(|| input_error("Perfuncted requires an executable pf on PATH"))?;
        let executable_id =
            FileIdentity::read(&executable).ok_or_else(|| input_error("Perfuncted executable is unavailable"))?;
        Ok(Self {
            executable,
            executable_id,
            target,
            modern: OnceCell::new(),
            selected_output: std::sync::OnceLock::new(),
            script: Mutex::new(None),
            x11_layout: Arc::new(|display, output, deadline| {
                crate::capture::x11_input_snapshot(&display, output, deadline)
            }),
            uinput: c"/dev/uinput",
        })
    }

    fn process(&self, args: &[String]) -> Result<Command, PlatformError> {
        if FileIdentity::read(&self.executable) != Some(self.executable_id) {
            return Err(input_error("Perfuncted executable changed during the input session"));
        }
        // The published CLI can fall back to system-wide uinput if the
        // selected display disappears. This integration is display-scoped.
        // SAFETY: access checks a fixed, NUL-terminated path.
        if unsafe { libc::faccessat(libc::AT_FDCWD, self.uinput.as_ptr(), libc::W_OK, libc::AT_EACCESS) } == 0 {
            return Err(input_error("Perfuncted requires a session without writable /dev/uinput"));
        }
        let mut process = Command::new(&self.executable);
        process
            .args(args)
            .process_group(0)
            .env_remove("PF_FORCE_INPUT")
            .env_remove("PF_TRACE_ACTIONS")
            .env_remove("PF_TRACE_DELAY")
            .env_remove("WAYLAND_SOCKET")
            .env("DBUS_SESSION_BUS_ADDRESS", "disabled:")
            .env_remove("OPENDYV_ACCESS_TOKEN")
            .env_remove("OPENDYV_ACCOUNT_ID")
            .stderr(Stdio::null())
            .kill_on_drop(true);
        match &self.target {
            Target::X11(display) => {
                process.env("DISPLAY", display).env_remove("WAYLAND_DISPLAY").env("XDG_SESSION_TYPE", "x11");
            }
            Target::Wayland(socket, identity) => {
                if socket_identity(socket) != Some(*identity) {
                    return Err(input_error("Perfuncted Wayland display socket changed during the input session"));
                }
                process.env("WAYLAND_DISPLAY", socket).env_remove("DISPLAY").env("XDG_SESSION_TYPE", "wayland");
            }
        }
        // Do not leave an input subprocess running after the session process
        // exits. In the child, use only async-signal-safe Linux calls.
        let parent = std::process::id();
        // SAFETY: the closure calls Linux prctl/getppid and constructs errors
        // without allocating or acquiring locks.
        unsafe {
            process.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::getppid() as u32 != parent {
                    return Err(std::io::Error::from_raw_os_error(libc::ECHILD));
                }
                Ok(())
            });
        }
        Ok(process)
    }

    async fn run(
        &self,
        invocation: Invocation,
        read_output: bool,
        cancellation: CommandCancellation<'_>,
    ) -> Result<Vec<u8>, PlatformError> {
        if cancellation.is_some_and(|signal| *signal.borrow()) {
            return Err(input_error("pf command cancelled"));
        }
        let mut process = self.process(&invocation.args)?;
        process.stdout(if read_output { Stdio::piped() } else { Stdio::null() }).stdin(if invocation.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        let mut child = process.spawn().map_err(|err| input_error(format!("could not start pf: {err}")))?;
        let complete = tokio::time::timeout(COMMAND_TIMEOUT, exchange(&mut child, invocation.stdin.as_deref()));
        let failure = tokio::select! {
            biased;
            _ = wait_for_command_cancellation(cancellation) => "pf command cancelled",
            signal = tokio::signal::ctrl_c() => {
                if signal.is_ok() { "pf command interrupted" } else { "could not monitor pf for interruption" }
            }
            outcome = complete => match outcome {
                Ok(Ok(output)) => return Ok(output),
                Ok(Err(err)) => {
                    terminate(&mut child).await;
                    return Err(err);
                }
                Err(_) => "pf command timed out",
            },
        };
        terminate(&mut child).await;
        Err(input_error(failure))
    }

    pub(crate) async fn execute(
        &self,
        display: &DisplayInfo,
        cmd: &CommandBody,
        cancellation: CommandCancellation<'_>,
    ) -> Result<Option<String>, PlatformError> {
        let mut state = self.script.lock().await;
        // Own the child inside this future, so cancelling any in-flight action
        // drops the connection instead of restoring unconfirmed held state.
        let mut script = state.take();
        match self.execute_ordered(display, cmd, &mut script, cancellation).await {
            Ok(()) => {
                *state = script;
                Ok(None)
            }
            Err(error) => {
                if let Some(script) = script {
                    let _ = script.close().await;
                }
                Err(error)
            }
        }
    }

    pub(crate) async fn cancel(&self) {
        let mut state = self.script.lock().await;
        if let Some(script) = state.take() {
            let _ = script.close().await;
        }
    }

    async fn execute_ordered(
        &self,
        display: &DisplayInfo,
        cmd: &CommandBody,
        held: &mut Option<Script>,
        cancellation: CommandCancellation<'_>,
    ) -> Result<(), PlatformError> {
        if cmd.absolute == Some(true) && cmd.relative == Some(true) {
            return Err(input_error("absolute and relative input coordinates are mutually exclusive"));
        }
        if cmd.kind == CommandKind::Release {
            if cmd.key.is_some() || cmd.button.is_some() {
                return Err(input_error("release takes no operands and releases all held keys"));
            }
            if let Some(script) = held {
                while let Some(key) = script.held.last() {
                    let line = format!("key \"{{{key} up}}\"");
                    script.command(Some(&line), cancellation).await?;
                    script.held.pop();
                }
            }
            return Ok(());
        }
        let modern = *self
            .modern
            .get_or_try_init(|| async {
                let version = self.run(Invocation::new(&["version"]), true, cancellation).await?;
                modern_cli(&version)
            })
            .await?;
        let wayland = matches!(self.target, Target::Wayland(..));
        let native_display;
        let display = if wayland {
            if !modern {
                return Err(input_error("Perfuncted Wayland requires pf 2.3.1 or newer in the 2.x series"));
            }
            if cmd.kind == CommandKind::Scroll {
                // The published Wayland CLI can exit before its compositor
                // processes the scroll frame. The script grammar has no scroll
                // command and --sync is unsupported on native virtual input.
                return Err(input_error("the published Perfuncted CLI cannot confirm Wayland scroll delivery"));
            }
            native_display = self.scoped_display(display, "wayland", cancellation).await?;
            if held.is_none() {
                // Keep the native seat devices alive between commands. On a
                // Sway seat without other devices, tearing the last device
                // down between one-shots can drop clicks during reacquisition.
                let process = self.process(&Invocation::new(script::ARGS).args)?;
                let mut script = Script::spawn(process)?;
                script.command(None, cancellation).await?;
                *held = Some(script);
            }
            &native_display
        } else {
            display
        };
        if cmd.kind == CommandKind::Hold {
            if !wayland {
                return Err(input_error("Perfuncted cannot guarantee release of X11 holds after disconnect"));
            }
            return Self::hold(cmd, held.as_mut().expect("native Wayland script initialized"), cancellation).await;
        }
        if let Some(script) = held {
            script.command(None, cancellation).await?;
        }
        if cmd.kind == CommandKind::Move && cmd.relative == Some(true) {
            if wayland {
                let (dx, dy) = coordinates(cmd)?;
                let (dx, dy) = (delta(dx)?, delta(dy)?);
                if dx.unsigned_abs() >= display.width || dy.unsigned_abs() >= display.height {
                    return Err(input_error("relative offset exceeds the selected Wayland output"));
                }
                let mut call = Invocation::new(&["move", "--verify=false"]);
                call.coordinates("--dx", "--dy", dx, dy);
                self.run(call, false, cancellation).await?;
            } else {
                self.move_relative(display, cmd, cancellation).await?;
            }
        } else {
            let invocations = plan(display, cmd, modern)?;
            let pointer =
                matches!(cmd.kind, CommandKind::Move | CommandKind::Click | CommandKind::Drag | CommandKind::Scroll);
            let uses_current_pointer = matches!(cmd.kind, CommandKind::Scroll)
                || (cmd.kind == CommandKind::Click && cmd.x.is_none() && cmd.y.is_none());
            for invocation in invocations {
                if !wayland && uses_current_pointer {
                    let scoped = self.scoped_display(display, "x11", cancellation).await?;
                    let cursor = self.run(Invocation::new(&["cursor", "--json"]), true, cancellation).await?;
                    let (x, y) = relative_x11_point(&cursor, 0, 0)?;
                    let (left, top, right, bottom) = bounds(&scoped)?;
                    if !(left..=right).contains(&x) || !(top..=bottom).contains(&y) {
                        return Err(input_error("X11 pointer is outside the selected display"));
                    }
                }
                if !wayland && pointer {
                    self.verify_x11_output(display, uses_current_pointer, cancellation).await?;
                }
                match (held.as_mut().filter(|script| !script.held.is_empty()), invocation.args[0].as_str()) {
                    (Some(script), "key") => {
                        let keys = &invocation.args[2];
                        script.command(Some(&format!("key \"{keys}\"")), cancellation).await?;
                    }
                    (Some(script), "type") => {
                        let line = script::text_command(invocation.stdin.as_deref().unwrap_or_default())?;
                        script.command(Some(&line), cancellation).await?;
                    }
                    _ => {
                        self.run(invocation, false, cancellation).await?;
                    }
                }
            }
        }
        if let Some(script) = held {
            script.command(None, cancellation).await?;
        }
        Ok(())
    }

    async fn hold(
        cmd: &CommandBody,
        script: &mut Script,
        cancellation: CommandCancellation<'_>,
    ) -> Result<(), PlatformError> {
        let name = cmd.key.as_deref().unwrap_or_default();
        if cmd.button.is_some() || mouse_button(Some(name.trim())).is_ok() {
            return Err(input_error("Perfuncted does not support mouse button holds; use an atomic drag"));
        }
        let key = key_name(name)?;
        script.command(None, cancellation).await?;
        if script.held.contains(&key) {
            return Err(input_error("key is already held by the Perfuncted session"));
        }
        script.command(Some(&format!("key \"{{{key} down}}\"")), cancellation).await?;
        script.held.push(key);
        Ok(())
    }

    async fn scoped_display(
        &self,
        selected: &DisplayInfo,
        backend: &str,
        cancellation: CommandCancellation<'_>,
    ) -> Result<DisplayInfo, PlatformError> {
        let info = self.run(Invocation::new(&["output", "list", "--json"]), true, cancellation).await?;
        let output = scoped_output(&info, selected, backend)?;
        if backend == "wayland" && self.selected_output.get_or_init(|| output.clone()) != &output {
            return Err(input_error("Perfuncted Wayland output changed during the input session"));
        }
        let mut display = selected.clone();
        display.width = output.geometry.w;
        display.height = output.geometry.h;
        Ok(display)
    }

    async fn verify_x11_output(
        &self,
        selected: &DisplayInfo,
        single_output: bool,
        cancellation: CommandCancellation<'_>,
    ) -> Result<(), PlatformError> {
        let Target::X11(display) = &self.target else {
            return Err(input_error("X11 output verification requires an X11 session"));
        };
        let display = display.to_str().ok_or_else(|| input_error("X11 DISPLAY is not valid UTF-8"))?.to_owned();
        let layout = Arc::clone(&self.x11_layout);
        let output = selected.id;
        let deadline = Instant::now() + X11_LAYOUT_TIMEOUT;
        let query = tokio::task::spawn_blocking(move || layout(display, output, deadline));
        let snapshot = tokio::select! {
            biased;
            _ = wait_for_command_cancellation(cancellation) => return Err(input_error("pf command cancelled")),
            _ = tokio::signal::ctrl_c() => return Err(input_error("pf command interrupted")),
            _ = tokio::time::sleep_until(deadline.into()) => return Err(input_error("X11 output check timed out")),
            result = query => result.map_err(|_| input_error("X11 output check did not complete"))?,
        };
        let snapshot =
            snapshot.map_err(|err| input_error(format!("could not verify the selected X11 output: {err}")))?;
        live_x11_output(&snapshot, selected, single_output)
    }

    async fn move_relative(
        &self,
        display: &DisplayInfo,
        cmd: &CommandBody,
        cancellation: CommandCancellation<'_>,
    ) -> Result<(), PlatformError> {
        let (dx, dy) = coordinates(cmd)?;
        let (dx, dy) = (delta(dx)?, delta(dy)?);
        let (left, top, right, bottom) = bounds(display)?;

        // pf 2.3.0's built-in relative move accepts only global logical
        // coordinates. On X11 use an observed root-pixel position.
        let cursor = self.run(Invocation::new(&["cursor", "--json"]), true, cancellation).await?;
        let (x, y) = relative_x11_point(&cursor, dx, dy)?;
        if !(left..=right).contains(&x) || !(top..=bottom).contains(&y) {
            return Err(input_error("relative pointer destination is outside the selected display"));
        }
        self.verify_x11_output(display, false, cancellation).await?;
        let mut call = Invocation::new(&["move"]);
        call.coordinates("--x", "--y", x, y);
        self.run(call, false, cancellation).await?;
        let observed = self.run(Invocation::new(&["cursor", "--json"]), true, cancellation).await?;
        if relative_x11_point(&observed, 0, 0)? != (x, y) {
            return Err(input_error("pf could not verify the X11 pointer destination"));
        }
        Ok(())
    }
}

fn nonempty_env(name: &str) -> Option<OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct FileIdentity(u64, u64, i64, i64);

impl FileIdentity {
    fn read(path: &Path) -> Option<Self> {
        let attrs = path.metadata().ok()?;
        Some(Self::from_metadata(&attrs))
    }

    fn from_metadata(attrs: &std::fs::Metadata) -> Self {
        Self(attrs.dev(), attrs.ino(), attrs.ctime(), attrs.ctime_nsec())
    }
}

fn socket_identity(path: &Path) -> Option<FileIdentity> {
    let attrs = path.metadata().ok()?;
    attrs.file_type().is_socket().then(|| FileIdentity::from_metadata(&attrs))
}

fn modern_cli(report: &[u8]) -> Result<bool, PlatformError> {
    let invalid = || input_error("Perfuncted requires a stable pf 2.x release, version 2.3.0 or newer");
    let version = std::str::from_utf8(report)
        .ok()
        .and_then(|text| text.lines().next()?.strip_prefix("pf "))
        .ok_or_else(invalid)?;
    let mut parts = version.split('.');
    let mut number = || {
        parts
            .next()
            .and_then(
                |part| {
                    if part.bytes().all(|byte| byte.is_ascii_digit()) { part.parse::<u32>().ok() } else { None }
                },
            )
            .ok_or_else(invalid)
    };
    let (major, minor, patch) = (number()?, number()?, number()?);
    if major != 2 || minor < 3 || parts.next().is_some() {
        return Err(invalid());
    }
    Ok(minor > 3 || patch > 0)
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct Output {
    name: String,
    backend: String,
    available: bool,
    geometry: OutputGeometry,
    resolution_w: u32,
    resolution_h: u32,
    scale: u32,
    scale_numerator: u32,
    scale_denominator: u32,
    #[serde(default)]
    swaps_axes: bool,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
struct OutputGeometry {
    x: i32,
    y: i32,
    w: u32,
    h: u32,
}

fn scoped_output(reply: &[u8], selected: &DisplayInfo, backend: &str) -> Result<Output, PlatformError> {
    let outputs: Vec<Output> = serde_json::from_slice(reply).map_err(|_| input_error("invalid pf output report"))?;
    let [output]: [Output; 1] =
        outputs.try_into().map_err(|_| input_error("unscoped pointer input requires exactly one output"))?;
    let g = &output.geometry;
    if !output.available
        || output.backend != backend
        || output.name.is_empty()
        || output.scale != 1
        || (output.scale_numerator, output.scale_denominator) != (1, 1)
        || output.swaps_axes
        || (g.x, g.y) != (0, 0)
        || (g.w, g.h) != (output.resolution_w, output.resolution_h)
        || !(1..=32768).contains(&g.w)
        || !(1..=32768).contains(&g.h)
    {
        return Err(input_error("unscoped pointer input requires an unscaled native output at the origin"));
    }
    // A missing XWayland monitor is normal on a native-only desktop. In
    // that case OpenDyv leaves the dimensions unspecified (both zero).
    if (selected.x, selected.y) != (0, 0)
        || selected.scale_factor != 1.0
        || !(backend == "wayland" && (selected.width, selected.height) == (0, 0))
            && (selected.width, selected.height) != (g.w, g.h)
    {
        return Err(input_error("pf output does not match the selected OpenDyv display"));
    }
    Ok(output)
}

fn live_x11_output(
    snapshot: &X11InputSnapshot,
    selected: &DisplayInfo,
    single_output: bool,
) -> Result<(), PlatformError> {
    let layout = &snapshot.layout;
    if !layout.geometry_authoritative {
        return Err(input_error("the current X11 output layout is not authoritative for pointer input"));
    }
    if single_output && (layout.displays.len() != 1 || snapshot.active_outputs != [selected.id]) {
        return Err(input_error("unscoped pointer input requires exactly one output"));
    }
    let mut matches = layout.displays.iter().filter(|live| live.id == selected.id && live.name == selected.name);
    let (Some(live), None) = (matches.next(), matches.next()) else {
        return Err(input_error("the selected X11 output is no longer present"));
    };
    if (live.x, live.y, live.width, live.height) != (selected.x, selected.y, selected.width, selected.height)
        || live.scale_factor != selected.scale_factor
    {
        return Err(input_error("the selected X11 output moved or changed since the session started"));
    }
    if snapshot.crtc != Some((live.x, live.y, live.width, live.height)) {
        return Err(input_error("the selected X11 output's active CRTC moved or does not match its RandR monitor"));
    }
    Ok(())
}

async fn exchange(child: &mut Child, text: Option<&str>) -> Result<Vec<u8>, PlatformError> {
    if let Some(text) = text {
        let mut stdin = child.stdin.take().ok_or_else(|| input_error("pf stdin unavailable"))?;
        stdin.write_all(text.as_bytes()).await.map_err(|err| input_error(format!("could not write to pf: {err}")))?;
    }
    let mut response = Vec::new();
    if let Some(stdout) = child.stdout.take() {
        stdout
            .take(MAX_RESPONSE_BYTES + 1)
            .read_to_end(&mut response)
            .await
            .map_err(|err| input_error(format!("could not read pf response: {err}")))?;
        if response.len() as u64 > MAX_RESPONSE_BYTES {
            return Err(input_error("pf response exceeded its size limit"));
        }
    }
    let status = child.wait().await.map_err(|err| input_error(format!("could not wait for pf: {err}")))?;
    if !status.success() {
        // CLI stderr and command operands may contain private text.
        return Err(input_error(format!("pf exited with {status}")));
    }
    Ok(response)
}

async fn terminate(child: &mut Child) {
    if let Some(pid) = child.id().and_then(|pid| i32::try_from(pid).ok()) {
        // SAFETY: this is the PID of our unreaped child in its own process group.
        unsafe { libc::kill(pid, libc::SIGTERM) };
        if !matches!(tokio::time::timeout(CLEANUP_TIMEOUT, child.wait()).await, Ok(Ok(_))) {
            let _ = child.kill().await;
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CursorObservation {
    x: i32,
    y: i32,
    provider: String,
    coordinate_space: CursorSpace,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CursorSpace {
    kind: String,
    scale_x: f64,
    scale_y: f64,
}

fn relative_x11_point(reply: &[u8], dx: i32, dy: i32) -> Result<(i32, i32), PlatformError> {
    let cursor: CursorObservation =
        serde_json::from_slice(reply).map_err(|_| input_error("invalid pf cursor observation"))?;
    let space = cursor.coordinate_space;
    if cursor.provider != "x11-root" || space.kind != "x11-root-pixels" || (space.scale_x, space.scale_y) != (1.0, 1.0)
    {
        return Err(input_error("pf cursor coordinates are not X11 root pixels"));
    }
    let axis = |value: i32, delta: i32| {
        value
            .checked_add(delta)
            .filter(|&value| (0..=i16::MAX.into()).contains(&value))
            .ok_or_else(|| input_error("relative pointer destination is outside X11 coordinates"))
    };
    Ok((axis(cursor.x, dx)?, axis(cursor.y, dy)?))
}

#[derive(Debug, PartialEq, Eq)]
struct Invocation {
    args: Vec<String>,
    stdin: Option<String>,
}

impl Invocation {
    fn new(args: &[&str]) -> Self {
        Self { args: args.iter().map(|arg| (*arg).to_owned()).collect(), stdin: None }
    }

    fn coordinates(&mut self, x_flag: &str, y_flag: &str, x: i32, y: i32) {
        self.args.extend([x_flag.into(), x.to_string(), y_flag.into(), y.to_string()]);
    }
}

fn input_error(message: impl Into<String>) -> PlatformError {
    PlatformError::Input(message.into())
}

fn bounds(display: &DisplayInfo) -> Result<(i32, i32, i32, i32), PlatformError> {
    if display.scale_factor != 1.0 {
        return Err(input_error("pf absolute input requires a 1:1 display scale"));
    }
    let right = i32::try_from(display.width).ok().filter(|&w| w > 0).and_then(|w| display.x.checked_add(w));
    let bottom = i32::try_from(display.height).ok().filter(|&h| h > 0).and_then(|h| display.y.checked_add(h));
    let (right, bottom) = right.zip(bottom).ok_or_else(|| input_error("invalid display geometry"))?;
    if display.x < 0 || display.y < 0 || right - 1 > i16::MAX.into() || bottom - 1 > i16::MAX.into() {
        return Err(input_error("selected display is outside the supported pointer range"));
    }
    Ok((display.x, display.y, right - 1, bottom - 1))
}

fn point(display: &DisplayInfo, x: f64, y: f64) -> Result<(i32, i32), PlatformError> {
    if !x.is_finite() || !y.is_finite() {
        return Err(input_error("invalid pointer coordinates"));
    }
    let (left, top, right, bottom) = bounds(display)?;
    let normalized = (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y);
    if !normalized
        && (!(0.0..=f64::from(display.width - 1)).contains(&x.round())
            || !(0.0..=f64::from(display.height - 1)).contains(&y.round()))
    {
        return Err(input_error("pointer coordinates are outside the selected display"));
    }
    let (x, y) = display.resolve_point(x, y, None);
    Ok((x.clamp(left, right), y.clamp(top, bottom)))
}

fn coordinates(cmd: &CommandBody) -> Result<(f64, f64), PlatformError> {
    cmd.x.zip(cmd.y).ok_or_else(|| input_error("both x and y are required"))
}

fn delta(value: f64) -> Result<i32, PlatformError> {
    if !value.is_finite() || value.round() < i32::MIN as f64 || value.round() > i32::MAX as f64 {
        return Err(input_error("invalid relative input delta"));
    }
    Ok(value.round() as i32)
}

fn mouse_button(name: Option<&str>) -> Result<&'static str, PlatformError> {
    match name.unwrap_or("left").to_ascii_lowercase().as_str() {
        "left" => Ok("1"),
        "middle" => Ok("2"),
        "right" => Ok("3"),
        _ => Err(input_error("unsupported mouse button")),
    }
}

fn key_name(name: &str) -> Result<String, PlatformError> {
    let lower = name.trim().to_ascii_lowercase();
    let key = match lower.as_str() {
        "return" | "enter" => "enter",
        "escape" | "esc" => "escape",
        "arrowup" => "up",
        "arrowdown" => "down",
        "arrowleft" => "left",
        "arrowright" => "right",
        "control" | "ctrl" | "command" | "cmd" => "ctrl",
        "option" | "alt" => "alt",
        "super" | "meta" | "win" => "super",
        "tab" | "space" | "backspace" | "delete" | "up" | "down" | "left" | "right" | "home" | "end" | "pageup"
        | "pagedown" | "insert" | "shift" | "f1" | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8" | "f9" | "f10"
        | "f11" | "f12" => lower.as_str(),
        _ if lower.len() == 1 && lower.as_bytes()[0].is_ascii_alphanumeric() => lower.as_str(),
        _ => return Err(input_error("unsupported pf key name")),
    };
    Ok(key.to_owned())
}

fn is_modifier(key: &str) -> bool {
    matches!(key, "ctrl" | "shift" | "alt" | "super")
}

fn key_invocation(expression: String) -> Invocation {
    Invocation::new(&["key", "--", &format!("{{{expression}}}")])
}

fn literal(text: &str) -> Result<Invocation, PlatformError> {
    if text.len() > MAX_TEXT_BYTES || text.contains('\0') {
        return Err(input_error("pf literal text exceeds its size limit or contains NUL"));
    }
    let mut call = Invocation::new(&["type", "--stdin"]);
    call.stdin = Some(text.to_owned());
    Ok(call)
}

fn plan(display: &DisplayInfo, cmd: &CommandBody, modern: bool) -> Result<Vec<Invocation>, PlatformError> {
    let invocation = match &cmd.kind {
        CommandKind::Move => {
            let (x, y) = coordinates(cmd)?;
            let mut call = Invocation::new(&["move"]);
            let (x, y) = point(display, x, y)?;
            call.coordinates("--x", "--y", x, y);
            call
        }
        CommandKind::Click => {
            if cmd.relative == Some(true) {
                return Err(input_error("pf click requires absolute coordinates"));
            }
            let count = match cmd.action.as_deref() {
                None | Some("single") | Some("click") => "1",
                Some("double") => "2",
                Some("triple") => "3",
                _ => return Err(input_error("unsupported click action")),
            };
            let mut call =
                Invocation::new(&["click", "--button", mouse_button(cmd.button.as_deref())?, "--repeat", count]);
            if cmd.x.is_some() || cmd.y.is_some() {
                let (x, y) = coordinates(cmd)?;
                let (x, y) = point(display, x, y)?;
                call.coordinates("--x", "--y", x, y);
            } else if !modern {
                return Err(input_error("clicking at the current pointer requires pf 2.3.1 or newer"));
            }
            call
        }
        CommandKind::Drag => {
            let button = mouse_button(cmd.button.as_deref())?;
            if cmd.relative == Some(true) {
                return Err(input_error("pf drag requires absolute coordinates"));
            }
            if !modern && button != "1" {
                return Err(input_error("middle- and right-button drag require pf 2.3.1 or newer"));
            }
            let from = cmd.from.ok_or_else(|| input_error("pf drag requires a starting point"))?;
            let (tx, ty) = match cmd.to {
                Some(to) => (to.x, to.y),
                None => coordinates(cmd)?,
            };
            let (fx, fy) = point(display, from.x, from.y)?;
            let (tx, ty) = point(display, tx, ty)?;
            let mut call = Invocation::new(&["drag"]);
            call.coordinates("--x1", "--y1", fx, fy);
            call.coordinates("--x2", "--y2", tx, ty);
            if button != "1" {
                call.args.extend(["--button".into(), button.into()]);
            }
            call
        }
        CommandKind::Scroll => {
            let dx = delta(cmd.dx.unwrap_or(0.0))?;
            let dy = delta(cmd.dy.unwrap_or(0.0))?;
            if dx.unsigned_abs() > MAX_SCROLL_CLICKS || dy.unsigned_abs() > MAX_SCROLL_CLICKS {
                return Err(input_error("pf scroll exceeds 120 clicks per axis"));
            }
            let mut calls = Vec::new();
            for (amount, positive, negative) in [(dy, "down", "up"), (dx, "right", "left")] {
                if amount != 0 {
                    calls.push(Invocation::new(&[
                        "scroll",
                        if amount > 0 { positive } else { negative },
                        "--clicks",
                        &amount.unsigned_abs().to_string(),
                    ]));
                }
            }
            return Ok(calls);
        }
        CommandKind::Text => {
            let text = cmd.text.as_deref().unwrap_or_default();
            if text.is_empty() {
                return Ok(Vec::new());
            }
            literal(text)?
        }
        CommandKind::Press => {
            let key = cmd.key.as_deref().or(cmd.character.as_deref()).ok_or_else(|| input_error("missing key"))?;
            if key.chars().count() == 1 && !key.chars().any(char::is_control) {
                return Ok(vec![literal(key)?]);
            }
            key_invocation(key_name(key)?)
        }
        CommandKind::Hotkey => {
            let sequence = cmd.name.as_deref().or(cmd.key.as_deref()).ok_or_else(|| input_error("missing hotkey"))?;
            let parts = sequence.split('+').map(key_name).collect::<Result<Vec<_>, _>>()?;
            let Some((last, modifiers)) = parts.split_last() else {
                return Err(input_error("empty hotkey"));
            };
            if modifiers.iter().any(|key| !is_modifier(key))
                || (parts.len() > 1 && is_modifier(last))
                || modifiers.iter().enumerate().any(|(index, key)| modifiers[..index].contains(key))
            {
                return Err(input_error("invalid hotkey"));
            }
            key_invocation(parts.join("+"))
        }
        CommandKind::Hold | CommandKind::Release => {
            return Err(input_error(
                "the Perfuncted backend does not track holds across commands; use an atomic hotkey or drag",
            ));
        }
        _ => return Err(input_error("unsupported pf input command")),
    };
    Ok(vec![invocation])
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        DesktopCommandExecutor, DisplayDiscovery, ExecutorConfig, InputBackendKind, OverlayState, detect_display_server,
    };
    use opendyv_protocol::CommandPoint;

    fn display() -> DisplayInfo {
        DisplayInfo {
            id: 1,
            name: "test".into(),
            x: 100,
            y: 50,
            width: 800,
            height: 600,
            scale_factor: 1.0,
            is_primary: true,
        }
    }

    #[test]
    fn normalized_edges_stay_on_selected_display() {
        let mut display = display();
        assert_eq!(point(&display, 1.0, 1.0).unwrap(), (899, 649));
        assert_eq!(point(&display, 0.5, 0.5).unwrap(), (500, 350));
        assert!(point(&display, f64::NAN, 0.5).is_err());
        assert!(point(&display, 1000.0, 0.0).is_err());
        display.x = i32::MAX;
        assert!(point(&display, 0.5, 0.5).is_err());
        display.x = 0;
        display.scale_factor = 1.25;
        assert!(point(&display, 0.5, 0.5).is_err());
    }

    #[test]
    fn x11_current_pointer_requires_a_single_matching_output() {
        let mut selected = display();
        selected.x = 0;
        selected.y = 0;
        let primary = serde_json::json!({
            "available": true, "backend": "x11", "name": "primary",
            "geometry": {"x": 0, "y": 0, "w": 800, "h": 600},
            "resolution_w": 800, "resolution_h": 600,
            "scale": 1, "scale_numerator": 1, "scale_denominator": 1,
        });
        let output = serde_json::to_vec(&[&primary]).unwrap();
        assert!(scoped_output(&output, &selected, "x11").is_ok());
        let mut secondary = primary.clone();
        secondary["name"] = "secondary".into();
        secondary["geometry"]["x"] = 800.into();
        let outputs = serde_json::to_vec(&[&primary, &secondary]).unwrap();
        let Err(err) = scoped_output(&outputs, &selected, "x11") else {
            panic!("an unscoped pointer on the second output could receive input");
        };
        assert!(err.to_string().contains("exactly one output"));
    }

    #[test]
    fn relative_move_requires_an_x11_root_observation_and_signed_deltas() {
        let cursor = br#"{"x":100,"y":50,"coordinateSpace":{"kind":"x11-root-pixels","scaleX":1,"scaleY":1},"provider":"x11-root"}"#;
        assert_eq!(relative_x11_point(cursor, -25, 8).unwrap(), (75, 58));
        assert!(relative_x11_point(cursor, -101, 8).is_err());
        assert!(relative_x11_point(cursor, i32::MAX, 0).is_err());
        assert!(relative_x11_point(br#"{"x":100,"y":50}"#, 1, 1).is_err());
    }

    #[test]
    fn wayland_requires_a_stable_release_with_the_startup_fix() {
        assert!(!modern_cli(b"pf 2.3.0\n  commit: something").unwrap());
        assert!(modern_cli(b"pf 2.3.1\n").unwrap());
        assert!(modern_cli(b"pf 2.4.0\n").unwrap());
        assert!(modern_cli(b"pf 2.3.1-rc1\n").is_err());
        assert!(modern_cli(b"pf 3.0.0\n").is_err());
    }

    #[test]
    fn click_count_and_atomic_drag_are_explicit() {
        let mut cmd = CommandBody::empty(CommandKind::Click);
        assert!(plan(&display(), &cmd, false).is_err());
        cmd.x = Some(0.25);
        cmd.y = Some(0.5);
        cmd.action = Some("triple".into());
        cmd.button = Some("right".into());
        assert_eq!(
            plan(&display(), &cmd, false).unwrap()[0].args,
            ["click", "--button", "3", "--repeat", "3", "--x", "300", "--y", "350"]
        );
        cmd = CommandBody::empty(CommandKind::Drag);
        cmd.from = Some(CommandPoint { x: 0.25, y: 0.5 });
        cmd.to = Some(CommandPoint { x: 0.5, y: 0.5 });
        assert_eq!(
            plan(&display(), &cmd, false).unwrap()[0].args,
            ["drag", "--x1", "300", "--y1", "350", "--x2", "500", "--y2", "350"]
        );
        cmd.button = Some("right".into());
        assert!(plan(&display(), &cmd, false).is_err());
    }

    #[test]
    fn text_stays_out_of_arguments_and_hotkeys_are_parsed() {
        let mut cmd = CommandBody::empty(CommandKind::Text);
        let text = "--help {ctrl+q}\nHi";
        cmd.text = Some(text.into());
        let invocations = plan(&display(), &cmd, false).unwrap();
        assert_eq!(invocations[0].args, ["type", "--stdin"]);
        assert_eq!(invocations[0].stdin.as_deref(), Some(text));
        cmd.text = Some("a".repeat(MAX_TEXT_BYTES + 1));
        assert!(plan(&display(), &cmd, false).is_err());

        cmd = CommandBody::empty(CommandKind::Hotkey);
        cmd.name = Some("Cmd+Shift+A".into());
        assert_eq!(plan(&display(), &cmd, false).unwrap()[0].args, ["key", "--", "{ctrl+shift+a}"]);
        cmd.name = Some("ctrl+{a}".into());
        assert!(plan(&display(), &cmd, false).is_err());
    }

    #[test]
    fn signed_scroll_is_bounded_and_stateful_commands_fail() {
        let mut cmd = CommandBody::empty(CommandKind::Scroll);
        cmd.dx = Some(-3.0);
        cmd.dy = Some(2.0);
        let invocations = plan(&display(), &cmd, false).unwrap();
        assert_eq!(invocations[0].args, ["scroll", "down", "--clicks", "2"]);
        assert_eq!(invocations[1].args, ["scroll", "left", "--clicks", "3"]);
        cmd.dx = Some(-121.0);
        assert!(plan(&display(), &cmd, false).is_err());
        for kind in [CommandKind::Hold, CommandKind::Release] {
            assert!(plan(&display(), &CommandBody::empty(kind), false).is_err());
        }
    }

    fn monitor(id: u32, name: &str, x: i32, width: u32, height: u32) -> DisplayInfo {
        DisplayInfo { id, name: name.into(), x, y: 0, width, height, scale_factor: 1.0, is_primary: x == 0 }
    }

    fn layout(displays: Vec<DisplayInfo>) -> DisplayDiscovery {
        DisplayDiscovery {
            physical_sizes: displays.iter().map(|d| (d.id, (d.width, d.height))).collect(),
            displays,
            coordinate_space: crate::DisplayCoordinateSpace::Physical,
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        }
    }

    fn snapshot(layout: DisplayDiscovery) -> X11InputSnapshot {
        let crtc = layout.displays.iter().find(|d| d.id == 11).map(|d| (d.x, d.y, d.width, d.height));
        let active_outputs = layout.displays.iter().map(|d| d.id).collect();
        X11InputSnapshot { layout, crtc, active_outputs }
    }

    fn dual_head() -> X11InputSnapshot {
        snapshot(layout(vec![monitor(10, "DP-1", 0, 800, 600), monitor(11, "HDMI-1", 800, 1024, 768)]))
    }

    struct FakePf {
        dir: PathBuf,
        layout: Arc<std::sync::Mutex<X11InputSnapshot>>,
        queued: Arc<std::sync::Mutex<std::collections::VecDeque<X11InputSnapshot>>>,
        backend: Perfuncted,
    }

    impl FakePf {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("opendyv-pf-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir(&dir).unwrap();
            let cursor = r#"{"x":%s,"y":%s,"coordinateSpace":{"kind":"x11-root-pixels","scaleX":1,"scaleY":1},"provider":"x11-root"}"#;
            let outputs = serde_json::json!([
                {"available": true, "backend": "x11", "name": "DP-1",
                 "geometry": {"x": 0, "y": 0, "w": 800, "h": 600}, "resolution_w": 800, "resolution_h": 600,
                 "scale": 1, "scale_numerator": 1, "scale_denominator": 1},
                {"available": true, "backend": "x11", "name": "HDMI-1",
                 "geometry": {"x": 800, "y": 0, "w": 1024, "h": 768}, "resolution_w": 1024, "resolution_h": 768,
                 "scale": 1, "scale_numerator": 1, "scale_denominator": 1},
            ]);
            let script = format!(
                "#!/bin/sh\nset -eu\ncd \"$(dirname \"$0\")\"\ncase \"$1\" in\n\
                 version) echo 'pf 2.3.1'; exit 0 ;;\n\
                 cursor) read -r x y < pos; printf '{cursor}\\n' \"$x\" \"$y\"; exit 0 ;;\n\
                 output) cat outputs.json; exit 0 ;;\n\
                 esac\nprintf '%s\\n' \"$*\" >> input\n\
                 if [ \"$1\" = move ]; then echo \"$3 $5\" > pos; fi\n",
            );
            let staged = dir.join("pf.tmp");
            std::fs::write(&staged, script).unwrap();
            std::fs::set_permissions(&staged, std::fs::Permissions::from_mode(0o700)).unwrap();
            let executable = dir.join("pf");
            std::fs::rename(&staged, &executable).unwrap();
            std::fs::write(dir.join("pos"), "810 10\n").unwrap();
            std::fs::write(dir.join("outputs.json"), outputs.to_string()).unwrap();
            let layout = Arc::new(std::sync::Mutex::new(dual_head()));
            let live = Arc::clone(&layout);
            let queued = Arc::new(std::sync::Mutex::new(std::collections::VecDeque::new()));
            let next = Arc::clone(&queued);
            let backend = Perfuncted {
                executable_id: FileIdentity::read(&executable).unwrap(),
                executable,
                target: Target::X11(":fake".into()),
                modern: OnceCell::new(),
                selected_output: std::sync::OnceLock::new(),
                script: Mutex::new(None),
                x11_layout: Arc::new(move |display, _, _| {
                    assert_eq!(display, ":fake");
                    Ok(next.lock().unwrap().pop_front().unwrap_or_else(|| live.lock().unwrap().clone()))
                }),
                uinput: c"/nonexistent/opendyv-test-uinput",
            };
            Self { dir, layout, queued, backend }
        }

        fn input(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("input")).unwrap_or_default().lines().map(str::to_owned).collect()
        }

        async fn run(&self, selected: &DisplayInfo, json: &str) -> Result<Option<String>, PlatformError> {
            self.backend.execute(selected, &serde_json::from_str(json).unwrap(), None).await
        }
    }

    impl Drop for FakePf {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    const POINTER_GESTURES: [&str; 4] = [
        r#"{"type":"move","x":5,"y":5}"#,
        r#"{"type":"move","x":5,"y":5,"relative":true}"#,
        r#"{"type":"click","x":10,"y":20,"button":"right"}"#,
        r#"{"type":"drag","from":{"x":10,"y":10},"to":{"x":20,"y":30}}"#,
    ];

    #[tokio::test]
    async fn x11_gestures_keep_targeting_an_unchanged_secondary_output() {
        let pf = FakePf::new("unchanged");
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        for json in POINTER_GESTURES {
            pf.run(&selected, json).await.unwrap_or_else(|err| panic!("{json}: {err}"));
        }
        assert_eq!(
            pf.input(),
            [
                "move --x 805 --y 5",
                "move --x 810 --y 10",
                "click --button 3 --repeat 1 --x 810 --y 20",
                "drag --x1 810 --y1 10 --x2 820 --y2 30",
            ]
        );
        for json in [r#"{"type":"click"}"#, r#"{"type":"scroll","dy":1}"#] {
            assert!(pf.run(&selected, json).await.is_err(), "{json} used an unscoped pointer");
        }
        assert_eq!(pf.input().len(), 4);
    }

    #[tokio::test]
    async fn x11_gestures_reject_a_moved_missing_or_replaced_output() {
        let pf = FakePf::new("changed");
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let mut unverifiable = dual_head();
        unverifiable.layout.geometry_authoritative = false;
        let fixed_monitor_moved_crtc = X11InputSnapshot { crtc: Some((1920, 0, 1024, 768)), ..dual_head() };
        let inactive_crtc = X11InputSnapshot { crtc: None, ..dual_head() };
        let two = |second| snapshot(layout(vec![monitor(10, "DP-1", 0, 800, 600), second]));
        let changes = [
            ("moved", two(monitor(11, "HDMI-1", 1920, 1024, 768)), "moved"),
            ("resized", two(monitor(11, "HDMI-1", 800, 1280, 1024)), "moved"),
            ("missing", snapshot(layout(vec![monitor(10, "DP-1", 0, 800, 600)])), "no longer present"),
            ("replaced", two(monitor(12, "DP-2", 800, 1024, 768)), "no longer present"),
            ("renamed", two(monitor(11, "HDMI-2", 800, 1024, 768)), "no longer present"),
            ("rescaled", two(DisplayInfo { scale_factor: 2.0, ..monitor(11, "HDMI-1", 800, 1024, 768) }), "moved"),
            ("unverifiable", unverifiable, "not authoritative"),
            ("fixed monitor, moved CRTC", fixed_monitor_moved_crtc, "active CRTC"),
            ("inactive CRTC", inactive_crtc, "active CRTC"),
        ];
        for (change, live, reason) in changes {
            *pf.layout.lock().unwrap() = live;
            for json in POINTER_GESTURES {
                let Err(err) = pf.run(&selected, json).await else {
                    panic!("{json} reached a {change} output");
                };
                assert!(err.to_string().contains(reason), "{change} {json}: {err}");
            }
        }
        assert!(pf.input().is_empty(), "{:?}", pf.input());
    }

    #[tokio::test]
    async fn x11_check_times_out_while_the_layout_query_is_stalled() {
        let mut pf = FakePf::new("stalled");
        pf.backend.modern.set(true).unwrap();
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        let stalled = std::sync::Mutex::new(stalled);
        pf.backend.x11_layout = Arc::new(move |_, _, _| {
            let _ = stalled.lock().unwrap().recv_timeout(X11_LAYOUT_TIMEOUT * 5);
            Ok(dual_head())
        });
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let started = Instant::now();
        let result = pf.run(&selected, POINTER_GESTURES[2]).await;
        drop(release);
        let Err(err) = result else {
            panic!("click ran without a completed X11 check");
        };
        assert!(err.to_string().contains("X11 output check timed out"), "{err}");
        assert!(started.elapsed() < X11_LAYOUT_TIMEOUT * 2, "{:?}", started.elapsed());
        assert!(pf.input().is_empty(), "{:?}", pf.input());
    }

    #[tokio::test]
    async fn x11_current_pointer_rejects_an_output_added_after_the_pf_probe() {
        let pf = FakePf::new("added");
        let selected = monitor(10, "DP-1", 0, 800, 600);
        let probe = serde_json::json!([{"available": true, "backend": "x11", "name": "DP-1",
            "geometry": {"x": 0, "y": 0, "w": 800, "h": 600}, "resolution_w": 800, "resolution_h": 600,
            "scale": 1, "scale_numerator": 1, "scale_denominator": 1}]);
        std::fs::write(pf.dir.join("outputs.json"), probe.to_string()).unwrap();
        std::fs::write(pf.dir.join("pos"), "10 10\n").unwrap();
        let crtc = Some((0, 0, 800, 600));
        let single = X11InputSnapshot { crtc, ..snapshot(layout(vec![selected.clone()])) };
        *pf.layout.lock().unwrap() = single.clone();
        let scroll = r#"{"type":"scroll","dy":1}"#;
        pf.run(&selected, scroll).await.unwrap();
        assert_eq!(pf.input(), ["scroll down --clicks 1"]);
        let mirrored = X11InputSnapshot { active_outputs: vec![10, 12], ..single.clone() };
        for live in [X11InputSnapshot { crtc, ..dual_head() }, mirrored] {
            *pf.layout.lock().unwrap() = live;
            for json in [scroll, r#"{"type":"click"}"#] {
                let Err(err) = pf.run(&selected, json).await else {
                    panic!("{json} ran with a second output present");
                };
                assert!(err.to_string().contains("exactly one output"), "{json}: {err}");
            }
        }
        assert_eq!(pf.input().len(), 1);
        pf.queued.lock().unwrap().extend([single.clone(), X11InputSnapshot { crtc, ..dual_head() }]);
        let Err(err) = pf.run(&selected, r#"{"type":"scroll","dx":1,"dy":1}"#).await else {
            panic!("two-axis scroll ran its second axis after a second output appeared");
        };
        assert!(err.to_string().contains("exactly one output"), "{err}");
        assert_eq!(pf.input(), ["scroll down --clicks 1", "scroll down --clicks 1"]);
    }

    #[tokio::test]
    #[ignore = "requires a dedicated test desktop and a focused input-event recorder"]
    async fn perfuncted_isolated_desktop() {
        assert_eq!(detect_display_server(), DisplayServer::X11);
        let isolated_target = std::env::var("OPENDYV_TEST_DISPLAY").expect("set the isolated display name");
        assert!(!isolated_target.is_empty());
        assert_eq!(std::env::var("DISPLAY").as_deref(), Ok(isolated_target.as_str()));
        let display = crate::primary_display().expect("test display geometry");
        assert_eq!((display.x, display.y, display.width, display.height), (0, 0, 960, 720));

        let executor = |dry_run| {
            DesktopCommandExecutor::new(
                ExecutorConfig {
                    dry_run,
                    display: display.clone(),
                    force_backend: Some(InputBackendKind::LinuxPerfuncted),
                },
                Arc::new(OverlayState::new()),
            )
            .unwrap()
        };
        let live = executor(false);
        let preview = executor(true);
        let samples = [
            (r#"{"type":"move","x":200,"y":200}"#, true),
            (r#"{"type":"move","x":-25,"y":40,"relative":true}"#, true),
            (r#"{"type":"click","x":300,"y":300,"button":"right","action":"triple"}"#, true),
            (r#"{"type":"click","x":300,"y":300,"button":"middle","action":"double"}"#, true),
            (r#"{"type":"click","x":300,"y":300}"#, true),
            (r#"{"type":"drag","from":{"x":300,"y":300},"to":{"x":350,"y":350}}"#, true),
            (r#"{"type":"scroll","dx":-2,"dy":3}"#, true),
            (r#"{"type":"text","text":"Hi"}"#, true),
            (r#"{"type":"press","key":"delete"}"#, true),
            (r#"{"type":"hotkey","name":"ctrl+a"}"#, true),
            (r#"{"type":"click"}"#, false),
            (r#"{"type":"hold","button":"left"}"#, false),
            (r#"{"type":"release"}"#, true),
            (r#"{"type":"drag","from":{"x":300,"y":300},"to":{"x":350,"y":350},"button":"right"}"#, false),
        ];
        for (json, supported) in samples {
            let cmd = serde_json::from_str(json).unwrap();
            let plan = preview.execute("preview", &cmd).await;
            assert_eq!(plan.output.as_deref(), Some("dry-run"));
            let result = live.execute("live", &cmd).await;
            assert_eq!(result.ok, supported, "unexpected result for {json}: {:?}", result.error);
        }
    }
}
