//! App Lens: a session shares one application window or workspace instead of the whole display,
//! and the model addresses the lens instead of the desktop (ADR-0005, "Coordinate spaces and App
//! Lens").

use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use arc_swap::ArcSwapOption;
use opendyv_protocol::{CommandBody, CommandKind};
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::PlatformError;
use crate::display::{DisplayInfo, PictureSize};
use crate::input::BlockReason;
use crate::privacy::{AppMatch, PrivacyPolicyHandle};
use crate::window_tracking::{
    ProtectedRect, Protection, WindowId, WindowInfo, WindowRect, WindowSnapshot, WindowSourceUnavailable, WindowType,
};

/// Maps the encoded frame of a lens onto the desktop rectangle it shows, with the proportional
/// mapping `DisplayInfo::resolve_frame_point` uses for a display. The rectangle is in desktop
/// coordinates and the frame in encoded pixels, so a HiDPI lens, whose encoded frame holds more
/// pixels than its logical rectangle, maps without a separate scale factor. Each transform carries
/// the revision of the lens it belongs to, and a move or resize makes a new one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LensTransform {
    revision: u64,
    rect: WindowRect,
    encoded: PictureSize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LensError {
    #[error("an App Lens needs a non-empty desktop rectangle")]
    EmptyRect,
    #[error("an App Lens needs a non-empty encoded frame")]
    EmptyFrame,
    #[error("no App Lens is active")]
    NoLens,
    #[error("the App Lens changed before this change applied")]
    Superseded,
    #[error("a portal window lens has no desktop rectangle")]
    PortalWindow,
}

impl LensTransform {
    pub fn new(revision: u64, rect: WindowRect, encoded: PictureSize) -> Result<Self, LensError> {
        if rect.is_empty() {
            return Err(LensError::EmptyRect);
        }
        if encoded.width == 0 || encoded.height == 0 {
            return Err(LensError::EmptyFrame);
        }
        Ok(Self { revision, rect, encoded })
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// The desktop rectangle the lens shows.
    pub fn rect(&self) -> WindowRect {
        self.rect
    }

    /// The size of the frame the model sees, which `Inspect` reports.
    pub fn encoded(&self) -> PictureSize {
        self.encoded
    }

    /// The desktop point under lens coordinate `(x, y)`: normalized when both lie in `[0, 1]`, as
    /// for a display, and otherwise a pixel of the encoded frame. `None` outside the frame.
    pub fn desktop_point(&self, x: f64, y: f64) -> Option<(i32, i32)> {
        if !x.is_finite() || !y.is_finite() {
            return None;
        }
        let (width, height) = (f64::from(self.encoded.width), f64::from(self.encoded.height));
        let (x, y) = if is_normalized(x, y) { (x * width, y * height) } else { (x, y) };
        self.desktop_pixel(x, y)
    }

    /// The desktop point under pixel `(x, y)` of the encoded frame, or `None` outside the frame.
    pub fn desktop_pixel(&self, x: f64, y: f64) -> Option<(i32, i32)> {
        let (width, height) = (f64::from(self.encoded.width), f64::from(self.encoded.height));
        if !(0.0..=width).contains(&x) || !(0.0..=height).contains(&y) {
            return None;
        }
        Some((
            desktop_axis(self.rect.x, x, self.encoded.width, self.rect.width),
            desktop_axis(self.rect.y, y, self.encoded.height, self.rect.height),
        ))
    }

    /// Scales an offset in encoded pixels into desktop units.
    pub fn desktop_offset(&self, dx: f64, dy: f64) -> (f64, f64) {
        (
            dx * f64::from(self.rect.width) / f64::from(self.encoded.width),
            dy * f64::from(self.rect.height) / f64::from(self.encoded.height),
        )
    }

    /// The encoded pixel that shows desktop point `(x, y)`, or `None` outside the lens.
    pub fn lens_pixel(&self, x: i32, y: i32) -> Option<(f64, f64)> {
        let (u, v) = self.lens_normalized(x, y)?;
        Some((u * f64::from(self.encoded.width), v * f64::from(self.encoded.height)))
    }

    /// The normalized lens coordinate of desktop point `(x, y)`, or `None` outside the lens.
    pub fn lens_normalized(&self, x: i32, y: i32) -> Option<(f64, f64)> {
        if !self.rect.contains(x, y) {
            return None;
        }
        let local = |at: i32, origin: i32, extent: u32| (i64::from(at) - i64::from(origin)) as f64 / f64::from(extent);
        Some((local(x, self.rect.x, self.rect.width), local(y, self.rect.y, self.rect.height)))
    }

    /// Rewrites the lens coordinates of a pointer command as coordinates on `display` that resolve
    /// to the same desktop points: absolute points become display-normalized, which every input
    /// backend and the input gate resolve alike, and relative offsets become desktop units. A
    /// point outside the lens, or outside `display`, is refused with `outside_geofence`.
    pub(crate) fn map_command(
        &self,
        cmd: &CommandBody,
        display: &DisplayInfo,
    ) -> Result<Option<CommandBody>, PlatformError> {
        if !matches!(cmd.kind, CommandKind::Move | CommandKind::Click | CommandKind::Drag) {
            return Ok(None);
        }
        let outside = || PlatformError::Blocked(BlockReason::OutsideGeofence);
        let on_display = |x: f64, y: f64| {
            let point = self.desktop_point(x, y).ok_or_else(outside)?;
            display_normalized(display, point).ok_or_else(outside)
        };
        let mut mapped = cmd.clone();
        if let (Some(x), Some(y)) = (cmd.x, cmd.y) {
            let (x, y) = if cmd.relative == Some(true) { self.desktop_offset(x, y) } else { on_display(x, y)? };
            (mapped.x, mapped.y) = (Some(x), Some(y));
        }
        for point in [&mut mapped.from, &mut mapped.to].into_iter().flatten() {
            (point.x, point.y) = on_display(point.x, point.y)?;
        }
        Ok(Some(mapped))
    }
}

fn is_normalized(x: f64, y: f64) -> bool {
    (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)
}

fn desktop_axis(origin: i32, frame: f64, frame_extent: u32, extent: u32) -> i32 {
    let max_offset = f64::from(extent - 1);
    let offset = (frame / f64::from(frame_extent) * f64::from(extent)).round().clamp(0.0, max_offset) as i64;
    (i64::from(origin) + offset).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

/// The display-normalized coordinate that `DisplayInfo::resolve_point` resolves to desktop point
/// `(x, y)`, or `None` when the point is not on `display`.
fn display_normalized(display: &DisplayInfo, (x, y): (i32, i32)) -> Option<(f64, f64)> {
    let axis = |at: i32, origin: i32, extent: u32| {
        let offset = i64::from(at) - i64::from(origin);
        (0..i64::from(extent)).contains(&offset).then(|| offset as f64 / f64::from(extent))
    };
    Some((axis(x, display.x, display.width)?, axis(y, display.y, display.height)?))
}

/// What a lens shows: one window, every window of one application, one workspace, or the window
/// the user picked in the XDG Desktop Portal's chooser, which the portal streams on its own and
/// never places on the desktop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LensTarget {
    Window(WindowId),
    App(AppMatch),
    Workspace(String),
    PortalWindow,
}

impl LensTarget {
    /// Whether `window` is the target window, a window of the target app, or a window on the
    /// target workspace. [`Lens::held`] decides which of those the lens shows.
    pub fn holds(&self, window: &WindowInfo) -> bool {
        match self {
            Self::Window(id) => window.id == *id,
            Self::App(app) => app.matches(&window.identity()),
            Self::Workspace(name) => window.workspace.as_deref() == Some(name),
            Self::PortalWindow => false,
        }
    }
}

/// What a lens shows: its target and, when `children` is set, the dialogs, menus and other child
/// windows of the windows it shows. An app lens without `children` shows only the app's
/// top-level windows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LensScope {
    pub target: LensTarget,
    pub children: bool,
}

