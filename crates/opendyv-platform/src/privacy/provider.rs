use std::collections::{BTreeSet, HashSet, VecDeque};
use std::fmt;
use std::mem;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use arc_swap::{ArcSwap, ArcSwapOption};

use super::a11y::{self, ProbeError, Query, Reading};
use super::{
    CURTAIN_CAPTION, CurtainHook, DesktopRect, EncodedMask, ExclusionRect, FrameMask, MaskGeometry, MaskPlan,
    MaskSource, MaskStyle, Masker, PrivacyHealth, PrivacyPolicy, PrivacyPolicyHandle, PrivacyPolicyState, RegionMask,
    RevealTarget, Shield, SourceFault, Unavailable, staleness_limit,
};
use crate::PlatformError;
use crate::capture::CaptureGeometry;
use crate::desktop::{DesktopAccess, DesktopHook, SessionDesktop};
use crate::display::DisplayInfo;
use crate::input::BlockReason;
use crate::lens::{Lens, LensPause, LensSlot, LensTarget};
use crate::overlay::OverlayLink;
use crate::window_tracking::{
    BracketError, CaptureSpan, KnownWindows, ProtectedSet, ResolveContext, WindowId, WindowRect, WindowSnapshot,
    WindowSourceUnavailable,
};

const MOVING_CAPTION: &str = "[PROTECTED WINDOW MOVING]";
const LENS_PAUSED_CAPTION: &str = "[APP LENS PAUSED]";
const PORTAL_WINDOW_MASKS_CAPTION: &str = "[APP LENS PAUSED: Masks need window positions]";

type Bracket = Arc<[Arc<WindowSnapshot>]>;

struct CachedBracket {
    span: CaptureSpan,
    limit: Duration,
    snapshots: Bracket,
}

/// Paints what a session's stream would hide of `display` into `rgba`, a `width` by `height`
/// picture of the whole display: the curtain, or the region masks with the stream's own masker.
/// Window rules need a live window snapshot, so this leaves them out.
pub fn paint_region_preview(
    state: &PrivacyPolicyState,
    display: &DisplayInfo,
    (width, height): (u32, u32),
    rgba: &mut [u8],
) -> Result<(), PlatformError> {
    let size =
        CaptureGeometry { source_width: width, source_height: height, encoded_width: width, encoded_height: height };
    let geometry = MaskGeometry::new(DesktopRect::from(display), size)?;
    let style = state.policy().mask_style;
    if state.curtain_active() {
        let plan = MaskPlan { style, curtain: Some(CURTAIN_CAPTION), exclusions: &[], spotlights: &[] };
        return Masker::new().paint(rgba, &geometry, &plan);
    }
    let regions = PrivacyPolicy { regions: state.policy().regions.clone(), ..PrivacyPolicy::default() };
    let (now, known, excluded) = (Instant::now(), KnownWindows::default(), BTreeSet::new());
    let context = ResolveContext {
        now,
        pixels_at: now,
        display,
        max_snapshot_age: Duration::ZERO,
        known_windows: &known,
        excluded_workspaces: &excluded,
        excluded_displays: &[],
        overlay_window: None,
    };
    let set =
        ProtectedSet::resolve(&regions, None, &context).map_err(|error| PlatformError::Capture(error.to_string()))?;
    let exclusions: Vec<ExclusionRect<'_>> = set
        .rects()
        .iter()
        .map(|protected| ExclusionRect { rect: protected.rect.into(), label: &protected.protection.label })
        .collect();
    let spotlights: Vec<DesktopRect> = set.spotlights().iter().map(|&rect| rect.into()).collect();
    let plan = MaskPlan { style, curtain: None, exclusions: &exclusions, spotlights: &spotlights };
    Masker::new().paint(rgba, &geometry, &plan)
}

/// The session's side of window resolution: the windows the user has accepted, which the
/// unknown-window shield shows, and the workspaces and displays the session excludes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WindowScope {
    pub known_windows: KnownWindows,
    pub excluded_workspaces: BTreeSet<String>,
    pub excluded_displays: Vec<DisplayInfo>,
}

impl WindowScope {
    fn excludes_nothing(&self) -> bool {
        self.excluded_workspaces.is_empty() && self.excluded_displays.is_empty()
    }
}

/// Timestamp and protection epoch recorded when local user takeover (#170) hands control back
/// to the agent. Agent input stays blocked until both a fresh post-settle window snapshot (when a
/// tracker exists) and the post-hand-back IDR keyframe write complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HandBack {
    pub(crate) at: Instant,
    pub(crate) epoch: u64,
}

/// Timestamp and protection epoch recorded when the OS returns to the session desktop after a
/// desktop switch (such as a Windows UAC Secure Desktop prompt). Input stays blocked briefly
/// until a fresh post-settle window snapshot (when tracked) and the post-resume IDR keyframe
/// write complete.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DesktopResume {
    pub(crate) at: Instant,
    pub(crate) epoch: u64,
    pub(crate) windows_settled: bool,
}

/// What `H264ScreenCapturer` masks each frame with: the policy handle, whose [`PrivacyHealth`] it
/// writes, the window tracker's snapshots and the session's [`WindowScope`]. A change to any of
/// them applies from the next captured frame.
pub struct PrivacyMaskProvider {
    policy: PrivacyPolicyHandle,
    desktop: SessionDesktop,
    windows: Option<crate::window_tracking::WindowSnapshotPublisher>,
    scope: ArcSwap<WindowScope>,
    lens: Arc<LensSlot>,
    accessibility: a11y::Probe,
    /// True when bound to an isolated Wayland compositor (such as a ghost desktop), so
    /// accessibility origin handling and isolation never depend on the host display server.
    isolated_wayland: bool,
    /// True when the session streams video, so post-hand-back IDR keyframe barriers apply even
    /// before the first capture commits a `FrameMask`.
    video_enabled: AtomicBool,
    /// True while a local user has taken over ghost desktop input (#170), pausing agent input
    /// while privacy redaction stays active on every frame.
    takeover_active: AtomicBool,
    /// Pending hand-back barrier until both a fresh post-settle window snapshot and the
    /// post-hand-back IDR keyframe write complete.
    hand_back: Mutex<Option<HandBack>>,
    /// Pending post-desktop-switch resume barrier until a fresh post-settle window snapshot and
    /// post-resume IDR keyframe write complete.
    desktop_resume: Arc<Mutex<Option<DesktopResume>>>,
    /// Hooks invoked synchronously when local user takeover begins, releasing held agent input
    /// on live executors immediately.
    takeover_hooks: Mutex<Vec<Weak<CurtainHook>>>,
    /// Hooks invoked synchronously when local user takeover hands control back or the session
    /// desktop returns, waking the live window tracker immediately so snapshots settle promptly.
    hand_back_hooks: Arc<Mutex<Vec<Weak<CurtainHook>>>>,
    _desktop_hook: Arc<DesktopHook>,
    overlay: AtomicU64,
    overlay_link: ArcSwapOption<OverlayLink>,
    /// When the tracker last read windows for a reveal that follows focus.
    pub(super) followed: Mutex<Option<Instant>>,
}

fn bind_desktop_hook(
    desktop: &SessionDesktop,
    policy: PrivacyPolicyHandle,
    desktop_resume: Arc<Mutex<Option<DesktopResume>>>,
    hand_back_hooks: Arc<Mutex<Vec<Weak<CurtainHook>>>>,
) -> Arc<DesktopHook> {
    let hook: Arc<DesktopHook> = Arc::new(move |access| match access {
        DesktopAccess::SwitchedAway => {
            policy.health().raise_protect_epoch();
            *desktop_resume.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        }
        DesktopAccess::Active => {
            policy.health().raise_protect_epoch();
            let epoch = policy.health().protect_epoch();
            *desktop_resume.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                Some(DesktopResume { at: Instant::now(), epoch, windows_settled: false });
            let hooks = hand_back_hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            for hook in hooks.iter().filter_map(Weak::upgrade) {
                hook();
            }
        }
    });
    desktop.on_transition(&hook);
    hook
}

impl PrivacyMaskProvider {
    pub fn new(policy: PrivacyPolicyHandle) -> Self {
        let lens = Arc::new(LensSlot::with_policy(policy.clone()));
        let desktop = SessionDesktop::for_current_session();
        let desktop_resume = Arc::new(Mutex::new(None));
        let hand_back_hooks = Arc::new(Mutex::new(Vec::new()));
        let desktop_hook =
            bind_desktop_hook(&desktop, policy.clone(), Arc::clone(&desktop_resume), Arc::clone(&hand_back_hooks));
        Self {
            policy,
            desktop,
            accessibility: a11y::Probe::default(),
            isolated_wayland: false,
            video_enabled: AtomicBool::new(false),
            takeover_active: AtomicBool::new(false),
            hand_back: Mutex::default(),
            desktop_resume,
            takeover_hooks: Mutex::default(),
            hand_back_hooks,
            _desktop_hook: desktop_hook,
            windows: None,
            scope: ArcSwap::from_pointee(WindowScope::default()),
            lens,
            overlay: AtomicU64::new(0),
            overlay_link: ArcSwapOption::empty(),
            followed: Mutex::default(),
        }
    }

