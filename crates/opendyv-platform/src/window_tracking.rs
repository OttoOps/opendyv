use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use serde::{Deserialize, Serialize};

use crate::display::DisplayInfo;
use crate::privacy::{
    AppDecision, AppPolicyMode, DesktopRect, PrivacyPolicy, RegionKind, RuleMode, SensitiveAppPreset, WindowIdentity,
};

#[cfg(any(target_os = "macos", test))]
mod macos;
mod probe;
#[cfg(kani)]
mod proofs;
#[cfg(target_os = "linux")]
mod sway;
#[cfg(any(target_os = "windows", test))]
mod windows;
#[cfg(target_os = "linux")]
pub(crate) mod x11;

#[cfg(target_os = "macos")]
pub use macos::CoreGraphicsWindowTracker;
#[cfg(target_os = "linux")]
pub use sway::SwayWindowTracker;
#[cfg(target_os = "windows")]
pub use windows::Win32WindowTracker;
#[cfg(target_os = "linux")]
pub use x11::X11WindowTracker;

const HIDDEN_WINDOW_LABEL: &str = "Hidden window";
const NEW_WINDOW_LABEL: &str = "New window";
const NOTIFICATION_LABEL: &str = "Notification";
const SELF_LABEL: &str = "opendyv";
const HIDDEN_WORKSPACE_LABEL: &str = "Hidden workspace";
const HIDDEN_DISPLAY_LABEL: &str = "Hidden display";
const MASKED_REGION_LABEL: &str = "Masked region";
const OUTSIDE_LENS_LABEL: &str = "Outside App Lens";
const MAX_VISIBLE_PIECES: usize = 256;
/// How long the publisher keeps snapshots. A bracket starts one staleness limit (at most 2 s)
/// before the pixels and its wait ends at most one limit after them.
const HISTORY_SPAN: Duration = Duration::from_secs(5);
const HISTORY_LIMIT: usize = 512;
const BRACKET_WAIT_SLICE: Duration = Duration::from_millis(10);

const NOTIFICATION_DAEMONS: &[&str] = &[
    "dunst",
    "mako",
    "fnott",
    "swaync",
    "xfce4-notifyd",
    "notify-osd",
    "notification-daemon",
    "mate-notification-daemon",
    "lxqt-notificationd",
    "deadd-notification-center",
];

const NOTIFICATION_BUNDLES: &[&str] = &["com.apple.notificationcenterui"];

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "capability", rename_all = "snake_case")]
pub enum WindowTrackingCapability {
    Full,
    IdentityOnly,
    Unavailable { reason: String },
}

/// The window source this session would use, and what it cannot see. A probe that fails says why in
/// its `Unavailable` reason.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct WindowTrackingProbe {
    #[serde(flatten)]
    pub capability: WindowTrackingCapability,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source: Option<WindowSource>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub limits: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowSource {
    X11,
    Sway,
    Win32,
    CoreGraphics,
}

impl WindowSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::X11 => "x11",
            Self::Sway => "sway",
            Self::Win32 => "win32",
            Self::CoreGraphics => "core_graphics",
        }
    }
}

/// Picks the session's window source and reads it once, within a bounded time and without prompting.
pub fn probe_window_tracking() -> WindowTrackingProbe {
    snapshot_window_tracking().0
}

/// Picks the session's window source, reads it once without prompting, and returns both the probe
/// metadata and the snapshot when the reading succeeded.
pub fn snapshot_window_tracking() -> (WindowTrackingProbe, Option<WindowSnapshot>) {
    probe::snapshot()
}

/// The tracker for the user's own session, picked as [`probe_window_tracking`] picks it, or why
/// there is none.
pub fn session_window_tracker() -> Result<Box<dyn WindowTracker>, String> {
    probe::tracker()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct WindowId(pub u64);

impl fmt::Display for WindowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:#x}", self.0)
    }
}

/// A rectangle in desktop coordinates: the bound display's `DisplayCoordinateSpace`, with the
/// global origin `DisplayInfo` uses. The right and bottom edges are exclusive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize)]
pub struct WindowRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl WindowRect {
    pub fn new(x: i32, y: i32, width: u32, height: u32) -> Self {
        Self { x, y, width, height }
    }

    pub fn is_empty(&self) -> bool {
        self.width == 0 || self.height == 0
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        let (x, y) = (i64::from(x), i64::from(y));
        x >= self.left() && x < self.right() && y >= self.top() && y < self.bottom()
    }

    pub fn intersection_area(&self, other: &WindowRect) -> u64 {
        let width = (self.right().min(other.right()) - self.left().max(other.left())).max(0);
        let height = (self.bottom().min(other.bottom()) - self.top().max(other.top())).max(0);
        width.unsigned_abs().saturating_mul(height.unsigned_abs())
    }

    /// Grows a client rectangle by the decorations around it, such as `_NET_FRAME_EXTENTS`, so the
    /// bounds cover the whole window the user sees.
    pub fn with_frame_extents(&self, extents: FrameExtents) -> WindowRect {
        Self::from_edges(
            self.left() - i64::from(extents.left),
            self.top() - i64::from(extents.top),
            self.right() + i64::from(extents.right),
            self.bottom() + i64::from(extents.bottom),
        )
    }

    pub fn best_display(&self, displays: &[DisplayInfo]) -> Option<u32> {
        displays
            .iter()
            .map(|display| (display.id, self.intersection_area(&WindowRect::from(display))))
            .filter(|&(_, overlap)| overlap > 0)
            .fold(None, |best: Option<(u32, u64)>, candidate| match best {
                Some((_, overlap)) if overlap >= candidate.1 => best,
                _ => Some(candidate),
            })
            .map(|(id, _)| id)
    }

    #[cfg(target_os = "linux")]
    fn union(&self, other: &WindowRect) -> WindowRect {
        if self.is_empty() {
            return *other;
        }
        if other.is_empty() {
            return *self;
        }
        Self::from_edges(
            self.left().min(other.left()),
            self.top().min(other.top()),
            self.right().max(other.right()),
            self.bottom().max(other.bottom()),
        )
    }

    fn left(&self) -> i64 {
        i64::from(self.x)
    }

    fn top(&self) -> i64 {
        i64::from(self.y)
    }

    fn right(&self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    fn bottom(&self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }

    /// The smallest rectangle that covers `rect`, whose edges may fall between pixels.
    pub(crate) fn covering(rect: DesktopRect) -> Self {
        Self::from_float_edges(rect.x0.floor(), rect.y0.floor(), rect.x1.ceil(), rect.y1.ceil())
    }

    /// The largest rectangle inside `rect`, whose edges may fall between pixels.
    pub(crate) fn inside(rect: DesktopRect) -> Self {
        Self::from_float_edges(rect.x0.ceil(), rect.y0.ceil(), rect.x1.floor(), rect.y1.floor())
    }

    fn from_float_edges(left: f64, top: f64, right: f64, bottom: f64) -> Self {
        Self::from_edges(left as i64, top as i64, right as i64, bottom as i64)
    }

    pub(super) fn from_edges(left: i64, top: i64, right: i64, bottom: i64) -> Self {
        let origin = |edge: i64| edge.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
        let length = |start: i32, end: i64| (end - i64::from(start)).clamp(0, i64::from(u32::MAX)) as u32;
        let (x, y) = (origin(left), origin(top));
        Self { x, y, width: length(x, right), height: length(y, bottom) }
    }

    /// The part of `self` inside `other`, or `None` when they do not overlap.
    /// The smallest rectangle that holds both `self` and `other`.
    pub fn hull(&self, other: &WindowRect) -> WindowRect {
        Self::from_edges(
            self.left().min(other.left()),
            self.top().min(other.top()),
            self.right().max(other.right()),
            self.bottom().max(other.bottom()),
        )
    }

    pub fn intersection(&self, other: &WindowRect) -> Option<WindowRect> {
        let rect = Self::from_edges(
            self.left().max(other.left()),
            self.top().max(other.top()),
            self.right().min(other.right()),
            self.bottom().min(other.bottom()),
        );
        (self.intersection_area(other) > 0).then_some(rect)
    }

    /// The pieces of `self` that no rectangle of `cuts` covers. Past `MAX_VISIBLE_PIECES` it gives
    /// up and returns `self` whole, which covers more than the pieces would.
    pub(crate) fn uncovered<'a>(&self, cuts: impl IntoIterator<Item = &'a WindowRect>) -> Vec<WindowRect> {
        self.uncovered_exactly(cuts).unwrap_or_else(|| vec![*self])
    }

    /// The pieces of `self` that no rectangle of `cuts` covers, or `None` past `MAX_VISIBLE_PIECES`.
    pub(crate) fn uncovered_exactly<'a>(
        &self,
        cuts: impl IntoIterator<Item = &'a WindowRect>,
    ) -> Option<Vec<WindowRect>> {
        if self.is_empty() {
            return Some(Vec::new());
        }
        let mut pieces = vec![*self];
        for cut in cuts {
            pieces = pieces.iter().flat_map(|piece| piece.subtract(cut)).collect();
            if pieces.len() > MAX_VISIBLE_PIECES {
                return None;
            }
            if pieces.is_empty() {
                break;
            }
        }
        Some(pieces)
    }

    fn subtract(&self, cut: &WindowRect) -> Vec<WindowRect> {
        if self.intersection_area(cut) == 0 {
            return vec![*self];
        }
        let band_top = self.top().max(cut.top());
        let band_bottom = self.bottom().min(cut.bottom());
        [
            (self.left(), self.top(), self.right(), band_top),
            (self.left(), band_bottom, self.right(), self.bottom()),
            (self.left(), band_top, cut.left(), band_bottom),
            (cut.right(), band_top, self.right(), band_bottom),
        ]
        .into_iter()
        .filter(|&(left, top, right, bottom)| left < right && top < bottom)
        .map(|(left, top, right, bottom)| Self::from_edges(left, top, right, bottom))
        .collect()
    }
}

impl From<&DisplayInfo> for WindowRect {
    fn from(display: &DisplayInfo) -> Self {
        WindowRect::new(display.x, display.y, display.width, display.height)
    }
}

impl From<WindowRect> for DesktopRect {
    fn from(rect: WindowRect) -> Self {
        DesktopRect::from_edges(rect.left() as f64, rect.top() as f64, rect.right() as f64, rect.bottom() as f64)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct FrameExtents {
    pub left: u32,
    pub right: u32,
    pub top: u32,
    pub bottom: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowType {
    #[default]
    Normal,
    Dialog,
    Utility,
    Toolbar,
    Splash,
    Dock,
    Desktop,
    Menu,
    PopupMenu,
    DropdownMenu,
    Combo,
    Tooltip,
    Dnd,
    Notification,
}

impl WindowType {
    pub fn from_ewmh(atom_name: &str) -> Option<Self> {
        let kind = match atom_name.strip_prefix("_NET_WM_WINDOW_TYPE_")? {
            "NORMAL" => Self::Normal,
            "DIALOG" => Self::Dialog,
            "UTILITY" => Self::Utility,
            "TOOLBAR" => Self::Toolbar,
            "SPLASH" => Self::Splash,
            "DOCK" => Self::Dock,
            "DESKTOP" => Self::Desktop,
            "MENU" => Self::Menu,
            "POPUP_MENU" => Self::PopupMenu,
            "DROPDOWN_MENU" => Self::DropdownMenu,
            "COMBO" => Self::Combo,
            "TOOLTIP" => Self::Tooltip,
            "DND" => Self::Dnd,
            "NOTIFICATION" => Self::Notification,
            _ => return None,
        };
        Some(kind)
    }

    /// `_NET_WM_WINDOW_TYPE` lists types in order of preference, so the first one this build
    /// knows wins.
    pub fn from_ewmh_list<'a>(atom_names: impl IntoIterator<Item = &'a str>) -> Self {
        atom_names.into_iter().find_map(Self::from_ewmh).unwrap_or_default()
    }

    pub fn is_popup(self) -> bool {
        matches!(self, Self::Menu | Self::PopupMenu | Self::DropdownMenu | Self::Combo | Self::Tooltip | Self::Dnd)
    }
}

pub fn is_auth_prompt_window(identity: &WindowIdentity<'_>) -> bool {
    SensitiveAppPreset::AuthPrompts.matches(identity)
}

pub fn is_notification_window(window_type: WindowType, identity: &WindowIdentity<'_>) -> bool {
    if window_type == WindowType::Notification {
        return true;
    }
    if identity.bundle_id.is_some_and(|id| NOTIFICATION_BUNDLES.iter().any(|bundle| bundle.eq_ignore_ascii_case(id))) {
        return true;
    }
    let executable = identity.executable.map(|path| path.rsplit(['/', '\\']).next().unwrap_or(path));
    [identity.app_id, identity.wm_class, identity.wm_instance, executable]
        .into_iter()
        .flatten()
        .any(|name| NOTIFICATION_DAEMONS.iter().any(|daemon| daemon.eq_ignore_ascii_case(name)))
}

pub fn is_own_process(pid: Option<u32>) -> bool {
    pid == Some(std::process::id())
}

#[cfg(target_os = "linux")]
pub(crate) fn io_error_class(kind: std::io::ErrorKind) -> &'static str {
    use std::io::ErrorKind;
    match kind {
        ErrorKind::NotFound => "not found",
        ErrorKind::PermissionDenied => "permission denied",
        ErrorKind::ConnectionRefused => "connection refused",
        ErrorKind::ConnectionReset => "connection reset",
        ErrorKind::ConnectionAborted => "connection aborted",
        ErrorKind::NotConnected => "not connected",
        ErrorKind::AddrInUse => "address in use",
        ErrorKind::AddrNotAvailable => "address not available",
        ErrorKind::BrokenPipe => "broken pipe",
        ErrorKind::WouldBlock | ErrorKind::TimedOut => "timed out",
        ErrorKind::InvalidInput => "invalid input",
        ErrorKind::InvalidData => "invalid data",
        ErrorKind::WriteZero => "write zero",
        ErrorKind::Interrupted => "interrupted",
        ErrorKind::Unsupported => "unsupported",
        ErrorKind::UnexpectedEof => "connection closed",
        ErrorKind::OutOfMemory => "out of memory",
        _ => "I/O error",
    }
}

#[cfg(target_os = "linux")]
fn executable_name(pid: u32) -> Option<String> {
    let target = std::fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let name = target.file_name()?.to_str()?;
    Some(name.strip_suffix(" (deleted)").unwrap_or(name).to_owned())
}

/// One window as a tracker saw it. `bounds` include frame extents, and `z_index` 0 is the top of
/// the stack.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct WindowInfo {
    pub id: WindowId,
    pub lifetime: Option<u64>,
    pub app_id: Option<String>,
    pub wm_class: Option<String>,
    pub wm_instance: Option<String>,
    pub executable: Option<String>,
    pub bundle_id: Option<String>,
    pub title: Option<String>,
    pub pid: Option<u32>,
    pub client_origin: Option<(i32, i32)>,
    pub bounds: WindowRect,
    pub display: Option<u32>,
    pub z_index: u32,
    pub workspace: Option<String>,
    pub window_type: WindowType,
    pub transient_for: Option<WindowId>,
    pub is_focused: bool,
    pub is_visible: bool,
    pub is_minimized: bool,
    /// The tracker can vouch that nothing beneath this window shows through it, so it hides the
    /// windows below it.
    pub is_opaque: bool,
    pub is_override_redirect: bool,
    /// The tracker cannot report parent-window (`transient_for`) links for this window (for
    /// example, macOS `CGWindowListCopyWindowInfo` omits parent links for normal-level sheets), so
    /// firm protections on another window of the same PID propagate to this window without
    /// relaxing allowlist matching.
    pub inherit_pid_protection: bool,
    pub is_notification: bool,
    pub is_auth_prompt: bool,
    pub is_self: bool,
}

impl WindowInfo {
    pub fn identity(&self) -> WindowIdentity<'_> {
        WindowIdentity {
            app_id: self.app_id.as_deref(),
            wm_class: self.wm_class.as_deref(),
            wm_instance: self.wm_instance.as_deref(),
            executable: self.executable.as_deref(),
            bundle_id: self.bundle_id.as_deref(),
            title: self.title.as_deref(),
        }
    }

    pub fn is_shown(&self) -> bool {
        self.is_visible && !self.is_minimized
    }

    pub fn is_popup(&self) -> bool {
        self.is_override_redirect || self.window_type.is_popup()
    }
}