impl From<LensTarget> for LensScope {
    fn from(target: LensTarget) -> Self {
        Self { target, children: false }
    }
}

/// What a shown lens masks in a frame: the parts of windows it does not show that lie inside it
/// and are not under a window it shows, the boxes it shows when it shows only some windows, and
/// the windows it shows that moved while the frame was captured.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LensCover {
    pub(crate) rects: Vec<ProtectedRect>,
    pub(crate) visible: Option<Vec<WindowRect>>,
    pub(crate) moving: Vec<WindowId>,
}

/// Why a lens shows nothing: its target is minimized or otherwise hidden, it closed, its workspace
/// is not shown, or it lies off the display the session captures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LensPause {
    Hidden,
    Closed,
    WorkspaceHidden,
    OffDisplay,
}

impl LensPause {
    /// The caption of the blank frame a lens paused for this reason streams.
    pub fn caption(self) -> &'static str {
        match self {
            Self::Hidden => "[LENS PAUSED: Target window hidden]",
            Self::Closed => "[LENS PAUSED: Target window closed]",
            Self::WorkspaceHidden => "[LENS PAUSED: Workspace not shown]",
            Self::OffDisplay => "[LENS PAUSED: Target off this display]",
        }
    }
}

/// Where a lens's target is in a window snapshot: unknown, on a desktop rectangle, or nowhere it
/// can be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LensStep {
    Keep,
    Show(WindowRect),
    Pause(LensPause),
}

/// Where a lens's frame lies on the desktop: on a known rectangle, nowhere the session can tell,
/// as for a portal window stream, or nowhere at all while the lens is paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LensView {
    Anchored(LensTransform),
    Unanchored(PictureSize),
    Paused(LensPause),
}

/// Where an active App Lens came from: a command-line flag or a saved privacy profile.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LensSource {
    Flag,
    Profile,
}

impl LensSource {
    pub fn name(self) -> &'static str {
        match self {
            Self::Flag => "flag",
            Self::Profile => "profile",
        }
    }

    fn encode(source: Option<Self>) -> u8 {
        match source {
            None => 0,
            Some(Self::Flag) => 1,
            Some(Self::Profile) => 2,
        }
    }

    fn decode(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::Flag),
            2 => Some(Self::Profile),
            _ => None,
        }
    }
}

/// One state of a session's lens. A paused lens has no transform, and every input command but
/// `release` is refused with `lens_paused` until it shows its target again. An unanchored lens
/// streams its target but cannot place it on the desktop, so it has no transform either, and
/// every input command but `release` is refused with `lens_unanchored` for as long as it lasts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Lens {
    scope: LensScope,
    source: Option<LensSource>,
    revision: u64,
    view: LensView,
}

impl Lens {
    pub fn target(&self) -> &LensTarget {
        &self.scope.target
    }

    pub fn scope(&self) -> &LensScope {
        &self.scope
    }

    pub fn source(&self) -> Option<LensSource> {
        self.source
    }

    /// Which of `windows`, a snapshot's windows from the top of the stack down, the lens shows: the
    /// target window, the app's top-level windows, or the workspace's windows, and with
    /// `children` every window transient for one it shows and every popup of a process it shows.
    /// A top-level window is a normal window that is not transient for another and not
    /// override-redirect; dialogs, utility windows, menus and every other kind are children.
    pub fn held(&self, windows: &[WindowInfo]) -> Vec<bool> {
        let is_child = |window: &WindowInfo| {
            window.window_type != WindowType::Normal || window.transient_for.is_some() || window.is_popup()
        };
        let LensScope { target, children } = &self.scope;
        let mut held: Vec<bool> = windows
            .iter()
            .map(|window| {
                target.holds(window) && (*children || !matches!(target, LensTarget::App(_)) || !is_child(window))
            })
            .collect();
        if !*children {
            return held;
        }
        loop {
            let owned: Vec<usize> = (0..windows.len())
                .filter(|&index| !held[index] && is_child(&windows[index]))
                .filter(|&index| {
                    let child = &windows[index];
                    windows.iter().zip(&held).any(|(owner, &shown)| {
                        shown
                            && (child.transient_for == Some(owner.id)
                                || (child.is_popup() && child.pid.is_some() && child.pid == owner.pid))
                    })
                })
                .collect();
            if owned.is_empty() {
                return held;
            }
            for index in owned {
                held[index] = true;
            }
        }
    }

    /// Whether the lens shows `window`, read against the snapshot `windows` it comes from.
    pub fn holds_in(&self, window: &WindowInfo, windows: &[WindowInfo]) -> bool {
        windows.iter().zip(self.held(windows)).any(|(listed, held)| held && listed.id == window.id)
    }

    /// Where `snapshot` shows the workspace a workspace lens targets: the bounds of every output
    /// the snapshot lists it as shown on, empty when it lists none, and `None` for a window or
    /// app lens.
    pub(crate) fn workspace_bounds(&self, snapshot: &WindowSnapshot) -> Option<Vec<WindowRect>> {
        match self.target() {
            LensTarget::Workspace(name) => Some(
                snapshot
                    .shown_workspaces()
                    .iter()
                    .filter(|shown| shown.name == *name)
                    .map(|shown| shown.bounds)
                    .collect(),
            ),
            _ => None,
        }
    }

    /// What the lens masks in pixels captured over `snapshots` inside desktop `area`. Every
    /// snapshot must hold window positions and be no older than `limit` at `pixels_at`, or the
    /// frame fails closed. A window the lens does not show is masked wherever no window it shows
    /// lies above it, in any snapshot: what shows through a translucent window the lens shows is
    /// part of that window's picture, and a window the policy protects stays masked by the
    /// policy. A snapshot that cannot list popups, as on sway, could miss a menu or tooltip that
    /// a window opens anywhere on its output, so each shown workspace touched by a window the lens
    /// does not show is masked, or the whole lens when that window touches none. The same goes
    /// for the windows a window or app lens shows unless its scope takes in their children, so
    /// such a lens needs `children` on a tracker without popups. Windows the lens shows that
    /// differ across the snapshots count as moving, and so does any other window whose positions
    /// across the snapshots span part of the lens, since the pixels could have caught it between
    /// them. The session's own `overlay` window, which draws the annotations, is left out. A
    /// workspace lens masks every part of the lens outside the outputs a snapshot lists its
    /// workspace as shown on.
    pub(crate) fn cover(
        &self,
        area: WindowRect,
        snapshots: &[Arc<WindowSnapshot>],
        pixels_at: Instant,
        limit: Duration,
        overlay: Option<WindowId>,
    ) -> Result<LensCover, WindowSourceUnavailable> {
        let mut cover = LensCover::default();
        let mut first: Option<Vec<(WindowId, WindowRect)>> = None;
        let mut others: Vec<(WindowId, WindowRect, WindowRect, bool)> = Vec::new();
        let hides_children = !self.scope.children && !matches!(self.target(), LensTarget::Workspace(_));
        for snapshot in snapshots {
            snapshot.check_fresh(pixels_at, limit)?;
            for rect in self.workspace_bounds(snapshot).map_or_else(Vec::new, |shown| area.uncovered(&shown)) {
                let outside = ProtectedRect { rect, window: None, protection: Protection::outside_lens() };
                if !cover.rects.contains(&outside) {
                    cover.rects.push(outside);
                }
            }
            let windows = snapshot.windows();
            let popups_reach = |window: &WindowInfo| {
                let outputs: Vec<WindowRect> = snapshot
                    .shown_workspaces()
                    .iter()
                    .map(|workspace| workspace.bounds)
                    .filter(|output| output.intersection_area(&window.bounds) > 0)
                    .collect();
                let outputs = if outputs.is_empty() { vec![area] } else { outputs };
                outputs.iter().filter_map(|output| output.intersection(&area)).collect::<Vec<_>>()
            };
            let mut above = Vec::new();
            let mut shown = Vec::new();
            for (window, held) in windows.iter().zip(self.held(windows)) {
                if !window.is_shown() || overlay == Some(window.id) {
                    continue;
                }
                let mut masked = Vec::new();
                if held {
                    shown.push((window.id, window.bounds));
                    above.push(window.bounds);
                    if hides_children && !snapshot.popups_known() {
                        masked = popups_reach(window);
                    }
                } else {
                    match others.iter_mut().find(|(id, ..)| *id == window.id) {
                        Some((_, seen, span, moved)) => {
                            *moved |= *seen != window.bounds;
                            *span = span.hull(&window.bounds);
                        }
                        None => others.push((window.id, window.bounds, window.bounds, false)),
                    }
                    masked.extend(
                        window.bounds.intersection(&area).map(|inside| inside.uncovered(&above)).into_iter().flatten(),
                    );
                    if !snapshot.popups_known() {
                        masked.extend(popups_reach(window));
                    }
                }
                for rect in masked {
                    let protected =
                        ProtectedRect { rect, window: Some(window.id), protection: Protection::outside_lens() };
                    if !cover.rects.contains(&protected) {
                        cover.rects.push(protected);
                    }
                }
            }
            shown.sort_unstable_by_key(|&(id, _)| id);
            match &first {
                None => first = Some(shown),
                Some(earlier) if *earlier != shown => {
                    for (id, _) in earlier.iter().chain(&shown) {
                        if !cover.moving.contains(id) {
                            cover.moving.push(*id);
                        }
                    }
                }
                Some(_) => {}
            }
        }
        let shown = first.ok_or(WindowSourceUnavailable::Missing)?;
        for (id, _, span, moved) in others {
            if moved && span.intersection(&area).is_some() && !cover.moving.contains(&id) {
                cover.moving.push(id);
            }
        }
        if !matches!(self.target(), LensTarget::Workspace(_)) {
            cover.visible = Some(shown.iter().filter_map(|(_, bounds)| bounds.intersection(&area)).collect());
        }
        Ok(cover)
    }

