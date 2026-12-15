use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tracing::{debug, info, warn};

use opendyv_protocol::{CommandBody, CommandExecutionResult, CommandKind, CommandTiming};

use crate::display::DisplayInfo;
use crate::overlay::OverlayState;
use crate::{DisplayServer, PlatformError, detect_display_server};

/// Standard pixels per discrete X11 mouse wheel detent (`WHEEL_DELTA` = 120 px).
const PIXELS_PER_SCROLL_TICK: f64 = 120.0;
/// Upper bound on wheel ticks emitted by a single scroll command.
const MAX_SCROLL_TICKS: i32 = 100;
/// Maximum characters typed per driver call so long `text` commands stay interruptible on cancel.
const TEXT_CHUNK_CHARS: usize = 8;
/// Maximum scroll ticks emitted per driver call so large scrolls stay interruptible on cancel.
const SCROLL_CHUNK_TICKS: i32 = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputBackendKind {
    Enigo,
    LinuxYdotool,
    LinuxPerfuncted,
    DryRun,
}

pub(crate) type CommandCancellation<'a> = Option<&'a tokio::sync::watch::Receiver<bool>>;

fn is_command_cancelled(cancellation: CommandCancellation<'_>) -> bool {
    cancellation.is_some_and(|signal| *signal.borrow())
}

pub(crate) async fn wait_for_command_cancellation(cancellation: CommandCancellation<'_>) {
    match cancellation {
        Some(cancellation) => {
            let _ = cancellation.clone().wait_for(|cancelled| *cancelled).await;
        }
        None => std::future::pending().await,
    }
}

pub fn detect_input_backend(server: DisplayServer) -> InputBackendKind {
    if cfg!(target_os = "linux") && std::env::var("OPENDYV_INPUT_BACKEND").as_deref() == Ok("perfuncted") {
        return InputBackendKind::LinuxPerfuncted;
    }
    match server {
        DisplayServer::Wayland => {
            if command_exists("ydotool") {
                InputBackendKind::LinuxYdotool
            } else {
                InputBackendKind::Enigo
            }
        }
        DisplayServer::X11 => InputBackendKind::Enigo,
        DisplayServer::Windows | DisplayServer::MacOS => InputBackendKind::Enigo,
        DisplayServer::Headless => InputBackendKind::DryRun,
    }
}

fn command_exists(name: &str) -> bool {
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path) {
            if dir.join(name).is_file() {
                return true;
            }
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct ExecutorConfig {
    pub dry_run: bool,
    pub display: DisplayInfo,
    pub force_backend: Option<InputBackendKind>,
}

trait InputDriver {
    fn move_mouse(&mut self, x: i32, y: i32, coordinate: Coordinate) -> Result<(), PlatformError>;
    fn location(&self) -> Result<(i32, i32), PlatformError>;
    fn button(&mut self, button: Button, direction: Direction) -> Result<(), PlatformError>;
    fn scroll(&mut self, length: i32, axis: Axis) -> Result<(), PlatformError>;
    fn text(&mut self, text: &str) -> Result<(), PlatformError>;
    fn key(&mut self, key: Key, direction: Direction) -> Result<(), PlatformError>;

    /// Returns true if `key` maps to a native press/release key on this backend, or false if the
    /// backend falls back to a direction-agnostic Unicode injection (Windows unmapped `Key::Unicode`).
    fn supports_split_key_click(&self, _key: Key) -> bool {
        true
    }
}

#[cfg(target_os = "windows")]
fn windows_has_vk_mapping(c: char) -> bool {
    match c {
        '\n' | '\t' => return true,
        '\0' => return false,
        _ => {}
    }
    let mut utf16 = [0u16; 2];
    let encoded = c.encode_utf16(&mut utf16);
    if encoded.len() != 1 {
        return false;
    }
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetForegroundWindow() -> isize;
        fn GetWindowThreadProcessId(hwnd: isize, lpdw_process_id: *mut u32) -> u32;
        fn GetKeyboardLayout(id_thread: u32) -> isize;
        fn VkKeyScanExW(ch: u16, dwhkl: isize) -> i16;
    }
    // Matches enigo 0.3's `Enigo::get_keyboard_layout` + `TryFrom<Key> for VIRTUAL_KEY`.
    let layout = unsafe {
        let tid = GetWindowThreadProcessId(GetForegroundWindow(), std::ptr::null_mut());
        GetKeyboardLayout(tid)
    };
    unsafe { VkKeyScanExW(encoded[0], layout) >= 0 }
}

impl InputDriver for Enigo {
    fn move_mouse(&mut self, x: i32, y: i32, coordinate: Coordinate) -> Result<(), PlatformError> {
        Mouse::move_mouse(self, x, y, coordinate).map_err(|e| PlatformError::Input(e.to_string()))
    }

    fn location(&self) -> Result<(i32, i32), PlatformError> {
        Mouse::location(self).map_err(|e| PlatformError::Input(e.to_string()))
    }

    fn button(&mut self, button: Button, direction: Direction) -> Result<(), PlatformError> {
        Mouse::button(self, button, direction).map_err(|e| PlatformError::Input(e.to_string()))
    }

    fn scroll(&mut self, length: i32, axis: Axis) -> Result<(), PlatformError> {
        Mouse::scroll(self, length, axis).map_err(|e| PlatformError::Input(e.to_string()))
    }

    fn text(&mut self, text: &str) -> Result<(), PlatformError> {
        Keyboard::text(self, text).map_err(|e| PlatformError::Input(e.to_string()))
    }

    fn key(&mut self, key: Key, direction: Direction) -> Result<(), PlatformError> {
        Keyboard::key(self, key, direction).map_err(|e| PlatformError::Input(e.to_string()))
    }

    #[cfg(target_os = "windows")]
    fn supports_split_key_click(&self, key: Key) -> bool {
        match key {
            Key::Unicode(c) => windows_has_vk_mapping(c),
            _ => true,
        }
    }
}

type DriverFactory = Box<dyn FnOnce() -> Result<Box<dyn InputDriver>, PlatformError> + Send + 'static>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HeldInput {
    Button(Button),
    Key(Key),
}

#[derive(Debug, Default)]
struct HeldState {
    items: Vec<HeldInput>,
}

impl HeldState {
    fn is_key_held(&self, key: Key) -> bool {
        self.items.contains(&HeldInput::Key(key))
    }

    fn record_button_down(&mut self, button: Button) {
        let item = HeldInput::Button(button);
        if !self.items.contains(&item) {
            self.items.push(item);
        }
    }

    fn record_button_up(&mut self, button: Button) {
        self.items.retain(|&i| i != HeldInput::Button(button));
    }

    fn record_key_down(&mut self, key: Key) {
        let item = HeldInput::Key(key);
        if !self.items.contains(&item) {
            self.items.push(item);
        }
    }

    fn record_key_up(&mut self, key: Key) {
        self.items.retain(|&i| i != HeldInput::Key(key));
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn snapshot_reverse(&self) -> Vec<HeldInput> {
        self.items.iter().copied().rev().collect()
    }
}

enum WorkerRequest {
    Execute {
        teardown_epoch: u64,
        cancelled: Arc<AtomicBool>,
        cmd: Box<CommandBody>,
        reply: oneshot::Sender<Result<Option<String>, PlatformError>>,
    },
    ReleaseAll {
        reply: oneshot::Sender<Result<(), PlatformError>>,
    },
    Shutdown,
}

struct InputWorker {
    tx: Mutex<Option<mpsc::Sender<WorkerRequest>>>,
    join: Mutex<Option<JoinHandle<()>>>,
    teardown_epoch: Arc<AtomicU64>,
}

impl InputWorker {
    fn spawn(
        backend: InputBackendKind,
        display: DisplayInfo,
        driver_factory: DriverFactory,
        x11_i16_bounds: bool,
    ) -> Result<Self, PlatformError> {
        let (tx, rx) = mpsc::channel::<WorkerRequest>();
        let teardown_epoch = Arc::new(AtomicU64::new(0));
        let worker_epoch = Arc::clone(&teardown_epoch);
        let handle = thread::Builder::new()
            .name("opendyv-input".into())
            .spawn(move || run_input_worker(backend, display, driver_factory, x11_i16_bounds, rx, worker_epoch))
            .map_err(|e| PlatformError::Input(format!("failed to spawn input worker thread: {e}")))?;

        Ok(Self { tx: Mutex::new(Some(tx)), join: Mutex::new(Some(handle)), teardown_epoch })
    }

    fn current_epoch(&self) -> u64 {
        self.teardown_epoch.load(Ordering::Acquire)
    }

    fn cancel_all_for_teardown(&self) {
        self.teardown_epoch.fetch_add(1, Ordering::AcqRel);
    }

    fn send(&self, req: WorkerRequest) -> Result<(), PlatformError> {
        let sender = {
            let guard = self.tx.lock().map_err(|_| PlatformError::Input("input worker lock poisoned".into()))?;
            guard.as_ref().cloned()
        };
        let Some(tx) = sender else {
            return Err(PlatformError::Input("input worker has shut down".into()));
        };
        tx.send(req).map_err(|_| PlatformError::Input("input worker stopped unexpectedly".into()))
    }

    fn shutdown(&self) {
        self.cancel_all_for_teardown();
        if let Ok(mut guard) = self.tx.lock()
            && let Some(tx) = guard.take()
        {
            let _ = tx.send(WorkerRequest::Shutdown);
        }
        if let Ok(mut guard) = self.join.lock()
            && let Some(handle) = guard.take()
        {
            match tokio::runtime::Handle::try_current() {
                Ok(rt) if rt.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                    tokio::task::block_in_place(|| {
                        let _ = handle.join();
                    });
                }
                Ok(_) => {
                    // Never synchronously block a current-thread Tokio runtime's sole thread.
                    // The worker thread has already received Shutdown + incremented teardown_epoch
                    // and will release all held inputs before exiting.
                    drop(handle);
                }
                Err(_) => {
                    let _ = handle.join();
                }
            }
        }
    }
}

