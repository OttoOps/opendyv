//! Linux input through the published Perfuncted CLI.
use std::ffi::{CStr, OsString};
use std::os::unix::fs::{FileTypeExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use opendyv_protocol::{CommandBody, CommandKind};
use serde::Deserialize;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, Notify, OnceCell};
use unicode_segmentation::UnicodeSegmentation;

use crate::capture::{X11DispatchError, X11InputSnapshot, X11VerifiedPointerAction};
use crate::input::{Approval, CommandCancellation, DiscoverDisplays, GrabCheck, wait_for_command_cancellation};
use crate::{DisplayInfo, DisplayServer, PlatformError};

mod script;
use script::{Record, Script};

const COMMAND_TIMEOUT: Duration = Duration::from_secs(10);
const CLEANUP_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESPONSE_BYTES: u64 = 16 * 1024;
const MAX_TEXT_BYTES: usize = 4096;
const TEXT_CHUNK_GRAPHEMES: usize = 8;
const MAX_SCROLL_CLICKS: u32 = 120;
pub(crate) const X11_LAYOUT_TIMEOUT: Duration = Duration::from_secs(2);
const X11_SCROLL_TICK_BUDGET: Duration = Duration::from_millis(250);
const X11_CANCEL_SETTLE_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum X11PointerRequest {
    MoveAbsolute { x: i16, y: i16 },
    MoveRelative { dx: i32, dy: i32 },
    ClickAt { x: i16, y: i16, button: u8, repeat: u8 },
    ClickInPlace { button: u8, repeat: u8 },
    Drag { from_x: i16, from_y: i16, to_x: i16, to_y: i16, button: u8 },
    Scroll { dy: i32, dx: i32 },
}

impl X11PointerRequest {
    pub(crate) fn dispatch_timeout(self) -> Duration {
        match self {
            Self::Scroll { dy, dx } => {
                let ticks = dy.unsigned_abs() + dx.unsigned_abs();
                let two_axis_timeout = COMMAND_TIMEOUT * 2;
                two_axis_timeout.max(X11_LAYOUT_TIMEOUT + X11_SCROLL_TICK_BUDGET * ticks)
            }
            _ => X11_LAYOUT_TIMEOUT,
        }
    }

    fn single_output(self) -> bool {
        matches!(self, Self::ClickInPlace { .. } | Self::Scroll { .. })
    }

    pub(crate) fn needs_pointer(self) -> bool {
        matches!(self, Self::MoveRelative { .. } | Self::ClickInPlace { .. } | Self::Scroll { .. })
    }
}

type X11PointerDispatch = Arc<
    dyn Fn(
            String,
            DisplayInfo,
            X11PointerRequest,
            Instant,
            Arc<AtomicBool>,
            Option<GrabCheck>,
        ) -> Result<(), X11DispatchError>
        + Send
        + Sync,
>;
type X11ButtonRelease = Arc<dyn Fn(String, u8) -> Result<(), PlatformError> + Send + Sync>;

#[derive(Clone)]
struct InflightX11Worker {
    cancelled: Option<Arc<AtomicBool>>,
    finished: Arc<AtomicBool>,
    done: Arc<Notify>,
}

#[derive(Default)]
struct X11WorkerState {
    cancel_epoch: u64,
    inflight: Option<InflightX11Worker>,
}

struct X11WorkerGuard {
    state: Arc<std::sync::Mutex<X11WorkerState>>,
    finished: Arc<AtomicBool>,
    done: Arc<Notify>,
}

impl Drop for X11WorkerGuard {
    fn drop(&mut self) {
        self.finished.store(true, Ordering::Release);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.inflight.as_ref().is_some_and(|w| Arc::ptr_eq(&w.finished, &self.finished)) {
            state.inflight = None;
        }
        drop(state);
        self.done.notify_waiters();
    }
}

struct CancelOnDrop {
    cancelled: Arc<AtomicBool>,
    armed: bool,
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.cancelled.store(true, Ordering::SeqCst);
        }
    }
}

pub(crate) struct Perfuncted {
    discover: DiscoverDisplays,
    executable: PathBuf,
    executable_id: FileIdentity,
    target: Target,
    modern: OnceCell<bool>,
    selected_output: std::sync::OnceLock<Output>,
    script: Mutex<Option<Script>>,
    turn: Mutex<()>,
    x11_pointer: X11PointerDispatch,
    x11_release: X11ButtonRelease,
    x11_state: Arc<std::sync::Mutex<X11WorkerState>>,
    pending_x11_button: Arc<std::sync::Mutex<Option<u8>>>,
    cancel_notify: Notify,
    #[cfg(test)]
    before_x11_register: Option<(Arc<Notify>, Arc<Notify>)>,
    uinput: &'static CStr,
}

enum Target {
    X11(OsString),
    Wayland(PathBuf, FileIdentity),
}