    /// Where `snapshot` puts what the lens shows on `display`: the hull of the shown windows it
    /// targets, with their children when its scope takes them in, or of the outputs that show its
    /// workspace, clipped to `display`. A snapshot without fresh window positions keeps the lens as
    /// it is, since the capture fails closed on it anyway, and a target that is gone, hidden,
    /// minimized, on a workspace not shown or off `display` pauses it.
    pub fn follow(&self, snapshot: &WindowSnapshot, display: WindowRect, now: Instant, limit: Duration) -> LensStep {
        if matches!(self.target(), LensTarget::PortalWindow) || snapshot.check_fresh(now, limit).is_err() {
            return LensStep::Keep;
        }
        let rects = match self.workspace_bounds(snapshot) {
            Some(outputs) if outputs.is_empty() => return LensStep::Pause(LensPause::WorkspaceHidden),
            Some(outputs) => outputs,
            None => {
                let windows = snapshot.windows();
                let held: Vec<&WindowInfo> = windows
                    .iter()
                    .zip(self.held(windows))
                    .filter(|&(_, held)| held)
                    .map(|(window, _)| window)
                    .collect();
                let targets: Vec<&&WindowInfo> = held.iter().filter(|window| self.target().holds(window)).collect();
                if targets.is_empty() {
                    return LensStep::Pause(LensPause::Closed);
                }
                if !targets.iter().any(|window| window.is_shown() && !window.bounds.is_empty()) {
                    return LensStep::Pause(LensPause::Hidden);
                }
                held.iter()
                    .filter(|window| window.is_shown() && !window.bounds.is_empty())
                    .map(|window| window.bounds)
                    .collect()
            }
        };
        rects
            .into_iter()
            .reduce(|hull, rect| hull.hull(&rect))
            .and_then(|hull| hull.intersection(&display))
            .map_or(LensStep::Pause(LensPause::OffDisplay), LensStep::Show)
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn transform(&self) -> Option<&LensTransform> {
        match &self.view {
            LensView::Anchored(transform) => Some(transform),
            LensView::Unanchored(_) | LensView::Paused(_) => None,
        }
    }

    pub fn is_paused(&self) -> bool {
        matches!(self.view, LensView::Paused(_))
    }

    /// Whether the lens streams a target it cannot place on the desktop, so it takes no input.
    pub fn is_unanchored(&self) -> bool {
        matches!(self.view, LensView::Unanchored(_))
    }

    /// The size of the frame the model sees while the lens shows its target, anchored or not.
    pub fn encoded(&self) -> Option<PictureSize> {
        match self.view {
            LensView::Anchored(transform) => Some(transform.encoded()),
            LensView::Unanchored(encoded) => Some(encoded),
            LensView::Paused(_) => None,
        }
    }

    /// Why the lens is paused, or `None` while it shows its target.
    pub fn pause_reason(&self) -> Option<LensPause> {
        match self.view {
            LensView::Paused(reason) => Some(reason),
            LensView::Anchored(_) | LensView::Unanchored(_) => None,
        }
    }
}

/// Lens revisions, unique across every slot in the process, so a frame or command from one
/// session's lens never passes for another's.
static REVISIONS: AtomicU64 = AtomicU64::new(0);

pub(crate) type LensReleaseHook = dyn Fn(u64) + Send + Sync;

/// Marks that a live (non-dry-run) input executor is attached to a [`LensSlot`], so full-desktop
/// or switched-lens capture stays curtained after `clear()` / `switch_to()` until the executor
/// finishes releasing any held keys and buttons.
pub(crate) struct LensInputGuard {
    slot: Arc<LensSlot>,
}

impl Drop for LensInputGuard {
    fn drop(&mut self) {
        self.slot.live_inputs.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Holds a session's lens. Readers load the current `Arc<Lens>` without a lock. Every change
/// swaps in a whole new state with a new revision, so a reader never sees a transform from one
/// revision with the target or pause state of another, and a command mapped with one revision is
/// refused once another is current. [`Self::subscribe`] wakes on every change, and
/// [`Self::pauses`] counts the pauses and live transitions a subscriber may have missed between
/// wakes. Once a slot shows a portal window it stays on it: it can pause, but never clears or
/// takes a desktop rectangle, so its input stays refused for as long as the session lasts.
pub struct LensSlot {
    changing: Mutex<()>,
    current: ArcSwapOption<Lens>,
    portal: AtomicBool,
    portal_source: AtomicU8,
    pauses: AtomicU64,
    transition_pause: AtomicU64,
    released_pauses: AtomicU64,
    live_inputs: AtomicUsize,
    in_transition: AtomicUsize,
    before_transition: Mutex<Vec<Weak<LensReleaseHook>>>,
    policy: Option<PrivacyPolicyHandle>,
    changes: watch::Sender<Option<Arc<Lens>>>,
}

/// Keeps capture curtained and input blocked until a coordinated live privacy policy and lens
/// update (including any rollback) finishes.
#[derive(Debug)]
pub struct LensTransitionGuard {
    slot: Arc<LensSlot>,
}

impl Drop for LensTransitionGuard {
    fn drop(&mut self) {
        self.slot.in_transition.fetch_sub(1, Ordering::SeqCst);
        self.slot.raise_protect_epoch();
    }
}

impl fmt::Debug for LensSlot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LensSlot")
            .field("current", &self.current.load())
            .field("portal", &self.portal.load(Ordering::Relaxed))
            .field("pauses", &self.pauses.load(Ordering::Relaxed))
            .field("transition_pause", &self.transition_pause.load(Ordering::Relaxed))
            .field("released_pauses", &self.released_pauses.load(Ordering::Relaxed))
            .field("live_inputs", &self.live_inputs.load(Ordering::Relaxed))
            .field("in_transition", &self.in_transition.load(Ordering::Relaxed))
            .finish()
    }
}

impl Default for LensSlot {
    fn default() -> Self {
        Self::new_inner(None)
    }
}

impl LensSlot {
    pub(crate) fn with_policy(policy: PrivacyPolicyHandle) -> Self {
        Self::new_inner(Some(policy))
    }