impl Drop for InputWorker {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct RequestCancelGuard {
    cancelled: Arc<AtomicBool>,
    armed: bool,
}

impl Drop for RequestCancelGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cancelled.store(true, Ordering::Release);
        }
    }
}

struct WorkerState {
    backend: InputBackendKind,
    display: DisplayInfo,
    x11_i16_bounds: bool,
    driver: Option<Box<dyn InputDriver>>,
    init_error: Option<String>,
    held: HeldState,
}

impl WorkerState {
    fn new(
        backend: InputBackendKind,
        display: DisplayInfo,
        driver_factory: DriverFactory,
        x11_i16_bounds: bool,
    ) -> Self {
        let (driver, init_error) = if backend == InputBackendKind::Enigo {
            match driver_factory() {
                Ok(driver) => (Some(driver), None),
                Err(err) => {
                    warn!("Could not initialize Enigo ({err}); input backend unavailable");
                    (None, Some(err.to_string()))
                }
            }
        } else {
            (None, None)
        };

        Self { backend, display, x11_i16_bounds, driver, init_error, held: HeldState::default() }
    }

    fn driver_mut(&mut self) -> Result<&mut dyn InputDriver, PlatformError> {
        match self.driver.as_deref_mut() {
            Some(driver) => Ok(driver),
            None => {
                let msg = match &self.init_error {
                    Some(reason) => format!("input backend unavailable: {reason}"),
                    None => "input backend unavailable".into(),
                };
                Err(PlatformError::Input(msg))
            }
        }
    }

    fn execute(&mut self, cmd: &CommandBody, is_cancelled: &dyn Fn() -> bool) -> Result<Option<String>, PlatformError> {
        if is_cancelled() {
            return Err(PlatformError::Input("input command cancelled".into()));
        }
        if self.backend == InputBackendKind::LinuxYdotool {
            return execute_ydotool(&self.display, cmd);
        }

        if !is_input_command(&cmd.kind) {
            debug!("Ignoring unhandled non-input command: {:?}", cmd.kind);
            return Ok(None);
        }

        let display = self.display.clone();
        let x11_i16_bounds = self.x11_i16_bounds;
        if self.driver.is_none() {
            return Err(self.driver_mut().err().unwrap());
        }
        let driver = self.driver.as_deref_mut().expect("checked driver presence");
        execute_on_driver(driver, &display, x11_i16_bounds, &mut self.held, cmd, is_cancelled)
    }

    fn release_all(&mut self) -> Result<(), PlatformError> {
        if self.held.is_empty() {
            return Ok(());
        }
        if self.backend == InputBackendKind::LinuxYdotool {
            // Wayland ydotool held-state release is handled in a subsequent PR.
            return Ok(());
        }
        if self.driver.is_none() {
            return Err(self.driver_mut().err().unwrap());
        }
        let driver = self.driver.as_deref_mut().expect("checked driver presence");
        release_all_on_driver(driver, &mut self.held)
    }
}

fn run_input_worker(
    backend: InputBackendKind,
    display: DisplayInfo,
    driver_factory: DriverFactory,
    x11_i16_bounds: bool,
    rx: mpsc::Receiver<WorkerRequest>,
    teardown_epoch: Arc<AtomicU64>,
) {
    let mut state = WorkerState::new(backend, display, driver_factory, x11_i16_bounds);

    while let Ok(req) = rx.recv() {
        match req {
            WorkerRequest::Execute { teardown_epoch: epoch, cancelled, cmd, reply } => {
                let is_cancelled =
                    || cancelled.load(Ordering::Acquire) || teardown_epoch.load(Ordering::Acquire) != epoch;
                let res = state.execute(&cmd, &is_cancelled);
                let _ = reply.send(res);
            }
            WorkerRequest::ReleaseAll { reply } => {
                let res = state.release_all();
                let _ = reply.send(res);
            }
            WorkerRequest::Shutdown => {
                break;
            }
        }
    }

    // Always release any remaining held inputs before dropping the backend handle.
    if let Err(err) = state.release_all() {
        warn!("Failed to release held inputs during input worker shutdown: {err}");
    }
}

fn is_input_command(kind: &CommandKind) -> bool {
    matches!(
        kind,
        CommandKind::Move
            | CommandKind::Click
            | CommandKind::Drag
            | CommandKind::Scroll
            | CommandKind::Text
            | CommandKind::Press
            | CommandKind::Hold
            | CommandKind::Hotkey
            | CommandKind::Release
    )
}

/// Executes `Skydive` desktop & overlay commands across Linux (Wayland/X11), Windows, and macOS.
///
/// Async callers should await [`DesktopCommandExecutor::release_all`] before shutting down or
/// exiting the process to guarantee every held key and mouse button is released before exit.
/// [`Drop`] acts as a best-effort safety net: outside Tokio it joins the input worker thread
/// synchronously, on a Tokio `MultiThread` runtime it joins via `block_in_place`, and on a Tokio
/// `CurrentThread` runtime it signals shutdown without blocking the runtime's sole thread.
pub struct DesktopCommandExecutor {
    config: ExecutorConfig,
    backend: InputBackendKind,
    worker: Option<InputWorker>,
    #[cfg(target_os = "linux")]
    perfuncted: Option<crate::perfuncted::Perfuncted>,
    overlay: Arc<OverlayState>,
}

impl DesktopCommandExecutor {
    pub fn new(config: ExecutorConfig, overlay: Arc<OverlayState>) -> Result<Self, PlatformError> {
        let factory: DriverFactory = Box::new(|| {
            // Keep `HeldState` as the single authoritative held-input tracker so dropping `Enigo`
            // never releases keys another client owns due to internal state drift.
            let settings = Settings { release_keys_when_dropped: false, ..Settings::default() };
            Enigo::new(&settings)
                .map(|enigo| Box::new(enigo) as Box<dyn InputDriver>)
                .map_err(|e| PlatformError::Input(e.to_string()))
        });
        let x11_i16_bounds = cfg!(all(unix, not(target_os = "macos")));
        Self::new_with_driver_factory(config, overlay, factory, x11_i16_bounds)
    }

    fn new_with_driver_factory(
        config: ExecutorConfig,
        overlay: Arc<OverlayState>,
        driver_factory: DriverFactory,
        x11_i16_bounds: bool,
    ) -> Result<Self, PlatformError> {
        let server = detect_display_server();
        let backend = if config.dry_run {
            InputBackendKind::DryRun
        } else {
            config.force_backend.unwrap_or_else(|| detect_input_backend(server))
        };

        #[cfg(target_os = "linux")]
        let perfuncted = (backend == InputBackendKind::LinuxPerfuncted)
            .then(|| crate::perfuncted::Perfuncted::new(server))
            .transpose()?;
        #[cfg(not(target_os = "linux"))]
        if backend == InputBackendKind::LinuxPerfuncted {
            return Err(PlatformError::Input("Perfuncted requires Linux".into()));
        }

        // Strict --dry-run isolation: never spawn an input worker or initialize OS input handles.
        let worker =
            if config.dry_run || matches!(backend, InputBackendKind::DryRun | InputBackendKind::LinuxPerfuncted) {
                None
            } else {
                Some(InputWorker::spawn(
                    backend,
                    config.display.clone(),
                    driver_factory,
                    x11_i16_bounds && backend == InputBackendKind::Enigo,
                )?)
            };

        Ok(Self {
            config,
            backend,
            worker,
            #[cfg(target_os = "linux")]
            perfuncted,
            overlay,
        })
    }

    pub fn backend(&self) -> InputBackendKind {
        self.backend
    }

    pub async fn cancel_owned_input(&self) {
        #[cfg(target_os = "linux")]
        if let Some(perfuncted) = &self.perfuncted {
            perfuncted.cancel().await;
        }
    }

    pub async fn execute(&self, command_id: &str, cmd: &CommandBody) -> CommandExecutionResult {
        self.execute_cancellable(command_id, cmd, None).await
    }

    pub async fn execute_cancellable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        cancellation: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> CommandExecutionResult {
        let started = Instant::now();
        let res = self.execute_inner(cmd, cancellation).await;
        let elapsed_ms = started.elapsed().as_millis() as u64;

        match res {
            Ok(output) => CommandExecutionResult {
                command_id: command_id.to_string(),
                ok: true,
                error: None,
                output,
                timing: Some(CommandTiming {
                    command_id: command_id.to_string(),
                    input_video_capture_ntp_ms: None,
                    capture_to_ready_ms: None,
                    ready_to_start_ms: 0,
                    execution_ms: elapsed_ms,
                }),
            },
            Err(err) => CommandExecutionResult {
                command_id: command_id.to_string(),
                ok: false,
                error: Some(err.to_string()),
                output: None,
                timing: Some(CommandTiming {
                    command_id: command_id.to_string(),
                    input_video_capture_ntp_ms: None,
                    capture_to_ready_ms: None,
                    ready_to_start_ms: 0,
                    execution_ms: elapsed_ms,
                }),
            },
        }
    }

    /// Cancels any in-flight or queued input work and deterministically releases every key and
    /// mouse button currently held by this executor.
    pub async fn release_all(&self) -> Result<(), PlatformError> {
        self.cancel_owned_input().await;
        if self.config.dry_run || self.backend == InputBackendKind::DryRun {
            return Ok(());
        }
        let Some(worker) = &self.worker else {
            return Ok(());
        };
        worker.cancel_all_for_teardown();
        let (reply_tx, reply_rx) = oneshot::channel();
        worker.send(WorkerRequest::ReleaseAll { reply: reply_tx })?;
        reply_rx.await.map_err(|_| PlatformError::Input("input worker terminated during release_all".into()))?
    }