impl fmt::Debug for WindowInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowInfo")
            .field("id", &self.id)
            .field("app_id", &self.app_id)
            .field("wm_class", &self.wm_class)
            .field("wm_instance", &self.wm_instance)
            .field("executable", &self.executable)
            .field("bundle_id", &self.bundle_id)
            .field("title", &self.title.as_ref().map(|_| "<redacted>"))
            .field("pid", &self.pid)
            .field("bounds", &self.bounds)
            .field("display", &self.display)
            .field("z_index", &self.z_index)
            .field("workspace", &self.workspace)
            .field("window_type", &self.window_type)
            .field("transient_for", &self.transient_for)
            .field("is_focused", &self.is_focused)
            .field("is_visible", &self.is_visible)
            .field("is_minimized", &self.is_minimized)
            .field("is_opaque", &self.is_opaque)
            .field("is_override_redirect", &self.is_override_redirect)
            .field("inherit_pid_protection", &self.inherit_pid_protection)
            .field("is_notification", &self.is_notification)
            .field("is_auth_prompt", &self.is_auth_prompt)
            .field("is_self", &self.is_self)
            .finish()
    }
}

/// A workspace on screen and the desktop area it fills.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShownWorkspace {
    pub name: String,
    pub bounds: WindowRect,
}

#[derive(Debug, Clone, PartialEq)]
pub struct WindowQuery {
    pub taken_at: Instant,
    pub capability: WindowTrackingCapability,
    pub windows: Vec<WindowInfo>,
    pub shown_workspaces: Vec<ShownWorkspace>,
    /// The tracker knows which window has keyboard focus, or that none has. When false, no
    /// window may be marked focused, and rules that depend on focus assume the worst.
    pub focus_known: bool,
    /// The reading lists every surface that can show pixels: menus, tooltips and notifications as
    /// well as top-level windows. When false, a protected window's popups can appear anywhere on
    /// its output, and the notification shield cannot work.
    pub popups_known: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SnapshotError {
    #[error("a window snapshot needs a tracker that reports windows")]
    Unavailable,
    #[error("window {0} appears twice in one snapshot")]
    DuplicateWindow(WindowId),
    #[error("two windows share stacking position {0}")]
    DuplicateStacking(u32),
    #[error("more than one window has keyboard focus")]
    MultipleFocused,
    #[error("a window is marked focused in a reading without focus tracking")]
    FocusWithoutTracking,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WindowSourceUnavailable {
    #[error("no window snapshot is available")]
    Missing,
    #[error("window tracking is unavailable: {0}")]
    Failed(String),
    #[error("window tracking reports app identity only, without window positions")]
    IdentityOnly,
    #[error("the window snapshot is {age:?} old, past the {limit:?} limit")]
    Stale { age: Duration, limit: Duration },
    #[error("window tracking cannot tell which window has keyboard focus")]
    FocusUnknown,
    #[error(
        "window tracking cannot see notifications on this desktop; mask the notification corner with a region instead"
    )]
    NotificationsUntracked,
    #[error("window snapshots taken while the pixels were captured are no longer kept")]
    Pruned,
}

/// When a frame's pixels were captured: from the moment the capture began, or the source
/// delivered the buffer, until the moment the pixels were in hand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureSpan {
    pub from: Instant,
    pub until: Instant,
}

impl CaptureSpan {
    /// Pixels a source delivered at one instant, such as a retained PipeWire buffer.
    pub fn at(instant: Instant) -> Self {
        Self { from: instant, until: instant }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum BracketError {
    #[error(transparent)]
    Unavailable(#[from] WindowSourceUnavailable),
    #[error("cancelled while waiting for a window snapshot")]
    Cancelled,
}

/// One published tracker reading. A failed query is a snapshot whose capability is
/// `Unavailable`, and it never lists windows.
#[derive(Debug, Clone, PartialEq)]
pub struct WindowSnapshot {
    instances: BTreeMap<WindowId, (usize, u64)>,
    serial: u64,
    taken_at: Instant,
    capability: WindowTrackingCapability,
    windows: Vec<WindowInfo>,
    focused: Option<WindowId>,
    focus_known: bool,
    popups_known: bool,
    shown_workspaces: Vec<ShownWorkspace>,
}

impl WindowSnapshot {
    pub fn new(serial: u64, query: WindowQuery) -> Result<Self, SnapshotError> {
        if matches!(query.capability, WindowTrackingCapability::Unavailable { .. }) {
            return Err(SnapshotError::Unavailable);
        }
        let mut windows = query.windows;
        windows.sort_by_key(|window| window.z_index);
        let stacked = query.capability == WindowTrackingCapability::Full;
        if let Some(pair) = windows.windows(2).find(|pair| stacked && pair[0].z_index == pair[1].z_index) {
            return Err(SnapshotError::DuplicateStacking(pair[0].z_index));
        }
        let mut instances = BTreeMap::new();
        for (index, window) in windows.iter().enumerate() {
            if instances.insert(window.id, (index, 0)).is_some() {
                return Err(SnapshotError::DuplicateWindow(window.id));
            }
        }
        let mut focused = windows.iter().filter(|window| window.is_focused).map(|window| window.id);
        let focus = focused.next();
        if focused.next().is_some() {
            return Err(SnapshotError::MultipleFocused);
        }
        if focus.is_some() && !query.focus_known {
            return Err(SnapshotError::FocusWithoutTracking);
        }
        Ok(Self {
            instances,
            serial,
            taken_at: query.taken_at,
            capability: query.capability,
            windows,
            focused: focus,
            focus_known: query.focus_known,
            popups_known: query.popups_known,
            shown_workspaces: query.shown_workspaces,
        })
    }

    pub fn failed(serial: u64, taken_at: Instant, reason: impl Into<String>) -> Self {
        Self {
            instances: BTreeMap::new(),
            serial,
            taken_at,
            capability: WindowTrackingCapability::Unavailable { reason: reason.into() },
            windows: Vec::new(),
            focused: None,
            focus_known: false,
            popups_known: false,
            shown_workspaces: Vec::new(),
        }
    }

    pub fn serial(&self) -> u64 {
        self.serial
    }

    pub fn taken_at(&self) -> Instant {
        self.taken_at
    }

    pub fn capability(&self) -> &WindowTrackingCapability {
        &self.capability
    }

    pub fn is_failed(&self) -> bool {
        matches!(self.capability, WindowTrackingCapability::Unavailable { .. })
    }

    /// Windows from the top of the stack to the bottom.
    pub fn windows(&self) -> &[WindowInfo] {
        &self.windows
    }

    pub fn shown_workspaces(&self) -> &[ShownWorkspace] {
        &self.shown_workspaces
    }

    pub fn popups_known(&self) -> bool {
        self.popups_known
    }

    pub fn window(&self, id: WindowId) -> Option<&WindowInfo> {
        self.instances.get(&id).map(|&(index, _)| &self.windows[index])
    }

    pub(crate) fn instance(&self, id: WindowId) -> u64 {
        self.instances[&id].1
    }

    fn next_instance() -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    fn follow(&mut self, previous: &Self) {
        for (&id, (index, instance)) in &mut self.instances {
            let window = &self.windows[*index];
            *instance = match previous.window(id) {
                Some(old)
                    if old.lifetime == window.lifetime
                        && (window.lifetime.is_some()
                            || (old.title == window.title && old.bounds == window.bounds))
                        && old.pid == window.pid
                        && old.app_id == window.app_id
                        && old.wm_class == window.wm_class
                        && old.wm_instance == window.wm_instance
                        && old.executable == window.executable
                        && old.bundle_id == window.bundle_id =>
                {
                    previous.instance(id)
                }
                _ => Self::next_instance(),
            };
        }
    }

    /// The window with keyboard focus, `Ok(None)` when none has it, or an error when the tracker
    /// cannot tell.
    pub fn focused(&self) -> Result<Option<&WindowInfo>, WindowSourceUnavailable> {
        if !self.focus_known {
            return Err(WindowSourceUnavailable::FocusUnknown);
        }
        Ok(self.focused.and_then(|id| self.window(id)))
    }

    /// The topmost shown window containing the point, or `Ok(None)` over the bare desktop. A
    /// snapshot without window positions cannot answer.
    pub fn window_at(&self, x: i32, y: i32) -> Result<Option<&WindowInfo>, WindowSourceUnavailable> {
        self.window_at_excluding(x, y, None)
    }

    /// The topmost shown window containing the point, skipping `excluded` (such as the session's
    /// click-through X11 annotation overlay), or `Ok(None)` over the bare desktop.
    pub(crate) fn window_at_excluding(
        &self,
        x: i32,
        y: i32,
        excluded: Option<WindowId>,
    ) -> Result<Option<&WindowInfo>, WindowSourceUnavailable> {
        self.geometry()?;
        Ok(self
            .windows
            .iter()
            .find(|window| window.is_shown() && excluded != Some(window.id) && window.bounds.contains(x, y)))
    }

    pub fn age(&self, now: Instant) -> Duration {
        now.saturating_duration_since(self.taken_at)
    }

    fn shows_the_same_windows(&self, other: &Self) -> bool {
        self.instances == other.instances
            && (
                &self.capability,
                &self.windows,
                self.focused,
                self.focus_known,
                self.popups_known,
                &self.shown_workspaces,
            ) == (
                &other.capability,
                &other.windows,
                other.focused,
                other.focus_known,
                other.popups_known,
                &other.shown_workspaces,
            )
    }

    pub fn check_fresh(&self, now: Instant, limit: Duration) -> Result<(), WindowSourceUnavailable> {
        self.geometry()?;
        let age = self.age(now);
        if age > limit { Err(WindowSourceUnavailable::Stale { age, limit }) } else { Ok(()) }
    }

    fn geometry(&self) -> Result<(), WindowSourceUnavailable> {
        match &self.capability {
            WindowTrackingCapability::Full => Ok(()),
            WindowTrackingCapability::IdentityOnly => Err(WindowSourceUnavailable::IdentityOnly),
            WindowTrackingCapability::Unavailable { reason } => Err(WindowSourceUnavailable::Failed(reason.clone())),
        }
    }
}

/// A platform window source. A backend reads the windows; `WindowSnapshotPublisher` numbers and
/// publishes each reading.
pub trait WindowTracker: Send + Sync {
    fn source(&self) -> Option<WindowSource> {
        None
    }

    fn capability(&self) -> WindowTrackingCapability;
    fn query(&self) -> Result<WindowQuery, String>;
}

/// Holds the latest `Arc<WindowSnapshot>` and the snapshots published over the last few
/// seconds. Readers of the latest clone the `Arc` and take no lock; every publish gets the next
/// serial, wakes `bracket` callers, and a failed or invalid reading publishes a failed snapshot.
#[derive(Clone)]
pub struct WindowSnapshotPublisher {
    inner: Arc<PublisherInner>,
}

struct PublisherInner {
    current: ArcSwap<WindowSnapshot>,
    history: Mutex<History>,
    published: Condvar,
}

#[derive(Default)]
struct History {
    serial: u64,
    snapshots: VecDeque<Arc<WindowSnapshot>>,
    newest_dropped: Option<Instant>,
}

impl History {
    fn push(&mut self, snapshot: Arc<WindowSnapshot>) {
        self.snapshots.push_back(snapshot);
        let horizon = Instant::now().checked_sub(HISTORY_SPAN);
        while let Some(oldest) = self.snapshots.front()
            && (self.snapshots.len() > HISTORY_LIMIT || horizon.is_some_and(|horizon| oldest.taken_at < horizon))
        {
            let taken_at = oldest.taken_at;
            self.newest_dropped = Some(self.newest_dropped.map_or(taken_at, |newest| newest.max(taken_at)));
            self.snapshots.pop_front();
        }
    }

    fn closing(&self, span: CaptureSpan, deadline: Instant) -> Option<Instant> {
        self.snapshots
            .iter()
            .map(|snapshot| snapshot.taken_at)
            .filter(|&taken_at| (span.until..=deadline).contains(&taken_at))
            .min()
    }

    fn dropped_since(&self, start: Option<Instant>) -> bool {
        self.newest_dropped.is_some_and(|dropped| start.is_none_or(|start| dropped >= start))
    }

    fn bracket(
        &self,
        span: CaptureSpan,
        (start, end): (Option<Instant>, Instant),
        limit: Duration,
    ) -> Result<Vec<Arc<WindowSnapshot>>, WindowSourceUnavailable> {
        let since_start = |taken_at: Instant| start.is_none_or(|start| taken_at >= start);
        let before = self
            .snapshots
            .iter()
            .map(|snapshot| snapshot.taken_at)
            .filter(|&taken_at| taken_at <= span.from)
            .chain(self.newest_dropped)
            .max()
            .ok_or(WindowSourceUnavailable::Missing)?;
        if !since_start(before) {
            return Err(WindowSourceUnavailable::Stale { age: span.from.saturating_duration_since(before), limit });
        }
        let in_bracket = |snapshot: &&Arc<WindowSnapshot>| since_start(snapshot.taken_at) && snapshot.taken_at <= end;
        Ok(self.snapshots.iter().filter(in_bracket).cloned().collect())
    }
}

impl WindowSnapshotPublisher {
    pub fn new() -> Self {
        let first = WindowSnapshot::failed(0, Instant::now(), "no window snapshot has been taken yet");
        Self {
            inner: Arc::new(PublisherInner {
                current: ArcSwap::from_pointee(first),
                history: Mutex::default(),
                published: Condvar::new(),
            }),
        }
    }

    pub fn load(&self) -> Arc<WindowSnapshot> {
        self.inner.current.load_full()
    }

    pub(crate) fn recent(&self, now: Instant, limit: Duration) -> Vec<Arc<WindowSnapshot>> {
        self.history().snapshots.iter().filter(|s| s.age(now) <= limit).cloned().collect()
    }

    pub fn publish_query(&self, query: WindowQuery) -> Arc<WindowSnapshot> {
        let taken_at = query.taken_at;
        self.publish_with(|serial| {
            WindowSnapshot::new(serial, query)
                .unwrap_or_else(|error| WindowSnapshot::failed(serial, taken_at, error.to_string()))
        })
    }

    pub fn publish_failure(&self, taken_at: Instant, reason: impl Into<String>) -> Arc<WindowSnapshot> {
        let reason = reason.into();
        self.publish_with(|serial| WindowSnapshot::failed(serial, taken_at, reason))
    }

    pub fn refresh(&self, tracker: &dyn WindowTracker) -> Arc<WindowSnapshot> {
        self.refresh_after(tracker, |_| {})
    }

    /// Queries the windows and runs `before` with the time they were read, then publishes them.
    pub(crate) fn refresh_after(
        &self,
        tracker: &dyn WindowTracker,
        before: impl FnOnce(Instant),
    ) -> Arc<WindowSnapshot> {
        let started = Instant::now();
        let reading = tracker.query();
        before(reading.as_ref().map_or(started, |query| query.taken_at));
        match reading {
            Ok(query) => self.publish_query(query),
            Err(reason) => self.publish_failure(started, reason),
        }
    }

    /// The snapshots that bracket pixels captured over `span`: every snapshot taken from `limit`
    /// before the span began through the first one taken at or after it ended, no more than
    /// `limit` after it. Waits up to that limit for the closing snapshot, and stops early when
    /// `cancel` is set.
    ///
    /// The bracket is `Stale` when no snapshot closes it in time, or when the newest snapshot
    /// taken before the span is older than `limit`, and `Pruned` when a snapshot it needs has been
    /// dropped from the history.
    pub fn bracket(
        &self,
        span: CaptureSpan,
        limit: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Vec<Arc<WindowSnapshot>>, BracketError> {
        let deadline = span.until.checked_add(limit).unwrap_or(span.until);
        let start = span.from.checked_sub(limit);
        let mut history = self.history();
        let end = loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(BracketError::Cancelled);
            }
            if history.dropped_since(start) {
                return Err(WindowSourceUnavailable::Pruned.into());
            }
            if let Some(end) = history.closing(span, deadline) {
                break end;
            }
            let now = Instant::now();
            let remaining = deadline.saturating_duration_since(now);
            if remaining.is_zero() {
                let newest = history.snapshots.iter().map(|snapshot| snapshot.taken_at).max();
                return Err(match newest {
                    Some(newest) => {
                        WindowSourceUnavailable::Stale { age: now.saturating_duration_since(newest), limit }
                    }
                    None => WindowSourceUnavailable::Missing,
                }
                .into());
            }
            history = self
                .inner
                .published
                .wait_timeout(history, remaining.min(BRACKET_WAIT_SLICE))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        };
        Ok(history.bracket(span, (start, end), limit)?)
    }

    pub(crate) fn with_current<T>(&self, apply: impl FnOnce(&WindowSnapshot) -> T) -> T {
        let _guard = self.history();
        apply(&self.inner.current.load())
    }

    fn history(&self) -> MutexGuard<'_, History> {
        self.inner.history.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn publish_with(&self, build: impl FnOnce(u64) -> WindowSnapshot) -> Arc<WindowSnapshot> {
        let mut history = self.history();
        history.serial += 1;
        let mut snapshot = build(history.serial);
        snapshot.follow(&self.inner.current.load());
        let snapshot = Arc::new(snapshot);
        history.push(Arc::clone(&snapshot));
        self.inner.current.store(Arc::clone(&snapshot));
        drop(history);
        self.inner.published.notify_all();
        snapshot
    }
}

impl Default for WindowSnapshotPublisher {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for WindowSnapshotPublisher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WindowSnapshotPublisher").field("serial", &self.load().serial).finish()
    }
}

/// The windows the user has seen and accepted, for the unknown-window shield. A window counts as
/// known only while its id, process and class still match, so a recycled id is new again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct KnownWindows {
    windows: BTreeMap<WindowId, KnownWindow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct KnownWindow {
    revealed: Option<(u64, AppPolicyMode)>,
    pid: Option<u32>,
    app_id: Option<String>,
    wm_class: Option<String>,
    wm_instance: Option<String>,
    executable: Option<String>,
    bundle_id: Option<String>,
}

impl KnownWindow {
    fn of(window: &WindowInfo) -> Self {
        Self {
            revealed: None,
            pid: window.pid,
            app_id: window.app_id.clone(),
            wm_class: window.wm_class.clone(),
            wm_instance: window.wm_instance.clone(),
            executable: window.executable.clone(),
            bundle_id: window.bundle_id.clone(),
        }
    }