    /// Binds this provider to an explicit session desktop monitor (used to share a monitor across
    /// capture, input, and runner loops, or to drive deterministic transitions in tests).
    pub fn with_desktop(mut self, desktop: SessionDesktop) -> Self {
        let desktop_hook = bind_desktop_hook(
            &desktop,
            self.policy.clone(),
            Arc::clone(&self.desktop_resume),
            Arc::clone(&self.hand_back_hooks),
        );
        self.desktop = desktop;
        self._desktop_hook = desktop_hook;
        self
    }

    /// The shared session desktop monitor bound to this provider.
    pub fn desktop(&self) -> &SessionDesktop {
        &self.desktop
    }

    /// Isolates this provider to a ghost desktop's private bus so accessibility checks never
    /// connect to the host's `$DBUS_SESSION_BUS_ADDRESS` and always treat coordinates as Wayland.
    pub fn with_ghost_isolation(mut self, dbus_address: Option<String>) -> Self {
        self.accessibility = a11y::Probe::isolated(dbus_address);
        self.isolated_wayland = true;
        self
    }

    /// Declares whether this session streams video, so hand-back IDR barriers cannot be bypassed
    /// before the first frame commits a `FrameMask`.
    pub fn with_video_enabled(self, enabled: bool) -> Self {
        self.video_enabled.store(enabled, Ordering::Release);
        self
    }

    pub(crate) fn mark_video_enabled(&self) {
        self.video_enabled.store(true, Ordering::Release);
    }

    /// Whether this session has an active or configured video stream that must write a
    /// post-hand-back IDR keyframe before agent input resumes.
    pub(crate) fn requires_video_keyframe(&self) -> bool {
        self.video_enabled.load(Ordering::Acquire) || self.policy.health().frame_mask().is_some()
    }

    pub(crate) fn needs_a11y_origins(&self) -> bool {
        self.isolated_wayland || a11y::needs_origins()
    }

    /// Registers a hook called whenever local user takeover begins, until the last clone is dropped.
    pub fn on_takeover_started(&self, hook: &Arc<CurtainHook>) {
        let mut hooks = self.takeover_hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        hooks.retain(|entry| entry.strong_count() > 0);
        hooks.push(Arc::downgrade(hook));
    }

    /// Registers a hook called whenever local user takeover hands control back, until the last
    /// clone is dropped.
    pub fn on_takeover_ended(&self, hook: &Arc<CurtainHook>) {
        let mut hooks = self.hand_back_hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        hooks.retain(|entry| entry.strong_count() > 0);
        hooks.push(Arc::downgrade(hook));
    }

    /// Whether a local user has currently taken over ghost desktop input (#170).
    pub fn is_takeover_active(&self) -> bool {
        self.takeover_active.load(Ordering::Acquire)
    }

    /// Marks user takeover active, pausing agent input and invoking live input-release hooks while
    /// keeping privacy masking active.
    pub fn begin_takeover(&self) {
        if !self.takeover_active.swap(true, Ordering::AcqRel) {
            self.policy.health().raise_protect_epoch();
            let hooks = self.takeover_hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
            for hook in hooks.iter().filter_map(Weak::upgrade) {
                hook();
            }
        }
    }

    /// Ends user takeover and records a hand-back barrier (timestamp + protection epoch) so agent
    /// input cannot resume until a fresh post-settle window snapshot (when tracked) and the
    /// post-hand-back IDR keyframe write complete.
    pub fn end_takeover(&self) {
        self.policy.health().raise_protect_epoch();
        let epoch = self.policy.health().protect_epoch();
        *self.hand_back.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
            Some(HandBack { at: Instant::now(), epoch });
        self.takeover_active.store(false, Ordering::Release);
        let hooks = self.hand_back_hooks.lock().unwrap_or_else(std::sync::PoisonError::into_inner).clone();
        for hook in hooks.iter().filter_map(Weak::upgrade) {
            hook();
        }
    }