    async fn execute_inner(
        &self,
        cmd: &CommandBody,
        cancellation: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> Result<Option<String>, PlatformError> {
        debug!("Executing Skydive command ({:?}): {:?}", self.backend, cmd.kind);
        if is_command_cancelled(cancellation) {
            self.cancel_owned_input().await;
            return Err(PlatformError::Input("input command cancelled".into()));
        }

        // Overlay / annotation and control commands are handled in-process across all platforms.
        match &cmd.kind {
            CommandKind::ClearAnnotations => {
                self.overlay.clear();
                return Ok(None);
            }
            CommandKind::Box
            | CommandKind::Rect
            | CommandKind::Fill
            | CommandKind::Circle
            | CommandKind::Line
            | CommandKind::Polyline
            | CommandKind::Label
            | CommandKind::Ink
            | CommandKind::Platter
            | CommandKind::Arc
            | CommandKind::Angle => {
                self.overlay.apply_command(cmd);
                return Ok(None);
            }
            CommandKind::Sleep => {
                let ms = cmd.ms.unwrap_or(100).min(10_000);
                let sleep = tokio::time::sleep(Duration::from_millis(ms));
                if self.backend == InputBackendKind::LinuxPerfuncted {
                    tokio::select! {
                        biased;
                        _ = wait_for_command_cancellation(cancellation) => {
                            self.cancel_owned_input().await;
                            return Err(PlatformError::Input("input command cancelled".into()));
                        }
                        _ = tokio::signal::ctrl_c() => {
                            self.cancel_owned_input().await;
                            return Err(PlatformError::Input("input session interrupted".into()));
                        }
                        _ = sleep => {}
                    }
                } else {
                    sleep.await;
                }
                return Ok(None);
            }
            CommandKind::Stop | CommandKind::Hangup => {
                self.cancel_owned_input().await;
                info!("Received {:?} command", cmd.kind);
                return Ok(Some(format!("{:?}", cmd.kind)));
            }
            CommandKind::Confirm => {
                return Ok(Some("confirmation_requested".into()));
            }
            CommandKind::CancelConfirmation => {
                self.cancel_owned_input().await;
                return Ok(Some("confirmation_cancelled".into()));
            }
            CommandKind::Inspect => {
                return Ok(Some(format!(
                    "display={}x{} os={}",
                    self.config.display.width,
                    self.config.display.height,
                    std::env::consts::OS
                )));
            }
            _ => {}
        }

        if self.config.dry_run || self.backend == InputBackendKind::DryRun {
            info!("[dry-run] would execute {:?}", cmd.kind);
            return Ok(Some("dry-run".into()));
        }

        #[cfg(target_os = "linux")]
        if let Some(perfuncted) = &self.perfuncted {
            return perfuncted.execute(&self.config.display, cmd, cancellation).await;
        }

        let Some(worker) = &self.worker else {
            return Err(PlatformError::Input("input backend unavailable".into()));
        };

        let teardown_epoch = worker.current_epoch();
        let cancelled = Arc::new(AtomicBool::new(false));
        let (reply_tx, reply_rx) = oneshot::channel();
        let mut cancel_guard = RequestCancelGuard { cancelled: Arc::clone(&cancelled), armed: true };
        worker.send(WorkerRequest::Execute {
            teardown_epoch,
            cancelled,
            cmd: Box::new(cmd.clone()),
            reply: reply_tx,
        })?;
        let res = reply_rx.await.map_err(|_| PlatformError::Input("input worker terminated unexpectedly".into()))?;
        cancel_guard.armed = false;
        res
    }
}

impl Drop for DesktopCommandExecutor {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.shutdown();
        }
    }
}

fn click_button(driver: &mut dyn InputDriver, held: &mut HeldState, btn: Button) -> Result<(), PlatformError> {
    driver.button(btn, Direction::Press)?;
    held.record_button_down(btn);
    match driver.button(btn, Direction::Release) {
        Ok(()) => {
            held.record_button_up(btn);
            Ok(())
        }
        Err(err) => Err(err),
    }
}

fn click_key(driver: &mut dyn InputDriver, held: &mut HeldState, key: Key) -> Result<(), PlatformError> {
    if !driver.supports_split_key_click(key) {
        // Unmapped Unicode characters on Windows fall back to a direction-agnostic Unicode
        // injection in Enigo (`queue_char`), so emit once instead of double-typing.
        driver.key(key, Direction::Click)?;
        held.record_key_up(key);
        return Ok(());
    }

    driver.key(key, Direction::Press)?;
    held.record_key_down(key);
    let release_res = match driver.key(key, Direction::Release) {
        Ok(()) => {
            held.record_key_up(key);
            Ok(())
        }
        Err(err) => Err(err),
    };

    // On Linux X11, libxdo's keysequence release for shifted Unicode keysyms (e.g. `+`, `!`)
    // implicitly releases Shift (enigo 0.3's xdo backend has no raw keycode API). Re-assert
    // Shift so HeldState and the X11 server keymap stay synchronized.
    #[cfg(all(unix, not(target_os = "macos")))]
    if matches!(key, Key::Unicode(_))
        && held.is_key_held(Key::Shift)
        && let Err(err) = driver.key(Key::Shift, Direction::Press)
    {
        warn!("Failed to re-assert held Shift after Unicode key click: {err}");
    }

    release_res
}