    fn new_inner(policy: Option<PrivacyPolicyHandle>) -> Self {
        Self {
            changing: Mutex::default(),
            current: ArcSwapOption::empty(),
            portal: AtomicBool::new(false),
            portal_source: AtomicU8::new(0),
            pauses: AtomicU64::new(0),
            transition_pause: AtomicU64::new(0),
            released_pauses: AtomicU64::new(0),
            live_inputs: AtomicUsize::new(0),
            in_transition: AtomicUsize::new(0),
            before_transition: Mutex::default(),
            policy,
            changes: watch::channel(None).0,
        }
    }

    fn raise_protect_epoch(&self) {
        if let Some(policy) = &self.policy {
            policy.health().raise_protect_epoch();
        }
    }

    pub fn load(&self) -> Option<Arc<Lens>> {
        self.current.load_full()
    }

    /// Curtains capture and blocks input while a live profile or lens change updates both the
    /// privacy policy and the active lens, releasing only when the returned guard drops.
    pub fn begin_transition(self: &Arc<Self>) -> LensTransitionGuard {
        self.in_transition.fetch_add(1, Ordering::SeqCst);
        self.raise_protect_epoch();
        LensTransitionGuard { slot: Arc::clone(self) }
    }

    /// Whether a coordinated live profile and lens update is currently in progress.
    pub fn in_transition(&self) -> bool {
        self.in_transition.load(Ordering::SeqCst) > 0
    }

    /// Records the source (`flag` or `profile`) for a portal window lens before capture installs
    /// its first unanchored frame.
    pub fn set_portal_source(&self, source: Option<LensSource>) {
        self.portal_source.store(LensSource::encode(source), Ordering::SeqCst);
    }

    /// Points the lens at `scope`, showing desktop `rect` as an `encoded` frame. It replaces any
    /// lens the session had.
    pub fn show(
        &self,
        scope: impl Into<LensScope>,
        rect: WindowRect,
        encoded: PictureSize,
    ) -> Result<Arc<Lens>, LensError> {
        self.show_with_source(scope, rect, encoded, None)
    }

    /// Like [`Self::show`], also recording whether the lens came from a CLI flag or saved profile.
    pub fn show_with_source(
        &self,
        scope: impl Into<LensScope>,
        rect: WindowRect,
        encoded: PictureSize,
        source: Option<LensSource>,
    ) -> Result<Arc<Lens>, LensError> {
        let scope = scope.into();
        if scope.target == LensTarget::PortalWindow {
            return Err(LensError::PortalWindow);
        }
        self.swap(None, |revision, _| {
            if self.portal.load(Ordering::SeqCst) {
                return Err(LensError::PortalWindow);
            }
            Ok(Lens { scope, source, revision, view: LensView::Anchored(LensTransform::new(revision, rect, encoded)?) })
        })
    }

    /// Atomically attaches a live input executor and its pre-transition release hook under
    /// `self.changing`, serialized with `clear()` / `switch_to()`. Transitions that occurred while
    /// no live executor was attached do not arm `transition_pause`, so startup capture never gets
    /// trapped in a curtain, while any real outstanding release from an already-attached executor
    /// remains pending. Returns the guard and the pause count observed at registration.
    pub(crate) fn register_live_input(self: &Arc<Self>, hook: &Arc<LensReleaseHook>) -> (LensInputGuard, u64) {
        let _changing = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        let mut hooks = self.before_transition.lock().unwrap_or_else(|e| e.into_inner());
        hooks.retain(|h| h.strong_count() > 0);
        hooks.push(Arc::downgrade(hook));
        drop(hooks);
        self.live_inputs.fetch_add(1, Ordering::SeqCst);
        let pauses = self.pauses.load(Ordering::SeqCst);
        (LensInputGuard { slot: Arc::clone(self) }, pauses)
    }

    fn notify_before_transition(&self, pause: u64) {
        let hooks = self.before_transition.lock().unwrap_or_else(|e| e.into_inner()).clone();
        for hook in hooks.iter().filter_map(Weak::upgrade) {
            hook(pause);
        }
    }

    pub(crate) fn ack_release(&self, pause: u64) {
        self.released_pauses.fetch_max(pause, Ordering::SeqCst);
    }

    /// True after a live `clear()` or `switch_to()` while a live input executor has not yet
    /// confirmed that held keys and buttons from the previous lens have been released.
    pub fn release_pending(&self) -> bool {
        self.live_inputs.load(Ordering::SeqCst) > 0
            && self.released_pauses.load(Ordering::SeqCst) < self.transition_pause.load(Ordering::SeqCst)
    }

    /// Switches an already running session onto `scope` at `rect`/`encoded`, queuing a release of
    /// any held input before installing the new lens, invalidating queued pre-transition video
    /// frames synchronously via `protect_epoch`, and keeping capture curtained until release
    /// finishes.
    pub fn switch_to(
        &self,
        scope: impl Into<LensScope>,
        rect: WindowRect,
        encoded: PictureSize,
    ) -> Result<Arc<Lens>, LensError> {
        self.switch_to_with_source(scope, rect, encoded, None)
    }

    /// Like [`Self::switch_to`], also recording whether the lens came from a CLI flag or saved
    /// profile.
    pub fn switch_to_with_source(
        &self,
        scope: impl Into<LensScope>,
        rect: WindowRect,
        encoded: PictureSize,
        source: Option<LensSource>,
    ) -> Result<Arc<Lens>, LensError> {
        let scope = scope.into();
        if scope.target == LensTarget::PortalWindow {
            return Err(LensError::PortalWindow);
        }
        let _changing = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        if self.portal.load(Ordering::SeqCst) {
            return Err(LensError::PortalWindow);
        }
        let revision = REVISIONS.fetch_add(1, Ordering::Relaxed) + 1;
        let lens = Arc::new(Lens {
            scope,
            source,
            revision,
            view: LensView::Anchored(LensTransform::new(revision, rect, encoded)?),
        });
        let pause = self.pauses.fetch_add(1, Ordering::SeqCst) + 1;
        if self.live_inputs.load(Ordering::SeqCst) > 0 {
            self.transition_pause.fetch_max(pause, Ordering::SeqCst);
            self.notify_before_transition(pause);
        }
        self.current.store(Some(Arc::clone(&lens)));
        self.raise_protect_epoch();
        self.changes.send_replace(Some(Arc::clone(&lens)));
        Ok(lens)
    }

    /// Atomically switches a running session directly onto a paused desktop lens (for example,
    /// when a live profile switch selects a lens whose target is currently hidden or off-display),
    /// releasing held input and raising `protect_epoch` without ever exposing an uncropped frame.
    pub fn switch_to_paused_with_source(
        &self,
        scope: impl Into<LensScope>,
        reason: LensPause,
        source: Option<LensSource>,
    ) -> Result<Arc<Lens>, LensError> {
        let scope = scope.into();
        if scope.target == LensTarget::PortalWindow {
            return Err(LensError::PortalWindow);
        }
        let _changing = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        if self.portal.load(Ordering::SeqCst) {
            return Err(LensError::PortalWindow);
        }
        let revision = REVISIONS.fetch_add(1, Ordering::Relaxed) + 1;
        let lens = Arc::new(Lens { scope, source, revision, view: LensView::Paused(reason) });
        let pause = self.pauses.fetch_add(1, Ordering::SeqCst) + 1;
        if self.live_inputs.load(Ordering::SeqCst) > 0 {
            self.transition_pause.fetch_max(pause, Ordering::SeqCst);
            self.notify_before_transition(pause);
        }
        self.current.store(Some(Arc::clone(&lens)));
        self.raise_protect_epoch();
        self.changes.send_replace(Some(Arc::clone(&lens)));
        Ok(lens)
    }

    /// Points the lens at the window a portal window stream shows, as an `encoded` frame. The
    /// portal never says where that window is, so the lens is unanchored: it takes no input. It
    /// replaces any lens the session had.
    pub fn show_portal_window(&self, encoded: PictureSize) -> Result<Arc<Lens>, LensError> {
        self.unanchored_from(None, encoded)
    }