    /// Pending hand-back barrier, if takeover ended and has not yet settled.
    pub(crate) fn hand_back(&self) -> Option<HandBack> {
        *self.hand_back.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// When the last user takeover handed control back to the agent, if still settling.
    pub(crate) fn hand_back_at(&self) -> Option<Instant> {
        self.hand_back().map(|hb| hb.at)
    }

    /// Clears `hb` once both the post-settle window snapshot and IDR keyframe write have been
    /// observed, leaving any newer hand-back untouched.
    pub(crate) fn clear_hand_back_if_settled(&self, hb: HandBack) {
        let mut guard = self.hand_back.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if *guard == Some(hb) {
            *guard = None;
        }
    }

    /// Pending post-desktop-switch resume barrier, if the desktop returned and has not yet settled.
    pub(crate) fn desktop_resume(&self) -> Option<DesktopResume> {
        *self.desktop_resume.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// When the session desktop last returned from a pause, if still settling.
    pub(crate) fn desktop_resumed_at(&self) -> Option<Instant> {
        self.desktop_resume().map(|resume| resume.at)
    }

    /// Marks the pending desktop-resume barrier's window refresh settled once a fresh non-failed
    /// post-settle snapshot is published while the desktop is active, so `WindowRefresh` can
    /// return to idle on policies without window rules.
    pub(crate) fn mark_desktop_resume_windows_settled(&self, taken_at: Instant) {
        if self.desktop.cached_paused() {
            return;
        }
        let mut guard = self.desktop_resume.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(resume) = guard.as_mut()
            && !resume.windows_settled
            && taken_at >= resume.at + crate::input::FOCUS_SETTLE
        {
            resume.windows_settled = true;
        }
    }

    /// Clears `resume` once both the post-settle window snapshot and IDR keyframe write have been
    /// observed, leaving any newer desktop-resume barrier untouched.
    pub(crate) fn clear_desktop_resume_if_settled(&self, resume: DesktopResume) {
        let mut guard = self.desktop_resume.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.is_some_and(|current| (current.at, current.epoch) == (resume.at, resume.epoch)) {
            *guard = None;
        }
    }

    /// The window the session's desktop overlay draws its annotations in, which window rules and
    /// App Lens exempt by exact window id.
    pub fn overlay_window(&self) -> Option<WindowId> {
        if let Some(link) = self.overlay_link.load().as_deref() {
            return link.window();
        }
        Some(self.overlay.load(Ordering::Acquire)).filter(|&id| id != 0).map(WindowId)
    }

    /// Binds the session's live desktop annotation overlay link so capture, input checks, and
    /// pending-window queries observe its exact window id (and its clearance on close).
    pub fn set_desktop_overlay(&self, link: Option<OverlayLink>) {
        self.overlay_link.store(link.map(Arc::new));
        self.overlay.store(0, Ordering::Release);
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn set_overlay_window(&self, window: Option<WindowId>) {
        self.overlay_link.store(None);
        self.overlay.store(window.map_or(0, |WindowId(id)| id), Ordering::Release);
    }

    pub fn with_windows(mut self, windows: crate::window_tracking::WindowSnapshotPublisher) -> Self {
        self.windows = Some(windows);
        self
    }

    pub fn policy(&self) -> &PrivacyPolicyHandle {
        &self.policy
    }

    pub fn health(&self) -> &PrivacyHealth {
        self.policy.health()
    }

    pub(crate) fn windows(&self) -> Option<&crate::window_tracking::WindowSnapshotPublisher> {
        self.windows.as_ref()
    }

    /// Returns the newest window snapshot published to this provider, if a window tracker is bound.
    pub fn latest_windows(&self) -> Option<Arc<WindowSnapshot>> {
        self.windows.as_ref().map(crate::window_tracking::WindowSnapshotPublisher::load)
    }

    /// The session's shared App Lens slot, enforced by both capture and the input gate.
    pub fn lens(&self) -> &Arc<LensSlot> {
        &self.lens
    }

    /// Returns the effective policy enforced on `display` at `now` (with any active temporary
    /// reveals removed) and whether at least one reveal is currently active.
    pub fn enforced_policy(
        &self,
        state: &PrivacyPolicyState,
        display: &DisplayInfo,
        snapshot: Option<&WindowSnapshot>,
        now: Instant,
        limit: Duration,
    ) -> (PrivacyPolicy, bool) {
        let guards = self.policy.guards(display, now, now);
        let enforced = self.enforced_on(state, display, snapshot, now, limit).with_guards(&guards);
        let revealed = !enforced.revealed.is_empty();
        (enforced.policy.into_owned(), revealed)
    }

    pub fn window_scope(&self) -> Arc<WindowScope> {
        self.scope.load_full()
    }

    pub fn set_window_scope(&self, scope: WindowScope) {
        self.scope.store(Arc::new(scope));
    }

    /// Whether the policy needs window snapshots at `now`, for masking, for an active desktop App
    /// Lens, for a reveal that follows focus or for an input confirmation gate, so a tracker has
    /// to keep publishing. A revealed mask still counts, so its windows are known the moment it is
    /// back.
    pub fn needs_windows(&self, now: Instant) -> bool {
        let state = self.policy.load();
        let scope = self.scope.load();
        let policy = state.policy();
        self.hand_back().is_some()
            || self.desktop_resume().is_some_and(|resume| !resume.windows_settled)
            || self.lens.load().is_some_and(|lens| !matches!(lens.target(), LensTarget::PortalWindow))
            || policy.input_gates.needs_windows()
            || state.follows_focus()
            || policy.input_gates.confirm_on_password_field
            || (policy.accessibility_source().is_some() && self.needs_a11y_origins())
            || ProtectedSet::needs_window_tracking(policy, &scope.excluded_workspaces, &scope.excluded_displays, now)
    }

    /// Whether checking keyboard focus on `display` at `now` needs a fresh native window snapshot.
    /// Includes everything [`Self::needs_windows`] covers plus active spatial protections (region
    /// masks, spotlights, screen guards, accessibility redactions, or a non-empty last-frame mask)
    /// that require native focus containment during text input.
    pub fn needs_windows_for_focus(&self, display: &DisplayInfo, now: Instant) -> bool {
        if self.needs_windows(now) {
            return true;
        }
        let state = self.policy.load();
        let policy = state.policy();
        policy.regions.iter().any(|region| region.applies_to(display, now))
            || !self.policy.guards(display, now, now).is_empty()
            || policy.accessibility_source().is_some()
            || self.health().frame_mask().is_some_and(|frame| !frame.mask.is_empty())
    }

    /// Starts the lock monitor if required and checks the shields before signaling.
    pub fn check_shields(&self) -> Result<(), MissingSource> {
        let state = self.policy.load();
        if let Some(source) = state.policy().accessibility_source()
            && !self.accessibility.available()
        {
            return Err(MissingSource::accessibility(source));
        }
        if state.policy().shields.blank_on_screen_lock {
            self.policy.start_lock_monitor(true);
            if self.policy.lock_state(super::sources::MIN_STALE_AFTER).is_err() {
                return Err(MissingSource::Shield { shield: Shield::BlankOnScreenLock, needs: MaskSource::LockState });
            }
        }
        Ok(())
    }

    pub(crate) fn shield_failure(&self, state: &super::PrivacyPolicyState, limit: Duration) -> Option<Unavailable> {
        let policy = state.policy();
        if policy.shields.blank_on_screen_lock {
            self.policy.start_lock_monitor(false);
            let fault = match self.policy.lock_state(limit) {
                Ok(true) if !state.curtain_active() => SourceFault::Failed,
                Ok(_) => return None,
                Err(fault) => fault,
            };
            return Some(Unavailable { source: MaskSource::LockState, fault });
        }
        None
    }

    #[cfg(test)]
    pub(crate) fn set_password_reading(&self, reading: Result<Reading, ProbeError>) {
        self.set_password_readings([reading]);
    }

    #[cfg(test)]
    pub(crate) fn set_password_readings(&self, readings: impl IntoIterator<Item = Result<Reading, ProbeError>>) {
        *self.accessibility.fixture.lock().unwrap() = readings.into_iter().collect();
    }

    pub(crate) fn read_accessibility(&self, query: Query) -> Result<Reading, ProbeError> {
        self.accessibility.read(query)
    }

    fn accessibility_sample(
        &self,
        policy: &PrivacyPolicy,
        context: &ResolveContext<'_>,
        captured: &ProtectedSet,
        bracket: &[Arc<WindowSnapshot>],
    ) -> Result<AccessibilitySample, ProbeError> {
        let start = Instant::now();
        let current = ResolveContext { now: start, pixels_at: start, ..*context };
        let tracking = self.needs_a11y_origins()
            || ProtectedSet::needs_window_tracking(
                policy,
                current.excluded_workspaces,
                current.excluded_displays,
                start,
            );
        let recent = if tracking {
            let snapshots = self.windows.as_ref().ok_or(ProbeError)?.recent(start, current.max_snapshot_age);
            snapshots.last().ok_or(ProbeError)?.check_fresh(start, current.max_snapshot_age).map_err(|_| ProbeError)?;
            snapshots
        } else {
            vec![]
        };
        let set = ProtectedSet::resolve_bracket(policy, &recent, &current).map_err(|_| ProbeError)?;
        let query = Query::capture_with_origins(
            policy,
            &set,
            &recent,
            captured,
            bracket,
            self.needs_a11y_origins(),
            current.overlay_window,
        )?;
        let reading = self.read_accessibility(query)?;
        let end = Instant::now();
        if end.duration_since(start) > current.max_snapshot_age {
            return Err(ProbeError);
        }
        Ok(AccessibilitySample { start, end, rects: reading.rects })
    }

    /// Resolves the current policy once, as the first frame would, against the newest window
    /// snapshot, so a session whose policy needs a source it lacks stops before it starts. A
    /// confirmation gate that has to know which window input reaches needs a usable snapshot too.
    pub fn check_sources(&self, display: &DisplayInfo, fps: u32) -> Result<(), MissingSource> {
        self.check_shields()?;
        let state = self.policy.load();
        let policy = state.policy();
        let scope = self.scope.load();
        let snapshot = self.windows.as_ref().map(crate::window_tracking::WindowSnapshotPublisher::load);
        let now = Instant::now();
        let context = ResolveContext {
            now,
            pixels_at: now,
            display,
            max_snapshot_age: staleness_limit(fps),
            known_windows: &scope.known_windows,
            excluded_workspaces: &scope.excluded_workspaces,
            excluded_displays: &scope.excluded_displays,
            overlay_window: self.overlay_window(),
        };
        ProtectedSet::resolve(policy, snapshot.as_deref(), &context).map_err(MissingSource::Windows)?;
        if let Some(source) = policy.accessibility_source() {
            self.accessibility_sample(policy, &context, &ProtectedSet::default(), &[])
                .map_err(|_| MissingSource::accessibility(source))?;
        }
        if policy.input_gates.needs_windows() {
            let snapshot = snapshot.ok_or(MissingSource::ConfirmWindows(WindowSourceUnavailable::Missing))?;
            snapshot.check_fresh(now, context.max_snapshot_age).map_err(MissingSource::ConfirmWindows)?;
            snapshot.focused().map_err(MissingSource::ConfirmWindows)?;
        }
        Ok(())
    }

    /// When the window tracker's latest snapshot was taken, if a tracker is attached.
    pub fn windows_taken_at(&self) -> Option<Instant> {
        self.windows.as_ref().map(|windows| windows.load().taken_at())
    }

    /// Checks whether the screen on `display` can be observed under the active privacy policy,
    /// failing closed if the curtain is up, a display-wide input guard holds, or a required mask
    /// source is unavailable or stale.
    pub fn check_screen(&self, display: &DisplayInfo, fps: u32) -> Result<(), BlockReason> {
        self.resolve_for_check(display, fps).map(|_| ())
    }

    /// Checks whether `rect` on `display` (in desktop coordinates) can be observed or targeted under
    /// the active privacy policy, failing closed if the screen is blocked, `rect` meets any
    /// protected window, region, guard, accessibility redaction, or last-frame mask, or `rect`
    /// extends outside an active spotlight. When `check_focus` is true, also verifies native focus
    /// (failing closed if focus cannot be established while window rules or spatial masks are
    /// active, if the focused window is protected, or if full window geometry shows the focused
    /// window does not contain `rect`).
    pub fn check_target(
        &self,
        display: &DisplayInfo,
        rect: WindowRect,
        check_focus: bool,
        fps: u32,
    ) -> Result<(), BlockReason> {
        let TargetCheckState { set, snapshot, tracking, frame, now, limit } = self.resolve_for_check(display, fps)?;
        if rect.is_empty() {
            return Err(BlockReason::MaskedRegion);
        }
        if let Some(protected) = set.rects().iter().find(|p| p.rect.intersection_area(&rect) > 0) {
            return Err(match protected.window {
                Some(id) if set.pending().contains(&id) => BlockReason::UnknownWindow,
                _ => BlockReason::of(protected.protection.reason),
            });
        }
        let spotlights = set.spotlights();
        if !spotlights.is_empty() && rect.uncovered_exactly(spotlights).is_none_or(|uncovered| !uncovered.is_empty()) {
            return Err(BlockReason::OutsideGeofence);
        }
        if frame.as_ref().is_some_and(|frame| frame.masks_rect(rect)) {
            return Err(BlockReason::MaskedRegion);
        }
        let has_spatial =
            !set.rects().is_empty() || !spotlights.is_empty() || frame.as_ref().is_some_and(|f| !f.mask.is_empty());
        if check_focus {
            let needs_native_focus = tracking || has_spatial;
            let fresh_snapshot = match snapshot.as_ref() {
                Some(snap) if snap.check_fresh(now, limit).is_ok() => Some(snap),
                _ if needs_native_focus => return Err(BlockReason::WindowTrackingUnavailable),
                _ => None,
            };
            if let Some(snapshot) = fresh_snapshot {
                let full_geometry =
                    matches!(snapshot.capability(), crate::window_tracking::WindowTrackingCapability::Full);
                match snapshot.focused() {
                    Ok(Some(window)) => {
                        if set.pending().contains(&window.id) {
                            return Err(BlockReason::UnknownWindow);
                        }
                        if let Some(protection) = set.window(window.id) {
                            return Err(BlockReason::of(protection.reason));
                        }
                        if has_spatial || full_geometry {
                            let target_area = u64::from(rect.width).saturating_mul(u64::from(rect.height));
                            if window.bounds.intersection_area(&rect) < target_area {
                                if let Some(protected) =
                                    set.rects().iter().find(|p| p.rect.intersection_area(&window.bounds) > 0)
                                {
                                    return Err(match protected.window {
                                        Some(id) if set.pending().contains(&id) => BlockReason::UnknownWindow,
                                        _ => BlockReason::of(protected.protection.reason),
                                    });
                                }
                                if !spotlights.is_empty()
                                    && window
                                        .bounds
                                        .uncovered_exactly(spotlights)
                                        .is_none_or(|uncovered| !uncovered.is_empty())
                                {
                                    return Err(BlockReason::OutsideGeofence);
                                }
                                return Err(BlockReason::WindowTrackingUnavailable);
                            }
                        }
                    }
                    Ok(None) if has_spatial => return Err(BlockReason::WindowTrackingUnavailable),
                    Ok(None) => {}
                    Err(_) if needs_native_focus => return Err(BlockReason::WindowTrackingUnavailable),
                    Err(_) => {}
                }
            }
        }
        Ok(())
    }

    fn resolve_for_check(&self, display: &DisplayInfo, fps: u32) -> Result<TargetCheckState, BlockReason> {
        if self.desktop.is_paused() {
            return Err(BlockReason::CurtainActive);
        }
        let state = self.policy.load();
        let limit = staleness_limit(fps);
        if self.shield_failure(&state, limit).is_some() {
            return Err(BlockReason::MaskSourceUnavailable);
        }
        if state.curtain_active() {
            return Err(BlockReason::CurtainActive);
        }
        let now = Instant::now();
        if self.policy.holds_input(display, now) {
            return Err(BlockReason::MaskedRegion);
        }
        if self.health().fail_closed().is_some() {
            return Err(BlockReason::MaskSourceUnavailable);
        }
        let frame = self.health().frame_mask();
        if frame.as_ref().is_some_and(|frame| frame.mask.is_full()) {
            return Err(BlockReason::MaskedRegion);
        }
        let scope = self.scope.load();
        let snapshot = self.windows.as_ref().map(crate::window_tracking::WindowSnapshotPublisher::load);
        let guards = self.policy.guards(display, now, now);
        let enforced = self.enforced_on(&state, display, snapshot.as_deref(), now, limit).with_guards(&guards);
        let policy = enforced.policy.as_ref();
        let tracking =
            ProtectedSet::needs_window_tracking(policy, &scope.excluded_workspaces, &scope.excluded_displays, now);
        let context = ResolveContext {
            now,
            pixels_at: now,
            display,
            max_snapshot_age: limit,
            known_windows: &scope.known_windows,
            excluded_workspaces: &scope.excluded_workspaces,
            excluded_displays: &scope.excluded_displays,
            overlay_window: self.overlay_window(),
        };
        let mut set = ProtectedSet::resolve(policy, snapshot.as_deref(), &context)
            .map_err(|_| BlockReason::WindowTrackingUnavailable)?;
        if policy.accessibility_source().is_some() {
            let query = Query::windows_with_origins(
                policy,
                false,
                &set,
                snapshot.as_deref(),
                limit,
                self.needs_a11y_origins(),
                context.overlay_window,
            )
            .map_err(|_| BlockReason::MaskSourceUnavailable)?;
            let reading = self.read_accessibility(query).map_err(|_| BlockReason::MaskSourceUnavailable)?;
            set.add_redactions(&reading.rects);
        }
        Ok(TargetCheckState { set, snapshot, tracking, frame, now, limit })
    }
}

struct TargetCheckState {
    set: ProtectedSet,
    snapshot: Option<Arc<WindowSnapshot>>,
    tracking: bool,
    frame: Option<Arc<FrameMask>>,
    now: Instant,
    limit: Duration,
}

/// A mask source the policy needs and the session lacks.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum MissingSource {
    #[error("the `{}` shield cannot run: {} is unavailable", .shield.name(), .needs.name())]
    Shield { shield: Shield, needs: MaskSource },
    #[error("app, title, unknown-window, notification and self rules need window positions, but {0}")]
    Windows(WindowSourceUnavailable),
    #[error(
        "the `confirm_on_app_switch` and `confirm_on_terminal_type` input gates need to know which window input \
         reaches, but {0}"
    )]
    ConfirmWindows(WindowSourceUnavailable),
}