impl Perfuncted {
    pub(crate) fn new(server: DisplayServer, discover: DiscoverDisplays) -> Result<Self, PlatformError> {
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
            discover,
            executable,
            executable_id,
            target,
            modern: OnceCell::new(),
            selected_output: std::sync::OnceLock::new(),
            script: Mutex::new(None),
            turn: Mutex::new(()),
            x11_pointer: Arc::new(|display, selected, request, deadline, cancelled, check| {
                crate::capture::x11_dispatch_pointer(
                    &display,
                    selected.id,
                    request.needs_pointer(),
                    check.is_some(),
                    deadline,
                    cancelled,
                    |snapshot, pointer| verify_x11_pointer(snapshot, pointer, &selected, request, check.as_ref()),
                )
            }),
            x11_release: Arc::new(|display, button| crate::capture::release_x11_button(&display, button)),
            x11_state: Arc::new(std::sync::Mutex::new(X11WorkerState::default())),
            pending_x11_button: Arc::new(std::sync::Mutex::new(None)),
            cancel_notify: Notify::new(),
            #[cfg(test)]
            before_x11_register: None,
            uinput: c"/dev/uinput",
        })
    }

    fn check_policy(&self) -> Result<(), PlatformError> {
        if FileIdentity::read(&self.executable) != Some(self.executable_id) {
            return Err(input_error("Perfuncted executable changed during the input session"));
        }
        // The published CLI can fall back to system-wide uinput if the
        // selected display disappears. This integration is display-scoped.
        // SAFETY: access checks a fixed, NUL-terminated path.
        if unsafe { libc::faccessat(libc::AT_FDCWD, self.uinput.as_ptr(), libc::W_OK, libc::AT_EACCESS) } == 0 {
            return Err(input_error("Perfuncted requires a session without writable /dev/uinput"));
        }
        Ok(())
    }

    fn process(&self, args: &[String]) -> Result<Command, PlatformError> {
        self.check_policy()?;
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

    fn if_active<T>(
        &self,
        cancellation: CommandCancellation<'_>,
        start_epoch: u64,
        action: impl FnOnce() -> Result<T, PlatformError>,
    ) -> Result<T, PlatformError> {
        let state = self.x11_state.lock().unwrap_or_else(|e| e.into_inner());
        if cancellation.is_some_and(|signal| *signal.borrow()) || state.cancel_epoch != start_epoch {
            return Err(input_error("pf command cancelled"));
        }
        action()
    }

    async fn run(
        &self,
        invocation: Invocation,
        read_output: bool,
        cancellation: CommandCancellation<'_>,
        start_epoch: u64,
    ) -> Result<Vec<u8>, PlatformError> {
        if cancellation.is_some_and(|signal| *signal.borrow()) || self.cancel_epoch() != start_epoch {
            return Err(input_error("pf command cancelled"));
        }
        let mut process = self.process(&invocation.args)?;
        process.stdout(if read_output { Stdio::piped() } else { Stdio::null() }).stdin(if invocation.stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        let mut child = self.if_active(cancellation, start_epoch, || {
            process.spawn().map_err(|err| input_error(format!("could not start pf: {err}")))
        })?;
        let complete = tokio::time::timeout(COMMAND_TIMEOUT, exchange(&mut child, invocation.stdin.as_deref()));
        let failure = tokio::select! {
            biased;
            _ = wait_for_command_cancellation(cancellation) => "pf command cancelled",
            _ = self.wait_for_cancel_epoch(start_epoch) => "pf command cancelled",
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

    #[cfg(test)]
    pub(crate) async fn execute(
        &self,
        display: &DisplayInfo,
        cmd: &CommandBody,
        cancellation: CommandCancellation<'_>,
    ) -> Result<Option<String>, PlatformError> {
        self.execute_guarded(display, cmd, cancellation, &|| true, None).await
    }

    /// Runs `cmd`, failing before any key goes out once `still_guarded` says the terminal's
    /// signal keys are no longer off for it, and confirming `approval` with the privacy gate right
    /// before each input it sends.
    pub(crate) async fn execute_guarded(
        &self,
        display: &DisplayInfo,
        cmd: &CommandBody,
        cancellation: CommandCancellation<'_>,
        still_guarded: &(dyn Fn() -> bool + Sync),
        approval: Option<&Approval<'_>>,
    ) -> Result<Option<String>, PlatformError> {
        let start_epoch = self.cancel_epoch();
        let mut state = self.script.lock().await;
        if self.cancel_epoch() != start_epoch {
            return Err(input_error("pf command cancelled"));
        }
        // Own the child inside this future, so cancelling any in-flight action
        // drops the connection instead of restoring unconfirmed held state.
        let mut script = state.take();
        let script_cancel = script::Cancellation { session: self, start_epoch, signal: cancellation, approval };
        let result = self.execute_ordered(display, cmd, &mut script, script_cancel, still_guarded).await;
        let result = result.and_then(|()| {
            self.if_active(cancellation, start_epoch, || {
                *state = script.take();
                Ok(None)
            })
        });
        if let (Err(error), Some(script)) = (&result, script)
            && let Err(cleanup) = script.close().await
        {
            if error.is_privacy_stop() {
                tracing::warn!("Failed to close pf after a privacy refusal: {cleanup}");
                return result;
            }
            return Err(input_error(format!("{error}; {cleanup}")));
        }
        result
    }

    /// Waits until the commands sent before this one have finished, so this one reads held input
    /// only after they changed it. A cancel while it waits cancels it.
    pub(crate) async fn turn(&self) -> Result<tokio::sync::MutexGuard<'_, ()>, PlatformError> {
        let start_epoch = self.cancel_epoch();
        let turn = self.turn.lock().await;
        if self.cancel_epoch() != start_epoch {
            return Err(input_error("pf command cancelled"));
        }
        Ok(turn)
    }

    /// The names of the keys the session holds down.
    /// Whether pointer input goes through the X11 grab, which reads the pointer itself.
    pub(crate) fn reads_x11_pointer(&self) -> bool {
        matches!(self.target, Target::X11(_))
    }

    pub(crate) async fn held_keys(&self) -> Vec<String> {
        self.script.lock().await.as_ref().map(|script| script.held.clone()).unwrap_or_default()
    }

    /// The modifiers the native Wayland script holds, and whether an X11 button release failed.
    pub(crate) async fn validate_text(&self, text: &str) -> Result<(), PlatformError> {
        if text.len() > MAX_TEXT_BYTES || text.contains('\0') {
            return Err(input_error("pf literal text exceeds its size limit or contains NUL"));
        }
        if !self.held_keys().await.is_empty() {
            script::validate_text(text)?;
        }
        Ok(())
    }

    pub(crate) async fn held_input(&self) -> (Vec<enigo::Key>, bool) {
        let modifiers = self.script.lock().await.as_ref().map_or_else(Vec::new, |script| {
            script
                .held
                .iter()
                .filter_map(|key| match key.as_str() {
                    "ctrl" => Some(enigo::Key::Control),
                    "shift" => Some(enigo::Key::Shift),
                    "alt" => Some(enigo::Key::Alt),
                    "super" => Some(enigo::Key::Meta),
                    _ => None,
                })
                .collect()
        });
        (modifiers, self.pending_x11_button.lock().unwrap_or_else(|e| e.into_inner()).is_some())
    }

    fn cancel_epoch(&self) -> u64 {
        self.x11_state.lock().unwrap_or_else(|e| e.into_inner()).cancel_epoch
    }

    async fn wait_for_cancel_epoch(&self, start_epoch: u64) {
        loop {
            let notified = self.cancel_notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if self.cancel_epoch() != start_epoch {
                return;
            }
            notified.await;
        }
    }

    fn signal_x11_inflight_cancel(&self) {
        if let Some(worker) = self.x11_state.lock().unwrap_or_else(|e| e.into_inner()).inflight.as_ref()
            && let Some(cancelled) = &worker.cancelled
        {
            cancelled.store(true, Ordering::SeqCst);
        }
    }

    async fn settle_x11_inflight(&self, timeout: Duration) -> Result<(), PlatformError> {
        let deadline = Instant::now() + timeout;
        loop {
            let worker = self.x11_state.lock().unwrap_or_else(|e| e.into_inner()).inflight.clone();
            let Some(worker) = worker else {
                return Ok(());
            };
            if let Some(cancelled) = &worker.cancelled {
                cancelled.store(true, Ordering::SeqCst);
            }
            let notified = worker.done.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if worker.finished.load(Ordering::Acquire) {
                let mut state = self.x11_state.lock().unwrap_or_else(|e| e.into_inner());
                if state.inflight.as_ref().is_some_and(|w| Arc::ptr_eq(&w.finished, &worker.finished)) {
                    state.inflight = None;
                }
                return Ok(());
            }
            let Some(remaining) = deadline.checked_duration_since(Instant::now()) else {
                return Err(input_error("in-flight X11 pointer worker did not settle before cleanup"));
            };
            if tokio::time::timeout(remaining, notified).await.is_err() {
                if worker.finished.load(Ordering::Acquire) {
                    continue;
                }
                return Err(input_error("in-flight X11 pointer worker did not settle before cleanup"));
            }
        }
    }

    async fn release_pending_x11_button(&self) -> Result<(), PlatformError> {
        self.settle_x11_inflight(CLEANUP_TIMEOUT).await?;
        let button = *self.pending_x11_button.lock().unwrap_or_else(|e| e.into_inner());
        let Some(button) = button else {
            return Ok(());
        };
        let Target::X11(display) = &self.target else {
            return Ok(());
        };
        let display = display.to_str().ok_or_else(|| input_error("X11 DISPLAY is not valid UTF-8"))?.to_owned();
        let release = Arc::clone(&self.x11_release);
        let finished = Arc::new(AtomicBool::new(false));
        let done = Arc::new(Notify::new());
        {
            let mut state = self.x11_state.lock().unwrap_or_else(|e| e.into_inner());
            state.inflight =
                Some(InflightX11Worker { cancelled: None, finished: Arc::clone(&finished), done: Arc::clone(&done) });
        }
        let worker_state = Arc::clone(&self.x11_state);
        let worker_pending_button = Arc::clone(&self.pending_x11_button);
        let task = tokio::task::spawn_blocking(move || {
            let _guard = X11WorkerGuard { state: worker_state, finished, done };
            let outcome = release(display, button);
            if outcome.is_ok() {
                let mut pending = worker_pending_button.lock().unwrap_or_else(|e| e.into_inner());
                if *pending == Some(button) {
                    *pending = None;
                }
            }
            outcome
        });
        match tokio::time::timeout(CLEANUP_TIMEOUT, task).await {
            Ok(Ok(Ok(()))) => Ok(()),
            Ok(Ok(Err(err))) => {
                Err(input_error(format!("could not release previously held X11 mouse button {button}: {err}")))
            }
            Ok(Err(_)) => Err(input_error(format!("X11 release task for mouse button {button} did not complete"))),
            Err(_) => Err(input_error(format!("timed out releasing previously held X11 mouse button {button}"))),
        }
    }

    pub(crate) async fn cancel(&self) -> Result<(), PlatformError> {
        // Bump cancel_epoch and signal any in-flight X11 dispatch atomically under `x11_state`
        // before acquiring `self.script` so no dispatch can register or start after cancellation.
        {
            let mut state = self.x11_state.lock().unwrap_or_else(|e| e.into_inner());
            state.cancel_epoch = state.cancel_epoch.wrapping_add(1);
            if let Some(worker) = state.inflight.as_ref()
                && let Some(cancelled) = &worker.cancelled
            {
                cancelled.store(true, Ordering::SeqCst);
            }
        }
        self.cancel_notify.notify_waiters();
        let mut state = self.script.lock().await;
        if let Some(script) = state.take() {
            script.close().await?;
        }
        self.release_pending_x11_button().await
    }

    async fn execute_ordered(
        &self,
        display: &DisplayInfo,
        cmd: &CommandBody,
        held: &mut Option<Script>,
        script_cancel: script::Cancellation<'_>,
        still_guarded: &(dyn Fn() -> bool + Sync),
    ) -> Result<(), PlatformError> {
        let (cancellation, start_epoch) = (script_cancel.signal, script_cancel.start_epoch);
        let guarded = || {
            if still_guarded() {
                Ok(())
            } else {
                Err(input_error(
                    "refused input that could type a signal key into opendyv's own terminal, since its signal keys \
                     came back on before the input was sent",
                ))
            }
        };
        if cmd.absolute == Some(true) && cmd.relative == Some(true) {
            return Err(input_error("absolute and relative input coordinates are mutually exclusive"));
        }
        if cmd.kind == CommandKind::Release {
            if cmd.key.is_some() || cmd.button.is_some() {
                return Err(input_error("release takes no operands and releases all held keys"));
            }
            if let Some(script) = held {
                while !script.held.is_empty() {
                    script.command(Record::Up, script_cancel).await?;
                }
            }
        }
        if matches!(self.target, Target::X11(_)) {
            tokio::select! {
                biased;
                _ = wait_for_command_cancellation(cancellation) => {
                    self.signal_x11_inflight_cancel();
                    return Err(input_error("pf command cancelled"));
                }
                _ = self.wait_for_cancel_epoch(start_epoch) => {
                    return Err(input_error("pf command cancelled"));
                }
                res = self.release_pending_x11_button() => res?,
            }
        }
        if cmd.kind == CommandKind::Release {
            return Ok(());
        }
        let modern = *self
            .modern
            .get_or_try_init(|| async {
                let version = self.run(Invocation::new(&["version"]), true, cancellation, start_epoch).await?;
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
            native_display = self.scoped_display(display, "wayland", cancellation, start_epoch).await?;
            if held.is_none() {
                // Keep the native seat devices alive between commands. On a
                // Sway seat without other devices, tearing the last device
                // down between one-shots can drop clicks during reacquisition.
                let process = self.process(&Invocation::new(script::ARGS).args)?;
                let script = self.if_active(cancellation, start_epoch, || Script::spawn(process))?;
                held.insert(script).command(Record::Info, script_cancel).await?;
            }
            &native_display
        } else {
            display
        };
        if cmd.kind == CommandKind::Hold {
            if !wayland {
                return Err(input_error("Perfuncted cannot guarantee release of X11 holds after disconnect"));
            }
            let script = held.as_mut().expect("native Wayland script initialized");
            return Self::hold(display, cmd, script, script_cancel, &guarded).await;
        }
        if let Some(script) = held {
            script.command(Record::Info, script_cancel).await?;
        }
        if !wayland
            && matches!(cmd.kind, CommandKind::Move | CommandKind::Click | CommandKind::Drag | CommandKind::Scroll)
        {
            if let Some(request) = plan_x11_pointer(display, cmd, modern)? {
                script_cancel.approval.map_or(Ok(()), Approval::confirm)?;
                let check = script_cancel.approval.map(Approval::grab_check);
                self.dispatch_x11_pointer(display, request, check, cancellation, start_epoch).await?;
            }
            return Ok(());
        }
        if cmd.kind == CommandKind::Move && cmd.relative == Some(true) {
            let (dx, dy) = coordinates(cmd)?;
            let (dx, dy) = (delta(dx)?, delta(dy)?);
            if dx.unsigned_abs() >= display.width || dy.unsigned_abs() >= display.height {
                return Err(input_error("relative offset exceeds the selected Wayland output"));
            }
            let mut call = Invocation::new(&["move", "--verify=false"]);
            call.coordinates("--dx", "--dy", dx, dy);
            self.check_display(display, script_cancel).await?;
            self.run(call, false, cancellation, start_epoch).await?;
        } else {
            let window_rules = script_cancel.approval.is_some_and(Approval::window_rules);
            if window_rules && wayland && cmd.kind == CommandKind::Drag {
                return Err(input_error(
                    "Perfuncted Wayland drags are unavailable while a window rule is active, since pf sends the \
                     whole drag in one call that cannot be checked between its events",
                ));
            }
            if window_rules
                && cmd.kind == CommandKind::Hotkey
                && cmd.name.as_deref().or(cmd.key.as_deref()).is_some_and(|keys| keys.contains('+'))
            {
                return Err(input_error(
                    "Perfuncted hotkeys with modifiers are unavailable while a window rule is active, since pf \
                     sends the whole chord in one call that cannot be checked between its keys",
                ));
            }
            let invocations = plan(display, cmd, modern, if window_rules { 1 } else { TEXT_CHUNK_GRAPHEMES })?;
            if held.as_ref().is_some_and(|script| !script.held.is_empty()) && cmd.kind == CommandKind::Text {
                script::validate_text(cmd.text.as_deref().unwrap_or_default())?;
            }
            for (index, invocation) in invocations.into_iter().enumerate() {
                if wayland && index > 0 {
                    self.scoped_display(display, "wayland", cancellation, start_epoch).await?;
                }
                self.check_display(display, script_cancel).await?;
                guarded()?;
                match (held.as_mut().filter(|script| !script.held.is_empty()), invocation.args[0].as_str()) {
                    (Some(script), "key") => {
                        let keys = &invocation.args[2];
                        script.command(Record::Input(&format!("key \"{keys}\"")), script_cancel).await?;
                    }
                    (Some(script), "type") => {
                        let line = script::text_command(invocation.stdin.as_deref().unwrap_or_default())?;
                        script.command(Record::Input(&line), script_cancel).await?;
                    }
                    _ => {
                        self.run(invocation, false, cancellation, start_epoch).await?;
                    }
                }
            }
        }
        if let Some(script) = held {
            script.command(Record::Info, script_cancel).await?;
        }
        Ok(())
    }

    async fn check_display(
        &self,
        display: &DisplayInfo,
        cancellation: script::Cancellation<'_>,
    ) -> Result<(), PlatformError> {
        let discover = Arc::clone(&self.discover);
        let space = match self.target {
            Target::X11(_) => crate::DisplayCoordinateSpace::Physical,
            Target::Wayland(..) => crate::DisplayCoordinateSpace::Logical,
        };
        tokio::select! {
            biased;
            _ = wait_for_command_cancellation(cancellation.signal) => Err(input_error("pf command cancelled")),
            _ = self.wait_for_cancel_epoch(cancellation.start_epoch) => Err(input_error("pf command cancelled")),
            result = tokio::task::spawn_blocking(move || discover()) => {
                result.map_err(|_| input_error("pf display discovery did not complete"))??
                    .check_input_display(display, crate::InputBackendKind::LinuxPerfuncted, space)
            }
        }?;
        cancellation.approval.map_or(Ok(()), Approval::confirm)
    }

    async fn hold(
        display: &DisplayInfo,
        cmd: &CommandBody,
        script: &mut Script,
        cancellation: script::Cancellation<'_>,
        guarded: &(dyn Fn() -> Result<(), PlatformError> + Sync),
    ) -> Result<(), PlatformError> {
        let name = cmd.key.as_deref().unwrap_or_default();
        if cmd.button.is_some() || mouse_button(Some(name.trim())).is_ok() {
            return Err(input_error("Perfuncted does not support mouse button holds; use an atomic drag"));
        }
        let key = key_name(name)?;
        script.command(Record::Info, cancellation).await?;
        if script.held.contains(&key) {
            return Err(input_error("key is already held by the Perfuncted session"));
        }
        cancellation.session.check_display(display, cancellation).await?;
        guarded()?;
        script.command(Record::Down(key), cancellation).await
    }

    async fn scoped_display(
        &self,
        selected: &DisplayInfo,
        backend: &str,
        cancellation: CommandCancellation<'_>,
        start_epoch: u64,
    ) -> Result<DisplayInfo, PlatformError> {
        let info = self.run(Invocation::new(&["output", "list", "--json"]), true, cancellation, start_epoch).await?;
        let output = scoped_output(&info, selected, backend)?;
        if backend == "wayland" && self.selected_output.get_or_init(|| output.clone()) != &output {
            return Err(input_error("Perfuncted Wayland output changed during the input session"));
        }
        let mut display = selected.clone();
        display.width = output.geometry.w;
        display.height = output.geometry.h;
        Ok(display)
    }

    async fn dispatch_x11_pointer(
        &self,
        selected: &DisplayInfo,
        request: X11PointerRequest,
        check: Option<GrabCheck>,
        cancellation: CommandCancellation<'_>,
        start_epoch: u64,
    ) -> Result<(), PlatformError> {
        if cancellation.is_some_and(|signal| *signal.borrow()) || self.cancel_epoch() != start_epoch {
            return Err(input_error("pf command cancelled"));
        }
        self.check_policy()?;
        let Target::X11(display) = &self.target else {
            return Err(input_error("X11 pointer dispatch requires an X11 session"));
        };
        let display = display.to_str().ok_or_else(|| input_error("X11 DISPLAY is not valid UTF-8"))?.to_owned();
        #[cfg(test)]
        if let Some((paused, resume)) = &self.before_x11_register {
            let wait = resume.notified();
            tokio::pin!(wait);
            wait.as_mut().enable();
            paused.notify_one();
            wait.await;
        }
        let dispatch = Arc::clone(&self.x11_pointer);
        let selected = selected.clone();
        let deadline = Instant::now() + request.dispatch_timeout();
        let cancelled = Arc::new(AtomicBool::new(false));
        let finished = Arc::new(AtomicBool::new(false));
        let done = Arc::new(Notify::new());
        {
            let mut state = self.x11_state.lock().unwrap_or_else(|e| e.into_inner());
            if state.cancel_epoch != start_epoch || cancellation.is_some_and(|signal| *signal.borrow()) {
                return Err(input_error("pf command cancelled"));
            }
            state.inflight = Some(InflightX11Worker {
                cancelled: Some(Arc::clone(&cancelled)),
                finished: Arc::clone(&finished),
                done: Arc::clone(&done),
            });
        }
        let mut cancel_guard = CancelOnDrop { cancelled: Arc::clone(&cancelled), armed: true };
        let worker_cancelled = Arc::clone(&cancelled);
        let worker_state = Arc::clone(&self.x11_state);
        let worker_pending_button = Arc::clone(&self.pending_x11_button);
        let mut query = tokio::task::spawn_blocking(move || {
            let _guard = X11WorkerGuard { state: worker_state, finished, done };
            let outcome = dispatch(display, selected, request, deadline, worker_cancelled, check);
            if let Err(X11DispatchError { unreleased_button: Some(button), .. }) = &outcome {
                *worker_pending_button.lock().unwrap_or_else(|e| e.into_inner()) = Some(*button);
            }
            outcome
        });
        let failure = tokio::select! {
            biased;
            _ = wait_for_command_cancellation(cancellation) => "pf command cancelled",
            _ = self.wait_for_cancel_epoch(start_epoch) => "pf command cancelled",
            signal = tokio::signal::ctrl_c() => {
                if signal.is_ok() {
                    "pf command interrupted"
                } else {
                    "could not monitor X11 input for interruption"
                }
            }
            _ = tokio::time::sleep_until(deadline.into()) => "X11 output check timed out",
            result = &mut query => {
                cancel_guard.armed = false;
                let outcome = result.map_err(|_| input_error("X11 output check did not complete"))?;
                return match outcome {
                    Ok(()) => Ok(()),
                    Err(X11DispatchError { error: PlatformError::Input(msg), .. }) => Err(PlatformError::Input(msg)),
                    Err(X11DispatchError { error, .. }) if error.is_privacy_stop() => Err(error),
                    Err(X11DispatchError { error, .. }) => {
                        Err(input_error(format!("could not verify the selected X11 output: {error}")))
                    }
                };
            }
        };
        // A worker that outlives the runner's settle window stays registered until cleanup finishes.
        cancelled.store(true, Ordering::SeqCst);
        cancel_guard.armed = false;
        if let Ok(Ok(Err(X11DispatchError { error, unreleased_button: Some(button) }))) =
            tokio::time::timeout(X11_CANCEL_SETTLE_TIMEOUT, query).await
        {
            return Err(input_error(format!("{failure}; X11 button {button} may still be held: {error}")));
        }
        Err(input_error(failure))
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
        || (backend == "wayland" && output.name != selected.name)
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

pub(crate) fn live_x11_output(
    snapshot: &X11InputSnapshot,
    selected: &DisplayInfo,
    single_output: bool,
) -> Result<(), PlatformError> {
    let layout = &snapshot.layout;
    if !layout.geometry_authoritative || layout.coordinate_space != crate::DisplayCoordinateSpace::Physical {
        return Err(input_error("the current X11 output layout is not authoritative for pointer input"));
    }
    if single_output && (layout.displays.len() != 1 || snapshot.active_outputs != [selected.id]) {
        return Err(input_error("unscoped pointer input requires exactly one output"));
    }
    let Some(live) = layout.bound_output(selected) else {
        return Err(input_error("the selected X11 output is no longer present"));
    };
    if !crate::same_session_display(selected, live) {
        return Err(input_error("the selected X11 output moved or changed since the session started"));
    }
    if single_output && ((live.x, live.y) != (0, 0) || live.scale_factor != 1.0) {
        return Err(input_error("unscoped pointer input requires an unscaled native output at the origin"));
    }
    if snapshot.crtc != Some((live.x, live.y, live.width, live.height)) {
        return Err(input_error("the selected X11 output's active CRTC moved or does not match its RandR monitor"));
    }
    if let Some((root_w, root_h)) = snapshot.root_size {
        let x0 = i64::from(live.x);
        let y0 = i64::from(live.y);
        if x0 < 0
            || y0 < 0
            || x0 + i64::from(live.width) > i64::from(root_w)
            || y0 + i64::from(live.height) > i64::from(root_h)
        {
            return Err(input_error("the selected X11 output extends outside the X11 root window"));
        }
    }
    Ok(())
}

pub(crate) fn validate_x11_pointer_dispatch(
    snapshot: &X11InputSnapshot,
    pointer: Option<(i32, i32)>,
    selected: &DisplayInfo,
    request: X11PointerRequest,
) -> Result<X11VerifiedPointerAction, PlatformError> {
    live_x11_output(snapshot, selected, request.single_output())?;
    let (left, top, right, bottom) = bounds(selected)?;
    match request {
        X11PointerRequest::MoveAbsolute { x, y } => {
            Ok(X11VerifiedPointerAction::Move { x, y, verify_destination: false })
        }
        X11PointerRequest::MoveRelative { dx, dy } => {
            let (px, py) = pointer.ok_or_else(|| input_error("X11 pointer is outside the selected display"))?;
            let (tx, ty) = offset_x11_point(px, py, dx, dy)?;
            if !(left..=right).contains(&tx) || !(top..=bottom).contains(&ty) {
                return Err(input_error("relative pointer destination is outside the selected display"));
            }
            Ok(X11VerifiedPointerAction::Move { x: tx as i16, y: ty as i16, verify_destination: true })
        }
        X11PointerRequest::ClickAt { x, y, button, repeat } => Ok(X11VerifiedPointerAction::Click {
            position: Some((x, y)),
            bounds: (left, top, right, bottom),
            button,
            repeat,
        }),
        X11PointerRequest::ClickInPlace { button, repeat } => {
            let (px, py) = pointer.ok_or_else(|| input_error("X11 pointer is outside the selected display"))?;
            if !(left..=right).contains(&px) || !(top..=bottom).contains(&py) {
                return Err(input_error("X11 pointer is outside the selected display"));
            }
            Ok(X11VerifiedPointerAction::Click { position: None, bounds: (left, top, right, bottom), button, repeat })
        }
        X11PointerRequest::Drag { from_x, from_y, to_x, to_y, button } => {
            Ok(X11VerifiedPointerAction::Drag { from_x, from_y, to_x, to_y, button })
        }
        X11PointerRequest::Scroll { dy, dx } => {
            let (px, py) = pointer.ok_or_else(|| input_error("X11 pointer is outside the selected display"))?;
            if !(left..=right).contains(&px) || !(top..=bottom).contains(&py) {
                return Err(input_error("X11 pointer is outside the selected display"));
            }
            Ok(X11VerifiedPointerAction::Scroll { bounds: (left, top, right, bottom), dy, dx })
        }
    }
}

/// Runs the privacy check against the windows and pointer read under the grab, then validates
/// the layout read there.
fn verify_x11_pointer(
    snapshot: &X11InputSnapshot,
    pointer: Option<(i32, i32)>,
    selected: &DisplayInfo,
    request: X11PointerRequest,
    check: Option<&GrabCheck>,
) -> Result<X11VerifiedPointerAction, PlatformError> {
    check.map_or(Ok(()), |check| check.check(snapshot.windows.as_ref(), pointer))?;
    validate_x11_pointer_dispatch(snapshot, pointer, selected, request)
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

fn offset_x11_point(x: i32, y: i32, dx: i32, dy: i32) -> Result<(i32, i32), PlatformError> {
    let axis = |value: i32, delta: i32| {
        value
            .checked_add(delta)
            .filter(|&value| (0..=i16::MAX.into()).contains(&value))
            .ok_or_else(|| input_error("relative pointer destination is outside X11 coordinates"))
    };
    Ok((axis(x, dx)?, axis(y, dy)?))
}

#[derive(Clone, Debug, PartialEq, Eq)]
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

fn point_i16(display: &DisplayInfo, x: f64, y: f64) -> Result<(i16, i16), PlatformError> {
    let (x, y) = point(display, x, y)?;
    let x = i16::try_from(x).map_err(|_| input_error("selected display is outside the supported pointer range"))?;
    let y = i16::try_from(y).map_err(|_| input_error("selected display is outside the supported pointer range"))?;
    Ok((x, y))
}

fn click_repeat(action: Option<&str>) -> Result<u8, PlatformError> {
    match action {
        None | Some("single") | Some("click") => Ok(1),
        Some("double") => Ok(2),
        Some("triple") => Ok(3),
        _ => Err(input_error("unsupported click action")),
    }
}

fn mouse_button_number(name: Option<&str>) -> Result<u8, PlatformError> {
    match name.unwrap_or("left").to_ascii_lowercase().as_str() {
        "left" => Ok(1),
        "middle" => Ok(2),
        "right" => Ok(3),
        _ => Err(input_error("unsupported mouse button")),
    }
}

fn mouse_button(name: Option<&str>) -> Result<&'static str, PlatformError> {
    match mouse_button_number(name)? {
        1 => Ok("1"),
        2 => Ok("2"),
        3 => Ok("3"),
        _ => unreachable!(),
    }
}

fn plan_x11_pointer(
    display: &DisplayInfo,
    cmd: &CommandBody,
    modern: bool,
) -> Result<Option<X11PointerRequest>, PlatformError> {
    match cmd.kind {
        CommandKind::Move => {
            if cmd.relative == Some(true) {
                let (dx, dy) = coordinates(cmd)?;
                let (dx, dy) = (delta(dx)?, delta(dy)?);
                bounds(display)?;
                Ok(Some(X11PointerRequest::MoveRelative { dx, dy }))
            } else {
                let (x, y) = coordinates(cmd)?;
                let (x, y) = point_i16(display, x, y)?;
                Ok(Some(X11PointerRequest::MoveAbsolute { x, y }))
            }
        }
        CommandKind::Click => {
            if cmd.relative == Some(true) {
                return Err(input_error("pf click requires absolute coordinates"));
            }
            let repeat = click_repeat(cmd.action.as_deref())?;
            let button = mouse_button_number(cmd.button.as_deref())?;
            if cmd.x.is_some() || cmd.y.is_some() {
                let (x, y) = coordinates(cmd)?;
                let (x, y) = point_i16(display, x, y)?;
                Ok(Some(X11PointerRequest::ClickAt { x, y, button, repeat }))
            } else if !modern {
                Err(input_error("clicking at the current pointer requires pf 2.3.1 or newer"))
            } else {
                bounds(display)?;
                Ok(Some(X11PointerRequest::ClickInPlace { button, repeat }))
            }
        }
        CommandKind::Drag => {
            let button = mouse_button_number(cmd.button.as_deref())?;
            if cmd.relative == Some(true) {
                return Err(input_error("pf drag requires absolute coordinates"));
            }
            if !modern && button != 1 {
                return Err(input_error("middle- and right-button drag require pf 2.3.1 or newer"));
            }
            let from = cmd.from.ok_or_else(|| input_error("pf drag requires a starting point"))?;
            let (tx, ty) = match cmd.to {
                Some(to) => (to.x, to.y),
                None => coordinates(cmd)?,
            };
            let (from_x, from_y) = point_i16(display, from.x, from.y)?;
            let (to_x, to_y) = point_i16(display, tx, ty)?;
            Ok(Some(X11PointerRequest::Drag { from_x, from_y, to_x, to_y, button }))
        }
        CommandKind::Scroll => {
            let dx = delta(cmd.dx.unwrap_or(0.0))?;
            let dy = delta(cmd.dy.unwrap_or(0.0))?;
            if dx.unsigned_abs() > MAX_SCROLL_CLICKS || dy.unsigned_abs() > MAX_SCROLL_CLICKS {
                return Err(input_error("pf scroll exceeds 120 clicks per axis"));
            }
            if dx == 0 && dy == 0 {
                return Ok(None);
            }
            bounds(display)?;
            Ok(Some(X11PointerRequest::Scroll { dy, dx }))
        }
        _ => Ok(None),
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

fn literal(text: &str) -> Invocation {
    let mut call = Invocation::new(&["type", "--stdin"]);
    call.stdin = Some(text.to_owned());
    call
}

fn plan(
    display: &DisplayInfo,
    cmd: &CommandBody,
    modern: bool,
    text_graphemes: usize,
) -> Result<Vec<Invocation>, PlatformError> {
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
            let count = click_repeat(cmd.action.as_deref())?;
            let mut call =
                Invocation::new(&["click", "--button", mouse_button(cmd.button.as_deref())?, "--repeat", "1"]);
            if cmd.x.is_some() || cmd.y.is_some() {
                let (x, y) = coordinates(cmd)?;
                let (x, y) = point(display, x, y)?;
                call.coordinates("--x", "--y", x, y);
            } else if !modern {
                return Err(input_error("clicking at the current pointer requires pf 2.3.1 or newer"));
            }
            return Ok(vec![call; usize::from(count)]);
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
            if text.len() > MAX_TEXT_BYTES || text.contains('\0') {
                return Err(input_error("pf literal text exceeds its size limit or contains NUL"));
            }
            let mut calls = Vec::new();
            let mut start = 0;
            for (end, _) in text.grapheme_indices(true).step_by(text_graphemes.max(1)).skip(1) {
                calls.push(literal(&text[start..end]));
                start = end;
            }
            if start < text.len() {
                calls.push(literal(&text[start..]));
            }
            return Ok(calls);
        }
        CommandKind::Press => {
            let key = cmd.key.as_deref().or(cmd.character.as_deref()).ok_or_else(|| input_error("missing key"))?;
            if key.chars().count() == 1 && !key.chars().any(char::is_control) {
                return Ok(vec![literal(key)]);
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
    use crate::privacy::{
        AppMatch, AppRule, Hotkey, InputGateConfig, NormalizedRect, PolicyEdit, PolicyOrigin, PrivacyMaskProvider,
        PrivacyPolicy, PrivacyPolicyHandle, PrivacyProfile, RegionKind, RegionMask, RuleMode, RuleScope,
    };
    use crate::window_tracking::{
        WindowId, WindowInfo, WindowQuery, WindowRect, WindowSnapshotPublisher, WindowTrackingCapability,
    };
    use crate::{
        DesktopCommandExecutor, DisplayDiscovery, ExecutorConfig, InputBackendKind, InputPrivacy, OverlayState,
        PictureSize, detect_display_server,
    };
    use opendyv_protocol::{CommandExecutionResult, CommandPoint};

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
    fn picture_pixels_keep_the_selected_display_bounds() {
        let display = display();
        let picture = PictureSize { width: 400, height: 300 };
        let (x, y) = display.picture_point(200.0, 150.0, picture);
        assert_eq!(point(&display, x, y).unwrap(), (500, 350));
        let (x, y) = display.picture_point(400.0, 300.0, picture);
        assert_eq!(point(&display, x, y).unwrap(), (899, 649));
        let (x, y) = display.picture_point(401.0, 10.0, picture);
        assert!(point(&display, x, y).is_err());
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
    fn relative_move_requires_valid_x11_root_coordinates_and_signed_deltas() {
        assert_eq!(offset_x11_point(100, 50, -25, 8).unwrap(), (75, 58));
        assert!(offset_x11_point(100, 50, -101, 8).is_err());
        assert!(offset_x11_point(100, 50, i32::MAX, 0).is_err());
        assert!(offset_x11_point(i32::from(i16::MAX), 0, 1, 0).is_err());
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
        assert!(plan(&display(), &cmd, false, TEXT_CHUNK_GRAPHEMES).is_err());
        cmd.x = Some(0.25);
        cmd.y = Some(0.5);
        cmd.action = Some("triple".into());
        cmd.button = Some("right".into());
        let clicks = plan(&display(), &cmd, false, TEXT_CHUNK_GRAPHEMES).unwrap();
        assert_eq!(clicks.len(), 3);
        for click in clicks {
            assert_eq!(click.args, ["click", "--button", "3", "--repeat", "1", "--x", "300", "--y", "350"]);
        }
        cmd = CommandBody::empty(CommandKind::Drag);
        cmd.from = Some(CommandPoint { x: 0.25, y: 0.5 });
        cmd.to = Some(CommandPoint { x: 0.5, y: 0.5 });
        assert_eq!(
            plan(&display(), &cmd, false, TEXT_CHUNK_GRAPHEMES).unwrap()[0].args,
            ["drag", "--x1", "300", "--y1", "350", "--x2", "500", "--y2", "350"]
        );
        cmd.button = Some("right".into());
        assert!(plan(&display(), &cmd, false, TEXT_CHUNK_GRAPHEMES).is_err());
    }

    #[test]
    fn text_stays_out_of_arguments_and_hotkeys_are_parsed() {
        let mut cmd = CommandBody::empty(CommandKind::Text);
        let text = "--help {ctrl+q}\nHi";
        cmd.text = Some(text.into());
        let invocations = plan(&display(), &cmd, false, TEXT_CHUNK_GRAPHEMES).unwrap();
        assert!(invocations.iter().all(|call| call.args == ["type", "--stdin"]));
        assert_eq!(invocations.iter().map(|call| call.stdin.as_deref().unwrap()).collect::<String>(), text);
        cmd.text = Some("a".repeat(MAX_TEXT_BYTES + 1));
        assert!(plan(&display(), &cmd, false, TEXT_CHUNK_GRAPHEMES).is_err());

        cmd = CommandBody::empty(CommandKind::Hotkey);
        cmd.name = Some("Cmd+Shift+A".into());
        assert_eq!(
            plan(&display(), &cmd, false, TEXT_CHUNK_GRAPHEMES).unwrap()[0].args,
            ["key", "--", "{ctrl+shift+a}"]
        );
        cmd.name = Some("ctrl+{a}".into());
        assert!(plan(&display(), &cmd, false, TEXT_CHUNK_GRAPHEMES).is_err());
    }

    #[test]
    fn x11_scroll_deadline_depends_on_total_ticks_across_both_axes() {
        let timeout = |dy, dx| X11PointerRequest::Scroll { dy, dx }.dispatch_timeout();
        assert_eq!(timeout(13, 0), COMMAND_TIMEOUT * 2);
        assert_eq!(timeout(13, 0), timeout(-12, 1));
        assert_eq!(timeout(120, 0), timeout(-60, 60));
        assert_eq!(timeout(120, 0), timeout(0, -120));
        assert_eq!(timeout(120, -1) - timeout(120, 0), Duration::from_millis(250));
        assert_eq!(timeout(-120, 120), Duration::from_secs(62));
    }

    #[test]
    fn signed_scroll_is_bounded_and_stateful_commands_fail() {
        let mut cmd = CommandBody::empty(CommandKind::Scroll);
        cmd.dx = Some(-3.0);
        cmd.dy = Some(2.0);
        let invocations = plan(&display(), &cmd, false, TEXT_CHUNK_GRAPHEMES).unwrap();
        assert_eq!(invocations[0].args, ["scroll", "down", "--clicks", "2"]);
        assert_eq!(invocations[1].args, ["scroll", "left", "--clicks", "3"]);
        cmd.dx = Some(-121.0);
        assert!(plan(&display(), &cmd, false, TEXT_CHUNK_GRAPHEMES).is_err());
        for kind in [CommandKind::Hold, CommandKind::Release] {
            assert!(plan(&display(), &CommandBody::empty(kind), false, TEXT_CHUNK_GRAPHEMES).is_err());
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
        let root_w = layout
            .displays
            .iter()
            .filter_map(|d| u32::try_from(d.x).ok().and_then(|x| x.checked_add(d.width)))
            .max()
            .unwrap_or(1920)
            .max(1920);
        let root_h = layout
            .displays
            .iter()
            .filter_map(|d| u32::try_from(d.y).ok().and_then(|y| y.checked_add(d.height)))
            .max()
            .unwrap_or(1080)
            .max(1080);
        X11InputSnapshot { layout, crtc, active_outputs, root_size: Some((root_w, root_h)), windows: None }
    }

    fn dual_head() -> X11InputSnapshot {
        snapshot(layout(vec![monitor(10, "DP-1", 0, 800, 600), monitor(11, "HDMI-1", 800, 1024, 768)]))
    }

    static NEXT_FAKE_PF_ID: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    const DEFAULT_FAKE_PF_SCRIPT: &str = "#!/bin/sh\nset -eu\ncd \"$(dirname \"$0\")\"\ncase \"$1\" in\n\
                                          version) echo 'pf 2.3.1'; exit 0 ;;\n\
                                          esac\nprintf '%s\\n' \"$*\" >> input\n";

    const WAYLAND_FAKE_PF_SCRIPT: &str = r#"#!/bin/sh
set -eu
cd "$(dirname "$0")"
case "$1" in
  version) echo 'pf 2.3.1' ;;
  output) echo '[{"name":"test","backend":"wayland","available":true,"geometry":{"x":0,"y":0,"w":800,"h":600},"resolution_w":800,"resolution_h":600,"scale":1,"scale_numerator":1,"scale_denominator":1}]' ;;
  run)
    while IFS= read -r line; do
      if test "$line" = info; then
        if test -f skip; then
          rm skip
          touch waiting
          continue
        fi
        echo '{"capabilities":{"input":{"supported":true,"backend":"*input.WlVirtualBackend","operations":["keyboard","pointer","click","scroll","drag"]}}
}'
      else
        printf '%s\n' "$line" >> input
        if test -f pause; then mv pause skip; fi
      fi
    done
    echo closed >> input ;;
  *)
    printf '%s\n' "$*" >> input
    if test "$1" = type; then cat >> text; fi
    if test -f pause; then mv pause waiting; exec sleep 10; fi ;;
esac
"#;

    /// Installs an executable fake `pf` script from a short-lived child process so the test
    /// process never holds a writable descriptor to the target inode across concurrent forks
    /// (which otherwise causes `ETXTBSY` on Linux; rust-lang/rust#114554).
    fn write_executable_script(dir: &Path, target: &Path, script: &str) {
        assert!(!script.contains('\0'), "fake pf script must not contain NUL bytes");
        let seq = NEXT_FAKE_PF_ID.fetch_add(1, Ordering::Relaxed);
        let staged = dir.join(format!("pf.tmp.{seq}"));
        let status = std::process::Command::new("/bin/sh")
            .args(["-c", "set -eu; printf '%s' \"$3\" > \"$1\"; chmod 0700 \"$1\"; mv -f \"$1\" \"$2\"", "sh"])
            .arg(&staged)
            .arg(target)
            .arg(script)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .status()
            .expect("spawn /bin/sh to install fake pf script");
        assert!(status.success(), "installing fake pf script failed with {status}");
    }

    struct FakePf {
        dir: PathBuf,
        layout: Arc<std::sync::Mutex<X11InputSnapshot>>,
        cursor: Arc<std::sync::Mutex<Option<(i32, i32)>>>,
        pointer_actions: Arc<std::sync::Mutex<Vec<X11VerifiedPointerAction>>>,
        backend: Perfuncted,
    }

    impl FakePf {
        fn new(name: &str) -> Self {
            Self::with_script(name, DEFAULT_FAKE_PF_SCRIPT)
        }

        fn with_script(name: &str, script: &str) -> Self {
            let id = NEXT_FAKE_PF_ID.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("opendyv-pf-{}-{id}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir(&dir).unwrap();
            let executable = dir.join("pf");
            write_executable_script(&dir, &executable, script);
            let layout = Arc::new(std::sync::Mutex::new(dual_head()));
            let cursor = Arc::new(std::sync::Mutex::new(Some((810, 10))));
            let pointer_actions = Arc::new(std::sync::Mutex::new(Vec::new()));
            let backend = fake_backend(executable, &layout, &cursor, &pointer_actions, Arc::new(|| {}));
            Self { dir, layout, cursor, pointer_actions, backend }
        }

        fn replace_script(&mut self, script: &str) {
            write_executable_script(&self.dir, &self.backend.executable, script);
            self.backend.executable_id = FileIdentity::read(&self.backend.executable).unwrap();
        }

        /// Another backend driving the same fake `pf`, desktop and pointer.
        fn another_backend(&self) -> Perfuncted {
            self.another_backend_with(Arc::new(|| {}))
        }

        /// Another backend that runs `on_discover` each time it reads the display layout.
        fn another_backend_with(&self, on_discover: Arc<dyn Fn() + Send + Sync>) -> Perfuncted {
            let executable = self.backend.executable.clone();
            fake_backend(executable, &self.layout, &self.cursor, &self.pointer_actions, on_discover)
        }

        fn pf_input(&self) -> Vec<String> {
            std::fs::read_to_string(self.dir.join("input")).unwrap_or_default().lines().map(str::to_owned).collect()
        }

        fn x11_actions(&self) -> Vec<X11VerifiedPointerAction> {
            self.pointer_actions.lock().unwrap().clone()
        }

        async fn run(&self, selected: &DisplayInfo, json: &str) -> Result<Option<String>, PlatformError> {
            self.backend.execute(selected, &serde_json::from_str(json).unwrap(), None).await
        }
    }

    fn fake_backend(
        executable: PathBuf,
        layout: &Arc<std::sync::Mutex<X11InputSnapshot>>,
        cursor: &Arc<std::sync::Mutex<Option<(i32, i32)>>>,
        pointer_actions: &Arc<std::sync::Mutex<Vec<X11VerifiedPointerAction>>>,
        on_discover: Arc<dyn Fn() + Send + Sync>,
    ) -> Perfuncted {
        let live = Arc::clone(layout);
        let live_cursor = Arc::clone(cursor);
        let recorded_actions = Arc::clone(pointer_actions);
        let discovery = Arc::clone(layout);
        Perfuncted {
            discover: Arc::new(move || {
                on_discover();
                Ok(discovery.lock().unwrap().layout.clone())
            }),
            executable_id: FileIdentity::read(&executable).unwrap(),
            executable,
            target: Target::X11(":fake".into()),
            modern: OnceCell::new(),
            selected_output: std::sync::OnceLock::new(),
            script: Mutex::new(None),
            turn: Mutex::new(()),
            x11_pointer: Arc::new(move |display, selected, request, _, cancelled, check| {
                assert_eq!(display, ":fake");
                if cancelled.load(Ordering::Acquire) {
                    return Err(X11DispatchError {
                        error: input_error("pf command cancelled"),
                        unreleased_button: None,
                    });
                }
                let snap = live.lock().unwrap().clone();
                let pointer = if request.needs_pointer() { *live_cursor.lock().unwrap() } else { None };
                let verified = verify_x11_pointer(&snap, pointer, &selected, request, check.as_ref())
                    .map_err(|error| X11DispatchError { error, unreleased_button: None })?;
                if cancelled.load(Ordering::Acquire) {
                    return Err(X11DispatchError {
                        error: input_error("pf command cancelled"),
                        unreleased_button: None,
                    });
                }
                match verified {
                    X11VerifiedPointerAction::Move { x, y, .. } => {
                        *live_cursor.lock().unwrap() = Some((i32::from(x), i32::from(y)));
                    }
                    X11VerifiedPointerAction::Click { position: Some((x, y)), .. } => {
                        *live_cursor.lock().unwrap() = Some((i32::from(x), i32::from(y)));
                    }
                    X11VerifiedPointerAction::Drag { to_x, to_y, .. } => {
                        *live_cursor.lock().unwrap() = Some((i32::from(to_x), i32::from(to_y)));
                    }
                    X11VerifiedPointerAction::Click { position: None, .. }
                    | X11VerifiedPointerAction::Scroll { .. } => {}
                }
                recorded_actions.lock().unwrap().push(verified);
                Ok(())
            }),
            x11_release: Arc::new(|_, _| Ok(())),
            x11_state: Arc::new(std::sync::Mutex::new(X11WorkerState::default())),
            pending_x11_button: Arc::new(std::sync::Mutex::new(None)),
            cancel_notify: Notify::new(),
            before_x11_register: None,
            uinput: c"/nonexistent/opendyv-test-uinput",
        }
    }

    impl Drop for FakePf {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn gated(exec: &DesktopCommandExecutor, json: &str) -> CommandExecutionResult {
        exec.execute("pf", &serde_json::from_str(json).unwrap()).await
    }

    fn provider(policy: PrivacyPolicy) -> Arc<PrivacyMaskProvider> {
        Arc::new(PrivacyMaskProvider::new(PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap()))
    }

    fn gated_config(provider: &Arc<PrivacyMaskProvider>, display: DisplayInfo) -> ExecutorConfig {
        let privacy = InputPrivacy {
            provider: Arc::clone(provider),
            max_snapshot_age: Duration::from_secs(5),
            settle: Duration::ZERO,
        };
        ExecutorConfig {
            dry_run: false,
            display,
            ghost: None,
            force_backend: Some(InputBackendKind::LinuxPerfuncted),
            privacy: Some(privacy),
        }
    }

    #[tokio::test]
    async fn a_command_waits_for_the_one_before_it_and_a_cancel_meanwhile_stops_it() {
        let pf = FakePf::new("turn");
        let backend = &pf.another_backend();
        let first = backend.turn().await.unwrap();
        let (waiting, ()) = tokio::join!(async { backend.turn().await.map(drop) }, async move {
            tokio::task::yield_now().await;
            backend.cancel().await.unwrap();
            drop(first);
        });
        assert!(waiting.is_err());
        assert!(backend.turn().await.is_ok());
    }

    #[tokio::test]
    async fn perfuncted_checks_the_gate_again_right_before_it_sends_input() {
        let pf = FakePf::new("recheck");
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let provider = provider(PrivacyPolicy::default());
        let curtain = Arc::clone(&provider);
        let backend = pf.another_backend_with(Arc::new(move || {
            curtain.policy().update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
        }));
        let exec = DesktopCommandExecutor::with_perfuncted(gated_config(&provider, selected), backend);
        let result = gated(&exec, r#"{"type":"text","text":"Hi"}"#).await;
        assert_eq!(result.error.as_deref(), Some("blocked_by_privacy_policy:curtain_active"));
        assert!(pf.pf_input().is_empty(), "{:?}", pf.pf_input());
        assert!(pf.x11_actions().is_empty(), "{:?}", pf.x11_actions());
    }

    #[tokio::test]
    async fn the_privacy_gate_refuses_perfuncted_input_before_pf_or_the_x11_pointer_runs() {
        let pf = FakePf::new("gated");
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let band = RegionMask {
            id: "band".into(),
            label: "Payroll".into(),
            kind: RegionKind::Exclude,
            display: None,
            rect: NormalizedRect::new(0.5, 0.0, 0.5, 1.0).unwrap(),
            enabled: true,
            scope: RuleScope::Persistent,
        };
        let policy = PrivacyPolicy {
            regions: vec![band],
            input_gates: InputGateConfig {
                denied_hotkeys: [Hotkey::parse("ctrl+q").unwrap()].into(),
                ..InputGateConfig::default()
            },
            ..PrivacyPolicy::default()
        };
        let provider = provider(policy);
        let exec = DesktopCommandExecutor::with_perfuncted(gated_config(&provider, selected), pf.another_backend());
        *pf.cursor.lock().unwrap() = Some((1400, 10));
        let refusals = [
            (r#"{"type":"click","x":900,"y":20}"#, "masked_region"),
            (r#"{"type":"drag","from":{"x":10,"y":10},"to":{"x":900,"y":30}}"#, "masked_region"),
            (r#"{"type":"click"}"#, "masked_region"),
            (r#"{"type":"scroll","dy":1}"#, "masked_region"),
            (r#"{"type":"move","x":5,"y":5,"relative":true}"#, "masked_region"),
            (r#"{"type":"hotkey","name":"ctrl+q"}"#, "denied_hotkey"),
        ];
        for (json, code) in refusals {
            let result = gated(&exec, json).await;
            assert_eq!(result.error, Some(format!("blocked_by_privacy_policy:{code}")), "{json}");
        }
        assert!(pf.x11_actions().is_empty(), "{:?}", pf.x11_actions());
        assert!(pf.pf_input().is_empty(), "{:?}", pf.pf_input());
        assert!(gated(&exec, r#"{"type":"click","x":10,"y":20}"#).await.ok);
        assert_eq!(pf.x11_actions().len(), 1);
        provider.policy().update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
        for json in [r#"{"type":"text","text":"Hi"}"#, r#"{"type":"click","x":10,"y":20}"#] {
            let result = gated(&exec, json).await;
            assert_eq!(result.error.as_deref(), Some("blocked_by_privacy_policy:curtain_active"), "{json}");
        }
        assert_eq!(pf.x11_actions().len(), 1);
        assert!(pf.pf_input().is_empty(), "{:?}", pf.pf_input());
    }

    #[tokio::test]
    async fn x11_pointer_input_is_checked_against_the_windows_read_under_the_grab() {
        let pf = FakePf::new("grab-windows");
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let vault = window(1, "org.example.Vault", (1300, 0, 400, 300), false);
        let editor = window(2, "org.example.Editor", (800, 0, 400, 700), true);
        let (provider, windows) = denying_vault();
        let show = || windows.publish_query(query(vec![editor.clone()]));
        pf.layout.lock().unwrap().windows = Some(Ok(query(vec![editor.clone(), vault])));
        *pf.cursor.lock().unwrap() = Some((1400, 10));
        let exec = DesktopCommandExecutor::with_perfuncted(gated_config(&provider, selected), pf.another_backend());
        for json in [r#"{"type":"click","x":600,"y":20}"#, r#"{"type":"move","x":-500,"y":0,"relative":true}"#] {
            show();
            let result = gated(&exec, json).await;
            assert_eq!(result.error.as_deref(), Some("blocked_by_privacy_policy:denied_app"), "{json}");
        }
        assert!(pf.x11_actions().is_empty(), "{:?}", pf.x11_actions());
        show();
        assert!(gated(&exec, r#"{"type":"click","x":100,"y":20}"#).await.ok);
        assert_eq!(pf.x11_actions().len(), 1);
    }

    #[tokio::test]
    async fn chords_and_wayland_drags_are_refused_while_a_window_rule_is_active() {
        let (pf, _socket) = FakePf::wayland("gated-drag");
        let selected = monitor(1, "test", 0, 800, 600);
        let (provider, windows) = denying_vault();
        let show = || windows.publish_query(query(vec![window(2, "org.example.Editor", (0, 0, 800, 600), true)]));
        show();
        let mut backend = pf.another_backend();
        let socket = pf.dir.join("wayland");
        backend.target = Target::Wayland(socket.clone(), socket_identity(&socket).unwrap());
        let exec = DesktopCommandExecutor::with_perfuncted(gated_config(&provider, selected), backend);
        let dragged = gated(&exec, r#"{"type":"drag","from":{"x":10,"y":10},"to":{"x":100,"y":10}}"#).await;
        assert!(
            dragged.error.as_deref().is_some_and(|error| error.contains("Perfuncted Wayland drags")),
            "{dragged:?}"
        );
        show();
        let chord = gated(&exec, r#"{"type":"hotkey","name":"ctrl+c"}"#).await;
        assert!(chord.error.as_deref().is_some_and(|error| error.contains("Perfuncted hotkeys")), "{chord:?}");
        show();
        assert!(gated(&exec, r#"{"type":"click","x":10,"y":10}"#).await.ok);
        show();
        assert!(gated(&exec, r#"{"type":"hotkey","name":"enter"}"#).await.ok);
        assert!(
            pf.pf_input().iter().all(|line| !line.starts_with("drag") && !line.contains("ctrl")),
            "{:?}",
            pf.pf_input()
        );
    }

    fn window(id: u64, app: &str, (x, y, width, height): (i32, i32, u32, u32), is_focused: bool) -> WindowInfo {
        WindowInfo {
            id: WindowId(id),
            app_id: Some(app.into()),
            bounds: WindowRect::new(x, y, width, height),
            z_index: id as u32,
            is_visible: true,
            is_focused,
            ..WindowInfo::default()
        }
    }

    fn query(windows: Vec<WindowInfo>) -> WindowQuery {
        WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows,
            shown_workspaces: Vec::new(),
            focus_known: true,
            popups_known: true,
        }
    }

    /// A provider that denies the vault app, with the publisher it reads windows from.
    fn denying_vault() -> (Arc<PrivacyMaskProvider>, WindowSnapshotPublisher) {
        let deny = AppRule {
            enabled: true,
            id: "vault".into(),
            label: "Vault".into(),
            mode: RuleMode::Deny,
            matcher: AppMatch { app_id: Some("org.example.Vault".into()), ..AppMatch::default() },
            scope: RuleScope::Persistent,
        };
        let windows = WindowSnapshotPublisher::new();
        let policy = PrivacyPolicy { app_rules: vec![deny], ..PrivacyPolicy::default() };
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
        (Arc::new(PrivacyMaskProvider::new(handle).with_windows(windows.clone())), windows)
    }

    const POINTER_GESTURES: [&str; 4] = [
        r#"{"type":"move","x":5,"y":5}"#,
        r#"{"type":"move","x":5,"y":5,"relative":true}"#,
        r#"{"type":"click","x":10,"y":20,"button":"right"}"#,
        r#"{"type":"drag","from":{"x":10,"y":10},"to":{"x":20,"y":30}}"#,
    ];

    #[tokio::test]
    async fn keys_stay_unsent_once_the_terminal_signal_keys_came_back_on() {
        let pf = FakePf::new("guarded-keys");
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let hotkey = serde_json::from_str(r#"{"type":"hotkey","name":"ctrl+c"}"#).unwrap();
        let err = pf.backend.execute_guarded(&selected, &hotkey, None, &|| false, None).await.unwrap_err();
        assert!(err.to_string().contains("came back on"), "{err}");
        assert!(pf.pf_input().is_empty(), "{:?}", pf.pf_input());
        pf.backend.execute_guarded(&selected, &hotkey, None, &|| true, None).await.unwrap();
        assert_eq!(pf.pf_input(), ["key -- {ctrl+c}"]);
    }

    #[tokio::test]
    async fn x11_gestures_keep_targeting_an_unchanged_secondary_output() {
        let pf = FakePf::new("unchanged");
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        for json in POINTER_GESTURES {
            pf.run(&selected, json).await.unwrap_or_else(|err| panic!("{json}: {err}"));
        }
        assert_eq!(
            pf.x11_actions(),
            [
                X11VerifiedPointerAction::Move { x: 805, y: 5, verify_destination: false },
                X11VerifiedPointerAction::Move { x: 810, y: 10, verify_destination: true },
                X11VerifiedPointerAction::Click {
                    position: Some((810, 20)),
                    bounds: (800, 0, 1823, 767),
                    button: 3,
                    repeat: 1,
                },
                X11VerifiedPointerAction::Drag { from_x: 810, from_y: 10, to_x: 820, to_y: 30, button: 1 },
            ]
        );
        assert!(pf.pf_input().is_empty(), "X11 pointer gestures must not shell out to pf: {:?}", pf.pf_input());
        for json in [r#"{"type":"click"}"#, r#"{"type":"scroll","dy":1}"#] {
            assert!(pf.run(&selected, json).await.is_err(), "{json} used an unscoped pointer");
        }
        assert_eq!(pf.x11_actions().len(), 4);
        pf.run(&selected, r#"{"type":"text","text":"Hi"}"#).await.unwrap();
        pf.run(&selected, r#"{"type":"hotkey","name":"ctrl+a"}"#).await.unwrap();
        assert_eq!(pf.pf_input(), ["type --stdin", "key -- {ctrl+a}"]);
    }

    #[tokio::test]
    async fn x11_gestures_reject_a_moved_missing_or_replaced_output() {
        let pf = FakePf::new("changed");
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let mut unverifiable = dual_head();
        unverifiable.layout.geometry_authoritative = false;
        let fixed_monitor_moved_crtc = X11InputSnapshot { crtc: Some((1920, 0, 1024, 768)), ..dual_head() };
        let inactive_crtc = X11InputSnapshot { crtc: None, ..dual_head() };
        let clipped_root = X11InputSnapshot { root_size: Some((1200, 768)), ..dual_head() };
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
            ("clipped root", clipped_root, "outside the X11 root window"),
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
        assert!(pf.x11_actions().is_empty(), "{:?}", pf.x11_actions());
        assert!(pf.pf_input().is_empty(), "{:?}", pf.pf_input());
    }

    #[tokio::test]
    async fn x11_check_times_out_while_the_layout_query_is_stalled() {
        let mut pf = FakePf::new("stalled");
        pf.backend.modern.set(true).unwrap();
        let (release, stalled) = std::sync::mpsc::channel::<()>();
        let stalled = std::sync::Mutex::new(stalled);
        let saw_cancelled = Arc::new(AtomicBool::new(false));
        let saw_cancelled_worker = Arc::clone(&saw_cancelled);
        let recorded = Arc::clone(&pf.pointer_actions);
        pf.backend.x11_pointer = Arc::new(move |_, _, _, _, cancelled, _| {
            let _ = stalled.lock().unwrap().recv_timeout(X11_LAYOUT_TIMEOUT * 5);
            if cancelled.load(Ordering::Acquire) {
                saw_cancelled_worker.store(true, Ordering::SeqCst);
                return Err(X11DispatchError { error: input_error("pf command cancelled"), unreleased_button: None });
            }
            recorded.lock().unwrap().push(X11VerifiedPointerAction::Move { x: 0, y: 0, verify_destination: false });
            Ok(())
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
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(saw_cancelled.load(Ordering::Acquire), "timed-out worker must observe cancellation");
        assert!(pf.x11_actions().is_empty(), "{:?}", pf.x11_actions());
    }

    #[tokio::test]
    async fn x11_dispatch_cancellation_prevents_pointer_injection() {
        let mut pf = FakePf::new("cancel");
        pf.backend.modern.set(true).unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let entered_tx = std::sync::Mutex::new(Some(entered_tx));
        let release_rx = std::sync::Mutex::new(release_rx);
        let recorded = Arc::clone(&pf.pointer_actions);
        pf.backend.x11_pointer = Arc::new(move |_, _, _, _, cancelled, _| {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = release_rx.lock().unwrap().recv_timeout(X11_LAYOUT_TIMEOUT);
            if cancelled.load(Ordering::Acquire) {
                return Err(X11DispatchError { error: input_error("pf command cancelled"), unreleased_button: None });
            }
            recorded.lock().unwrap().push(X11VerifiedPointerAction::Move { x: 0, y: 0, verify_destination: false });
            Ok(())
        });
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let cmd: CommandBody = serde_json::from_str(POINTER_GESTURES[2]).unwrap();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let exec = pf.backend.execute(&selected, &cmd, Some(&cancel_rx));
        let canceller = async {
            tokio::task::spawn_blocking(move || {
                entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            })
            .await
            .unwrap();
            let _ = cancel_tx.send(true);
        };
        let (result, ()) = tokio::join!(exec, canceller);
        drop(release_tx);
        let err = result.unwrap_err();
        assert!(err.to_string().contains("cancelled"), "{err}");
        pf.backend.execute(&selected, &cmd, None).await.unwrap();
        assert_eq!(pf.x11_actions(), [X11VerifiedPointerAction::Move { x: 0, y: 0, verify_destination: false }]);
    }

    #[tokio::test]
    async fn x11_current_pointer_enforces_single_origin_output_for_both_scroll_axes() {
        let pf = FakePf::new("single");
        let selected = monitor(10, "DP-1", 0, 800, 600);
        *pf.cursor.lock().unwrap() = Some((10, 10));
        let crtc = Some((0, 0, 800, 600));
        let single = X11InputSnapshot { crtc, ..snapshot(layout(vec![selected.clone()])) };
        *pf.layout.lock().unwrap() = single.clone();

        let scroll = r#"{"type":"scroll","dy":1}"#;
        pf.run(&selected, scroll).await.unwrap();
        pf.run(&selected, r#"{"type":"scroll","dx":-2,"dy":1}"#).await.unwrap();
        pf.run(&selected, r#"{"type":"click","button":"middle","action":"double"}"#).await.unwrap();
        assert_eq!(
            pf.x11_actions(),
            [
                X11VerifiedPointerAction::Scroll { bounds: (0, 0, 799, 599), dy: 1, dx: 0 },
                X11VerifiedPointerAction::Scroll { bounds: (0, 0, 799, 599), dy: 1, dx: -2 },
                X11VerifiedPointerAction::Click { position: None, bounds: (0, 0, 799, 599), button: 2, repeat: 2 },
            ]
        );

        *pf.cursor.lock().unwrap() = Some((900, 10));
        for json in [scroll, r#"{"type":"click"}"#] {
            let Err(err) = pf.run(&selected, json).await else {
                panic!("{json} ran while pointer was outside selected display");
            };
            assert!(err.to_string().contains("outside the selected display"), "{json}: {err}");
        }
        *pf.cursor.lock().unwrap() = Some((10, 10));

        let shifted = monitor(10, "DP-1", 100, 800, 600);
        *pf.layout.lock().unwrap() =
            X11InputSnapshot { crtc: Some((100, 0, 800, 600)), ..snapshot(layout(vec![shifted.clone()])) };
        *pf.cursor.lock().unwrap() = Some((150, 10));
        for json in [scroll, r#"{"type":"click"}"#] {
            let Err(err) = pf.run(&shifted, json).await else {
                panic!("{json} ran on a non-origin output");
            };
            assert!(err.to_string().contains("at the origin"), "{json}: {err}");
        }
        *pf.cursor.lock().unwrap() = Some((10, 10));

        let mirrored = X11InputSnapshot { active_outputs: vec![10, 12], ..single.clone() };
        for live in [X11InputSnapshot { crtc, ..dual_head() }, mirrored] {
            *pf.layout.lock().unwrap() = live;
            for json in [scroll, r#"{"type":"click"}"#, r#"{"type":"scroll","dx":1,"dy":1}"#] {
                let Err(err) = pf.run(&selected, json).await else {
                    panic!("{json} ran with a second output present");
                };
                assert!(err.to_string().contains("exactly one output"), "{json}: {err}");
            }
        }
        assert_eq!(pf.x11_actions().len(), 3);
    }

    #[tokio::test]
    async fn x11_unreleased_button_is_tracked_surfaced_and_retried_before_next_input() {
        let mut pf = FakePf::new("unreleased");
        pf.backend.modern.set(true).unwrap();
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let dispatch_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dispatch_calls_worker = Arc::clone(&dispatch_calls);
        pf.backend.x11_pointer = Arc::new(move |_, _, _, _, _, _| {
            let n = dispatch_calls_worker.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                return Err(X11DispatchError {
                    error: input_error("X11 XTest sync failed; failed to confirm release of X11 button 1"),
                    unreleased_button: Some(1),
                });
            }
            Ok(())
        });

        let release_attempts = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let release_should_fail = Arc::new(AtomicBool::new(true));
        let attempts_cb = Arc::clone(&release_attempts);
        let fail_cb = Arc::clone(&release_should_fail);
        pf.backend.x11_release = Arc::new(move |_, button| {
            attempts_cb.lock().unwrap().push(button);
            if fail_cb.load(Ordering::Acquire) {
                return Err(input_error("fallback X11 connection refused"));
            }
            Ok(())
        });

        let err = pf.run(&selected, POINTER_GESTURES[2]).await.unwrap_err();
        assert!(err.to_string().contains("failed to confirm release of X11 button 1"), "{err}");

        let err = pf.backend.cancel().await.unwrap_err();
        assert!(err.to_string().contains("mouse button 1"), "{err}");
        let err = pf.run(&selected, POINTER_GESTURES[0]).await.unwrap_err();
        assert!(err.to_string().contains("mouse button 1"), "{err}");
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 1, "must not start a new pointer command while button held");

        let text = r#"{"type":"text","text":"ok"}"#;
        assert!(pf.run(&selected, text).await.unwrap_err().to_string().contains("mouse button 1"));
        assert!(pf.pf_input().is_empty());
        release_should_fail.store(false, Ordering::Release);
        pf.run(&selected, text).await.unwrap();
        assert_eq!(pf.pf_input(), ["type --stdin"]);
        pf.backend.cancel().await.unwrap();
        assert_eq!(*release_attempts.lock().unwrap(), [1, 1, 1, 1]);
        pf.run(&selected, POINTER_GESTURES[0]).await.unwrap();
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn x11_cancel_waits_for_slow_dropped_worker_to_settle_before_returning() {
        let mut pf = FakePf::new("settle");
        pf.backend.modern.set(true).unwrap();
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_tx = std::sync::Mutex::new(Some(entered_tx));
        let worker_done = Arc::new(AtomicBool::new(false));
        let worker_done_cb = Arc::clone(&worker_done);
        pf.backend.x11_pointer = Arc::new(move |_, _, _, _, cancelled, _| {
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            while !cancelled.load(Ordering::Acquire) {
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(120));
            worker_done_cb.store(true, Ordering::Release);
            Err(X11DispatchError { error: input_error("pf command cancelled"), unreleased_button: None })
        });

        let cmd: CommandBody = serde_json::from_str(POINTER_GESTURES[2]).unwrap();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        {
            let exec = pf.backend.execute(&selected, &cmd, Some(&cancel_rx));
            tokio::pin!(exec);
            tokio::select! {
                _ = &mut exec => panic!("expected slow worker to stay running past short drop window"),
                _ = async {
                    entered_rx.await.unwrap();
                    let _ = cancel_tx.send(true);
                    tokio::time::sleep(Duration::from_millis(20)).await;
                } => {}
            }
        }
        assert!(!worker_done.load(Ordering::Acquire), "worker should still be settling when future is dropped");

        pf.backend.cancel().await.unwrap();
        assert!(worker_done.load(Ordering::Acquire), "cancel() returned before old X11 worker settled");
    }

    #[tokio::test]
    async fn x11_dropped_release_retry_stays_tracked_and_prevents_overlapping_release() {
        let mut pf = FakePf::new("retry-track");
        pf.backend.modern.set(true).unwrap();
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        *pf.backend.pending_x11_button.lock().unwrap() = Some(1);

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_tx = std::sync::Mutex::new(Some(entered_tx));
        let (unblock_tx, unblock_rx) = std::sync::mpsc::channel::<()>();
        let unblock_rx = std::sync::Mutex::new(unblock_rx);
        let release_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let release_done = Arc::new(AtomicBool::new(false));
        let release_calls_cb = Arc::clone(&release_calls);
        let release_done_cb = Arc::clone(&release_done);
        pf.backend.x11_release = Arc::new(move |_, button| {
            assert_eq!(button, 1);
            release_calls_cb.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = unblock_rx.lock().unwrap().recv_timeout(Duration::from_secs(2));
            release_done_cb.store(true, Ordering::Release);
            Ok(())
        });

        let cmd: CommandBody = serde_json::from_str(POINTER_GESTURES[0]).unwrap();
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let exec = pf.backend.execute(&selected, &cmd, Some(&cancel_rx));
        let canceller = async {
            entered_rx.await.unwrap();
            let _ = cancel_tx.send(true);
        };
        let (exec_res, ()) = tokio::join!(exec, canceller);
        assert!(exec_res.unwrap_err().to_string().contains("cancelled"));
        assert!(!release_done.load(Ordering::Acquire), "first release retry should still be running");
        assert_eq!(release_calls.load(Ordering::SeqCst), 1);

        let cancel_fut = pf.backend.cancel();
        let release_done_check = Arc::clone(&release_done);
        let release_calls_check = Arc::clone(&release_calls);
        let unblocker = async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            assert!(!release_done_check.load(Ordering::Acquire));
            assert_eq!(release_calls_check.load(Ordering::SeqCst), 1, "must not overlap a second release retry");
            let _ = unblock_tx.send(());
        };
        let (cancel_res, ()) = tokio::join!(cancel_fut, unblocker);
        cancel_res.unwrap();
        assert!(release_done.load(Ordering::Acquire), "cancel() returned before tracked release retry finished");
        assert_eq!(release_calls.load(Ordering::SeqCst), 1, "first retry cleared pending button; no duplicate retry");
        assert!(pf.backend.pending_x11_button.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn x11_concurrent_cancel_without_watch_receiver_aborts_dispatch_after_retry() {
        let mut pf = FakePf::new("cancel-no-watch");
        pf.backend.modern.set(true).unwrap();
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        *pf.backend.pending_x11_button.lock().unwrap() = Some(1);

        let dispatch_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dispatch_calls_cb = Arc::clone(&dispatch_calls);
        pf.backend.x11_pointer = Arc::new(move |_, _, _, _, _, _| {
            dispatch_calls_cb.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });

        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_tx = std::sync::Mutex::new(Some(entered_tx));
        let (unblock_tx, unblock_rx) = std::sync::mpsc::channel::<()>();
        let unblock_rx = std::sync::Mutex::new(unblock_rx);
        let release_done = Arc::new(AtomicBool::new(false));
        let release_done_cb = Arc::clone(&release_done);
        pf.backend.x11_release = Arc::new(move |_, button| {
            assert_eq!(button, 1);
            if let Some(tx) = entered_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            let _ = unblock_rx.lock().unwrap().recv_timeout(Duration::from_secs(2));
            release_done_cb.store(true, Ordering::Release);
            Ok(())
        });

        let cmd: CommandBody = serde_json::from_str(POINTER_GESTURES[0]).unwrap();
        let exec = pf.backend.execute(&selected, &cmd, None);
        let cancel_and_unblock = async {
            entered_rx.await.unwrap();
            let cancel_fut = pf.backend.cancel();
            let unblocker = async {
                tokio::time::sleep(Duration::from_millis(30)).await;
                let _ = unblock_tx.send(());
            };
            let (cancel_res, ()) = tokio::join!(cancel_fut, unblocker);
            cancel_res
        };
        let (exec_res, cancel_res) = tokio::join!(exec, cancel_and_unblock);
        assert!(exec_res.unwrap_err().to_string().contains("cancelled"));
        cancel_res.unwrap();
        assert!(release_done.load(Ordering::Acquire));
        assert_eq!(
            dispatch_calls.load(Ordering::SeqCst),
            0,
            "cancelled command must not start a fresh pointer dispatch after retry completes"
        );
        assert!(pf.backend.pending_x11_button.lock().unwrap().is_none());
    }

    #[tokio::test]
    async fn x11_cancel_before_worker_registration_prevents_dispatch() {
        let mut pf = FakePf::new("cancel-before-reg");
        pf.backend.modern.set(true).unwrap();
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let dispatch_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dispatch_calls_cb = Arc::clone(&dispatch_calls);
        pf.backend.x11_pointer = Arc::new(move |_, _, _, _, _, _| {
            dispatch_calls_cb.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });

        let paused = Arc::new(Notify::new());
        let resume = Arc::new(Notify::new());
        pf.backend.before_x11_register = Some((Arc::clone(&paused), Arc::clone(&resume)));

        let pf = Arc::new(pf);
        let pf_exec = Arc::clone(&pf);
        let selected_exec = selected.clone();
        let cmd: CommandBody = serde_json::from_str(POINTER_GESTURES[0]).unwrap();
        let wait_paused = paused.notified();
        tokio::pin!(wait_paused);
        wait_paused.as_mut().enable();
        let exec_handle = tokio::spawn(async move { pf_exec.backend.execute(&selected_exec, &cmd, None).await });

        wait_paused.await;
        let pf_cancel = Arc::clone(&pf);
        let cancel_handle = tokio::spawn(async move { pf_cancel.backend.cancel().await });
        tokio::time::sleep(Duration::from_millis(20)).await;
        resume.notify_one();

        let exec_res = exec_handle.await.unwrap();
        let cancel_res = cancel_handle.await.unwrap();
        assert!(exec_res.unwrap_err().to_string().contains("cancelled"));
        cancel_res.unwrap();
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 0, "worker must never start after cancel_epoch advanced");
    }

    impl FakePf {
        fn wayland(name: &str) -> (Self, std::os::unix::net::UnixListener) {
            let mut pf = Self::with_script(name, WAYLAND_FAKE_PF_SCRIPT);
            let path = pf.dir.join("wayland");
            let socket = std::os::unix::net::UnixListener::bind(&path).unwrap();
            pf.backend.target = Target::Wayland(path.clone(), socket_identity(&path).unwrap());
            pf.layout.lock().unwrap().layout = DisplayDiscovery::with_authority(
                vec![monitor(1, "test", 0, 800, 600)],
                crate::DisplayCoordinateSpace::Logical,
                true,
            );
            (pf, socket)
        }

        async fn interrupt(&self, selected: &DisplayInfo, cmd: &CommandBody, watch: bool) {
            std::fs::write(self.dir.join("pause"), "").unwrap();
            let (tx, rx) = tokio::sync::watch::channel(false);
            let exec = self.backend.execute(selected, cmd, watch.then_some(&rx));
            let cancel = async {
                while !self.dir.join("waiting").exists() {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                if watch {
                    tx.send(true).unwrap();
                } else {
                    self.backend.cancel().await.unwrap();
                }
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(exec, cancel) })
                .await
                .expect("interrupted pf command did not settle");
            assert!(result.unwrap_err().to_string().contains("cancelled"));
            assert!(self.backend.script.lock().await.is_none());
        }
    }

    #[tokio::test]
    async fn wayland_cli_cancellation_preserves_text_boundaries_and_recovers() {
        let (pf, _socket) = FakePf::wayland("cli-text");
        let selected = monitor(1, "test", 0, 800, 600);
        let mut text = CommandBody::empty(CommandKind::Text);
        let prefix = "ab\tc\\de\r\n";
        let rest = "1234567👩🏽‍💻e\u{301}\n{ctrl+a}";
        text.text = Some(format!("{prefix}{rest}"));
        pf.interrupt(&selected, &text, true).await;
        assert_eq!(pf.pf_input(), ["type --stdin", "closed"]);
        assert_eq!(std::fs::read_to_string(pf.dir.join("text")).unwrap(), prefix);
        pf.backend.execute(&selected, &text, None).await.unwrap();
        assert_eq!(std::fs::read_to_string(pf.dir.join("text")).unwrap(), format!("{prefix}{prefix}{rest}"));
        let calls = plan(&selected, &text, true, TEXT_CHUNK_GRAPHEMES).unwrap();
        assert_eq!(calls[1].stdin.as_deref(), Some("1234567👩🏽‍💻"));
        pf.backend.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn wayland_replacement_between_clicks_stops_repeats_and_releases_shift() {
        let (mut pf, _socket) = FakePf::wayland("replaced");
        let selected = monitor(1, "test", 0, 800, 600);
        pf.run(&selected, r#"{"type":"hold","key":"shift"}"#).await.unwrap();
        let input = pf.dir.join("input");
        let layout = pf.layout.lock().unwrap().layout.clone();
        pf.backend.discover = Arc::new(move || {
            let mut current = layout.clone();
            if std::fs::read_to_string(&input).unwrap().contains("click") {
                current.displays[0].id += 1;
            }
            Ok(current)
        });
        let err = pf.run(&selected, r#"{"type":"click","action":"triple"}"#).await.unwrap_err();
        assert!(err.to_string().contains("layout changed"));
        assert_eq!(
            pf.pf_input(),
            [r#"key "{shift down}""#, "click --button 1 --repeat 1", r#"key "{shift up}""#, "closed",]
        );
    }

    #[tokio::test]
    async fn wayland_cancel_stops_repeated_clicks_and_releases_held_keys() {
        let (pf, _socket) = FakePf::wayland("cli-click");
        let selected = monitor(1, "test", 0, 800, 600);
        pf.run(&selected, r#"{"type":"hold","key":"shift"}"#).await.unwrap();
        let mut click = CommandBody::empty(CommandKind::Click);
        click.action = Some("triple".into());
        pf.interrupt(&selected, &click, false).await;
        assert_eq!(
            pf.pf_input(),
            [r#"key "{shift down}""#, "click --button 1 --repeat 1", r#"key "{shift up}""#, "closed"]
        );
        pf.run(&selected, r#"{"type":"click"}"#).await.unwrap();
        assert_eq!(pf.pf_input().last().unwrap(), "click --button 1 --repeat 1");
        pf.backend.cancel().await.unwrap();
    }

    #[tokio::test]
    async fn wayland_cancel_during_script_reply_releases_each_key_once() {
        for kind in [CommandKind::Hold, CommandKind::Text, CommandKind::Release] {
            let (pf, _socket) = FakePf::wayland(&format!("script-{kind:?}"));
            let selected = monitor(1, "test", 0, 800, 600);
            pf.run(&selected, r#"{"type":"hold","key":"ctrl"}"#).await.unwrap();
            if kind != CommandKind::Hold {
                pf.run(&selected, r#"{"type":"hold","key":"shift"}"#).await.unwrap();
            }
            let mut cmd = CommandBody::empty(kind.clone());
            let mut expected = vec![r#"key "{ctrl down}""#, r#"key "{shift down}""#];
            match kind {
                CommandKind::Hold => cmd.key = Some("shift".into()),
                CommandKind::Text => {
                    cmd.text = Some("abcdefghmore".into());
                    expected.push(r#"type -- "abcdefgh""#);
                }
                _ => {}
            }
            pf.interrupt(&selected, &cmd, kind != CommandKind::Release).await;
            pf.backend.cancel().await.unwrap();
            expected.extend([r#"key "{shift up}""#, r#"key "{ctrl up}""#, "closed"]);
            assert_eq!(pf.pf_input(), expected);
            pf.run(&selected, r#"{"type":"press","key":"enter"}"#).await.unwrap();
            expected.push("key -- {enter}");
            assert_eq!(pf.pf_input(), expected);
            pf.backend.cancel().await.unwrap();
        }
    }

    #[tokio::test]
    async fn wayland_holds_stay_unsent_once_the_terminal_signal_keys_came_back_on() {
        let (pf, _socket) = FakePf::wayland("guarded-hold");
        let selected = monitor(1, "test", 0, 800, 600);
        pf.run(&selected, r#"{"type":"hold","key":"ctrl"}"#).await.unwrap();
        let hold = serde_json::from_str(r#"{"type":"hold","key":"c"}"#).unwrap();
        let err = pf.backend.execute_guarded(&selected, &hold, None, &|| false, None).await.unwrap_err();
        assert!(err.to_string().contains("came back on"), "{err}");
        assert!(!pf.pf_input().iter().any(|line| line.contains("{c down}")), "{:?}", pf.pf_input());
    }

    #[tokio::test]
    async fn wayland_rejects_unsafe_held_text_before_any_chunk() {
        let (pf, _socket) = FakePf::wayland("held-validation");
        let selected = monitor(1, "test", 0, 800, 600);
        pf.run(&selected, r#"{"type":"hold","key":"shift"}"#).await.unwrap();
        assert!(pf.run(&selected, r#"{"type":"text","text":"12345678\n{f1}"}"#).await.is_err());
        assert_eq!(pf.pf_input(), [r#"key "{shift down}""#, r#"key "{shift up}""#, "closed"]);
    }

    #[tokio::test]
    async fn wayland_cancel_interrupts_hold_before_key_down_without_watch_receiver() {
        let mut pf = FakePf::new("wayland-stalled-hold");
        let path = pf.dir.join("wayland");
        let _socket = std::os::unix::net::UnixListener::bind(&path).unwrap();
        pf.backend.target = Target::Wayland(path.clone(), socket_identity(&path).unwrap());
        pf.replace_script(r#"#!/bin/sh
set -eu
cd "$(dirname "$0")"
case "$1" in
  version) echo 'pf 2.3.1' ;;
  output) echo '[{"name":"test","backend":"wayland","available":true,"geometry":{"x":0,"y":0,"w":800,"h":600},"resolution_w":800,"resolution_h":600,"scale":1,"scale_numerator":1,"scale_denominator":1}]' ;;
  run)
    read -r init
    test "$init" = info
    echo '{"capabilities":{"input":{"supported":true,"backend":"*input.WlVirtualBackend","operations":["keyboard","pointer","click","scroll","drag"]}}
}'
    read -r check
    test "$check" = info
    touch waiting
    cat > input
    touch closed ;;
  *) exit 1 ;;
esac
"#);
        let selected = monitor(1, "test", 0, 800, 600);
        let mut cmd = CommandBody::empty(CommandKind::Hold);
        cmd.key = Some("shift".into());
        let exec = pf.backend.execute(&selected, &cmd, None);
        tokio::pin!(exec);
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::select! {
                res = &mut exec => panic!("hold finished before cancellation: {res:?}"),
                () = async {
                    while !pf.dir.join("waiting").exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                } => {}
            }
            let (result, cleanup) = tokio::join!(exec, pf.backend.cancel());
            assert!(result.unwrap_err().to_string().contains("cancelled"));
            cleanup.unwrap();
        })
        .await
        .expect("cleanup must interrupt the pending script reply");
        assert!(pf.dir.join("closed").exists());
        assert!(pf.pf_input().is_empty(), "cleanup must prevent the key-down record");
        assert!(pf.backend.script.lock().await.is_none());
    }

    #[tokio::test]
    async fn x11_cancel_interrupts_stalled_pf_version_probe_without_watch_receiver() {
        let mut pf = FakePf::new("stalled-version");
        let marker = pf.dir.join("version-started");
        let slow_pf = format!(
            "#!/bin/sh\nset -eu\nif [ \"$1\" = version ]; then touch '{}'; exec sleep 30; fi\nexit 0\n",
            marker.display()
        );
        pf.replace_script(&slow_pf);

        let dispatch_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let dispatch_calls_cb = Arc::clone(&dispatch_calls);
        pf.backend.x11_pointer = Arc::new(move |_, _, _, _, _, _| {
            dispatch_calls_cb.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });

        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let cmd: CommandBody = serde_json::from_str(POINTER_GESTURES[0]).unwrap();
        let started = Instant::now();
        let exec = pf.backend.execute(&selected, &cmd, None);
        tokio::pin!(exec);
        let marker_deadline = Instant::now() + Duration::from_secs(2);
        let marker_wait = async {
            while !marker.exists() {
                assert!(Instant::now() < marker_deadline, "stalled pf version probe never started");
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        tokio::select! {
            res = &mut exec => panic!("expected pf version probe to stay stalled until cancelled, got {res:?}"),
            () = marker_wait => {}
        }
        let (exec_res, cancel_res) = tokio::join!(exec, pf.backend.cancel());
        assert!(exec_res.unwrap_err().to_string().contains("cancelled"));
        cancel_res.unwrap();
        assert!(started.elapsed() < Duration::from_secs(3), "cancel took too long: {:?}", started.elapsed());
        assert_eq!(dispatch_calls.load(Ordering::SeqCst), 0);
    }

    const FORK_RACE_CHILD_ENV: &str = "OPENDYV_PF_FORK_RACE_CHILD";
    const FORK_RACE_CHILD_TEST: &str = "perfuncted::tests::fake_pf_fork_race_child";

    struct ForkStorm {
        stop: Arc<AtomicBool>,
        forks: Arc<std::sync::atomic::AtomicUsize>,
        workers: Vec<std::thread::JoinHandle<()>>,
    }

    impl ForkStorm {
        fn start(threads: usize) -> Self {
            use std::os::unix::process::CommandExt;

            let stop = Arc::new(AtomicBool::new(false));
            let forks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let ready = Arc::new(std::sync::Barrier::new(threads + 1));
            let mut workers = Vec::with_capacity(threads);
            for _ in 0..threads {
                let stop = Arc::clone(&stop);
                let forks = Arc::clone(&forks);
                let ready = Arc::clone(&ready);
                workers.push(std::thread::spawn(move || {
                    ready.wait();
                    while !stop.load(Ordering::Relaxed) {
                        let mut cmd = std::process::Command::new("/bin/sh");
                        cmd.args(["-c", ":"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
                        // SAFETY: `nanosleep` is POSIX async-signal-safe and touches no heap or locks.
                        unsafe {
                            cmd.pre_exec(|| {
                                let delay = libc::timespec { tv_sec: 0, tv_nsec: 2_000_000 };
                                libc::nanosleep(&delay, std::ptr::null_mut());
                                Ok(())
                            });
                        }
                        if let Ok(status) = cmd.status() {
                            assert!(status.success());
                            forks.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }));
            }
            ready.wait();
            Self { stop, forks, workers }
        }
    }

    impl Drop for ForkStorm {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::Relaxed);
            for worker in self.workers.drain(..) {
                let _ = worker.join();
            }
        }
    }

    #[tokio::test]
    async fn fake_pf_fork_race_child() {
        if std::env::var_os(FORK_RACE_CHILD_ENV).is_none() {
            return;
        }
        let storm = ForkStorm::start(8);
        let x11_selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let wayland_selected = monitor(1, "test", 0, 800, 600);
        let replaced_x11 = "#!/bin/sh\nset -eu\ncd \"$(dirname \"$0\")\"\ncase \"$1\" in\n\
                            version) echo 'pf 2.3.1'; exit 0 ;;\n\
                            esac\nprintf 'replaced:%s\\n' \"$*\" >> input\n";
        let replaced_wayland = WAYLAND_FAKE_PF_SCRIPT.replace("echo closed >> input", "echo replaced-closed >> input");
        for iter in 0..20 {
            let mut pf = FakePf::new(&format!("fork-race-x11-{iter}"));
            pf.run(&x11_selected, r#"{"type":"press","key":"enter"}"#).await.unwrap();
            pf.replace_script(replaced_x11);
            pf.run(&x11_selected, r#"{"type":"press","key":"tab"}"#).await.unwrap();
            assert_eq!(pf.pf_input(), ["key -- {enter}", "replaced:key -- {tab}"]);

            let (mut pf, _socket) = FakePf::wayland(&format!("fork-race-wl-{iter}"));
            pf.run(&wayland_selected, r#"{"type":"hold","key":"shift"}"#).await.unwrap();
            pf.backend.cancel().await.unwrap();
            pf.replace_script(&replaced_wayland);
            pf.run(&wayland_selected, r#"{"type":"hold","key":"ctrl"}"#).await.unwrap();
            pf.backend.cancel().await.unwrap();
            assert_eq!(
                pf.pf_input(),
                [
                    r#"key "{shift down}""#,
                    r#"key "{shift up}""#,
                    "closed",
                    r#"key "{ctrl down}""#,
                    r#"key "{ctrl up}""#,
                    "replaced-closed",
                ]
            );
        }
        assert!(storm.forks.load(Ordering::Relaxed) > 0, "expected concurrent forks during test");
    }

    #[test]
    fn fake_pf_creation_and_replacement_avoid_etxtbsy_under_concurrent_forks() {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", FORK_RACE_CHILD_TEST, "--nocapture"])
            .env(FORK_RACE_CHILD_ENV, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "isolated fork-race child failed ({}):\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
    }

    #[tokio::test]
    async fn pf_spawn_failures_and_executable_identity_checks_remain_visible() {
        let mut pf = FakePf::new("spawn-errors");
        let selected = monitor(11, "HDMI-1", 800, 1024, 768);
        let enter: CommandBody = serde_json::from_str(r#"{"type":"press","key":"enter"}"#).unwrap();

        // Replacing the executable without refreshing executable_id must fail check_policy on both paths.
        write_executable_script(&pf.dir, &pf.backend.executable, DEFAULT_FAKE_PF_SCRIPT);
        let run_err = pf.backend.execute(&selected, &enter, None).await.unwrap_err();
        assert!(run_err.to_string().contains("executable changed"), "{run_err}");
        let script_err = pf.backend.process(&Invocation::new(script::ARGS).args).unwrap_err();
        assert!(script_err.to_string().contains("executable changed"), "{script_err}");

        // Non-ETXTBSY spawn error (missing interpreter -> ENOENT) remains visible on both launch paths,
        // while a pre-cancelled command still reports cancellation before spawning.
        pf.replace_script("#!/nonexistent/opendyv-missing-interpreter\n");
        let (_tx, cancelled) = tokio::sync::watch::channel(true);
        let cancel_err = pf.backend.execute(&selected, &enter, Some(&cancelled)).await.unwrap_err();
        assert!(cancel_err.to_string().contains("pf command cancelled"), "{cancel_err}");

        let enoent = std::io::Error::from_raw_os_error(libc::ENOENT).to_string();
        let run_err = pf.backend.execute(&selected, &enter, None).await.unwrap_err();
        assert!(
            run_err.to_string().contains("could not start pf:") && run_err.to_string().contains(&enoent),
            "{run_err}"
        );
        let process = pf.backend.process(&Invocation::new(script::ARGS).args).unwrap();
        let script_err = Script::spawn(process).err().unwrap();
        assert!(
            script_err.to_string().contains("could not start pf script:") && script_err.to_string().contains(&enoent),
            "{script_err}"
        );

        // Non-executable permissions (EACCES) remain visible on both launch paths.
        pf.replace_script(DEFAULT_FAKE_PF_SCRIPT);
        std::fs::set_permissions(&pf.backend.executable, std::fs::Permissions::from_mode(0o600)).unwrap();
        pf.backend.executable_id = FileIdentity::read(&pf.backend.executable).unwrap();
        let eacces = std::io::Error::from_raw_os_error(libc::EACCES).to_string();
        let run_err = pf.backend.execute(&selected, &enter, None).await.unwrap_err();
        assert!(
            run_err.to_string().contains("could not start pf:") && run_err.to_string().contains(&eacces),
            "{run_err}"
        );
        let process = pf.backend.process(&Invocation::new(script::ARGS).args).unwrap();
        let script_err = Script::spawn(process).err().unwrap();
        assert!(
            script_err.to_string().contains("could not start pf script:") && script_err.to_string().contains(&eacces),
            "{script_err}"
        );

        // Production launch paths still surface a real ETXTBSY when a writable fd is held open,
        // and replace_script installs a fresh inode that executes immediately even while the old fd stays open.
        pf.replace_script(DEFAULT_FAKE_PF_SCRIPT);
        let _open_writer = std::fs::OpenOptions::new().write(true).open(&pf.backend.executable).unwrap();
        assert!(FileIdentity::read(&pf.backend.executable) == Some(pf.backend.executable_id));
        let etxtbsy = std::io::Error::from_raw_os_error(libc::ETXTBSY).to_string();
        let run_err = pf.backend.execute(&selected, &enter, None).await.unwrap_err();
        assert!(
            run_err.to_string().contains("could not start pf:") && run_err.to_string().contains(&etxtbsy),
            "{run_err}"
        );
        let process = pf.backend.process(&Invocation::new(script::ARGS).args).unwrap();
        let script_err = Script::spawn(process).err().unwrap();
        assert!(
            script_err.to_string().contains("could not start pf script:") && script_err.to_string().contains(&etxtbsy),
            "{script_err}"
        );

        pf.replace_script(DEFAULT_FAKE_PF_SCRIPT);
        pf.backend.execute(&selected, &enter, None).await.unwrap();
        assert_eq!(pf.pf_input(), ["key -- {enter}"]);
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
                    ghost: None,
                    force_backend: Some(InputBackendKind::LinuxPerfuncted),
                    privacy: None,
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