    /// Moves or resizes the lens on its target. A paused lens shows its target again.
    pub fn reshape(&self, rect: WindowRect, encoded: PictureSize) -> Result<Arc<Lens>, LensError> {
        self.reshape_from(None, rect, encoded)
    }

    /// Pauses the lens for `reason`. It never widens to the display while paused.
    pub fn pause(&self, reason: LensPause) -> Result<Arc<Lens>, LensError> {
        self.pause_from(None, reason)
    }

    /// [`Self::reshape`], refused with `Superseded` unless the lens is still at revision `seen`.
    pub(crate) fn reshape_from(
        &self,
        seen: Option<u64>,
        rect: WindowRect,
        encoded: PictureSize,
    ) -> Result<Arc<Lens>, LensError> {
        self.swap(seen, |revision, current| {
            let current = current.ok_or(LensError::NoLens)?;
            let scope = current.scope.clone();
            if scope.target == LensTarget::PortalWindow {
                return Err(LensError::PortalWindow);
            }
            Ok(Lens {
                scope,
                source: current.source,
                revision,
                view: LensView::Anchored(LensTransform::new(revision, rect, encoded)?),
            })
        })
    }

    /// [`Self::show_portal_window`], refused with `Superseded` unless the lens is still at
    /// revision `seen`. `None` replaces whatever lens the slot holds.
    pub(crate) fn unanchored_from(&self, seen: Option<u64>, encoded: PictureSize) -> Result<Arc<Lens>, LensError> {
        if encoded.width == 0 || encoded.height == 0 {
            return Err(LensError::EmptyFrame);
        }
        self.swap(seen, |revision, current| {
            self.portal.store(true, Ordering::SeqCst);
            let source = current
                .and_then(|lens| lens.source)
                .or_else(|| LensSource::decode(self.portal_source.load(Ordering::SeqCst)));
            Ok(Lens { scope: LensTarget::PortalWindow.into(), source, revision, view: LensView::Unanchored(encoded) })
        })
    }

    /// [`Self::pause`], refused with `Superseded` unless the lens is still at revision `seen`.
    pub(crate) fn pause_from(&self, seen: Option<u64>, reason: LensPause) -> Result<Arc<Lens>, LensError> {
        self.swap(seen, |revision, current| {
            let current = current.ok_or(LensError::NoLens)?;
            Ok(Lens { scope: current.scope.clone(), source: current.source, revision, view: LensView::Paused(reason) })
        })
    }

    /// Ends the lens, so the session shares and addresses its whole display again. A slot that
    /// shows a portal window keeps it, since its capture still streams the window. Clearing an
    /// active lens queues an immediate release of held input before clearing the slot and keeps
    /// capture curtained until release finishes.
    pub fn clear(&self) {
        let _changing = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        if self.portal.load(Ordering::SeqCst) {
            tracing::warn!("A portal window lens stays on its window for as long as the session lasts");
            return;
        }
        if self.current.load().is_none() {
            self.changes.send_replace(None);
            return;
        }
        let pause = self.pauses.fetch_add(1, Ordering::SeqCst) + 1;
        if self.live_inputs.load(Ordering::SeqCst) > 0 {
            self.transition_pause.fetch_max(pause, Ordering::SeqCst);
            self.notify_before_transition(pause);
        }
        self.current.store(None);
        self.raise_protect_epoch();
        self.changes.send_replace(None);
    }

    /// The lens the slot holds, starting with the current one. A receiver sees only the newest
    /// lens, so a pause and a resume between two of its wakes show as the resume alone.
    pub fn subscribe(&self) -> watch::Receiver<Option<Arc<Lens>>> {
        self.changes.subscribe()
    }

    /// How many times the lens has paused or become unanchored, counted once that lens is current
    /// and before the change is published. A subscriber releases held input for each.
    pub fn pauses(&self) -> u64 {
        self.pauses.load(Ordering::SeqCst)
    }

    fn swap(
        &self,
        seen: Option<u64>,
        next: impl FnOnce(u64, Option<&Lens>) -> Result<Lens, LensError>,
    ) -> Result<Arc<Lens>, LensError> {
        let _changing = self.changing.lock().unwrap_or_else(|e| e.into_inner());
        let current = self.current.load_full();
        if seen.is_some_and(|seen| current.as_ref().map(|lens| lens.revision) != Some(seen)) {
            return Err(LensError::Superseded);
        }
        let revision = REVISIONS.fetch_add(1, Ordering::Relaxed) + 1;
        let lens = Arc::new(next(revision, current.as_deref())?);
        let prev_rect = current.as_deref().and_then(|c| c.transform().map(LensTransform::rect));
        let next_rect = lens.transform().map(LensTransform::rect);
        let view_changed = current.as_deref().map(Lens::scope) != Some(lens.scope()) || prev_rect != next_rect;
        let newly_unanchored = lens.is_unanchored() && !current.as_deref().is_some_and(Lens::is_unanchored);
        let tightening = lens.is_paused() || newly_unanchored;
        if tightening {
            self.pauses.fetch_add(1, Ordering::SeqCst);
        }
        self.current.store(Some(Arc::clone(&lens)));
        if tightening || view_changed {
            self.raise_protect_epoch();
        }
        self.changes.send_replace(Some(Arc::clone(&lens)));
        Ok(lens)
    }
}

#[cfg(test)]
mod tests {
    use opendyv_protocol::{CommandPoint, parse_dsl_line};

    use super::*;

    fn display(x: i32, y: i32, width: u32, height: u32, scale_factor: f32) -> DisplayInfo {
        DisplayInfo { id: 1, name: "Test".into(), x, y, width, height, scale_factor, is_primary: true }
    }

    fn transform(revision: u64, rect: (i32, i32, u32, u32), encoded: (u32, u32)) -> LensTransform {
        let rect = WindowRect::new(rect.0, rect.1, rect.2, rect.3);
        LensTransform::new(revision, rect, PictureSize { width: encoded.0, height: encoded.1 }).unwrap()
    }

    /// Every desktop point of a grid over the lens, its edges and corners included.
    fn grid(rect: WindowRect) -> Vec<(i32, i32)> {
        let axis = |origin: i32, extent: u32| {
            let last = extent as i32 - 1;
            let mut steps: Vec<i32> = (0..=last).step_by((extent as usize / 7).max(1)).collect();
            steps.extend([1, last - 1, last]);
            steps.into_iter().filter(move |step| (0..=last).contains(step)).map(move |step| origin + step)
        };
        axis(rect.x, rect.width).flat_map(|x| axis(rect.y, rect.height).map(move |y| (x, y))).collect()
    }

    #[track_caller]
    fn assert_round_trips(lens: &LensTransform) {
        for (x, y) in grid(lens.rect()) {
            let (u, v) = lens.lens_normalized(x, y).unwrap();
            assert_eq!(lens.desktop_point(u, v), Some((x, y)), "normalized ({u}, {v}) of ({x}, {y}) in {lens:?}");
            let (px, py) = lens.lens_pixel(x, y).unwrap();
            if is_normalized(px, py) {
                continue;
            }
            assert_eq!(lens.desktop_point(px, py), Some((x, y)), "pixel ({px}, {py}) of ({x}, {y}) in {lens:?}");
        }
    }

    #[test]
    fn lens_coordinates_round_trip_at_any_origin_scale_and_size() {
        let lenses = [
            transform(1, (0, 0, 800, 600), (800, 600)),
            transform(2, (1337, 211, 640, 480), (640, 480)),
            transform(3, (-300, -40, 500, 300), (500, 300)),
            transform(4, (2120, 160, 1000, 700), (1000, 700)),
            transform(5, (2120, 160, 640, 400), (1280, 800)),
            transform(6, (210, 95, 800, 500), (1000, 624)),
            transform(7, (1920, 0, 1700, 900), (1280, 678)),
            transform(8, (50, 75, 333, 217), (998, 650)),
        ];
        for lens in &lenses {
            assert_round_trips(lens);
        }
    }