    fn matches(&self, window: &WindowInfo) -> bool {
        self.pid == window.pid
            && self.app_id == window.app_id
            && self.wm_class == window.wm_class
            && self.wm_instance == window.wm_instance
            && self.executable == window.executable
            && self.bundle_id == window.bundle_id
    }
}

impl KnownWindows {
    pub fn seeded_from(snapshot: &WindowSnapshot) -> Self {
        let mut known = Self::default();
        for window in snapshot.windows() {
            known.acknowledge(window);
        }
        known
    }

    pub fn acknowledge(&mut self, window: &WindowInfo) {
        self.windows.insert(window.id, KnownWindow::of(window));
    }

    pub(crate) fn reveal(&mut self, snapshot: &WindowSnapshot, window: &WindowInfo, mode: AppPolicyMode) {
        self.forget_missing(snapshot);
        let mut known = KnownWindow::of(window);
        known.revealed = Some((snapshot.instance(window.id), mode));
        self.windows.insert(window.id, known);
    }

    fn revealed(&self, snapshot: &WindowSnapshot, window: &WindowInfo, mode: AppPolicyMode) -> bool {
        self.windows.get(&window.id).and_then(|known| known.revealed) == Some((snapshot.instance(window.id), mode))
    }

    fn known_in(&self, snapshot: &WindowSnapshot, window: &WindowInfo, mode: AppPolicyMode) -> bool {
        self.windows.get(&window.id).is_some_and(|known| match known.revealed {
            Some(_) => self.revealed(snapshot, window, mode),
            None => known.matches(window),
        })
    }

    pub fn knows(&self, window: &WindowInfo) -> bool {
        self.windows.get(&window.id).is_some_and(|known| known.matches(window))
    }

    pub fn forget_missing(&mut self, snapshot: &WindowSnapshot) {
        if !snapshot.is_failed() {
            self.windows.retain(|id, _| snapshot.window(*id).is_some());
        }
    }

    pub fn len(&self) -> usize {
        self.windows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProtectionReason {
    SelfWindow,
    DeniedApp,
    NotAllowlisted,
    ProtectedOwner,
    UnownedPopup,
    Notification,
    UnknownWindow,
    ExcludedWorkspace,
    ExcludedDisplay,
    MaskedRegion,
    OutsideLens,
}

/// Why something is protected, and the label a mask may show. The label is a rule's own label or
/// a generic default, never a window title or app id.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Protection {
    pub reason: ProtectionReason,
    pub label: String,
}

impl Protection {
    fn new(reason: ProtectionReason, label: &str) -> Self {
        Self::named(reason, label, HIDDEN_WINDOW_LABEL)
    }

    /// A window, or bare desktop, that an App Lens does not show.
    pub(crate) fn outside_lens() -> Self {
        Self::new(ProtectionReason::OutsideLens, OUTSIDE_LENS_LABEL)
    }

    fn named(reason: ProtectionReason, label: &str, default: &str) -> Self {
        let label = if label.trim().is_empty() { default } else { label };
        Self { reason, label: label.to_owned() }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProtectedRect {
    pub rect: WindowRect,
    pub window: Option<WindowId>,
    pub protection: Protection,
}

#[derive(Debug, Clone, Copy)]
pub struct ResolveContext<'a> {
    /// The instant rule scopes are judged at.
    pub now: Instant,
    /// When the pixels being masked were captured. A snapshot is stale when it was taken more than
    /// `max_snapshot_age` before them.
    pub pixels_at: Instant,
    /// The display whose region masks apply, mapped onto its bounds.
    pub display: &'a DisplayInfo,
    pub max_snapshot_age: Duration,
    pub known_windows: &'a KnownWindows,
    pub excluded_workspaces: &'a BTreeSet<String>,
    pub excluded_displays: &'a [DisplayInfo],
    /// The session's exact X11 desktop annotation overlay window, if open. Only this window id is
    /// exempt from window rules, and it never occludes other windows or confers permission on them.
    pub overlay_window: Option<WindowId>,
}

/// The protected set: rectangles in desktop coordinates from windows and region masks, the
/// spotlight boxes, the protection decided for every window in the snapshot, shown or not, the
/// windows waiting for acknowledgment, and the protected windows that moved during a capture.
/// While any spotlight is set, everything outside the boxes is protected too, and while any
/// protected window moves, everything is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProtectedSet {
    rects: Vec<ProtectedRect>,
    spotlights: Vec<WindowRect>,
    windows: BTreeMap<WindowId, Protection>,
    protected_processes: BTreeSet<Option<u32>>,
    pending: Vec<WindowId>,
    moving: Vec<WindowId>,
}

impl ProtectedSet {
    pub fn needs_window_tracking(
        policy: &PrivacyPolicy,
        excluded_workspaces: &BTreeSet<String>,
        excluded_displays: &[DisplayInfo],
        now: Instant,
    ) -> bool {
        let shields = &policy.shields;
        policy.app_policy_mode == AppPolicyMode::Allowlist
            || !policy.presets.is_empty()
            || policy.app_rules.iter().any(|rule| rule.mode == RuleMode::Deny && rule.is_active(now))
            || shields.mask_self
            || shields.mask_notifications
            || shields.mask_unknown_windows
            || !excluded_workspaces.is_empty()
            || !excluded_displays.is_empty()
    }

    /// Resolves the protected set. When the policy needs window data and the snapshot is missing,
    /// failed, identity-only or stale, it returns the reason instead, and callers fail closed.
    /// Region masks need no snapshot: an exclusion covers every pixel its edges touch, and a
    /// spotlight shows only the pixels wholly inside it.
    pub fn resolve(
        policy: &PrivacyPolicy,
        snapshot: Option<&WindowSnapshot>,
        context: &ResolveContext<'_>,
    ) -> Result<Self, WindowSourceUnavailable> {
        let mut set =
            if Self::needs_window_tracking(policy, context.excluded_workspaces, context.excluded_displays, context.now)
            {
                let snapshot = snapshot.ok_or(WindowSourceUnavailable::Missing)?;
                snapshot.check_fresh(context.pixels_at, context.max_snapshot_age)?;
                if policy.shields.mask_notifications && !snapshot.popups_known() {
                    return Err(WindowSourceUnavailable::NotificationsUntracked);
                }
                Resolver::new(policy, snapshot, context).resolve()
            } else {
                Self::default()
            };
        for region in policy.regions.iter().filter(|region| region.applies_to(context.display, context.now)) {
            let rect = region.rect.on(context.display);
            match region.kind {
                RegionKind::Exclude => set.rects.push(ProtectedRect {
                    rect: WindowRect::covering(rect),
                    window: None,
                    protection: Protection::named(ProtectionReason::MaskedRegion, &region.label, MASKED_REGION_LABEL),
                }),
                RegionKind::Spotlight => set.spotlights.push(WindowRect::inside(rect)),
            }
        }
        Ok(set)
    }

    /// Resolves every snapshot of a capture bracket and returns the union of what they protect, so
    /// a window that appeared or vanished while the pixels were captured stays masked. A protected
    /// window shown at different bounds across the bracket moved meanwhile, and `moving` names it.
    /// Spotlights come from region masks alone, so every snapshot gives the same boxes.
    pub fn resolve_bracket(
        policy: &PrivacyPolicy,
        snapshots: &[Arc<WindowSnapshot>],
        context: &ResolveContext<'_>,
    ) -> Result<Self, WindowSourceUnavailable> {
        let tracking =
            Self::needs_window_tracking(policy, context.excluded_workspaces, context.excluded_displays, context.now);
        let Some((newest, earlier)) = snapshots.split_last().filter(|_| tracking) else {
            return Self::resolve(policy, snapshots.last().map(Arc::as_ref), context);
        };
        let mut union = Self::resolve(policy, Some(newest), context)?;
        let mut rects: HashSet<ProtectedRect> = union.rects.iter().cloned().collect();
        let mut resolved = newest;
        for snapshot in earlier.iter().rev() {
            if snapshot.shows_the_same_windows(resolved) {
                snapshot.check_fresh(context.pixels_at, context.max_snapshot_age)?;
                continue;
            }
            resolved = snapshot;
            let set = Self::resolve(policy, Some(snapshot), context)?;
            union.rects.extend(set.rects.into_iter().filter(|rect| rects.insert(rect.clone())));
            union.protected_processes.extend(set.protected_processes);
            for (id, protection) in set.windows {
                union.windows.entry(id).or_insert(protection);
            }
            for id in set.pending {
                if !union.pending.contains(&id) {
                    union.pending.push(id);
                }
            }
        }
        union.moving = union
            .windows
            .keys()
            .copied()
            .filter(|&id| {
                let mut bounds = snapshots
                    .iter()
                    .filter_map(|snapshot| snapshot.window(id))
                    .filter(|window| window.is_shown())
                    .map(|window| window.bounds);
                bounds.next().is_some_and(|first| bounds.any(|other| other != first))
            })
            .collect();
        Ok(union)
    }

    pub(crate) fn protected_processes(&self) -> &BTreeSet<Option<u32>> {
        &self.protected_processes
    }

    pub(crate) fn add_redactions(&mut self, rects: &[crate::privacy::a11y::Redaction]) {
        self.rects.extend(rects.iter().map(|&(rect, label)| ProtectedRect {
            rect,
            window: None,
            protection: Protection::new(ProtectionReason::MaskedRegion, label),
        }));
    }

    pub fn rects(&self) -> &[ProtectedRect] {
        &self.rects
    }

    /// Narrows the set to what an App Lens on desktop `area` shows: `rects` are the windows it
    /// masks, `visible` the boxes it shows when it shows only some windows, and `moving` the
    /// windows it shows that moved during the capture. A spotlight already set keeps only its
    /// overlap with `visible`, and with no box left the whole lens is masked.
    pub(crate) fn confine(
        &mut self,
        area: WindowRect,
        rects: Vec<ProtectedRect>,
        visible: Option<Vec<WindowRect>>,
        moving: Vec<WindowId>,
    ) {
        self.rects.extend(rects);
        for id in moving {
            if !self.moving.contains(&id) {
                self.moving.push(id);
            }
        }
        let Some(visible) = visible else { return };
        let visible: Vec<WindowRect> = if self.spotlights.is_empty() {
            visible
        } else {
            self.spotlights
                .iter()
                .flat_map(|spot| visible.iter().filter_map(|shown| spot.intersection(shown)))
                .collect()
        };
        if visible.is_empty() {
            self.spotlights.clear();
            self.rects.push(ProtectedRect { rect: area, window: None, protection: Protection::outside_lens() });
        } else {
            self.spotlights = visible;
        }
    }

    /// The boxes a spotlight shows. When there are any, every point outside them is protected.
    pub fn spotlights(&self) -> &[WindowRect] {
        &self.spotlights
    }

    pub fn window(&self, id: WindowId) -> Option<&Protection> {
        self.windows.get(&id)
    }

    pub fn pending(&self) -> &[WindowId] {
        &self.pending
    }

    /// The protected windows shown at different bounds across the snapshots resolved together.
    pub fn moving(&self) -> &[WindowId] {
        &self.moving
    }

    pub fn rect_at(&self, x: i32, y: i32) -> Option<&ProtectedRect> {
        self.rects.iter().find(|protected| protected.rect.contains(x, y))
    }

    /// Whether the point lies in a protected rectangle or outside every spotlight box, or a
    /// protected window is moving.
    pub fn protects(&self, x: i32, y: i32) -> bool {
        !self.moving.is_empty()
            || self.rect_at(x, y).is_some()
            || (!self.spotlights.is_empty() && !self.spotlights.iter().any(|spotlight| spotlight.contains(x, y)))
    }

    pub fn is_empty(&self) -> bool {
        self.rects.is_empty() && self.spotlights.is_empty() && self.windows.is_empty()
    }
}

struct Resolver<'a> {
    policy: &'a PrivacyPolicy,
    snapshot: &'a WindowSnapshot,
    context: &'a ResolveContext<'a>,
    own: Vec<Option<Protection>>,
    owners: Vec<Vec<usize>>,
    pid_protect_owners: Vec<Vec<usize>>,
    owner_known: Vec<bool>,
}

impl<'a> Resolver<'a> {
    fn new(policy: &'a PrivacyPolicy, snapshot: &'a WindowSnapshot, context: &'a ResolveContext<'a>) -> Self {
        let windows = snapshot.windows();
        let is_overlay = |id: WindowId| context.overlay_window == Some(id);
        let positions: BTreeMap<WindowId, usize> =
            windows.iter().enumerate().map(|(index, window)| (window.id, index)).collect();
        let mut by_pid: BTreeMap<u32, Vec<usize>> = BTreeMap::new();
        for (index, window) in windows.iter().enumerate() {
            if !is_overlay(window.id)
                && let Some(pid) = window.pid
            {
                by_pid.entry(pid).or_default().push(index);
            }
        }
        let direct_owners: Vec<Vec<usize>> = windows
            .iter()
            .enumerate()
            .map(|(index, window)| {
                if is_overlay(window.id) {
                    return Vec::new();
                }
                let transient =
                    window.transient_for.filter(|&id| !is_overlay(id)).and_then(|id| positions.get(&id).copied());
                let siblings = window.pid.filter(|_| window.is_popup()).and_then(|pid| by_pid.get(&pid));
                transient
                    .into_iter()
                    .chain(siblings.into_iter().flatten().copied())
                    .filter(|&owner| owner != index)
                    .collect()
            })
            .collect();
        let direct_pid_protect: Vec<Vec<usize>> = windows
            .iter()
            .enumerate()
            .map(|(index, window)| {
                if is_overlay(window.id) {
                    return Vec::new();
                }
                let siblings = window.pid.filter(|_| window.inherit_pid_protection).and_then(|pid| by_pid.get(&pid));
                direct_owners[index]
                    .iter()
                    .copied()
                    .chain(siblings.into_iter().flatten().copied())
                    .filter(|&owner| owner != index)
                    .collect()
            })
            .collect();
        let owner_known = windows
            .iter()
            .zip(&direct_owners)
            .map(|(window, owners)| {
                if is_overlay(window.id) {
                    return false;
                }
                let transient = window.transient_for.is_some_and(|id| {
                    !is_overlay(id) && positions.get(&id).is_some_and(|&o| windows[o].id != window.id)
                });
                transient || owners.iter().any(|&owner| !windows[owner].is_popup())
            })
            .collect();
        let owners = (0..windows.len()).map(|index| Self::closure(index, &direct_owners)).collect();
        let pid_protect_owners = (0..windows.len()).map(|index| Self::closure(index, &direct_pid_protect)).collect();
        let own = windows.iter().map(|window| Self::own_protection(policy, context, snapshot, window)).collect();
        Self { policy, snapshot, context, own, owners, pid_protect_owners, owner_known }
    }

