use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use enigo::{Axis, Button, Coordinate, Direction, Enigo, Key, Keyboard, Mouse, Settings};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;
use tracing::{debug, info, warn};
use unicode_segmentation::UnicodeSegmentation;

use opendyv_protocol::{CommandBody, CommandExecutionResult, CommandKind, CommandTiming};

use crate::desktop::{DesktopAccess, DesktopHook, SessionDesktop};
#[cfg(target_os = "linux")]
use crate::display::DisplayWarnings;
use crate::display::{DisplayCoordinateSpace, DisplayInfo, PictureSize};
use crate::lens::{LensInputGuard, LensReleaseHook, LensSlot};
use crate::overlay::{OverlayError, OverlayOutcome, OverlayState, point_summary};
use crate::privacy::CurtainHook;
use crate::{DisplayServer, PlatformError, detect_display_server};

mod consent;
mod gate;
mod signal_keys;
#[cfg(target_os = "linux")]
mod x11_pointer;

use consent::Consent;
pub use consent::{ConfirmationRequest, InputApproval, InputOutcome};
pub(crate) use gate::Approval;
#[cfg(target_os = "linux")]
pub(crate) use gate::GrabCheck;
pub use gate::{BlockDetail, BlockReason, FOCUS_SETTLE, InputPrivacy};
use gate::{GateInput, Held, Pointer, PrivacyGate};
use signal_keys::{SignalKeys, TtySignals};
#[cfg(target_os = "linux")]
use x11_pointer::X11PointerRoute;

/// Standard pixels per discrete X11 mouse wheel detent (`WHEEL_DELTA` = 120 px).
const PIXELS_PER_SCROLL_TICK: f64 = 120.0;
/// Upper bound on wheel ticks emitted by a single scroll command.
pub(crate) const MAX_SCROLL_TICKS: i32 = 100;
const TEXT_CHUNK_GRAPHEMES: usize = 8;
/// How often an idle input worker checks whether the backend let go of keys that keep this
/// terminal's signal keys off.
const HELD_KEYS_RECHECK: Duration = Duration::from_millis(250);
const WINDOWS_POLL: Duration = Duration::from_millis(10);
/// Maximum scroll ticks emitted per driver call so large scrolls stay interruptible on cancel.
const SCROLL_CHUNK_TICKS: i32 = 4;
/// Maximum cleanup attempts per held input before retiring it from retry tracking.
/// Allows an initial release attempt plus one retry so transient errors recover while repeated
/// cancel -> shutdown -> drop cleanup stays bounded against a stalled backend.
#[cfg(any(target_os = "linux", test))]
pub(crate) const MAX_HELD_RELEASE_ATTEMPTS: u8 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InputBackendKind {
    Enigo,
    LinuxWaylandPortal,
    LinuxGhost,
    LinuxYdotool,
    LinuxPerfuncted,
    Unavailable,
    DryRun,
}

pub(crate) type CommandCancellation<'a> = Option<&'a tokio::sync::watch::Receiver<bool>>;

fn is_command_cancelled(cancellation: CommandCancellation<'_>) -> bool {
    cancellation.is_some_and(|signal| *signal.borrow())
}

pub(crate) trait InputGuard {
    fn is_cancelled(&self) -> bool;

    fn check_cancelled(&self) -> Result<(), PlatformError> {
        if self.is_cancelled() {
            return Err(PlatformError::Input("input command cancelled".into()));
        }
        Ok(())
    }

    fn check_display(&self) -> Result<(), PlatformError> {
        Ok(())
    }

    fn check_desktop(&self) -> Result<(), PlatformError> {
        Ok(())
    }

    fn check_privacy(&self) -> Result<(), PlatformError> {
        Ok(())
    }

    /// How many graphemes of text one driver call may carry.
    fn text_graphemes(&self) -> usize {
        TEXT_CHUNK_GRAPHEMES
    }

    fn before_dispatch(&self) -> Result<(), PlatformError> {
        self.check_cancelled()?;
        self.check_desktop()?;
        self.check_display()?;
        self.check_privacy()?;
        self.check_desktop()?;
        self.check_cancelled()
    }

    /// Checks before a button press or scroll tick, which lands where the pointer is: at `at`,
    /// when the driver can read it.
    fn before_pointer_event(&self, _at: Option<(i32, i32)>) -> Result<(), PlatformError> {
        self.before_dispatch()
    }

    fn before_restore_hold(&self) -> Result<(), PlatformError> {
        self.before_dispatch()
    }
}

impl<F: Fn() -> bool> InputGuard for F {
    fn is_cancelled(&self) -> bool {
        self()
    }
}

pub(crate) async fn wait_for_command_cancellation(cancellation: CommandCancellation<'_>) {
    match cancellation {
        Some(cancellation) => {
            let _ = cancellation.clone().wait_for(|cancelled| *cancelled).await;
        }
        None => std::future::pending().await,
    }
}

pub(crate) fn select_input_backend(
    server: DisplayServer,
    perfuncted_opt_in: bool,
    portal_eis_available: bool,
    ydotool_bin_available: bool,
    ydotoold_socket_reachable: bool,
) -> InputBackendKind {
    if perfuncted_opt_in {
        return InputBackendKind::LinuxPerfuncted;
    }
    match server {
        DisplayServer::Wayland => {
            if portal_eis_available {
                InputBackendKind::LinuxWaylandPortal
            } else if ydotool_bin_available && ydotoold_socket_reachable {
                InputBackendKind::LinuxYdotool
            } else {
                InputBackendKind::Unavailable
            }
        }
        DisplayServer::X11 | DisplayServer::Windows | DisplayServer::MacOS => InputBackendKind::Enigo,
        DisplayServer::Headless => InputBackendKind::DryRun,
    }
}

pub fn detect_input_backend(server: DisplayServer) -> InputBackendKind {
    let perfuncted_opt_in =
        cfg!(target_os = "linux") && std::env::var("OPENDYV_INPUT_BACKEND").as_deref() == Ok("perfuncted");
    if perfuncted_opt_in {
        return InputBackendKind::LinuxPerfuncted;
    }
    if server != DisplayServer::Wayland {
        return select_input_backend(server, false, false, false, false);
    }

    #[cfg(target_os = "linux")]
    {
        if crate::wayland_portal::is_portal_eis_available() {
            return select_input_backend(server, false, true, false, false);
        }
        let ydotoold_sock = crate::ydotool::find_reachable_ydotoold_socket();
        let ydotool_bin = ydotoold_sock.as_deref().is_some_and(crate::ydotool::is_supported_ydotool_cli_available);
        select_input_backend(server, false, false, ydotool_bin, ydotoold_sock.is_some())
    }

    #[cfg(not(target_os = "linux"))]
    {
        select_input_backend(server, false, false, false, false)
    }
}