    #[test]
    fn a_hidpi_lens_maps_each_logical_point_to_the_encoded_pixels_that_show_it() {
        let lens = transform(1, (2120, 160, 640, 400), (1280, 800));
        assert_eq!(lens.lens_pixel(2120, 160), Some((0.0, 0.0)));
        assert_eq!(lens.lens_pixel(2121, 161), Some((2.0, 2.0)));
        assert_eq!(lens.lens_pixel(2759, 559), Some((1278.0, 798.0)));
        assert_eq!(lens.desktop_point(2.0, 2.0), Some((2121, 161)));
        assert_eq!(lens.desktop_point(640.0, 400.0), Some((2440, 360)));
        assert_eq!(lens.desktop_point(1280.0, 800.0), Some((2759, 559)));
        assert_eq!(lens.desktop_point(0.5, 0.5), Some((2440, 360)));
        assert_eq!(lens.desktop_offset(10.0, -6.0), (5.0, -3.0));
    }

    #[test]
    fn the_same_lens_coordinate_follows_its_window_across_moves_and_resizes() {
        let slot = LensSlot::default();
        let target = LensTarget::Window(WindowId(7));
        let first = slot
            .show(target.clone(), WindowRect::new(300, 200, 800, 600), PictureSize { width: 800, height: 600 })
            .unwrap();
        let moved =
            slot.reshape(WindowRect::new(1300, 450, 800, 600), PictureSize { width: 800, height: 600 }).unwrap();
        let resized =
            slot.reshape(WindowRect::new(1300, 450, 1200, 700), PictureSize { width: 1200, height: 700 }).unwrap();
        let scaled =
            slot.reshape(WindowRect::new(1300, 450, 1200, 700), PictureSize { width: 960, height: 560 }).unwrap();
        assert!(first.revision() < moved.revision() && moved.revision() < resized.revision());
        assert!(resized.revision() < scaled.revision());
        assert!([&first, &moved, &resized, &scaled].iter().all(|lens| lens.target() == &target));

        let at = |lens: &Lens, x: f64, y: f64| lens.transform().unwrap().desktop_point(x, y);
        assert_eq!(at(&first, 40.0, 30.0), Some((340, 230)));
        assert_eq!(at(&moved, 40.0, 30.0), Some((1340, 480)));
        assert_eq!(at(&resized, 40.0, 30.0), Some((1340, 480)));
        assert_eq!(at(&scaled, 40.0, 30.0), Some((1350, 488)));
        assert_eq!(at(&first, 0.5, 0.5), Some((700, 500)));
        assert_eq!(at(&moved, 0.5, 0.5), Some((1700, 750)));
        assert_eq!(at(&resized, 0.5, 0.5), Some((1900, 800)));
        assert_eq!(at(&scaled, 0.5, 0.5), Some((1900, 800)));
        for lens in [&first, &moved, &resized, &scaled] {
            assert_round_trips(lens.transform().unwrap());
        }
        assert_eq!(slot.load().as_deref(), Some(&*scaled));
    }

    #[test]
    fn coordinates_outside_the_lens_have_no_desktop_point() {
        let lens = transform(1, (300, 200, 800, 600), (400, 300));
        for (x, y) in [
            (-1.0, 10.0),
            (10.0, -0.5),
            (400.5, 10.0),
            (10.0, 300.01),
            (1.5, -0.1),
            (f64::NAN, 10.0),
            (10.0, f64::INFINITY),
            (f64::NEG_INFINITY, 0.5),
        ] {
            assert_eq!(lens.desktop_point(x, y), None, "({x}, {y})");
        }
        assert_eq!(lens.desktop_point(400.0, 300.0), Some((1099, 799)));
        assert_eq!(lens.desktop_point(1.0, 1.0), Some((1099, 799)));
        for (x, y) in [(299, 200), (300, 199), (1100, 500), (500, 800)] {
            assert_eq!(lens.lens_pixel(x, y), None, "({x}, {y})");
        }
    }

    #[test]
    fn a_lens_needs_a_rectangle_and_a_frame() {
        let rect = WindowRect::new(0, 0, 10, 10);
        let frame = PictureSize { width: 10, height: 10 };
        assert_eq!(LensTransform::new(1, WindowRect::new(0, 0, 0, 10), frame), Err(LensError::EmptyRect));
        assert_eq!(LensTransform::new(1, rect, PictureSize { width: 10, height: 0 }), Err(LensError::EmptyFrame));
        let slot = LensSlot::default();
        assert_eq!(slot.reshape(rect, frame), Err(LensError::NoLens));
        assert_eq!(slot.pause(LensPause::Hidden), Err(LensError::NoLens));
        assert_eq!(
            slot.show(LensTarget::Window(WindowId(1)), rect, PictureSize { width: 0, height: 0 }).map(|_| ()),
            Err(LensError::EmptyFrame)
        );
        assert_eq!(slot.load(), None);
    }

    #[test]
    fn a_paused_lens_keeps_its_target_and_resumes_with_a_new_revision() {
        let slot = LensSlot::default();
        let target = LensTarget::Workspace("mail".into());
        let rect = WindowRect::new(0, 0, 100, 100);
        let frame = PictureSize { width: 100, height: 100 };
        let shown = slot.show(target.clone(), rect, frame).unwrap();
        let paused = slot.pause(LensPause::Hidden).unwrap();
        assert!(paused.is_paused());
        assert_eq!((paused.target(), paused.transform()), (&target, None));
        assert!(paused.revision() > shown.revision());
        let resumed = slot.reshape(rect, frame).unwrap();
        assert!(resumed.revision() > paused.revision());
        assert_eq!(resumed.transform().map(LensTransform::revision), Some(resumed.revision()));
        slot.clear();
        assert_eq!(slot.load(), None);
        let again = slot.show(target, rect, frame).unwrap();
        assert!(again.revision() > resumed.revision(), "a cleared lens never reuses a revision");
    }

    #[test]
    fn a_new_slot_never_reuses_another_slots_revision() {
        let rect = WindowRect::new(0, 0, 100, 100);
        let frame = PictureSize { width: 100, height: 100 };
        let show = |slot: &LensSlot| slot.show(LensTarget::Window(WindowId(1)), rect, frame).unwrap().revision();
        let (first, replacement) = (LensSlot::default(), LensSlot::default());
        assert_ne!(show(&first), show(&replacement));
    }

    #[test]
    fn each_lens_target_holds_only_its_own_windows() {
        let window = |id: u64, workspace: Option<&str>| WindowInfo {
            id: WindowId(id),
            workspace: workspace.map(str::to_owned),
            ..WindowInfo::default()
        };
        let of = |id: u64, app: &str| WindowInfo { app_id: Some(app.into()), ..window(id, None) };
        let by_app = LensTarget::App(AppMatch { app_id: Some("org.example.Mail".into()), ..AppMatch::default() });
        assert!(by_app.holds(&of(3, "org.example.Mail")));
        assert!(by_app.holds(&of(8, "org.example.Mail")), "a second window or dialog of the app");
        assert!(!by_app.holds(&of(4, "org.example.Editor")));
        assert!(!by_app.holds(&window(5, None)));
        assert!(
            !LensTarget::App(AppMatch::default()).holds(&of(3, "org.example.Mail")),
            "an empty matcher holds nothing"
        );
        let by_window = LensTarget::Window(WindowId(3));
        assert!(by_window.holds(&window(3, None)));
        assert!(!by_window.holds(&window(4, None)));
        let by_workspace = LensTarget::Workspace("2".into());
        assert!(by_workspace.holds(&window(9, Some("2"))));
        assert!(!by_workspace.holds(&window(9, Some("3"))));
        assert!(!by_workspace.holds(&window(9, None)));
    }