    fn is_overlay(&self, id: WindowId) -> bool {
        self.context.overlay_window == Some(id)
    }

    fn closure(index: usize, direct_owners: &[Vec<usize>]) -> Vec<usize> {
        let mut seen = vec![false; direct_owners.len()];
        seen[index] = true;
        let mut queue = direct_owners[index].clone();
        let mut closure = Vec::new();
        while let Some(owner) = queue.pop() {
            if !std::mem::replace(&mut seen[owner], true) {
                closure.push(owner);
                queue.extend(&direct_owners[owner]);
            }
        }
        closure
    }

    fn own_protection(
        policy: &PrivacyPolicy,
        context: &ResolveContext<'_>,
        snapshot: &WindowSnapshot,
        window: &WindowInfo,
    ) -> Option<Protection> {
        if context.overlay_window == Some(window.id) {
            return None;
        }
        let shields = &policy.shields;
        if window.is_self && shields.mask_self {
            return Some(Protection::new(ProtectionReason::SelfWindow, SELF_LABEL));
        }
        let decision = policy.app_decision(&window.identity(), context.now);
        if let AppDecision::Denied(matched) = decision {
            return Some(Protection::new(ProtectionReason::DeniedApp, matched.label()));
        }
        if window.is_auth_prompt && policy.presets.contains(&SensitiveAppPreset::AuthPrompts) {
            return Some(Protection::new(ProtectionReason::DeniedApp, SensitiveAppPreset::AuthPrompts.label()));
        }
        if window.workspace.as_ref().is_some_and(|workspace| context.excluded_workspaces.contains(workspace)) {
            return Some(Protection::new(ProtectionReason::ExcludedWorkspace, HIDDEN_WORKSPACE_LABEL));
        }
        if Self::on_excluded_display(context, window) {
            return Some(Protection::new(ProtectionReason::ExcludedDisplay, HIDDEN_DISPLAY_LABEL));
        }
        if window.is_notification && shields.mask_notifications {
            return Some(Protection::new(ProtectionReason::Notification, NOTIFICATION_LABEL));
        }
        (decision == AppDecision::NotAllowlisted
            && !(shields.mask_unknown_windows
                && context.known_windows.revealed(snapshot, window, policy.app_policy_mode)))
        .then(|| Protection::new(ProtectionReason::NotAllowlisted, HIDDEN_WINDOW_LABEL))
    }

    fn on_excluded_display(context: &ResolveContext<'_>, window: &WindowInfo) -> bool {
        context.excluded_displays.iter().any(|display| match window.display {
            Some(id) => id == display.id,
            None => window.bounds.intersection_area(&WindowRect::from(display)) > 0,
        })
    }

    fn resolve(self) -> ProtectedSet {
        let windows = self.snapshot.windows();
        let mut decided: Vec<Option<Protection>> =
            (0..windows.len()).map(|index| self.owned_protection(index)).collect();
        let unknown: Vec<bool> = windows
            .iter()
            .enumerate()
            .map(|(index, window)| {
                !self.is_overlay(window.id)
                    && self.policy.shields.mask_unknown_windows
                    && !self.context.known_windows.known_in(self.snapshot, window, self.policy.app_policy_mode)
                    && !self.allow_rule_covers(index)
            })
            .collect();
        for (protection, &new) in decided.iter_mut().zip(&unknown) {
            if protection.is_none() && new {
                *protection = Some(Protection::new(ProtectionReason::UnknownWindow, NEW_WINDOW_LABEL));
            }
        }
        self.inherit(&mut decided, ProtectionReason::UnknownWindow, NEW_WINDOW_LABEL);
        let focused_protected = match self.snapshot.focused() {
            Ok(focused) => focused
                .and_then(|focused| windows.iter().position(|window| window.id == focused.id))
                .is_some_and(|index| decided[index].is_some()),
            Err(_) => decided.iter().any(Option::is_some),
        };
        let shown_protected =
            windows.iter().zip(&decided).any(|(window, protection)| window.is_shown() && protection.is_some());
        if focused_protected || shown_protected {
            for (index, window) in windows.iter().enumerate() {
                if !self.is_overlay(window.id)
                    && decided[index].is_none()
                    && window.is_popup()
                    && !self.owner_known[index]
                {
                    decided[index] = Some(Protection::new(ProtectionReason::UnownedPopup, HIDDEN_WINDOW_LABEL));
                }
            }
            self.inherit(&mut decided, ProtectionReason::UnownedPopup, HIDDEN_WINDOW_LABEL);
        }
        let mut set = ProtectedSet::default();
        let mut exposed = Vec::new();
        for (index, (window, protection)) in windows.iter().zip(decided).enumerate() {
            let Some(protection) = protection else { continue };
            if unknown[index] && !self.firmly_held(index) {
                set.pending.push(window.id);
            }
            if window.is_shown() {
                for rect in self.visible_pieces(index, window.bounds) {
                    set.rects.push(ProtectedRect { rect, window: Some(window.id), protection: protection.clone() });
                }
                if protection.reason != ProtectionReason::SelfWindow {
                    exposed.push((window.bounds, protection.label.clone()));
                }
            }
            set.protected_processes.insert(window.pid);
            set.windows.insert(window.id, protection);
        }
        if !self.snapshot.popups_known() {
            self.cover_outputs(&mut set, &exposed);
        }
        for workspace in self.snapshot.shown_workspaces() {
            if self.context.excluded_workspaces.contains(&workspace.name) && !workspace.bounds.is_empty() {
                let protection = Protection::new(ProtectionReason::ExcludedWorkspace, HIDDEN_WORKSPACE_LABEL);
                set.rects.push(ProtectedRect { rect: workspace.bounds, window: None, protection });
            }
        }
        for display in self.context.excluded_displays {
            let rect = WindowRect::from(display);
            if !rect.is_empty() {
                let protection = Protection::new(ProtectionReason::ExcludedDisplay, HIDDEN_DISPLAY_LABEL);
                set.rects.push(ProtectedRect { rect, window: None, protection });
            }
        }
        set
    }

    /// Without popups in the reading, a shown protected window's menus and tooltips can appear
    /// anywhere on its output, so every shown workspace it touches is protected, or the bound
    /// display when it touches none. opendyv's own windows open no popups.
    fn cover_outputs(&self, set: &mut ProtectedSet, exposed: &[(WindowRect, String)]) {
        for (bounds, label) in exposed {
            let mut outputs: Vec<WindowRect> = self
                .snapshot
                .shown_workspaces()
                .iter()
                .map(|workspace| workspace.bounds)
                .filter(|output| output.intersection_area(bounds) > 0)
                .collect();
            if outputs.is_empty() {
                outputs.push(WindowRect::from(self.context.display));
            }
            for rect in outputs {
                let covered = set.rects.iter().any(|protected| {
                    protected.window.is_none()
                        && protected.rect == rect
                        && protected.protection.reason == ProtectionReason::UnownedPopup
                });
                if !covered && !rect.is_empty() {
                    let protection = Protection::new(ProtectionReason::UnownedPopup, label);
                    set.rects.push(ProtectedRect { rect, window: None, protection });
                }
            }
        }
    }

    fn inherit(&self, decided: &mut [Option<Protection>], reason: ProtectionReason, label: &str) {
        let sources: Vec<bool> =
            decided.iter().map(|protection| protection.as_ref().is_some_and(|p| p.reason == reason)).collect();
        for (index, protection) in decided.iter_mut().enumerate() {
            let inherited = self.owners[index].iter().any(|&owner| sources[owner])
                || (reason == ProtectionReason::UnknownWindow
                    && self.pid_protect_owners[index].iter().any(|&owner| sources[owner]));
            if protection.is_none() && inherited {
                *protection = Some(Protection::new(ProtectionReason::ProtectedOwner, label));
            }
        }
    }

    fn owned_protection(&self, index: usize) -> Option<Protection> {
        if let Some(protection) = self.firm(index) {
            return Some(protection.clone());
        }
        if let Some(owner) = self.owners[index].iter().copied().find(|&owner| self.masked_on_its_own(owner)) {
            let label = self.firm(owner).map_or(HIDDEN_WINDOW_LABEL, |protection| protection.label.as_str());
            return Some(Protection::new(ProtectionReason::ProtectedOwner, label));
        }
        if let Some(owner) = self.pid_protect_owners[index].iter().copied().find(|&owner| self.firm(owner).is_some()) {
            let label = self.firm(owner).map_or(HIDDEN_WINDOW_LABEL, |protection| protection.label.as_str());
            return Some(Protection::new(ProtectionReason::ProtectedOwner, label));
        }
        (self.not_allowlisted(index) && !self.reaches_allowed(index)).then(|| self.own[index].clone()).flatten()
    }

    fn firm(&self, index: usize) -> Option<&Protection> {
        self.own[index].as_ref().filter(|protection| protection.reason != ProtectionReason::NotAllowlisted)
    }

    fn firmly_held(&self, index: usize) -> bool {
        std::iter::once(index)
            .chain(self.owners[index].iter().copied())
            .chain(self.pid_protect_owners[index].iter().copied())
            .any(|candidate| self.firm(candidate).is_some())
    }

    fn not_allowlisted(&self, index: usize) -> bool {
        self.own[index].as_ref().is_some_and(|protection| protection.reason == ProtectionReason::NotAllowlisted)
    }

    fn reaches_allowed(&self, index: usize) -> bool {
        self.owners[index].iter().any(|&owner| self.own[owner].is_none())
    }

    fn masked_on_its_own(&self, index: usize) -> bool {
        self.firm(index).is_some() || (self.not_allowlisted(index) && !self.reaches_allowed(index))
    }

    fn allow_rule_covers(&self, index: usize) -> bool {
        let windows = self.snapshot.windows();
        std::iter::once(index).chain(self.owners[index].iter().copied()).any(|candidate| {
            let identity = windows[candidate].identity();
            self.policy.app_rules.iter().any(|rule| {
                rule.mode == RuleMode::Allow && rule.is_active(self.context.now) && rule.matcher.matches(&identity)
            })
        })
    }