#[derive(Debug, Clone)]
pub struct ExecutorConfig {
    pub dry_run: bool,
    pub display: DisplayInfo,
    pub force_backend: Option<InputBackendKind>,
    pub ghost: Option<crate::ghost::GhostTarget>,
    pub privacy: Option<InputPrivacy>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct InvalidatedHolds {
    pub(crate) all: bool,
    pub(crate) keys: Vec<Key>,
    pub(crate) buttons: Vec<Button>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReleasePassKind {
    /// Standard release pass (`release` command, `release_all`, cancel, `shutdown`).
    /// Runs at most one cleanup pass so later lifecycle steps can retry after recovery.
    Standard,
    /// Final worker teardown on `Drop`. May spend remaining cleanup budget retrying transiently
    /// failed eligible holds before the worker thread exits.
    FinalTeardown,
}

#[derive(Debug, Default)]
pub(crate) struct ReleaseOutcome {
    pub(crate) released: Vec<HeldInput>,
    /// Held inputs that were actually dispatched to the driver and failed, paired with how many
    /// failed attempts occurred during this call. Budget-skipped inputs are not included.
    pub(crate) failed_attempts: Vec<(HeldInput, u8)>,
    pub(crate) first_error: Option<PlatformError>,
    /// True when the session desktop switched away before or during held-input cleanup and
    /// remaining releases were deferred until the original desktop returns.
    pub(crate) desktop_paused: bool,
}

pub(crate) trait InputDriver {
    fn move_mouse(&mut self, x: i32, y: i32, coordinate: Coordinate) -> Result<(), PlatformError>;
    fn location(&self) -> Result<(i32, i32), PlatformError>;
    fn button(&mut self, button: Button, direction: Direction) -> Result<(), PlatformError>;
    fn scroll(&mut self, length: i32, axis: Axis) -> Result<(), PlatformError>;
    fn validate_text(&self, text: &str) -> Result<(), PlatformError> {
        if text.contains('\0') {
            return Err(PlatformError::Input("text command cannot contain NUL bytes".into()));
        }
        Ok(())
    }
    fn text(&mut self, text: &str) -> Result<(), PlatformError>;
    fn key(&mut self, key: Key, direction: Direction) -> Result<(), PlatformError>;

    /// Multi-step drivers check before each action. A successful press must return Ok even
    /// if cancelled during dispatch so the executor can track and release it. Cleanup uses
    /// the unconditional methods above.
    fn move_mouse_cancellable(
        &mut self,
        x: i32,
        y: i32,
        coordinate: Coordinate,
        guard: &dyn InputGuard,
    ) -> Result<(), PlatformError> {
        guard.before_dispatch()?;
        self.move_mouse(x, y, coordinate)
    }

    fn location_cancellable(&self, guard: &dyn InputGuard) -> Result<(i32, i32), PlatformError> {
        guard.check_cancelled()?;
        guard.check_desktop()?;
        self.location()
    }

    fn button_cancellable(
        &mut self,
        button: Button,
        direction: Direction,
        guard: &dyn InputGuard,
    ) -> Result<(), PlatformError> {
        guard.before_pointer_event(self.location().ok())?;
        self.button(button, direction)
    }

    fn scroll_cancellable(&mut self, length: i32, axis: Axis, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        guard.before_dispatch()?;
        self.scroll(length, axis)
    }

    fn validate_text_cancellable(&self, text: &str, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        guard.check_cancelled()?;
        guard.check_desktop()?;
        self.validate_text(text)
    }

    fn text_cancellable(&mut self, text: &str, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        guard.before_dispatch()?;
        self.text(text)
    }

    fn key_cancellable(&mut self, key: Key, direction: Direction, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        guard.before_dispatch()?;
        self.key(key, direction)
    }

    /// Returns true if `key` maps to a native press/release key on this backend, or false if the
    /// backend requires an atomic `Direction::Click` (e.g. Windows unmapped `Key::Unicode` or
    /// shifted evdev/EIS keys).
    /// Whether a key reaches the desktop as the character it names in the desktop's keyboard layout,
    /// rather than as the key in its place on a US-QWERTY keyboard.
    fn keys_follow_layout(&self) -> bool {
        true
    }

    fn supports_split_key_click(&self, _key: Key) -> bool {
        true
    }

    /// Returns true if `move_mouse(_, _, Coordinate::Rel)` is natively supported without querying
    /// global cursor position via `location()`.
    fn supports_native_relative_move(&self) -> bool {
        false
    }

    /// Returns true on Linux X11 `libxdo` where releasing a shifted Unicode keysym implicitly
    /// drops held Shift and requires re-asserting `Key::Shift`.
    fn needs_shift_reassert_after_unicode_click(&self) -> bool {
        false
    }

    /// Returns true if the held-button segment of an absolute drag must be emitted as a relative
    /// delta from `from` to `to` (e.g. `ydotool 1.0.4`, whose `--absolute` resets via the corner).
    fn drag_uses_relative_segment(&self) -> bool {
        false
    }

    /// Reports the exact held keys and buttons neutralized by the compositor (e.g. an EIS device
    /// pause/destroy or transport teardown) so `HeldState` drops only the affected device's holds
    /// without clearing holds owned by other active devices.
    fn take_invalidated_holds(&mut self) -> InvalidatedHolds {
        InvalidatedHolds::default()
    }

    /// Optional maximum cleanup attempts per held input before stopping retries (keeping the
    /// unresolved hold recorded so subsequent `release_all` calls fail closed and guards such as
    /// `has_any_button_held` remain accurate). `None` preserves unlimited retries.
    fn max_release_attempts(&self) -> Option<u8> {
        None
    }

    /// Returns true if the driver still tracks an uncertain mouse button hold (e.g. a failed
    /// `ydotool` press whose cleanup has not yet succeeded).
    fn has_uncertain_button_hold(&self) -> bool {
        false
    }

    /// Returns true if the driver still tracks an uncertain hold for `key` (or its physical key
    /// alias) from a failed press whose cleanup has not yet succeeded.
    fn has_uncertain_key_hold(&self, _key: Key) -> bool {
        false
    }

    /// Returns true if the driver still tracks any uncertain modifier hold (Shift, Control, Alt,
    /// Meta, CapsLock) that could combine into a subsequent hotkey chord.
    fn has_any_uncertain_modifier_hold(&self) -> bool {
        false
    }

    fn has_any_uncertain_hold(&self) -> bool {
        self.has_uncertain_button_hold() || self.has_any_uncertain_modifier_hold()
    }

    /// Returns true when releasing `released` physically releases `tracked` as well
    /// (for example `=` and `+` both share Linux evdev `KEY_EQUAL` under `ydotool`).
    fn release_clears_hold(&self, released: HeldInput, tracked: HeldInput) -> bool {
        released == tracked
    }

    /// Returns true when `key` can reuse an already-confirmed physical-key hold without
    /// violating backend modifier preconditions (for example shifted `+` under `ydotool`
    /// requires Shift to be held).
    fn can_reuse_physical_key_hold(&self, _key: Key) -> bool {
        true
    }

    /// Releases eligible held `items` (each paired with its remaining retry attempts when capped,
    /// where `Some(0)` marks an already-exhausted hold passed only for physical-key alias
    /// reconciliation) in the given LIFO order along with any driver-side uncertain holds.
    ///
    /// Stops immediately without dispatching further releases whenever `desktop_paused()` becomes
    /// true, leaving unreleased items tracked for cleanup once the session desktop returns.
    ///
    /// Subprocess-backed drivers (such as `ydotool`) override this to batch contiguous compatible
    /// releases under a bounded total cleanup time budget.
    fn release_held(
        &mut self,
        items: &[(HeldInput, Option<u8>)],
        _pass_kind: ReleasePassKind,
        desktop_paused: &dyn Fn() -> bool,
    ) -> ReleaseOutcome {
        let mut outcome = ReleaseOutcome::default();
        for &(item, remaining) in items {
            if remaining == Some(0) {
                continue;
            }
            if desktop_paused() {
                outcome.desktop_paused = true;
                break;
            }
            let res = match item {
                HeldInput::Button(btn) => self.button(btn, Direction::Release),
                HeldInput::Key(key) => self.key(key, Direction::Release),
            };
            if desktop_paused() {
                outcome.desktop_paused = true;
                break;
            }
            match res {
                Ok(()) => outcome.released.push(item),
                Err(err) => {
                    warn!("Failed to release held input {item:?}: {err}");
                    outcome.failed_attempts.push((item, 1));
                    if outcome.first_error.is_none() {
                        outcome.first_error = Some(err);
                    }
                }
            }
        }
        outcome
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

    fn scroll_cancellable(&mut self, length: i32, axis: Axis, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        scroll_by_tick(self, length, axis, guard)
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

    #[cfg(all(unix, not(target_os = "macos")))]
    fn supports_native_relative_move(&self) -> bool {
        true
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn needs_shift_reassert_after_unicode_click(&self) -> bool {
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CoordMode {
    /// Linux X11 XTest: physical root coordinates, signed 16-bit motion bounds, native relative move.
    X11I16,
    /// Windows / macOS Enigo: native display coordinates, relative move computed via `location()`.
    CursorAbsoluteFallback,
    /// Wayland Portal/EIS: logical `xdg-output` coordinates, native relative move.
    WaylandLogical,
    /// Wayland `ydotool` (`/dev/uinput`): physical coordinates scaled by HiDPI `scale_factor`, native relative move.
    WaylandYdotoolPhysical,
}

impl CoordMode {
    fn layout(self) -> (InputBackendKind, DisplayCoordinateSpace) {
        use DisplayCoordinateSpace::{Logical, Physical};
        match self {
            Self::X11I16 => (InputBackendKind::Enigo, Physical),
            Self::CursorAbsoluteFallback => {
                (InputBackendKind::Enigo, if cfg!(target_os = "macos") { Logical } else { Physical })
            }
            Self::WaylandLogical => (InputBackendKind::LinuxWaylandPortal, Logical),
            Self::WaylandYdotoolPhysical => (InputBackendKind::LinuxYdotool, Logical),
        }
    }
}

pub(crate) type DiscoverDisplays = Arc<dyn Fn() -> Result<crate::DisplayDiscovery, PlatformError> + Send + Sync>;

#[cfg(target_os = "linux")]
fn linux_input_discovery(
    query: impl Fn(&mut DisplayWarnings) -> Result<crate::DisplayDiscovery, PlatformError> + Send + Sync + 'static,
) -> DiscoverDisplays {
    let warnings = Mutex::new(DisplayWarnings::default());
    Arc::new(move || query(&mut warnings.lock().unwrap_or_else(|err| err.into_inner())))
}

struct SessionInput<'a> {
    request_dropped: &'a dyn Fn() -> bool,
    teardown: &'a dyn Fn() -> bool,
    display: &'a DisplayInfo,
    desktop: &'a SessionDesktop,
    desktop_generation: u64,
    mode: CoordMode,
    discover: &'a DiscoverDisplays,
    approval: Option<&'a Approval<'a>>,
}

impl InputGuard for SessionInput<'_> {
    fn is_cancelled(&self) -> bool {
        (self.request_dropped)() || (self.teardown)()
    }

    fn check_desktop(&self) -> Result<(), PlatformError> {
        let state = self.desktop.poll();
        if state.access == DesktopAccess::SwitchedAway || state.generation != self.desktop_generation {
            return Err(PlatformError::DesktopPaused);
        }
        Ok(())
    }

    fn check_display(&self) -> Result<(), PlatformError> {
        let (backend, space) = self.mode.layout();
        (self.discover)()?.check_input_display(self.display, backend, space)
    }

    fn check_privacy(&self) -> Result<(), PlatformError> {
        self.approval.map_or(Ok(()), Approval::confirm)
    }

    fn before_pointer_event(&self, at: Option<(i32, i32)>) -> Result<(), PlatformError> {
        self.before_dispatch()?;
        self.approval.map_or(Ok(()), |approval| approval.confirm_at(at))
    }

    fn text_graphemes(&self) -> usize {
        if self.approval.is_some_and(Approval::window_rules) { 1 } else { TEXT_CHUNK_GRAPHEMES }
    }

    fn before_restore_hold(&self) -> Result<(), PlatformError> {
        // Dropping one request leaves earlier holds active until session cleanup.
        Self { request_dropped: &|| false, ..*self }.before_dispatch()
    }
}

pub(crate) type DriverFactory =
    Box<dyn FnOnce(Arc<AtomicBool>) -> Result<(Box<dyn InputDriver>, CoordMode), PlatformError> + Send + 'static>;

/// How the input worker sends X11 pointer input under a server grab while window rules are
/// active.
#[derive(Default)]
struct GrabRoute {
    #[cfg(target_os = "linux")]
    x11: Option<X11PointerRoute>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeldInput {
    Button(Button),
    Key(Key),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrackedHeldInput {
    input: HeldInput,
    failed_release_attempts: u8,
    release_uncertain: bool,
}

pub(crate) fn is_modifier_key(key: Key) -> bool {
    matches!(
        key,
        Key::Shift
            | Key::LShift
            | Key::RShift
            | Key::Control
            | Key::LControl
            | Key::RControl
            | Key::Alt
            | Key::Option
            | Key::Meta
            | Key::CapsLock
    )
}

#[derive(Debug, Default)]
struct HeldState {
    items: Vec<TrackedHeldInput>,
}

impl HeldState {
    fn is_key_confirmed_held(&self, key: Key) -> bool {
        self.items.iter().any(|entry| entry.input == HeldInput::Key(key) && !entry.release_uncertain)
    }

    fn is_key_confirmed_held_on_driver(&self, driver: &dyn InputDriver, key: Key) -> bool {
        driver.can_reuse_physical_key_hold(key)
            && self.items.iter().any(|entry| {
                !entry.release_uncertain
                    && entry.failed_release_attempts == 0
                    && driver.release_clears_hold(HeldInput::Key(key), entry.input)
            })
    }

    fn is_key_release_uncertain(&self, driver: &dyn InputDriver, key: Key) -> bool {
        self.items
            .iter()
            .any(|entry| entry.release_uncertain && driver.release_clears_hold(HeldInput::Key(key), entry.input))
    }

    fn has_any_uncertain_modifier(&self) -> bool {
        self.items
            .iter()
            .any(|entry| entry.release_uncertain && matches!(entry.input, HeldInput::Key(k) if is_modifier_key(k)))
    }

    /// The keys held down, counting a modifier whose hold the driver is unsure of as Control and
    /// Alt.
    fn keys(&self, driver: &dyn InputDriver) -> Vec<Key> {
        let mut keys: Vec<Key> = self
            .items
            .iter()
            .filter_map(|entry| match entry.input {
                HeldInput::Key(key) => Some(key),
                HeldInput::Button(_) => None,
            })
            .collect();
        if driver.has_any_uncertain_modifier_hold() {
            keys.extend([Key::Control, Key::Alt]);
        }
        keys
    }

    fn has_any_button_held(&self) -> bool {
        self.items.iter().any(|entry| matches!(entry.input, HeldInput::Button(_)))
    }

    fn record_down(&mut self, item: HeldInput) {
        if let Some(existing) = self.items.iter_mut().find(|entry| entry.input == item) {
            existing.failed_release_attempts = 0;
            existing.release_uncertain = false;
        } else {
            self.items.push(TrackedHeldInput { input: item, failed_release_attempts: 0, release_uncertain: false });
        }
    }

    fn record_button_down(&mut self, button: Button) {
        self.record_down(HeldInput::Button(button));
    }

    fn record_button_up(&mut self, button: Button) {
        self.items.retain(|entry| entry.input != HeldInput::Button(button));
    }

    fn record_key_down_on_driver(&mut self, driver: &dyn InputDriver, key: Key) {
        let item = HeldInput::Key(key);
        // Retire only stale uncertain/failed logical aliases sharing the same physical key
        // (preserving already-confirmed holds so hotkey unwind never drops an explicit hold).
        self.items.retain(|entry| {
            entry.input == item
                || !driver.release_clears_hold(item, entry.input)
                || (!entry.release_uncertain && entry.failed_release_attempts == 0)
        });
        if let Some(existing) = self.items.iter_mut().find(|entry| entry.input == item) {
            existing.failed_release_attempts = 0;
            existing.release_uncertain = false;
        } else {
            self.items.push(TrackedHeldInput { input: item, failed_release_attempts: 0, release_uncertain: false });
        }
    }

    fn record_key_up_on_driver(&mut self, driver: &dyn InputDriver, key: Key) {
        self.items.retain(|entry| !driver.release_clears_hold(HeldInput::Key(key), entry.input));
    }

    fn record_release_uncertain(&mut self, item: HeldInput) {
        if let Some(existing) = self.items.iter_mut().find(|entry| entry.input == item) {
            existing.release_uncertain = true;
        }
    }

    fn mark_all_release_uncertain(&mut self) {
        for entry in &mut self.items {
            entry.release_uncertain = true;
        }
    }

    fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    fn apply_invalidation(&mut self, invalidated: InvalidatedHolds) {
        if invalidated.all {
            self.items.clear();
            return;
        }
        if invalidated.keys.is_empty() && invalidated.buttons.is_empty() {
            return;
        }
        self.items.retain(|entry| match entry.input {
            HeldInput::Key(k) => !invalidated.keys.contains(&k),
            HeldInput::Button(b) => !invalidated.buttons.contains(&b),
        });
    }

    fn snapshot_reverse_with_remaining(&self, max_attempts: Option<u8>) -> Vec<(HeldInput, Option<u8>)> {
        self.items
            .iter()
            .rev()
            .map(|entry| {
                let remaining = max_attempts.map(|limit| limit.max(1).saturating_sub(entry.failed_release_attempts));
                (entry.input, remaining)
            })
            .collect()
    }

    fn has_exhausted_holds(&self, max_attempts: Option<u8>) -> bool {
        let Some(limit) = max_attempts else {
            return false;
        };
        let limit = limit.max(1);
        self.items.iter().any(|entry| entry.failed_release_attempts >= limit)
    }

    fn record_release_pass(&mut self, outcome: &ReleaseOutcome) {
        self.items.retain(|entry| !outcome.released.contains(&entry.input));
        for &(input, attempts) in &outcome.failed_attempts {
            if let Some(entry) = self.items.iter_mut().find(|entry| entry.input == input) {
                entry.failed_release_attempts = entry.failed_release_attempts.saturating_add(attempts);
                entry.release_uncertain = true;
            }
        }
    }
}

enum WorkerRequest {
    Execute {
        teardown_epoch: u64,
        cancellation: Option<tokio::sync::watch::Receiver<bool>>,
        cmd: Box<CommandBody>,
        consent: Consent,
        lens: Option<u64>,
        reply: oneshot::Sender<Result<Option<String>, PlatformError>>,
    },
    ValidateText {
        teardown_epoch: u64,
        cancellation: Option<tokio::sync::watch::Receiver<bool>>,
        text: String,
        reply: oneshot::Sender<Result<(), PlatformError>>,
    },
    ReleaseAll {
        reply: oneshot::Sender<Result<(), PlatformError>>,
        lens_ack: Option<(Arc<LensSlot>, u64)>,
    },
    Shutdown,
}

struct WorkerSignals {
    discover: DiscoverDisplays,
    desktop: SessionDesktop,
    teardown_epoch: Arc<AtomicU64>,
    shutdown_flag: Arc<AtomicBool>,
    driver_initialized: Arc<AtomicBool>,
    signal_keys: SignalKeys,
}

struct InputWorker {
    tx: Mutex<Option<mpsc::Sender<WorkerRequest>>>,
    join: Mutex<Option<JoinHandle<()>>>,
    teardown_epoch: Arc<AtomicU64>,
    shutdown_flag: Arc<AtomicBool>,
    driver_initialized: Arc<AtomicBool>,
}

impl InputWorker {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        backend: InputBackendKind,
        display: DisplayInfo,
        driver_factory: DriverFactory,
        coord_mode: CoordMode,
        discover: DiscoverDisplays,
        desktop: SessionDesktop,
        signal_keys: SignalKeys,
        gate: Option<Arc<PrivacyGate>>,
        grab: GrabRoute,
    ) -> Result<Self, PlatformError> {
        let (tx, rx) = mpsc::channel::<WorkerRequest>();
        let teardown_epoch = Arc::new(AtomicU64::new(0));
        let shutdown_flag = Arc::new(AtomicBool::new(false));
        let driver_initialized = Arc::new(AtomicBool::new(false));
        let signals = WorkerSignals {
            discover,
            desktop,
            teardown_epoch: Arc::clone(&teardown_epoch),
            shutdown_flag: Arc::clone(&shutdown_flag),
            driver_initialized: Arc::clone(&driver_initialized),
            signal_keys,
        };
        let handle = thread::Builder::new()
            .name("opendyv-input".into())
            .spawn(move || run_input_worker(backend, display, driver_factory, coord_mode, gate, grab, rx, signals))
            .map_err(|e| PlatformError::Input(format!("failed to spawn input worker thread: {e}")))?;

        Ok(Self {
            tx: Mutex::new(Some(tx)),
            join: Mutex::new(Some(handle)),
            teardown_epoch,
            shutdown_flag,
            driver_initialized,
        })
    }

    fn current_epoch(&self) -> u64 {
        self.teardown_epoch.load(Ordering::Acquire)
    }

    fn cancel_all_for_teardown(&self) {
        self.teardown_epoch.fetch_add(1, Ordering::SeqCst);
    }

    /// Queues a release of what the worker holds, without waiting. Input already running stops at
    /// the gate's next check, which refuses it with `curtain_active`.
    fn release_on_curtain(&self) -> impl Fn() + Send + Sync + 'static {
        let tx = self.tx.lock().ok().and_then(|tx| tx.clone());
        move || {
            if let Some(tx) = &tx {
                let (reply, _) = oneshot::channel();
                let _ = tx.send(WorkerRequest::ReleaseAll { reply, lens_ack: None });
            }
        }
    }

    /// Queues a release of any keys or buttons held before a desktop switch once the original
    /// session desktop returns, without sending any driver events while switched away.
    fn release_on_desktop_resume(&self) -> Arc<DesktopHook> {
        let tx = self.tx.lock().ok().and_then(|tx| tx.clone());
        let driver_initialized = Arc::clone(&self.driver_initialized);
        Arc::new(move |access| {
            if access == DesktopAccess::Active
                && driver_initialized.load(Ordering::SeqCst)
                && let Some(tx) = &tx
            {
                let (reply, _) = oneshot::channel();
                let _ = tx.send(WorkerRequest::ReleaseAll { reply, lens_ack: None });
            }
        })
    }

    /// Queues a release of what the worker holds ahead of a live App Lens transition and
    /// acknowledges `pause` on `slot` only once the driver release completes (or immediately when
    /// no driver has been initialized, so zero keys or buttons can be held). If the worker has
    /// already terminated after a driver was initialized, leaves the transition pending so
    /// capture stays curtained fail-closed.
    fn release_on_lens_transition(&self, slot: Arc<LensSlot>) -> impl Fn(u64) + Send + Sync + 'static {
        let tx = self.tx.lock().ok().and_then(|tx| tx.clone());
        let driver_initialized = Arc::clone(&self.driver_initialized);
        move |pause| {
            if !driver_initialized.load(Ordering::SeqCst) {
                slot.ack_release(pause);
                return;
            }
            let Some(tx) = &tx else {
                warn!("Input worker channel unavailable during App Lens transition; keeping curtain active");
                return;
            };
            let (reply, _) = oneshot::channel();
            if tx.send(WorkerRequest::ReleaseAll { reply, lens_ack: Some((Arc::clone(&slot), pause)) }).is_err() {
                warn!("Input worker terminated before App Lens transition release; keeping curtain active");
            }
        }
    }

    fn signal_shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::SeqCst);
    }

    fn is_driver_initialized(&self) -> bool {
        self.driver_initialized.load(Ordering::SeqCst)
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
        self.shutdown_flag.store(true, Ordering::Release);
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

struct WorkerState {
    backend: InputBackendKind,
    display: DisplayInfo,
    desktop: SessionDesktop,
    seen_desktop_generation: u64,
    pending_lens_acks: Vec<(Arc<LensSlot>, u64)>,
    coord_mode: CoordMode,
    driver: Option<Box<dyn InputDriver>>,
    init_error: Option<String>,
    held: HeldState,
    signal_keys: SignalKeys,
    gate: Option<Arc<PrivacyGate>>,
    #[cfg(target_os = "linux")]
    x11_pointer: Option<X11PointerRoute>,
}

impl WorkerState {
    #[allow(clippy::too_many_arguments)]
    fn new(
        backend: InputBackendKind,
        display: DisplayInfo,
        desktop: SessionDesktop,
        driver_factory: DriverFactory,
        default_coord_mode: CoordMode,
        shutdown_flag: Arc<AtomicBool>,
        signal_keys: SignalKeys,
        gate: Option<Arc<PrivacyGate>>,
        grab: GrabRoute,
    ) -> Self {
        let (driver, coord_mode, init_error) = match driver_factory(shutdown_flag) {
            Ok((driver, coord_mode)) => (Some(driver), coord_mode, None),
            Err(err) => {
                warn!("Could not initialize {backend:?} input backend ({err}); input backend unavailable");
                (None, default_coord_mode, Some(err.to_string()))
            }
        };

        #[cfg(not(target_os = "linux"))]
        let GrabRoute {} = grab;
        let seen_desktop_generation = desktop.generation();
        Self {
            backend,
            display,
            desktop,
            seen_desktop_generation,
            pending_lens_acks: Vec::new(),
            coord_mode,
            driver,
            init_error,
            held: HeldState::default(),
            signal_keys,
            gate,
            #[cfg(target_os = "linux")]
            x11_pointer: grab.x11,
        }
    }

    fn ack_pending_lens(&mut self) {
        for (slot, pause) in self.pending_lens_acks.drain(..) {
            slot.ack_release(pause);
        }
    }

    fn driver_mut(&mut self) -> Result<&mut dyn InputDriver, PlatformError> {
        match self.driver.as_deref_mut() {
            Some(driver) => Ok(driver),
            None => {
                let msg = match &self.init_error {
                    Some(reason) => format!("{:?} input backend unavailable: {reason}", self.backend),
                    None => format!("{:?} input backend unavailable", self.backend),
                };
                Err(PlatformError::Input(msg))
            }
        }
    }

    fn execute(
        &mut self,
        cmd: &CommandBody,
        consent: &Consent,
        lens: Option<u64>,
        request_dropped: &dyn Fn() -> bool,
        teardown: &dyn Fn() -> bool,
        discover: &DiscoverDisplays,
    ) -> Result<Option<String>, PlatformError> {
        if request_dropped() || teardown() {
            return Err(PlatformError::Input("input command cancelled".into()));
        }

        if !is_input_command(&cmd.kind) {
            return Err(PlatformError::Input(format!(
                "unsupported desktop command: {}",
                command_kind_label(&cmd.kind)
            )));
        }

        let before_desktop = self.desktop.poll();
        if cmd.kind != CommandKind::Release {
            if before_desktop.access == DesktopAccess::SwitchedAway
                || consent.outlived_desktop(before_desktop.generation)
            {
                return Err(PlatformError::DesktopPaused);
            }
            if before_desktop.generation != self.seen_desktop_generation {
                self.release_all(ReleasePassKind::Standard)?;
                let after_release = self.desktop.poll();
                if after_release.access == DesktopAccess::SwitchedAway
                    || after_release.generation != before_desktop.generation
                    || consent.outlived_desktop(after_release.generation)
                {
                    return Err(PlatformError::DesktopPaused);
                }
            }
        }

        if self.driver.is_none() {
            return Err(self.driver_mut().err().unwrap());
        }
        let guard = SessionInput {
            request_dropped,
            teardown,
            display: &self.display,
            desktop: &self.desktop,
            desktop_generation: before_desktop.generation,
            mode: self.coord_mode,
            discover,
            approval: None,
        };
        let driver = self.driver.as_deref_mut().expect("checked driver presence");
        recheck_held_keys(driver, &mut self.held, &self.signal_keys);
        let window_rules = self.gate.as_ref().is_some_and(|gate| gate.window_rules_active());
        #[cfg(target_os = "linux")]
        if let (Some(gate), Some(route)) = (&self.gate, &mut self.x11_pointer)
            && self.coord_mode == CoordMode::X11I16
            && x11_pointer::routes(cmd)
            && window_rules
        {
            let input = GateInput {
                coord_mode: self.coord_mode,
                pointer: Pointer::Deferred,
                held: Held::of(&self.held, &*driver),
                lens,
            };
            let check = GrabCheck::new(Arc::clone(gate), cmd.clone(), input, consent.clone());
            let layout = driver.keys_follow_layout();
            let during = self.signal_keys.before(cmd, &self.held.keys(driver), layout)?;
            let result = x11_pointer::send(route, &self.display, cmd, &check, &guard, &mut self.held);
            self.signal_keys.after(&self.held.keys(driver), layout, during);
            return self.settle(result, consent);
        }
        let approval = match &self.gate {
            Some(gate) => {
                let input = GateInput {
                    coord_mode: self.coord_mode,
                    pointer: Pointer::of(&*driver),
                    held: Held::of(&self.held, &*driver),
                    lens,
                };
                Approval::grant_for(gate, cmd, input, window_rules, consent).map(Some)
            }
            None => Ok(None),
        };
        let result = match approval {
            Ok(approval) => {
                let during = self.signal_keys.before(cmd, &self.held.keys(driver), driver.keys_follow_layout())?;
                let guard = SessionInput { approval: approval.as_ref(), ..guard };
                let raw = execute_on_driver(
                    driver,
                    &self.display,
                    self.coord_mode,
                    &mut self.held,
                    cmd,
                    &guard,
                    &self.desktop,
                );
                let result = match raw {
                    Err(PlatformError::Input(msg)) => {
                        let after_desktop = self.desktop.poll();
                        if after_desktop.access == DesktopAccess::SwitchedAway
                            || after_desktop.generation != before_desktop.generation
                        {
                            Err(PlatformError::DesktopPaused)
                        } else {
                            Err(PlatformError::Input(msg))
                        }
                    }
                    other => other,
                };
                self.signal_keys.after(&self.held.keys(driver), driver.keys_follow_layout(), during);
                result
            }
            Err(err) => Err(err),
        };
        self.settle(result, consent)
    }

    /// Records the app a command reached once it ran, and releases held input after a privacy
    /// refusal or a request for confirmation.
    fn settle(
        &mut self,
        result: Result<Option<String>, PlatformError>,
        consent: &Consent,
    ) -> Result<Option<String>, PlatformError> {
        if let (Ok(_), Some(gate)) = (&result, &self.gate) {
            gate.commit(consent);
        }
        if result.as_ref().is_err_and(PlatformError::is_privacy_stop)
            && let Some(driver) = self.driver.as_deref_mut()
        {
            if let Err(release) =
                release_all_on_driver(driver, &mut self.held, ReleasePassKind::Standard, &self.desktop)
            {
                warn!("Failed to release held input after a privacy refusal: {release}");
            }
            self.signal_keys.after(&self.held.keys(driver), driver.keys_follow_layout(), None);
        }
        result
    }

    fn recheck_held_keys(&mut self) {
        if let Some(driver) = self.driver.as_deref_mut() {
            recheck_held_keys(driver, &mut self.held, &self.signal_keys);
        }
    }

    fn release_all(&mut self, pass_kind: ReleasePassKind) -> Result<(), PlatformError> {
        if self.driver.is_none() {
            if self.held.is_empty() {
                self.ack_pending_lens();
                return Ok(());
            }
            return Err(self.driver_mut().err().unwrap());
        }
        let driver = self.driver.as_deref_mut().expect("checked driver presence");
        let invalidated = driver.take_invalidated_holds();
        self.held.apply_invalidation(invalidated);
        let result = release_all_on_driver(driver, &mut self.held, pass_kind, &self.desktop);
        self.signal_keys.after(&self.held.keys(driver), driver.keys_follow_layout(), None);
        if result.is_ok() {
            self.seen_desktop_generation = self.desktop.generation();
            self.ack_pending_lens();
        }
        result
    }
}

/// Forgets holds the backend let go of on its own, such as when the compositor pauses its device,
/// and lets the terminal's signal keys come back once no held key repeats one.
fn recheck_held_keys(driver: &mut dyn InputDriver, held: &mut HeldState, signal_keys: &SignalKeys) {
    held.apply_invalidation(driver.take_invalidated_holds());
    signal_keys.after(&held.keys(driver), driver.keys_follow_layout(), None);
}

#[allow(clippy::too_many_arguments)]
fn run_input_worker(
    backend: InputBackendKind,
    display: DisplayInfo,
    driver_factory: DriverFactory,
    coord_mode: CoordMode,
    gate: Option<Arc<PrivacyGate>>,
    grab: GrabRoute,
    rx: mpsc::Receiver<WorkerRequest>,
    signals: WorkerSignals,
) {
    let mut state = WorkerState::new(
        backend,
        display,
        signals.desktop,
        driver_factory,
        coord_mode,
        signals.shutdown_flag,
        signals.signal_keys,
        gate,
        grab,
    );
    signals.driver_initialized.store(true, Ordering::SeqCst);

    loop {
        let req = if state.signal_keys.holds() {
            match rx.recv_timeout(HELD_KEYS_RECHECK) {
                Ok(req) => req,
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    state.recheck_held_keys();
                    continue;
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv() {
                Ok(req) => req,
                Err(_) => break,
            }
        };
        match req {
            WorkerRequest::Execute { teardown_epoch: epoch, cancellation, cmd, consent, lens, reply } => {
                let teardown = || {
                    signals.teardown_epoch.load(Ordering::Acquire) != epoch
                        || is_command_cancelled(cancellation.as_ref())
                };
                let res = state.execute(&cmd, &consent, lens, &|| reply.is_closed(), &teardown, &signals.discover);
                let _ = reply.send(res);
            }
            WorkerRequest::ValidateText { teardown_epoch: epoch, cancellation, text, reply } => {
                let cancelled = || {
                    reply.is_closed()
                        || signals.teardown_epoch.load(Ordering::Acquire) != epoch
                        || is_command_cancelled(cancellation.as_ref())
                };
                let res = state.driver_mut().and_then(|driver| {
                    if cancelled() {
                        Err(PlatformError::Input("input command cancelled".into()))
                    } else {
                        driver.validate_text_cancellable(&text, &cancelled)
                    }
                });
                let _ = reply.send(res);
            }
            WorkerRequest::ReleaseAll { reply, lens_ack } => {
                let res = state.release_all(ReleasePassKind::Standard);
                if let Some((slot, pause)) = lens_ack {
                    match &res {
                        Ok(()) => slot.ack_release(pause),
                        Err(PlatformError::DesktopPaused) => state.pending_lens_acks.push((slot, pause)),
                        Err(_) => {}
                    }
                }
                let _ = reply.send(res);
            }
            WorkerRequest::Shutdown => {
                break;
            }
        }
    }

    // Always release any remaining held inputs before dropping the backend handle.
    if let Err(err) = state.release_all(ReleasePassKind::FinalTeardown) {
        warn!("Failed to release held inputs during input worker shutdown: {err}");
    }
    state.signal_keys.shut_down();
}

fn command_kind_label(kind: &CommandKind) -> &'static str {
    match kind {
        CommandKind::Move => "move",
        CommandKind::Click => "click",
        CommandKind::Drag => "drag",
        CommandKind::Scroll => "scroll",
        CommandKind::Press => "press",
        CommandKind::Hold => "hold",
        CommandKind::Hotkey => "hotkey",
        CommandKind::Text => "text",
        CommandKind::Sleep => "sleep",
        CommandKind::Wait => "wait",
        CommandKind::Stop => "stop",
        CommandKind::Hangup => "hangup",
        CommandKind::Release => "release",
        CommandKind::Inspect => "inspect",
        CommandKind::Box => "box",
        CommandKind::Fill => "fill",
        CommandKind::Rect => "rect",
        CommandKind::Line => "line",
        CommandKind::Platter => "platter",
        CommandKind::Circle => "circle",
        CommandKind::Arc => "arc",
        CommandKind::Polyline => "polyline",
        CommandKind::Label => "label",
        CommandKind::Canvas => "canvas",
        CommandKind::Ink => "ink",
        CommandKind::Angle => "angle",
        CommandKind::Confirm => "confirm",
        CommandKind::CancelConfirmation => "confirm.cancel",
        CommandKind::CanvasList => "canvas.list",
        CommandKind::ClearAnnotations => "annotations.clear",
        CommandKind::TaskActivate => "task.activate",
        CommandKind::TaskDismiss => "task.dismiss",
        CommandKind::TaskFinish => "task.finish",
        CommandKind::Other(_) => "other",
    }
}

fn log_refusal(cmd: &CommandBody, result: &Result<Option<String>, PlatformError>) -> bool {
    match result {
        Err(PlatformError::Blocked(reason)) => {
            info!(command_kind = command_kind_label(&cmd.kind), code = reason.code(), "Refused input command");
        }
        Err(PlatformError::ConfirmationRequired(request)) => {
            info!(
                command_kind = command_kind_label(&cmd.kind),
                gate = request.gate().name(),
                "Input command needs local confirmation"
            );
        }
        _ => return false,
    }
    true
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
    desktop: SessionDesktop,
    backend: InputBackendKind,
    coord_mode: CoordMode,
    gate: Option<Arc<PrivacyGate>>,
    worker: Option<InputWorker>,
    #[cfg(target_os = "linux")]
    perfuncted: Option<Arc<crate::perfuncted::Perfuncted>>,
    overlay: Arc<OverlayState>,
    picture: Mutex<Option<PictureSize>>,
    signal_keys: SignalKeys,
    released_lens_pauses: AtomicU64,
    user_takeover: AtomicBool,
    _curtain: Option<Arc<CurtainHook>>,
    _desktop_hook: Option<Arc<DesktopHook>>,
    _lens_hook: Option<Arc<LensReleaseHook>>,
    _lens_input: Option<LensInputGuard>,
}

impl DesktopCommandExecutor {
    pub fn new(config: ExecutorConfig, overlay: Arc<OverlayState>) -> Result<Self, PlatformError> {
        Self::new_with_text_privacy(config, overlay, false)
    }

    pub fn new_with_text_privacy(
        config: ExecutorConfig,
        overlay: Arc<OverlayState>,
        private_text: bool,
    ) -> Result<Self, PlatformError> {
        if let Some(ghost) = config.ghost.clone() {
            #[cfg(not(target_os = "linux"))]
            {
                let _ = ghost;
                return Err(PlatformError::Ghost("ghost desktops require Linux".into()));
            }
            #[cfg(target_os = "linux")]
            {
                let backend = if config.dry_run { InputBackendKind::DryRun } else { InputBackendKind::LinuxGhost };
                let display = config.display.clone();
                let factory: DriverFactory = Box::new(move |_| {
                    let client = crate::wayland_portal::EisClient::connect_ghost(&ghost.eis, display)?;
                    Ok((Box::new(client), CoordMode::WaylandLogical))
                });
                let discover = Arc::new(move || crate::display::ghost_displays(&ghost.wayland));
                return Self::new_with_resolved_backend(
                    config,
                    DisplayServer::Wayland,
                    backend,
                    overlay,
                    factory,
                    CoordMode::WaylandLogical,
                    discover,
                    None,
                    GrabRoute::default(),
                    None,
                );
            }
        }
        let server = detect_display_server();
        let backend = if config.dry_run {
            InputBackendKind::DryRun
        } else {
            config.force_backend.unwrap_or_else(|| detect_input_backend(server))
        };

        let (factory, coord_mode) = build_backend_factory(backend, config.display.clone(), private_text)?;
        #[cfg(target_os = "linux")]
        let discover = linux_input_discovery(DisplayWarnings::discover);
        #[cfg(not(target_os = "linux"))]
        let discover = Arc::new(crate::list_displays_detailed);
        let tty = injects_into_this_desktop(&config, backend).then(TtySignals::controlling).flatten();
        let grab = GrabRoute {
            #[cfg(target_os = "linux")]
            x11: (backend == InputBackendKind::Enigo && server == DisplayServer::X11)
                .then(|| std::env::var("DISPLAY").ok().filter(|display| !display.is_empty()))
                .flatten()
                .map(x11_pointer::xtest_route),
        };
        Self::new_with_resolved_backend(
            config, server, backend, overlay, factory, coord_mode, discover, tty, grab, None,
        )
    }

    #[cfg(test)]
    pub(crate) fn new_with_driver_factory(
        config: ExecutorConfig,
        overlay: Arc<OverlayState>,
        driver_factory: DriverFactory,
        coord_mode: CoordMode,
    ) -> Result<Self, PlatformError> {
        Self::new_with_terminal(config, overlay, driver_factory, coord_mode, None)
    }

    #[cfg(test)]
    pub(crate) fn new_with_driver_factory_and_desktop(
        config: ExecutorConfig,
        overlay: Arc<OverlayState>,
        driver_factory: DriverFactory,
        coord_mode: CoordMode,
        desktop: SessionDesktop,
    ) -> Result<Self, PlatformError> {
        let server = detect_display_server();
        let backend = if config.dry_run {
            InputBackendKind::DryRun
        } else {
            config.force_backend.unwrap_or_else(|| detect_input_backend(server))
        };
        let display = config.display.clone();
        let discover = Arc::new(move || {
            Ok(crate::DisplayDiscovery::with_authority(vec![display.clone()], coord_mode.layout().1, true))
        });
        Self::new_with_resolved_backend(
            config,
            server,
            backend,
            overlay,
            driver_factory,
            coord_mode,
            discover,
            None,
            GrabRoute::default(),
            Some(desktop),
        )
    }

    #[cfg(test)]
    pub(crate) fn new_with_terminal(
        config: ExecutorConfig,
        overlay: Arc<OverlayState>,
        driver_factory: DriverFactory,
        coord_mode: CoordMode,
        tty: Option<Arc<TtySignals>>,
    ) -> Result<Self, PlatformError> {
        Self::new_with_test_routes(config, overlay, driver_factory, coord_mode, tty, GrabRoute::default())
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn new_with_x11_route(
        config: ExecutorConfig,
        overlay: Arc<OverlayState>,
        driver_factory: DriverFactory,
        coord_mode: CoordMode,
        route: X11PointerRoute,
    ) -> Result<Self, PlatformError> {
        let grab = GrabRoute { x11: Some(route) };
        Self::new_with_test_routes(config, overlay, driver_factory, coord_mode, None, grab)
    }

    #[cfg(test)]
    fn new_with_test_routes(
        config: ExecutorConfig,
        overlay: Arc<OverlayState>,
        driver_factory: DriverFactory,
        coord_mode: CoordMode,
        tty: Option<Arc<TtySignals>>,
        grab: GrabRoute,
    ) -> Result<Self, PlatformError> {
        let server = detect_display_server();
        let backend = if config.dry_run {
            InputBackendKind::DryRun
        } else {
            config.force_backend.unwrap_or_else(|| detect_input_backend(server))
        };
        let display = config.display.clone();
        let discover = Arc::new(move || {
            Ok(crate::DisplayDiscovery::with_authority(vec![display.clone()], coord_mode.layout().1, true))
        });
        Self::new_with_resolved_backend(
            config,
            server,
            backend,
            overlay,
            driver_factory,
            coord_mode,
            discover,
            tty,
            grab,
            None,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_resolved_backend(
        config: ExecutorConfig,
        server: DisplayServer,
        backend: InputBackendKind,
        overlay: Arc<OverlayState>,
        driver_factory: DriverFactory,
        coord_mode: CoordMode,
        discover: DiscoverDisplays,
        tty: Option<Arc<TtySignals>>,
        grab: GrabRoute,
        desktop_override: Option<SessionDesktop>,
    ) -> Result<Self, PlatformError> {
        #[cfg(target_os = "linux")]
        let perfuncted = (backend == InputBackendKind::LinuxPerfuncted)
            .then(|| crate::perfuncted::Perfuncted::new(server, Arc::clone(&discover)).map(Arc::new))
            .transpose()?;
        #[cfg(not(target_os = "linux"))]
        let _ = server;
        #[cfg(not(target_os = "linux"))]
        if backend == InputBackendKind::LinuxPerfuncted {
            return Err(PlatformError::Input(format!("{backend:?} requires Linux")));
        }

        let desktop = desktop_override
            .or_else(|| config.privacy.as_ref().map(|privacy| privacy.provider.desktop().clone()))
            .unwrap_or_else(SessionDesktop::for_current_session);
        let gate = config.privacy.clone().map(|privacy| Arc::new(PrivacyGate::new(privacy, config.display.clone())));
        // Strict --dry-run isolation: never spawn an input worker or initialize OS input handles.
        // Unavailable and Perfuncted backends also do not use the worker thread.
        let worker = if config.dry_run
            || matches!(
                backend,
                InputBackendKind::DryRun | InputBackendKind::LinuxPerfuncted | InputBackendKind::Unavailable
            ) {
            None
        } else {
            Some(InputWorker::spawn(
                backend,
                config.display.clone(),
                driver_factory,
                coord_mode,
                discover,
                desktop.clone(),
                SignalKeys::new(tty.clone()),
                gate.clone(),
                grab,
            )?)
        };
        let desktop_hook = worker.as_ref().map(|worker| {
            let hook = worker.release_on_desktop_resume();
            desktop.on_transition(&hook);
            hook
        });
        let curtain = config.privacy.as_ref().map(|privacy| {
            let worker = worker.as_ref().map(InputWorker::release_on_curtain);
            #[cfg(target_os = "linux")]
            let perfuncted = perfuncted.clone().zip(tokio::runtime::Handle::try_current().ok());
            let hook: Arc<CurtainHook> = Arc::new(move || {
                if let Some(release) = &worker {
                    release();
                }
                #[cfg(target_os = "linux")]
                if let Some((perfuncted, runtime)) = &perfuncted {
                    let perfuncted = Arc::clone(perfuncted);
                    runtime.spawn(async move {
                        if let Err(err) = perfuncted.cancel().await {
                            warn!("Failed to cancel Perfuncted input when the curtain rose: {err}");
                        }
                    });
                }
            });
            privacy.provider.policy().on_curtain_raised(&hook);
            privacy.provider.on_takeover_started(&hook);
            hook
        });

        let (lens_hook, lens_input, initial_pauses) = if let Some(privacy) = config.privacy.as_ref() {
            #[cfg(target_os = "linux")]
            let has_live_input = worker.is_some() || perfuncted.is_some();
            #[cfg(not(target_os = "linux"))]
            let has_live_input = worker.is_some();
            if has_live_input {
                let slot = privacy.provider.lens();
                let worker_release = worker.as_ref().map(|w| w.release_on_lens_transition(Arc::clone(slot)));
                #[cfg(target_os = "linux")]
                let perfuncted_release = perfuncted.clone().zip(tokio::runtime::Handle::try_current().ok());
                let slot_for_hook = Arc::clone(slot);
                let hook: Arc<LensReleaseHook> = Arc::new(move |pause| {
                    if let Some(release) = &worker_release {
                        release(pause);
                    }
                    #[cfg(target_os = "linux")]
                    if let Some((perfuncted, runtime)) = &perfuncted_release {
                        let perfuncted = Arc::clone(perfuncted);
                        let slot = Arc::clone(&slot_for_hook);
                        runtime.spawn(async move {
                            match perfuncted.cancel().await {
                                Ok(()) => slot.ack_release(pause),
                                Err(err) => {
                                    warn!("Failed to cancel Perfuncted input on App Lens transition: {err}");
                                }
                            }
                        });
                    }
                    #[cfg(not(target_os = "linux"))]
                    let _ = &slot_for_hook;
                });
                let (guard, pauses) = slot.register_live_input(&hook);
                (Some(hook), Some(guard), pauses)
            } else {
                (None, None, privacy.provider.lens().pauses())
            }
        } else {
            (None, None, 0)
        };

        Ok(Self {
            config,
            desktop,
            backend,
            coord_mode,
            gate,
            worker,
            #[cfg(target_os = "linux")]
            perfuncted,
            overlay,
            picture: Mutex::new(None),
            signal_keys: SignalKeys::new(tty),
            released_lens_pauses: AtomicU64::new(initial_pauses),
            user_takeover: AtomicBool::new(false),
            _curtain: curtain,
            _desktop_hook: desktop_hook,
            _lens_hook: lens_hook,
            _lens_input: lens_input,
        })
    }

    #[cfg(all(test, target_os = "linux"))]
    pub(crate) fn with_perfuncted(config: ExecutorConfig, perfuncted: crate::perfuncted::Perfuncted) -> Self {
        let desktop = config
            .privacy
            .as_ref()
            .map(|privacy| privacy.provider.desktop().clone())
            .unwrap_or_else(SessionDesktop::for_current_session);
        let gate = config.privacy.clone().map(|privacy| Arc::new(PrivacyGate::new(privacy, config.display.clone())));
        Self {
            config,
            desktop,
            backend: InputBackendKind::LinuxPerfuncted,
            coord_mode: CoordMode::X11I16,
            gate,
            worker: None,
            perfuncted: Some(Arc::new(perfuncted)),
            overlay: Arc::new(OverlayState::new()),
            picture: Mutex::new(None),
            signal_keys: SignalKeys::new(None),
            released_lens_pauses: AtomicU64::new(0),
            user_takeover: AtomicBool::new(false),
            _curtain: None,
            _desktop_hook: None,
            _lens_hook: None,
            _lens_input: None,
        }
    }

    pub fn backend(&self) -> InputBackendKind {
        self.backend
    }

    /// Makes pointer commands address pixels of the `picture` the session last sent, instead of
    /// native display units.
    pub fn set_picture_size(&self, picture: PictureSize) {
        *self.picture.lock().unwrap_or_else(|e| e.into_inner()) = Some(picture);
    }

    pub async fn cancel_owned_input(&self) {
        #[cfg(target_os = "linux")]
        if let Some(perfuncted) = &self.perfuncted
            && let Err(err) = perfuncted.cancel().await
        {
            warn!("Failed to cancel Perfuncted input cleanly: {err}");
        }
        let _ = self.release_worker_held(false).await;
        self.signal_keys.released();
        if let Some(gate) = &self.gate {
            gate.sent();
        }
    }

    async fn release_worker_held(&self, for_shutdown: bool) -> Result<(), PlatformError> {
        if self.config.dry_run || self.backend == InputBackendKind::DryRun {
            return Ok(());
        }
        let Some(worker) = &self.worker else {
            return Ok(());
        };
        if for_shutdown {
            worker.signal_shutdown();
        }
        worker.cancel_all_for_teardown();
        // If this is a mid-session remote cancellation while the backend is still initializing
        // (e.g. waiting on XDG Desktop Portal consent), zero commands have executed and every
        // queued request already has a stale epoch, so return immediately without aborting or
        // blocking on initialization.
        if !for_shutdown && !worker.is_driver_initialized() {
            return Ok(());
        }
        let (reply_tx, reply_rx) = oneshot::channel();
        worker.send(WorkerRequest::ReleaseAll { reply: reply_tx, lens_ack: None })?;
        reply_rx.await.map_err(|_| PlatformError::Input("input worker terminated during release_all".into()))?
    }

    /// The session's App Lens. Only the privacy gate can enforce one, so it is `None` without a
    /// gate. With a lens, pointer commands address the lens frame instead of the display, input
    /// outside the lens or its focused window is refused, and `inspect` reports the lens.
    pub fn lens(&self) -> Option<Arc<LensSlot>> {
        self.gate.as_ref().map(|gate| Arc::clone(gate.lens()))
    }

    /// Pauses agent input while a local user takes over ghost desktop control (#170), releasing
    /// any currently held agent keys and mouse buttons while keeping privacy redaction active.
    pub async fn begin_user_takeover(&self) -> Result<(), PlatformError> {
        self.user_takeover.store(true, Ordering::Release);
        if let Some(gate) = &self.gate {
            gate.provider().begin_takeover();
        }
        self.cancel_owned_input().await;
        self.release_all().await
    }

    /// Hands ghost desktop control back to the agent (#170), recording a focus-settle barrier so
    /// the next agent command waits for a fresh post-hand-back window snapshot before acting.
    pub fn end_user_takeover(&self) {
        if let Some(gate) = &self.gate {
            gate.sent();
            gate.provider().end_takeover();
        }
        self.user_takeover.store(false, Ordering::Release);
    }

    /// Whether agent input is currently paused for local user takeover.
    pub fn is_user_takeover(&self) -> bool {
        self.user_takeover.load(Ordering::Acquire)
            || self.gate.as_ref().is_some_and(|gate| gate.provider().is_takeover_active())
    }

    fn has_live_input_driver(&self) -> bool {
        #[cfg(target_os = "linux")]
        if self.perfuncted.is_some() {
            return true;
        }
        self.worker.as_ref().is_some_and(InputWorker::is_driver_initialized)
    }

    /// Synchronously releases any held keys or buttons when the App Lens has paused, cleared, or
    /// switched since the last release, so a command arriving in the gap before `follow_lens`
    /// wakes can never run with input held from the previous lens.
    async fn release_pending_lens_pauses(&self) -> Result<(), PlatformError> {
        let Some(slot) = self.lens() else { return Ok(()) };
        let pauses = slot.pauses();
        if pauses <= self.released_lens_pauses.load(Ordering::Acquire) {
            return Ok(());
        }
        if !self.has_live_input_driver() {
            self.released_lens_pauses.fetch_max(pauses, Ordering::AcqRel);
            slot.ack_release(pauses);
            return Ok(());
        }
        self.release_all().await?;
        self.released_lens_pauses.fetch_max(pauses, Ordering::AcqRel);
        slot.ack_release(pauses);
        Ok(())
    }

    /// Releases every held key and button each time the session's lens pauses, clears, or
    /// switches, as when its target window is minimized or closed, its workspace is switched away,
    /// or the user exits/changes App Lens, even when it has resumed by the time this wakes. The
    /// gate refuses new input while the lens is paused, and `execute_inner` also releases before
    /// dispatching any new command, but held input with no following command would stay down
    /// without this. It runs for as long as the session does, beside the capture loop that pauses
    /// the lens, and returns at once without a privacy gate, which no lens has.
    pub async fn follow_lens(&self) {
        let Some(slot) = self.lens() else { return };
        let mut changes = slot.subscribe();
        loop {
            changes.borrow_and_update();
            if let Err(err) = self.release_pending_lens_pauses().await {
                warn!("Failed to release held input after the App Lens paused: {err}");
            }
            if changes.changed().await.is_err() {
                return;
            }
        }
    }

    /// What the gate saw when it last refused a command for a window or a region, for the local
    /// audit log. Reading it clears it, and it is empty without a privacy gate.
    pub fn block_detail(&self) -> BlockDetail {
        self.gate.as_ref().map(|gate| gate.block_detail()).unwrap_or_default()
    }

    pub async fn execute(&self, command_id: &str, cmd: &CommandBody) -> CommandExecutionResult {
        self.execute_cancellable(command_id, cmd, None).await
    }

    /// Runs `cmd` like [`Self::execute_confirmable`] with no approvals. A command a confirmation
    /// gate holds back is refused with `confirmation_unavailable`, since this caller cannot ask.
    pub async fn execute_cancellable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        cancellation: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> CommandExecutionResult {
        let started = Instant::now();
        match self.execute_confirmable(command_id, cmd, cancellation, &[]).await {
            InputOutcome::Done(result) => result,
            InputOutcome::Confirm(_) => {
                let refused = Err(PlatformError::Blocked(BlockReason::ConfirmationUnavailable));
                command_result(command_id, refused, started)
            }
        }
    }

    /// Runs `cmd`, or returns a request for the local user's confirmation when a confirmation
    /// gate in the policy holds it back. Held input is released before the request returns. Run
    /// the command again with the request's approval to send it, and keep an approval only for
    /// that command's retries. `approvals` for other command IDs are ignored, and one the retry
    /// no longer needs refuses it.
    pub async fn execute_confirmable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        cancellation: Option<&tokio::sync::watch::Receiver<bool>>,
        approvals: &[InputApproval],
    ) -> InputOutcome {
        let started = Instant::now();
        let is_input = is_input_command(&cmd.kind);
        let desktop_state = self.desktop.poll();
        if is_input
            && cmd.kind != CommandKind::Release
            && (desktop_state.access == DesktopAccess::SwitchedAway
                || approvals.iter().any(|approval| {
                    approval.command_id() == command_id && approval.desktop_generation() != desktop_state.generation
                }))
        {
            return InputOutcome::Done(command_result(command_id, Err(PlatformError::DesktopPaused), started));
        }
        let claim = consent::Claim::take(command_id, approvals);
        if is_input
            && cmd.kind != CommandKind::Release
            && let Err(err) = self.release_pending_lens_pauses().await
        {
            if matches!(err, PlatformError::DesktopPaused) {
                return InputOutcome::Done(command_result(command_id, Err(PlatformError::DesktopPaused), started));
            }
            warn!("Failed to release held input after App Lens changed: {err}");
            return InputOutcome::Done(command_result(
                command_id,
                Err(PlatformError::Blocked(BlockReason::ReleaseUncertain)),
                started,
            ));
        }
        let consent =
            claim.consent(self.gate.as_ref().and_then(|gate| gate.last_sent()), Some(desktop_state.generation));
        if is_input && cmd.kind != CommandKind::Release {
            self.await_windows(&consent, cancellation).await;
        }
        let pauses_before_release =
            (cmd.kind == CommandKind::Release).then(|| self.lens().map(|slot| slot.pauses())).flatten();
        let res = self.execute_inner(cmd, cancellation, &consent).await;
        if let Some(pauses) = pauses_before_release
            && res.is_ok()
        {
            self.released_lens_pauses.fetch_max(pauses, Ordering::AcqRel);
            if let Some(slot) = self.lens() {
                slot.ack_release(pauses);
            }
        }
        if is_input && let Some(gate) = &self.gate {
            gate.sent();
        }
        let res = match res {
            Err(PlatformError::ConfirmationRequired(request)) => match self.release_all().await {
                Ok(()) => {
                    claim.hand_back();
                    return InputOutcome::Confirm(request.for_command(command_id));
                }
                Err(error) => {
                    warn!("Failed to release held input before asking for confirmation: {error}");
                    Err(PlatformError::Blocked(BlockReason::ReleaseUncertain))
                }
            },
            res => res,
        };
        InputOutcome::Done(command_result(command_id, res, started))
    }

    /// Cancels any in-flight or queued input work and deterministically releases every key and
    /// mouse button currently held by this executor without terminating backend initialization.
    pub async fn release_all(&self) -> Result<(), PlatformError> {
        #[cfg(target_os = "linux")]
        let perfuncted_result =
            if let Some(perfuncted) = &self.perfuncted { perfuncted.cancel().await } else { Ok(()) };
        let worker_result = self.release_worker_held(false).await;
        self.signal_keys.released();
        if let Some(gate) = &self.gate {
            gate.sent();
        }
        #[cfg(target_os = "linux")]
        perfuncted_result?;
        worker_result
    }

    /// Cancels any pending initialization (such as a Wayland portal consent prompt) and
    /// deterministically releases every held key and mouse button for session teardown.
    pub async fn shutdown(&self) -> Result<(), PlatformError> {
        #[cfg(target_os = "linux")]
        let perfuncted_result =
            if let Some(perfuncted) = &self.perfuncted { perfuncted.cancel().await } else { Ok(()) };
        let worker_result = self.release_worker_held(true).await;
        self.signal_keys.shut_down();
        #[cfg(target_os = "linux")]
        perfuncted_result?;
        worker_result
    }

    async fn execute_inner(
        &self,
        cmd: &CommandBody,
        cancellation: Option<&tokio::sync::watch::Receiver<bool>>,
        consent: &Consent,
    ) -> Result<Option<String>, PlatformError> {
        debug!("Executing Skydive command ({:?}): {}", self.backend, command_kind_label(&cmd.kind));
        if is_command_cancelled(cancellation) {
            self.cancel_owned_input().await;
            return Err(PlatformError::Input("input command cancelled".into()));
        }

        // Overlay / annotation and control commands are handled in-process across all platforms.
        match &cmd.kind {
            CommandKind::ClearAnnotations
            | CommandKind::Box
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
                let ink = cmd.ink.as_ref().filter(|_| cmd.kind == CommandKind::Ink);
                let (point_count, coordinate_space) = point_summary(cmd);
                debug!(
                    command_kind = command_kind_label(&cmd.kind),
                    tool = ink.map(|ink| tracing::field::debug(ink.tool)),
                    gesture = ink.map(|ink| tracing::field::debug(ink.gesture)),
                    point_count,
                    coordinate_space,
                    "Received annotation"
                );
                let picture = self
                    .picture
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .unwrap_or(PictureSize { width: self.config.display.width, height: self.config.display.height });
                return match self.overlay.apply_command_on(cmd, picture) {
                    OverlayOutcome::Applied | OverlayOutcome::Erased(1..) => Ok(Some("overlay_updated".into())),
                    OverlayOutcome::Erased(_) => Ok(Some("nothing_erased".into())),
                    OverlayOutcome::Cleared => Ok(Some("annotations_cleared".into())),
                    OverlayOutcome::NonDrawing => Ok(Some("non_drawing".into())),
                    OverlayOutcome::Rejected(reason) => {
                        warn!(
                            command_kind = command_kind_label(&cmd.kind),
                            tool = ink.map(|ink| tracing::field::debug(ink.tool)),
                            gesture = ink.map(|ink| tracing::field::debug(ink.gesture)),
                            reason = %reason,
                            "Rejected annotation"
                        );
                        Err(reason.into())
                    }
                };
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
                } else if cancellation.is_some() {
                    tokio::select! {
                        biased;
                        _ = wait_for_command_cancellation(cancellation) => {
                            self.cancel_owned_input().await;
                            return Err(PlatformError::Input("input command cancelled".into()));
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
                let os = std::env::consts::OS;
                let display = &self.config.display;
                return Ok(Some(match self.lens().and_then(|lens| lens.load()) {
                    None => format!("display={}x{} os={os}", display.width, display.height),
                    Some(lens) => match (lens.encoded(), lens.is_unanchored()) {
                        (Some(size), false) => format!("display={}x{} os={os} lens=active", size.width, size.height),
                        (Some(size), true) => {
                            format!("display={}x{} os={os} lens=watch_only", size.width, size.height)
                        }
                        (None, _) => format!("display=none os={os} lens=paused"),
                    },
                }));
            }
            _ => {}
        }

        if !is_input_command(&cmd.kind) {
            return Err(PlatformError::Input(format!(
                "unsupported desktop command: {}",
                command_kind_label(&cmd.kind)
            )));
        }

        if cmd.kind != CommandKind::Release {
            let desktop_state = self.desktop.poll();
            if desktop_state.access == DesktopAccess::SwitchedAway || consent.outlived_desktop(desktop_state.generation)
            {
                return Err(PlatformError::DesktopPaused);
            }
        }

        let (lens, mapped) = loop {
            let lens = self.lens().and_then(|lens| lens.load());
            if cmd.kind != CommandKind::Release
                && let Some(slot) = self.lens()
                && slot.pauses() > self.released_lens_pauses.load(Ordering::Acquire)
            {
                if let Err(err) = self.release_pending_lens_pauses().await {
                    warn!("Failed to release held input after App Lens changed: {err}");
                    return self.refused(cmd, Err(PlatformError::Blocked(BlockReason::ReleaseUncertain))).await;
                }
                continue;
            }
            let mapped = match lens.as_ref().and_then(|lens| lens.transform()) {
                Some(transform) => match transform.map_command(cmd, &self.config.display) {
                    Ok(mapped) => mapped,
                    Err(err) => {
                        if let Some(gate) = &self.gate {
                            gate.note_outside_lens();
                        }
                        return self.refused(cmd, Err(err)).await;
                    }
                },
                None if lens.is_some() => None,
                None => {
                    let picture = *self.picture.lock().unwrap_or_else(|e| e.into_inner());
                    picture.and_then(|picture| picture_command(cmd, &self.config.display, picture))
                }
            };
            break (lens, mapped);
        };
        let lens = lens.map(|lens| lens.revision());
        let cmd = mapped.as_ref().unwrap_or(cmd);

        #[cfg(target_os = "linux")]
        let _turn = match &self.perfuncted {
            Some(perfuncted) => Some(perfuncted.turn().await?),
            None => None,
        };
        let approval = match &self.gate {
            Some(gate) => match Approval::grant(gate, cmd, self.gate_input(lens).await, consent) {
                Ok(approval) => Some(approval),
                Err(err) => return self.refused(cmd, Err(err)).await,
            },
            None => {
                if cmd.kind != CommandKind::Release && self.is_user_takeover() {
                    return self
                        .refused(cmd, Err(PlatformError::Input("ghost desktop is under user takeover".into())))
                        .await;
                }
                None
            }
        };

        if self.config.dry_run || self.backend == InputBackendKind::DryRun {
            // Share syntax checks with dispatch without opening a device or consulting the layout.
            match cmd.kind {
                CommandKind::Press => {
                    parse_press_command(cmd)?;
                }
                CommandKind::Hold => {
                    parse_hold_command(cmd)?;
                }
                CommandKind::Hotkey => {
                    parse_hotkey_command(cmd)?;
                }
                _ => {}
            }
            info!("[dry-run] would execute {}", command_kind_label(&cmd.kind));
            self.commit(consent);
            return Ok(Some("dry-run".into()));
        }

        if self.backend == InputBackendKind::Unavailable {
            return Err(PlatformError::Input(
                "no Wayland input backend available: XDG Desktop Portal RemoteDesktop (EIS) was not detected and \
                 ydotool/ydotoold socket is unavailable; enable xdg-desktop-portal RemoteDesktop, start ydotoold, \
                 or set OPENDYV_INPUT_BACKEND=perfuncted on wlroots"
                    .into(),
            ));
        }

        #[cfg(target_os = "linux")]
        if let Some(perfuncted) = &self.perfuncted {
            let during = self.signal_keys.before(cmd, &perfuncted_keys(perfuncted).await, true)?;
            let still_guarded = || during.as_ref().is_none_or(signal_keys::Suspension::holds);
            let result = perfuncted
                .execute_guarded(&self.config.display, cmd, cancellation, &still_guarded, approval.as_ref())
                .await;
            self.signal_keys.after(&perfuncted_keys(perfuncted).await, true, during);
            if result.is_ok() {
                self.commit(consent);
            }
            return self.refused(cmd, result).await;
        }
        drop(approval);

        let Some(worker) = &self.worker else {
            return Err(PlatformError::Input("input backend unavailable".into()));
        };

        let teardown_epoch = worker.current_epoch();
        let (reply_tx, reply_rx) = oneshot::channel();
        worker.send(WorkerRequest::Execute {
            teardown_epoch,
            cancellation: cancellation.cloned(),
            cmd: Box::new(cmd.clone()),
            consent: consent.clone(),
            lens,
            reply: reply_tx,
        })?;
        tokio::select! {
            biased;
            _ = wait_for_command_cancellation(cancellation), if cancellation.is_some() => {}
            res = reply_rx => {
                if !is_command_cancelled(cancellation) {
                    let res = res.map_err(|_| PlatformError::Input("input worker terminated unexpectedly".into()))?;
                    log_refusal(cmd, &res);
                    return res;
                }
            }
        }
        let _ = self.release_worker_held(false).await;
        Err(PlatformError::Input("input command cancelled".into()))
    }
}

fn command_result(
    command_id: &str,
    res: Result<Option<String>, PlatformError>,
    started: Instant,
) -> CommandExecutionResult {
    let timing = Some(CommandTiming {
        command_id: command_id.to_string(),
        input_video_capture_ntp_ms: None,
        capture_to_ready_ms: None,
        ready_to_start_ms: 0,
        execution_ms: started.elapsed().as_millis() as u64,
    });
    match res {
        Ok(output) => {
            CommandExecutionResult { command_id: command_id.to_string(), ok: true, error: None, output, timing }
        }
        Err(err) => CommandExecutionResult {
            command_id: command_id.to_string(),
            ok: false,
            error: Some(err.to_string()),
            output: match err {
                PlatformError::Overlay(
                    OverlayError::UnsupportedKind | OverlayError::UnsupportedTool | OverlayError::UnsupportedGesture,
                ) => Some("unsupported_drawing".into()),
                PlatformError::Overlay(_) => Some("malformed_drawing".into()),
                _ => None,
            },
            timing,
        },
    }
}

fn injects_into_this_desktop(config: &ExecutorConfig, backend: InputBackendKind) -> bool {
    !config.dry_run
        && matches!(
            backend,
            InputBackendKind::Enigo
                | InputBackendKind::LinuxWaylandPortal
                | InputBackendKind::LinuxYdotool
                | InputBackendKind::LinuxPerfuncted
        )
}

#[cfg(target_os = "linux")]
async fn perfuncted_keys(perfuncted: &crate::perfuncted::Perfuncted) -> Vec<Key> {
    perfuncted.held_keys().await.iter().filter_map(|name| parse_key(name).ok()).collect()
}

impl DesktopCommandExecutor {
    /// Preflights a complete text string against the active input backend without emitting events.
    pub async fn validate_text_cancellable(
        &self,
        text: &str,
        cancellation: Option<&tokio::sync::watch::Receiver<bool>>,
    ) -> Result<(), PlatformError> {
        if is_command_cancelled(cancellation) {
            return Err(PlatformError::Input("input command cancelled".into()));
        }
        if self.config.dry_run || self.backend == InputBackendKind::DryRun || text.is_empty() {
            return Ok(());
        }
        #[cfg(target_os = "linux")]
        if let Some(perfuncted) = &self.perfuncted {
            return perfuncted.validate_text(text).await;
        }
        let Some(worker) = &self.worker else {
            return Ok(());
        };
        let (reply_tx, reply_rx) = oneshot::channel();
        worker.send(WorkerRequest::ValidateText {
            teardown_epoch: worker.current_epoch(),
            cancellation: cancellation.cloned(),
            text: text.to_string(),
            reply: reply_tx,
        })?;
        if let Some(cancellation) = cancellation {
            tokio::select! {
                biased;
                _ = wait_for_command_cancellation(Some(cancellation)) => {
                    Err(PlatformError::Input("input command cancelled".into()))
                }
                res = reply_rx => res.map_err(|_| PlatformError::Input("input worker closed unexpectedly".into()))?,
            }
        } else {
            reply_rx.await.map_err(|_| PlatformError::Input("input worker closed unexpectedly".into()))?
        }
    }

    fn commit(&self, consent: &Consent) {
        if let Some(gate) = &self.gate {
            gate.commit(consent);
        }
    }

    /// Logs a privacy refusal by its code alone and releases what the executor holds.
    async fn refused(
        &self,
        cmd: &CommandBody,
        result: Result<Option<String>, PlatformError>,
    ) -> Result<Option<String>, PlatformError> {
        if log_refusal(cmd, &result) {
            self.cancel_owned_input().await;
        }
        result
    }

    /// Waits, briefly, for the window tracker to publish a snapshot taken after the input or
    /// approval that may have moved focus, so the gate reads where input goes now. When none
    /// arrives in time, the gate refuses with `window_tracking_unavailable`.
    async fn await_windows(&self, consent: &Consent, cancellation: Option<&tokio::sync::watch::Receiver<bool>>) {
        let Some(gate) = &self.gate else { return };
        let Some((after, deadline)) = gate.windows_due(consent) else { return };
        while (gate.windows_taken_at().is_some_and(|taken| taken < after) || gate.hand_back_keyframe_pending())
            && Instant::now() < deadline
            && !is_command_cancelled(cancellation)
            && !self.desktop.is_paused()
        {
            tokio::time::sleep(WINDOWS_POLL).await;
        }
    }

    async fn gate_input(&self, lens: Option<u64>) -> GateInput {
        if self.worker.is_some() {
            let simulated = self.config.dry_run || self.backend == InputBackendKind::DryRun;
            let held = if simulated { Held::none() } else { Held::Deferred };
            return GateInput { coord_mode: self.coord_mode, pointer: Pointer::Deferred, held, lens };
        }
        #[cfg(target_os = "linux")]
        if let Some(perfuncted) = &self.perfuncted {
            let (keys, uncertain) = perfuncted.held_input().await;
            return GateInput {
                coord_mode: self.coord_mode,
                pointer: if perfuncted.reads_x11_pointer() { Pointer::Deferred } else { Pointer::Unknown },
                held: Held::Known { keys, uncertain },
                lens,
            };
        }
        GateInput { coord_mode: self.coord_mode, pointer: Pointer::Unknown, held: Held::none(), lens }
    }
}

impl Drop for DesktopCommandExecutor {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.shutdown();
        }
        self.signal_keys.shut_down();
    }
}

#[cfg(target_os = "linux")]
fn ydotool_fallback_safe(display: &DisplayInfo, live: &crate::DisplayDiscovery) -> bool {
    display.scale_factor.fract() == 0.0
        && live.check_input_display(display, InputBackendKind::LinuxYdotool, DisplayCoordinateSpace::Logical).is_ok()
        && crate::ydotool::resolve_ydotool_point(display, 0.0, 0.0).is_ok()
}

fn build_backend_factory(
    backend: InputBackendKind,
    display: DisplayInfo,
    private_text: bool,
) -> Result<(DriverFactory, CoordMode), PlatformError> {
    match backend {
        InputBackendKind::LinuxGhost => {
            Err(PlatformError::Input("ghost input requires an explicit ghost target".into()))
        }
        InputBackendKind::Enigo => {
            let mode = if cfg!(all(unix, not(target_os = "macos"))) {
                CoordMode::X11I16
            } else {
                CoordMode::CursorAbsoluteFallback
            };
            let factory: DriverFactory = Box::new(move |_| {
                // Keep `HeldState` as the single authoritative held-input tracker so dropping
                // `Enigo` never releases keys another client owns due to internal state drift.
                let settings = Settings { release_keys_when_dropped: false, ..Settings::default() };
                Enigo::new(&settings)
                    .map(|enigo| (Box::new(enigo) as Box<dyn InputDriver>, mode))
                    .map_err(|e| PlatformError::Input(e.to_string()))
            });
            Ok((factory, mode))
        }
        InputBackendKind::LinuxWaylandPortal => {
            #[cfg(target_os = "linux")]
            {
                let factory: DriverFactory = Box::new(move |shutdown_flag| {
                    match crate::wayland_portal::PortalEisDriver::connect(display.clone(), shutdown_flag) {
                        Ok(drv) => Ok((Box::new(drv) as Box<dyn InputDriver>, CoordMode::WaylandLogical)),
                        Err(err) => {
                            // Only fall back to ydotool when the portal backend definitively lacks
                            // EIS support (e.g. UnknownMethod/RequiresVersion) and a reachable
                            // ydotoold daemon exists; never bypass explicit user consent denial.
                            if !private_text
                                && err.unsupported_eis
                                && crate::list_displays_detailed()
                                    .is_ok_and(|live| ydotool_fallback_safe(&display, &live))
                                && let Ok(ydotool) = crate::ydotool::YdotoolDriver::connect()
                            {
                                warn!(
                                    "Wayland Portal backend does not implement ConnectToEIS ({}); falling back to ydotool",
                                    err.error
                                );
                                return Ok((
                                    Box::new(ydotool) as Box<dyn InputDriver>,
                                    CoordMode::WaylandYdotoolPhysical,
                                ));
                            }
                            Err(err.error)
                        }
                    }
                });
                Ok((factory, CoordMode::WaylandLogical))
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = display;
                Err(PlatformError::Input("LinuxWaylandPortal requires Linux".into()))
            }
        }
        InputBackendKind::LinuxYdotool if private_text => {
            Err(PlatformError::Input("ydotool cannot enter private text without exposing process arguments".into()))
        }
        InputBackendKind::LinuxYdotool => {
            #[cfg(target_os = "linux")]
            {
                let _ = display;
                let factory: DriverFactory = Box::new(|_| {
                    crate::ydotool::YdotoolDriver::connect()
                        .map(|drv| (Box::new(drv) as Box<dyn InputDriver>, CoordMode::WaylandYdotoolPhysical))
                });
                Ok((factory, CoordMode::WaylandYdotoolPhysical))
            }
            #[cfg(not(target_os = "linux"))]
            {
                let _ = display;
                Err(PlatformError::Input("LinuxYdotool requires Linux".into()))
            }
        }
        InputBackendKind::LinuxPerfuncted | InputBackendKind::Unavailable | InputBackendKind::DryRun => {
            let _ = display;
            let factory: DriverFactory =
                Box::new(|_| Err(PlatformError::Input("input worker not used for this backend".into())));
            Ok((factory, CoordMode::WaylandLogical))
        }
    }
}

fn press_input(
    driver: &mut dyn InputDriver,
    held: &mut HeldState,
    input: HeldInput,
    guard: &dyn InputGuard,
) -> Result<(), PlatformError> {
    match input {
        HeldInput::Button(button) => {
            driver.button_cancellable(button, Direction::Press, guard)?;
            held.record_button_down(button);
        }
        HeldInput::Key(key) => {
            driver.key_cancellable(key, Direction::Press, guard)?;
            held.record_key_down_on_driver(driver, key);
        }
    }
    Ok(())
}

fn release_input(
    driver: &mut dyn InputDriver,
    held: &mut HeldState,
    input: HeldInput,
    desktop: &SessionDesktop,
) -> Result<(), PlatformError> {
    let before = desktop.poll();
    if before.access == DesktopAccess::SwitchedAway {
        held.record_release_uncertain(input);
        return Err(PlatformError::DesktopPaused);
    }
    let result = match input {
        HeldInput::Button(button) => driver.button(button, Direction::Release),
        HeldInput::Key(key) => driver.key(key, Direction::Release),
    };
    let after = desktop.poll();
    let switched = after.access == DesktopAccess::SwitchedAway || after.generation != before.generation;
    match result {
        Ok(()) if !switched => match input {
            HeldInput::Button(button) => held.record_button_up(button),
            HeldInput::Key(key) => held.record_key_up_on_driver(driver, key),
        },
        Ok(()) => {
            held.record_release_uncertain(input);
            return Err(PlatformError::DesktopPaused);
        }
        Err(_) => {
            held.record_release_uncertain(input);
            if switched {
                return Err(PlatformError::DesktopPaused);
            }
        }
    }
    result
}

fn click_key(
    driver: &mut dyn InputDriver,
    held: &mut HeldState,
    key: Key,
    guard: &dyn InputGuard,
    desktop: &SessionDesktop,
) -> Result<(), PlatformError> {
    if !driver.supports_split_key_click(key) {
        // Unmapped Unicode characters on Windows fall back to a direction-agnostic Unicode
        // injection in Enigo (`queue_char`), so emit once instead of double-typing.
        driver.key_cancellable(key, Direction::Click, guard)?;
        held.record_key_up_on_driver(driver, key);
        return Ok(());
    }

    let input = HeldInput::Key(key);
    press_input(driver, held, input, guard)?;
    let release_res = release_input(driver, held, input, desktop);

    // On Linux X11, libxdo's keysequence release for shifted Unicode keysyms (e.g. `+`, `!`)
    // implicitly releases Shift (enigo's xdo backend has no raw keycode API). Re-assert Shift so
    // HeldState and the X11 server keymap stay synchronized without affecting Wayland drivers.
    if driver.needs_shift_reassert_after_unicode_click()
        && matches!(key, Key::Unicode(_))
        && held.is_key_confirmed_held(Key::Shift)
        && let Err(err) = guard.before_restore_hold().and_then(|()| driver.key(Key::Shift, Direction::Press))
    {
        held.record_release_uncertain(HeldInput::Key(Key::Shift));
        warn!("Failed to re-assert held Shift after Unicode key click: {err}");
        return release_res.and(Err(err));
    }

    release_res
}

fn scroll_by_tick(
    driver: &mut dyn InputDriver,
    length: i32,
    axis: Axis,
    guard: &dyn InputGuard,
) -> Result<(), PlatformError> {
    for _ in 0..length.unsigned_abs() {
        guard.before_pointer_event(driver.location().ok())?;
        driver.scroll(length.signum(), axis)?;
    }
    Ok(())
}

fn emit_scroll_chunked(
    driver: &mut dyn InputDriver,
    mut remaining: i32,
    axis: Axis,
    guard: &dyn InputGuard,
) -> Result<(), PlatformError> {
    let sign = remaining.signum();
    while remaining != 0 {
        let step_mag = remaining.abs().min(SCROLL_CHUNK_TICKS);
        let step = step_mag * sign;
        driver.scroll_cancellable(step, axis, guard)?;
        remaining -= step;
    }
    Ok(())
}

fn emit_text_chunked(driver: &mut dyn InputDriver, text: &str, guard: &dyn InputGuard) -> Result<(), PlatformError> {
    driver.validate_text_cancellable(text, guard)?;
    let mut rest = text;
    loop {
        let end = rest.grapheme_indices(true).nth(guard.text_graphemes().max(1)).map_or(rest.len(), |(end, _)| end);
        driver.text_cancellable(&rest[..end], guard)?;
        rest = &rest[end..];
        if rest.is_empty() {
            return Ok(());
        }
    }
}

fn checked_move_target_for_driver(
    driver: &dyn InputDriver,
    x: i32,
    y: i32,
    coord: Coordinate,
    coord_mode: CoordMode,
    guard: &dyn InputGuard,
) -> Result<(i32, i32, Coordinate), PlatformError> {
    if coord == Coordinate::Rel
        && coord_mode == CoordMode::CursorAbsoluteFallback
        && !driver.supports_native_relative_move()
    {
        // Compute the absolute destination from a single cursor sample in wider i64 arithmetic so
        // native Windows/macOS Enigo backends never perform unchecked `i32` addition.
        let (cx, cy) = driver.location_cancellable(guard)?;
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
    coord_mode: CoordMode,
    held: &mut HeldState,
    cmd: &CommandBody,
    guard: &dyn InputGuard,
    desktop: &SessionDesktop,
) -> Result<Option<String>, PlatformError> {
    match &cmd.kind {
        CommandKind::Move => {
            let (x, y, coord) = resolve_move_target(display, cmd, coord_mode)?;
            let (tx, ty, target_coord) = checked_move_target_for_driver(driver, x, y, coord, coord_mode, guard)?;
            driver.move_mouse_cancellable(tx, ty, target_coord, guard)?;
        }
        CommandKind::Click => {
            let btn = parse_mouse_button(cmd.button.as_deref())?;
            let count = parse_click_count(cmd.action.as_deref());
            if cmd.x.is_some() || cmd.y.is_some() {
                let (x, y, coord) = resolve_move_target(display, cmd, coord_mode)?;
                let (tx, ty, target_coord) = checked_move_target_for_driver(driver, x, y, coord, coord_mode, guard)?;
                driver.move_mouse_cancellable(tx, ty, target_coord, guard)?;
            }
            let input = HeldInput::Button(btn);
            for _ in 0..count {
                press_input(driver, held, input, guard)?;
                release_input(driver, held, input, desktop)?;
            }
        }
        CommandKind::Drag => {
            let btn = parse_mouse_button(cmd.button.as_deref())?;
            let from_pt =
                cmd.from.map(|from| resolve_point_checked(display, from.x, from.y, coord_mode)).transpose()?;
            let to_target = if let Some(to) = cmd.to {
                let (tx, ty) = resolve_point_checked(display, to.x, to.y, coord_mode)?;
                (tx, ty, Coordinate::Abs)
            } else if cmd.x.is_some() || cmd.y.is_some() {
                resolve_move_target(display, cmd, coord_mode)?
            } else {
                return Err(PlatformError::Input("missing drag destination coordinates".into()));
            };

            if driver.drag_uses_relative_segment() {
                if to_target.2 == Coordinate::Abs && from_pt.is_none() {
                    return Err(PlatformError::Input(
                        "absolute drag without an explicit start point is unsupported on ydotool; specify both 'from' and 'to' or use relative drag".into(),
                    ));
                }
                if from_pt.is_some() && (held.has_any_button_held() || driver.has_uncertain_button_hold()) {
                    return Err(PlatformError::Input(
                        "cannot start an absolute ydotool drag while a mouse button is already held; release held buttons first".into(),
                    ));
                }
            }
            if let Some((fx, fy)) = from_pt {
                driver.move_mouse_cancellable(fx, fy, Coordinate::Abs, guard)?;
            }
            let (tx, ty, target_coord) =
                checked_move_target_for_driver(driver, to_target.0, to_target.1, to_target.2, coord_mode, guard)?;
            let (drag_tx, drag_ty, drag_coord) = if target_coord == Coordinate::Abs
                && driver.drag_uses_relative_segment()
            {
                let (fx, fy) = from_pt.expect("validated above for ydotool absolute drag");
                let dx = tx.checked_sub(fx).ok_or_else(|| PlatformError::Input("drag delta X overflows i32".into()))?;
                let dy = ty.checked_sub(fy).ok_or_else(|| PlatformError::Input("drag delta Y overflows i32".into()))?;
                (dx, dy, Coordinate::Rel)
            } else {
                (tx, ty, target_coord)
            };
            let input = HeldInput::Button(btn);
            press_input(driver, held, input, guard)?;
            let move_res = driver.move_mouse_cancellable(drag_tx, drag_ty, drag_coord, guard);
            let release_res = release_input(driver, held, input, desktop);
            if let Err(err) = &release_res {
                warn!("Failed to release drag button {btn:?}: {err}");
            }
            move_res?;
            release_res?;
        }
        CommandKind::Scroll => {
            let dy = scroll_pixels_to_ticks(cmd.dy)?;
            let dx = scroll_pixels_to_ticks(cmd.dx)?;
            if dy != 0 {
                emit_scroll_chunked(driver, dy, Axis::Vertical, guard)?;
            }
            if dx != 0 {
                emit_scroll_chunked(driver, dx, Axis::Horizontal, guard)?;
            }
        }
        CommandKind::Text => {
            let text = cmd.text.as_deref().unwrap_or("");
            if !text.is_empty() {
                emit_text_chunked(driver, text, guard)?;
            }
        }
        CommandKind::Press => {
            let key = parse_press_command(cmd)?;
            click_key(driver, held, key, guard, desktop)?;
        }
        CommandKind::Hold => {
            let input = parse_hold_command(cmd)?;
            let already_held = held
                .items
                .iter()
                .any(|entry| !entry.release_uncertain && driver.release_clears_hold(input, entry.input));
            press_input(driver, held, input, guard)?;
            let result = guard.check_cancelled();
            if !already_held && result.is_err() {
                release_input(driver, held, input, desktop)?;
            }
            return result.map(|()| None);
        }
        CommandKind::Release => {
            release_all_on_driver(driver, held, ReleasePassKind::Standard, desktop)?;
        }
        CommandKind::Hotkey => {
            let parts = parse_hotkey_command(cmd)?;
            let (&final_key, modifiers) =
                parts.split_last().ok_or_else(|| PlatformError::Input("empty hotkey".into()))?;

            // Reject hotkeys when any standard modifier (which could combine into the chord, e.g.
            // uncertain Ctrl turning `alt+c` into `ctrl+alt+c`) or any modifier named in the chord
            // has an uncertain release/press state.
            if held.has_any_uncertain_modifier() || driver.has_any_uncertain_modifier_hold() {
                return Err(PlatformError::Input(
                    "cannot run hotkey while a modifier has an uncertain release state; release or re-hold it first"
                        .into(),
                ));
            }
            for &modifier in modifiers {
                if held.is_key_release_uncertain(driver, modifier) || driver.has_uncertain_key_hold(modifier) {
                    return Err(PlatformError::Input(format!(
                        "cannot run hotkey while modifier {modifier:?} has an uncertain release state; release or re-hold it first"
                    )));
                }
            }

            // Reuse modifiers confirmed held by an explicit `hold` command; acquire and unwind
            // only modifiers newly pressed for this hotkey.
            let mut acquired_modifiers = Vec::with_capacity(modifiers.len());
            let action = (|| {
                for &modifier in modifiers {
                    guard.check_cancelled()?;
                    guard.check_desktop()?;
                    if held.is_key_confirmed_held_on_driver(driver, modifier) {
                        continue;
                    }
                    let input = HeldInput::Key(modifier);
                    press_input(driver, held, input, guard)?;
                    acquired_modifiers.push(input);
                }
                click_key(driver, held, final_key, guard, desktop)
            })();

            let mut release_err = None;
            for input in acquired_modifiers.into_iter().rev() {
                if let Err(err) = release_input(driver, held, input, desktop) {
                    warn!("Failed to release hotkey modifier {input:?}: {err}");
                    release_err.get_or_insert(err);
                }
            }
            action?;
            if let Some(err) = release_err {
                return Err(err);
            }
        }
        other => {
            return Err(PlatformError::Input(format!("unsupported desktop command: {}", command_kind_label(other))));
        }
    }
    guard.check_cancelled()?;
    Ok(None)
}

fn release_all_on_driver(
    driver: &mut dyn InputDriver,
    held: &mut HeldState,
    pass_kind: ReleasePassKind,
    desktop: &SessionDesktop,
) -> Result<(), PlatformError> {
    if held.is_empty() && !driver.has_any_uncertain_hold() {
        return Ok(());
    }
    let before = desktop.poll();
    if before.access == DesktopAccess::SwitchedAway {
        held.mark_all_release_uncertain();
        return Err(PlatformError::DesktopPaused);
    }
    let max_attempts = driver.max_release_attempts();
    let tracked = held.snapshot_reverse_with_remaining(max_attempts);
    let desktop_switched = || {
        let now = desktop.poll();
        now.access == DesktopAccess::SwitchedAway || now.generation != before.generation
    };
    let outcome = driver.release_held(&tracked, pass_kind, &desktop_switched);
    let switched = outcome.desktop_paused || desktop_switched();
    // Record releases that completed cleanly before any desktop switch so they are not re-sent on
    // return, then mark all remaining unreleased holds uncertain if a switch interrupted cleanup.
    held.record_release_pass(&outcome);
    if switched {
        held.mark_all_release_uncertain();
        return Err(PlatformError::DesktopPaused);
    }
    if let Some(err) = outcome.first_error {
        return Err(err);
    }
    if held.has_exhausted_holds(max_attempts) {
        return Err(PlatformError::Input("held input(s) remain unreleased after retry limit".into()));
    }
    Ok(())
}

fn check_x11_i16_coord(x: i32, y: i32, x11_i16_bounds: bool) -> Result<(i32, i32), PlatformError> {
    if x11_i16_bounds && (i16::try_from(x).is_err() || i16::try_from(y).is_err()) {
        return Err(PlatformError::Input(format!("coordinate ({x}, {y}) out of X11 i16 range")));
    }
    Ok((x, y))
}

fn picture_command(cmd: &CommandBody, display: &DisplayInfo, picture: PictureSize) -> Option<CommandBody> {
    if !matches!(cmd.kind, CommandKind::Move | CommandKind::Click | CommandKind::Drag) {
        return None;
    }
    let mut mapped = cmd.clone();
    if let (Some(x), Some(y)) = (cmd.x, cmd.y) {
        let (x, y) = if cmd.relative == Some(true) {
            display.picture_offset(x, y, picture)
        } else {
            display.picture_point(x, y, picture)
        };
        (mapped.x, mapped.y) = (Some(x), Some(y));
    }
    for point in [&mut mapped.from, &mut mapped.to].into_iter().flatten() {
        (point.x, point.y) = display.picture_point(point.x, point.y, picture);
    }
    Some(mapped)
}

fn resolve_point_checked(
    display: &DisplayInfo,
    x: f64,
    y: f64,
    coord_mode: CoordMode,
) -> Result<(i32, i32), PlatformError> {
    if !x.is_finite() || !y.is_finite() {
        return Err(PlatformError::Input("non-finite coordinate".into()));
    }
    if coord_mode == CoordMode::WaylandYdotoolPhysical {
        #[cfg(any(target_os = "linux", test))]
        {
            return crate::ydotool::resolve_ydotool_point(display, x, y);
        }
    }
    let (px, py) = display.resolve_point(x, y, None);
    check_x11_i16_coord(px, py, coord_mode == CoordMode::X11I16)
}

fn resolve_move_target(
    display: &DisplayInfo,
    cmd: &CommandBody,
    coord_mode: CoordMode,
) -> Result<(i32, i32, Coordinate), PlatformError> {
    if cmd.relative == Some(true) && cmd.absolute == Some(true) {
        return Err(PlatformError::Input("command cannot set both absolute and relative coordinates".into()));
    }
    let (x, y) = resolve_xy(display, cmd, coord_mode)?;
    let coord = if cmd.relative == Some(true) { Coordinate::Rel } else { Coordinate::Abs };
    Ok((x, y, coord))
}

fn resolve_xy(display: &DisplayInfo, cmd: &CommandBody, coord_mode: CoordMode) -> Result<(i32, i32), PlatformError> {
    let x = cmd.x.ok_or_else(|| PlatformError::Input("missing x coordinate".into()))?;
    let y = cmd.y.ok_or_else(|| PlatformError::Input("missing y coordinate".into()))?;
    if !x.is_finite() || !y.is_finite() {
        return Err(PlatformError::Input("non-finite coordinate".into()));
    }
    if cmd.relative == Some(true) {
        if coord_mode == CoordMode::WaylandYdotoolPhysical {
            #[cfg(any(target_os = "linux", test))]
            {
                return crate::ydotool::resolve_ydotool_relative(display, x, y);
            }
        }
        let rx = x.round();
        let ry = y.round();
        let x11_i16_bounds = coord_mode == CoordMode::X11I16;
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
    resolve_point_checked(display, x, y, coord_mode)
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

fn parse_press_command(cmd: &CommandBody) -> Result<Key, PlatformError> {
    let key_name = cmd
        .key
        .as_deref()
        .or(cmd.character.as_deref())
        .ok_or_else(|| PlatformError::Input("missing key in press command".into()))?;
    parse_key(key_name)
}

fn parse_hold_command(cmd: &CommandBody) -> Result<HeldInput, PlatformError> {
    let key_name = cmd.key.as_deref().or(cmd.character.as_deref());
    Ok(match (cmd.button.as_deref(), key_name) {
        (Some(_), Some(_)) => {
            return Err(PlatformError::Input("hold command cannot specify both button and key".into()));
        }
        (Some(btn), None) => HeldInput::Button(parse_mouse_button(Some(btn))?),
        (None, Some(key)) => HeldInput::Key(parse_key(key)?),
        (None, None) => {
            return Err(PlatformError::Input("missing button or key in hold command".into()));
        }
    })
}

fn parse_hotkey_command(cmd: &CommandBody) -> Result<Vec<Key>, PlatformError> {
    let seq = cmd
        .name
        .as_deref()
        .or(cmd.key.as_deref())
        .ok_or_else(|| PlatformError::Input("missing hotkey sequence".into()))?;
    parse_hotkey_sequence(seq)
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
        let key = parse_key(part)?;
        // Compare translated keys: e.g. cmd means Control off macOS and Meta on macOS.
        if is_modifier_key(key) && parts.contains(&key) {
            return Err(PlatformError::Input("duplicate modifier in hotkey".into()));
        }
        parts.push(key);
    }
    Ok(parts)
}

pub(crate) fn parse_mouse_button(name: Option<&str>) -> Result<Button, PlatformError> {
    match name.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
        None | Some("left") => Ok(Button::Left),
        Some("right") => Ok(Button::Right),
        Some("middle") => Ok(Button::Middle),
        Some(other) => Err(PlatformError::Input(format!("Unsupported mouse button: {other}"))),
    }
}

/// Maps Skydive key names (including cross-platform `cmd`/`super`/`ctrl` translation).
pub(crate) fn parse_key(name: &str) -> Result<Key, PlatformError> {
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
    use crate::DisplayDiscovery;

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub(super) enum DriverEvent {
        Move { x: i32, y: i32, coord: Coordinate },
        Button { button: Button, direction: Direction },
        Scroll { length: i32, axis: Axis },
        Text(String),
        Key { key: Key, direction: Direction },
    }

    #[derive(Default)]
    pub(super) struct MockDriverState {
        pub(super) events: Vec<DriverEvent>,
        cancel_after: Option<(usize, tokio::sync::watch::Sender<bool>)>,
        disconnect_after: Option<(usize, Arc<Mutex<DisplayDiscovery>>)>,
        pub(super) cursor: (i32, i32),
        pub(super) no_location: bool,
        pub(super) location_reads: usize,
        pub(super) uncertain_hold: bool,
        pub(super) on_event: Option<Arc<dyn Fn() + Send + Sync>>,
        pub(super) cursor_after: Option<(usize, Option<(i32, i32)>)>,
        pub(super) track_cursor_on_abs: bool,
        unmapped_unicode_keys: Vec<char>,
        thread_ids: Vec<ThreadId>,
        in_tokio_runtime: Vec<bool>,
        fail_on_move: Option<String>,
        pub(super) fail_on_key: Option<(Key, Direction, String)>,
        pub(super) stuck_button: Option<Button>,
        pub(super) fail_on_button: Option<(Button, Direction, String)>,
        text_chunk_delay: Option<Duration>,
        key_press_delay: Option<Duration>,
        pub(super) pause_release: Option<(oneshot::Sender<()>, mpsc::Receiver<()>)>,
        invalidated: InvalidatedHolds,
    }

    impl MockDriverState {
        fn record(&mut self, event: DriverEvent) {
            self.events.push(event);
            if let Some(on_event) = &self.on_event {
                on_event();
            }
            if let Some((count, cursor)) = self.cursor_after
                && self.events.len() == count
            {
                match cursor {
                    Some(cursor) => self.cursor = cursor,
                    None => self.no_location = true,
                }
            }
            if let Some((count, live)) = &self.disconnect_after
                && self.events.len() == *count
            {
                live.lock().unwrap().displays.clear();
            }
            if let Some((count, sender)) = &self.cancel_after
                && self.events.len() == *count
            {
                sender.send_replace(true);
            }
        }
    }

    pub(super) struct MockDriver {
        pub(super) state: Arc<Mutex<MockDriverState>>,
        pub(super) x11_mode: bool,
    }

    impl MockDriver {
        fn record_thread(&self) {
            let mut st = self.state.lock().unwrap();
            st.thread_ids.push(thread::current().id());
            st.in_tokio_runtime.push(tokio::runtime::Handle::try_current().is_ok());
        }
    }

    impl InputDriver for MockDriver {
        fn take_invalidated_holds(&mut self) -> InvalidatedHolds {
            std::mem::take(&mut self.state.lock().unwrap().invalidated)
        }

        fn move_mouse(&mut self, x: i32, y: i32, coordinate: Coordinate) -> Result<(), PlatformError> {
            self.record_thread();
            let mut st = self.state.lock().unwrap();
            if let Some(err) = st.fail_on_move.take() {
                return Err(PlatformError::Input(err));
            }
            if st.track_cursor_on_abs && coordinate == Coordinate::Abs {
                st.cursor = (x, y);
            }
            st.record(DriverEvent::Move { x, y, coord: coordinate });
            Ok(())
        }

        fn location(&self) -> Result<(i32, i32), PlatformError> {
            let mut st = self.state.lock().unwrap();
            st.location_reads += 1;
            (!st.no_location)
                .then_some(st.cursor)
                .ok_or_else(|| PlatformError::Input("cursor location readback is unavailable".into()))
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
            if direction == Direction::Release && st.stuck_button == Some(button) {
                return Err(PlatformError::Input("button stuck".into()));
            }
            st.record(DriverEvent::Button { button, direction });
            if direction == Direction::Release
                && let Some((released, resume)) = st.pause_release.take()
            {
                drop(st);
                released.send(()).unwrap();
                resume.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            Ok(())
        }

        fn scroll(&mut self, length: i32, axis: Axis) -> Result<(), PlatformError> {
            self.record_thread();
            let mut st = self.state.lock().unwrap();
            st.record(DriverEvent::Scroll { length, axis });
            Ok(())
        }

        fn scroll_cancellable(&mut self, length: i32, axis: Axis, guard: &dyn InputGuard) -> Result<(), PlatformError> {
            scroll_by_tick(self, length, axis, guard)
        }

        fn text(&mut self, text: &str) -> Result<(), PlatformError> {
            self.record_thread();
            let delay = {
                let mut st = self.state.lock().unwrap();
                st.record(DriverEvent::Text(text.to_string()));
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
                st.record(DriverEvent::Key { key, direction });
                if direction == Direction::Release
                    && let Some((released, resume)) = st.pause_release.take()
                {
                    drop(st);
                    released.send(()).unwrap();
                    resume.recv_timeout(Duration::from_secs(5)).unwrap();
                    return Ok(());
                }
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

        fn supports_native_relative_move(&self) -> bool {
            self.x11_mode
        }

        fn has_any_uncertain_hold(&self) -> bool {
            self.state.lock().unwrap().uncertain_hold
        }

        fn needs_shift_reassert_after_unicode_click(&self) -> bool {
            self.x11_mode && cfg!(all(unix, not(target_os = "macos")))
        }
    }

    pub(super) fn test_display() -> DisplayInfo {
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
        let coord_mode = if x11_i16_bounds { CoordMode::X11I16 } else { CoordMode::CursorAbsoluteFallback };
        let factory: DriverFactory = Box::new(move |_| {
            called_clone.store(true, Ordering::SeqCst);
            Ok((
                Box::new(MockDriver { state: state_clone, x11_mode: x11_i16_bounds }) as Box<dyn InputDriver>,
                coord_mode,
            ))
        });
        let exec = DesktopCommandExecutor::new_with_driver_factory(
            ExecutorConfig {
                dry_run,
                display: test_display(),
                ghost: None,
                force_backend: Some(InputBackendKind::Enigo),
                privacy: None,
            },
            Arc::new(OverlayState::new()),
            factory,
            coord_mode,
        )
        .unwrap();
        (exec, state, factory_called)
    }

    fn mock_executor(dry_run: bool) -> (DesktopCommandExecutor, Arc<Mutex<MockDriverState>>, Arc<AtomicBool>) {
        mock_executor_with_bounds(dry_run, true)
    }

    fn live_executor(
        layout: &Arc<Mutex<DisplayDiscovery>>,
        mode: CoordMode,
    ) -> (DesktopCommandExecutor, Arc<Mutex<MockDriverState>>) {
        let state = Arc::new(Mutex::new(MockDriverState::default()));
        let driver_state = Arc::clone(&state);
        let display = layout.lock().unwrap().primary_display().unwrap();
        let live = Arc::clone(layout);
        let (server, initial_mode) = match mode {
            CoordMode::WaylandLogical | CoordMode::WaylandYdotoolPhysical => {
                (DisplayServer::Wayland, CoordMode::WaylandLogical)
            }
            _ => (DisplayServer::X11, mode),
        };
        let backend = initial_mode.layout().0;
        let exec = DesktopCommandExecutor::new_with_resolved_backend(
            ExecutorConfig { dry_run: false, display, ghost: None, force_backend: Some(backend), privacy: None },
            server,
            backend,
            Arc::new(OverlayState::new()),
            Box::new(move |_| {
                Ok((Box::new(MockDriver { state: driver_state, x11_mode: mode == CoordMode::X11I16 }), mode))
            }),
            initial_mode,
            Arc::new(move || Ok(live.lock().unwrap().clone())),
            None,
            GrabRoute::default(),
            None,
        )
        .unwrap();
        (exec, state)
    }

    fn x11_layout() -> Arc<Mutex<DisplayDiscovery>> {
        Arc::new(Mutex::new(DisplayDiscovery::with_authority(
            vec![test_display()],
            DisplayCoordinateSpace::Physical,
            true,
        )))
    }

    #[tokio::test]
    async fn live_input_without_video_rechecks_identity_geometry_and_authority() {
        let live = x11_layout();
        let (exec, state) = live_executor(&live, CoordMode::X11I16);
        let motion = parse_dsl_line("move 10,20").unwrap();
        assert!(exec.execute("first", &motion).await.ok);
        assert!(exec.execute("second", &motion).await.ok);
        let expected = DriverEvent::Move { x: 110, y: 70, coord: Coordinate::Abs };
        for changed in [
            DisplayInfo { x: 0, ..test_display() },
            DisplayInfo { y: 0, ..test_display() },
            DisplayInfo { width: 1280, ..test_display() },
            DisplayInfo { height: 720, ..test_display() },
            DisplayInfo { scale_factor: 1.25, ..test_display() },
            DisplayInfo { name: "replacement".into(), ..test_display() },
            DisplayInfo { id: 2, ..test_display() },
        ] {
            live.lock().unwrap().displays[0] = changed;
            assert!(!exec.execute("changed", &motion).await.ok);
        }
        for layout in [
            DisplayDiscovery::with_authority(vec![], DisplayCoordinateSpace::Physical, true),
            DisplayDiscovery::with_authority(vec![test_display()], DisplayCoordinateSpace::Physical, false),
            DisplayDiscovery::with_authority(vec![test_display()], DisplayCoordinateSpace::Logical, true),
            DisplayDiscovery::with_authority(
                vec![test_display(), test_display()],
                DisplayCoordinateSpace::Physical,
                true,
            ),
        ] {
            *live.lock().unwrap() = layout;
            assert!(!exec.execute("unverified", &parse_dsl_line("press delete").unwrap()).await.ok);
        }
        assert_eq!(state.lock().unwrap().events, [expected.clone(), expected]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn input_rechecks_layout_but_only_repeats_warnings_when_it_changes_or_reconnects() {
        use crate::display::{count_display_warnings, discover_gnome};

        count_display_warnings(|count| {
            let complete = Arc::new(AtomicBool::new(true));
            let live = Arc::clone(&complete);
            let discover =
                linux_input_discovery(move |warnings| discover_gnome(warnings, 7, live.load(Ordering::Relaxed), 6144));
            for _ in 0..3 {
                assert!(discover().unwrap().has_portal_layout());
                assert_eq!(count(), 1);
            }
            complete.store(false, Ordering::Relaxed);
            assert!(!discover().unwrap().has_portal_layout());
            assert_eq!(count(), 2);
            let reconnect = linux_input_discovery(|warnings| discover_gnome(warnings, 7, false, 6144));
            assert!(!reconnect().unwrap().has_portal_layout());
            assert_eq!(count(), 3);
        });
    }

    const PICTURE: PictureSize = PictureSize { width: 1280, height: 720 };

    fn uhd_layout() -> Arc<Mutex<DisplayDiscovery>> {
        Arc::new(Mutex::new(DisplayDiscovery::with_authority(
            vec![DisplayInfo { x: 0, y: 0, width: 3840, height: 2160, ..test_display() }],
            DisplayCoordinateSpace::Physical,
            true,
        )))
    }

    fn moves(state: &Mutex<MockDriverState>) -> Vec<(i32, i32, Coordinate)> {
        let events = state.lock().unwrap().events.clone();
        events
            .into_iter()
            .filter_map(|event| match event {
                DriverEvent::Move { x, y, coord } => Some((x, y, coord)),
                _ => None,
            })
            .collect()
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn logical_pointer_lands_under_the_picture_pixel() {
        let gnome = Arc::new(Mutex::new(crate::display::gnome_fractional_discovery()));
        let (portal, state) = live_executor(&gnome, CoordMode::WaylandLogical);
        portal.set_picture_size(PICTURE);
        for line in ["move 165,77", "move 390,172"] {
            assert!(portal.execute(line, &parse_dsl_line(line).unwrap()).await.ok);
        }
        assert_eq!(moves(&state), [(396, 185, Coordinate::Abs), (936, 413, Coordinate::Abs)]);

        let display = DisplayInfo { x: 0, y: 0, scale_factor: 2.0, ..test_display() };
        let mut integer = DisplayDiscovery::with_authority(vec![display], DisplayCoordinateSpace::Logical, false);
        integer.wayland_hidpi_geometry_authoritative = true;
        let (ydotool, state) = live_executor(&Arc::new(Mutex::new(integer)), CoordMode::WaylandYdotoolPhysical);
        ydotool.set_picture_size(PICTURE);
        assert!(ydotool.execute("move", &parse_dsl_line("move 165,77").unwrap()).await.ok);
        assert_eq!(moves(&state), [(495, 231, Coordinate::Abs)]);
    }

    #[tokio::test]
    async fn physical_pointer_lands_under_the_picture_pixel() {
        let (exec, state) = live_executor(&uhd_layout(), CoordMode::X11I16);
        let motion = parse_dsl_line("move 165,77").unwrap();
        assert!(exec.execute("native", &motion).await.ok);
        exec.set_picture_size(PICTURE);
        assert!(exec.execute("picture", &motion).await.ok);
        assert_eq!(moves(&state), [(165, 77, Coordinate::Abs), (495, 231, Coordinate::Abs)]);
    }

    #[tokio::test]
    async fn picture_pixels_scale_offsets_and_drags_but_not_normalized_points() {
        let (exec, state) = live_executor(&uhd_layout(), CoordMode::X11I16);
        exec.set_picture_size(PICTURE);
        let mut offset = CommandBody::empty(CommandKind::Move);
        (offset.x, offset.y, offset.relative) = (Some(10.0), Some(-20.0), Some(true));
        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.from = Some(CommandPoint { x: 0.0, y: 360.0 });
        drag.to = Some(CommandPoint { x: 2000.0, y: -5.0 });
        for (id, cmd) in [
            ("center", parse_dsl_line("move 0.5,0.5").unwrap()),
            ("offset", offset),
            ("click", parse_dsl_line("click 640,360").unwrap()),
            ("drag", drag),
        ] {
            assert!(exec.execute(id, &cmd).await.ok, "{id}");
        }
        assert_eq!(
            moves(&state),
            [
                (1920, 1080, Coordinate::Abs),
                (30, -60, Coordinate::Rel),
                (1920, 1080, Coordinate::Abs),
                (0, 1080, Coordinate::Abs),
                (3839, 0, Coordinate::Abs),
            ]
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn native_wayland_rechecks_logical_geometry_before_backend_conversion() {
        let live = Arc::new(Mutex::new(crate::display::gnome_fractional_discovery()));
        let (portal, state) = live_executor(&live, CoordMode::WaylandLogical);
        let motion = parse_dsl_line("move 0.5,0.5").unwrap();
        assert!(portal.execute("fractional", &motion).await.ok);
        assert_eq!(state.lock().unwrap().events, [DriverEvent::Move { x: 1536, y: 864, coord: Coordinate::Abs }]);
        let (fallback, state) = live_executor(&live, CoordMode::WaylandYdotoolPhysical);
        assert!(!fallback.execute("fractional", &motion).await.ok);
        assert!(state.lock().unwrap().events.is_empty());
        live.lock().unwrap().wayland_hidpi_geometry_authoritative = false;
        assert!(!portal.execute("lost", &motion).await.ok);

        let display = DisplayInfo { x: 0, y: 0, scale_factor: 2.0, ..test_display() };
        let mut integer = DisplayDiscovery::with_authority(vec![display], DisplayCoordinateSpace::Logical, false);
        integer.wayland_hidpi_geometry_authoritative = true;
        *live.lock().unwrap() = integer;
        let (fallback, state) = live_executor(&live, CoordMode::WaylandYdotoolPhysical);
        assert!(fallback.execute("integer", &motion).await.ok);
        assert_eq!(state.lock().unwrap().events, [DriverEvent::Move { x: 1920, y: 1080, coord: Coordinate::Abs }]);
        live.lock().unwrap().coordinate_space = DisplayCoordinateSpace::Physical;
        assert!(!fallback.execute("wrong space", &motion).await.ok);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn wayland_primary_switch_keeps_input_bound_to_the_original_output() {
        let bound = DisplayInfo { x: 0, y: 0, scale_factor: 2.0, ..test_display() };
        let other = DisplayInfo {
            id: 2,
            name: "other".into(),
            x: 1920,
            y: 0,
            scale_factor: 1.25,
            is_primary: false,
            ..test_display()
        };
        let mut layout =
            DisplayDiscovery::with_authority(vec![bound.clone(), other], DisplayCoordinateSpace::Logical, false);
        layout.wayland_hidpi_geometry_authoritative = true;
        let live = Arc::new(Mutex::new(layout));
        let (portal, logical) = live_executor(&live, CoordMode::WaylandLogical);
        let (fallback, physical) = live_executor(&live, CoordMode::WaylandYdotoolPhysical);
        {
            let mut layout = live.lock().unwrap();
            layout.displays[0].is_primary = false;
            layout.displays[1].is_primary = true;
            assert!(ydotool_fallback_safe(&bound, &layout));
            assert!(layout.primary_for_input_backend(InputBackendKind::LinuxYdotool).is_err());
        }
        let motion = parse_dsl_line("move 0.5,0.5").unwrap();
        assert!(portal.execute("logical", &motion).await.ok);
        assert!(fallback.execute("physical", &motion).await.ok);
        assert_eq!(logical.lock().unwrap().events, [DriverEvent::Move { x: 960, y: 540, coord: Coordinate::Abs }]);
        assert_eq!(physical.lock().unwrap().events, [DriverEvent::Move { x: 1920, y: 1080, coord: Coordinate::Abs }]);
    }

    #[tokio::test]
    async fn layout_change_after_drag_press_stops_motion_and_releases_the_button() {
        let live = x11_layout();
        let (exec, state) = live_executor(&live, CoordMode::X11I16);
        state.lock().unwrap().disconnect_after = Some((2, live));
        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.from = Some(CommandPoint { x: 10.0, y: 20.0 });
        drag.to = Some(CommandPoint { x: 40.0, y: 60.0 });
        assert!(!exec.execute("drag", &drag).await.ok);
        exec.release_all().await.unwrap();
        assert_eq!(
            state.lock().unwrap().events,
            [
                DriverEvent::Move { x: 110, y: 70, coord: Coordinate::Abs },
                DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                DriverEvent::Button { button: Button::Left, direction: Direction::Release },
            ]
        );
    }

    #[tokio::test]
    async fn disconnect_between_steps_stops_text_scroll_and_hotkeys() {
        for line in ["text abcdefghijkl", "scroll 1200", "hotkey ctrl+delete"] {
            let live = x11_layout();
            let (exec, state) = live_executor(&live, CoordMode::X11I16);
            state.lock().unwrap().disconnect_after = Some((1, live));
            let result = exec.execute(line, &parse_dsl_line(line).unwrap()).await;
            assert!(!result.ok, "{line}");
            let events = state.lock().unwrap().events.clone();
            match line {
                "text abcdefghijkl" => assert_eq!(events, [DriverEvent::Text("abcdefgh".into())]),
                "scroll 1200" => assert_eq!(events, [DriverEvent::Scroll { length: 1, axis: Axis::Vertical }]),
                _ => assert_eq!(
                    events,
                    [
                        DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                        DriverEvent::Key { key: Key::Control, direction: Direction::Release },
                    ]
                ),
            }
        }
    }

    #[tokio::test]
    async fn disconnected_display_never_blocks_held_input_cleanup() {
        for cleanup in ["cancel", "release_all", "release", "drop"] {
            let live = x11_layout();
            let (exec, state) = live_executor(&live, CoordMode::X11I16);
            for line in ["hold ctrl", "hold left"] {
                assert!(exec.execute(line, &parse_dsl_line(line).unwrap()).await.ok);
            }
            live.lock().unwrap().displays.clear();
            assert!(!exec.execute("click", &parse_dsl_line("click").unwrap()).await.ok);
            match cleanup {
                "cancel" => exec.cancel_owned_input().await,
                "release_all" => exec.release_all().await.unwrap(),
                "release" => assert!(exec.execute("release", &CommandBody::empty(CommandKind::Release)).await.ok),
                _ => thread::spawn(move || drop(exec)).join().unwrap(),
            }
            assert_eq!(
                state.lock().unwrap().events,
                [
                    DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Release },
                    DriverEvent::Key { key: Key::Control, direction: Direction::Release },
                ],
                "{cleanup}"
            );
        }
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

    type TtyChanges = Arc<Mutex<Vec<(bool, usize)>>>;

    fn guarded_executor(
        tty: impl FnOnce(&TtyChanges) -> signal_keys::fake::FakeTty,
        ready: Option<mpsc::Receiver<()>>,
    ) -> (DesktopCommandExecutor, Arc<Mutex<MockDriverState>>, TtyChanges) {
        let state = Arc::new(Mutex::new(MockDriverState::default()));
        let changes = TtyChanges::default();
        let events = Arc::clone(&state);
        let tty = signal_keys::fake::FakeTty {
            marker: Box::new(move || events.lock().unwrap().events.len()),
            ..tty(&changes)
        };
        let driver_state = Arc::clone(&state);
        let factory: DriverFactory = Box::new(move |_| {
            if let Some(ready) = ready {
                let _ = ready.recv();
            }
            Ok((
                Box::new(MockDriver { state: driver_state, x11_mode: true }) as Box<dyn InputDriver>,
                CoordMode::X11I16,
            ))
        });
        let exec = DesktopCommandExecutor::new_with_terminal(
            ExecutorConfig {
                dry_run: false,
                display: test_display(),
                ghost: None,
                force_backend: Some(InputBackendKind::Enigo),
                privacy: None,
            },
            Arc::new(OverlayState::new()),
            factory,
            CoordMode::X11I16,
            Some(TtySignals::new(Box::new(tty), Duration::from_millis(50))),
        )
        .unwrap();
        (exec, state, changes)
    }

    fn guarding_terminal() -> (DesktopCommandExecutor, Arc<Mutex<MockDriverState>>, TtyChanges) {
        guarded_executor(signal_keys::fake::FakeTty::new, None)
    }

    fn tty_changes_after(changes: &TtyChanges, count: usize) -> Vec<(bool, usize)> {
        let deadline = Instant::now() + Duration::from_secs(5);
        while changes.lock().unwrap().len() < count && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        changes.lock().unwrap().clone()
    }

    async fn run_ok(exec: &DesktopCommandExecutor, line: &str) {
        let res = exec.execute(line, &parse_dsl_line(line).unwrap()).await;
        assert!(res.ok, "{line} failed: {:?}", res.error);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_injected_ctrl_c_reaches_the_desktop_with_this_terminal_signal_keys_off() {
        let (exec, state, changes) = guarding_terminal();
        run_ok(&exec, "hotkey ctrl+c").await;
        assert_eq!(state.lock().unwrap().events.len(), 4);
        assert_eq!(*changes.lock().unwrap(), [(false, 0)], "signal keys go off before Control goes down");
        assert_eq!(tty_changes_after(&changes, 2), [(false, 0), (true, 4)]);
        run_ok(&exec, "hotkey ctrl+a").await;
        run_ok(&exec, "press c").await;
        thread::sleep(Duration::from_millis(150));
        assert_eq!(changes.lock().unwrap().len(), 2, "input that types no signal key leaves the terminal alone");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_held_ctrl_c_keeps_this_terminal_signal_keys_off_until_released() {
        let (exec, _, changes) = guarding_terminal();
        run_ok(&exec, "hold ctrl").await;
        assert!(changes.lock().unwrap().is_empty());
        run_ok(&exec, "press c").await;
        assert_eq!(tty_changes_after(&changes, 2), [(false, 1), (true, 3)]);
        run_ok(&exec, "hold c").await;
        thread::sleep(Duration::from_millis(150));
        assert_eq!(changes.lock().unwrap()[2..], [(false, 3)], "a held chord keeps the signal keys off");
        run_ok(&exec, "release").await;
        assert_eq!(tty_changes_after(&changes, 4)[3], (true, 6));
        run_ok(&exec, "hold c").await;
        run_ok(&exec, "hold ctrl").await;
        exec.release_all().await.unwrap();
        assert_eq!(tty_changes_after(&changes, 6)[4..], [(false, 7), (true, 10)]);
        exec.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signal_keys_come_back_when_the_backend_lets_go_of_a_held_chord_while_idle() {
        let (exec, state, changes) = guarding_terminal();
        run_ok(&exec, "hold ctrl").await;
        run_ok(&exec, "hold c").await;
        assert_eq!(*changes.lock().unwrap(), [(false, 1)]);
        state.lock().unwrap().invalidated = InvalidatedHolds { all: true, ..InvalidatedHolds::default() };
        assert_eq!(tty_changes_after(&changes, 2), [(false, 1), (true, 2)], "no command needed to notice");
        exec.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn signal_keys_come_back_once_the_keys_still_held_repeat_no_signal_key() {
        let (exec, _, changes) = guarding_terminal();
        run_ok(&exec, "hold ctrl").await;
        run_ok(&exec, "hold c").await;
        run_ok(&exec, "press ctrl").await;
        assert_eq!(tty_changes_after(&changes, 2), [(false, 1), (true, 4)], "C alone repeats a plain c");
        exec.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_key_pressed_after_its_hold_no_longer_counts_as_held() {
        let (exec, _, changes) = guarding_terminal();
        run_ok(&exec, "hold c").await;
        run_ok(&exec, "press c").await;
        run_ok(&exec, "hold ctrl").await;
        thread::sleep(Duration::from_millis(150));
        assert!(changes.lock().unwrap().is_empty(), "Control alone repeats nothing");
        exec.shutdown().await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn this_terminal_keeps_its_signal_keys_while_the_backend_starts() {
        let (ready_tx, ready) = mpsc::channel();
        let (exec, state, changes) = guarded_executor(signal_keys::fake::FakeTty::new, Some(ready));
        let exec = Arc::new(exec);
        let chord = tokio::spawn({
            let exec = Arc::clone(&exec);
            async move { exec.execute("c", &parse_dsl_line("hotkey ctrl+c").unwrap()).await }
        });
        tokio::time::sleep(Duration::from_millis(150)).await;
        assert!(changes.lock().unwrap().is_empty(), "the operator's Ctrl+C still works during consent");
        ready_tx.send(()).unwrap();
        assert!(chord.await.unwrap().ok);
        assert_eq!(state.lock().unwrap().events.len(), 4);
        assert_eq!(tty_changes_after(&changes, 2), [(false, 0), (true, 4)]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_signal_chord_fails_without_typing_when_this_terminal_keeps_its_signal_keys() {
        let (exec, state, changes) = guarded_executor(
            |changes| signal_keys::fake::FakeTty { fail: true, ..signal_keys::fake::FakeTty::new(changes) },
            None,
        );
        let res = exec.execute("c", &parse_dsl_line("hotkey ctrl+c").unwrap()).await;
        assert!(!res.ok);
        assert!(res.error.unwrap().contains("signal keys"));
        assert!(state.lock().unwrap().events.is_empty(), "nothing reaches the desktop");
        run_ok(&exec, "hotkey ctrl+a").await;
        assert!(changes.lock().unwrap().is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn text_that_could_type_a_signal_key_fails_without_typing() {
        let (exec, state, changes) = guarding_terminal();
        run_ok(&exec, "hold ctrl").await;
        let res = exec.execute("t", &parse_dsl_line("type cat").unwrap()).await;
        assert!(!res.ok);
        assert!(res.error.unwrap().contains("signal key"));
        assert_eq!(state.lock().unwrap().events.len(), 1, "only the held Control reached the desktop");
        exec.shutdown().await.unwrap();
        assert!(changes.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn dry_run_rejects_invalid_key_names_without_initializing_input() {
        let (exec, state, factory_called) = mock_executor(true);
        for line in ["press not_a_key", "hold not_a_key", "hotkey ctrl+not_a_key", "hotkey alt++tab"] {
            let result = exec.execute("invalid", &parse_dsl_line(line).unwrap()).await;
            assert!(!result.ok, "dry-run accepted {line}");
        }
        assert!(!factory_called.load(Ordering::SeqCst));
        assert!(state.lock().unwrap().events.is_empty());
    }

    #[tokio::test]
    async fn duplicate_hotkey_modifiers_are_rejected_before_any_key_is_sent() {
        for dry_run in [false, true] {
            let (exec, state, _) = mock_executor(dry_run);
            for line in ["hotkey ctrl+control+f", "hotkey Alt+option", "hotkey shift+ctrl+SHIFT+a"] {
                let result = exec.execute("duplicate", &parse_dsl_line(line).unwrap()).await;
                assert!(!result.ok, "accepted {line} (dry_run={dry_run})");
            }
            assert!(state.lock().unwrap().events.is_empty());
        }
        assert_eq!(parse_hotkey_sequence("ctrl+cmd+f").is_ok(), cfg!(target_os = "macos"));
        assert_eq!(parse_hotkey_sequence("super+cmd+f").is_err(), cfg!(target_os = "macos"));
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
    async fn text_chunks_preserve_controls_and_extended_graphemes() {
        for cluster in ["\r\n", "e\u{301}", "👩🏽‍💻", "🇨🇦", "a\u{301}\u{302}\u{303}\u{304}\u{305}\u{306}\u{307}\u{308}"]
        {
            let (exec, state, _) = mock_executor(false);
            let prefix = "a".repeat(TEXT_CHUNK_GRAPHEMES - 1);
            let text = format!("{prefix}{cluster}\tb\nc\\d\re");
            let mut cmd = CommandBody::empty(CommandKind::Text);
            cmd.text = Some(text.clone());
            assert!(exec.execute("text", &cmd).await.ok);
            let state = state.lock().unwrap();
            let chunks: Vec<_> = state
                .events
                .iter()
                .map(|event| match event {
                    DriverEvent::Text(text) => text.as_str(),
                    _ => panic!("unexpected input: {event:?}"),
                })
                .collect();
            assert!(chunks.len() >= 2);
            assert_eq!(chunks.concat(), text);
            assert!(chunks.iter().any(|chunk| chunk.contains(cluster)), "{chunks:?}");
        }
    }

    #[test]
    fn cancellation_during_drag_press_skips_move_and_releases_button() {
        let state = Arc::new(Mutex::new(MockDriverState::default()));
        let mut driver = MockDriver { state: Arc::clone(&state), x11_mode: true };
        let mut held = HeldState::default();
        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.from = Some(CommandPoint { x: 10.0, y: 20.0 });
        drag.to = Some(CommandPoint { x: 40.0, y: 60.0 });
        let desktop = SessionDesktop::for_current_session();
        let result = execute_on_driver(
            &mut driver,
            &test_display(),
            CoordMode::X11I16,
            &mut held,
            &drag,
            &|| state.lock().unwrap().events.len() >= 2,
            &desktop,
        );
        assert_eq!(
            state.lock().unwrap().events,
            [
                DriverEvent::Move { x: 110, y: 70, coord: Coordinate::Abs },
                DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                DriverEvent::Button { button: Button::Left, direction: Direction::Release },
            ]
        );
        assert!(result.unwrap_err().to_string().contains("cancelled"));
        assert!(held.is_empty());
    }

    async fn assert_cancelled_after(cmd: CommandBody, after: usize, mut expected: Vec<DriverEvent>) {
        let (exec, state, _) = mock_executor(false);
        let (sender, receiver) = tokio::sync::watch::channel(false);
        state.lock().unwrap().cancel_after = Some((after, sender));
        let result = exec.execute_cancellable("cancel", &cmd, Some(&receiver)).await;
        assert!(!result.ok);
        assert!(result.error.unwrap().contains("cancelled"));
        assert_eq!(state.lock().unwrap().events, expected);

        assert!(exec.execute("next", &parse_dsl_line("press delete").unwrap()).await.ok);
        exec.release_all().await.unwrap();
        expected.extend([
            DriverEvent::Key { key: Key::Delete, direction: Direction::Press },
            DriverEvent::Key { key: Key::Delete, direction: Direction::Release },
        ]);
        assert_eq!(state.lock().unwrap().events, expected);
    }

    #[tokio::test]
    async fn cancellation_inside_scroll_stops_remaining_ticks_and_second_axis() {
        assert_cancelled_after(
            parse_dsl_line("scroll -1200,240").unwrap(),
            2,
            vec![DriverEvent::Scroll { length: -1, axis: Axis::Vertical }; 2],
        )
        .await;
    }

    #[tokio::test]
    async fn cancellation_after_text_chunk_preserves_embedded_controls() {
        let mut cmd = CommandBody::empty(CommandKind::Text);
        cmd.text = Some("a\tb\nc\\d\r\nmore".into());
        assert_cancelled_after(cmd, 1, vec![DriverEvent::Text("a\tb\nc\\d\r\n".into())]).await;
    }

    #[tokio::test]
    async fn cancellation_during_triple_click_releases_once_and_skips_remaining_clicks() {
        let mut cmd = CommandBody::empty(CommandKind::Click);
        cmd.action = Some("triple".into());
        assert_cancelled_after(
            cmd,
            1,
            vec![
                DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                DriverEvent::Button { button: Button::Left, direction: Direction::Release },
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn cancellation_during_hotkey_unwinds_modifiers_in_reverse_order() {
        assert_cancelled_after(
            parse_dsl_line("hotkey ctrl+shift+alt+a").unwrap(),
            2,
            vec![
                DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                DriverEvent::Key { key: Key::Shift, direction: Direction::Press },
                DriverEvent::Key { key: Key::Shift, direction: Direction::Release },
                DriverEvent::Key { key: Key::Control, direction: Direction::Release },
            ],
        )
        .await;
    }

    #[test]
    fn cancelled_hold_releases_only_the_new_input_without_teardown() {
        for (line, input) in
            [("hold left", HeldInput::Button(Button::Left)), ("hold ctrl", HeldInput::Key(Key::Control))]
        {
            let state = Arc::new(Mutex::new(MockDriverState::default()));
            let mut driver = MockDriver { state: Arc::clone(&state), x11_mode: true };
            let mut held = HeldState::default();
            let prior = HeldInput::Key(Key::Shift);
            press_input(&mut driver, &mut held, prior, &|| false).unwrap();
            let cmd = parse_dsl_line(line).unwrap();
            let desktop = SessionDesktop::for_current_session();
            let result = execute_on_driver(
                &mut driver,
                &test_display(),
                CoordMode::X11I16,
                &mut held,
                &cmd,
                &|| state.lock().unwrap().events.len() >= 2,
                &desktop,
            );
            assert!(result.unwrap_err().to_string().contains("cancelled"));
            assert_eq!(held.snapshot_reverse_with_remaining(None), [(prior, None)]);
            let release = match input {
                HeldInput::Key(key) => DriverEvent::Key { key, direction: Direction::Release },
                HeldInput::Button(button) => DriverEvent::Button { button, direction: Direction::Release },
            };
            assert_eq!(state.lock().unwrap().events.last(), Some(&release));
        }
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
            std::thread::spawn(move || drop(exec)).join().unwrap();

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

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn failed_x11_shift_restore_blocks_hotkeys_until_release() {
        let (exec, state, _) = mock_executor(false);
        assert!(exec.execute("hold", &parse_dsl_line("hold shift").unwrap()).await.ok);
        state.lock().unwrap().fail_on_key = Some((Key::Shift, Direction::Press, "restore failed".into()));
        let result = exec.execute("plus", &parse_dsl_line("press plus").unwrap()).await;
        assert!(result.error.unwrap().contains("restore failed"));
        let hotkey = parse_dsl_line("hotkey shift+delete").unwrap();
        let blocked = exec.execute("blocked", &hotkey).await;
        assert!(blocked.error.unwrap().contains("uncertain"));
        exec.release_all().await.unwrap();
        assert!(exec.execute("next", &hotkey).await.ok);
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn cancellation_during_x11_shift_restore_discovery_skips_the_press() {
        let state = Arc::new(Mutex::new(MockDriverState::default()));
        let driver = MockDriver { state: Arc::clone(&state), x11_mode: true };
        let observed = Arc::clone(&state);
        let (cancel, signal) = tokio::sync::watch::channel(false);
        let exec = DesktopCommandExecutor::new_with_resolved_backend(
            ExecutorConfig {
                dry_run: false,
                display: test_display(),
                ghost: None,
                force_backend: Some(InputBackendKind::Enigo),
                privacy: None,
            },
            DisplayServer::X11,
            InputBackendKind::Enigo,
            Arc::new(OverlayState::new()),
            Box::new(move |_| Ok((Box::new(driver), CoordMode::X11I16))),
            CoordMode::X11I16,
            Arc::new(move || {
                if matches!(
                    observed.lock().unwrap().events.last(),
                    Some(DriverEvent::Key { key: Key::Unicode('+'), direction: Direction::Release })
                ) {
                    cancel.send_replace(true);
                }
                Ok(DisplayDiscovery::with_authority(vec![test_display()], DisplayCoordinateSpace::Physical, true))
            }),
            None,
            GrabRoute::default(),
            None,
        )
        .unwrap();
        assert!(exec.execute("hold", &parse_dsl_line("hold shift").unwrap()).await.ok);
        let plus = parse_dsl_line("press plus").unwrap();
        let result = exec.execute_cancellable("plus", &plus, Some(&signal)).await;
        assert!(result.error.unwrap().contains("cancelled"));
        assert_eq!(
            state.lock().unwrap().events,
            [
                DriverEvent::Key { key: Key::Shift, direction: Direction::Press },
                DriverEvent::Key { key: Key::Unicode('+'), direction: Direction::Press },
                DriverEvent::Key { key: Key::Unicode('+'), direction: Direction::Release },
                DriverEvent::Key { key: Key::Shift, direction: Direction::Release },
            ]
        );
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn dropping_unicode_press_restores_explicit_x11_shift_before_next_hotkey() {
        let (exec, state, _) = mock_executor(false);
        assert!(exec.execute("hold", &parse_dsl_line("hold shift").unwrap()).await.ok);
        let (released, reached_release) = oneshot::channel();
        let (resume, paused) = mpsc::channel();
        state.lock().unwrap().pause_release = Some((released, paused));
        let plus = parse_dsl_line("press plus").unwrap();
        tokio::select! {
            result = exec.execute("plus", &plus) => panic!("press finished before cancellation: {result:?}"),
            released = reached_release => released.unwrap(),
        }
        resume.send(()).unwrap();

        assert!(exec.execute("next", &parse_dsl_line("hotkey shift+delete").unwrap()).await.ok);
        exec.release_all().await.unwrap();
        assert_eq!(
            state.lock().unwrap().events,
            [
                DriverEvent::Key { key: Key::Shift, direction: Direction::Press },
                DriverEvent::Key { key: Key::Unicode('+'), direction: Direction::Press },
                DriverEvent::Key { key: Key::Unicode('+'), direction: Direction::Release },
                DriverEvent::Key { key: Key::Shift, direction: Direction::Press },
                DriverEvent::Key { key: Key::Delete, direction: Direction::Press },
                DriverEvent::Key { key: Key::Delete, direction: Direction::Release },
                DriverEvent::Key { key: Key::Shift, direction: Direction::Release },
            ]
        );
    }

    #[tokio::test]
    async fn dropping_one_execute_future_does_not_cancel_unrelated_queued_request() {
        let (exec, state, _) = mock_executor(false);
        state.lock().unwrap().text_chunk_delay = Some(Duration::from_millis(30));
        let exec = Arc::new(exec);

        let mut text_cmd = CommandBody::empty(CommandKind::Text);
        text_cmd.text = Some("a".repeat(TEXT_CHUNK_GRAPHEMES * 6));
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
        std::thread::spawn(move || drop(exec)).join().unwrap();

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
        let long_text = "a".repeat(TEXT_CHUNK_GRAPHEMES * 10);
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
            std::thread::spawn(move || drop(exec)).join().unwrap();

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
        cmd.text = Some("a".repeat(TEXT_CHUNK_GRAPHEMES * 4));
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
        std::thread::spawn(move || drop(exec)).join().unwrap();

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
        std::thread::spawn(move || drop(exec)).join().unwrap();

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
        std::thread::spawn(move || drop(exec)).join().unwrap();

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
            ExecutorConfig { dry_run: true, display: test_display(), ghost: None, force_backend: None, privacy: None },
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

    #[test]
    fn private_text_refuses_ydotool_before_worker_creation() {
        let config = ExecutorConfig {
            dry_run: false,
            ghost: None,
            display: test_display(),
            force_backend: Some(InputBackendKind::LinuxYdotool),
            privacy: None,
        };
        let result = DesktopCommandExecutor::new_with_text_privacy(config, Arc::default(), true);
        assert!(matches!(result, Err(PlatformError::Input(message)) if message.contains("private text")));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn portal_fallback_requires_current_ydotool_safe_geometry() {
        let mut live = crate::display::gnome_fractional_discovery();
        let display = live.primary_display().unwrap();
        assert!(!ydotool_fallback_safe(&display, &live));
        live.geometry_authoritative = true;
        live.wayland_hidpi_geometry_authoritative = false;
        assert!(!ydotool_fallback_safe(&display, &live));
        live.displays[0] = test_display();
        assert!(ydotool_fallback_safe(&test_display(), &live));
        live.displays[0].id += 1;
        assert!(!ydotool_fallback_safe(&test_display(), &live));
        live.displays[0].scale_factor = 2.0;
        assert!(!ydotool_fallback_safe(&live.displays[0], &live));
    }

    #[test]
    fn backend_selection_order_prefers_perfuncted_opt_in_then_portal_then_ydotool_then_unavailable() {
        // Explicit opt-in Perfuncted always wins on Linux Wayland and X11.
        assert_eq!(
            select_input_backend(DisplayServer::Wayland, true, true, true, true),
            InputBackendKind::LinuxPerfuncted
        );
        assert_eq!(
            select_input_backend(DisplayServer::X11, true, false, false, false),
            InputBackendKind::LinuxPerfuncted
        );

        // Wayland prefers Portal/EIS over ydotool when both are available.
        assert_eq!(
            select_input_backend(DisplayServer::Wayland, false, true, true, true),
            InputBackendKind::LinuxWaylandPortal
        );
        assert_eq!(
            select_input_backend(DisplayServer::Wayland, false, true, false, false),
            InputBackendKind::LinuxWaylandPortal
        );

        // Wayland falls back to ydotool only when BOTH binary and reachable ydotoold socket exist.
        assert_eq!(
            select_input_backend(DisplayServer::Wayland, false, false, true, true),
            InputBackendKind::LinuxYdotool
        );
        assert_eq!(
            select_input_backend(DisplayServer::Wayland, false, false, true, false),
            InputBackendKind::Unavailable
        );
        assert_eq!(
            select_input_backend(DisplayServer::Wayland, false, false, false, true),
            InputBackendKind::Unavailable
        );
        assert_eq!(
            select_input_backend(DisplayServer::Wayland, false, false, false, false),
            InputBackendKind::Unavailable
        );

        // Non-Wayland backends remain unchanged.
        assert_eq!(select_input_backend(DisplayServer::X11, false, true, true, true), InputBackendKind::Enigo);
        assert_eq!(select_input_backend(DisplayServer::Windows, false, false, false, false), InputBackendKind::Enigo);
        assert_eq!(select_input_backend(DisplayServer::MacOS, false, false, false, false), InputBackendKind::Enigo);
        assert_eq!(select_input_backend(DisplayServer::Headless, false, true, true, true), InputBackendKind::DryRun);
    }

    #[tokio::test]
    async fn unavailable_backend_returns_errors_for_input_commands_never_ok() {
        let exec = DesktopCommandExecutor::new(
            ExecutorConfig {
                dry_run: false,
                display: test_display(),
                ghost: None,
                force_backend: Some(InputBackendKind::Unavailable),
                privacy: None,
            },
            Arc::new(OverlayState::new()),
        )
        .unwrap();
        assert_eq!(exec.backend(), InputBackendKind::Unavailable);

        for line in ["move 10,20", "click", "scroll -120,0", "type hi", "press enter", "hold shift", "release"] {
            let res = exec.execute("u1", &parse_dsl_line(line).unwrap()).await;
            assert!(!res.ok, "Unavailable backend must fail `{line}`");
            let err = res.error.as_deref().unwrap_or("");
            assert!(err.contains("no Wayland input backend available"), "unexpected error for `{line}`: {err}");
        }

        // In-process control/overlay commands still work, and release_all is a clean no-op.
        let inspect = exec.execute("i1", &CommandBody::empty(CommandKind::Inspect)).await;
        assert!(inspect.ok);
        exec.release_all().await.unwrap();
    }

    #[tokio::test]
    async fn unsupported_commands_return_descriptive_error_never_ok() {
        let (exec, state, _) = mock_executor(false);
        for kind in [
            CommandKind::Wait,
            CommandKind::Canvas,
            CommandKind::CanvasList,
            CommandKind::TaskActivate,
            CommandKind::TaskDismiss,
            CommandKind::TaskFinish,
            CommandKind::Other("custom.unsupported".into()),
        ] {
            let res = exec.execute("unsup", &CommandBody::empty(kind.clone())).await;
            assert!(!res.ok, "unsupported command {kind:?} must never return ok: true");
            let err = res.error.as_deref().unwrap_or("");
            assert!(err.contains("unsupported desktop command"), "unexpected error for {kind:?}: {err}");
        }
        assert!(state.lock().unwrap().events.is_empty());

        // Also rejected when backend is Unavailable or DryRun.
        let unavail = DesktopCommandExecutor::new(
            ExecutorConfig {
                dry_run: false,
                display: test_display(),
                ghost: None,
                force_backend: Some(InputBackendKind::Unavailable),
                privacy: None,
            },
            Arc::new(OverlayState::new()),
        )
        .unwrap();
        let res = unavail.execute("unsup-u", &CommandBody::empty(CommandKind::Other("nope".into()))).await;
        assert!(!res.ok);
        assert!(res.error.as_deref().unwrap().contains("unsupported desktop command"));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn real_executor_rejects_linux_only_backends() {
        for backend in
            [InputBackendKind::LinuxPerfuncted, InputBackendKind::LinuxWaylandPortal, InputBackendKind::LinuxYdotool]
        {
            let result = DesktopCommandExecutor::new(
                ExecutorConfig {
                    dry_run: false,
                    display: test_display(),
                    ghost: None,
                    force_backend: Some(backend),
                    privacy: None,
                },
                Arc::new(OverlayState::new()),
            );
            assert!(matches!(result, Err(PlatformError::Input(msg)) if msg == format!("{backend:?} requires Linux")));
        }
    }

    #[tokio::test]
    async fn dry_run_isolates_wayland_portal_and_ydotool_backends() {
        for forced in [InputBackendKind::LinuxWaylandPortal, InputBackendKind::LinuxYdotool] {
            let called = Arc::new(AtomicBool::new(false));
            let called_clone = Arc::clone(&called);
            let factory: DriverFactory = Box::new(move |_| {
                called_clone.store(true, Ordering::SeqCst);
                Err(PlatformError::Input("must not be called in dry-run".into()))
            });
            let exec = DesktopCommandExecutor::new_with_driver_factory(
                ExecutorConfig {
                    dry_run: true,
                    display: test_display(),
                    ghost: None,
                    force_backend: Some(forced),
                    privacy: None,
                },
                Arc::new(OverlayState::new()),
                factory,
                CoordMode::WaylandLogical,
            )
            .unwrap();
            assert_eq!(exec.backend(), InputBackendKind::DryRun);
            let res = exec.execute("d1", &parse_dsl_line("click 100,100").unwrap()).await;
            assert!(res.ok);
            assert_eq!(res.output.as_deref(), Some("dry-run"));
            exec.release_all().await.unwrap();
            assert!(!called.load(Ordering::SeqCst), "dry-run must never initialize {forced:?}");
        }
    }

    #[tokio::test]
    async fn execute_cancellable_stops_worker_command_and_releases_held_inputs() {
        let (exec, state, _) = mock_executor(false);
        state.lock().unwrap().text_chunk_delay = Some(Duration::from_millis(25));
        assert!(exec.execute("h1", &parse_dsl_line("hold ctrl").unwrap()).await.ok);

        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let mut long_text = CommandBody::empty(CommandKind::Text);
        long_text.text = Some("a".repeat(TEXT_CHUNK_GRAPHEMES * 10));

        let cancel_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            let _ = cancel_tx.send(true);
        });

        let res = exec.execute_cancellable("t1", &long_text, Some(&cancel_rx)).await;
        cancel_handle.await.unwrap();
        assert!(!res.ok);
        assert!(res.error.as_deref().unwrap().contains("cancelled"));
        std::thread::spawn(move || drop(exec)).join().unwrap();

        let events = state.lock().unwrap().events.clone();
        assert_eq!(events.last(), Some(&DriverEvent::Key { key: Key::Control, direction: Direction::Release }));
    }

    #[tokio::test]
    async fn cursor_fallback_relative_drag_with_explicit_from_measures_after_moving_to_from() {
        let state = Arc::new(Mutex::new(MockDriverState {
            cursor: (100, 100),
            track_cursor_on_abs: true,
            ..Default::default()
        }));
        let state_clone = Arc::clone(&state);
        let factory: DriverFactory = Box::new(move |_| {
            Ok((
                Box::new(MockDriver { state: state_clone, x11_mode: false }) as Box<dyn InputDriver>,
                CoordMode::CursorAbsoluteFallback,
            ))
        });
        let display = DisplayInfo {
            id: 1,
            name: "Main".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: true,
        };
        let exec = DesktopCommandExecutor::new_with_driver_factory(
            ExecutorConfig {
                dry_run: false,
                display,
                ghost: None,
                force_backend: Some(InputBackendKind::Enigo),
                privacy: None,
            },
            Arc::new(OverlayState::new()),
            factory,
            CoordMode::CursorAbsoluteFallback,
        )
        .unwrap();

        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.from = Some(CommandPoint { x: 400.0, y: 400.0 });
        drag.x = Some(20.0);
        drag.y = Some(0.0);
        drag.relative = Some(true);
        assert!(exec.execute("d1", &drag).await.ok);
        std::thread::spawn(move || drop(exec)).join().unwrap();

        assert_eq!(
            state.lock().unwrap().events,
            vec![
                DriverEvent::Move { x: 400, y: 400, coord: Coordinate::Abs },
                DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                DriverEvent::Move { x: 420, y: 400, coord: Coordinate::Abs },
                DriverEvent::Button { button: Button::Left, direction: Direction::Release },
            ]
        );
    }

    #[tokio::test]
    async fn default_driver_keeps_retrying_held_releases_without_ydotool_cap() {
        let (exec, state, _) = mock_executor(false);
        assert!(exec.execute("h1", &parse_dsl_line("hold ctrl").unwrap()).await.ok);

        // Two consecutive failures on a default driver (Enigo/Portal/EIS) still keep the hold
        // eligible for final cleanup once the backend recovers.
        state.lock().unwrap().fail_on_key = Some((Key::Control, Direction::Release, "fail-1".into()));
        assert!(exec.release_all().await.is_err());

        state.lock().unwrap().fail_on_key = Some((Key::Control, Direction::Release, "fail-2".into()));
        assert!(exec.release_all().await.is_err());

        // Recovery succeeds on the third attempt.
        assert!(exec.shutdown().await.is_ok());
        std::thread::spawn(move || drop(exec)).join().unwrap();

        assert_eq!(
            state.lock().unwrap().events,
            vec![
                DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                DriverEvent::Key { key: Key::Control, direction: Direction::Release },
            ]
        );
    }

    struct StaticWindowTracker {
        app_id: &'static str,
    }

    impl crate::window_tracking::WindowTracker for StaticWindowTracker {
        fn capability(&self) -> crate::window_tracking::WindowTrackingCapability {
            crate::window_tracking::WindowTrackingCapability::Full
        }

        fn query(&self) -> Result<crate::window_tracking::WindowQuery, String> {
            use crate::window_tracking::{WindowId, WindowInfo, WindowQuery, WindowRect, WindowTrackingCapability};
            Ok(WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: vec![WindowInfo {
                    id: WindowId(1),
                    title: Some("Window".into()),
                    app_id: Some(self.app_id.into()),
                    bounds: WindowRect { x: 0, y: 0, width: 1280, height: 720 },
                    is_visible: true,
                    is_focused: true,
                    ..WindowInfo::default()
                }],
                shown_workspaces: vec![],
                focus_known: true,
                popups_known: true,
            })
        }
    }

    fn privacy_mock_executor(
        dry_run: bool,
        max_snapshot_age: Duration,
        settle: Duration,
    ) -> (
        DesktopCommandExecutor,
        Arc<Mutex<MockDriverState>>,
        Arc<OverlayState>,
        crate::window_tracking::WindowSnapshotPublisher,
    ) {
        use crate::privacy::{
            PrivacyMaskProvider, PrivacyPolicy, PrivacyPolicyHandle, PrivacyProfile, SensitiveAppPreset,
        };
        use crate::window_tracking::WindowSnapshotPublisher;

        let mut policy = PrivacyPolicy::default();
        policy.presets.insert(SensitiveAppPreset::PasswordManagers);
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
        let publisher = WindowSnapshotPublisher::new();
        publisher.refresh(&StaticWindowTracker { app_id: "editor" });
        let provider = Arc::new(PrivacyMaskProvider::new(handle).with_windows(publisher.clone()));

        let overlay = Arc::new(OverlayState::new());
        let state = Arc::new(Mutex::new(MockDriverState::default()));
        let state_clone = Arc::clone(&state);
        let factory: DriverFactory = Box::new(move |_| {
            Ok((
                Box::new(MockDriver { state: state_clone, x11_mode: false }) as Box<dyn InputDriver>,
                CoordMode::WaylandLogical,
            ))
        });
        let exec = DesktopCommandExecutor::new_with_driver_factory(
            ExecutorConfig {
                dry_run,
                display: test_display(),
                ghost: None,
                force_backend: Some(InputBackendKind::Enigo),
                privacy: Some(InputPrivacy { provider, max_snapshot_age, settle }),
            },
            Arc::clone(&overlay),
            factory,
            CoordMode::WaylandLogical,
        )
        .unwrap();
        (exec, state, overlay, publisher)
    }

    #[tokio::test]
    async fn annotations_skip_window_settle_while_input_commands_keep_privacy_gate() {
        use opendyv_protocol::{InkCommand, InkGesture, InkTool};

        for dry_run in [false, true] {
            let (exec, state, overlay, publisher) =
                privacy_mock_executor(dry_run, Duration::from_millis(500), FOCUS_SETTLE);

            // Even with no background window refresh thread, consecutive annotations must not wait
            // on `await_windows` or advance `gate.sent()`.
            let started = Instant::now();
            for i in 0..5 {
                let mut cmd = CommandBody::empty(CommandKind::Ink);
                cmd.ink = Some(InkCommand {
                    tool: InkTool::Pen,
                    gesture: InkGesture::Stroke,
                    color: Some("#0000ff".into()),
                    size: Some(3.0),
                    speed: None,
                    points: vec![
                        CommandPoint { x: 100.0 + i as f64 * 10.0, y: 100.0 },
                        CommandPoint { x: 150.0 + i as f64 * 10.0, y: 100.0 },
                    ],
                    text: None,
                });
                let res = exec.execute(&format!("ink-{i}"), &cmd).await;
                assert!(res.ok, "annotation failed in dry_run={dry_run}: {:?}", res.error);
            }
            let elapsed = started.elapsed();
            assert!(
                elapsed < FOCUS_SETTLE,
                "annotations stalled on window settle (dry_run={dry_run}): {elapsed:?} >= {FOCUS_SETTLE:?}"
            );
            assert_eq!(overlay.snapshot().len(), 5);
            assert!(
                exec.gate.as_ref().and_then(|g| g.last_sent()).is_none(),
                "annotations must not advance input settle timestamp"
            );

            let clear = exec.execute("clear", &CommandBody::empty(CommandKind::ClearAnnotations)).await;
            assert!(clear.ok);
            assert!(overlay.snapshot().is_empty());
            assert!(
                exec.gate.as_ref().and_then(|g| g.last_sent()).is_none(),
                "clear annotations must not advance input settle timestamp"
            );

            // Real input commands still advance `gate.sent()`, respect `--dry-run`, and enforce
            // privacy window rules.
            let click_ok = exec.execute("c1", &parse_dsl_line("click 100,100").unwrap()).await;
            assert!(click_ok.ok, "click failed in dry_run={dry_run}: {:?}", click_ok.error);
            let sent_after_click = exec.gate.as_ref().and_then(|g| g.last_sent());
            assert!(sent_after_click.is_some(), "input commands must record gate.sent() for subsequent settle checks");
            if dry_run {
                assert_eq!(click_ok.output.as_deref(), Some("dry-run"));
                assert!(state.lock().unwrap().events.is_empty());
            } else {
                assert!(!state.lock().unwrap().events.is_empty());
            }

            // `confirm.cancel` releases held inputs via `cancel_owned_input()`, so it MUST advance
            // `gate.sent()` so a following input command waits for a post-settle window snapshot.
            tokio::time::sleep(Duration::from_millis(5)).await;
            let cancel_confirm = exec.execute("cc1", &CommandBody::empty(CommandKind::CancelConfirmation)).await;
            assert!(cancel_confirm.ok);
            let sent_after_cancel = exec.gate.as_ref().and_then(|g| g.last_sent());
            assert!(
                sent_after_cancel > sent_after_click,
                "confirm.cancel releases held inputs and must advance gate.sent()"
            );

            // Switch focused window to a password manager after settle: click must be blocked.
            tokio::time::sleep(FOCUS_SETTLE + Duration::from_millis(10)).await;
            publisher.refresh(&StaticWindowTracker { app_id: "org.keepassxc.KeePassXC" });
            let click_blocked = exec.execute("c2", &parse_dsl_line("click 100,100").unwrap()).await;
            assert!(!click_blocked.ok, "privacy gate must still block input on sensitive window");

            std::thread::spawn(move || drop(exec)).join().unwrap();
        }
    }

    #[tokio::test]
    async fn release_and_sleep_skip_window_wait_with_stalled_tracker() {
        // Keep `max_snapshot_age` far above `sleep 100` so loaded CI runners have multi-second
        // headroom while any regression into `await_windows` stalls toward
        // `FOCUS_SETTLE + max_snapshot_age` (10.05s) on the unrefreshed tracker and hits the 5s
        // command bound.
        let max_snapshot_age = Duration::from_secs(10);
        let command_bound = Duration::from_secs(5);
        let wait_budget = FOCUS_SETTLE + max_snapshot_age;

        for dry_run in [false, true] {
            let (exec, state, _overlay, publisher) = privacy_mock_executor(dry_run, max_snapshot_age, FOCUS_SETTLE);
            assert!(
                exec.gate.as_ref().is_some_and(|g| g.window_rules_active()),
                "active window rule must be armed for dry_run={dry_run}"
            );

            let hold = exec.execute("h1", &parse_dsl_line("hold a").unwrap()).await;
            assert!(hold.ok, "hold failed in dry_run={dry_run}: {:?}", hold.error);
            let after_hold = Instant::now();
            let sent_after_hold = exec.gate.as_ref().and_then(|g| g.last_sent());
            assert!(sent_after_hold.is_some(), "hold must record gate.sent()");
            if dry_run {
                assert_eq!(hold.output.as_deref(), Some("dry-run"));
                assert!(state.lock().unwrap().events.is_empty());
            } else {
                assert_eq!(
                    state.lock().unwrap().events,
                    vec![DriverEvent::Key { key: Key::Unicode('a'), direction: Direction::Press }]
                );
            }

            // With no tracker refresh after `hold a`, `sleep 100` must honor its own delay
            // without waiting in `await_windows` or advancing `gate.last_sent()`.
            let sleep_started = Instant::now();
            let sleep_res =
                tokio::time::timeout(command_bound, exec.execute("s1", &parse_dsl_line("sleep 100").unwrap()))
                    .await
                    .unwrap_or_else(|_| panic!("sleep 100 stalled on window wait (dry_run={dry_run})"));
            let sleep_elapsed = sleep_started.elapsed();
            assert!(sleep_res.ok, "sleep failed in dry_run={dry_run}: {:?}", sleep_res.error);
            assert!(
                sleep_elapsed >= Duration::from_millis(90),
                "sleep 100 returned too early (dry_run={dry_run}): {sleep_elapsed:?}"
            );
            assert!(
                sleep_elapsed < command_bound,
                "sleep 100 stalled on window wait (dry_run={dry_run}): {sleep_elapsed:?} >= {command_bound:?}"
            );
            assert_eq!(
                exec.gate.as_ref().and_then(|g| g.last_sent()),
                sent_after_hold,
                "sleep must not advance input settle timestamp (dry_run={dry_run})"
            );

            // `release` must promptly emit the matching key-up without waiting on the stalled
            // tracker, and must stamp `gate.sent()` so subsequent input still waits to settle.
            let release_started = Instant::now();
            let release_res =
                tokio::time::timeout(command_bound, exec.execute("r1", &parse_dsl_line("release").unwrap()))
                    .await
                    .unwrap_or_else(|_| panic!("release stalled on window wait (dry_run={dry_run})"));
            let release_elapsed = release_started.elapsed();
            let hold_to_release_elapsed = after_hold.elapsed();
            assert!(release_res.ok, "release failed in dry_run={dry_run}: {:?}", release_res.error);
            assert!(
                release_elapsed < command_bound,
                "release stalled on window wait (dry_run={dry_run}): {release_elapsed:?} >= {command_bound:?}"
            );
            assert!(
                hold_to_release_elapsed < wait_budget,
                "hold->sleep->release stalled on window wait (dry_run={dry_run}): {hold_to_release_elapsed:?} >= {wait_budget:?}"
            );
            let sent_after_release = exec.gate.as_ref().and_then(|g| g.last_sent());
            assert!(
                sent_after_release > sent_after_hold,
                "release sends input and must advance gate.sent() (dry_run={dry_run})"
            );
            if dry_run {
                assert_eq!(release_res.output.as_deref(), Some("dry-run"));
                assert!(state.lock().unwrap().events.is_empty());
            } else {
                assert_eq!(
                    state.lock().unwrap().events,
                    vec![
                        DriverEvent::Key { key: Key::Unicode('a'), direction: Direction::Press },
                        DriverEvent::Key { key: Key::Unicode('a'), direction: Direction::Release },
                    ]
                );
            }

            // Subsequent input still waits for a post-`release` snapshot after `FOCUS_SETTLE`
            // rather than reusing the initial pre-`hold` editor snapshot (which is still within
            // `max_snapshot_age`), and enforces the active window rule once the refresh arrives.
            let refresh_publisher = publisher.clone();
            let refresh_task = tokio::spawn(async move {
                tokio::time::sleep(FOCUS_SETTLE + Duration::from_millis(20)).await;
                refresh_publisher.refresh(&StaticWindowTracker { app_id: "org.keepassxc.KeePassXC" });
            });
            let blocked = exec.execute("p1", &parse_dsl_line("press b").unwrap()).await;
            refresh_task.await.unwrap();
            assert!(!blocked.ok, "subsequent input must be blocked on sensitive window (dry_run={dry_run})");
            assert!(
                blocked.error.as_deref().unwrap_or_default().contains("blocked_by_privacy_policy:denied_app"),
                "expected denied_app refusal after post-release settle refresh (dry_run={dry_run}), got: {:?}",
                blocked.error
            );
            if dry_run {
                assert!(state.lock().unwrap().events.is_empty());
            } else {
                assert_eq!(
                    state.lock().unwrap().events,
                    vec![
                        DriverEvent::Key { key: Key::Unicode('a'), direction: Direction::Press },
                        DriverEvent::Key { key: Key::Unicode('a'), direction: Direction::Release },
                    ],
                    "refused subsequent input must not emit events"
                );
            }

            std::thread::spawn(move || drop(exec)).join().unwrap();
        }
    }

    #[tokio::test]
    async fn validate_text_cancellable_preflights_whole_value_without_emitting() {
        struct AsciiOnlyDriver {
            events: Arc<Mutex<Vec<String>>>,
        }
        impl InputDriver for AsciiOnlyDriver {
            fn move_mouse(&mut self, _x: i32, _y: i32, _coordinate: Coordinate) -> Result<(), PlatformError> {
                Ok(())
            }
            fn location(&self) -> Result<(i32, i32), PlatformError> {
                Ok((0, 0))
            }
            fn button(&mut self, _button: Button, _direction: Direction) -> Result<(), PlatformError> {
                Ok(())
            }
            fn scroll(&mut self, _length: i32, _axis: Axis) -> Result<(), PlatformError> {
                Ok(())
            }
            fn key(&mut self, _key: Key, _direction: Direction) -> Result<(), PlatformError> {
                Ok(())
            }
            fn validate_text(&self, text: &str) -> Result<(), PlatformError> {
                if text.is_ascii() { Ok(()) } else { Err(PlatformError::Input("non-ASCII text unsupported".into())) }
            }
            fn text(&mut self, text: &str) -> Result<(), PlatformError> {
                self.events.lock().unwrap().push(text.to_string());
                Ok(())
            }
        }

        let events = Arc::new(Mutex::new(Vec::new()));
        let factory_events = Arc::clone(&events);
        let exec = DesktopCommandExecutor::new_with_driver_factory(
            ExecutorConfig {
                display: test_display(),
                dry_run: false,
                force_backend: Some(InputBackendKind::LinuxYdotool),
                ghost: None,
                privacy: None,
            },
            Arc::new(OverlayState::new()),
            Box::new(move |_shutdown| {
                Ok((Box::new(AsciiOnlyDriver { events: Arc::clone(&factory_events) }), CoordMode::WaylandLogical))
            }),
            CoordMode::WaylandLogical,
        )
        .unwrap();

        assert!(exec.validate_text_cancellable("hello", None).await.is_ok());
        let err = exec.validate_text_cancellable("café", None).await.unwrap_err();
        assert!(err.to_string().contains("non-ASCII"), "{err}");
        assert!(events.lock().unwrap().is_empty(), "preflight validation must not emit input");

        let (_tx, cancel) = tokio::sync::watch::channel(true);
        let cancelled = exec.validate_text_cancellable("hello", Some(&cancel)).await.unwrap_err();
        assert!(cancelled.to_string().contains("cancelled"), "{cancelled}");

        std::thread::spawn(move || drop(exec)).join().unwrap();
    }

    fn mock_executor_with_desktop(
        dry_run: bool,
        desktop: SessionDesktop,
        privacy: Option<InputPrivacy>,
    ) -> (DesktopCommandExecutor, Arc<Mutex<MockDriverState>>) {
        let state = Arc::new(Mutex::new(MockDriverState::default()));
        let driver_state = Arc::clone(&state);
        let factory: DriverFactory = Box::new(move |_| {
            Ok((
                Box::new(MockDriver { state: driver_state, x11_mode: false }) as Box<dyn InputDriver>,
                CoordMode::CursorAbsoluteFallback,
            ))
        });
        let exec = DesktopCommandExecutor::new_with_driver_factory_and_desktop(
            ExecutorConfig {
                dry_run,
                display: test_display(),
                ghost: None,
                force_backend: Some(InputBackendKind::Enigo),
                privacy,
            },
            Arc::new(OverlayState::new()),
            factory,
            CoordMode::CursorAbsoluteFallback,
            desktop,
        )
        .unwrap();
        (exec, state)
    }

    fn test_desktop_toggle() -> (Arc<AtomicBool>, SessionDesktop) {
        let switched = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&switched);
        let desktop = SessionDesktop::with_probe(move || {
            if flag.load(Ordering::Acquire) { DesktopAccess::SwitchedAway } else { DesktopAccess::Active }
        });
        (switched, desktop)
    }

    #[tokio::test]
    async fn desktop_pause_rejects_remote_input_live_and_dry_run_without_touching_driver() {
        for dry_run in [false, true] {
            let (switched, desktop) = test_desktop_toggle();
            let (exec, state) = mock_executor_with_desktop(dry_run, desktop, None);

            switched.store(true, Ordering::Release);
            let mut drag = CommandBody::empty(CommandKind::Drag);
            drag.from = Some(CommandPoint { x: 10.0, y: 20.0 });
            drag.to = Some(CommandPoint { x: 30.0, y: 40.0 });
            let commands = [
                ("move", parse_dsl_line("move 10,20").unwrap()),
                ("click", parse_dsl_line("click 10,20").unwrap()),
                ("drag", drag),
                ("scroll", parse_dsl_line("scroll 0,-240").unwrap()),
                ("type", parse_dsl_line("type hello").unwrap()),
                ("press", parse_dsl_line("press a").unwrap()),
                ("hold", parse_dsl_line("hold shift").unwrap()),
                ("hotkey", parse_dsl_line("hotkey ctrl+c").unwrap()),
            ];
            for (label, cmd) in commands {
                let res = exec.execute("paused", &cmd).await;
                assert!(!res.ok, "dry_run={dry_run} `{label}` must fail while desktop is paused");
                assert!(
                    res.error.as_deref().unwrap_or_default().contains("session desktop paused"),
                    "dry_run={dry_run} `{label}` error: {:?}",
                    res.error
                );
            }
            assert!(
                state.lock().unwrap().events.is_empty(),
                "dry_run={dry_run} must emit zero driver events while desktop is paused"
            );

            // Control commands and release (with no holds) still succeed without touching the driver.
            assert!(exec.execute("rel", &CommandBody::empty(CommandKind::Release)).await.ok);
            assert!(exec.execute("stop", &CommandBody::empty(CommandKind::Stop)).await.ok);
            assert!(state.lock().unwrap().events.is_empty());

            // Returning to Active accepts new commands cleanly.
            switched.store(false, Ordering::Release);
            let resumed = exec.execute("after", &parse_dsl_line("move 15,25").unwrap()).await;
            assert!(resumed.ok, "dry_run={dry_run} post-resume move failed: {:?}", resumed.error);
            if !dry_run {
                assert_eq!(state.lock().unwrap().events, [DriverEvent::Move { x: 115, y: 75, coord: Coordinate::Abs }]);
            }

            std::thread::spawn(move || drop(exec)).join().unwrap();
        }
    }

    #[tokio::test]
    async fn mid_sequence_desktop_switch_aborts_without_paused_events_and_releases_on_return() {
        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.from = Some(CommandPoint { x: 10.0, y: 20.0 });
        drag.to = Some(CommandPoint { x: 40.0, y: 60.0 });
        struct SwitchCase {
            label: &'static str,
            cmd: CommandBody,
            flip_at: usize,
            expected_before_pause: Vec<DriverEvent>,
            expected_releases_on_resume: Vec<DriverEvent>,
        }

        let cases = [
            SwitchCase {
                label: "text",
                cmd: CommandBody { text: Some("abcdefghijkl".into()), ..CommandBody::empty(CommandKind::Text) },
                flip_at: 1,
                expected_before_pause: vec![DriverEvent::Text("abcdefgh".into())],
                expected_releases_on_resume: vec![],
            },
            SwitchCase {
                label: "scroll",
                cmd: parse_dsl_line("scroll -600,240").unwrap(),
                flip_at: 1,
                expected_before_pause: vec![DriverEvent::Scroll { length: -1, axis: Axis::Vertical }],
                expected_releases_on_resume: vec![],
            },
            SwitchCase {
                label: "double-click",
                cmd: CommandBody { action: Some("double".into()), ..CommandBody::empty(CommandKind::Click) },
                flip_at: 1,
                expected_before_pause: vec![DriverEvent::Button { button: Button::Left, direction: Direction::Press }],
                expected_releases_on_resume: vec![DriverEvent::Button {
                    button: Button::Left,
                    direction: Direction::Release,
                }],
            },
            SwitchCase {
                label: "drag",
                cmd: drag,
                flip_at: 2,
                expected_before_pause: vec![
                    DriverEvent::Move { x: 110, y: 70, coord: Coordinate::Abs },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                ],
                expected_releases_on_resume: vec![DriverEvent::Button {
                    button: Button::Left,
                    direction: Direction::Release,
                }],
            },
            SwitchCase {
                label: "hotkey",
                cmd: parse_dsl_line("hotkey ctrl+shift+a").unwrap(),
                flip_at: 2,
                expected_before_pause: vec![
                    DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                    DriverEvent::Key { key: Key::Shift, direction: Direction::Press },
                ],
                expected_releases_on_resume: vec![
                    DriverEvent::Key { key: Key::Shift, direction: Direction::Release },
                    DriverEvent::Key { key: Key::Control, direction: Direction::Release },
                ],
            },
        ];

        for SwitchCase { label, cmd, flip_at, expected_before_pause, expected_releases_on_resume } in cases {
            let (switched, desktop) = test_desktop_toggle();
            let (exec, state) = mock_executor_with_desktop(false, desktop.clone(), None);
            let counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let switch_flag = Arc::clone(&switched);
            state.lock().unwrap().on_event = Some(Arc::new(move || {
                if counter.fetch_add(1, Ordering::AcqRel) + 1 == flip_at {
                    switch_flag.store(true, Ordering::Release);
                }
            }));

            let res = exec.execute(label, &cmd).await;
            assert!(!res.ok, "{label} must fail on mid-sequence desktop switch");
            assert!(
                res.error.as_deref().unwrap_or_default().contains("session desktop paused"),
                "{label}: {:?}",
                res.error
            );
            assert_eq!(
                state.lock().unwrap().events,
                expected_before_pause,
                "{label}: zero driver events (including releases) may be emitted after switching away"
            );

            // Returning to Active must release any mid-sequence held keys/buttons cleanly before
            // the next command executes.
            state.lock().unwrap().on_event = None;
            switched.store(false, Ordering::Release);
            let _ = desktop.poll();

            let next = exec.execute("after", &parse_dsl_line("press enter").unwrap()).await;
            assert!(next.ok, "{label} post-resume press failed: {:?}", next.error);
            let mut expected = expected_before_pause;
            expected.extend(expected_releases_on_resume);
            expected.extend([
                DriverEvent::Key { key: Key::Return, direction: Direction::Press },
                DriverEvent::Key { key: Key::Return, direction: Direction::Release },
            ]);
            assert_eq!(state.lock().unwrap().events, expected, "{label} post-resume event sequence");

            std::thread::spawn(move || drop(exec)).join().unwrap();
        }
    }

    #[tokio::test]
    async fn held_inputs_defer_release_during_pause_and_unblock_pending_lens_transition_on_return() {
        use crate::lens::{LensScope, LensSlot, LensTarget};
        use crate::privacy::{AppMatch, PrivacyMaskProvider, PrivacyPolicyHandle};
        use crate::window_tracking::WindowRect;

        let (switched, desktop) = test_desktop_toggle();
        let policy = PrivacyPolicyHandle::default();
        let provider = Arc::new(PrivacyMaskProvider::new(policy).with_desktop(desktop.clone()));
        let privacy = InputPrivacy {
            provider: Arc::clone(&provider),
            max_snapshot_age: Duration::from_secs(2),
            settle: Duration::ZERO,
        };
        let (exec, state) = mock_executor_with_desktop(false, desktop.clone(), Some(privacy));

        // Hold both a key and a mouse button before UAC appears.
        assert!(exec.execute("h1", &parse_dsl_line("hold ctrl").unwrap()).await.ok);
        assert!(exec.execute("h2", &parse_dsl_line("hold left").unwrap()).await.ok);
        let events_before_pause = state.lock().unwrap().events.len();

        // Switch away (UAC): explicit release_all and Release command must NOT touch the driver.
        switched.store(true, Ordering::Release);
        assert!(matches!(exec.release_all().await, Err(PlatformError::DesktopPaused)));
        let rel_cmd = exec.execute("rel", &CommandBody::empty(CommandKind::Release)).await;
        assert!(!rel_cmd.ok);
        assert!(rel_cmd.error.as_deref().unwrap_or_default().contains("session desktop paused"));
        assert_eq!(state.lock().unwrap().events.len(), events_before_pause);

        // Trigger an App Lens transition during pause while holds exist: release_pending stays true
        // fail-closed with zero driver calls while paused.
        let slot: Arc<LensSlot> = Arc::clone(provider.lens());
        let rect = WindowRect::from(&test_display());
        let encoded = PictureSize { width: test_display().width, height: test_display().height };
        let editor_scope = LensScope::from(LensTarget::App(AppMatch {
            app_id: Some("org.example.Editor".into()),
            ..AppMatch::default()
        }));
        slot.show(editor_scope.clone(), rect, encoded).unwrap();
        slot.clear();
        tokio::time::sleep(Duration::from_millis(25)).await;
        assert!(
            slot.release_pending(),
            "lens transition must remain pending while holds cannot be released during UAC"
        );
        assert_eq!(state.lock().unwrap().events.len(), events_before_pause);

        // Desktop returns -> resume hook releases Button::Left + Key::Control and clears lens_ack.
        switched.store(false, Ordering::Release);
        let _ = desktop.poll();
        let cleared = tokio::time::timeout(Duration::from_secs(2), async {
            while slot.release_pending() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(cleared.is_ok(), "pending lens release ack did not clear after desktop return");
        assert_eq!(
            state.lock().unwrap().events,
            [
                DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                DriverEvent::Button { button: Button::Left, direction: Direction::Release },
                DriverEvent::Key { key: Key::Control, direction: Direction::Release },
            ]
        );

        // Another App Lens transition during pause with NO holds clears immediately with zero driver calls.
        let events_after_release = state.lock().unwrap().events.len();
        switched.store(true, Ordering::Release);
        let _ = desktop.poll();
        slot.show(editor_scope, rect, encoded).unwrap();
        slot.clear();
        let immediate = tokio::time::timeout(Duration::from_secs(2), async {
            while slot.release_pending() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(immediate.is_ok(), "lens transition with no holds should clear immediately during pause");
        assert_eq!(state.lock().unwrap().events.len(), events_after_release);

        std::thread::spawn(move || drop(exec)).join().unwrap();
    }

    #[tokio::test]
    async fn driver_error_preserves_uipi_when_active_and_maps_to_desktop_paused_when_switched() {
        let (switched, desktop) = test_desktop_toggle();
        let (exec, state) = mock_executor_with_desktop(false, desktop, None);

        // Genuine UIPI error while desktop stays Active must surface as Input error.
        state.lock().unwrap().fail_on_move = Some("blocked by UIPI".into());
        let uipi = exec.execute("m1", &parse_dsl_line("move 10,20").unwrap()).await;
        assert!(!uipi.ok);
        assert!(uipi.error.as_deref().unwrap_or_default().contains("blocked by UIPI"), "{:?}", uipi.error);

        // Error that happens right as desktop switches away maps cleanly to DesktopPaused.
        let flag = Arc::clone(&switched);
        let err_state = Arc::new(Mutex::new(MockDriverState::default()));
        struct FailAfterSwitch(Arc<AtomicBool>);
        impl InputDriver for FailAfterSwitch {
            fn move_mouse(&mut self, _: i32, _: i32, _: Coordinate) -> Result<(), PlatformError> {
                self.0.store(true, Ordering::Release);
                Err(PlatformError::Input("not all input events were sent. they may have been blocked by UIPI".into()))
            }
            fn location(&self) -> Result<(i32, i32), PlatformError> {
                Ok((0, 0))
            }
            fn button(&mut self, _: Button, _: Direction) -> Result<(), PlatformError> {
                Ok(())
            }
            fn scroll(&mut self, _: i32, _: Axis) -> Result<(), PlatformError> {
                Ok(())
            }
            fn text(&mut self, _: &str) -> Result<(), PlatformError> {
                Ok(())
            }
            fn key(&mut self, _: Key, _: Direction) -> Result<(), PlatformError> {
                Ok(())
            }
        }
        let (_, desktop2) = {
            let f = Arc::clone(&flag);
            (
                Arc::clone(&flag),
                SessionDesktop::with_probe(move || {
                    if f.load(Ordering::Acquire) { DesktopAccess::SwitchedAway } else { DesktopAccess::Active }
                }),
            )
        };
        let _ = err_state;
        let exec2 = DesktopCommandExecutor::new_with_driver_factory_and_desktop(
            ExecutorConfig {
                dry_run: false,
                display: test_display(),
                ghost: None,
                force_backend: Some(InputBackendKind::Enigo),
                privacy: None,
            },
            Arc::new(OverlayState::new()),
            Box::new(move |_| {
                Ok((Box::new(FailAfterSwitch(flag)) as Box<dyn InputDriver>, CoordMode::CursorAbsoluteFallback))
            }),
            CoordMode::CursorAbsoluteFallback,
            desktop2,
        )
        .unwrap();
        let uac = exec2.execute("m2", &parse_dsl_line("move 10,20").unwrap()).await;
        assert!(!uac.ok);
        assert!(uac.error.as_deref().unwrap_or_default().contains("session desktop paused"), "{:?}", uac.error);

        std::thread::spawn(move || {
            drop(exec);
            drop(exec2);
        })
        .join()
        .unwrap();
    }

    #[tokio::test]
    async fn privacy_guards_and_curtain_survive_desktop_pause_with_resume_settle_barrier() {
        use crate::privacy::{
            NormalizedRect, PolicyEdit, PolicyOrigin, PrivacyMaskProvider, PrivacyPolicyHandle, RegionKind, RegionMask,
            RuleScope,
        };
        use crate::window_tracking::{
            WindowInfo, WindowQuery, WindowRect, WindowSnapshotPublisher, WindowTrackingCapability,
        };

        let (switched, desktop) = test_desktop_toggle();
        let policy = PrivacyPolicyHandle::default();
        policy
            .update(
                PolicyEdit::AddRegion(RegionMask {
                    id: "secret".into(),
                    label: "Secret".into(),
                    kind: RegionKind::Exclude,
                    display: None,
                    rect: NormalizedRect::new(0.0, 0.0, 0.5, 1.0).unwrap(),
                    enabled: true,
                    scope: RuleScope::Session,
                }),
                PolicyOrigin::Session,
            )
            .unwrap();
        let windows = WindowSnapshotPublisher::new();
        let publish_editor = |pub_: &WindowSnapshotPublisher| {
            pub_.publish_query(WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: vec![WindowInfo {
                    id: crate::window_tracking::WindowId(1),
                    app_id: Some("org.example.Editor".into()),
                    bounds: WindowRect::from(&test_display()),
                    is_visible: true,
                    is_focused: true,
                    ..WindowInfo::default()
                }],
                shown_workspaces: Vec::new(),
                focus_known: true,
                popups_known: true,
            });
        };
        publish_editor(&windows);
        let provider = Arc::new(
            PrivacyMaskProvider::new(policy.clone())
                .with_desktop(desktop.clone())
                .with_windows(windows.clone())
                .with_video_enabled(true),
        );
        let privacy = InputPrivacy {
            provider: Arc::clone(&provider),
            max_snapshot_age: Duration::from_millis(200),
            settle: Duration::from_millis(20),
        };
        let (exec, _state) = mock_executor_with_desktop(false, desktop.clone(), Some(privacy));

        // Pause then resume: barrier blocks until post-resume IDR keyframe AND post-settle window snapshot.
        switched.store(true, Ordering::Release);
        let _ = desktop.poll();
        switched.store(false, Ordering::Release);
        let _ = desktop.poll();
        let resume_epoch = provider.health().protect_epoch();

        // Spawn publisher + keyframe completion slightly after settle.
        let win_clone = windows.clone();
        let prov_clone = Arc::clone(&provider);
        let settle_task = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(35)).await;
            publish_editor(&win_clone);
            prov_clone.health().record_keyframe_written(resume_epoch);
        });
        // Click into the unmasked right half succeeds after settle barrier completes.
        let ok_click = exec.execute("c1", &parse_dsl_line("click 1500,500").unwrap()).await;
        settle_task.await.unwrap();
        assert!(ok_click.ok, "post-resume unmasked click failed: {:?}", ok_click.error);

        // Region mask on left half is still enforced after resume.
        let blocked = exec.execute("c2", &parse_dsl_line("click 100,500").unwrap()).await;
        assert!(!blocked.ok);
        assert!(
            blocked.error.as_deref().unwrap_or_default().contains("blocked_by_privacy_policy:masked_region"),
            "{:?}",
            blocked.error
        );

        // Manual /curtain active before pause remains active after resume.
        policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
        switched.store(true, Ordering::Release);
        let _ = desktop.poll();
        switched.store(false, Ordering::Release);
        let _ = desktop.poll();
        assert!(policy.load().curtain_active());
        let curtained = exec.execute("c3", &parse_dsl_line("click 1500,500").unwrap()).await;
        assert!(!curtained.ok);
        assert!(
            curtained.error.as_deref().unwrap_or_default().contains("blocked_by_privacy_policy:curtain_active"),
            "{:?}",
            curtained.error
        );

        std::thread::spawn(move || drop(exec)).join().unwrap();
    }

    #[tokio::test]
    async fn mid_release_desktop_switch_stops_before_next_release_and_finishes_on_return() {
        // Case 1: Desktop switches away DURING release 1 of [Button::Left, Key::Control] ->
        // release 2 (Key::Control) must NOT fire during pause, and on desktop return BOTH
        // Button::Left (whose release raced the switch) and Key::Control release cleanly.
        {
            let (switched, desktop) = test_desktop_toggle();
            let (exec, state) = mock_executor_with_desktop(false, desktop.clone(), None);
            assert!(exec.execute("h1", &parse_dsl_line("hold ctrl").unwrap()).await.ok);
            assert!(exec.execute("h2", &parse_dsl_line("hold left").unwrap()).await.ok);

            let switch_flag = Arc::clone(&switched);
            let tripped = Arc::new(AtomicBool::new(false));
            state.lock().unwrap().on_event = Some(Arc::new(move || {
                if !tripped.swap(true, Ordering::AcqRel) {
                    switch_flag.store(true, Ordering::Release);
                }
            }));

            assert!(matches!(exec.release_all().await, Err(PlatformError::DesktopPaused)));
            assert_eq!(
                state.lock().unwrap().events,
                [
                    DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Release },
                ],
                "second release must not be sent after desktop switches away mid-cleanup"
            );

            state.lock().unwrap().on_event = None;
            switched.store(false, Ordering::Release);
            let _ = desktop.poll();

            let resumed_ok = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if state.lock().unwrap().events.len() == 5 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            assert!(resumed_ok.is_ok(), "deferred releases did not complete after desktop return");
            assert_eq!(
                state.lock().unwrap().events,
                [
                    DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Release },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Release },
                    DriverEvent::Key { key: Key::Control, direction: Direction::Release },
                ]
            );
            std::thread::spawn(move || drop(exec)).join().unwrap();
        }

        // Case 2: Desktop switches away BETWEEN release 1 (confirmed clean) and release 2 ->
        // release 2 does NOT fire during pause; on return, only release 2 fires.
        {
            let poll_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
            let switch_at = Arc::new(std::sync::atomic::AtomicUsize::new(usize::MAX));
            let resumed = Arc::new(AtomicBool::new(false));
            let polls_probe = Arc::clone(&poll_calls);
            let switch_probe = Arc::clone(&switch_at);
            let resumed_probe = Arc::clone(&resumed);
            let desktop = SessionDesktop::with_probe(move || {
                if resumed_probe.load(Ordering::Acquire) {
                    return DesktopAccess::Active;
                }
                let n = polls_probe.fetch_add(1, Ordering::AcqRel) + 1;
                if n >= switch_probe.load(Ordering::Acquire) {
                    DesktopAccess::SwitchedAway
                } else {
                    DesktopAccess::Active
                }
            });
            let (exec, state) = mock_executor_with_desktop(false, desktop.clone(), None);
            assert!(exec.execute("h1", &parse_dsl_line("hold ctrl").unwrap()).await.ok);
            assert!(exec.execute("h2", &parse_dsl_line("hold left").unwrap()).await.ok);

            // Polls during release_all:
            //   1: before = desktop.poll() (Active)
            //   2: pre-item-1 desktop_switched() (Active) -> dispatches Button::Left release
            //   3: post-item-1 desktop_switched() (Active) -> records Button::Left released
            //   4: pre-item-2 desktop_switched() (SwitchedAway!) -> stops before Key::Control!
            let base_polls = poll_calls.load(Ordering::Acquire);
            switch_at.store(base_polls + 4, Ordering::Release);
            assert!(matches!(exec.release_all().await, Err(PlatformError::DesktopPaused)));
            assert_eq!(
                state.lock().unwrap().events,
                [
                    DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Release },
                ],
                "Key::Control release must not be sent after switch between releases"
            );

            resumed.store(true, Ordering::Release);
            let _ = desktop.poll();
            let resumed_ok = tokio::time::timeout(Duration::from_secs(2), async {
                loop {
                    if state.lock().unwrap().events.len() == 4 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await;
            assert!(resumed_ok.is_ok(), "remaining Key::Control hold did not release on return");
            assert_eq!(
                state.lock().unwrap().events,
                [
                    DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                    DriverEvent::Button { button: Button::Left, direction: Direction::Release },
                    DriverEvent::Key { key: Key::Control, direction: Direction::Release },
                ]
            );
            std::thread::spawn(move || drop(exec)).join().unwrap();
        }
    }

    #[tokio::test]
    async fn shutdown_during_pause_with_held_input_exits_promptly_without_driver_calls() {
        let (switched, desktop) = test_desktop_toggle();
        let (exec, state) = mock_executor_with_desktop(false, desktop.clone(), None);
        assert!(exec.execute("h1", &parse_dsl_line("hold shift").unwrap()).await.ok);
        let events_before_pause = state.lock().unwrap().events.len();

        switched.store(true, Ordering::Release);
        let _ = desktop.poll();

        // Shutdown while paused must fail closed with DesktopPaused (so teardown logs/emits its
        // unreleased-hold warning), emit zero driver calls into the inactive desktop, and drop
        // cleanly without blocking on desktop return.
        let res = tokio::time::timeout(Duration::from_secs(2), exec.shutdown())
            .await
            .expect("shutdown hung while desktop was paused");
        assert!(matches!(res, Err(PlatformError::DesktopPaused)));
        assert_eq!(state.lock().unwrap().events.len(), events_before_pause);

        let dropped =
            tokio::time::timeout(Duration::from_secs(2), tokio::task::spawn_blocking(move || drop(exec))).await;
        assert!(dropped.is_ok(), "dropping executor hung while desktop was paused");
        dropped.unwrap().unwrap();
        assert_eq!(state.lock().unwrap().events.len(), events_before_pause);
    }

    #[tokio::test]
    async fn confirmation_approval_from_before_desktop_switch_is_rejected_after_resume() {
        use crate::privacy::{
            InputGateConfig, PrivacyMaskProvider, PrivacyPolicy, PrivacyPolicyHandle, PrivacyProfile,
        };
        use crate::window_tracking::{
            WindowInfo, WindowQuery, WindowRect, WindowSnapshotPublisher, WindowTrackingCapability,
        };

        let (switched, desktop) = test_desktop_toggle();
        let policy = PrivacyPolicyHandle::new(
            PrivacyProfile::Default,
            PrivacyPolicy {
                input_gates: InputGateConfig { confirm_on_terminal_type: true, ..InputGateConfig::default() },
                ..PrivacyPolicy::default()
            },
        )
        .unwrap();
        let windows = WindowSnapshotPublisher::new();
        let publish_terminal = |pub_: &WindowSnapshotPublisher| {
            pub_.publish_query(WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: vec![WindowInfo {
                    id: crate::window_tracking::WindowId(1),
                    app_id: Some("org.gnome.Terminal".into()),
                    bounds: WindowRect::from(&test_display()),
                    is_visible: true,
                    is_focused: true,
                    ..WindowInfo::default()
                }],
                shown_workspaces: Vec::new(),
                focus_known: true,
                popups_known: true,
            });
        };
        publish_terminal(&windows);
        let provider =
            Arc::new(PrivacyMaskProvider::new(policy).with_desktop(desktop.clone()).with_windows(windows.clone()));
        let privacy = InputPrivacy {
            provider: Arc::clone(&provider),
            max_snapshot_age: Duration::from_secs(2),
            settle: Duration::ZERO,
        };
        let (exec, state) = mock_executor_with_desktop(false, desktop.clone(), Some(privacy));
        let cmd = CommandBody { text: Some("secret".into()), ..CommandBody::empty(CommandKind::Text) };

        let InputOutcome::Confirm(req) = exec.execute_confirmable("t1", &cmd, None, &[]).await else {
            panic!("expected terminal confirmation request");
        };
        // Desktop switches away and back while confirmation is pending.
        switched.store(true, Ordering::Release);
        let _ = desktop.poll();
        switched.store(false, Ordering::Release);
        let _ = desktop.poll();
        publish_terminal(&windows);

        let approval = req.approve();
        let InputOutcome::Done(res) = exec.execute_confirmable("t1", &cmd, None, &[approval]).await else {
            panic!("stale pre-switch approval must not re-prompt or execute");
        };
        assert!(!res.ok);
        assert!(res.error.as_deref().unwrap_or_default().contains("session desktop paused"), "{:?}", res.error);
        assert!(state.lock().unwrap().events.is_empty(), "pre-switch command must never reach driver");

        std::thread::spawn(move || drop(exec)).join().unwrap();
    }
}