impl MissingSource {
    fn accessibility(needs: MaskSource) -> Self {
        let shield =
            if needs == MaskSource::SecretPatterns { Shield::RedactSecretPatterns } else { Shield::MaskPasswordFields };
        Self::Shield { shield, needs }
    }
}

impl fmt::Debug for PrivacyMaskProvider {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PrivacyMaskProvider")
            .field("policy", &self.policy)
            .field("windows", &self.windows.is_some())
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FramePlan {
    Clear,
    Mask,
    Curtain,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FrameDecision {
    pub(crate) plan: FramePlan,
    pub(crate) epoch: u64,
    pub(crate) keyframe: bool,
}

impl FrameDecision {
    pub(crate) const UNMASKED: Self = Self { plan: FramePlan::Clear, epoch: 0, keyframe: false };
}

struct AccessibilitySample {
    start: Instant,
    end: Instant,
    rects: Vec<a11y::Redaction>,
}

#[derive(Default)]
struct AccessibilityHistory {
    revision: Option<u64>,
    revealed: Vec<RevealTarget>,
    samples: VecDeque<AccessibilitySample>,
    retained: Option<CaptureSpan>,
    rects: Vec<a11y::Redaction>,
}

impl AccessibilityHistory {
    /// Whether the samples so far looked everywhere a frame of `revision` with `revealed` shows.
    fn covers(&self, revision: u64, revealed: &[&RevealTarget]) -> bool {
        self.revision == Some(revision) && revealed.iter().all(|target| self.revealed.contains(target))
    }

    fn record(&mut self, sample: Result<AccessibilitySample, ProbeError>) -> Result<(), ProbeError> {
        let Ok(sample) = sample else {
            self.samples.clear();
            return Err(ProbeError);
        };
        if self.samples.len() == 512 {
            self.samples.pop_front();
        }
        self.samples.push_back(sample);
        Ok(())
    }

    fn bracket(&self, span: CaptureSpan, limit: Duration) -> Option<usize> {
        let first = self.samples.iter().rposition(|s| s.end <= span.from)?;
        if span.from.duration_since(self.samples[first].start) > limit {
            return None;
        }
        let after = self.samples.iter().find(|s| s.start >= span.until)?;
        (after.end.duration_since(span.until) <= limit).then_some(first)
    }

    fn cover(
        &mut self,
        span: CaptureSpan,
        newest_at: Option<Instant>,
        limit: Duration,
        set: &mut ProtectedSet,
        source: MaskSource,
    ) -> Result<(), Unavailable> {
        let first = if self.retained == Some(span) {
            self.samples.len().saturating_sub(2)
        } else {
            let first = self
                .bracket(span, limit)
                .or_else(|| {
                    let later = newest_at?.checked_sub(limit).filter(|&at| at > span.until)?;
                    self.bracket(CaptureSpan::at(later), limit)
                })
                .ok_or(Unavailable { source, fault: SourceFault::Stale })?;
            self.rects.clear();
            first
        };
        let mut known: HashSet<_> = self.rects.iter().copied().collect();
        for sample in self.samples.iter().skip(first) {
            for &rect in &sample.rects {
                if known.insert(rect) {
                    if self.rects.len() >= a11y::MAX_NODES {
                        self.retained = None;
                        return Err(Unavailable { source, fault: SourceFault::Failed });
                    }
                    self.rects.push(rect);
                }
            }
        }
        self.retained = Some(span);
        set.add_redactions(&self.rects);
        Ok(())
    }
}

/// The App Lens a frame is captured for. `Shown` carries the lens and the desktop rectangle the
/// frame was cropped to; `Paused` is a lens that shows nothing, with the reason it paused, or none
/// when its crop cannot be encoded; `Unanchored` is a lens whose frame is a portal window stream,
/// which lies somewhere on the desktop the session cannot tell.
#[derive(Debug, Clone, Copy)]
pub(crate) enum LensFrame<'a> {
    Off,
    Paused(Option<LensPause>),
    Shown(&'a Lens, WindowRect),
    Unanchored(&'a Lens),
}

impl LensFrame<'_> {
    /// Adds what a shown lens masks over `snapshots` to `set`.
    fn confine(
        self,
        mut set: ProtectedSet,
        snapshots: &[Arc<WindowSnapshot>],
        context: &ResolveContext<'_>,
        overlay: Option<WindowId>,
    ) -> Result<ProtectedSet, WindowSourceUnavailable> {
        if let Self::Shown(lens, area) = self {
            let cover = lens.cover(area, snapshots, context.pixels_at, context.max_snapshot_age, overlay)?;
            set.confine(area, cover.rects, cover.visible, cover.moving);
        }
        Ok(set)
    }
}

/// The capturer's per-frame masking state. `prepare` runs before resampling, `paint` or
/// `curtain_frame` builds the encoder input, and `commit` runs once the frame is encoded.
pub(crate) struct MaskStage {
    provider: Arc<PrivacyMaskProvider>,
    masker: Masker,
    set: ProtectedSet,
    geometry: Option<MaskGeometry>,
    area: DesktopRect,
    style: MaskStyle,
    revision: u64,
    serial: Option<u64>,
    lens_revision: Option<u64>,
    current: EncodedMask,
    previous: Option<EncodedMask>,
    last_epoch: Option<u64>,
    fail_closed: Option<Unavailable>,
    fail_caption: String,
    moving: bool,
    lens_paused: Option<&'static str>,
    bracket: Option<CachedBracket>,
    accessibility: AccessibilityHistory,
    curtain: Vec<u8>,
    published: Option<Arc<FrameMask>>,
    resumed: Option<Instant>,
    was_release_pending: bool,
}

impl MaskStage {
    pub(crate) fn new(provider: Arc<PrivacyMaskProvider>) -> Self {
        let fail_closed = provider.health().fail_closed();
        Self {
            fail_closed,
            fail_caption: fail_closed.map(Unavailable::caption).unwrap_or_default(),
            provider,
            masker: Masker::new(),
            set: ProtectedSet::default(),
            geometry: None,
            area: DesktopRect::from_edges(0.0, 0.0, 0.0, 0.0),
            style: MaskStyle::default(),
            revision: 0,
            lens_revision: None,
            serial: None,
            current: EncodedMask::default(),
            previous: None,
            last_epoch: None,
            moving: false,
            lens_paused: None,
            bracket: None,
            accessibility: AccessibilityHistory::default(),
            curtain: Vec::new(),
            published: None,
            resumed: None,
            was_release_pending: false,
        }
    }

    pub(crate) fn before_capture(&mut self, display: &DisplayInfo, fps: u32) {
        let now = Instant::now();
        let state = self.provider.policy.load();
        let enforced = self.provider.enforced(&state, display, now, staleness_limit(fps));
        let policy = enforced.policy.as_ref();
        if !self.accessibility.covers(state.revision(), &enforced.revealed) {
            self.accessibility.revision = Some(state.revision());
            self.accessibility.samples.clear();
        }
        self.accessibility.revealed = enforced.revealed.iter().copied().cloned().collect();
        if policy.accessibility_source().is_none() || state.curtain_active() {
            self.accessibility.samples.clear();
            return;
        }
        let scope = self.provider.scope.load();
        let context = ResolveContext {
            now,
            pixels_at: now,
            display,
            max_snapshot_age: staleness_limit(fps),
            known_windows: &scope.known_windows,
            excluded_workspaces: &scope.excluded_workspaces,
            excluded_displays: &scope.excluded_displays,
            overlay_window: self.provider.overlay_window(),
        };
        let sample = self.provider.accessibility_sample(policy, &context, &ProtectedSet::default(), &[]);
        let _ = self.accessibility.record(sample);
    }

    /// Binds the session's live desktop annotation overlay link on the shared mask provider.
    pub(crate) fn set_desktop_overlay(&self, link: Option<OverlayLink>) {
        self.provider.set_desktop_overlay(link);
    }

    /// Decides how to mask a frame whose `capture` geometry spans desktop `area` of `display`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn prepare(
        &mut self,
        display: &DisplayInfo,
        area: DesktopRect,
        capture: CaptureGeometry,
        lens: LensFrame<'_>,
        lens_slot: Option<&LensSlot>,
        fps: u32,
        span: CaptureSpan,
        newest_at: Option<Instant>,
        cancel: Option<&AtomicBool>,
    ) -> Result<FrameDecision, PlatformError> {
        let size = (capture.encoded_width, capture.encoded_height);
        self.area = area;
        let captured_lens_revision = match lens {
            LensFrame::Shown(lens, _) | LensFrame::Unanchored(lens) => Some(lens.revision()),
            LensFrame::Off | LensFrame::Paused(_) => None,
        };
        self.lens_revision = captured_lens_revision;
        let provider = Arc::clone(&self.provider);
        let active_slot = lens_slot.unwrap_or_else(|| provider.lens());
        let health = provider.health();
        let limit = staleness_limit(fps);
        loop {
            let desktop = provider.desktop().poll();
            if desktop.access == DesktopAccess::SwitchedAway || desktop.resumed_at.is_some_and(|at| span.from < at) {
                return Err(PlatformError::DesktopPaused);
            }
            let epoch = health.protect_epoch();
            let live_lens_revision = active_slot.load().map(|l| l.revision());
            let lens_changed_mid_capture =
                !matches!(lens, LensFrame::Paused(_)) && live_lens_revision != captured_lens_revision;
            let state = provider.policy().load();
            self.revision = state.revision();
            self.serial = None;
            self.moving = false;
            self.lens_paused = None;
            let scope = provider.scope.load();
            let before_resume = state.resumed_at.is_some_and(|at| span.from < at);
            let resumed = state.resumed_at.filter(|_| !state.curtain_active() && !before_resume);
            let lifted = resumed.is_some() && resumed != self.resumed;
            let now = Instant::now();
            let guards = provider.policy().guards(display, span.from.min(now), now);
            let release_pending = active_slot.release_pending() || provider.lens().release_pending();
            let in_transition = active_slot.in_transition() || provider.lens().in_transition();
            let transition_curtain = release_pending || lens_changed_mid_capture || in_transition;
            let release_lifted = self.was_release_pending && !transition_curtain;
            if !state.masks_pixels()
                && guards.is_empty()
                && scope.excludes_nothing()
                && !before_resume
                && !transition_curtain
                && matches!(lens, LensFrame::Off)
            {
                if active_slot.in_transition() || provider.lens().in_transition() || health.protect_epoch() != epoch {
                    continue;
                }
                let after_desktop = provider.desktop().poll();
                if after_desktop.access == DesktopAccess::SwitchedAway || after_desktop.generation != desktop.generation
                {
                    return Err(PlatformError::DesktopPaused);
                }
                self.current.clear(size);
                self.fail_closed_transition(None);
                self.resumed = resumed;
                self.was_release_pending = false;
                let keyframe = lifted || release_lifted || health.keyframe_epoch() < epoch;
                return Ok(FrameDecision { plan: FramePlan::Clear, epoch, keyframe });
            }

            let enforced = provider.enforced(&state, display, now, limit).with_guards(&guards);
            let policy = enforced.policy.as_ref();
            let geometry = MaskGeometry::new(self.area, capture)?;
            let (plan, failure) = if let Some(failure) = provider.shield_failure(&state, limit) {
                self.current.cover_frame(size);
                (FramePlan::Curtain, Some(failure))
            } else if state.curtain_active() || before_resume {
                self.current.cover_frame(size);
                (FramePlan::Curtain, None)
            } else if transition_curtain {
                self.lens_revision = None;
                self.current.cover_frame(size);
                self.lens_paused = Some(LENS_PAUSED_CAPTION);
                (FramePlan::Curtain, None)
            } else if let LensFrame::Paused(reason) = lens {
                self.current.cover_frame(size);
                self.lens_paused = Some(reason.map_or(LENS_PAUSED_CAPTION, LensPause::caption));
                (FramePlan::Curtain, None)
            } else if let LensFrame::Unanchored(_) = lens {
                if policy.places_masks(now) || !scope.excludes_nothing() {
                    self.current.cover_frame(size);
                    self.lens_paused = Some(PORTAL_WINDOW_MASKS_CAPTION);
                    (FramePlan::Curtain, None)
                } else {
                    self.current.clear(size);
                    self.set = ProtectedSet::default();
                    (FramePlan::Clear, None)
                }
            } else {
                let overlay = provider.overlay_window();
                let context = ResolveContext {
                    now,
                    pixels_at: span.from,
                    display,
                    max_snapshot_age: limit,
                    known_windows: &scope.known_windows,
                    excluded_workspaces: &scope.excluded_workspaces,
                    excluded_displays: &scope.excluded_displays,
                    overlay_window: overlay,
                };
                let tracking = matches!(lens, LensFrame::Shown(..))
                    || state.follows_focus()
                    || ProtectedSet::needs_window_tracking(
                        policy,
                        &scope.excluded_workspaces,
                        &scope.excluded_displays,
                        now,
                    );
                let resolved = if tracking {
                    let fresh = !self.keeps_bracket(span, limit);
                    let arrival = match self.window_bracket(span, limit, cancel)? {
                        Ok(_) if fresh => continue,
                        Ok(bracket) => {
                            self.serial = bracket.iter().map(|snapshot| snapshot.serial()).max();
                            let held =
                                provider.enforced_over(&state, display, &bracket, now, limit).with_guards(&guards);
                            ProtectedSet::resolve_bracket(&held.policy, &bracket, &context)
                                .and_then(|set| lens.confine(set, &bracket, &context, context.overlay_window))
                        }
                        Err(unavailable) => Err(unavailable),
                    };
                    let later = newest_at.and_then(|at| at.checked_sub(limit)).filter(|later| *later > span.until);
                    match later {
                        Some(later) if !arrival.as_ref().is_ok_and(|set| set.moving().is_empty()) => {
                            match self.settled_bracket(span, later, limit, (&state, &guards), lens, context) {
                                Some(_) if fresh => continue,
                                Some(set) => Ok(set),
                                None => arrival,
                            }
                        }
                        _ => arrival,
                    }
                } else {
                    ProtectedSet::resolve(policy, None, &context)
                };
                let resolved = resolved.map_err(|e| Unavailable::from(&e)).and_then(|mut set| {
                    if let Some(source) = policy.accessibility_source()
                        && set.moving().is_empty()
                    {
                        if !self.accessibility.covers(state.revision(), &enforced.revealed)
                            || self.accessibility.samples.is_empty()
                        {
                            return Err(Unavailable { source, fault: SourceFault::Failed });
                        }
                        let bracket =
                            self.bracket.as_ref().filter(|b| b.span == span).map_or(&[][..], |b| b.snapshots.as_ref());
                        let sample = provider.accessibility_sample(policy, &context, &set, bracket);
                        self.accessibility
                            .record(sample)
                            .map_err(|_| Unavailable { source, fault: SourceFault::Failed })?;
                        self.accessibility.cover(span, newest_at, limit, &mut set, source)?;
                    }
                    Ok::<_, Unavailable>(set)
                });
                match resolved {
                    Ok(set) if !set.moving().is_empty() => {
                        self.current.cover_frame(size);
                        self.moving = true;
                        self.set = set;
                        (FramePlan::Curtain, None)
                    }
                    Ok(set) => {
                        self.current.cover(&geometry, &set)?;
                        self.set = set;
                        (if self.current.is_empty() { FramePlan::Clear } else { FramePlan::Mask }, None)
                    }
                    Err(unavailable) => {
                        self.current.cover_frame(size);
                        (FramePlan::Curtain, Some(unavailable))
                    }
                }
            };

            let entering_failure = failure.is_some() && failure != self.fail_closed;
            let growth = entering_failure || self.current.grows_from(self.previous.as_ref());
            let moved = self.last_epoch.is_some_and(|last| epoch > last);
            let epoch = if growth && !moved {
                match health.raise_protect_epoch_from(epoch)? {
                    Some(raised) => raised,
                    None => continue,
                }
            } else {
                epoch
            };
            if !transition_curtain
                && (active_slot.in_transition() || provider.lens().in_transition() || health.protect_epoch() != epoch)
            {
                continue;
            }
            let after_desktop = provider.desktop().poll();
            if after_desktop.access == DesktopAccess::SwitchedAway || after_desktop.generation != desktop.generation {
                return Err(PlatformError::DesktopPaused);
            }
            self.fail_closed_transition(failure);
            self.geometry = Some(geometry);
            self.style = state.policy().mask_style;
            self.resumed = resumed;
            self.was_release_pending = transition_curtain;
            return Ok(FrameDecision {
                plan,
                epoch,
                keyframe: lifted || release_lifted || growth || health.keyframe_epoch() < epoch,
            });
        }
    }

    pub(crate) fn paint(&mut self, rgba: &mut [u8]) -> Result<(), PlatformError> {
        let geometry = self.geometry.as_ref().ok_or_else(missing_geometry)?;
        let exclusions: Vec<ExclusionRect<'_>> = self
            .set
            .rects()
            .iter()
            .map(|protected| ExclusionRect { rect: protected.rect.into(), label: &protected.protection.label })
            .collect();
        let spotlights: Vec<DesktopRect> = self.set.spotlights().iter().map(|&rect| rect.into()).collect();
        let plan = MaskPlan { style: self.style, curtain: None, exclusions: &exclusions, spotlights: &spotlights };
        self.masker.paint(rgba, geometry, &plan)
    }

    pub(crate) fn curtain_frame(&mut self) -> Result<&[u8], PlatformError> {
        let geometry = self.geometry.as_ref().ok_or_else(missing_geometry)?;
        let (width, height) = geometry.encoded_size();
        self.curtain.resize(width as usize * height as usize * 4, 0);
        let (caption, style) = match self.fail_closed {
            Some(_) => (self.fail_caption.as_str(), MaskStyle::OpaqueLabeled),
            None if self.moving => (MOVING_CAPTION, self.style),
            None => match self.lens_paused {
                Some(caption) => (caption, MaskStyle::OpaqueLabeled),
                None => (CURTAIN_CAPTION, self.style),
            },
        };
        let plan = MaskPlan { style, curtain: Some(caption), exclusions: &[], spotlights: &[] };
        self.masker.paint(&mut self.curtain, geometry, &plan)?;
        Ok(&self.curtain)
    }

    pub(crate) fn commit(&mut self, epoch: u64) {
        let encoded = self.previous.get_or_insert_with(EncodedMask::default);
        mem::swap(encoded, &mut self.current);
        self.last_epoch = Some(epoch);
        let unchanged = self.published.as_deref().is_some_and(|last| {
            (last.revision, last.protect_epoch, last.snapshot_serial, last.lens_revision, last.area)
                == (self.revision, epoch, self.serial, self.lens_revision, self.area)
                && last.mask == *encoded
        });
        if !unchanged {
            let mask = Arc::new(FrameMask {
                revision: self.revision,
                protect_epoch: epoch,
                snapshot_serial: self.serial,
                lens_revision: self.lens_revision,
                area: self.area,
                mask: encoded.clone(),
            });
            self.provider.health().publish_frame_mask(Arc::clone(&mask));
            self.published = Some(mask);
        }
    }

    /// The window snapshots that bracket this frame's pixels. A source that hands back a buffer it
    /// already delivered reports the same span, and gets the same bracket, so a static screen keeps
    /// its mask after the publisher has dropped those snapshots.
    fn keeps_bracket(&self, span: CaptureSpan, limit: Duration) -> bool {
        self.bracket.as_ref().is_some_and(|cached| (cached.span, cached.limit) == (span, limit))
    }

    fn window_bracket(
        &mut self,
        span: CaptureSpan,
        limit: Duration,
        cancel: Option<&AtomicBool>,
    ) -> Result<Result<Bracket, WindowSourceUnavailable>, PlatformError> {
        if let Some(cached) = self.bracket.as_ref().filter(|_| self.keeps_bracket(span, limit)) {
            return Ok(Ok(Arc::clone(&cached.snapshots)));
        }
        let Some(windows) = &self.provider.windows else {
            return Ok(Err(WindowSourceUnavailable::Missing));
        };
        match windows.bracket(span, limit, cancel) {
            Ok(snapshots) => {
                let snapshots: Bracket = snapshots.into();
                self.bracket = Some(CachedBracket { span, limit, snapshots: Arc::clone(&snapshots) });
                Ok(Ok(snapshots))
            }
            Err(BracketError::Unavailable(unavailable)) => Ok(Err(unavailable)),
            Err(BracketError::Cancelled) => Err(PlatformError::Capture(BracketError::Cancelled.to_string())),
        }
    }

    /// Brackets a retained buffer at `later` in place of its arrival, and keeps that bracket for
    /// the buffer when it shows no protected window moving. The buffer was still the newest when
    /// the capture began, and a compositor sends a buffer within `limit` of any change to the
    /// screen, so the pixels show the screen as it was at `later`.
    fn settled_bracket(
        &mut self,
        span: CaptureSpan,
        later: Instant,
        limit: Duration,
        (state, guards): (&PrivacyPolicyState, &[RegionMask]),
        lens: LensFrame<'_>,
        context: ResolveContext<'_>,
    ) -> Option<ProtectedSet> {
        let windows = self.provider.windows.as_ref()?;
        let snapshots: Bracket = windows.bracket(CaptureSpan::at(later), limit, None).ok()?.into();
        let context = ResolveContext { pixels_at: later, overlay_window: self.provider.overlay_window(), ..context };
        let held =
            self.provider.enforced_over(state, context.display, &snapshots, context.now, limit).with_guards(guards);
        let set = ProtectedSet::resolve_bracket(&held.policy, &snapshots, &context)
            .and_then(|set| lens.confine(set, &snapshots, &context, context.overlay_window))
            .ok()?;
        if !set.moving().is_empty() {
            return None;
        }
        self.serial = snapshots.iter().map(|snapshot| snapshot.serial()).max();
        self.bracket = Some(CachedBracket { span, limit, snapshots });
        Some(set)
    }

    pub(crate) fn fail_closed(&self) -> Option<Unavailable> {
        self.fail_closed
    }

    pub(crate) fn windows(&self) -> Option<&crate::window_tracking::WindowSnapshotPublisher> {
        self.provider.windows()
    }

    fn fail_closed_transition(&mut self, next: Option<Unavailable>) {
        if next == self.fail_closed {
            return;
        }
        match next {
            Some(reason) => {
                tracing::warn!("Privacy mask source failed ({reason}). Streaming curtain frames");
                self.fail_caption = reason.caption();
            }
            None => tracing::info!("Privacy mask sources recovered"),
        }
        self.provider.health().set_fail_closed(next);
        self.fail_closed = next;
    }
}

fn missing_geometry() -> PlatformError {
    PlatformError::Capture("privacy mask geometry was not prepared for this frame".into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::PictureSize;
    use crate::lens::{LensReleaseHook, LensScope, LensTarget};
    use crate::privacy::{
        AppMatch, AppRule, NormalizedRect, PolicyEdit, PolicyOrigin, PrivacyPolicy, PrivacyProfile, RegionKind,
        RuleMode, RuleScope,
    };
    use crate::window_tracking::{
        WindowId, WindowInfo, WindowQuery, WindowRect, WindowSnapshotPublisher, WindowTrackingCapability,
    };

    fn display() -> DisplayInfo {
        DisplayInfo {
            id: 1,
            name: "DP-1".into(),
            x: 100,
            y: 50,
            width: 800,
            height: 600,
            scale_factor: 1.0,
            is_primary: true,
        }
    }

    fn window(id: u64, app_id: &str, bounds: WindowRect, focused: bool, z_index: u32) -> WindowInfo {
        WindowInfo {
            id: WindowId(id),
            app_id: Some(app_id.into()),
            title: Some(format!("Secret-{app_id}")),
            bounds,
            z_index,
            is_visible: true,
            is_focused: focused,
            ..Default::default()
        }
    }

    fn snapshot_with(windows: Vec<WindowInfo>) -> WindowSnapshotPublisher {
        let publisher = WindowSnapshotPublisher::new();
        publisher.publish_query(WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows,
            shown_workspaces: Vec::new(),
            focus_known: true,
            popups_known: true,
        });
        publisher
    }

    #[test]
    fn check_target_enforces_regions_spotlights_curtain_guards_and_denied_windows() {
        let disp = display();
        let policy = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
        let provider = PrivacyMaskProvider::new(policy.clone());
        let allowed_rect = WindowRect::new(disp.x + 50, disp.y + 50, 80, 30);
        let masked_rect = WindowRect::new(disp.x + 500, disp.y + 300, 80, 30);

        assert_eq!(provider.check_screen(&disp, 4), Ok(()));
        assert_eq!(provider.check_target(&disp, allowed_rect, false, 4), Ok(()));
        assert_eq!(
            provider.check_target(&disp, WindowRect::new(disp.x, disp.y, 0, 10), false, 4),
            Err(BlockReason::MaskedRegion)
        );

        // Masked region blocks overlapping rect and leaves disjoint rect allowed.
        policy
            .update(
                PolicyEdit::AddRegion(RegionMask {
                    id: "right".into(),
                    label: "Right".into(),
                    kind: RegionKind::Exclude,
                    display: None,
                    rect: NormalizedRect::new(0.5, 0.0, 0.5, 1.0).unwrap(),
                    enabled: true,
                    scope: RuleScope::Session,
                }),
                PolicyOrigin::Session,
            )
            .unwrap();
        assert_eq!(provider.check_target(&disp, allowed_rect, false, 4), Ok(()));
        assert_eq!(provider.check_target(&disp, masked_rect, false, 4), Err(BlockReason::MaskedRegion));

        // Spotlight requires the entire target rectangle to sit inside the spotlight.
        policy
            .update(
                PolicyEdit::AddRegion(RegionMask {
                    id: "spot".into(),
                    label: String::new(),
                    kind: RegionKind::Spotlight,
                    display: None,
                    rect: NormalizedRect::new(0.0, 0.0, 0.25, 0.25).unwrap(),
                    enabled: true,
                    scope: RuleScope::Session,
                }),
                PolicyOrigin::Session,
            )
            .unwrap();
        assert_eq!(provider.check_target(&disp, allowed_rect, false, 4), Ok(()));
        assert_eq!(
            provider.check_target(&disp, WindowRect::new(disp.x + 180, disp.y + 50, 40, 30), false, 4),
            Err(BlockReason::OutsideGeofence)
        );

        // Curtain blocks both check_screen and check_target.
        policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
        assert_eq!(provider.check_screen(&disp, 4), Err(BlockReason::CurtainActive));
        assert_eq!(provider.check_target(&disp, allowed_rect, false, 4), Err(BlockReason::CurtainActive));
        policy.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();

        // Display-wide screen guard blocks screen and target.
        let guard = policy.guard_display(&disp, "Selecting").unwrap();
        assert_eq!(provider.check_screen(&disp, 4), Err(BlockReason::MaskedRegion));
        assert_eq!(provider.check_target(&disp, allowed_rect, false, 4), Err(BlockReason::MaskedRegion));
        guard.release_at(Instant::now() - super::super::GUARD_LINGER - Duration::from_millis(5));
        assert_eq!(provider.check_target(&disp, allowed_rect, false, 4), Ok(()));

        // Fail-closed health blocks screen and target.
        provider
            .health()
            .set_fail_closed(Some(Unavailable { source: MaskSource::LockState, fault: SourceFault::Failed }));
        assert_eq!(provider.check_screen(&disp, 4), Err(BlockReason::MaskSourceUnavailable));
        assert_eq!(provider.check_target(&disp, allowed_rect, false, 4), Err(BlockReason::MaskSourceUnavailable));
        provider.health().set_fail_closed(None);

        // Denied app window blocks overlapping rect and (with check_focus=true) blocks even a non-overlapping rect.
        let vault_policy = PrivacyPolicy {
            app_rules: vec![AppRule {
                enabled: true,
                id: "deny-vault".into(),
                label: "Vault".into(),
                mode: RuleMode::Deny,
                matcher: AppMatch { app_id: Some("org.example.Vault".into()), ..AppMatch::default() },
                scope: RuleScope::Persistent,
            }],
            ..PrivacyPolicy::default()
        };
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, vault_policy).unwrap();
        let publisher = snapshot_with(vec![
            window(1, "org.example.Orders", WindowRect::new(disp.x, disp.y, 400, 600), false, 1),
            window(2, "org.example.Vault", WindowRect::new(disp.x + 400, disp.y, 400, 600), true, 2),
        ]);
        let provider = PrivacyMaskProvider::new(handle).with_windows(publisher.clone());
        assert_eq!(provider.check_target(&disp, allowed_rect, false, 4), Ok(()));
        assert_eq!(provider.check_target(&disp, allowed_rect, true, 4), Err(BlockReason::DeniedApp));
        assert_eq!(provider.check_target(&disp, masked_rect, false, 4), Err(BlockReason::DeniedApp));

        // Failed window snapshot fails closed when window rules are active.
        publisher.publish_failure(Instant::now(), "compositor disconnected");
        assert_eq!(provider.check_screen(&disp, 4), Err(BlockReason::WindowTrackingUnavailable));
        assert_eq!(provider.check_target(&disp, allowed_rect, false, 4), Err(BlockReason::WindowTrackingUnavailable));
    }