    fn visible_pieces(&self, index: usize, bounds: WindowRect) -> Vec<WindowRect> {
        let above = self.snapshot.windows()[..index]
            .iter()
            .filter(|window| window.is_shown() && window.is_opaque && !self.is_overlay(window.id));
        bounds.uncovered(above.map(|window| &window.bounds))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::privacy::{AppMatch, AppRule, AutoShieldConfig, NormalizedRect, RegionMask, RuleScope};

    const LIMIT: Duration = Duration::from_millis(250);

    fn window(id: u64, z_index: u32, bounds: WindowRect) -> WindowInfo {
        WindowInfo { id: WindowId(id), z_index, bounds, is_visible: true, ..WindowInfo::default() }
    }

    fn app(id: u64, z_index: u32, bounds: WindowRect, app_id: &str) -> WindowInfo {
        WindowInfo { app_id: Some(app_id.into()), pid: Some(1000 + id as u32), ..window(id, z_index, bounds) }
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

    fn snapshot(windows: Vec<WindowInfo>) -> WindowSnapshot {
        WindowSnapshot::new(1, query(windows)).unwrap()
    }

    fn deny(label: &str, app_id: &str) -> AppRule {
        let matcher = AppMatch { app_id: Some(app_id.into()), ..AppMatch::default() };
        AppRule {
            enabled: true,
            id: format!("deny-{app_id}"),
            label: label.into(),
            mode: RuleMode::Deny,
            matcher,
            scope: RuleScope::Session,
        }
    }

    fn allow(app_id: &str) -> AppRule {
        let matcher = AppMatch { app_id: Some(app_id.into()), ..AppMatch::default() };
        AppRule {
            enabled: true,
            id: format!("allow-{app_id}"),
            label: app_id.into(),
            mode: RuleMode::Allow,
            matcher,
            scope: RuleScope::Session,
        }
    }

    fn policy_with(rules: Vec<AppRule>, shields: AutoShieldConfig) -> PrivacyPolicy {
        PrivacyPolicy { app_rules: rules, shields, ..PrivacyPolicy::default() }
    }

    fn resolve_with(
        policy: &PrivacyPolicy,
        snapshot: &WindowSnapshot,
        known: &KnownWindows,
        excluded: &BTreeSet<String>,
    ) -> ProtectedSet {
        let context = ResolveContext {
            now: Instant::now(),
            pixels_at: Instant::now(),
            display: &display(1, 0),
            max_snapshot_age: LIMIT,
            known_windows: known,
            excluded_workspaces: excluded,
            excluded_displays: &[],
            overlay_window: None,
        };
        ProtectedSet::resolve(policy, Some(snapshot), &context).unwrap()
    }

    fn resolve(policy: &PrivacyPolicy, snapshot: &WindowSnapshot) -> ProtectedSet {
        resolve_with(policy, snapshot, &KnownWindows::seeded_from(snapshot), &BTreeSet::new())
    }

    #[test]
    fn password_rects_use_the_maskers_redaction_label_and_cover_input() {
        let mut set = ProtectedSet::default();
        set.add_redactions(&[(WindowRect::new(-5, 3, 100, 36), "Password")]);
        assert_eq!(set.rects()[0].protection.label, "Password");
        assert!(set.protects(20, 10));
        assert!(!set.protects(95, 10));
    }

    fn display(id: u32, x: i32) -> DisplayInfo {
        DisplayInfo {
            id,
            name: format!("OUT-{id}"),
            x,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: id == 1,
        }
    }

    fn reasons(set: &ProtectedSet) -> Vec<(u64, ProtectionReason)> {
        set.windows.iter().map(|(id, protection)| (id.0, protection.reason)).collect()
    }

    #[test]
    fn capability_serializes_with_its_reason() {
        let probe = WindowTrackingProbe {
            capability: WindowTrackingCapability::Unavailable { reason: "no session".into() },
            source: None,
            limits: Vec::new(),
        };
        assert_eq!(
            serde_json::to_value(probe).unwrap(),
            serde_json::json!({"capability": "unavailable", "reason": "no session"})
        );
        let probe = WindowTrackingProbe {
            capability: WindowTrackingCapability::Full,
            source: Some(WindowSource::Sway),
            limits: vec!["no notifications".into()],
        };
        assert_eq!(
            serde_json::to_value(probe).unwrap(),
            serde_json::json!({"capability": "full", "source": "sway", "limits": ["no notifications"]})
        );
        assert_eq!(
            serde_json::to_value(WindowTrackingCapability::IdentityOnly).unwrap()["capability"],
            "identity_only"
        );
    }

    fn without_popups(windows: Vec<WindowInfo>, outputs: &[(&str, WindowRect)]) -> WindowSnapshot {
        let shown_workspaces =
            outputs.iter().map(|&(name, bounds)| ShownWorkspace { name: name.into(), bounds }).collect();
        WindowSnapshot::new(1, WindowQuery { popups_known: false, shown_workspaces, ..query(windows) }).unwrap()
    }

    fn output_masks(set: &ProtectedSet) -> Vec<(WindowRect, ProtectionReason, String)> {
        set.rects()
            .iter()
            .filter(|protected| protected.window.is_none())
            .map(|protected| (protected.rect, protected.protection.reason, protected.protection.label.clone()))
            .collect()
    }

    #[test]
    fn untracked_popups_make_a_shown_protected_window_cover_its_outputs() {
        let left = WindowRect::new(0, 0, 1920, 1080);
        let right = WindowRect::new(1920, 0, 1920, 1080);
        let outputs = [("1", left), ("2", right)];
        let policy = policy_with(vec![deny("Vault", "vault")], AutoShieldConfig::default());

        let vault = app(1, 0, WindowRect::new(100, 100, 400, 300), "vault");
        let editor = app(2, 1, WindowRect::new(2000, 100, 400, 300), "editor");
        let set = resolve(&policy, &without_popups(vec![vault.clone(), editor.clone()], &outputs));
        assert_eq!(output_masks(&set), [(left, ProtectionReason::UnownedPopup, "Vault".to_owned())]);
        assert_eq!(set.window(WindowId(1)).unwrap().reason, ProtectionReason::DeniedApp);
        assert!(set.protects(1000, 900) && !set.protects(2500, 900));

        let straddling = app(1, 0, WindowRect::new(1800, 100, 400, 300), "vault");
        let set = resolve(&policy, &without_popups(vec![straddling, editor.clone()], &outputs));
        let covered: Vec<_> = output_masks(&set).into_iter().map(|(rect, _, _)| rect).collect();
        assert_eq!(covered, [left, right]);

        let hidden = WindowInfo { is_visible: false, ..vault.clone() };
        let set = resolve(&policy, &without_popups(vec![hidden, editor.clone()], &outputs));
        assert!(output_masks(&set).is_empty() && set.window(WindowId(1)).is_some());

        let set = resolve(&policy, &without_popups(vec![vault.clone(), editor.clone()], &[]));
        assert_eq!(
            output_masks(&set),
            [(WindowRect::from(&display(1, 0)), ProtectionReason::UnownedPopup, "Vault".to_owned())]
        );

        let tracked = WindowSnapshot::new(
            1,
            WindowQuery {
                shown_workspaces: vec![ShownWorkspace { name: "1".into(), bounds: left }],
                ..query(vec![vault, editor])
            },
        )
        .unwrap();
        assert!(output_masks(&resolve(&policy, &tracked)).is_empty());
    }

    #[test]
    fn untracked_popups_leave_opendyvs_own_windows_to_their_bounds() {
        let shields = AutoShieldConfig { mask_self: true, ..AutoShieldConfig::default() };
        let policy = policy_with(Vec::new(), shields);
        let own = WindowInfo { is_self: true, ..app(1, 0, WindowRect::new(100, 100, 400, 300), "opendyv") };
        let set = resolve(&policy, &without_popups(vec![own], &[("1", WindowRect::new(0, 0, 1920, 1080))]));
        assert_eq!(set.window(WindowId(1)).unwrap().reason, ProtectionReason::SelfWindow);
        assert!(output_masks(&set).is_empty());
        assert!(set.protects(150, 150) && !set.protects(900, 900));
    }

    #[test]
    fn the_notification_shield_refuses_a_reading_without_popups() {
        let shields = AutoShieldConfig { mask_notifications: true, ..AutoShieldConfig::default() };
        let policy = policy_with(Vec::new(), shields);
        let editor = app(1, 0, WindowRect::new(0, 0, 400, 300), "editor");
        let untracked = without_popups(vec![editor.clone()], &[]);
        let known = KnownWindows::seeded_from(&untracked);
        let now = Instant::now();
        let context = ResolveContext {
            now,
            pixels_at: now,
            display: &display(1, 0),
            max_snapshot_age: LIMIT,
            known_windows: &known,
            excluded_workspaces: &BTreeSet::new(),
            excluded_displays: &[],
            overlay_window: None,
        };
        assert_eq!(
            ProtectedSet::resolve(&policy, Some(&untracked), &context),
            Err(WindowSourceUnavailable::NotificationsUntracked)
        );
        assert!(ProtectedSet::resolve(&policy, Some(&snapshot(vec![editor])), &context).is_ok());
        let quiet = policy_with(Vec::new(), AutoShieldConfig::default());
        assert!(ProtectedSet::resolve(&quiet, Some(&untracked), &context).is_ok());
    }

    #[test]
    fn window_at_returns_the_topmost_shown_window_containing_the_point() {
        let minimized = WindowInfo { is_minimized: true, ..window(1, 0, WindowRect::new(0, 0, 400, 400)) };
        let hidden = WindowInfo { is_visible: false, ..window(2, 1, WindowRect::new(0, 0, 400, 400)) };
        let top = window(3, 2, WindowRect::new(100, 100, 100, 100));
        let bottom = window(4, 3, WindowRect::new(0, 0, 300, 300));
        let snapshot = snapshot(vec![bottom, hidden, top, minimized]);

        assert_eq!(snapshot.windows().iter().map(|window| window.id.0).collect::<Vec<_>>(), [1, 2, 3, 4]);
        assert_eq!(snapshot.window_at(150, 150).unwrap().map(|window| window.id.0), Some(3));
        assert_eq!(snapshot.window_at(199, 199).unwrap().map(|window| window.id.0), Some(3));
        assert_eq!(snapshot.window_at(200, 200).unwrap().map(|window| window.id.0), Some(4));
        assert_eq!(snapshot.window_at(50, 50).unwrap().map(|window| window.id.0), Some(4));
        assert_eq!(snapshot.window_at(300, 300).unwrap(), None);
        assert_eq!(snapshot.window_at(-1, 0).unwrap(), None);
    }

    #[test]
    fn window_at_refuses_to_answer_without_window_positions() {
        let failed = WindowSnapshot::failed(7, Instant::now(), "tree query timed out");
        assert_eq!(failed.window_at(0, 0), Err(WindowSourceUnavailable::Failed("tree query timed out".into())));
        assert!(failed.windows().is_empty());
        assert!(failed.is_failed());

        let identity_only = WindowQuery {
            capability: WindowTrackingCapability::IdentityOnly,
            ..query(vec![
                window(1, 0, WindowRect::default()),
                WindowInfo { is_focused: true, ..window(2, 0, WindowRect::default()) },
            ])
        };
        let snapshot = WindowSnapshot::new(1, identity_only).unwrap();
        assert_eq!(snapshot.window_at(10, 10), Err(WindowSourceUnavailable::IdentityOnly));
        assert_eq!(snapshot.focused().unwrap().map(|window| window.id.0), Some(2));
    }

    #[test]
    fn snapshots_reject_ambiguous_readings() {
        let rect = WindowRect::new(0, 0, 10, 10);
        assert_eq!(
            WindowSnapshot::new(1, query(vec![window(1, 0, rect), window(2, 0, rect)])),
            Err(SnapshotError::DuplicateStacking(0))
        );
        assert_eq!(
            WindowSnapshot::new(1, query(vec![window(1, 0, rect), window(1, 1, rect)])),
            Err(SnapshotError::DuplicateWindow(WindowId(1)))
        );
        let focused = |id, z| WindowInfo { is_focused: true, ..window(id, z, rect) };
        assert_eq!(
            WindowSnapshot::new(1, query(vec![focused(1, 0), focused(2, 1)])),
            Err(SnapshotError::MultipleFocused)
        );
        let unavailable =
            WindowQuery { capability: WindowTrackingCapability::Unavailable { reason: "x".into() }, ..query(vec![]) };
        assert_eq!(WindowSnapshot::new(1, unavailable), Err(SnapshotError::Unavailable));

        let untracked = WindowQuery { focus_known: false, ..query(vec![window(1, 0, rect), focused(2, 1)]) };
        assert_eq!(WindowSnapshot::new(1, untracked), Err(SnapshotError::FocusWithoutTracking));

        let snapshot = snapshot(vec![window(1, 0, rect), focused(2, 1)]);
        assert_eq!(snapshot.focused().unwrap().map(|window| window.id.0), Some(2));
        let unfocused = WindowSnapshot::new(1, query(vec![window(1, 0, rect)])).unwrap();
        assert_eq!(unfocused.focused(), Ok(None));
        let unknown = WindowSnapshot::new(1, WindowQuery { focus_known: false, ..query(vec![window(1, 0, rect)]) });
        assert_eq!(unknown.unwrap().focused(), Err(WindowSourceUnavailable::FocusUnknown));
        assert_eq!(
            WindowSnapshot::failed(2, Instant::now(), "lost").focused(),
            Err(WindowSourceUnavailable::FocusUnknown)
        );
    }

    #[test]
    fn frame_extents_grow_the_client_rect_on_every_side() {
        let client = WindowRect::new(100, 50, 640, 480);
        let extents = FrameExtents { left: 2, right: 3, top: 28, bottom: 4 };
        let outer = client.with_frame_extents(extents);
        assert_eq!(outer, WindowRect::new(98, 22, 645, 512));
        assert!(outer.contains(98, 22));
        assert!(!client.contains(98, 22));
        assert!(outer.contains(742, 533));
        assert!(!outer.contains(743, 534));

        let edge = WindowRect::new(i32::MIN + 1, 0, u32::MAX, 10).with_frame_extents(FrameExtents {
            left: 10,
            right: 10,
            ..FrameExtents::default()
        });
        assert_eq!(edge.x, i32::MIN);
        assert_eq!(edge.width, u32::MAX);
    }

    #[test]
    fn best_display_picks_the_largest_overlap() {
        let displays = [display(1, 0), display(2, 1920)];
        assert_eq!(WindowRect::new(1800, 100, 400, 300).best_display(&displays), Some(2));
        assert_eq!(WindowRect::new(1700, 100, 400, 300).best_display(&displays), Some(1));
        assert_eq!(WindowRect::new(5000, 0, 10, 10).best_display(&displays), None);
    }

    #[test]
    fn mask_self_hides_only_opendyv_windows() {
        let own = WindowInfo {
            pid: Some(std::process::id()),
            is_self: is_own_process(Some(std::process::id())),
            ..window(1, 0, WindowRect::new(0, 0, 300, 200))
        };
        let other = app(2, 1, WindowRect::new(400, 0, 300, 200), "org.example.Editor");
        assert!(own.is_self);
        assert!(!is_own_process(other.pid));
        assert!(!is_own_process(None));
        let snapshot = snapshot(vec![own, other]);

        let off = resolve(&PrivacyPolicy::default(), &snapshot);
        assert!(off.is_empty());

        let shields = AutoShieldConfig { mask_self: true, ..AutoShieldConfig::default() };
        let on = resolve(&policy_with(vec![], shields), &snapshot);
        assert_eq!(reasons(&on), [(1, ProtectionReason::SelfWindow)]);
        assert_eq!(on.rects().len(), 1);
        assert_eq!(on.rects()[0].rect, WindowRect::new(0, 0, 300, 200));
        assert_eq!(on.rects()[0].protection.label, "opendyv");
        assert!(on.rect_at(10, 10).is_some());
        assert!(on.rect_at(450, 10).is_none());
    }

    #[test]
    fn disabled_allow_rules_do_not_reveal_unknown_windows() {
        let editor = app(1, 1, WindowRect::new(0, 0, 800, 600), "org.example.Editor");
        let shields = AutoShieldConfig { mask_unknown_windows: true, ..AutoShieldConfig::default() };
        let disabled = AppRule { enabled: false, ..allow("org.example.Editor") };
        let policy = policy_with(vec![disabled], shields);
        let masked = resolve_with(&policy, &snapshot(vec![editor]), &KnownWindows::default(), &BTreeSet::new());
        assert_eq!(masked.pending(), [WindowId(1)]);
    }

    #[test]
    fn window_lifetimes_outlast_moves_but_not_recycled_ids() {
        let windows = WindowSnapshotPublisher::new();
        let editor = app(1, 0, WindowRect::new(10, 10, 80, 80), "org.example.Editor");
        let publish = |lifetime, x, title: &str| {
            windows
                .publish_query(query(vec![WindowInfo {
                    lifetime,
                    title: Some(title.into()),
                    bounds: WindowRect::new(x, 10, 80, 80),
                    ..editor.clone()
                }]))
                .instance(editor.id)
        };
        let first = publish(Some(1), 10, "First");
        assert_eq!(publish(Some(1), 20, "Renamed"), first);
        assert_ne!(publish(Some(2), 20, "Renamed"), first);
        assert_ne!(publish(None, 10, "First"), publish(None, 20, "Replacement"));
    }

    #[test]
    fn pending_choices_recheck_the_live_window_and_leave_closed_or_stale_targets_masked() {
        use crate::{PrivacyMaskProvider, PrivacyPolicyHandle, PrivacyProfile};
        let display = display(1, 0);
        let windows = WindowSnapshotPublisher::new();
        let shields = AutoShieldConfig { mask_unknown_windows: true, ..Default::default() };
        let policy = PrivacyPolicy { shields, app_policy_mode: AppPolicyMode::Allowlist, ..Default::default() };
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
        let provider = PrivacyMaskProvider::new(handle.clone()).with_windows(windows.clone());
        let editor = app(1, 0, WindowRect::new(10, 10, 80, 80), "org.example.Editor");
        let publish = || windows.publish_query(query(vec![editor.clone()]));
        let masked = || {
            resolve_with(
                handle.load().policy(),
                &windows.load(),
                &provider.window_scope().known_windows,
                &BTreeSet::new(),
            )
            .protects(20, 20)
        };
        publish();
        let old = provider.pending_windows(&display, 1).pop().unwrap();
        let decide = |choice| provider.decide_pending(&display, 1, &old, choice).unwrap();
        assert!(masked());
        windows.publish_query(WindowQuery {
            taken_at: Instant::now() - Duration::from_secs(5),
            ..query(vec![editor.clone()])
        });
        assert!(!decide(None));
        windows.publish_query(query(vec![]));
        assert!(!decide(Some(RuleMode::Allow)));
        publish();
        assert!(!decide(Some(RuleMode::Deny)));
        assert!(handle.load().policy().app_rules.is_empty());
        assert!(masked());
        let new = provider.pending_windows(&display, 1).pop().unwrap();
        publish();
        assert!(provider.decide_pending(&display, 1, &new, None).unwrap());
        assert!(!masked());
        windows.publish_failure(Instant::now(), "tracker stopped");
        publish();
        assert!(masked());
        let next = provider.pending_windows(&display, 1).pop().unwrap();
        assert!(provider.decide_pending(&display, 1, &next, Some(RuleMode::Deny)).unwrap());
        assert!(masked());
        assert!(provider.pending_windows(&display, 1).is_empty());
    }

    #[test]
    fn unknown_windows_stay_masked_until_acknowledged() {
        let editor = app(1, 1, WindowRect::new(0, 0, 800, 600), "org.example.Editor");
        let shields = AutoShieldConfig { mask_unknown_windows: true, ..AutoShieldConfig::default() };
        let policy = policy_with(vec![allow("org.example.Trusted")], shields);
        let mut known = KnownWindows::seeded_from(&snapshot(vec![editor.clone()]));
        assert_eq!(known.len(), 1);

        let popup = WindowInfo {
            is_override_redirect: true,
            window_type: WindowType::PopupMenu,
            ..app(2, 0, WindowRect::new(50, 50, 120, 200), "org.example.Editor")
        };
        let trusted = app(3, 2, WindowRect::new(900, 0, 200, 200), "org.example.Trusted");
        let excluded = BTreeSet::new();
        let after = snapshot(vec![editor.clone(), popup.clone(), trusted]);

        let masked = resolve_with(&policy, &after, &known, &excluded);
        assert_eq!(reasons(&masked), [(2, ProtectionReason::UnknownWindow)]);
        assert_eq!(masked.pending(), [WindowId(2)]);
        assert_eq!(masked.rects()[0].protection.label, "New window");
        assert_eq!(masked.rect_at(60, 60).map(|protected| protected.window), Some(Some(WindowId(2))));

        known.acknowledge(after.window(WindowId(2)).unwrap());
        let shown = resolve_with(&policy, &after, &known, &excluded);
        assert!(shown.is_empty());
        assert!(shown.pending().is_empty());

        let recycled = WindowInfo { pid: Some(4242), ..popup };
        let reused = snapshot(vec![editor.clone(), recycled]);
        assert_eq!(reasons(&resolve_with(&policy, &reused, &known, &excluded)), [(2, ProtectionReason::UnknownWindow)]);

        known.forget_missing(&snapshot(vec![editor]));
        assert_eq!(known.len(), 1);
        known.forget_missing(&WindowSnapshot::failed(9, Instant::now(), "lost"));
        assert_eq!(known.len(), 1);
    }

    #[test]
    fn excluded_workspaces_hide_their_windows_and_their_area() {
        let on_work = WindowInfo { workspace: Some("work".into()), ..window(1, 0, WindowRect::new(0, 0, 400, 300)) };
        let elsewhere = WindowInfo {
            workspace: Some("private".into()),
            is_visible: false,
            ..window(2, 1, WindowRect::new(0, 0, 400, 300))
        };
        let mut query = query(vec![on_work, elsewhere]);
        query.shown_workspaces =
            vec![ShownWorkspace { name: "work".into(), bounds: WindowRect::new(0, 0, 1920, 1080) }];
        let snapshot = WindowSnapshot::new(3, query).unwrap();

        let private: BTreeSet<String> = ["private".to_owned()].into();
        let set = resolve_with(&PrivacyPolicy::default(), &snapshot, &KnownWindows::default(), &private);
        assert_eq!(reasons(&set), [(2, ProtectionReason::ExcludedWorkspace)]);
        assert!(set.rects().is_empty());

        let work: BTreeSet<String> = ["work".to_owned()].into();
        let set = resolve_with(&PrivacyPolicy::default(), &snapshot, &KnownWindows::default(), &work);
        assert_eq!(reasons(&set), [(1, ProtectionReason::ExcludedWorkspace)]);
        let whole = set.rects().iter().find(|protected| protected.window.is_none()).unwrap();
        assert_eq!(whole.rect, WindowRect::new(0, 0, 1920, 1080));
        assert_eq!(whole.protection.label, "Hidden workspace");
        assert!(set.rect_at(1900, 1000).is_some());
    }

    #[test]
    fn excluded_displays_hide_their_windows_and_their_area() {
        let shared = WindowInfo { display: Some(1), ..window(1, 0, WindowRect::new(100, 100, 400, 300)) };
        let private = WindowInfo { display: Some(2), ..window(2, 1, WindowRect::new(1800, 100, 400, 300)) };
        let unmatched = window(3, 2, WindowRect::new(1900, 600, 100, 100));
        let elsewhere = window(4, 3, WindowRect::new(200, 600, 100, 100));
        let snapshot = snapshot(vec![shared, private, unmatched, elsewhere]);
        let known = KnownWindows::default();
        let workspaces = BTreeSet::new();
        let excluded = [display(2, 1920)];
        let context = ResolveContext {
            now: Instant::now(),
            pixels_at: Instant::now(),
            display: &display(1, 0),
            max_snapshot_age: LIMIT,
            known_windows: &known,
            excluded_workspaces: &workspaces,
            excluded_displays: &excluded,
            overlay_window: None,
        };

        let set = ProtectedSet::resolve(&PrivacyPolicy::default(), Some(&snapshot), &context).unwrap();
        assert_eq!(reasons(&set), [(2, ProtectionReason::ExcludedDisplay), (3, ProtectionReason::ExcludedDisplay)]);
        assert!(set.rect_at(1850, 150).is_some_and(|protected| protected.window == Some(WindowId(2))));
        let whole = set.rects().iter().find(|protected| protected.window.is_none()).unwrap();
        assert_eq!(whole.rect, WindowRect::new(1920, 0, 1920, 1080));
        assert_eq!(whole.protection.label, "Hidden display");
        assert!(set.rect_at(150, 150).is_none());
    }

    #[test]
    fn auth_prompts_and_notifications_are_classified() {
        let identity =
            |executable: &'static str| WindowIdentity { executable: Some(executable), ..WindowIdentity::default() };
        assert!(is_auth_prompt_window(&identity("/usr/bin/pinentry-gnome3")));
        assert!(is_auth_prompt_window(&identity("polkit-gnome-authentication-agent-1")));
        assert!(is_auth_prompt_window(&WindowIdentity { app_id: Some("gcr-prompter"), ..WindowIdentity::default() }));
        assert!(!is_auth_prompt_window(&identity("/usr/bin/gedit")));

        assert!(is_notification_window(WindowType::Notification, &WindowIdentity::default()));
        assert!(is_notification_window(
            WindowType::Normal,
            &WindowIdentity { wm_class: Some("Dunst"), ..WindowIdentity::default() }
        ));
        assert!(is_notification_window(WindowType::Normal, &identity("/usr/lib/xfce4/notifyd/xfce4-notifyd")));
        assert!(!is_notification_window(WindowType::Normal, &identity("/usr/bin/gedit")));

        assert_eq!(WindowType::from_ewmh("_NET_WM_WINDOW_TYPE_NOTIFICATION"), Some(WindowType::Notification));
        assert_eq!(WindowType::from_ewmh("_NET_WM_WINDOW_TYPE_TOOLTIP"), Some(WindowType::Tooltip));
        assert_eq!(WindowType::from_ewmh("_KDE_NET_WM_WINDOW_TYPE_OVERRIDE"), None);
        assert_eq!(
            WindowType::from_ewmh_list(["_KDE_NET_WM_WINDOW_TYPE_OVERRIDE", "_NET_WM_WINDOW_TYPE_DROPDOWN_MENU"]),
            WindowType::DropdownMenu
        );
        assert_eq!(WindowType::from_ewmh_list([]), WindowType::Normal);
        assert!(WindowType::PopupMenu.is_popup() && WindowType::Tooltip.is_popup());
        assert!(!WindowType::Dialog.is_popup() && !WindowType::Notification.is_popup());
    }

    #[test]
    fn auth_prompt_and_notification_flags_follow_the_policy() {
        let prompt = WindowInfo { is_auth_prompt: true, ..window(1, 0, WindowRect::new(0, 0, 300, 150)) };
        let bubble = WindowInfo { is_notification: true, ..window(2, 1, WindowRect::new(1600, 0, 300, 80)) };
        let snapshot = snapshot(vec![prompt, bubble]);

        let mut policy = PrivacyPolicy::default();
        policy.presets.insert(SensitiveAppPreset::AuthPrompts);
        policy.shields.mask_notifications = true;
        let set = resolve(&policy, &snapshot);
        assert_eq!(reasons(&set), [(1, ProtectionReason::DeniedApp), (2, ProtectionReason::Notification)]);
        assert_eq!(set.window(WindowId(1)).unwrap().label, "Authentication prompt");
        assert_eq!(set.window(WindowId(2)).unwrap().label, "Notification");
    }

    #[test]
    fn denied_windows_mask_their_full_rect_unless_an_opaque_window_covers_part() {
        let vault = |z| app(1, z, WindowRect::new(0, 0, 400, 400), "org.example.Vault");
        let editor = |z, opaque| WindowInfo {
            is_opaque: opaque,
            ..app(2, z, WindowRect::new(200, 0, 400, 400), "org.example.Editor")
        };
        let policy = policy_with(vec![deny("Vault", "org.example.Vault")], AutoShieldConfig::default());

        let above = resolve(&policy, &snapshot(vec![vault(0), editor(1, true)]));
        assert_eq!(
            above.rects().iter().map(|protected| protected.rect).collect::<Vec<_>>(),
            [WindowRect::new(0, 0, 400, 400)]
        );
        assert_eq!(above.rects()[0].protection.label, "Vault");

        let behind_translucent = resolve(&policy, &snapshot(vec![editor(0, false), vault(1)]));
        assert_eq!(behind_translucent.rects()[0].rect, WindowRect::new(0, 0, 400, 400));

        let behind_opaque = resolve(&policy, &snapshot(vec![editor(0, true), vault(1)]));
        assert_eq!(
            behind_opaque.rects().iter().map(|protected| protected.rect).collect::<Vec<_>>(),
            [WindowRect::new(0, 0, 200, 400)]
        );

        let covered =
            WindowInfo { is_opaque: true, ..app(2, 0, WindowRect::new(0, 0, 800, 800), "org.example.Editor") };
        let hidden = resolve(&policy, &snapshot(vec![covered, vault(1)]));
        assert!(hidden.rects().is_empty());
        assert_eq!(reasons(&hidden), [(1, ProtectionReason::DeniedApp)]);
    }

    #[test]
    fn rect_subtraction_keeps_every_uncovered_pixel() {
        let base = WindowRect::new(0, 0, 10, 10);
        let pieces = base.subtract(&WindowRect::new(3, 3, 4, 4));
        let area: u64 = pieces.iter().map(|piece| piece.intersection_area(piece)).sum();
        assert_eq!(area, 100 - 16);
        for x in 0..10 {
            for y in 0..10 {
                let inside_cut = (3..7).contains(&x) && (3..7).contains(&y);
                assert_eq!(pieces.iter().any(|piece| piece.contains(x, y)), !inside_cut, "({x}, {y})");
            }
        }
        assert_eq!(base.subtract(&WindowRect::new(20, 20, 5, 5)), [base]);
        assert!(base.subtract(&WindowRect::new(-5, -5, 30, 30)).is_empty());
    }

    #[test]
    fn popups_inherit_protection_from_their_owner() {
        let vault = app(1, 2, WindowRect::new(0, 0, 400, 400), "org.example.Vault");
        let menu = WindowInfo {
            pid: vault.pid,
            is_override_redirect: true,
            window_type: WindowType::PopupMenu,
            ..window(2, 0, WindowRect::new(20, 20, 100, 100))
        };
        let dialog = WindowInfo {
            transient_for: Some(WindowId(1)),
            ..app(3, 1, WindowRect::new(50, 50, 200, 100), "org.example.Picker")
        };
        let policy = policy_with(vec![deny("Vault", "org.example.Vault")], AutoShieldConfig::default());
        let set = resolve(&policy, &snapshot(vec![vault, menu, dialog]));
        assert_eq!(
            reasons(&set),
            [
                (1, ProtectionReason::DeniedApp),
                (2, ProtectionReason::ProtectedOwner),
                (3, ProtectionReason::ProtectedOwner)
            ]
        );
        assert!(set.windows.values().all(|protection| protection.label == "Vault"));
    }

    #[test]
    fn popups_with_unknown_owners_are_masked_while_a_protected_window_is_on_screen() {
        let tooltip = WindowInfo { window_type: WindowType::Tooltip, ..window(9, 0, WindowRect::new(10, 10, 50, 20)) };
        let editor = app(2, 2, WindowRect::new(0, 0, 400, 400), "org.example.Editor");
        let vault = |shown: bool| WindowInfo {
            is_visible: shown,
            ..app(1, 1, WindowRect::new(500, 0, 400, 400), "org.example.Vault")
        };
        let policy = policy_with(vec![deny("Vault", "org.example.Vault")], AutoShieldConfig::default());

        let set = resolve(&policy, &snapshot(vec![tooltip.clone(), vault(true), editor.clone()]));
        assert_eq!(reasons(&set), [(1, ProtectionReason::DeniedApp), (9, ProtectionReason::UnownedPopup)]);
        assert_eq!(set.window(WindowId(9)).unwrap().label, "Hidden window");

        let set = resolve(&policy, &snapshot(vec![tooltip.clone(), vault(false), editor.clone()]));
        assert_eq!(reasons(&set), [(1, ProtectionReason::DeniedApp)]);

        let focused_vault = WindowInfo { is_focused: true, ..vault(false) };
        let set = resolve(&policy, &snapshot(vec![tooltip.clone(), focused_vault, editor.clone()]));
        assert_eq!(reasons(&set), [(1, ProtectionReason::DeniedApp), (9, ProtectionReason::UnownedPopup)]);

        let untracked = WindowQuery { focus_known: false, ..query(vec![tooltip, vault(false), editor]) };
        let set = resolve(&policy, &WindowSnapshot::new(1, untracked).unwrap());
        assert_eq!(reasons(&set), [(1, ProtectionReason::DeniedApp), (9, ProtectionReason::UnownedPopup)]);
    }

    #[test]
    fn allowlist_mode_shows_popups_of_allowed_windows_only() {
        let editor = app(1, 2, WindowRect::new(0, 0, 400, 400), "org.example.Editor");
        let menu = WindowInfo {
            pid: editor.pid,
            is_override_redirect: true,
            ..window(2, 0, WindowRect::new(20, 20, 100, 100))
        };
        let stray = WindowInfo { is_override_redirect: true, ..window(3, 1, WindowRect::new(600, 20, 100, 100)) };
        let chat = app(4, 3, WindowRect::new(500, 0, 400, 400), "org.example.Chat");
        let mut policy = policy_with(vec![allow("org.example.Editor")], AutoShieldConfig::default());
        policy.app_policy_mode = AppPolicyMode::Allowlist;

        let set = resolve(&policy, &snapshot(vec![editor, menu, stray, chat]));
        assert_eq!(reasons(&set), [(3, ProtectionReason::NotAllowlisted), (4, ProtectionReason::NotAllowlisted)]);
        assert!(set.windows.values().all(|protection| protection.label == "Hidden window"));
    }

    #[test]
    fn protection_passes_through_every_level_of_ownership() {
        let vault = WindowInfo { is_visible: false, ..app(1, 3, WindowRect::new(0, 0, 400, 400), "org.example.Vault") };
        let dialog = WindowInfo {
            transient_for: Some(WindowId(1)),
            ..app(2, 2, WindowRect::new(50, 50, 300, 200), "org.example.Picker")
        };
        let menu = WindowInfo {
            pid: dialog.pid,
            is_override_redirect: true,
            ..window(3, 0, WindowRect::new(60, 60, 100, 100))
        };
        let tooltip =
            WindowInfo { window_type: WindowType::Tooltip, ..window(4, 1, WindowRect::new(500, 500, 50, 20)) };
        let policy = policy_with(vec![deny("Vault", "org.example.Vault")], AutoShieldConfig::default());
        let set = resolve(&policy, &snapshot(vec![vault, dialog, menu, tooltip]));
        assert_eq!(
            reasons(&set),
            [
                (1, ProtectionReason::DeniedApp),
                (2, ProtectionReason::ProtectedOwner),
                (3, ProtectionReason::ProtectedOwner),
                (4, ProtectionReason::UnownedPopup),
            ]
        );
        assert_eq!(set.window(WindowId(3)).unwrap().label, "Vault");
    }

    #[test]
    fn windows_owned_by_a_new_window_stay_masked_with_it() {
        let shields = AutoShieldConfig { mask_unknown_windows: true, ..AutoShieldConfig::default() };
        let policy = policy_with(vec![allow("org.example.Picker")], shields);
        let parent = app(1, 1, WindowRect::new(0, 0, 600, 400), "org.example.Installer");
        let dialog = WindowInfo {
            transient_for: Some(WindowId(1)),
            is_opaque: true,
            ..app(2, 0, WindowRect::new(100, 100, 200, 100), "org.example.Picker")
        };
        let after = snapshot(vec![parent, dialog]);
        let mut known = KnownWindows::default();

        let set = resolve_with(&policy, &after, &known, &BTreeSet::new());
        assert_eq!(reasons(&set), [(1, ProtectionReason::UnknownWindow), (2, ProtectionReason::ProtectedOwner)]);
        assert_eq!(set.pending(), [WindowId(1)]);
        assert_eq!(set.rect_at(150, 150).map(|protected| protected.window), Some(Some(WindowId(2))));
        assert_eq!(set.window(WindowId(2)).unwrap().label, "New window");

        known.acknowledge(after.window(WindowId(1)).unwrap());
        assert!(resolve_with(&policy, &after, &known, &BTreeSet::new()).is_empty());
    }

    #[test]
    fn single_app_shows_new_menus_of_the_allowed_app_and_lists_other_new_windows() {
        let editor = app(1, 2, WindowRect::new(0, 0, 800, 600), "org.example.Editor");
        let mut policy = policy_with(
            vec![allow("org.example.Editor")],
            AutoShieldConfig { mask_unknown_windows: true, ..AutoShieldConfig::default() },
        );
        policy.app_policy_mode = AppPolicyMode::Allowlist;
        let known = KnownWindows::seeded_from(&snapshot(vec![editor.clone()]));
        let menu = WindowInfo {
            pid: editor.pid,
            is_override_redirect: true,
            window_type: WindowType::PopupMenu,
            ..window(2, 0, WindowRect::new(20, 20, 100, 100))
        };
        let chat = app(3, 1, WindowRect::new(900, 0, 300, 300), "org.example.Chat");
        let after = snapshot(vec![editor, menu, chat]);

        let set = resolve_with(&policy, &after, &known, &BTreeSet::new());
        assert_eq!(reasons(&set), [(3, ProtectionReason::NotAllowlisted)]);
        assert_eq!(set.pending(), [WindowId(3)]);

        let mut acknowledged = known.clone();
        acknowledged.acknowledge(after.window(WindowId(3)).unwrap());
        let set = resolve_with(&policy, &after, &acknowledged, &BTreeSet::new());
        assert_eq!(reasons(&set), [(3, ProtectionReason::NotAllowlisted)]);
        assert!(set.pending().is_empty());
    }

    #[test]
    fn new_windows_held_back_only_by_the_allowlist_wait_for_approval() {
        let mut policy = policy_with(
            vec![deny("Vault", "org.example.Vault")],
            AutoShieldConfig { mask_unknown_windows: true, ..AutoShieldConfig::default() },
        );
        policy.app_policy_mode = AppPolicyMode::Allowlist;
        let popup = |id, z, pid| WindowInfo {
            pid: Some(pid),
            is_override_redirect: true,
            window_type: WindowType::PopupMenu,
            ..window(id, z, WindowRect::new(20, 20, 100, 100))
        };
        let chat = app(1, 5, WindowRect::new(0, 0, 400, 400), "org.example.Chat");
        let vault = app(2, 6, WindowRect::new(500, 0, 400, 400), "org.example.Vault");
        let known = KnownWindows::seeded_from(&snapshot(vec![chat.clone(), vault.clone()]));
        let chat_menu = popup(3, 0, 1001);
        let vault_menu = popup(4, 1, 1002);
        let menu = popup(5, 2, 77);
        let submenu = popup(6, 3, 77);
        let after = snapshot(vec![chat, vault, chat_menu, vault_menu, menu, submenu]);

        let set = resolve_with(&policy, &after, &known, &BTreeSet::new());
        assert_eq!(
            reasons(&set),
            [
                (1, ProtectionReason::NotAllowlisted),
                (2, ProtectionReason::DeniedApp),
                (3, ProtectionReason::ProtectedOwner),
                (4, ProtectionReason::ProtectedOwner),
                (5, ProtectionReason::ProtectedOwner),
                (6, ProtectionReason::ProtectedOwner),
            ]
        );
        assert_eq!(set.window(WindowId(4)).unwrap().label, "Vault");
        assert_eq!(set.pending(), [WindowId(3), WindowId(5), WindowId(6)]);
    }

    #[test]
    fn labels_never_carry_titles_or_app_ids() {
        let secret = WindowInfo {
            title: Some("Bank statement - Private Browsing".into()),
            ..app(1, 0, WindowRect::new(0, 0, 400, 400), "org.example.Browser")
        };
        let unlabeled = WindowInfo {
            title: Some("hunter2".into()),
            ..app(2, 1, WindowRect::new(0, 0, 10, 10), "org.example.Secret")
        };
        let mut policy = policy_with(vec![deny("", "org.example.Secret")], AutoShieldConfig::default());
        policy.presets.insert(SensitiveAppPreset::PrivateBrowsing);
        let set = resolve(&policy, &snapshot(vec![secret.clone(), unlabeled]));
        assert_eq!(set.window(WindowId(1)).unwrap().label, "Private window");
        assert_eq!(set.window(WindowId(2)).unwrap().label, "Hidden window");
        assert!(!format!("{secret:?}").contains("Bank statement"));
    }

    fn region(id: &str, label: &str, kind: RegionKind, rect: [f64; 4], display: Option<&str>) -> RegionMask {
        RegionMask {
            id: id.into(),
            label: label.into(),
            kind,
            display: display.map(Into::into),
            rect: NormalizedRect::try_from(rect).unwrap(),
            enabled: true,
            scope: RuleScope::Session,
        }
    }

    fn resolve_regions(policy: &PrivacyPolicy, on: &DisplayInfo, now: Instant) -> ProtectedSet {
        let (known, excluded) = (KnownWindows::default(), BTreeSet::new());
        let context = ResolveContext {
            now,
            pixels_at: now,
            display: on,
            max_snapshot_age: LIMIT,
            known_windows: &known,
            excluded_workspaces: &excluded,
            excluded_displays: &[],
            overlay_window: None,
        };
        ProtectedSet::resolve(policy, None, &context).unwrap()
    }

    #[test]
    fn region_masks_need_no_snapshot_and_round_toward_protection() {
        let now = Instant::now();
        let policy = PrivacyPolicy {
            regions: vec![
                region("chat", "Chat", RegionKind::Exclude, [0.1001, 0.1001, 0.25, 0.5], Some("OUT-2")),
                region("blank", " ", RegionKind::Exclude, [0.0, 0.0, 0.01, 0.01], None),
                region("elsewhere", "Other", RegionKind::Exclude, [0.0, 0.0, 1.0, 1.0], Some("OUT-1")),
                region("box", "Box", RegionKind::Spotlight, [0.5001, 0.5001, 0.25, 0.25], None),
                RegionMask { enabled: false, ..region("off", "Off", RegionKind::Exclude, [0.0, 0.0, 1.0, 1.0], None) },
                RegionMask {
                    scope: RuleScope::TemporaryUntil(now),
                    ..region("lapsed", "Lapsed", RegionKind::Exclude, [0.0, 0.0, 1.0, 1.0], None)
                },
            ],
            ..PrivacyPolicy::default()
        };
        let set = resolve_regions(&policy, &display(2, 1920), now);
        let chat = &set.rects()[0];
        assert_eq!(chat.rect, WindowRect::new(1920 + 192, 108, 481, 541));
        assert_eq!((chat.window, chat.protection.reason), (None, ProtectionReason::MaskedRegion));
        assert_eq!(chat.protection.label, "Chat");
        assert_eq!(set.rects()[1].protection.label, "Masked region");
        assert_eq!(set.rects().len(), 2);
        assert_eq!(set.spotlights(), [WindowRect::new(1920 + 961, 541, 479, 269)]);
        assert!(set.protects(1920 + 192, 108) && set.protects(1920 + 192, 600), "inside the exclusion");
        assert!(set.protects(1920 + 960, 600) && set.protects(0, 0), "outside the spotlight");
        assert!(!set.protects(1920 + 961, 541) && !set.protects(1920 + 1439, 809), "inside the spotlight");
        assert!(resolve_regions(&PrivacyPolicy::default(), &display(2, 1920), now).is_empty());
    }

    #[test]
    fn region_masks_still_need_the_snapshot_a_window_rule_needs() {
        let policy = PrivacyPolicy {
            regions: vec![region("chat", "Chat", RegionKind::Exclude, [0.0, 0.0, 0.5, 0.5], None)],
            ..policy_with(vec![deny("Vault", "org.example.Vault")], AutoShieldConfig::default())
        };
        let (known, excluded) = (KnownWindows::default(), BTreeSet::new());
        let context = ResolveContext {
            now: Instant::now(),
            pixels_at: Instant::now(),
            display: &display(1, 0),
            max_snapshot_age: LIMIT,
            known_windows: &known,
            excluded_workspaces: &excluded,
            excluded_displays: &[],
            overlay_window: None,
        };
        assert_eq!(ProtectedSet::resolve(&policy, None, &context), Err(WindowSourceUnavailable::Missing));
    }

    #[test]
    fn resolving_fails_closed_when_the_policy_needs_windows_it_lacks() {
        let known = KnownWindows::default();
        let excluded = BTreeSet::new();
        let now = Instant::now();
        let context = ResolveContext {
            now,
            pixels_at: now,
            display: &display(1, 0),
            max_snapshot_age: LIMIT,
            known_windows: &known,
            excluded_workspaces: &excluded,
            excluded_displays: &[],
            overlay_window: None,
        };
        let policy = policy_with(vec![deny("Vault", "org.example.Vault")], AutoShieldConfig::default());

        assert_eq!(ProtectedSet::resolve(&policy, None, &context), Err(WindowSourceUnavailable::Missing));
        let failed = WindowSnapshot::failed(2, now, "sway IPC closed");
        assert_eq!(
            ProtectedSet::resolve(&policy, Some(&failed), &context),
            Err(WindowSourceUnavailable::Failed("sway IPC closed".into()))
        );
        let identity =
            WindowSnapshot::new(3, WindowQuery { capability: WindowTrackingCapability::IdentityOnly, ..query(vec![]) })
                .unwrap();
        assert_eq!(
            ProtectedSet::resolve(&policy, Some(&identity), &context),
            Err(WindowSourceUnavailable::IdentityOnly)
        );
        let old =
            WindowSnapshot::new(4, WindowQuery { taken_at: now - Duration::from_secs(1), ..query(vec![]) }).unwrap();
        assert!(matches!(
            ProtectedSet::resolve(&policy, Some(&old), &context),
            Err(WindowSourceUnavailable::Stale { limit: LIMIT, .. })
        ));

        assert_eq!(ProtectedSet::resolve(&PrivacyPolicy::default(), None, &context), Ok(ProtectedSet::default()));
        let mut allow_only = policy_with(vec![allow("org.example.Editor")], AutoShieldConfig::default());
        assert!(!ProtectedSet::needs_window_tracking(&allow_only, &excluded, &[], now));
        allow_only.app_policy_mode = AppPolicyMode::Allowlist;
        assert!(ProtectedSet::needs_window_tracking(&allow_only, &excluded, &[], now));
        let expired = AppRule { scope: RuleScope::TemporaryUntil(now), ..deny("Vault", "org.example.Vault") };
        assert!(!ProtectedSet::needs_window_tracking(
            &policy_with(vec![expired], AutoShieldConfig::default()),
            &excluded,
            &[],
            now
        ));
        assert!(ProtectedSet::needs_window_tracking(&PrivacyPolicy::default(), &["work".to_owned()].into(), &[], now));
        assert!(ProtectedSet::needs_window_tracking(&PrivacyPolicy::default(), &excluded, &[display(2, 1920)], now));
    }

    struct FakeTracker {
        fail: AtomicBool,
    }

    impl WindowTracker for FakeTracker {
        fn capability(&self) -> WindowTrackingCapability {
            WindowTrackingCapability::Full
        }

        fn query(&self) -> Result<WindowQuery, String> {
            if self.fail.load(Ordering::Relaxed) {
                Err("query timed out".into())
            } else {
                Ok(query(vec![window(1, 0, WindowRect::new(0, 0, 10, 10))]))
            }
        }
    }

    #[test]
    fn the_publisher_numbers_readings_and_publishes_failures_as_failed_states() {
        let publisher = WindowSnapshotPublisher::new();
        let reader = publisher.clone();
        assert!(reader.load().is_failed());
        assert_eq!(reader.load().serial(), 0);

        let tracker = FakeTracker { fail: AtomicBool::new(false) };
        let first = publisher.refresh(&tracker);
        assert_eq!((first.serial(), first.capability()), (1, &WindowTrackingCapability::Full));
        assert_eq!(reader.load().windows().len(), 1);

        tracker.fail.store(true, Ordering::Relaxed);
        let failed = publisher.refresh(&tracker);
        assert_eq!(failed.serial(), 2);
        assert_eq!(failed.capability(), &WindowTrackingCapability::Unavailable { reason: "query timed out".into() });
        assert!(reader.load().windows().is_empty());

        let rect = WindowRect::new(0, 0, 10, 10);
        let invalid = publisher.publish_query(query(vec![window(1, 0, rect), window(2, 0, rect)]));
        assert_eq!(invalid.serial(), 3);
        assert!(invalid.is_failed());
        assert!(Arc::ptr_eq(&invalid, &reader.load()));
    }

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn read(publisher: &WindowSnapshotPublisher, taken_at: Instant) -> u64 {
        publisher.publish_query(WindowQuery { taken_at, ..query(Vec::new()) }).serial()
    }

    fn serials(bracket: &[Arc<WindowSnapshot>]) -> Vec<u64> {
        bracket.iter().map(|snapshot| snapshot.serial()).collect()
    }

    #[test]
    fn a_bracket_runs_from_one_limit_before_the_pixels_through_the_first_reading_after_them() {
        let publisher = WindowSnapshotPublisher::new();
        let at = Instant::now() + Duration::from_secs(1);
        read(&publisher, at - ms(300));
        let early = read(&publisher, at - ms(200));
        let before = read(&publisher, at - ms(10));
        let during = read(&publisher, at);
        let closing = read(&publisher, at + ms(20));
        read(&publisher, at + ms(30));

        let bracket = publisher.bracket(CaptureSpan::at(at), LIMIT, None).unwrap();
        assert_eq!(serials(&bracket), [early, before, during]);
        let call = CaptureSpan { from: at - ms(5), until: at + ms(5) };
        assert_eq!(serials(&publisher.bracket(call, LIMIT, None).unwrap()), [early, before, during, closing]);
    }

    #[test]
    fn a_bracket_needs_a_reading_within_the_limit_on_each_side_of_the_pixels() {
        let at = Instant::now();
        let publisher = WindowSnapshotPublisher::new();
        assert_eq!(
            publisher.bracket(CaptureSpan::at(at - ms(500)), LIMIT, None),
            Err(BracketError::Unavailable(WindowSourceUnavailable::Missing)),
            "nothing was ever read"
        );

        read(&publisher, at - ms(400));
        read(&publisher, at + ms(10));
        assert_eq!(
            publisher.bracket(CaptureSpan::at(at), LIMIT, None),
            Err(BracketError::Unavailable(WindowSourceUnavailable::Stale { age: ms(400), limit: LIMIT }))
        );

        let late = WindowSnapshotPublisher::new();
        let past = at - ms(1000);
        read(&late, past - ms(10));
        read(&late, past + ms(400));
        assert!(matches!(
            late.bracket(CaptureSpan::at(past), LIMIT, None),
            Err(BracketError::Unavailable(WindowSourceUnavailable::Stale { .. }))
        ));

        let after_only = WindowSnapshotPublisher::new();
        read(&after_only, past + ms(10));
        assert_eq!(
            after_only.bracket(CaptureSpan::at(past), LIMIT, None),
            Err(BracketError::Unavailable(WindowSourceUnavailable::Missing))
        );
    }

    #[test]
    fn a_bracket_waits_for_its_closing_reading_until_the_limit_or_a_cancel() {
        let publisher = WindowSnapshotPublisher::new();
        let at = Instant::now();
        let before = read(&publisher, at - ms(10));
        let writer = publisher.clone();
        let late = std::thread::spawn(move || {
            std::thread::sleep(ms(30));
            read(&writer, Instant::now())
        });
        let bracket = publisher.bracket(CaptureSpan::at(at), Duration::from_secs(10), None).unwrap();
        assert_eq!(serials(&bracket), [before, late.join().unwrap()]);
        assert!(at.elapsed() < Duration::from_secs(5), "a publish wakes the wait");

        let timed_out = Instant::now();
        assert!(matches!(
            publisher.bracket(CaptureSpan::at(timed_out), ms(50), None),
            Err(BracketError::Unavailable(WindowSourceUnavailable::Stale { .. }))
        ));
        assert!(timed_out.elapsed() >= ms(50));

        let cancel = Arc::new(AtomicBool::new(false));
        let canceller = Arc::clone(&cancel);
        let cancelled = Instant::now();
        std::thread::spawn(move || {
            std::thread::sleep(ms(30));
            canceller.store(true, Ordering::Release);
        });
        assert_eq!(
            publisher.bracket(CaptureSpan::at(cancelled), Duration::from_secs(10), Some(&cancel)),
            Err(BracketError::Cancelled)
        );
        assert!(cancelled.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn the_history_drops_old_and_excess_readings_and_a_bracket_that_needed_them_is_pruned() {
        let publisher = WindowSnapshotPublisher::new();
        let now = Instant::now();
        if let Some(old) = now.checked_sub(HISTORY_SPAN + Duration::from_secs(1)) {
            read(&publisher, old);
            read(&publisher, now);
            assert_eq!(publisher.history().snapshots.len(), 1);
            assert_eq!(publisher.history().newest_dropped, Some(old));
        }

        let at = now + Duration::from_secs(1);
        read(&publisher, at - ms(10));
        read(&publisher, at + ms(10));
        assert_eq!(publisher.bracket(CaptureSpan::at(at), LIMIT, None).map(|bracket| bracket.len()), Ok(2));
        for offset in 0..HISTORY_LIMIT as u64 {
            read(&publisher, at + Duration::from_secs(1) + Duration::from_micros(offset));
        }
        assert_eq!(publisher.history().snapshots.len(), HISTORY_LIMIT);
        assert_eq!(
            publisher.bracket(CaptureSpan::at(at), LIMIT, None),
            Err(BracketError::Unavailable(WindowSourceUnavailable::Pruned))
        );
    }

    fn reading(serial: u64, taken_at: Instant, windows: Vec<WindowInfo>) -> Arc<WindowSnapshot> {
        Arc::new(WindowSnapshot::new(serial, WindowQuery { taken_at, ..query(windows) }).unwrap())
    }

    fn resolve_bracket(
        policy: &PrivacyPolicy,
        bracket: &[Arc<WindowSnapshot>],
        pixels_at: Instant,
    ) -> Result<ProtectedSet, WindowSourceUnavailable> {
        let known = KnownWindows::default();
        let context = ResolveContext {
            now: Instant::now(),
            pixels_at,
            display: &display(1, 0),
            max_snapshot_age: LIMIT,
            known_windows: &known,
            excluded_workspaces: &BTreeSet::new(),
            excluded_displays: &[],
            overlay_window: None,
        };
        ProtectedSet::resolve_bracket(policy, bracket, &context)
    }

    #[test]
    fn a_bracket_protects_the_union_of_its_readings_and_names_windows_that_moved() {
        let policy = policy_with(vec![deny("Vault", "org.example.Vault")], AutoShieldConfig::default());
        let at = Instant::now();
        let (a, b, c) =
            (WindowRect::new(0, 0, 100, 100), WindowRect::new(50, 40, 100, 100), WindowRect::new(500, 0, 80, 80));
        let vault = |id, z, bounds| app(id, z, bounds, "org.example.Vault");
        let editor = app(2, 1, WindowRect::new(800, 0, 200, 200), "org.example.Editor");
        let hidden = |bounds| WindowInfo { is_visible: false, ..vault(4, 3, bounds) };
        let steady = [
            reading(1, at - ms(100), vec![vault(1, 0, a), editor.clone(), hidden(b)]),
            reading(2, at - ms(50), vec![vault(1, 0, a), editor.clone(), hidden(b)]),
            reading(3, at + ms(10), vec![vault(1, 0, a), vault(3, 2, c), vault(4, 3, c)]),
        ];
        let set = resolve_bracket(&policy, &steady, at).unwrap();
        let rects: Vec<(WindowRect, Option<u64>)> =
            set.rects().iter().map(|protected| (protected.rect, protected.window.map(|id| id.0))).collect();
        assert_eq!(rects, [(a, Some(1)), (c, Some(3)), (c, Some(4))]);
        assert!(set.moving().is_empty(), "a window that only appears or vanishes did not move");
        assert_eq!(
            reasons(&set),
            [(1, ProtectionReason::DeniedApp), (3, ProtectionReason::DeniedApp), (4, ProtectionReason::DeniedApp)]
        );
        assert!(!set.protects(900, 50));

        let dragged = [steady[0].clone(), reading(4, at + ms(10), vec![vault(1, 0, b)])];
        let set = resolve_bracket(&policy, &dragged, at).unwrap();
        assert_eq!(set.moving(), [WindowId(1)]);
        assert!(
            set.rects().iter().any(|protected| protected.rect == a)
                && set.rects().iter().any(|protected| protected.rect == b)
        );
        assert!(set.protects(900, 50), "a moving window protects every point");
        assert!(resolve_bracket(&policy, &dragged[1..], at).unwrap().moving().is_empty());
    }

    #[test]
    fn a_bracket_fails_when_any_reading_fails_or_is_stale() {
        let policy = policy_with(vec![deny("Vault", "org.example.Vault")], AutoShieldConfig::default());
        let at = Instant::now();
        let windows = vec![app(1, 0, WindowRect::new(0, 0, 10, 10), "org.example.Vault")];
        let failed = Arc::new(WindowSnapshot::failed(2, at, "query failed"));
        let fresh = reading(3, at, windows.clone());
        assert_eq!(
            resolve_bracket(&policy, &[failed, Arc::clone(&fresh)], at),
            Err(WindowSourceUnavailable::Failed("query failed".into()))
        );
        let old = reading(1, at - ms(400), windows);
        assert!(matches!(resolve_bracket(&policy, &[old, fresh], at), Err(WindowSourceUnavailable::Stale { .. })));
        assert_eq!(resolve_bracket(&policy, &[], at), Err(WindowSourceUnavailable::Missing));
        assert_eq!(resolve_bracket(&PrivacyPolicy::default(), &[], at), Ok(ProtectedSet::default()));
    }

    #[test]
    fn a_bracket_is_judged_fresh_against_the_pixels_not_the_encode_time() {
        let policy = policy_with(vec![deny("Vault", "org.example.Vault")], AutoShieldConfig::default());
        let pixels_at = Instant::now() - LIMIT * 3;
        let windows = vec![app(1, 0, WindowRect::new(0, 0, 10, 10), "org.example.Vault")];
        let bracket = [reading(1, pixels_at - ms(50), windows.clone()), reading(2, pixels_at + ms(10), windows)];
        assert!(resolve_bracket(&policy, &bracket, pixels_at).unwrap().protects(5, 5));
    }

    fn overlay_like(id: u64, z_index: u32, bounds: WindowRect) -> WindowInfo {
        WindowInfo {
            id: WindowId(id),
            wm_class: Some("opendyv annotations".into()),
            wm_instance: Some("opendyv annotations".into()),
            title: Some("opendyv annotations".into()),
            bounds,
            z_index,
            is_visible: true,
            is_override_redirect: true,
            ..WindowInfo::default()
        }
    }

    fn resolve_with_overlay(
        policy: &PrivacyPolicy,
        snapshot: &WindowSnapshot,
        known: &KnownWindows,
        overlay_window: Option<WindowId>,
    ) -> ProtectedSet {
        let now = Instant::now();
        let context = ResolveContext {
            now,
            pixels_at: now,
            display: &display(1, 0),
            max_snapshot_age: LIMIT,
            known_windows: known,
            excluded_workspaces: &BTreeSet::new(),
            excluded_displays: &[],
            overlay_window,
        };
        ProtectedSet::resolve(policy, Some(snapshot), &context).unwrap()
    }

    #[test]
    fn x11_overlay_window_id_is_exempt_from_unknown_window_and_allowlist_rules_only_by_exact_id() {
        let full = WindowRect::new(0, 0, 1920, 1080);
        let editor_rect = WindowRect::new(100, 100, 500, 400);
        let impostor_rect = WindowRect::new(700, 100, 400, 300);

        let overlay = overlay_like(77, 0, full);
        let impostor = overlay_like(88, 1, impostor_rect);
        let editor = app(10, 2, editor_rect, "org.example.Editor");
        let snap = snapshot(vec![overlay.clone(), impostor.clone(), editor.clone()]);

        // 1. mask_unknown_windows: overlay exempt by exact id, foreign impostor stays masked & pending.
        let unknown_policy = PrivacyPolicy {
            shields: AutoShieldConfig { mask_unknown_windows: true, ..AutoShieldConfig::default() },
            ..PrivacyPolicy::default()
        };
        let known = KnownWindows::seeded_from(&snapshot(vec![editor.clone()]));
        let set = resolve_with_overlay(&unknown_policy, &snap, &known, Some(WindowId(77)));
        assert_eq!(set.window(WindowId(77)), None);
        assert_eq!(set.window(WindowId(10)), None);
        assert_eq!(set.window(WindowId(88)).map(|p| p.reason), Some(ProtectionReason::UnknownWindow));
        assert_eq!(set.pending(), &[WindowId(88)]);
        assert!(!set.protects(200, 200), "permitted editor stays accessible under overlay");
        assert!(set.protects(800, 200), "foreign window copying overlay class/name stays masked");

        // Without overlay_window set, id=77 gets no class/name/process exemption.
        let unexempt = resolve_with_overlay(&unknown_policy, &snap, &known, None);
        assert_eq!(unexempt.window(WindowId(77)).map(|p| p.reason), Some(ProtectionReason::UnknownWindow));
        assert!(unexempt.protects(200, 200));

        // 2. Allowlist mode: overlay exempt by exact id, foreign impostor stays NotAllowlisted.
        let allowlist_policy = PrivacyPolicy {
            app_policy_mode: AppPolicyMode::Allowlist,
            app_rules: vec![AppRule {
                enabled: true,
                id: "allow-editor".into(),
                label: "Editor".into(),
                mode: RuleMode::Allow,
                matcher: AppMatch { app_id: Some("org.example.Editor".into()), ..AppMatch::default() },
                scope: RuleScope::Session,
            }],
            ..PrivacyPolicy::default()
        };
        let set = resolve_with_overlay(&allowlist_policy, &snap, &KnownWindows::default(), Some(WindowId(77)));
        assert_eq!(set.window(WindowId(77)), None);
        assert_eq!(set.window(WindowId(10)), None);
        assert_eq!(set.window(WindowId(88)).map(|p| p.reason), Some(ProtectionReason::NotAllowlisted));
        assert!(!set.protects(200, 200));
        assert!(set.protects(800, 200));

        let unexempt = resolve_with_overlay(&allowlist_policy, &snap, &KnownWindows::default(), None);
        assert_eq!(unexempt.window(WindowId(77)).map(|p| p.reason), Some(ProtectionReason::NotAllowlisted));
        assert!(unexempt.protects(200, 200));
    }

    #[test]
    fn x11_overlay_never_occludes_masks_never_trips_unowned_popup_and_never_confers_permission() {
        let full = WindowRect::new(0, 0, 1920, 1080);
        let vault_rect = WindowRect::new(100, 100, 400, 300);
        let editor_rect = WindowRect::new(600, 100, 400, 300);
        let popup_rect = WindowRect::new(1100, 100, 200, 150);
        let claimed_rect = WindowRect::new(1350, 100, 200, 150);
        let grandchild_rect = WindowRect::new(1350, 300, 200, 150);

        // 1. Unowned popup + occlusion: even if the overlay is marked is_opaque=true above a denied
        //    window, it does not hide the denied window's mask, is not masked as an unowned popup,
        //    and cannot act as an owner to rescue a foreign popup claiming transient_for=overlay.
        let overlay = WindowInfo { is_opaque: true, ..overlay_like(77, 0, full) };
        let unowned_popup = WindowInfo { is_override_redirect: true, ..window(89, 1, popup_rect) };
        let claimed_popup =
            WindowInfo { is_override_redirect: true, transient_for: Some(WindowId(77)), ..window(90, 2, claimed_rect) };
        let vault = app(20, 3, vault_rect, "org.example.Vault");
        let editor = app(10, 4, editor_rect, "org.example.Editor");
        let snap = snapshot(vec![overlay.clone(), unowned_popup, claimed_popup, vault.clone(), editor.clone()]);

        let deny_policy = policy_with(vec![deny("Vault", "org.example.Vault")], AutoShieldConfig::default());
        let set = resolve_with_overlay(&deny_policy, &snap, &KnownWindows::default(), Some(WindowId(77)));
        assert_eq!(set.window(WindowId(77)), None, "overlay is not masked as an unowned popup");
        assert_eq!(set.window(WindowId(20)).map(|p| p.reason), Some(ProtectionReason::DeniedApp));
        assert!(
            set.rects().iter().any(|p| p.window == Some(WindowId(20)) && p.rect == vault_rect),
            "overlay never occludes a protected window's mask even when is_opaque is true"
        );
        assert_eq!(set.window(WindowId(89)).map(|p| p.reason), Some(ProtectionReason::UnownedPopup));
        assert_eq!(
            set.window(WindowId(90)).map(|p| p.reason),
            Some(ProtectionReason::UnownedPopup),
            "claiming transient_for=overlay must not make a foreign popup owned"
        );
        assert!(!set.protects(700, 200), "permitted editor stays accessible");

        // 2. Ownership / permission conferral in Allowlist and mask_unknown_windows modes:
        //    a foreign window (or chain) with transient_for=overlay, or sharing a synthetic PID
        //    with the overlay, must not inherit permission from the overlay.
        let overlay_with_pid = WindowInfo { pid: Some(4242), is_self: true, ..overlay_like(77, 0, full) };
        let claimed_window =
            WindowInfo { transient_for: Some(WindowId(77)), ..app(91, 1, claimed_rect, "org.example.Foreign") };
        let grandchild =
            WindowInfo { transient_for: Some(WindowId(91)), ..app(92, 2, grandchild_rect, "org.example.ForeignChild") };
        let pid_sibling_popup = WindowInfo { pid: Some(4242), is_override_redirect: true, ..window(93, 3, popup_rect) };
        let own_launcher = WindowInfo { pid: Some(4242), is_self: true, ..window(94, 4, vault_rect) };
        let editor_below = WindowInfo { z_index: 5, ..editor.clone() };
        let snap =
            snapshot(vec![overlay_with_pid, claimed_window, grandchild, pid_sibling_popup, own_launcher, editor_below]);

        let allowlist_policy = PrivacyPolicy {
            app_policy_mode: AppPolicyMode::Allowlist,
            shields: AutoShieldConfig { mask_self: true, ..AutoShieldConfig::default() },
            app_rules: vec![AppRule {
                enabled: true,
                id: "allow-editor".into(),
                label: "Editor".into(),
                mode: RuleMode::Allow,
                matcher: AppMatch { app_id: Some("org.example.Editor".into()), ..AppMatch::default() },
                scope: RuleScope::Session,
            }],
            ..PrivacyPolicy::default()
        };
        let set = resolve_with_overlay(&allowlist_policy, &snap, &KnownWindows::default(), Some(WindowId(77)));
        assert_eq!(set.window(WindowId(77)), None, "overlay stays exempt even alongside mask_self launcher");
        assert_eq!(set.window(WindowId(94)).map(|p| p.reason), Some(ProtectionReason::SelfWindow));
        assert_eq!(set.window(WindowId(91)).map(|p| p.reason), Some(ProtectionReason::NotAllowlisted));
        assert_eq!(set.window(WindowId(92)).map(|p| p.reason), Some(ProtectionReason::ProtectedOwner));
        assert!(set.window(WindowId(93)).is_some(), "same-pid popup stays protected");

        let unknown_policy = PrivacyPolicy {
            shields: AutoShieldConfig { mask_unknown_windows: true, mask_self: true, ..AutoShieldConfig::default() },
            ..PrivacyPolicy::default()
        };
        let known = KnownWindows::seeded_from(&snapshot(vec![editor.clone()]));
        let set = resolve_with_overlay(&unknown_policy, &snap, &known, Some(WindowId(77)));
        assert_eq!(set.window(WindowId(77)), None);
        assert_eq!(set.window(WindowId(91)).map(|p| p.reason), Some(ProtectionReason::UnknownWindow));
        assert_eq!(set.window(WindowId(92)).map(|p| p.reason), Some(ProtectionReason::UnknownWindow));
        assert!(set.pending().contains(&WindowId(91)));
        assert!(set.pending().contains(&WindowId(92)));
        assert!(!set.pending().contains(&WindowId(77)));

        // 3. Bracket movement: a resized/repositioned overlay never triggers a moving-window curtain.
        let at = Instant::now();
        let bracket = [
            reading(1, at - ms(40), vec![overlay_like(77, 0, full), editor.clone()]),
            reading(2, at + ms(10), vec![overlay_like(77, 0, WindowRect::new(0, 0, 1280, 720)), editor]),
        ];
        let context = ResolveContext {
            now: at,
            pixels_at: at,
            display: &display(1, 0),
            max_snapshot_age: LIMIT,
            known_windows: &known,
            excluded_workspaces: &BTreeSet::new(),
            excluded_displays: &[],
            overlay_window: Some(WindowId(77)),
        };
        let resolved = ProtectedSet::resolve_bracket(&unknown_policy, &bracket, &context).unwrap();
        assert!(resolved.moving().is_empty());
        assert!(resolved.is_empty());
    }

    #[test]
    fn window_source_names_and_serialization_cover_all_backends() {
        for (source, expected) in [
            (WindowSource::X11, "x11"),
            (WindowSource::Sway, "sway"),
            (WindowSource::Win32, "win32"),
            (WindowSource::CoreGraphics, "core_graphics"),
        ] {
            assert_eq!(source.as_str(), expected);
            assert_eq!(serde_json::to_value(source).unwrap(), serde_json::json!(expected));
        }
    }

    #[test]
    fn shared_matching_recognizes_windows_and_macos_identities_and_recycled_ids() {
        let win_vault = WindowInfo {
            id: WindowId(0x100),
            pid: Some(42),
            executable: Some("KeePassXC.exe".into()),
            is_visible: true,
            ..WindowInfo::default()
        };
        let win_recycled = WindowInfo {
            id: WindowId(0x100),
            pid: Some(42),
            executable: Some("notepad.exe".into()),
            is_visible: true,
            ..WindowInfo::default()
        };
        let mut known = KnownWindows::default();
        known.acknowledge(&win_vault);
        assert!(known.knows(&win_vault));
        assert!(!known.knows(&win_recycled), "recycled window ID with different executable must be treated as new");

        let mac_vault = WindowInfo {
            id: WindowId(0x200),
            pid: Some(84),
            bundle_id: Some("com.1password.1password".into()),
            executable: Some("1Password".into()),
            is_visible: true,
            ..WindowInfo::default()
        };
        let mac_recycled = WindowInfo {
            id: WindowId(0x200),
            pid: Some(84),
            bundle_id: Some("com.apple.Safari".into()),
            executable: Some("1Password".into()),
            is_visible: true,
            ..WindowInfo::default()
        };
        known.acknowledge(&mac_vault);
        assert!(known.knows(&mac_vault));
        assert!(!known.knows(&mac_recycled), "recycled window ID with different bundle_id must be treated as new");

        assert!(SensitiveAppPreset::PasswordManagers.matches(&win_vault.identity()));
        assert!(SensitiveAppPreset::PasswordManagers.matches(&mac_vault.identity()));
        assert!(is_notification_window(
            WindowType::Utility,
            &WindowIdentity { bundle_id: Some("com.apple.notificationcenterui"), ..WindowIdentity::default() }
        ));
    }
}