    #[test]
    fn a_lens_shows_child_windows_only_when_its_scope_asks_for_them() {
        let window = |id: u64, app: Option<&str>, pid: u32| WindowInfo {
            id: WindowId(id),
            app_id: app.map(str::to_owned),
            pid: Some(pid),
            ..WindowInfo::default()
        };
        let mail = Some("org.example.Mail");
        let windows = [
            window(1, mail, 10),
            WindowInfo { transient_for: Some(WindowId(1)), ..window(2, mail, 10) },
            WindowInfo { is_override_redirect: true, ..window(3, None, 10) },
            WindowInfo { transient_for: Some(WindowId(2)), ..window(4, Some("org.example.Files"), 20) },
            window(5, Some("org.example.Vault"), 30),
            WindowInfo { is_override_redirect: true, ..window(6, Some("org.example.Vault"), 30) },
            window(7, mail, 11),
            WindowInfo { window_type: WindowType::Dialog, ..window(8, mail, 10) },
        ];
        let app = LensTarget::App(AppMatch { app_id: mail.map(str::to_owned), ..AppMatch::default() });
        let (rect, frame) = (WindowRect::new(0, 0, 100, 100), PictureSize { width: 100, height: 100 });
        let slot = LensSlot::default();
        let held = |scope: LensScope| slot.show(scope, rect, frame).unwrap().held(&windows);
        let with_children = |target: LensTarget| LensScope { target, children: true };

        assert_eq!(held(app.clone().into()), [true, false, false, false, false, false, true, false]);
        assert_eq!(held(with_children(app)), [true, true, true, true, false, false, true, true]);
        assert_eq!(
            held(LensTarget::Window(WindowId(1)).into()),
            [true, false, false, false, false, false, false, false]
        );
        assert_eq!(
            held(with_children(LensTarget::Window(WindowId(1)))),
            [true, true, true, true, false, false, false, false]
        );
        assert_eq!(
            held(LensTarget::Window(WindowId(2)).into()),
            [false, true, false, false, false, false, false, false],
            "a window lens shows its target even when it is a dialog"
        );

        let scope = with_children(LensTarget::Window(WindowId(1)));
        slot.show(scope.clone(), rect, frame).unwrap();
        slot.pause(LensPause::Hidden).unwrap();
        assert_eq!(slot.reshape(rect, frame).unwrap().scope(), &scope, "the scope outlives a pause");
    }

    fn snapshot_of(taken_at: Instant, windows: Vec<WindowInfo>, workspaces: &[(&str, WindowRect)]) -> WindowSnapshot {
        let query = crate::window_tracking::WindowQuery {
            taken_at,
            capability: crate::window_tracking::WindowTrackingCapability::Full,
            windows,
            shown_workspaces: workspaces
                .iter()
                .map(|&(name, bounds)| crate::window_tracking::ShownWorkspace { name: name.into(), bounds })
                .collect(),
            focus_known: true,
            popups_known: true,
        };
        WindowSnapshot::new(1, query).unwrap()
    }

    fn shown(id: u64, app: &str, bounds: WindowRect) -> WindowInfo {
        WindowInfo {
            id: WindowId(id),
            app_id: Some(app.into()),
            bounds,
            z_index: id as u32,
            is_visible: true,
            ..WindowInfo::default()
        }
    }

    #[test]
    fn a_lens_follows_its_window_or_app_and_pauses_once_it_cannot_be_shown() {
        let now = Instant::now();
        let limit = Duration::from_millis(250);
        let display = WindowRect::new(0, 0, 1920, 1080);
        let rect = WindowRect::new(0, 0, 100, 100);
        let frame = PictureSize { width: 100, height: 100 };
        let slot = LensSlot::default();
        let follow = |target: LensScope, windows: Vec<WindowInfo>| {
            slot.show(target, rect, frame).unwrap().follow(&snapshot_of(now, windows, &[]), display, now, limit)
        };
        let window = LensScope::from(LensTarget::Window(WindowId(2)));
        let editor = shown(2, "org.example.Editor", WindowRect::new(300, 200, 800, 600));
        let other = shown(5, "org.example.Chat", WindowRect::new(0, 0, 1920, 1080));

        assert_eq!(follow(window.clone(), vec![editor.clone(), other.clone()]), LensStep::Show(editor.bounds));
        let moved = WindowInfo { bounds: WindowRect::new(900, 400, 640, 480), ..editor.clone() };
        assert_eq!(follow(window.clone(), vec![moved.clone()]), LensStep::Show(moved.bounds));
        let minimized = WindowInfo { is_minimized: true, ..editor.clone() };
        assert_eq!(follow(window.clone(), vec![minimized]), LensStep::Pause(LensPause::Hidden));
        let elsewhere = WindowInfo { is_visible: false, workspace: Some("3".into()), ..editor.clone() };
        assert_eq!(follow(window.clone(), vec![elsewhere]), LensStep::Pause(LensPause::Hidden));
        assert_eq!(follow(window.clone(), vec![other.clone()]), LensStep::Pause(LensPause::Closed));
        let past = WindowInfo { bounds: WindowRect::new(1800, 1000, 400, 300), ..editor.clone() };
        assert_eq!(follow(window.clone(), vec![past]), LensStep::Show(WindowRect::new(1800, 1000, 120, 80)));
        let off = WindowInfo { bounds: WindowRect::new(1920, 0, 400, 300), ..editor.clone() };
        assert_eq!(follow(window, vec![off]), LensStep::Pause(LensPause::OffDisplay));

        let app = LensTarget::App(AppMatch { app_id: Some("org.example.Editor".into()), ..AppMatch::default() });
        let second = shown(3, "org.example.Editor", WindowRect::new(1300, 100, 300, 300));
        let dialog = WindowInfo {
            transient_for: Some(WindowId(2)),
            ..shown(4, "org.example.Editor", WindowRect::new(100, 700, 300, 300))
        };
        let windows = vec![editor.clone(), second.clone(), dialog.clone(), other.clone()];
        assert_eq!(
            follow(app.clone().into(), windows.clone()),
            LensStep::Show(WindowRect::new(300, 100, 1300, 700)),
            "the hull of the app's shown top-level windows"
        );
        assert_eq!(
            follow(LensScope { target: app.clone(), children: true }, windows),
            LensStep::Show(WindowRect::new(100, 100, 1500, 900)),
            "and of its dialogs when the scope takes them in"
        );
        let hidden = WindowInfo { is_minimized: true, ..second.clone() };
        assert_eq!(
            follow(app.clone().into(), vec![editor.clone(), hidden.clone()]),
            LensStep::Show(editor.bounds),
            "a minimized window of the app leaves the union"
        );
        let both_hidden = vec![WindowInfo { is_minimized: true, ..editor.clone() }, hidden, dialog.clone()];
        assert_eq!(
            follow(LensScope { target: app.clone(), children: true }, both_hidden.clone()),
            LensStep::Show(dialog.bounds),
            "a shown dialog of the app is a window of the app"
        );
        assert_eq!(
            follow(LensScope { target: LensTarget::Window(WindowId(2)), children: true }, both_hidden),
            LensStep::Pause(LensPause::Hidden),
            "but a child alone never keeps the lens of a hidden window"
        );
        assert_eq!(follow(app.into(), vec![other]), LensStep::Pause(LensPause::Closed));
    }

    #[test]
    fn a_workspace_lens_follows_the_output_that_shows_it() {
        let now = Instant::now();
        let limit = Duration::from_millis(250);
        let display = WindowRect::new(0, 0, 3840, 1080);
        let slot = LensSlot::default();
        let lens =
            slot.show(LensTarget::Workspace("2".into()), display, PictureSize { width: 1920, height: 540 }).unwrap();
        let (left, right) = (WindowRect::new(0, 0, 1920, 1080), WindowRect::new(1920, 0, 1920, 1080));
        let follow = |workspaces: &[(&str, WindowRect)]| {
            lens.follow(&snapshot_of(now, Vec::new(), workspaces), display, now, limit)
        };
        assert_eq!(follow(&[("2", left), ("5", right)]), LensStep::Show(left));
        assert_eq!(follow(&[("1", left), ("2", right)]), LensStep::Show(right));
        assert_eq!(follow(&[("1", left), ("5", right)]), LensStep::Pause(LensPause::WorkspaceHidden));
        let beyond = WindowRect::new(3840, 0, 1920, 1080);
        assert_eq!(follow(&[("2", beyond)]), LensStep::Pause(LensPause::OffDisplay));
    }