    #[test]
    fn check_target_with_focus_and_spatial_mask_requires_fresh_matching_native_focus() {
        let disp = display();
        let region_policy = PrivacyPolicy {
            regions: vec![RegionMask {
                id: "right".into(),
                label: "Right".into(),
                kind: RegionKind::Exclude,
                display: None,
                rect: NormalizedRect::new(0.5, 0.0, 0.5, 1.0).unwrap(),
                enabled: true,
                scope: RuleScope::Persistent,
            }],
            ..PrivacyPolicy::default()
        };
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, region_policy).unwrap();
        let allowed_rect = WindowRect::new(disp.x + 50, disp.y + 50, 80, 30);

        // Without a window tracker, typing (check_focus=true) under a spatial mask fails closed.
        let no_windows = PrivacyMaskProvider::new(handle.clone());
        assert_eq!(no_windows.check_target(&disp, allowed_rect, false, 4), Ok(()));
        assert_eq!(no_windows.check_target(&disp, allowed_rect, true, 4), Err(BlockReason::WindowTrackingUnavailable));

        // With a fresh snapshot where the focused window contains `allowed_rect`, typing is allowed.
        let publisher = snapshot_with(vec![
            window(1, "org.example.Orders", WindowRect::new(disp.x, disp.y, 400, 600), true, 1),
            window(2, "org.example.Chat", WindowRect::new(disp.x + 400, disp.y, 400, 600), false, 2),
        ]);
        let provider = PrivacyMaskProvider::new(handle.clone()).with_windows(publisher.clone());
        assert_eq!(provider.check_target(&disp, allowed_rect, true, 4), Ok(()));