fn emit_scroll_chunked(
    driver: &mut dyn InputDriver,
    mut remaining: i32,
    axis: Axis,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(), PlatformError> {
    let sign = remaining.signum();
    while remaining != 0 {
        if is_cancelled() {
            return Err(PlatformError::Input("input command cancelled".into()));
        }
        let step_mag = remaining.abs().min(SCROLL_CHUNK_TICKS);
        let step = step_mag * sign;
        driver.scroll(step, axis)?;
        remaining -= step;
    }
    Ok(())
}

fn emit_text_chunked(
    driver: &mut dyn InputDriver,
    text: &str,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<(), PlatformError> {
    if text.contains('\0') {
        return Err(PlatformError::Input("text command cannot contain NUL bytes".into()));
    }
    let mut start = 0;
    let mut chars_in_chunk = 0;
    for (idx, _) in text.char_indices() {
        if chars_in_chunk == TEXT_CHUNK_CHARS {
            if is_cancelled() {
                return Err(PlatformError::Input("input command cancelled".into()));
            }
            driver.text(&text[start..idx])?;
            start = idx;
            chars_in_chunk = 0;
        }
        chars_in_chunk += 1;
    }
    if start < text.len() {
        if is_cancelled() {
            return Err(PlatformError::Input("input command cancelled".into()));
        }
        driver.text(&text[start..])?;
    }
    Ok(())
}

fn checked_move_target_for_driver(
    driver: &dyn InputDriver,
    x: i32,
    y: i32,
    coord: Coordinate,
    x11_i16_bounds: bool,
) -> Result<(i32, i32, Coordinate), PlatformError> {
    if coord == Coordinate::Rel && !x11_i16_bounds {
        // Compute the absolute destination from a single cursor sample in wider i64 arithmetic so
        // native Windows/macOS Enigo backends never perform unchecked `i32` addition.
        let (cx, cy) = driver.location()?;
        let tx = i32::try_from(i64::from(cx) + i64::from(x)).map_err(|_| {
            PlatformError::Input(format!("relative offset ({x}, {y}) from cursor ({cx}, {cy}) overflows i32"))
        })?;
        let ty = i32::try_from(i64::from(cy) + i64::from(y)).map_err(|_| {
            PlatformError::Input(format!("relative offset ({x}, {y}) from cursor ({cx}, {cy}) overflows i32"))
        })?;
        return Ok((tx, ty, Coordinate::Abs));
    }
    Ok((x, y, coord))
}

fn execute_on_driver(
    driver: &mut dyn InputDriver,
    display: &DisplayInfo,
    x11_i16_bounds: bool,
    held: &mut HeldState,
    cmd: &CommandBody,
    is_cancelled: &dyn Fn() -> bool,
) -> Result<Option<String>, PlatformError> {
    match &cmd.kind {
        CommandKind::Move => {
            let (x, y, coord) = resolve_move_target(display, cmd, x11_i16_bounds)?;
            let (tx, ty, target_coord) = checked_move_target_for_driver(driver, x, y, coord, x11_i16_bounds)?;
            driver.move_mouse(tx, ty, target_coord)?;
        }
        CommandKind::Click => {
            let btn = parse_mouse_button(cmd.button.as_deref())?;
            let count = parse_click_count(cmd.action.as_deref());
            if cmd.x.is_some() || cmd.y.is_some() {
                let (x, y, coord) = resolve_move_target(display, cmd, x11_i16_bounds)?;
                let (tx, ty, target_coord) = checked_move_target_for_driver(driver, x, y, coord, x11_i16_bounds)?;
                driver.move_mouse(tx, ty, target_coord)?;
            }
            for _ in 0..count {
                if is_cancelled() {
                    return Err(PlatformError::Input("input command cancelled".into()));
                }
                click_button(driver, held, btn)?;
            }
        }
        CommandKind::Drag => {
            let btn = parse_mouse_button(cmd.button.as_deref())?;
            let from_pt =
                cmd.from.map(|from| resolve_point_checked(display, from.x, from.y, x11_i16_bounds)).transpose()?;
            let to_target = if let Some(to) = cmd.to {
                let (tx, ty) = resolve_point_checked(display, to.x, to.y, x11_i16_bounds)?;
                (tx, ty, Coordinate::Abs)
            } else if cmd.x.is_some() || cmd.y.is_some() {
                resolve_move_target(display, cmd, x11_i16_bounds)?
            } else {
                return Err(PlatformError::Input("missing drag destination coordinates".into()));
            };

            if let Some((fx, fy)) = from_pt {
                driver.move_mouse(fx, fy, Coordinate::Abs)?;
            }
            let (tx, ty, target_coord) =
                checked_move_target_for_driver(driver, to_target.0, to_target.1, to_target.2, x11_i16_bounds)?;
            if is_cancelled() {
                return Err(PlatformError::Input("input command cancelled".into()));
            }
            driver.button(btn, Direction::Press)?;
            held.record_button_down(btn);

            let move_res = driver.move_mouse(tx, ty, target_coord);

            let release_res = driver.button(btn, Direction::Release);
            match &release_res {
                Ok(()) => held.record_button_up(btn),
                Err(err) => warn!("Failed to release drag button {btn:?}: {err}"),
            }

            move_res?;
            release_res?;
        }
        CommandKind::Scroll => {
            let dy = scroll_pixels_to_ticks(cmd.dy)?;
            let dx = scroll_pixels_to_ticks(cmd.dx)?;
            if dy != 0 {
                emit_scroll_chunked(driver, dy, Axis::Vertical, is_cancelled)?;
            }
            if dx != 0 {
                emit_scroll_chunked(driver, dx, Axis::Horizontal, is_cancelled)?;
            }
        }
        CommandKind::Text => {
            let text = cmd.text.as_deref().unwrap_or("");
            if !text.is_empty() {
                emit_text_chunked(driver, text, is_cancelled)?;
            }
        }
        CommandKind::Press => {
            let key_name = cmd
                .key
                .as_deref()
                .or(cmd.character.as_deref())
                .ok_or_else(|| PlatformError::Input("missing key in press command".into()))?;
            let key = parse_key(key_name)?;
            click_key(driver, held, key)?;
        }
        CommandKind::Hold => {
            let key_name = cmd.key.as_deref().or(cmd.character.as_deref());
            match (cmd.button.as_deref(), key_name) {
                (Some(_), Some(_)) => {
                    return Err(PlatformError::Input("hold command cannot specify both button and key".into()));
                }
                (Some(btn_name), None) => {
                    let btn = parse_mouse_button(Some(btn_name))?;
                    driver.button(btn, Direction::Press)?;
                    held.record_button_down(btn);
                }
                (None, Some(key_name)) => {
                    let key = parse_key(key_name)?;
                    driver.key(key, Direction::Press)?;
                    held.record_key_down(key);
                }
                (None, None) => {
                    return Err(PlatformError::Input("missing button or key in hold command".into()));
                }
            }
        }
        CommandKind::Release => {
            release_all_on_driver(driver, held)?;
        }
        CommandKind::Hotkey => {
            let seq = cmd
                .name
                .as_deref()
                .or(cmd.key.as_deref())
                .ok_or_else(|| PlatformError::Input("missing hotkey sequence".into()))?;
            let parts = parse_hotkey_sequence(seq)?;
            let (&final_key, modifiers) =
                parts.split_last().ok_or_else(|| PlatformError::Input("empty hotkey".into()))?;

            // Reuse modifiers already held by an explicit `hold` command; acquire and unwind only
            // modifiers newly pressed for this hotkey.
            let mut acquired_modifiers: Vec<Key> = Vec::with_capacity(modifiers.len());
            let mut action_err: Option<PlatformError> = None;

            for &modifier in modifiers {
                if is_cancelled() {
                    action_err = Some(PlatformError::Input("input command cancelled".into()));
                    break;
                }
                if held.is_key_held(modifier) || acquired_modifiers.contains(&modifier) {
                    continue;
                }
                match driver.key(modifier, Direction::Press) {
                    Ok(()) => {
                        held.record_key_down(modifier);
                        acquired_modifiers.push(modifier);
                    }
                    Err(err) => {
                        action_err = Some(err);
                        break;
                    }
                }
            }

            if action_err.is_none() {
                if is_cancelled() {
                    action_err = Some(PlatformError::Input("input command cancelled".into()));
                } else if let Err(err) = click_key(driver, held, final_key) {
                    action_err = Some(err);
                }
            }

            let mut release_err: Option<PlatformError> = None;
            for &modifier in acquired_modifiers.iter().rev() {
                match driver.key(modifier, Direction::Release) {
                    Ok(()) => held.record_key_up(modifier),
                    Err(err) => {
                        warn!("Failed to release hotkey modifier {modifier:?}: {err}");
                        if release_err.is_none() {
                            release_err = Some(err);
                        }
                    }
                }
            }

            if let Some(err) = action_err {
                return Err(err);
            }
            if let Some(err) = release_err {
                return Err(err);
            }
        }
        other => {
            debug!("Ignoring unhandled non-input command: {other:?}");
        }
    }
    Ok(None)
}

fn release_all_on_driver(driver: &mut dyn InputDriver, held: &mut HeldState) -> Result<(), PlatformError> {
    let to_release = held.snapshot_reverse();
    let mut first_err: Option<PlatformError> = None;

    for item in to_release {
        let res = match item {
            HeldInput::Button(btn) => driver.button(btn, Direction::Release),
            HeldInput::Key(key) => driver.key(key, Direction::Release),
        };
        match res {
            Ok(()) => match item {
                HeldInput::Button(btn) => held.record_button_up(btn),
                HeldInput::Key(key) => held.record_key_up(key),
            },
            Err(err) => {
                warn!("Failed to release held input {item:?}: {err}");
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }
    }

    if let Some(err) = first_err { Err(err) } else { Ok(()) }
}

/// Wayland input injection via `ydotool` (backed by `/dev/uinput`).
fn execute_ydotool(display: &DisplayInfo, cmd: &CommandBody) -> Result<Option<String>, PlatformError> {
    let mut args: Vec<String> = Vec::new();
    match &cmd.kind {
        CommandKind::Move => {
            let (x, y) = resolve_xy(display, cmd, false)?;
            args.extend(["mousemove".into(), "--absolute".into(), x.to_string(), y.to_string()]);
        }
        CommandKind::Click => {
            if cmd.x.is_some() && cmd.y.is_some() {
                let (x, y) = resolve_xy(display, cmd, false)?;
                run_ydotool(&["mousemove", "--absolute", &x.to_string(), &y.to_string()])?;
            }
            let code = match cmd.button.as_deref() {
                Some("right") => "0xC1",
                Some("middle") => "0xC2",
                _ => "0xC0",
            };
            args.extend(["click".into(), code.into()]);
        }
        CommandKind::Text => {
            let text = cmd.text.as_deref().unwrap_or("");
            args.extend(["type".into(), "--".into(), text.into()]);
        }
        CommandKind::Scroll => {
            let dy = scroll_pixels_to_ticks(cmd.dy)?;
            let dx = scroll_pixels_to_ticks(cmd.dx)?;
            args.extend(["mousemove".into(), "--wheel".into(), dx.to_string(), dy.to_string()]);
        }
        _ => {
            warn!("ydotool fallback does not yet map {:?}", cmd.kind);
            return Ok(None);
        }
    }
    let arg_refs: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    run_ydotool(&arg_refs)?;
    Ok(None)
}

fn check_x11_i16_coord(x: i32, y: i32, x11_i16_bounds: bool) -> Result<(i32, i32), PlatformError> {
    if x11_i16_bounds && (i16::try_from(x).is_err() || i16::try_from(y).is_err()) {
        return Err(PlatformError::Input(format!("coordinate ({x}, {y}) out of X11 i16 range")));
    }
    Ok((x, y))
}

fn resolve_point_checked(
    display: &DisplayInfo,
    x: f64,
    y: f64,
    x11_i16_bounds: bool,
) -> Result<(i32, i32), PlatformError> {
    if !x.is_finite() || !y.is_finite() {
        return Err(PlatformError::Input("non-finite coordinate".into()));
    }
    let (px, py) = display.resolve_point(x, y, None);
    check_x11_i16_coord(px, py, x11_i16_bounds)
}

fn resolve_move_target(
    display: &DisplayInfo,
    cmd: &CommandBody,
    x11_i16_bounds: bool,
) -> Result<(i32, i32, Coordinate), PlatformError> {
    if cmd.relative == Some(true) && cmd.absolute == Some(true) {
        return Err(PlatformError::Input("command cannot set both absolute and relative coordinates".into()));
    }
    let (x, y) = resolve_xy(display, cmd, x11_i16_bounds)?;
    let coord = if cmd.relative == Some(true) { Coordinate::Rel } else { Coordinate::Abs };
    Ok((x, y, coord))
}

fn resolve_xy(display: &DisplayInfo, cmd: &CommandBody, x11_i16_bounds: bool) -> Result<(i32, i32), PlatformError> {
    let x = cmd.x.ok_or_else(|| PlatformError::Input("missing x coordinate".into()))?;
    let y = cmd.y.ok_or_else(|| PlatformError::Input("missing y coordinate".into()))?;
    if !x.is_finite() || !y.is_finite() {
        return Err(PlatformError::Input("non-finite coordinate".into()));
    }
    if cmd.relative == Some(true) {
        let rx = x.round();
        let ry = y.round();
        let (min_bound, max_bound) = if x11_i16_bounds {
            // XTest motion events carry signed 16-bit offsets; reject larger values rather than
            // allowing silent wraparound in libxdo/XTest.
            (i16::MIN as f64, i16::MAX as f64)
        } else {
            (i32::MIN as f64, i32::MAX as f64)
        };
        if !(min_bound..=max_bound).contains(&rx) || !(min_bound..=max_bound).contains(&ry) {
            let kind = if x11_i16_bounds { "X11 i16" } else { "i32" };
            return Err(PlatformError::Input(format!("relative coordinate out of {kind} range")));
        }
        return Ok((rx as i32, ry as i32));
    }
    let (px, py) = display.resolve_point(x, y, None);
    check_x11_i16_coord(px, py, x11_i16_bounds)
}

/// Converts Skydive pixel scroll deltas into discrete mouse wheel ticks (`120 px` per detent,
/// with any non-zero finite delta emitting at least 1 tick in its sign direction).
fn scroll_pixels_to_ticks(value: Option<f64>) -> Result<i32, PlatformError> {
    let Some(raw) = value else {
        return Ok(0);
    };
    if !raw.is_finite() {
        return Err(PlatformError::Input("non-finite scroll delta".into()));
    }
    if raw == 0.0 {
        return Ok(0);
    }
    let rounded = (raw / PIXELS_PER_SCROLL_TICK).round();
    if rounded == 0.0 {
        return Ok(raw.signum() as i32);
    }
    Ok(rounded.clamp(-(MAX_SCROLL_TICKS as f64), MAX_SCROLL_TICKS as f64) as i32)
}

fn parse_click_count(action: Option<&str>) -> u8 {
    match action.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        Some("double") => 2,
        Some("triple") => 3,
        _ => 1,
    }
}

fn parse_hotkey_sequence(seq: &str) -> Result<Vec<Key>, PlatformError> {
    let trimmed = seq.trim();
    if trimmed.is_empty() {
        return Err(PlatformError::Input("empty hotkey".into()));
    }
    let mut parts = Vec::new();
    for raw_part in trimmed.split('+') {
        let part = raw_part.trim();
        if part.is_empty() {
            return Err(PlatformError::Input(format!("empty key in hotkey sequence: {seq}")));
        }
        parts.push(parse_key(part)?);
    }
    Ok(parts)
}

fn run_ydotool(args: &[&str]) -> Result<(), PlatformError> {
    let status = Command::new("ydotool")
        .args(args)
        .status()
        .map_err(|e| PlatformError::Input(format!("failed to invoke ydotool: {e}")))?;
    if !status.success() {
        return Err(PlatformError::Input(format!("ydotool exited with status {status}")));
    }
    Ok(())
}

fn parse_mouse_button(name: Option<&str>) -> Result<Button, PlatformError> {
    match name.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("left") => Ok(Button::Left),
        Some("right") => Ok(Button::Right),
        Some("middle") => Ok(Button::Middle),
        Some(other) => Err(PlatformError::Input(format!("Unsupported mouse button: {other}"))),
    }
}

/// Maps Skydive key names (including cross-platform `cmd`/`super`/`ctrl` translation).
fn parse_key(name: &str) -> Result<Key, PlatformError> {
    if name == " " {
        return Ok(Key::Space);
    }
    let lower = name.trim().to_lowercase();
    let key = match lower.as_str() {
        "return" | "enter" => Key::Return,
        "tab" => Key::Tab,
        "space" => Key::Space,
        "backspace" => Key::Backspace,
        "delete" | "del" => Key::Delete,
        "escape" | "esc" => Key::Escape,
        "up" | "arrowup" => Key::UpArrow,
        "down" | "arrowdown" => Key::DownArrow,
        "left" | "arrowleft" => Key::LeftArrow,
        "right" | "arrowright" => Key::RightArrow,
        "home" => Key::Home,
        "end" => Key::End,
        "pageup" | "page_up" => Key::PageUp,
        "pagedown" | "page_down" => Key::PageDown,
        #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
        "insert" | "ins" => Key::Insert,
        "caps_lock" | "capslock" => Key::CapsLock,
        #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
        "print_screen" | "printscreen" | "prtsc" | "print" => Key::PrintScr,
        #[cfg(all(unix, not(target_os = "macos")))]
        "menu" | "context_menu" | "contextmenu" | "apps" => Key::LMenu,
        #[cfg(target_os = "windows")]
        "menu" | "context_menu" | "contextmenu" | "apps" => Key::Apps,
        "shift" => Key::Shift,
        "ctrl" | "control" => Key::Control,
        "alt" | "option" => Key::Alt,
        // On Linux & Windows, map macOS-centric `cmd`/`command` shortcuts to Control when appropriate,
        // while keeping explicit `super`/`meta`/`win` as Meta.
        "cmd" | "command" => {
            if cfg!(target_os = "macos") {
                Key::Meta
            } else {
                Key::Control
            }
        }
        "super" | "meta" | "win" => Key::Meta,
        "plus" => Key::Unicode('+'),
        "f1" => Key::F1,
        "f2" => Key::F2,
        "f3" => Key::F3,
        "f4" => Key::F4,
        "f5" => Key::F5,
        "f6" => Key::F6,
        "f7" => Key::F7,
        "f8" => Key::F8,
        "f9" => Key::F9,
        "f10" => Key::F10,
        "f11" => Key::F11,
        "f12" => Key::F12,
        s if s.chars().count() == 1 => Key::Unicode(s.chars().next().unwrap()),
        other => {
            return Err(PlatformError::Input(format!("Unsupported Skydive key: {other}")));
        }
    };
    Ok(key)
}

#[cfg(test)]
mod tests {
    use std::thread::ThreadId;

    use opendyv_protocol::{CommandPoint, parse_dsl_line};

    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum DriverEvent {
        Move { x: i32, y: i32, coord: Coordinate },
        Button { button: Button, direction: Direction },
        Scroll { length: i32, axis: Axis },
        Text(String),
        Key { key: Key, direction: Direction },
    }

    #[derive(Default)]
    struct MockDriverState {
        events: Vec<DriverEvent>,
        cursor: (i32, i32),
        unmapped_unicode_keys: Vec<char>,
        thread_ids: Vec<ThreadId>,
        in_tokio_runtime: Vec<bool>,
        fail_on_move: Option<String>,
        fail_on_key: Option<(Key, Direction, String)>,
        fail_on_button: Option<(Button, Direction, String)>,
        text_chunk_delay: Option<Duration>,
        key_press_delay: Option<Duration>,
    }

    struct MockDriver {
        state: Arc<Mutex<MockDriverState>>,
    }

    impl MockDriver {
        fn record_thread(&self) {
            let mut st = self.state.lock().unwrap();
            st.thread_ids.push(thread::current().id());
            st.in_tokio_runtime.push(tokio::runtime::Handle::try_current().is_ok());
        }
    }

    impl InputDriver for MockDriver {
        fn move_mouse(&mut self, x: i32, y: i32, coordinate: Coordinate) -> Result<(), PlatformError> {
            self.record_thread();
            let mut st = self.state.lock().unwrap();
            if let Some(err) = st.fail_on_move.take() {
                return Err(PlatformError::Input(err));
            }
            st.events.push(DriverEvent::Move { x, y, coord: coordinate });
            Ok(())
        }

        fn location(&self) -> Result<(i32, i32), PlatformError> {
            Ok(self.state.lock().unwrap().cursor)
        }

        fn button(&mut self, button: Button, direction: Direction) -> Result<(), PlatformError> {
            self.record_thread();
            let mut st = self.state.lock().unwrap();
            if let Some((b, d, err)) = &st.fail_on_button
                && *b == button
                && *d == direction
            {
                let err = err.clone();
                st.fail_on_button = None;
                return Err(PlatformError::Input(err));
            }
            st.events.push(DriverEvent::Button { button, direction });
            Ok(())
        }

        fn scroll(&mut self, length: i32, axis: Axis) -> Result<(), PlatformError> {
            self.record_thread();
            let mut st = self.state.lock().unwrap();
            st.events.push(DriverEvent::Scroll { length, axis });
            Ok(())
        }

        fn text(&mut self, text: &str) -> Result<(), PlatformError> {
            self.record_thread();
            let delay = {
                let mut st = self.state.lock().unwrap();
                st.events.push(DriverEvent::Text(text.to_string()));
                st.text_chunk_delay
            };
            if let Some(delay) = delay {
                thread::sleep(delay);
            }
            Ok(())
        }

        fn key(&mut self, key: Key, direction: Direction) -> Result<(), PlatformError> {
            self.record_thread();
            let delay = {
                let mut st = self.state.lock().unwrap();
                if let Some((k, d, err)) = &st.fail_on_key
                    && *k == key
                    && *d == direction
                {
                    let err = err.clone();
                    st.fail_on_key = None;
                    return Err(PlatformError::Input(err));
                }
                st.events.push(DriverEvent::Key { key, direction });
                if direction == Direction::Press { st.key_press_delay } else { None }
            };
            if let Some(delay) = delay {
                thread::sleep(delay);
            }
            Ok(())
        }

        fn supports_split_key_click(&self, key: Key) -> bool {
            match key {
                Key::Unicode(c) => !self.state.lock().unwrap().unmapped_unicode_keys.contains(&c),
                _ => true,
            }
        }
    }

    fn test_display() -> DisplayInfo {
        DisplayInfo {
            id: 1,
            name: "Test".into(),
            x: 100,
            y: 50,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: true,
        }
    }

    fn mock_executor_with_bounds(
        dry_run: bool,
        x11_i16_bounds: bool,
    ) -> (DesktopCommandExecutor, Arc<Mutex<MockDriverState>>, Arc<AtomicBool>) {
        let state = Arc::new(Mutex::new(MockDriverState::default()));
        let factory_called = Arc::new(AtomicBool::new(false));
        let state_clone = Arc::clone(&state);
        let called_clone = Arc::clone(&factory_called);
        let factory: DriverFactory = Box::new(move || {
            called_clone.store(true, Ordering::SeqCst);
            Ok(Box::new(MockDriver { state: state_clone }))
        });
        let exec = DesktopCommandExecutor::new_with_driver_factory(
            ExecutorConfig { dry_run, display: test_display(), force_backend: Some(InputBackendKind::Enigo) },
            Arc::new(OverlayState::new()),
            factory,
            x11_i16_bounds,
        )
        .unwrap();
        (exec, state, factory_called)
    }

    fn mock_executor(dry_run: bool) -> (DesktopCommandExecutor, Arc<Mutex<MockDriverState>>, Arc<AtomicBool>) {
        mock_executor_with_bounds(dry_run, true)
    }

    #[test]
    fn parse_key_maps_delete_backspace_and_common_linux_keys() {
        assert_eq!(parse_key("delete").unwrap(), Key::Delete);
        assert_eq!(parse_key("DELETE").unwrap(), Key::Delete);
        assert_eq!(parse_key("del").unwrap(), Key::Delete);
        assert_eq!(parse_key("backspace").unwrap(), Key::Backspace);
        assert_eq!(parse_key("Backspace").unwrap(), Key::Backspace);
        assert_eq!(parse_key("caps_lock").unwrap(), Key::CapsLock);
        assert_eq!(parse_key("capslock").unwrap(), Key::CapsLock);
        assert_eq!(parse_key("page_up").unwrap(), Key::PageUp);
        assert_eq!(parse_key("page_down").unwrap(), Key::PageDown);
        assert_eq!(parse_key(" ").unwrap(), Key::Space);
        assert_eq!(parse_key("plus").unwrap(), Key::Unicode('+'));
        assert_eq!(parse_key("a").unwrap(), Key::Unicode('a'));
        assert_eq!(parse_key("A").unwrap(), Key::Unicode('a'));

        #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
        {
            assert_eq!(parse_key("insert").unwrap(), Key::Insert);
            assert_eq!(parse_key("ins").unwrap(), Key::Insert);
            assert_eq!(parse_key("print_screen").unwrap(), Key::PrintScr);
            assert_eq!(parse_key("printscreen").unwrap(), Key::PrintScr);
            assert_eq!(parse_key("prtsc").unwrap(), Key::PrintScr);
        }

        #[cfg(all(unix, not(target_os = "macos")))]
        {
            assert_eq!(parse_key("menu").unwrap(), Key::LMenu);
            assert_eq!(parse_key("context_menu").unwrap(), Key::LMenu);
            assert_eq!(parse_key("apps").unwrap(), Key::LMenu);
        }

        #[cfg(target_os = "windows")]
        {
            assert_eq!(parse_key("menu").unwrap(), Key::Apps);
        }

        assert!(parse_key("").is_err());
        assert!(parse_key("   ").is_err());
        assert!(parse_key("nonexistent_key").is_err());
    }

    #[test]
    fn scroll_pixels_convert_to_bounded_wheel_ticks() {
        assert_eq!(scroll_pixels_to_ticks(None).unwrap(), 0);
        assert_eq!(scroll_pixels_to_ticks(Some(0.0)).unwrap(), 0);
        assert_eq!(scroll_pixels_to_ticks(Some(-120.0)).unwrap(), -1);
        assert_eq!(scroll_pixels_to_ticks(Some(40.0)).unwrap(), 1);
        assert_eq!(scroll_pixels_to_ticks(Some(240.0)).unwrap(), 2);
        assert_eq!(scroll_pixels_to_ticks(Some(-15.0)).unwrap(), -1);
        assert_eq!(scroll_pixels_to_ticks(Some(-1_000_000.0)).unwrap(), -MAX_SCROLL_TICKS);
        assert!(scroll_pixels_to_ticks(Some(f64::NAN)).is_err());
        assert!(scroll_pixels_to_ticks(Some(f64::INFINITY)).is_err());
    }

    #[tokio::test]
    async fn dry_run_never_initializes_backend_or_emits_events() {
        let (exec, state, factory_called) = mock_executor(true);
        assert_eq!(exec.backend(), InputBackendKind::DryRun);
        assert!(!factory_called.load(Ordering::SeqCst));

        let commands = vec![
            parse_dsl_line("move 200,300").unwrap(),
            parse_dsl_line("click right").unwrap(),
            parse_dsl_line("hold left").unwrap(),
            parse_dsl_line("hold shift").unwrap(),
            parse_dsl_line("hotkey ctrl+c").unwrap(),
            parse_dsl_line("type secret").unwrap(),
            parse_dsl_line("press delete").unwrap(),
            parse_dsl_line("scroll -120,40").unwrap(),
            parse_dsl_line("release").unwrap(),
            CommandBody {
                from: Some(CommandPoint { x: 10.0, y: 20.0 }),
                to: Some(CommandPoint { x: 30.0, y: 40.0 }),
                ..CommandBody::empty(CommandKind::Drag)
            },
        ];

        for (i, cmd) in commands.iter().enumerate() {
            let res = exec.execute(&format!("cmd-{i}"), cmd).await;
            assert!(res.ok, "dry-run failed for {:?}", cmd.kind);
            assert_eq!(res.output.as_deref(), Some("dry-run"));
        }

        exec.release_all().await.unwrap();
        drop(exec);

        assert!(!factory_called.load(Ordering::SeqCst), "dry-run must never initialize driver factory");
        assert!(state.lock().unwrap().events.is_empty(), "dry-run must emit zero synthetic events");
    }

    #[tokio::test]
    async fn input_execution_runs_off_tokio_worker_threads() {
        let caller_thread = thread::current().id();
        let (exec, state, _) = mock_executor(false);

        let res = exec.execute("m1", &parse_dsl_line("move 200,300").unwrap()).await;
        assert!(res.ok);

        let st = state.lock().unwrap();
        assert_eq!(st.thread_ids.len(), 1);
        assert_ne!(st.thread_ids[0], caller_thread);
        assert!(!st.in_tokio_runtime[0], "driver call must not execute inside Tokio runtime thread");
    }

    #[tokio::test]
    async fn executes_full_x11_enigo_command_set() {
        let (exec, state, _) = mock_executor(false);

        // Move abs (pixel with display offset 100,50)
        assert!(exec.execute("1", &parse_dsl_line("move 200,300").unwrap()).await.ok);
        // Move rel
        let mut rel_move = CommandBody::empty(CommandKind::Move);
        rel_move.x = Some(15.0);
        rel_move.y = Some(-20.0);
        rel_move.relative = Some(true);
        assert!(exec.execute("2", &rel_move).await.ok);

        // Click left single, right double, middle triple
        assert!(exec.execute("3", &parse_dsl_line("click 10,20").unwrap()).await.ok);
        let mut dbl = CommandBody::empty(CommandKind::Click);
        dbl.button = Some("RIGHT".into());
        dbl.action = Some("double".into());
        assert!(exec.execute("4", &dbl).await.ok);
        let mut tri = CommandBody::empty(CommandKind::Click);
        tri.button = Some("middle".into());
        tri.action = Some("TRIPLE".into());
        assert!(exec.execute("5", &tri).await.ok);

        // Drag from -> to
        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.button = Some("right".into());
        drag.from = Some(CommandPoint { x: 10.0, y: 20.0 });
        drag.to = Some(CommandPoint { x: 40.0, y: 60.0 });
        assert!(exec.execute("6", &drag).await.ok);

        // Scroll +/- dy/dx (-120 px -> -1 tick, +40 px -> +1 tick)
        assert!(exec.execute("7", &parse_dsl_line("scroll -120,40").unwrap()).await.ok);

        // Text
        assert!(exec.execute("8", &parse_dsl_line("type hello").unwrap()).await.ok);

        // Press delete & backspace
        assert!(exec.execute("9", &parse_dsl_line("press delete").unwrap()).await.ok);
        assert!(exec.execute("10", &parse_dsl_line("press backspace").unwrap()).await.ok);

        // Hotkey
        assert!(exec.execute("11", &parse_dsl_line("hotkey ctrl+shift+a").unwrap()).await.ok);

        // Hold button and key, then release
        assert!(exec.execute("12", &parse_dsl_line("hold left").unwrap()).await.ok);
        assert!(exec.execute("13", &parse_dsl_line("hold alt").unwrap()).await.ok);
        assert!(exec.execute("14", &parse_dsl_line("release").unwrap()).await.ok);

        // Second release emits nothing
        assert!(exec.execute("15", &parse_dsl_line("release").unwrap()).await.ok);

        drop(exec);

        let mut expected = vec![
            DriverEvent::Move { x: 300, y: 350, coord: Coordinate::Abs },
            DriverEvent::Move { x: 15, y: -20, coord: Coordinate::Rel },
            DriverEvent::Move { x: 110, y: 70, coord: Coordinate::Abs },
            DriverEvent::Button { button: Button::Left, direction: Direction::Press },
            DriverEvent::Button { button: Button::Left, direction: Direction::Release },
            DriverEvent::Button { button: Button::Right, direction: Direction::Press },
            DriverEvent::Button { button: Button::Right, direction: Direction::Release },
            DriverEvent::Button { button: Button::Right, direction: Direction::Press },
            DriverEvent::Button { button: Button::Right, direction: Direction::Release },
            DriverEvent::Button { button: Button::Middle, direction: Direction::Press },
            DriverEvent::Button { button: Button::Middle, direction: Direction::Release },
            DriverEvent::Button { button: Button::Middle, direction: Direction::Press },
            DriverEvent::Button { button: Button::Middle, direction: Direction::Release },
            DriverEvent::Button { button: Button::Middle, direction: Direction::Press },
            DriverEvent::Button { button: Button::Middle, direction: Direction::Release },
            DriverEvent::Move { x: 110, y: 70, coord: Coordinate::Abs },
            DriverEvent::Button { button: Button::Right, direction: Direction::Press },
            DriverEvent::Move { x: 140, y: 110, coord: Coordinate::Abs },
            DriverEvent::Button { button: Button::Right, direction: Direction::Release },
            DriverEvent::Scroll { length: -1, axis: Axis::Vertical },
            DriverEvent::Scroll { length: 1, axis: Axis::Horizontal },
            DriverEvent::Text("hello".into()),
            DriverEvent::Key { key: Key::Delete, direction: Direction::Press },
            DriverEvent::Key { key: Key::Delete, direction: Direction::Release },
            DriverEvent::Key { key: Key::Backspace, direction: Direction::Press },
            DriverEvent::Key { key: Key::Backspace, direction: Direction::Release },
            DriverEvent::Key { key: Key::Control, direction: Direction::Press },
            DriverEvent::Key { key: Key::Shift, direction: Direction::Press },
            DriverEvent::Key { key: Key::Unicode('a'), direction: Direction::Press },
            DriverEvent::Key { key: Key::Unicode('a'), direction: Direction::Release },
        ];
        #[cfg(all(unix, not(target_os = "macos")))]
        expected.push(DriverEvent::Key { key: Key::Shift, direction: Direction::Press });
        expected.extend([
            DriverEvent::Key { key: Key::Shift, direction: Direction::Release },
            DriverEvent::Key { key: Key::Control, direction: Direction::Release },
            DriverEvent::Button { button: Button::Left, direction: Direction::Press },
            DriverEvent::Key { key: Key::Alt, direction: Direction::Press },
            DriverEvent::Key { key: Key::Alt, direction: Direction::Release },
            DriverEvent::Button { button: Button::Left, direction: Direction::Release },
        ]);

        assert_eq!(state.lock().unwrap().events, expected);
    }

    #[tokio::test]
    async fn drag_releases_button_even_on_move_error() {
        let (exec, state, _) = mock_executor(false);
        state.lock().unwrap().fail_on_move = Some("synthetic move failure".into());

        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.button = Some("left".into());
        drag.to = Some(CommandPoint { x: 200.0, y: 200.0 });

        let res = exec.execute("drag-fail", &drag).await;
        assert!(!res.ok);
        assert!(res.error.as_deref().unwrap().contains("synthetic move failure"));

        // Follow-up release should emit nothing because drag already released the button.
        assert!(exec.execute("rel", &parse_dsl_line("release").unwrap()).await.ok);
        drop(exec);

        assert_eq!(
            state.lock().unwrap().events,
            vec![
                DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                DriverEvent::Button { button: Button::Left, direction: Direction::Release },
            ]
        );
    }

    #[tokio::test]
    async fn hotkey_preserves_previously_held_modifiers_and_unwinds_partial_errors() {
        // Case 1: hotkey reuses already-held Shift and does not release it (re-asserting Shift on X11 after Unicode).
        {
            let (exec, state, _) = mock_executor(false);
            assert!(exec.execute("h1", &parse_dsl_line("hold shift").unwrap()).await.ok);
            assert!(exec.execute("hk", &parse_dsl_line("hotkey ctrl+shift+plus").unwrap()).await.ok);
            assert!(exec.execute("rel", &parse_dsl_line("release").unwrap()).await.ok);
            drop(exec);

            let mut expected = vec![
                DriverEvent::Key { key: Key::Shift, direction: Direction::Press },
                DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                DriverEvent::Key { key: Key::Unicode('+'), direction: Direction::Press },
                DriverEvent::Key { key: Key::Unicode('+'), direction: Direction::Release },
            ];
            #[cfg(all(unix, not(target_os = "macos")))]
            expected.push(DriverEvent::Key { key: Key::Shift, direction: Direction::Press });
            expected.extend([
                DriverEvent::Key { key: Key::Control, direction: Direction::Release },
                DriverEvent::Key { key: Key::Shift, direction: Direction::Release },
            ]);
            assert_eq!(state.lock().unwrap().events, expected);
        }

        // Case 2: failure on second modifier press releases first modifier.
        {
            let (exec, state, _) = mock_executor(false);
            state.lock().unwrap().fail_on_key = Some((Key::Shift, Direction::Press, "shift press failed".into()));

            let res = exec.execute("hk1", &parse_dsl_line("hotkey ctrl+shift+a").unwrap()).await;
            assert!(!res.ok);
            assert!(res.error.as_deref().unwrap().contains("shift press failed"));
            drop(exec);

            assert_eq!(
                state.lock().unwrap().events,
                vec![
                    DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                    DriverEvent::Key { key: Key::Control, direction: Direction::Release },
                ]
            );
        }

        // Case 3: failure on final key press releases all newly acquired modifiers in reverse order.
        {
            let (exec, state, _) = mock_executor(false);
            state.lock().unwrap().fail_on_key = Some((Key::Delete, Direction::Press, "key press failed".into()));

            let res = exec.execute("hk2", &parse_dsl_line("hotkey ctrl+shift+delete").unwrap()).await;
            assert!(!res.ok);
            assert!(res.error.as_deref().unwrap().contains("key press failed"));
            tokio::task::spawn_blocking(move || drop(exec)).await.unwrap();

            assert_eq!(
                state.lock().unwrap().events,
                vec![
                    DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                    DriverEvent::Key { key: Key::Shift, direction: Direction::Press },
                    DriverEvent::Key { key: Key::Shift, direction: Direction::Release },
                    DriverEvent::Key { key: Key::Control, direction: Direction::Release },
                ]
            );
        }
    }

    #[tokio::test]
    async fn cancelling_hotkey_mid_modifiers_skips_final_key_and_unwinds_modifiers() {
        let (exec, state, _) = mock_executor(false);
        state.lock().unwrap().key_press_delay = Some(Duration::from_millis(40));

        let _ = tokio::time::timeout(
            Duration::from_millis(20),
            exec.execute("hk-cancel", &parse_dsl_line("hotkey ctrl+shift+a").unwrap()),
        )
        .await;
        exec.release_all().await.unwrap();
        drop(exec);

        let events = state.lock().unwrap().events.clone();
        assert!(
            !events.iter().any(|e| matches!(e, DriverEvent::Key { key: Key::Unicode('a'), .. })),
            "cancelled hotkey must not press final key: {events:?}"
        );
        assert_eq!(
            events,
            vec![
                DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                DriverEvent::Key { key: Key::Control, direction: Direction::Release },
            ]
        );
    }

    #[tokio::test]
    async fn dropping_one_execute_future_does_not_cancel_unrelated_queued_request() {
        let (exec, state, _) = mock_executor(false);
        state.lock().unwrap().text_chunk_delay = Some(Duration::from_millis(30));
        let exec = Arc::new(exec);

        let mut text_cmd = CommandBody::empty(CommandKind::Text);
        text_cmd.text = Some("a".repeat(TEXT_CHUNK_CHARS * 6));
        let click_cmd = parse_dsl_line("click").unwrap();

        let text_handle = {
            let exec = Arc::clone(&exec);
            tokio::spawn(async move { exec.execute("t1", &text_cmd).await })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        let click_handle = {
            let exec = Arc::clone(&exec);
            tokio::spawn(async move { exec.execute("c1", &click_cmd).await })
        };
        tokio::time::sleep(Duration::from_millis(10)).await;
        text_handle.abort();
        let _ = text_handle.await;

        let click_res = click_handle.await.unwrap();
        assert!(click_res.ok, "unrelated queued click must succeed: {:?}", click_res.error);
        drop(exec);

        let events = state.lock().unwrap().events.clone();
        let text_chunks = events.iter().filter(|e| matches!(e, DriverEvent::Text(_))).count();
        assert!(text_chunks < 6, "dropped text request should stop early, got {text_chunks}");
        assert!(events.contains(&DriverEvent::Button { button: Button::Left, direction: Direction::Press }));
        assert!(events.contains(&DriverEvent::Button { button: Button::Left, direction: Direction::Release }));
    }

    #[tokio::test]
    async fn partial_click_or_press_failure_tracks_stuck_input_for_teardown() {
        let (exec, state, _) = mock_executor(false);
        state.lock().unwrap().fail_on_button = Some((Button::Left, Direction::Release, "up failed".into()));
        let click_res = exec.execute("c1", &parse_dsl_line("click").unwrap()).await;
        assert!(!click_res.ok);

        state.lock().unwrap().fail_on_key = Some((Key::Delete, Direction::Release, "key up failed".into()));
        let press_res = exec.execute("p1", &parse_dsl_line("press delete").unwrap()).await;
        assert!(!press_res.ok);

        exec.release_all().await.unwrap();
        tokio::task::spawn_blocking(move || drop(exec)).await.unwrap();

        assert_eq!(
            state.lock().unwrap().events,
            vec![
                DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                DriverEvent::Key { key: Key::Delete, direction: Direction::Press },
                DriverEvent::Key { key: Key::Delete, direction: Direction::Release },
                DriverEvent::Button { button: Button::Left, direction: Direction::Release },
            ]
        );
    }

    #[tokio::test]
    async fn cancelling_long_text_stops_between_chunks_and_prioritizes_release() {
        let (exec, state, _) = mock_executor(false);
        state.lock().unwrap().text_chunk_delay = Some(Duration::from_millis(25));

        assert!(exec.execute("h1", &parse_dsl_line("hold shift").unwrap()).await.ok);
        let long_text = "a".repeat(TEXT_CHUNK_CHARS * 10);
        let mut cmd = CommandBody::empty(CommandKind::Text);
        cmd.text = Some(long_text);

        let _ = tokio::time::timeout(Duration::from_millis(40), exec.execute("t1", &cmd)).await;
        exec.release_all().await.unwrap();
        drop(exec);

        let events = state.lock().unwrap().events.clone();
        let text_chunks = events.iter().filter(|e| matches!(e, DriverEvent::Text(_))).count();
        assert!(text_chunks < 10, "expected cancellation to stop before all 10 chunks, got {text_chunks}");
        assert_eq!(events.last(), Some(&DriverEvent::Key { key: Key::Shift, direction: Direction::Release }));
    }

    #[tokio::test]
    async fn text_with_nul_byte_rejects_before_emitting_any_chunk() {
        let (exec, state, _) = mock_executor(false);
        let mut cmd = CommandBody::empty(CommandKind::Text);
        cmd.text = Some("abcdefgh\0ijkl".into());

        let res = exec.execute("nul", &cmd).await;
        assert!(!res.ok);
        assert!(res.error.as_deref().unwrap().contains("NUL"));
        drop(exec);

        assert!(state.lock().unwrap().events.is_empty(), "must not emit prefix before NUL rejection");
    }

    #[tokio::test]
    async fn release_all_and_drop_deterministically_release_held_inputs() {
        // Explicit release_all clears held state so Drop emits nothing further.
        {
            let (exec, state, _) = mock_executor(false);
            assert!(exec.execute("h1", &parse_dsl_line("hold shift").unwrap()).await.ok);
            assert!(exec.execute("h2", &parse_dsl_line("hold left").unwrap()).await.ok);
            assert!(exec.execute("h3", &parse_dsl_line("hold x").unwrap()).await.ok);
            // Duplicate hold should not duplicate release.
            assert!(exec.execute("h4", &parse_dsl_line("hold left").unwrap()).await.ok);

            exec.release_all().await.unwrap();
            let count_after_release = state.lock().unwrap().events.len();
            drop(exec);

            let events = state.lock().unwrap().events.clone();
            assert_eq!(events.len(), count_after_release, "Drop must not emit duplicate releases");
            assert_eq!(
                events,
                vec![
                    DriverEvent::Key { key: Key::Shift, direction: Direction::Press },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                    DriverEvent::Key { key: Key::Unicode('x'), direction: Direction::Press },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                    DriverEvent::Key { key: Key::Unicode('x'), direction: Direction::Release },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Release },
                    DriverEvent::Key { key: Key::Shift, direction: Direction::Release },
                ]
            );
        }

        // Dropping without calling release_all still releases every held key and button.
        {
            let (exec, state, _) = mock_executor(false);
            assert!(exec.execute("h1", &parse_dsl_line("hold middle").unwrap()).await.ok);
            assert!(exec.execute("h2", &parse_dsl_line("hold delete").unwrap()).await.ok);
            tokio::task::spawn_blocking(move || drop(exec)).await.unwrap();

            assert_eq!(
                state.lock().unwrap().events,
                vec![
                    DriverEvent::Button { button: Button::Middle, direction: Direction::Press },
                    DriverEvent::Key { key: Key::Delete, direction: Direction::Press },
                    DriverEvent::Key { key: Key::Delete, direction: Direction::Release },
                    DriverEvent::Button { button: Button::Middle, direction: Direction::Release },
                ]
            );
        }
    }

    #[tokio::test]
    async fn drop_on_current_thread_runtime_does_not_block_and_worker_still_releases() {
        let (exec, state, _) = mock_executor(false);
        state.lock().unwrap().text_chunk_delay = Some(Duration::from_millis(80));
        assert!(exec.execute("h1", &parse_dsl_line("hold shift").unwrap()).await.ok);

        let mut cmd = CommandBody::empty(CommandKind::Text);
        cmd.text = Some("a".repeat(TEXT_CHUNK_CHARS * 4));
        let _ = tokio::time::timeout(Duration::from_millis(15), exec.execute("t1", &cmd)).await;

        let started = Instant::now();
        drop(exec);
        assert!(
            started.elapsed() < Duration::from_millis(40),
            "Drop on CurrentThread runtime must not block on worker join ({:?})",
            started.elapsed()
        );

        // Wait briefly for the detached worker thread to finish the in-flight chunk and release Shift.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if state.lock().unwrap().events.last()
                == Some(&DriverEvent::Key { key: Key::Shift, direction: Direction::Release })
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("worker did not release Shift after non-blocking Drop: {:?}", state.lock().unwrap().events);
    }

    #[tokio::test]
    async fn failed_release_still_attempts_remaining_held_inputs() {
        let (exec, state, _) = mock_executor(false);
        assert!(exec.execute("h1", &parse_dsl_line("hold shift").unwrap()).await.ok);
        assert!(exec.execute("h2", &parse_dsl_line("hold left").unwrap()).await.ok);

        state.lock().unwrap().fail_on_button = Some((Button::Left, Direction::Release, "button release failed".into()));

        let err = exec.release_all().await.unwrap_err();
        assert!(err.to_string().contains("button release failed"));

        // Shift was still released even though Left failed; Left remains tracked for Drop retry.
        tokio::task::spawn_blocking(move || drop(exec)).await.unwrap();

        assert_eq!(
            state.lock().unwrap().events,
            vec![
                DriverEvent::Key { key: Key::Shift, direction: Direction::Press },
                DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                DriverEvent::Key { key: Key::Shift, direction: Direction::Release },
                DriverEvent::Button { button: Button::Left, direction: Direction::Release },
            ]
        );
    }

    #[tokio::test]
    async fn validates_invalid_hold_button_and_coordinates() {
        let (exec, state, _) = mock_executor(false);

        let empty_hold = CommandBody::empty(CommandKind::Hold);
        assert!(!exec.execute("e1", &empty_hold).await.ok);

        let mut both_hold = CommandBody::empty(CommandKind::Hold);
        both_hold.button = Some("left".into());
        both_hold.key = Some("shift".into());
        assert!(!exec.execute("e2", &both_hold).await.ok);

        let mut bad_btn = CommandBody::empty(CommandKind::Click);
        bad_btn.button = Some("bogus".into());
        assert!(!exec.execute("e3", &bad_btn).await.ok);

        let mut nan_move = CommandBody::empty(CommandKind::Move);
        nan_move.x = Some(f64::NAN);
        nan_move.y = Some(10.0);
        assert!(!exec.execute("e4", &nan_move).await.ok);

        let mut bad_scroll = CommandBody::empty(CommandKind::Scroll);
        bad_scroll.dy = Some(f64::INFINITY);
        assert!(!exec.execute("e5", &bad_scroll).await.ok);

        let mut both_coords = CommandBody::empty(CommandKind::Move);
        both_coords.x = Some(10.0);
        both_coords.y = Some(20.0);
        both_coords.absolute = Some(true);
        both_coords.relative = Some(true);
        assert!(!exec.execute("e6", &both_coords).await.ok);

        // Reject relative offsets that would wrap in XTest's signed 16-bit motion fields.
        for (dx, dy) in [(65_546.0, 0.0), (65_516.0, 0.0), (0.0, -40_000.0)] {
            let mut rel_overflow = CommandBody::empty(CommandKind::Move);
            rel_overflow.x = Some(dx);
            rel_overflow.y = Some(dy);
            rel_overflow.relative = Some(true);
            assert!(!exec.execute("e7", &rel_overflow).await.ok, "expected rejection for ({dx}, {dy})");
        }

        assert!(state.lock().unwrap().events.is_empty(), "rejected commands must emit zero events");

        // Normalized (1.0, 1.0) clamps inside the selected display's inclusive bounds.
        let mut norm_edge = CommandBody::empty(CommandKind::Move);
        norm_edge.x = Some(1.0);
        norm_edge.y = Some(1.0);
        assert!(exec.execute("e8", &norm_edge).await.ok);
        drop(exec);

        assert_eq!(state.lock().unwrap().events, vec![DriverEvent::Move { x: 2019, y: 1129, coord: Coordinate::Abs }]);
    }

    #[tokio::test]
    async fn non_x11_backends_apply_checked_absolute_move_and_reject_cursor_overflow() {
        let (exec, state, _) = mock_executor_with_bounds(false, false);
        state.lock().unwrap().cursor = (100, 50);

        let mut rel_overflow = CommandBody::empty(CommandKind::Move);
        rel_overflow.x = Some(i32::MAX as f64);
        rel_overflow.y = Some(0.0);
        rel_overflow.relative = Some(true);
        assert!(!exec.execute("r0", &rel_overflow).await.ok);

        let mut rel_large = CommandBody::empty(CommandKind::Move);
        rel_large.x = Some(40_000.0);
        rel_large.y = Some(-40_000.0);
        rel_large.relative = Some(true);
        assert!(exec.execute("r1", &rel_large).await.ok);
        tokio::task::spawn_blocking(move || drop(exec)).await.unwrap();

        assert_eq!(
            state.lock().unwrap().events,
            vec![DriverEvent::Move { x: 40_100, y: -39_950, coord: Coordinate::Abs }]
        );
    }

    #[tokio::test]
    async fn unmapped_unicode_key_uses_single_click_and_preserves_key_identity() {
        let (exec, state, _) = mock_executor(false);
        state.lock().unwrap().unmapped_unicode_keys.push('é');

        assert!(exec.execute("h1", &parse_dsl_line("hold a").unwrap()).await.ok);
        assert!(exec.execute("p1", &parse_dsl_line("press a").unwrap()).await.ok);
        assert!(exec.execute("p2", &parse_dsl_line("press é").unwrap()).await.ok);
        // Holding `a` then pressing `a` cleared `Key::Unicode('a')`, so release_all emits nothing.
        exec.release_all().await.unwrap();
        tokio::task::spawn_blocking(move || drop(exec)).await.unwrap();

        assert_eq!(
            state.lock().unwrap().events,
            vec![
                DriverEvent::Key { key: Key::Unicode('a'), direction: Direction::Press },
                DriverEvent::Key { key: Key::Unicode('a'), direction: Direction::Press },
                DriverEvent::Key { key: Key::Unicode('a'), direction: Direction::Release },
                DriverEvent::Key { key: Key::Unicode('é'), direction: Direction::Click },
            ]
        );
    }

    #[tokio::test]
    async fn execute_cancellable_skips_unstarted_overlay_changes_when_already_cancelled() {
        let overlay = Arc::new(OverlayState::new());
        let mut seed = CommandBody::empty(CommandKind::Label);
        seed.drawing_id = Some("seed".into());
        seed.text = Some("seeded".into());
        overlay.apply_command(&seed);

        let exec = DesktopCommandExecutor::new(
            ExecutorConfig { dry_run: true, display: test_display(), force_backend: None },
            Arc::clone(&overlay),
        )
        .unwrap();

        let mut draw_cmd = CommandBody::empty(CommandKind::Box);
        draw_cmd.drawing_id = Some("drawn".into());
        draw_cmd.origin = Some(CommandPoint { x: 10.0, y: 20.0 });
        draw_cmd.to = Some(CommandPoint { x: 110.0, y: 120.0 });
        let clear_cmd = CommandBody::empty(CommandKind::ClearAnnotations);

        let (_tx, cancelled) = tokio::sync::watch::channel(true);
        let draw_res = exec.execute_cancellable("draw-cancelled", &draw_cmd, Some(&cancelled)).await;
        assert!(!draw_res.ok);
        assert!(draw_res.error.as_deref().unwrap_or_default().contains("input command cancelled"));
        let snapshot = overlay.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert!(matches!(
            &snapshot[0],
            crate::OverlayDrawable::Label { id, text, .. } if id.as_deref() == Some("seed") && text == "seeded"
        ));

        let clear_res = exec.execute_cancellable("clear-cancelled", &clear_cmd, Some(&cancelled)).await;
        assert!(!clear_res.ok);
        assert!(clear_res.error.as_deref().unwrap_or_default().contains("input command cancelled"));
        let snapshot = overlay.snapshot();
        assert_eq!(snapshot.len(), 1);
        assert!(matches!(
            &snapshot[0],
            crate::OverlayDrawable::Label { id, text, .. } if id.as_deref() == Some("seed") && text == "seeded"
        ));

        let (_tx2, active) = tokio::sync::watch::channel(false);
        let draw_ok = exec.execute_cancellable("draw-ok", &draw_cmd, Some(&active)).await;
        assert!(draw_ok.ok);
        let snapshot = overlay.snapshot();
        assert_eq!(snapshot.len(), 2);
        assert!(matches!(
            &snapshot[1],
            crate::OverlayDrawable::Rect { id, .. } if id.as_deref() == Some("drawn")
        ));

        let clear_ok = exec.execute_cancellable("clear-ok", &clear_cmd, Some(&active)).await;
        assert!(clear_ok.ok);
        assert!(overlay.snapshot().is_empty());
    }
}