    #[test]
    fn a_lens_keeps_its_state_without_fresh_window_positions() {
        let now = Instant::now();
        let limit = Duration::from_millis(250);
        let display = WindowRect::new(0, 0, 1920, 1080);
        let slot = LensSlot::default();
        let lens =
            slot.show(LensTarget::Window(WindowId(2)), display, PictureSize { width: 1920, height: 1080 }).unwrap();
        let editor = shown(2, "org.example.Editor", WindowRect::new(300, 200, 800, 600));
        let stale = snapshot_of(now - Duration::from_secs(1), vec![editor.clone()], &[]);
        assert_eq!(lens.follow(&stale, display, now, limit), LensStep::Keep);
        let failed = WindowSnapshot::failed(2, now, "tracker gone");
        assert_eq!(lens.follow(&failed, display, now, limit), LensStep::Keep);
        let identity = WindowSnapshot::new(
            3,
            crate::window_tracking::WindowQuery {
                taken_at: now,
                capability: crate::window_tracking::WindowTrackingCapability::IdentityOnly,
                windows: vec![editor],
                shown_workspaces: Vec::new(),
                focus_known: true,
                popups_known: true,
            },
        )
        .unwrap();
        assert_eq!(lens.follow(&identity, display, now, limit), LensStep::Keep);
    }

    #[tokio::test]
    async fn subscribers_see_every_lens_change_and_a_stale_follow_is_refused() {
        let slot = LensSlot::default();
        let mut changes = slot.subscribe();
        assert_eq!(*changes.borrow_and_update(), None);
        let rect = WindowRect::new(0, 0, 100, 100);
        let frame = PictureSize { width: 100, height: 100 };
        let shown = slot.show(LensTarget::Window(WindowId(1)), rect, frame).unwrap();
        changes.changed().await.unwrap();
        assert_eq!(changes.borrow_and_update().as_deref(), Some(&*shown));

        let paused = slot.pause_from(Some(shown.revision()), LensPause::Closed).unwrap();
        changes.changed().await.unwrap();
        assert_eq!(changes.borrow_and_update().as_deref().and_then(Lens::pause_reason), Some(LensPause::Closed));
        assert_eq!(slot.reshape_from(Some(shown.revision()), rect, frame), Err(LensError::Superseded));
        assert_eq!(slot.pause_from(Some(shown.revision()), LensPause::Hidden), Err(LensError::Superseded));
        assert_eq!(slot.load().as_deref(), Some(&*paused), "a stale follow changes nothing");
        assert!(!changes.has_changed().unwrap());

        let before = slot.pauses();
        slot.reshape(rect, frame).unwrap();
        slot.pause(LensPause::Hidden).unwrap();
        slot.reshape(rect, frame).unwrap();
        changes.changed().await.unwrap();
        assert!(!changes.borrow_and_update().as_deref().is_some_and(Lens::is_paused), "the watch shows the resume");
        assert_eq!(slot.pauses(), before + 1, "and the count shows the pause it skipped");

        let before_clear = slot.pauses();
        slot.clear();
        changes.changed().await.unwrap();
        assert_eq!(*changes.borrow_and_update(), None);
        assert_eq!(slot.pauses(), before_clear + 1, "clearing an active lens bumps pauses so held input releases");

        slot.clear();
        assert_eq!(slot.pauses(), before_clear + 1, "clearing an already empty lens does not bump pauses again");

        let before_switch = slot.pauses();
        slot.switch_to(LensTarget::Window(WindowId(7)), rect, frame).unwrap();
        changes.changed().await.unwrap();
        assert_eq!(slot.pauses(), before_switch + 1, "live lens switch bumps pauses so held input releases");
    }

    #[test]
    fn mapped_pointer_commands_resolve_to_the_lens_points_on_the_display() {
        for (display, lens) in [
            (display(100, 50, 1920, 1080, 1.0), transform(1, (420, 250, 800, 600), (640, 480))),
            (display(1920, 0, 1280, 720, 2.0), transform(2, (2120, 160, 640, 400), (1280, 800))),
            (display(-1280, 0, 1280, 1024, 1.0), transform(3, (-1000, 100, 300, 200), (300, 200))),
        ] {
            for (x, y) in grid(lens.rect()) {
                let (px, py) = lens.lens_pixel(x, y).unwrap();
                let (u, v) = lens.lens_normalized(x, y).unwrap();
                for (lx, ly) in [(px, py), (u, v)] {
                    if (lx, ly) == (px, py) && is_normalized(px, py) {
                        continue;
                    }
                    let mut cmd = parse_dsl_line("click 0,0").unwrap();
                    (cmd.x, cmd.y) = (Some(lx), Some(ly));
                    let mapped = lens.map_command(&cmd, &display).unwrap().unwrap();
                    let (mx, my) = (mapped.x.unwrap(), mapped.y.unwrap());
                    assert!(is_normalized(mx, my), "({mx}, {my})");
                    assert_eq!(display.resolve_point(mx, my, None), (x, y), "lens ({lx}, {ly}) in {lens:?}");
                }
            }
        }
    }

    #[test]
    fn mapping_rewrites_both_drag_ends_and_scales_relative_moves() {
        let display = display(100, 50, 1920, 1080, 1.0);
        let lens = transform(1, (420, 250, 800, 600), (400, 300));
        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.from = Some(CommandPoint { x: 10.0, y: 20.0 });
        drag.to = Some(CommandPoint { x: 390.0, y: 280.0 });
        let mapped = lens.map_command(&drag, &display).unwrap().unwrap();
        let resolve = |point: Option<CommandPoint>| {
            let point = point.unwrap();
            display.resolve_point(point.x, point.y, None)
        };
        assert_eq!(resolve(mapped.from), (440, 290));
        assert_eq!(resolve(mapped.to), (1200, 810));

        let mut relative = parse_dsl_line("move 15,-4").unwrap();
        relative.relative = Some(true);
        let mapped = lens.map_command(&relative, &display).unwrap().unwrap();
        assert_eq!((mapped.x, mapped.y, mapped.relative), (Some(30.0), Some(-8.0), Some(true)));

        for line in ["scroll -120,40", "press enter", "hold left", "release"] {
            assert_eq!(lens.map_command(&parse_dsl_line(line).unwrap(), &display).unwrap(), None, "{line}");
        }
    }

    #[test]
    fn mapping_refuses_points_outside_the_lens_or_its_display() {
        let display = display(100, 50, 1920, 1080, 1.0);
        let lens = transform(1, (1820, 900, 400, 300), (400, 300));
        let refused = |cmd: &CommandBody| {
            assert!(
                matches!(lens.map_command(cmd, &display), Err(PlatformError::Blocked(BlockReason::OutsideGeofence))),
                "{cmd:?}"
            );
        };
        refused(&parse_dsl_line("click 401,10").unwrap());
        refused(&parse_dsl_line("move 10,-3").unwrap());
        refused(&parse_dsl_line("click 300,10").unwrap());
        refused(&parse_dsl_line("click 10,250").unwrap());
        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.from = Some(CommandPoint { x: 10.0, y: 10.0 });
        drag.to = Some(CommandPoint { x: 10.0, y: 500.0 });
        refused(&drag);
        let mapped = lens.map_command(&parse_dsl_line("click 199,229").unwrap(), &display).unwrap().unwrap();
        assert_eq!(display.resolve_point(mapped.x.unwrap(), mapped.y.unwrap(), None), (2019, 1129));
    }
}