        // Focus moves to the window inside the masked region -> fails closed with MaskedRegion.
        publisher.publish_query(WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: vec![
                window(1, "org.example.Orders", WindowRect::new(disp.x, disp.y, 400, 600), false, 1),
                window(2, "org.example.Chat", WindowRect::new(disp.x + 400, disp.y, 400, 600), true, 2),
            ],
            shown_workspaces: Vec::new(),
            focus_known: true,
            popups_known: true,
        });
        assert_eq!(provider.check_target(&disp, allowed_rect, true, 4), Err(BlockReason::MaskedRegion));

        // Focus moves to another unmasked window that does not contain `allowed_rect` -> fails closed.
        publisher.publish_query(WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: vec![
                window(1, "org.example.Orders", WindowRect::new(disp.x, disp.y, 200, 200), false, 1),
                window(3, "org.example.Other", WindowRect::new(disp.x + 200, disp.y, 180, 200), true, 2),
            ],
            shown_workspaces: Vec::new(),
            focus_known: true,
            popups_known: true,
        });
        assert_eq!(provider.check_target(&disp, allowed_rect, true, 4), Err(BlockReason::WindowTrackingUnavailable));

        // Even with only an app rule (no spatial masks), Full geometry rejects typing when focus is
        // on another allowed window that does not contain `allowed_rect`.
        let app_only_policy = PrivacyPolicy {
            app_rules: vec![AppRule {
                enabled: true,
                id: "deny-vault".into(),
                label: "Vault".into(),
                mode: RuleMode::Deny,
                matcher: AppMatch { app_id: Some("org.example.Vault".into()), ..AppMatch::default() },
                scope: RuleScope::Persistent,
            }],
            ..PrivacyPolicy::default()
        };
        let app_only_handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, app_only_policy).unwrap();
        let app_only_provider = PrivacyMaskProvider::new(app_only_handle).with_windows(publisher);
        assert_eq!(
            app_only_provider.check_target(&disp, allowed_rect, true, 4),
            Err(BlockReason::WindowTrackingUnavailable)
        );
    }

    #[test]
    fn capture_stays_curtained_after_lens_clear_or_switch_until_input_release_acks() {
        let display = DisplayInfo {
            id: 1,
            name: "TEST-1".into(),
            x: 0,
            y: 0,
            width: 640,
            height: 400,
            scale_factor: 1.0,
            is_primary: true,
        };
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
        let provider = Arc::new(PrivacyMaskProvider::new(handle));
        let slot = Arc::clone(provider.lens());
        let noop_hook: Arc<LensReleaseHook> = Arc::new(|_| {});
        let (_guard, _) = slot.register_live_input(&noop_hook);
        let rect = WindowRect::new(0, 0, 640, 400);
        let pic = PictureSize { width: 640, height: 400 };
        slot.show(LensScope::from(LensTarget::Window(WindowId(1))), rect, pic).unwrap();

        let mut stage = MaskStage::new(Arc::clone(&provider));
        let geometry =
            CaptureGeometry { source_width: 640, source_height: 400, encoded_width: 640, encoded_height: 400 };
        let area = DesktopRect::from(&display);

        // Exiting the lens while the live input executor has not yet acknowledged release must
        // keep capture curtained (never showing unmasked full desktop before keys are released).
        let epoch_before = provider.health().protect_epoch();
        slot.clear();
        assert!(provider.health().protect_epoch() > epoch_before, "clear must raise protect_epoch");
        assert!(slot.release_pending());
        let during = stage
            .prepare(
                &display,
                area,
                geometry,
                LensFrame::Off,
                Some(&slot),
                10,
                CaptureSpan::at(Instant::now()),
                None,
                None,
            )
            .unwrap();
        assert_eq!(during.plan, FramePlan::Curtain);
        stage.commit(during.epoch);

        // Once the input worker acknowledges release, capture resumes clear on an IDR keyframe.
        slot.ack_release(slot.pauses());
        assert!(!slot.release_pending());
        let after = stage
            .prepare(
                &display,
                area,
                geometry,
                LensFrame::Off,
                Some(&slot),
                10,
                CaptureSpan::at(Instant::now()),
                None,
                None,
            )
            .unwrap();
        assert_eq!(after.plan, FramePlan::Clear);
        assert!(after.keyframe);
        stage.commit(after.epoch);

        // Same curtain guarantee and protect_epoch bump on live `switch_to()`.
        let epoch_before_switch = provider.health().protect_epoch();
        let switched = slot.switch_to(LensScope::from(LensTarget::Window(WindowId(2))), rect, pic).unwrap();
        assert!(provider.health().protect_epoch() > epoch_before_switch, "switch_to must raise protect_epoch");
        assert!(slot.release_pending());
        let during_switch = stage
            .prepare(
                &display,
                area,
                geometry,
                LensFrame::Shown(&switched, rect),
                Some(&slot),
                10,
                CaptureSpan::at(Instant::now()),
                None,
                None,
            )
            .unwrap();
        assert_eq!(during_switch.plan, FramePlan::Curtain);
        stage.commit(during_switch.epoch);

        // An in-flight capture that loaded `LensFrame::Off` (full desktop) before `switch_to`
        // must be curtained even after release has been acknowledged so stale full-desktop pixels
        // are never stamped with the post-switch protect_epoch.
        slot.ack_release(slot.pauses());
        assert!(!slot.release_pending());
        let in_flight = stage
            .prepare(
                &display,
                area,
                geometry,
                LensFrame::Off,
                Some(&slot),
                10,
                CaptureSpan::at(Instant::now()),
                None,
                None,
            )
            .unwrap();
        assert_eq!(in_flight.plan, FramePlan::Curtain);
    }

    #[test]
    fn pre_registration_lens_switch_uncurtains_without_second_switch_and_preserves_outstanding_release() {
        let display = DisplayInfo {
            id: 1,
            name: "TEST-1".into(),
            x: 0,
            y: 0,
            width: 640,
            height: 400,
            scale_factor: 1.0,
            is_primary: true,
        };
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
        let provider = Arc::new(PrivacyMaskProvider::new(handle));
        let slot = Arc::clone(provider.lens());
        let rect = WindowRect::new(0, 0, 640, 400);
        let pic = PictureSize { width: 640, height: 400 };

        // Simulate startup: GUI activates App Lens via `switch_to()` after `bind_with_meta`,
        // BEFORE `DesktopCommandExecutor` registers its live input hook.
        let switched = slot.switch_to(LensScope::from(LensTarget::Window(WindowId(1))), rect, pic).unwrap();
        assert!(!slot.release_pending());

        // Now executor registers: startup must NOT get stuck in `release_pending` curtain.
        let noop_hook: Arc<LensReleaseHook> = Arc::new(|_| {});
        let (_guard1, pauses1) = slot.register_live_input(&noop_hook);
        assert_eq!(pauses1, slot.pauses());
        assert!(!slot.release_pending(), "pre-registration switch must not trap capture in a curtain");

        let mut stage = MaskStage::new(Arc::clone(&provider));
        let geometry =
            CaptureGeometry { source_width: 640, source_height: 400, encoded_width: 640, encoded_height: 400 };
        let area = DesktopRect::from(&display);
        // Clear the lens before any input was held (hook is noop so test checks real pending):
        // First verify the pre-registration switch itself was NOT curtained by `release_pending`:
        // (with no window snapshot it would only curtain for window tracking, so verify `clear()`
        // after registration DOES arm `release_pending`, and a second registration does NOT clear
        // that real outstanding release!)
        let _ = switched;
        slot.clear();
        assert!(slot.release_pending(), "post-registration transition must arm release_pending");
        let during = stage
            .prepare(
                &display,
                area,
                geometry,
                LensFrame::Off,
                Some(&slot),
                10,
                CaptureSpan::at(Instant::now()),
                None,
                None,
            )
            .unwrap();
        assert_eq!(during.plan, FramePlan::Curtain);

        let (_guard2, _) = slot.register_live_input(&noop_hook);
        assert!(
            slot.release_pending(),
            "registering another live input must not acknowledge a real outstanding release"
        );
    }

    #[test]
    fn x11_overlay_is_excluded_from_pending_windows_and_check_target_while_impostor_stays_blocked() {
        use crate::privacy::{AppPolicyMode, AutoShieldConfig};

        let disp = display();
        let overlay_like = |id, z_index, bounds| WindowInfo {
            id: WindowId(id),
            wm_class: Some("opendyv annotations".into()),
            wm_instance: Some("opendyv annotations".into()),
            title: Some("opendyv annotations".into()),
            bounds,
            z_index,
            is_visible: true,
            is_override_redirect: true,
            ..WindowInfo::default()
        };
        let overlay = overlay_like(77, 0, WindowRect::from(&disp));
        let impostor = overlay_like(88, 1, WindowRect::new(disp.x + 400, disp.y + 50, 300, 200));
        let editor = window(1, "org.example.Editor", WindowRect::new(disp.x, disp.y, 350, 500), true, 2);

        let editor_rect = WindowRect::new(disp.x + 40, disp.y + 40, 80, 30);
        let impostor_rect = WindowRect::new(disp.x + 450, disp.y + 80, 80, 30);

        let publisher = snapshot_with(vec![overlay, impostor, editor.clone()]);

        // 1. mask_unknown_windows: overlay omitted from pending_windows and check_target passes on editor;
        //    impostor stays in pending_windows and blocks check_target.
        let unknown_policy = PrivacyPolicy {
            shields: AutoShieldConfig { mask_unknown_windows: true, ..AutoShieldConfig::default() },
            ..PrivacyPolicy::default()
        };
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, unknown_policy).unwrap();
        let provider = PrivacyMaskProvider::new(handle).with_windows(publisher.clone());
        let known = KnownWindows::seeded_from(&snapshot_with(vec![editor]).load());
        provider.set_window_scope(WindowScope { known_windows: known, ..WindowScope::default() });
        let link = OverlayLink::new(PictureSize { width: disp.width, height: disp.height });
        link.set_window(Some(77));
        provider.set_desktop_overlay(Some(link.clone()));

        let pending: Vec<WindowId> = provider.pending_windows(&disp, 4).into_iter().map(|p| p.id()).collect();
        assert_eq!(pending, vec![WindowId(88)], "overlay must not appear as a pending unknown window");
        assert_eq!(provider.check_target(&disp, editor_rect, true, 4), Ok(()));
        assert_eq!(provider.check_target(&disp, impostor_rect, false, 4), Err(BlockReason::UnknownWindow));

        // Clearing the link revokes the exemption immediately.
        link.set_window(None);
        assert_eq!(provider.check_target(&disp, editor_rect, false, 4), Err(BlockReason::UnknownWindow));

        // 2. Allowlist mode: overlay does not block check_target on allowlisted editor; impostor blocks.
        let allowlist_policy = PrivacyPolicy {
            app_policy_mode: AppPolicyMode::Allowlist,
            app_rules: vec![AppRule {
                enabled: true,
                id: "allow-editor".into(),
                label: "Editor".into(),
                mode: RuleMode::Allow,
                matcher: AppMatch { app_id: Some("org.example.Editor".into()), ..AppMatch::default() },
                scope: RuleScope::Persistent,
            }],
            ..PrivacyPolicy::default()
        };
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, allowlist_policy).unwrap();
        let provider = PrivacyMaskProvider::new(handle).with_windows(publisher);
        link.set_window(Some(77));
        provider.set_desktop_overlay(Some(link));
        assert_eq!(provider.check_target(&disp, editor_rect, true, 4), Ok(()));
        assert_eq!(provider.check_target(&disp, impostor_rect, false, 4), Err(BlockReason::DeniedApp));
    }
}
