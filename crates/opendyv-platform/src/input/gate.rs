use std::cell::RefCell;
use std::fmt;
#[cfg(target_os = "linux")]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use enigo::{Button, Coordinate, Key};
use opendyv_protocol::{CommandBody, CommandKind};
use serde::Serialize;

use super::consent::{self, AppKey, ConfirmationRequest, Consent, Moment, Target};
use super::{
    CoordMode, HeldInput, HeldState, InputDriver, parse_hotkey_sequence, parse_key, parse_mouse_button,
    resolve_move_target, resolve_point_checked,
};
use crate::PlatformError;
use crate::desktop::DesktopAccess;
use crate::display::DisplayInfo;
use crate::lens::{Lens, LensSlot, LensTarget};
use crate::privacy::a11y::{Query, Reading};
use crate::privacy::{
    Chord, FrameMask, InputGate, PrivacyMaskProvider, PrivacyPolicy, Segment, Unavailable, WindowScope,
};
#[cfg(target_os = "linux")]
use crate::window_tracking::WindowQuery;
use crate::window_tracking::{
    ProtectedRect, ProtectedSet, ProtectionReason, ResolveContext, WindowId, WindowInfo, WindowRect, WindowSnapshot,
};

const STABLE_PASSES: usize = 4;
/// The label a lens refusal carries in the local audit log.
const LENS_LABEL: &str = "App Lens";

fn lens_label(lens: Option<&Lens>) -> String {
    match lens.and_then(Lens::source) {
        Some(source) => format!("{LENS_LABEL}, from {}", source.name()),
        None => LENS_LABEL.to_owned(),
    }
}

/// Why the input gate refused a command. The wire carries only [`BlockReason::code`], never a
/// window title, app id, rule label or typed text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockReason {
    CurtainActive,
    MaskSourceUnavailable,
    LensPaused,
    LensUnanchored,
    WindowTrackingUnavailable,
    PointerUnknown,
    MaskedRegion,
    OutsideGeofence,
    DeniedApp,
    UnknownWindow,
    SelfWindow,
    DeniedHotkey,
    ConfirmationDenied,
    ConfirmationUnavailable,
    ReleaseUncertain,
}

impl BlockReason {
    pub fn code(self) -> &'static str {
        match self {
            Self::CurtainActive => "curtain_active",
            Self::MaskSourceUnavailable => "mask_source_unavailable",
            Self::LensPaused => "lens_paused",
            Self::LensUnanchored => "lens_unanchored",
            Self::WindowTrackingUnavailable => "window_tracking_unavailable",
            Self::PointerUnknown => "pointer_unknown",
            Self::MaskedRegion => "masked_region",
            Self::OutsideGeofence => "outside_geofence",
            Self::DeniedApp => "denied_app",
            Self::UnknownWindow => "unknown_window",
            Self::SelfWindow => "self_window",
            Self::DeniedHotkey => "denied_hotkey",
            Self::ConfirmationDenied => "confirmation_denied",
            Self::ConfirmationUnavailable => "confirmation_unavailable",
            Self::ReleaseUncertain => "release_uncertain",
        }
    }

    pub(crate) fn of(reason: ProtectionReason) -> Self {
        match reason {
            ProtectionReason::SelfWindow => Self::SelfWindow,
            ProtectionReason::UnknownWindow => Self::UnknownWindow,
            ProtectionReason::DeniedApp
            | ProtectionReason::NotAllowlisted
            | ProtectionReason::ProtectedOwner
            | ProtectionReason::UnownedPopup => Self::DeniedApp,
            ProtectionReason::Notification
            | ProtectionReason::ExcludedWorkspace
            | ProtectionReason::ExcludedDisplay
            | ProtectionReason::MaskedRegion => Self::MaskedRegion,
            ProtectionReason::OutsideLens => Self::OutsideGeofence,
        }
    }
}

impl fmt::Display for BlockReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "blocked_by_privacy_policy:{}", self.code())
    }
}

/// What the gate saw when it last refused a command for a window or a region, for the local
/// audit log. It never goes on the wire: `label` is the rule's own label or a generic default,
/// and `title` is the window's.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BlockDetail {
    pub label: Option<String>,
    pub title: Option<String>,
}

/// The privacy state a session's input gate enforces: the capture's mask provider, so masking and
/// input share one policy, how old a window snapshot may be, and how long after input the desktop
/// may still be moving focus. A command reads windows only from a snapshot taken at least
/// `settle` after the previous command's input ended.
#[derive(Debug, Clone)]
pub struct InputPrivacy {
    pub provider: Arc<PrivacyMaskProvider>,
    pub max_snapshot_age: Duration,
    pub settle: Duration,
}

/// The [`InputPrivacy::settle`] a session uses: long enough for the desktop to move focus after
/// a click or a window-switching shortcut.
pub const FOCUS_SETTLE: Duration = Duration::from_millis(50);

#[derive(Clone)]
pub(super) enum Pointer {
    At((i32, i32)),
    Unknown,
    Deferred,
}

impl Pointer {
    pub(super) fn of(driver: &dyn InputDriver) -> Self {
        driver.location().map_or(Self::Unknown, Self::At)
    }
}

#[derive(Clone)]
pub(super) enum Held {
    Known { keys: Vec<Key>, uncertain: bool },
    Deferred,
}

impl Held {
    pub(super) fn none() -> Self {
        Self::Known { keys: Vec::new(), uncertain: false }
    }

    fn keys(&self) -> &[Key] {
        match self {
            Self::Known { keys, .. } => keys,
            Self::Deferred => &[],
        }
    }

    pub(super) fn of(held: &HeldState, driver: &dyn InputDriver) -> Self {
        let keys = held
            .items
            .iter()
            .filter_map(|entry| match entry.input {
                HeldInput::Key(key) => Some(key),
                HeldInput::Button(_) => None,
            })
            .collect();
        let uncertain = held.items.iter().any(|entry| entry.release_uncertain) || driver.has_any_uncertain_hold();
        Self::Known { keys, uncertain }
    }
}

/// What the gate knows about the backend: how the driver resolves points, where the pointer is,
/// and what it holds. `Deferred` parts are checked again on the input worker, which owns the
/// driver and its held input, or under the X11 server grab, which reads the pointer itself.
/// `lens` is the revision of the lens the command's coordinates were mapped with, if any.
#[derive(Clone)]
pub(crate) struct GateInput {
    pub(super) coord_mode: CoordMode,
    pub(super) pointer: Pointer,
    pub(super) held: Held,
    pub(super) lens: Option<u64>,
}

pub(crate) struct PrivacyGate {
    privacy: InputPrivacy,
    display: DisplayInfo,
    reached: Mutex<Option<AppKey>>,
    sent: Mutex<Option<Instant>>,
    noted: Mutex<BlockDetail>,
    lens: Arc<LensSlot>,
}

/// A command the gate allowed. Before each driver call the backend confirms it, which checks the
/// command again, with the pointer and held input it was allowed with, against the state and
/// clock of that moment.
pub(crate) struct Approval<'a> {
    gate: &'a Arc<PrivacyGate>,
    cmd: &'a CommandBody,
    input: GateInput,
    window_rules: bool,
    consent: &'a Consent,
}

impl<'a> Approval<'a> {
    pub(super) fn grant(
        gate: &'a Arc<PrivacyGate>,
        cmd: &'a CommandBody,
        input: GateInput,
        consent: &'a Consent,
    ) -> Result<Self, PlatformError> {
        Self::grant_for(gate, cmd, input, gate.window_rules_active(), consent)
    }

    /// Allows `cmd` for delivery chosen while window rules were, or were not, active. When they
    /// were not and a rule turns on before an event, the event is refused, since the command was
    /// not sent the way window rules need.
    pub(super) fn grant_for(
        gate: &'a Arc<PrivacyGate>,
        cmd: &'a CommandBody,
        input: GateInput,
        window_rules: bool,
        consent: &'a Consent,
    ) -> Result<Self, PlatformError> {
        let approval = Self { gate, cmd, input, window_rules, consent };
        approval.gate.check(cmd, &approval.input, consent, Moment::Start)?;
        approval.check_window_rules()?;
        Ok(approval)
    }

    pub(crate) fn confirm(&self) -> Result<(), PlatformError> {
        self.gate.check(self.cmd, &self.input, self.consent, Moment::Midway)?;
        self.check_window_rules()
    }

    /// Checks the point a button press or scroll tick lands on, read from the pointer right before
    /// it. A driver that could read the pointer when the command was allowed and cannot now is
    /// checked as if the pointer were unknown.
    pub(crate) fn confirm_at(&self, pointer: Option<(i32, i32)>) -> Result<(), PlatformError> {
        let pointer = match (pointer, &self.input.pointer) {
            (Some(at), _) => Some(Pointer::At(at)),
            (None, Pointer::At(_)) => Some(Pointer::Unknown),
            (None, Pointer::Unknown | Pointer::Deferred) => None,
        };
        if let Some(pointer) = pointer {
            let input = GateInput { pointer, ..self.input.clone() };
            let press = CommandBody { button: self.cmd.button.clone(), ..CommandBody::empty(CommandKind::Click) };
            self.gate.check(&press, &input, self.consent, Moment::Point)?;
        }
        self.check_window_rules()
    }

    fn check_window_rules(&self) -> Result<(), PlatformError> {
        if !self.window_rules && self.gate.window_rules_active() {
            return Err(PlatformError::Blocked(BlockReason::WindowTrackingUnavailable));
        }
        Ok(())
    }

    /// Whether window rules were active when the command was allowed. Text then goes to the driver
    /// one grapheme per call, so the focused window is checked before each one.
    pub(crate) fn window_rules(&self) -> bool {
        self.window_rules
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn grab_check(&self) -> GrabCheck {
        GrabCheck::new(Arc::clone(self.gate), self.cmd.clone(), self.input.clone(), self.consent.clone())
    }
}

/// The check for input that is sent under an X11 server grab: it runs inside the grab, on the
/// windows and the pointer read there, so nothing can change between the check and the input.
#[cfg(target_os = "linux")]
#[derive(Clone)]
pub(crate) struct GrabCheck {
    gate: Arc<PrivacyGate>,
    cmd: CommandBody,
    input: GateInput,
    consent: Consent,
    started: Arc<AtomicBool>,
}

#[cfg(target_os = "linux")]
impl GrabCheck {
    pub(super) fn new(gate: Arc<PrivacyGate>, cmd: CommandBody, input: GateInput, consent: Consent) -> Self {
        Self { gate, cmd, input, consent, started: Arc::default() }
    }

    /// Checks the command with the pointer read under the grab and, when the grab read them, the
    /// windows. Without them it checks against the tracker's latest snapshot. Only the first check
    /// comes before any of the command's input, so only it can ask for a confirmation. Each later
    /// check covers the whole command again, so it must use every approval the command carries.
    pub(crate) fn check(
        &self,
        windows: Option<&Result<WindowQuery, String>>,
        pointer: Option<(i32, i32)>,
    ) -> Result<(), PlatformError> {
        let input = GateInput { pointer: pointer.map_or(Pointer::Unknown, Pointer::At), ..self.input.clone() };
        let read = windows.map(|windows| {
            let snapshot = match windows {
                Ok(query) => WindowSnapshot::new(0, query.clone())
                    .unwrap_or_else(|error| WindowSnapshot::failed(0, query.taken_at, error.to_string())),
                Err(reason) => WindowSnapshot::failed(0, Instant::now(), reason.as_str()),
            };
            Arc::new(snapshot)
        });
        let moment = if self.started.swap(true, Ordering::SeqCst) { Moment::Midway } else { Moment::Start };
        self.gate.check_with(&self.cmd, &input, read.as_ref(), &self.consent, moment)
    }
}

struct Stamp {
    revision: u64,
    serial: Option<u64>,
    epoch: u64,
    keyframe_epoch: u64,
    fail_closed: Option<Unavailable>,
    takeover: bool,
    hand_back: Option<crate::privacy::HandBack>,
    desktop_generation: u64,
    desktop_resume: Option<crate::privacy::DesktopResume>,
    frame: Option<Arc<FrameMask>>,
    scope: Arc<WindowScope>,
    lens: Option<Arc<Lens>>,
    overlay: Option<WindowId>,
}

impl Stamp {
    fn same(&self, other: &Self) -> bool {
        (
            self.revision,
            self.serial,
            self.epoch,
            self.keyframe_epoch,
            self.fail_closed,
            self.takeover,
            self.hand_back,
            self.desktop_generation,
            self.desktop_resume,
            self.overlay,
        ) == (
            other.revision,
            other.serial,
            other.epoch,
            other.keyframe_epoch,
            other.fail_closed,
            other.takeover,
            other.hand_back,
            other.desktop_generation,
            other.desktop_resume,
            other.overlay,
        ) && Arc::ptr_eq(&self.scope, &other.scope)
            && same(&self.frame, &other.frame)
            && same(&self.lens, &other.lens)
    }
}

fn without_transform(lens: &Lens) -> BlockReason {
    if lens.is_unanchored() { BlockReason::LensUnanchored } else { BlockReason::LensPaused }
}

fn same<T>(a: &Option<Arc<T>>, b: &Option<Arc<T>>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => Arc::ptr_eq(a, b),
        (None, None) => true,
        _ => false,
    }
}

impl PrivacyGate {
    pub(super) fn new(privacy: InputPrivacy, display: DisplayInfo) -> Self {
        let lens = Arc::clone(privacy.provider.lens());
        Self {
            privacy,
            display,
            reached: Mutex::new(None),
            sent: Mutex::new(None),
            noted: Mutex::new(BlockDetail::default()),
            lens,
        }
    }

    /// The session's lens, which this gate enforces.
    pub(super) fn lens(&self) -> &Arc<LensSlot> {
        &self.lens
    }

    pub(super) fn provider(&self) -> &Arc<PrivacyMaskProvider> {
        &self.privacy.provider
    }

    /// Records a refusal for a coordinate outside the lens, which the executor makes before it
    /// asks the gate.
    pub(super) fn note_outside_lens(&self) {
        let lens = self.lens.load();
        *self.noted.lock().unwrap_or_else(|e| e.into_inner()) =
            BlockDetail { label: Some(lens_label(lens.as_deref())), title: None };
    }

    fn note_lens(&self, lens: &Lens) {
        *self.noted.lock().unwrap_or_else(|e| e.into_inner()) =
            BlockDetail { label: Some(lens_label(Some(lens))), title: None };
    }

    /// What the last check that refused for a window or a region saw. Every check starts afresh.
    pub(super) fn block_detail(&self) -> BlockDetail {
        std::mem::take(&mut *self.noted.lock().unwrap_or_else(|e| e.into_inner()))
    }

    /// Records that a command's input ended now, so the next command waits for windows read
    /// after the desktop settles.
    pub(super) fn sent(&self) {
        *self.sent.lock().unwrap_or_else(|e| e.into_inner()) = Some(Instant::now());
    }

    /// When the last command's input ended.
    pub(super) fn last_sent(&self) -> Option<Instant> {
        *self.sent.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The moment the tracker's snapshot must postdate before `consent`'s command reads windows,
    /// and how long to wait for one, when the policy reads windows or a takeover hand-back or
    /// desktop-resume barrier is pending.
    pub(super) fn windows_due(&self, consent: &Consent) -> Option<(Instant, Instant)> {
        let after = self.fresh_after(consent)?;
        let resume_waiting = (self.privacy.provider.hand_back().is_some()
            || self.privacy.provider.desktop_resume().is_some())
            && (self.privacy.provider.windows().is_some() || self.privacy.provider.requires_video_keyframe());
        (self.window_rules_active() || resume_waiting).then(|| (after, after + self.privacy.max_snapshot_age))
    }

    /// Whether a pending takeover hand-back or desktop-resume barrier is still waiting for the
    /// post-transition IDR keyframe write to complete on the active video stream.
    pub(super) fn hand_back_keyframe_pending(&self) -> bool {
        let provider = &self.privacy.provider;
        if !provider.requires_video_keyframe() {
            return false;
        }
        let keyframe_epoch = provider.health().keyframe_epoch();
        provider.hand_back().is_some_and(|hb| keyframe_epoch < hb.epoch)
            || provider.desktop_resume().is_some_and(|resume| keyframe_epoch < resume.epoch)
    }

    /// When the tracker's latest snapshot was taken.
    pub(super) fn windows_taken_at(&self) -> Option<Instant> {
        self.privacy.provider.windows().map(|windows| windows.load().taken_at())
    }

    fn fresh_after(&self, consent: &Consent) -> Option<Instant> {
        let after =
            [consent.windows_after(), self.privacy.provider.hand_back_at(), self.privacy.provider.desktop_resumed_at()]
                .into_iter()
                .flatten()
                .max();
        after.map(|after| after + self.privacy.settle)
    }

    /// Records the app `consent`'s command reached last, once it ran, so the app switch gate asks
    /// when the next command reaches another app.
    pub(super) fn commit(&self, consent: &Consent) {
        if let Some(app) = consent.last() {
            *self.reached.lock().unwrap_or_else(|e| e.into_inner()) = Some(app);
        }
    }

    /// Whether the policy needs window data, as app, title and window shield rules do, or a lens
    /// needs the focused window.
    pub(super) fn window_rules_active(&self) -> bool {
        self.privacy.provider.needs_windows(Instant::now()) || self.lens.load().is_some()
    }

    fn check(
        &self,
        cmd: &CommandBody,
        input: &GateInput,
        consent: &Consent,
        moment: Moment,
    ) -> Result<(), PlatformError> {
        self.check_with(cmd, input, None, consent, moment)
    }

    /// Checks one command against the current policy, with the windows `read` for it or else the
    /// tracker's latest snapshot. When the state it reads changes before the check finishes, it
    /// checks again, so the verdict holds for the state current at its return.
    fn check_with(
        &self,
        cmd: &CommandBody,
        input: &GateInput,
        read: Option<&Arc<WindowSnapshot>>,
        consent: &Consent,
        moment: Moment,
    ) -> Result<(), PlatformError> {
        if cmd.kind == CommandKind::Release {
            return Ok(());
        }
        let mut passwords = None;
        for _ in 0..STABLE_PASSES {
            let before = self.stamp();
            let verdict = self.evaluate(cmd, input, read, consent, moment, &mut passwords);
            if self.stamp().same(&before) {
                return verdict;
            }
        }
        blocked(BlockReason::WindowTrackingUnavailable)
    }

    fn stamp(&self) -> Stamp {
        let provider = &self.privacy.provider;
        let health = provider.health();
        Stamp {
            epoch: health.protect_epoch(),
            keyframe_epoch: health.keyframe_epoch(),
            fail_closed: health.fail_closed(),
            takeover: provider.is_takeover_active(),
            hand_back: provider.hand_back(),
            desktop_generation: provider.desktop().generation(),
            desktop_resume: provider.desktop_resume(),
            revision: provider.policy().load().revision(),
            serial: provider.windows().map(|windows| windows.load().serial()),
            frame: health.frame_mask(),
            scope: provider.window_scope(),
            lens: self.lens.load(),
            overlay: provider.overlay_window(),
        }
    }

    fn evaluate(
        &self,
        cmd: &CommandBody,
        input: &GateInput,
        read: Option<&Arc<WindowSnapshot>>,
        consent: &Consent,
        moment: Moment,
        passwords: &mut Option<(Query, Instant, Reading)>,
    ) -> Result<(), PlatformError> {
        *self.noted.lock().unwrap_or_else(|e| e.into_inner()) = BlockDetail::default();
        let provider = &self.privacy.provider;
        let desktop = provider.desktop().poll();
        if desktop.access == DesktopAccess::SwitchedAway || consent.outlived_desktop(desktop.generation) {
            return Err(PlatformError::DesktopPaused);
        }
        if let Held::Known { uncertain: true, .. } = input.held {
            return blocked(BlockReason::ReleaseUncertain);
        }
        let state = provider.policy().load();
        if provider.shield_failure(&state, self.privacy.max_snapshot_age).is_some() {
            return blocked(BlockReason::MaskSourceUnavailable);
        }
        if state.curtain_active() || consent.outlived_curtain(state.resumed_at()) {
            return blocked(BlockReason::CurtainActive);
        }
        if provider.policy().holds_input(&self.display, Instant::now()) {
            return blocked(BlockReason::MaskedRegion);
        }
        if provider.health().fail_closed().is_some() {
            return blocked(BlockReason::MaskSourceUnavailable);
        }
        if provider.is_takeover_active() {
            return Err(PlatformError::Input("ghost desktop is under user takeover".into()));
        }
        if self.lens.in_transition() || provider.lens().in_transition() {
            return blocked(BlockReason::CurtainActive);
        }
        let lens = self.lens.load();
        match (&lens, input.lens) {
            (Some(lens), _) if lens.is_paused() => {
                self.note_lens(lens);
                return blocked(BlockReason::LensPaused);
            }
            (Some(lens), _) if lens.is_unanchored() => {
                self.note_lens(lens);
                return blocked(BlockReason::LensUnanchored);
            }
            (Some(lens), Some(mapped)) if lens.revision() == mapped => {}
            (None, None) => {}
            _ => return blocked(BlockReason::WindowTrackingUnavailable),
        }
        let frame = provider.health().frame_mask();
        if frame.as_ref().is_some_and(|frame| frame.mask.is_full()) {
            return blocked(BlockReason::MaskedRegion);
        }
        let scope = provider.window_scope();
        let now = Instant::now();
        let fresh_after = self.fresh_after(consent);
        let snapshot = match read {
            Some(read) => Some(Arc::clone(read)),
            None => provider
                .windows()
                .map(|windows| windows.load())
                .filter(|snapshot| fresh_after.is_none_or(|after| snapshot.taken_at() >= after)),
        };
        if let Some(hb) = provider.hand_back() {
            if provider.requires_video_keyframe() && provider.health().keyframe_epoch() < hb.epoch {
                return blocked(BlockReason::WindowTrackingUnavailable);
            }
            if provider.windows().is_some() {
                let settled = snapshot.as_deref().is_some_and(|snap| {
                    snap.taken_at() >= hb.at + self.privacy.settle
                        && snap.check_fresh(now, self.privacy.max_snapshot_age).is_ok()
                });
                if !settled {
                    return blocked(BlockReason::WindowTrackingUnavailable);
                }
            }
            provider.clear_hand_back_if_settled(hb);
        }
        if let Some(resume) = provider.desktop_resume() {
            if provider.requires_video_keyframe() && provider.health().keyframe_epoch() < resume.epoch {
                return blocked(BlockReason::WindowTrackingUnavailable);
            }
            if provider.windows().is_some() {
                let settled = snapshot.as_deref().is_some_and(|snap| {
                    snap.taken_at() >= resume.at + self.privacy.settle
                        && snap.check_fresh(now, self.privacy.max_snapshot_age).is_ok()
                });
                if !settled {
                    return blocked(BlockReason::WindowTrackingUnavailable);
                }
            }
            provider.clear_desktop_resume_if_settled(resume);
        }
        let guards = provider.policy().guards(&self.display, now, now);
        let enforced = provider
            .enforced_on(&state, &self.display, snapshot.as_deref(), now, self.privacy.max_snapshot_age)
            .with_guards(&guards);
        let policy = enforced.policy.as_ref();
        let tracking = lens.is_some()
            || ProtectedSet::needs_window_tracking(policy, &scope.excluded_workspaces, &scope.excluded_displays, now);
        let overlay = provider.overlay_window();
        let context = ResolveContext {
            now,
            pixels_at: now,
            display: &self.display,
            max_snapshot_age: self.privacy.max_snapshot_age,
            known_windows: &scope.known_windows,
            excluded_workspaces: &scope.excluded_workspaces,
            excluded_displays: &scope.excluded_displays,
            overlay_window: overlay,
        };
        let set = ProtectedSet::resolve(policy, snapshot.as_deref(), &context)
            .map_err(|_| PlatformError::Blocked(BlockReason::WindowTrackingUnavailable))?;
        let mut view = View {
            set,
            snapshot: snapshot.clone().filter(|_| tracking),
            frame,
            lens,
            overlay,
            display: WindowRect::from(&self.display),
            now,
            max_age: self.privacy.max_snapshot_age,
            noted: RefCell::default(),
        };
        if is_keyboard(cmd)
            && let Err(error) = view
                .check_focus()
                .and_then(|()| view.check_lens_focus())
                .and_then(|()| self.check_chords(cmd, policy, input))
        {
            *self.noted.lock().unwrap_or_else(|e| e.into_inner()) = view.noted.take();
            return Err(error);
        }
        let focus = policy.input_gates.confirm_on_password_field && is_keyboard(cmd);
        let masks = policy.accessibility_source().is_some();
        let mut password = None;
        if focus || masks {
            let unavailable = |_| PlatformError::Blocked(BlockReason::MaskSourceUnavailable);
            let query = Query::windows_with_origins(
                policy,
                focus,
                &view.set,
                snapshot.as_deref(),
                context.max_snapshot_age,
                provider.needs_a11y_origins(),
                overlay,
            )
            .map_err(unavailable)?;
            if passwords.as_ref().is_none_or(|(last, at, _)| last != &query || at.elapsed() > context.max_snapshot_age)
            {
                let reading = provider.read_accessibility(query.clone()).map_err(unavailable)?;
                *passwords = Some((query, now, reading));
            }
            if let Some((_, _, reading)) = passwords {
                view.set.add_redactions(&reading.rects);
                password = Some(&*reading);
            }
            if is_keyboard(cmd)
                && let Err(error) = view.check_lens_focus()
            {
                *self.noted.lock().unwrap_or_else(|e| e.into_inner()) = view.noted.take();
                return Err(error);
            }
        }
        if !is_keyboard(cmd)
            && view.is_spatial()
            && let Err(error) = self
                .spans(cmd, input)
                .and_then(|spans| spans.into_iter().try_for_each(|(from, to)| view.check_path(path(from, to))))
        {
            *self.noted.lock().unwrap_or_else(|e| e.into_inner()) = view.noted.take();
            return Err(error);
        }
        let asking = Asking {
            revision: state.revision(),
            desktop_generation: desktop.generation,
            consent,
            moment,
            held: &input.held,
            used: RefCell::new(consent.unused()),
            password,
        };
        self.check_confirmations(cmd, policy, input, snapshot.as_ref(), overlay, now, &asking)
    }

    fn check_chords(&self, cmd: &CommandBody, policy: &PrivacyPolicy, input: &GateInput) -> Result<(), PlatformError> {
        let gates = &policy.input_gates;
        if gates.denied_hotkeys.is_empty() {
            return Ok(());
        }
        let held = input.held.keys();
        let refused = match cmd.kind {
            CommandKind::Text => cmd
                .text
                .as_deref()
                .unwrap_or("")
                .chars()
                .any(|ch| gates.denies_chord(&Chord::new(held.iter().copied(), Key::Unicode(ch)))),
            _ => pressed_chords(cmd, held)?.iter().any(|chord| gates.denies_chord(chord)),
        };
        if refused { blocked(BlockReason::DeniedHotkey) } else { Ok(()) }
    }

    /// Step 6 of ADR-0005's input gate: the gates that need the user at this machine to confirm a
    /// command.
    #[allow(clippy::too_many_arguments)]
    fn check_confirmations(
        &self,
        cmd: &CommandBody,
        policy: &PrivacyPolicy,
        input: &GateInput,
        snapshot: Option<&Arc<WindowSnapshot>>,
        overlay: Option<WindowId>,
        now: Instant,
        asking: &Asking<'_>,
    ) -> Result<(), PlatformError> {
        let gates = &policy.input_gates;
        if gates.confirm_on_password_field && is_keyboard(cmd) {
            let unavailable = || PlatformError::Blocked(BlockReason::MaskSourceUnavailable);
            if asking.password.ok_or_else(unavailable)?.is_focused_node_password().map_err(|_| unavailable())? {
                let window = snapshot.and_then(|s| s.focused().ok().flatten()).ok_or_else(unavailable)?;
                asking.ask(InputGate::ConfirmOnPasswordField, &Target::of(window))?;
            }
        }
        let all_used = || match asking.moment {
            Moment::Point => Ok(()),
            Moment::Start | Moment::Midway => consent::all_used(&asking.used.borrow()),
        };
        if !gates.needs_windows() {
            return all_used();
        }
        let Some(targets) = self.targets(cmd, input, snapshot, overlay, now)? else { return Ok(()) };
        if gates.confirm_on_app_switch {
            let previous = self.reached.lock().unwrap_or_else(|e| e.into_inner()).clone();
            for target in targets.iter().filter(|target| previous.as_ref().is_some_and(|app| *app != target.app)) {
                asking.ask(InputGate::ConfirmOnAppSwitch, target)?;
            }
        }
        if gates.confirm_on_terminal_type && types_into_terminal(cmd, input.held.keys())? {
            for target in targets.iter().filter(|target| target.terminal) {
                asking.ask(InputGate::ConfirmOnTerminalType, target)?;
            }
        }
        all_used()?;
        if let Some(last) = targets.last() {
            asking.consent.arrive(last.app.clone());
        }
        Ok(())
    }

    /// The windows `cmd` reaches, in order: the focused window for keyboard input, and the window
    /// under each press, scroll or release for pointer input. A move reaches none. `None` when the
    /// pointer is read later, under the X11 grab or on the input worker.
    fn targets(
        &self,
        cmd: &CommandBody,
        input: &GateInput,
        snapshot: Option<&Arc<WindowSnapshot>>,
        overlay: Option<WindowId>,
        now: Instant,
    ) -> Result<Option<Vec<Target>>, PlatformError> {
        let unavailable = || PlatformError::Blocked(BlockReason::WindowTrackingUnavailable);
        let snapshot = || {
            snapshot
                .filter(|snapshot| !snapshot.is_failed() && snapshot.age(now) <= self.privacy.max_snapshot_age)
                .ok_or_else(unavailable)
        };
        if is_keyboard(cmd) {
            let focused = snapshot()?.focused().map_err(|_| unavailable())?;
            return Ok(Some(focused.map(Target::of).into_iter().collect()));
        }
        let points = match cmd.kind {
            CommandKind::Drag if cmd.from.is_none() && matches!(input.pointer, Pointer::Deferred) => None,
            CommandKind::Drag => self.spans(cmd, input)?.first().map(|&(from, to)| vec![from, to]),
            CommandKind::Click | CommandKind::Scroll | CommandKind::Hold => {
                self.spans(cmd, input)?.first().map(|&(_, to)| vec![to])
            }
            _ => Some(Vec::new()),
        };
        let Some(points) = points else { return Ok(None) };
        let mut targets = Vec::new();
        for (x, y) in points {
            if let Some(window) = snapshot()?.window_at_excluding(x, y, overlay).map_err(|_| unavailable())? {
                targets.push(Target::of(window));
            }
        }
        Ok(Some(targets))
    }

    /// The desktop spans a pointer command takes: the target of a move or click, the pointer for
    /// an in-place click, scroll or button hold, both ends of a drag, and the stretch between the
    /// pointer and the target of a relative move.
    fn spans(&self, cmd: &CommandBody, input: &GateInput) -> Result<Vec<Span>, PlatformError> {
        let pointer = || match input.pointer {
            Pointer::At(at) => Ok(Some(at)),
            Pointer::Unknown => blocked(BlockReason::PointerUnknown),
            Pointer::Deferred => Ok(None),
        };
        match cmd.kind {
            CommandKind::Move => self.target_spans(cmd, input.coord_mode, pointer),
            CommandKind::Click if cmd.x.is_some() || cmd.y.is_some() => {
                self.target_spans(cmd, input.coord_mode, pointer)
            }
            CommandKind::Click | CommandKind::Scroll | CommandKind::Hold => {
                Ok(pointer()?.map(|at| (at, at)).into_iter().collect())
            }
            CommandKind::Drag => self.drag_spans(cmd, input.coord_mode, pointer),
            _ => Ok(Vec::new()),
        }
    }

    fn target_spans(
        &self,
        cmd: &CommandBody,
        mode: CoordMode,
        pointer: impl Fn() -> Result<Option<(i32, i32)>, PlatformError>,
    ) -> Result<Vec<Span>, PlatformError> {
        let (x, y, coord) = resolve_move_target(&self.display, cmd, mode)?;
        let raw = (cmd.x.unwrap_or_default(), cmd.y.unwrap_or_default());
        if coord == Coordinate::Abs {
            let to = self.display.resolve_point(raw.0, raw.1, None);
            return Ok(vec![(to, to)]);
        }
        let Some(from) = pointer()? else { return Ok(Vec::new()) };
        let to = offset(from, desktop_delta(raw, (x, y), mode)?)?;
        Ok(vec![(from, to)])
    }

    fn drag_spans(
        &self,
        cmd: &CommandBody,
        mode: CoordMode,
        pointer: impl Fn() -> Result<Option<(i32, i32)>, PlatformError>,
    ) -> Result<Vec<Span>, PlatformError> {
        let display = &self.display;
        let start = match cmd.from {
            Some(from) => {
                resolve_point_checked(display, from.x, from.y, mode)?;
                Some(display.resolve_point(from.x, from.y, None))
            }
            None => None,
        };
        let end = if let Some(to) = cmd.to {
            resolve_point_checked(display, to.x, to.y, mode)?;
            End::At(display.resolve_point(to.x, to.y, None))
        } else if cmd.x.is_some() || cmd.y.is_some() {
            let (x, y, coord) = resolve_move_target(display, cmd, mode)?;
            let raw = (cmd.x.unwrap_or_default(), cmd.y.unwrap_or_default());
            match coord {
                Coordinate::Abs => End::At(display.resolve_point(raw.0, raw.1, None)),
                Coordinate::Rel => End::By(desktop_delta(raw, (x, y), mode)?),
            }
        } else {
            return Err(PlatformError::Input("missing drag destination coordinates".into()));
        };
        let start = match start {
            Some(start) => Some(start),
            None => pointer()?,
        };
        Ok(match (start, end) {
            (Some(start), End::At(end)) => vec![(start, end)],
            (Some(start), End::By(delta)) => vec![(start, offset(start, delta)?)],
            (None, End::At(end)) => vec![(end, end)],
            (None, End::By(_)) => Vec::new(),
        })
    }
}

type Span = ((i32, i32), (i32, i32));

enum End {
    At((i32, i32)),
    By((i32, i32)),
}

/// The revision a check reads, how it asks for a confirmation the command lacks, the keys held
/// while it runs, and which of the command's approvals it has used.
struct Asking<'a> {
    revision: u64,
    desktop_generation: u64,
    consent: &'a Consent,
    moment: Moment,
    held: &'a Held,
    used: RefCell<Vec<bool>>,
    password: Option<&'a Reading>,
}

impl Asking<'_> {
    /// Asks as [`Consent::ask`] does, except that it refuses where a held key is down: held input
    /// is released before the user is asked, and the command would then run without that key,
    /// which is not the command the model sent. When the held keys are known only on the input
    /// worker, it leaves the ask to that worker's check.
    fn ask(&self, gate: InputGate, target: &Target) -> Result<(), PlatformError> {
        let request = ConfirmationRequest::new(gate, self.revision, self.desktop_generation, target.clone());
        match (self.consent.ask(request, self.moment, &mut self.used.borrow_mut()), self.held) {
            (Err(PlatformError::ConfirmationRequired(_)), Held::Deferred) => Ok(()),
            (Err(PlatformError::ConfirmationRequired(_)), Held::Known { keys, .. }) if !keys.is_empty() => {
                blocked(BlockReason::ConfirmationUnavailable)
            }
            (verdict, _) => verdict,
        }
    }
}

struct View {
    set: ProtectedSet,
    snapshot: Option<Arc<WindowSnapshot>>,
    frame: Option<Arc<FrameMask>>,
    lens: Option<Arc<Lens>>,
    overlay: Option<WindowId>,
    display: WindowRect,
    now: Instant,
    max_age: Duration,
    noted: RefCell<BlockDetail>,
}

impl View {
    fn is_spatial(&self) -> bool {
        self.lens.is_some()
            || self.snapshot.is_some()
            || !self.set.rects().is_empty()
            || !self.set.spotlights().is_empty()
            || self.frame.as_ref().is_some_and(|frame| !frame.mask.is_empty())
    }

    fn check_focus(&self) -> Result<(), PlatformError> {
        let Some(snapshot) = &self.snapshot else { return Ok(()) };
        match snapshot.focused() {
            Ok(Some(window)) => self.check_window(window),
            Ok(None) => Ok(()),
            Err(_) => blocked(BlockReason::WindowTrackingUnavailable),
        }
    }

    /// Keyboard input under a lens goes only to a focused window the lens holds and the video
    /// shows some of, read from a fresh snapshot.
    fn check_lens_focus(&self) -> Result<(), PlatformError> {
        let Some(lens) = &self.lens else { return Ok(()) };
        let fresh =
            self.snapshot.as_ref().filter(|snapshot| !snapshot.is_failed() && snapshot.age(self.now) <= self.max_age);
        let Some((snapshot, Ok(focused))) = fresh.map(|snapshot| (snapshot, snapshot.focused())) else {
            return blocked(BlockReason::WindowTrackingUnavailable);
        };
        let Some(transform) = lens.transform() else {
            self.note(Some(lens_label(Some(lens))), None);
            return blocked(without_transform(lens));
        };
        let area = transform.rect();
        if let Some(window) = focused.filter(|window| lens.holds_in(window, snapshot.windows())) {
            let cover = lens
                .cover(area, std::slice::from_ref(snapshot), self.now, self.max_age, self.overlay)
                .map_err(|_| PlatformError::Blocked(BlockReason::WindowTrackingUnavailable))?;
            if self.shows_some_of(window.bounds, area, &cover.rects) {
                return Ok(());
            }
        }
        self.note(Some(lens_label(Some(lens))), focused);
        blocked(BlockReason::OutsideGeofence)
    }

    /// Whether some of `bounds` inside the lens `area` and the display is left unmasked by the
    /// lens's `masks`, the policy's masks and spotlights, and the last encoded frame's masks, which
    /// round outward to whole pixels. Before the lens's first encoded frame, or past too many pieces
    /// to count, nothing is.
    fn shows_some_of(&self, bounds: WindowRect, area: WindowRect, masks: &[ProtectedRect]) -> bool {
        let shown_by_lens = |frame: &&Arc<FrameMask>| {
            self.lens.as_ref().is_some_and(|lens| frame.lens_revision == Some(lens.revision()))
        };
        let Some(frame) = self.frame.as_ref().filter(shown_by_lens) else { return false };
        let Some(inside) = bounds.intersection(&area).and_then(|inside| inside.intersection(&self.display)) else {
            return false;
        };
        let cuts = masks.iter().chain(self.set.rects()).map(|protected| &protected.rect);
        let Some(pieces) = inside.uncovered_exactly(cuts) else { return false };
        let spotlights = self.set.spotlights();
        let lit = pieces.iter().flat_map(|piece| {
            let whole = spotlights.is_empty().then_some(*piece);
            whole.into_iter().chain(spotlights.iter().filter_map(|lit| piece.intersection(lit)))
        });
        lit.into_iter().any(|piece| frame.shows_some_of(piece))
    }

    fn check_window(&self, window: &WindowInfo) -> Result<(), PlatformError> {
        let protection = self.set.window(window.id);
        let reason = if self.set.pending().contains(&window.id) {
            BlockReason::UnknownWindow
        } else {
            match protection {
                Some(protection) => BlockReason::of(protection.reason),
                None => return Ok(()),
            }
        };
        self.note(protection.map(|protection| protection.label.clone()), Some(window));
        blocked(reason)
    }

    fn note(&self, label: Option<String>, window: Option<&WindowInfo>) {
        *self.noted.borrow_mut() = BlockDetail { label, title: window.and_then(|window| window.title.clone()) };
    }

    fn check_path(&self, path: Segment) -> Result<(), PlatformError> {
        let first = self
            .set
            .rects()
            .iter()
            .filter_map(|rect| path.clip(bounds(rect.rect)).map(|(enter, _)| (enter, rect)))
            .min_by(|a, b| a.0.total_cmp(&b.0));
        if let Some((_, rect)) = first {
            let window = rect.window.and_then(|id| self.snapshot.as_ref()?.window(id));
            self.note(Some(rect.protection.label.clone()), window);
            return blocked(self.reason(rect));
        }
        self.check_lens_path(path)?;
        let spotlights = self.set.spotlights();
        if !spotlights.is_empty() && !path.covered_by((0.0, 1.0), spotlights.iter().map(|&rect| bounds(rect))) {
            return blocked(BlockReason::OutsideGeofence);
        }
        if self.frame.as_ref().is_some_and(|frame| frame.masks_path(path)) {
            return blocked(BlockReason::MaskedRegion);
        }
        Ok(())
    }

    /// Pointer input under a lens stays on the part of the lens that lies on the bound display,
    /// and every point it passes lands on a window the lens holds: read top down from a fresh
    /// snapshot, any stretch of the path where a shown window the lens does not hold is topmost
    /// is refused. A window or app lens also refuses bare desktop.
    fn check_lens_path(&self, path: Segment) -> Result<(), PlatformError> {
        let Some(lens) = &self.lens else { return Ok(()) };
        let Some(transform) = lens.transform() else {
            self.note(Some(lens_label(Some(lens))), None);
            return blocked(without_transform(lens));
        };
        let outside = |window: Option<&WindowInfo>| {
            self.note(Some(lens_label(Some(lens))), window);
            blocked(BlockReason::OutsideGeofence)
        };
        let (lens_area, display) = (bounds(transform.rect()), bounds(self.display));
        let area = [
            lens_area[0].max(display[0]),
            lens_area[1].max(display[1]),
            lens_area[2].min(display[2]),
            lens_area[3].min(display[3]),
        ];
        if area[0] >= area[2] || area[1] >= area[3] || !path.covered_by((0.0, 1.0), [area]) {
            return outside(None);
        }
        let fresh = self.snapshot.as_ref().filter(|snapshot| snapshot.check_fresh(self.now, self.max_age).is_ok());
        let Some(snapshot) = fresh else { return blocked(BlockReason::WindowTrackingUnavailable) };
        if lens
            .workspace_bounds(snapshot)
            .is_some_and(|shown| !path.covered_by((0.0, 1.0), shown.into_iter().map(bounds)))
        {
            return outside(None);
        }
        let mut above = Vec::new();
        let windows = snapshot.windows();
        let shown = |window: &&WindowInfo| window.is_shown() && self.overlay != Some(window.id);
        for (window, held) in windows.iter().zip(lens.held(windows)).filter(|(window, _)| shown(window)) {
            let Some(span) = path.clip(bounds(window.bounds)) else { continue };
            if !held && !path.covered_by(span, above.iter().copied()) {
                return outside(Some(window));
            }
            above.push(bounds(window.bounds));
        }
        let held_desktop = matches!(lens.target(), LensTarget::Workspace(_));
        if !held_desktop && !path.covered_by((0.0, 1.0), above) {
            return outside(None);
        }
        Ok(())
    }

    fn reason(&self, rect: &ProtectedRect) -> BlockReason {
        match rect.window {
            Some(id) if self.set.pending().contains(&id) => BlockReason::UnknownWindow,
            _ => BlockReason::of(rect.protection.reason),
        }
    }
}

fn is_keyboard(cmd: &CommandBody) -> bool {
    match cmd.kind {
        CommandKind::Text | CommandKind::Press | CommandKind::Hotkey => true,
        CommandKind::Hold => cmd.button.is_none(),
        _ => false,
    }
}

/// The chord each key-down of a keyboard `press`, `hold` or `hotkey` makes while `held` and the
/// keys pressed before it are down. A hotkey presses every key before its last one in order.
fn pressed_chords(cmd: &CommandBody, held: &[Key]) -> Result<Vec<Chord>, PlatformError> {
    let keys = match cmd.kind {
        CommandKind::Press | CommandKind::Hold if is_keyboard(cmd) => {
            let missing = match cmd.kind {
                CommandKind::Press => "missing key in press command",
                _ => "missing button or key in hold command",
            };
            let name = cmd.key.as_deref().or(cmd.character.as_deref());
            vec![parse_key(name.ok_or_else(|| PlatformError::Input(missing.into()))?)?]
        }
        CommandKind::Hotkey => {
            let seq = cmd.name.as_deref().or(cmd.key.as_deref());
            let seq = seq.ok_or_else(|| PlatformError::Input("missing hotkey sequence".into()))?;
            let keys = parse_hotkey_sequence(seq)?;
            if keys.is_empty() {
                return Err(PlatformError::Input("empty hotkey".into()));
            }
            keys
        }
        _ => Vec::new(),
    };
    Ok((0..keys.len()).map(|down| Chord::new(held.iter().chain(&keys[..down]).copied(), keys[down])).collect())
}

/// Whether `cmd` types into the window it reaches as a terminal would run it: text, Enter, a
/// paste shortcut, or a middle-button paste.
fn types_into_terminal(cmd: &CommandBody, held: &[Key]) -> Result<bool, PlatformError> {
    Ok(match cmd.kind {
        CommandKind::Text => cmd.text.as_deref().is_some_and(|text| !text.is_empty()),
        CommandKind::Click | CommandKind::Drag | CommandKind::Hold if !is_keyboard(cmd) => {
            parse_mouse_button(cmd.button.as_deref())? == Button::Middle
        }
        _ => pressed_chords(cmd, held)?.iter().any(|chord| chord.enters() || chord.pastes()),
    })
}

fn blocked<T>(reason: BlockReason) -> Result<T, PlatformError> {
    Err(PlatformError::Blocked(reason))
}

fn path(from: (i32, i32), to: (i32, i32)) -> Segment {
    let center = |(x, y): (i32, i32)| (f64::from(x) + 0.5, f64::from(y) + 0.5);
    Segment::new(center(from), center(to))
}

fn bounds(rect: WindowRect) -> [f64; 4] {
    let (x, y) = (f64::from(rect.x), f64::from(rect.y));
    [x, y, x + f64::from(rect.width), y + f64::from(rect.height)]
}

/// The desktop offset of a relative command. ydotool scales the offset into physical pixels for
/// its device; every other driver moves by the rounded offset.
fn desktop_delta(raw: (f64, f64), resolved: (i32, i32), mode: CoordMode) -> Result<(i32, i32), PlatformError> {
    if mode != CoordMode::WaylandYdotoolPhysical {
        return Ok(resolved);
    }
    let convert = |value: f64| {
        let rounded = value.round();
        (f64::from(i32::MIN)..=f64::from(i32::MAX))
            .contains(&rounded)
            .then_some(rounded as i32)
            .ok_or_else(|| PlatformError::Input("relative coordinate out of i32 range".into()))
    };
    Ok((convert(raw.0)?, convert(raw.1)?))
}

pub(super) fn offset(from: (i32, i32), (dx, dy): (i32, i32)) -> Result<(i32, i32), PlatformError> {
    let overflow = || PlatformError::Input(format!("relative offset ({dx}, {dy}) from cursor {from:?} overflows i32"));
    Ok((from.0.checked_add(dx).ok_or_else(overflow)?, from.1.checked_add(dy).ok_or_else(overflow)?))
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::time::{Duration, Instant};

    use enigo::{Axis, Button, Direction, Key};
    use opendyv_protocol::{CommandBody, CommandExecutionResult, CommandKind, CommandPoint, parse_dsl_line};
    use tokio::sync::oneshot;

    use super::super::tests::{DriverEvent, MockDriver, MockDriverState, test_display};
    #[cfg(target_os = "linux")]
    use super::super::x11_pointer::X11PointerRoute;
    use super::super::{
        ConfirmationRequest, CoordMode, DesktopCommandExecutor, DriverFactory, ExecutorConfig, InputApproval,
        InputBackendKind, InputDriver, InputOutcome,
    };
    use super::{Approval, BlockDetail, BlockReason, Consent, GateInput, Held, InputPrivacy, Pointer, PrivacyGate};
    use crate::PlatformError;
    #[cfg(target_os = "linux")]
    use crate::capture::{X11DispatchError, X11InputSnapshot, X11VerifiedPointerAction};
    #[cfg(target_os = "linux")]
    use crate::display::{DisplayCoordinateSpace, DisplayDiscovery};
    use crate::overlay::OverlayState;
    use crate::privacy::{
        AppMatch, AppPolicyMode, AppRule, AutoShieldConfig, DesktopRect, EncodedMask, FrameMask, Hotkey, InputGate,
        InputGateConfig, MaskSource, NormalizedRect, PolicyEdit, PolicyOrigin, PrivacyMaskProvider, PrivacyPolicy,
        PrivacyPolicyHandle, PrivacyProfile, RegionKind, RegionMask, Reveal, RevealFor, RevealTarget, RuleMode,
        RuleScope, SourceFault, Unavailable,
    };
    use crate::window_tracking::{
        WindowId, WindowInfo, WindowQuery, WindowRect, WindowSnapshotPublisher, WindowTrackingCapability,
    };

    const VAULT: &str = "org.example.Vault";
    const VAULT_TITLE: &str = "Bank statement 4417";
    const EDITOR: &str = "org.example.Editor";
    const SHIFT_HELD: [DriverEvent; 2] = [
        DriverEvent::Key { key: Key::Shift, direction: Direction::Press },
        DriverEvent::Key { key: Key::Shift, direction: Direction::Release },
    ];

    struct Gated {
        exec: DesktopCommandExecutor,
        driver: Arc<Mutex<MockDriverState>>,
        provider: Arc<PrivacyMaskProvider>,
        windows: WindowSnapshotPublisher,
        driver_built: Arc<AtomicBool>,
        shown: Mutex<Option<(Duration, WindowQuery)>>,
    }

    impl Gated {
        fn new(policy: PrivacyPolicy) -> Self {
            Self::with(policy, false)
        }

        fn with(policy: PrivacyPolicy, dry_run: bool) -> Self {
            Self::build(policy, dry_run, |config, overlay, factory| {
                DesktopCommandExecutor::new_with_driver_factory(config, overlay, factory, CoordMode::X11I16)
            })
        }

        fn build(
            policy: PrivacyPolicy,
            dry_run: bool,
            executor: impl FnOnce(
                ExecutorConfig,
                Arc<OverlayState>,
                DriverFactory,
            ) -> Result<DesktopCommandExecutor, crate::PlatformError>,
        ) -> Self {
            let windows = WindowSnapshotPublisher::new();
            let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
            let provider = Arc::new(PrivacyMaskProvider::new(handle).with_windows(windows.clone()));
            let driver = Arc::new(Mutex::new(MockDriverState::default()));
            driver.lock().unwrap().track_cursor_on_abs = true;
            let driver_built = Arc::new(AtomicBool::new(false));
            let (state, built) = (Arc::clone(&driver), Arc::clone(&driver_built));
            let factory: DriverFactory = Box::new(move |_| {
                built.store(true, Ordering::SeqCst);
                Ok((Box::new(MockDriver { state, x11_mode: true }) as Box<dyn InputDriver>, CoordMode::X11I16))
            });
            let privacy = InputPrivacy {
                provider: Arc::clone(&provider),
                max_snapshot_age: Duration::from_secs(5),
                settle: Duration::ZERO,
            };
            let config = ExecutorConfig {
                dry_run,
                display: test_display(),
                ghost: None,
                force_backend: Some(InputBackendKind::Enigo),
                privacy: Some(privacy),
            };
            let exec = executor(config, Arc::new(OverlayState::new()), factory).unwrap();
            Self { exec, driver, provider, windows, driver_built, shown: Mutex::new(None) }
        }

        /// Fires `then` once, right after the driver's `after`-th event since the call.
        fn after_event(&self, after: usize, then: impl Fn() + Send + Sync + 'static) {
            let seen = AtomicUsize::new(0);
            let hook = move || {
                if seen.fetch_add(1, Ordering::SeqCst) + 1 == after {
                    then();
                }
            };
            self.driver.lock().unwrap().on_event = Some(Arc::new(hook));
        }

        async fn run(&self, cmd: &CommandBody) -> CommandExecutionResult {
            self.refresh();
            self.exec.execute("gated", cmd).await
        }

        /// Publishes the windows last shown again, as old as they were shown, as the tracker does
        /// between commands, so a command reads windows taken after the previous one's input.
        fn refresh(&self) {
            if let Some((age, shown)) = self.shown.lock().unwrap().clone() {
                self.windows.publish_query(WindowQuery { taken_at: Instant::now() - age, ..shown });
            }
        }

        fn fail_windows(&self, reason: &str) {
            *self.shown.lock().unwrap() = None;
            self.windows.publish_failure(Instant::now(), reason);
        }

        async fn line(&self, line: &str) -> CommandExecutionResult {
            self.run(&parse_dsl_line(line).unwrap()).await
        }

        async fn hold_shift(&self) {
            let held = self.line("hold shift").await;
            assert!(held.ok, "{held:?}");
        }

        fn take_events(&self) -> Vec<DriverEvent> {
            std::mem::take(&mut self.driver.lock().unwrap().events)
        }

        fn point_at(&self, x: i32, y: i32) {
            self.driver.lock().unwrap().cursor = (x, y);
        }

        fn show(&self, windows: Vec<WindowInfo>) {
            self.show_aged(Duration::ZERO, windows, true);
        }

        fn show_aged(&self, age: Duration, windows: Vec<WindowInfo>, focus_known: bool) {
            self.show_query(age, WindowQuery { focus_known, ..query(windows) });
        }

        fn show_query(&self, age: Duration, shown: WindowQuery) {
            *self.shown.lock().unwrap() = Some((age, shown));
            self.refresh();
        }

        fn curtain(&self, on: bool) {
            self.provider.policy().update(PolicyEdit::SetCurtain(on), PolicyOrigin::Session).unwrap();
        }

        async fn outcome(&self, id: &str, cmd: &CommandBody, approvals: &[InputApproval]) -> InputOutcome {
            self.refresh();
            self.exec.execute_confirmable(id, cmd, None, approvals).await
        }

        #[track_caller]
        fn revision(&self) -> u64 {
            self.provider.policy().load().revision()
        }
    }

    #[track_caller]
    fn asked(outcome: InputOutcome) -> ConfirmationRequest {
        match outcome {
            InputOutcome::Confirm(request) => request,
            InputOutcome::Done(result) => panic!("ran without asking: {result:?}"),
        }
    }

    #[track_caller]
    fn ran(outcome: InputOutcome) -> CommandExecutionResult {
        match outcome {
            InputOutcome::Done(result) => result,
            InputOutcome::Confirm(request) => panic!("asked instead of running: {request:?}"),
        }
    }

    fn gates(edit: impl FnOnce(&mut InputGateConfig)) -> PrivacyPolicy {
        let mut input_gates = InputGateConfig::default();
        edit(&mut input_gates);
        PrivacyPolicy { input_gates, ..PrivacyPolicy::default() }
    }

    /// A terminal spanning desktop 700..1000 x 100..400, display 600..900 x 50..350.
    fn terminal(id: u64) -> WindowInfo {
        window(id, "org.gnome.Terminal", "~/src", (700, 100, 300, 300))
    }

    fn line(text: &str) -> CommandBody {
        parse_dsl_line(text).unwrap()
    }

    fn query(windows: Vec<WindowInfo>) -> WindowQuery {
        WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows,
            focus_known: true,
            popups_known: true,
            shown_workspaces: Vec::new(),
        }
    }

    #[track_caller]
    fn refused(result: &CommandExecutionResult, code: &str) {
        assert!(!result.ok, "{result:?}");
        assert_eq!(result.error.as_deref(), Some(format!("blocked_by_privacy_policy:{code}").as_str()), "{result:?}");
        assert_eq!(result.output, None);
    }

    fn command(line: &str, edit: impl FnOnce(&mut CommandBody)) -> CommandBody {
        let mut cmd = parse_dsl_line(line).unwrap();
        edit(&mut cmd);
        cmd
    }

    fn drag(from: Option<(f64, f64)>, to: (f64, f64)) -> CommandBody {
        let mut cmd = CommandBody::empty(CommandKind::Drag);
        cmd.from = from.map(|(x, y)| CommandPoint { x, y });
        cmd.to = Some(CommandPoint { x: to.0, y: to.1 });
        cmd
    }

    fn relative(x: f64, y: f64) -> CommandBody {
        command(&format!("move {x},{y}"), |cmd| cmd.relative = Some(true))
    }

    fn clicks(line: &str) -> Vec<CommandBody> {
        ["single", "double", "triple"]
            .into_iter()
            .map(|action| command(line, |cmd| cmd.action = Some(action.into())))
            .collect()
    }

    fn region(id: &str, kind: RegionKind, (x, y, width, height): (f64, f64, f64, f64)) -> RegionMask {
        RegionMask {
            id: id.into(),
            label: format!("Payroll {id}"),
            kind,
            display: None,
            rect: NormalizedRect::new(x, y, width, height).unwrap(),
            enabled: true,
            scope: RuleScope::Persistent,
        }
    }

    /// Display x 864..1056 of the test display at desktop x 100, so desktop x 964..1156.
    fn band() -> PrivacyPolicy {
        PrivacyPolicy {
            regions: vec![region("band", RegionKind::Exclude, (0.45, 0.0, 0.1, 1.0))],
            ..PrivacyPolicy::default()
        }
    }

    fn rule(id: &str, mode: RuleMode, matcher: AppMatch) -> AppRule {
        AppRule {
            enabled: true,
            id: id.into(),
            label: format!("Rule {id}"),
            mode,
            matcher,
            scope: RuleScope::Persistent,
        }
    }

    fn deny_vault() -> PrivacyPolicy {
        let by_app = AppMatch { app_id: Some(VAULT.into()), ..AppMatch::default() };
        let by_title = AppMatch { title_glob: Some("Bank statement*".into()), ..AppMatch::default() };
        PrivacyPolicy {
            app_rules: vec![rule("vault", RuleMode::Deny, by_app), rule("statements", RuleMode::Deny, by_title)],
            ..PrivacyPolicy::default()
        }
    }

    fn window(id: u64, app: &str, title: &str, (x, y, width, height): (i32, i32, u32, u32)) -> WindowInfo {
        WindowInfo {
            id: WindowId(id),
            app_id: Some(app.into()),
            title: Some(title.into()),
            bounds: WindowRect::new(x, y, width, height),
            z_index: id as u32,
            is_visible: true,
            ..WindowInfo::default()
        }
    }

    /// The vault spans desktop 1100..1500 x 100..400, display 1000..1400 x 50..350.
    fn vault() -> WindowInfo {
        window(1, VAULT, VAULT_TITLE, (1100, 100, 400, 300))
    }

    /// The editor spans desktop 150..650 x 100..500, display 50..550 x 50..450.
    fn editor() -> WindowInfo {
        window(2, EDITOR, "Notes", (150, 100, 500, 400))
    }

    fn focused(window: WindowInfo) -> WindowInfo {
        WindowInfo { is_focused: true, ..window }
    }

    #[tokio::test]
    async fn pointer_input_touching_a_masked_region_reaches_no_driver_and_releases_held_input() {
        let gated = Gated::new(band());
        let mut in_place = clicks("click");
        in_place.extend(["click right", "scroll -120,40", "hold left"].map(|line| parse_dsl_line(line).unwrap()));
        gated.point_at(1000, 500);
        for cmd in &in_place {
            gated.hold_shift().await;
            refused(&gated.run(cmd).await, "masked_region");
            assert_eq!(gated.take_events(), SHIFT_HELD, "{cmd:?}");
        }
        gated.point_at(300, 500);
        let mut aimed = clicks("click 900,300");
        aimed.extend([
            parse_dsl_line("move 900,300").unwrap(),
            drag(Some((100.0, 500.0)), (1500.0, 500.0)),
            drag(Some((100.0, 500.0)), (900.0, 500.0)),
            drag(Some((900.0, 500.0)), (100.0, 500.0)),
            drag(None, (1500.0, 500.0)),
            relative(1000.0, 0.0),
            relative(700.0, 0.0),
        ]);
        for cmd in &aimed {
            gated.hold_shift().await;
            refused(&gated.run(cmd).await, "masked_region");
            assert_eq!(gated.take_events(), SHIFT_HELD, "{cmd:?}");
        }
        let mut allowed = clicks("click");
        allowed.extend(clicks("click 100,100"));
        allowed.extend([
            parse_dsl_line("move 1500,300").unwrap(),
            parse_dsl_line("scroll -120,40").unwrap(),
            drag(Some((100.0, 500.0)), (300.0, 500.0)),
            drag(None, (100.0, 500.0)),
            relative(100.0, 0.0),
            relative(-150.0, 20.0),
        ]);
        for cmd in &allowed {
            let result = gated.run(cmd).await;
            assert!(result.ok, "{cmd:?}: {result:?}");
            assert!(!gated.take_events().is_empty(), "{cmd:?}");
        }
    }

    #[tokio::test]
    async fn keyboard_input_into_a_denied_window_is_refused_without_naming_it() {
        let gated = Gated::new(deny_vault());
        gated.show(vec![focused(editor()), vault()]);
        gated.hold_shift().await;
        gated.show(vec![editor(), focused(vault())]);
        let mut results = Vec::new();
        for (index, line) in ["type hunter2", "press a", "hotkey ctrl+c", "hold x", "hold ctrl"].into_iter().enumerate()
        {
            let result = gated.line(line).await;
            refused(&result, "denied_app");
            let expected: &[DriverEvent] = if index == 0 { &SHIFT_HELD } else { &[] };
            assert_eq!(gated.take_events(), expected, "{line}");
            results.push(result);
        }
        gated.show(vec![focused(editor()), window(1, "org.example.Mail", VAULT_TITLE, (1100, 100, 400, 300))]);
        refused(&gated.line("click 1100,150").await, "denied_app");
        results.push(gated.line("click 1100,150").await);
        for result in &results {
            let shown = format!("{result:?}");
            for secret in [VAULT, VAULT_TITLE, "Bank", "Rule vault", "Rule statements", "hunter2"] {
                assert!(!shown.contains(secret), "{shown} names {secret}");
            }
        }
        assert!(gated.take_events().is_empty());
        let typed = gated.line("type notes").await;
        assert!(typed.ok, "{typed:?}");
        assert_eq!(gated.take_events(), ["n", "o", "t", "e", "s"].map(|text| DriverEvent::Text(text.into())));
    }

    #[tokio::test]
    async fn pointer_input_over_a_denied_window_is_refused_where_the_driver_would_land() {
        let gated = Gated::new(deny_vault());
        gated.show(vec![focused(editor()), vault()]);
        gated.point_at(1200, 200);
        let mut over_vault = clicks("click");
        over_vault.extend(clicks("click 1100,150"));
        over_vault.extend([
            parse_dsl_line("scroll -120,0").unwrap(),
            parse_dsl_line("move 1300,300").unwrap(),
            drag(Some((200.0, 150.0)), (1100.0, 150.0)),
        ]);
        for cmd in &over_vault {
            refused(&gated.run(cmd).await, "denied_app");
        }
        gated.point_at(300, 200);
        refused(&gated.run(&relative(1000.0, 0.0)).await, "denied_app");
        assert!(gated.take_events().is_empty());
        for cmd in [parse_dsl_line("click 200,150").unwrap(), relative(100.0, 0.0), parse_dsl_line("click").unwrap()] {
            let result = gated.run(&cmd).await;
            assert!(result.ok, "{cmd:?}: {result:?}");
        }
    }

    fn reveal(gated: &Gated, target: RevealTarget, started: Instant) {
        let reveal = Reveal::new(target, RevealFor::Seconds15, started);
        gated.provider.policy().update(PolicyEdit::Reveal(reveal), PolicyOrigin::Session).unwrap();
    }

    #[tokio::test]
    async fn a_timed_reveal_takes_input_until_it_lapses() {
        let gated = Gated::new(band());
        refused(&gated.line("click 900,300").await, "masked_region");
        reveal(&gated, RevealTarget::Region("band".into()), Instant::now());
        let clicked = gated.line("click 900,300").await;
        assert!(clicked.ok, "{clicked:?}");
        assert!(!gated.take_events().is_empty());
        reveal(&gated, RevealTarget::Region("band".into()), Instant::now() - Duration::from_secs(15));
        refused(&gated.line("click 900,300").await, "masked_region");
        assert!(gated.take_events().is_empty());

        let gated = Gated::new(deny_vault());
        gated.show(vec![editor(), focused(window(1, VAULT, "Vault", (1100, 100, 400, 300)))]);
        refused(&gated.line("type a").await, "denied_app");
        reveal(&gated, RevealTarget::AppRule("vault".into()), Instant::now());
        for line in ["type a", "click 1100,150"] {
            let result = gated.line(line).await;
            assert!(result.ok, "{line}: {result:?}");
        }
        gated.show(vec![editor(), focused(vault())]);
        refused(&gated.line("type a").await, "denied_app");
        gated.show(vec![editor(), focused(window(1, VAULT, "Vault", (1100, 100, 400, 300)))]);
        gated.take_events();
        reveal(&gated, RevealTarget::AppRule("vault".into()), Instant::now() - Duration::from_secs(15));
        for line in ["type a", "click 1100,150"] {
            refused(&gated.line(line).await, "denied_app");
        }
        assert!(gated.take_events().is_empty());
    }

    #[tokio::test]
    async fn a_reveal_that_lapses_mid_command_stops_the_rest_of_it() {
        let gated = Gated::new(deny_vault());
        gated.show(vec![editor(), focused(window(1, VAULT, "Vault", (1100, 100, 400, 300)))]);
        let left = Duration::from_millis(1500);
        reveal(&gated, RevealTarget::AppRule("vault".into()), Instant::now() + left - Duration::from_secs(15));
        gated.after_event(1, move || std::thread::sleep(left));
        refused(&gated.line("type notes").await, "denied_app");
        assert_eq!(gated.take_events(), [DriverEvent::Text("n".into())]);
    }

    #[tokio::test]
    async fn a_focus_reveal_takes_input_only_while_its_window_has_focus() {
        let gated = Gated::new(deny_vault());
        let mail = || window(1, VAULT, "Vault", (1100, 100, 400, 300));
        let limit = Duration::from_secs(5);
        gated.show(vec![focused(editor()), mail()]);
        gated.provider.reveal(RevealTarget::AppRule("vault".into()), RevealFor::WindowFocus).unwrap();
        gated.show(vec![editor(), focused(mail())]);
        gated.provider.follow_focus(&gated.windows.load(), &test_display(), limit);
        for line in ["type a", "click 1100,150"] {
            let result = gated.line(line).await;
            assert!(result.ok, "{line}: {result:?}");
        }
        gated.take_events();
        gated.show(vec![focused(editor()), mail()]);
        refused(&gated.line("click 1100,150").await, "denied_app");
        gated.provider.follow_focus(&gated.windows.load(), &test_display(), limit);
        gated.show(vec![editor(), focused(mail())]);
        refused(&gated.line("type a").await, "denied_app");
        assert!(gated.take_events().is_empty());
    }

    #[tokio::test]
    async fn allowlists_unknown_windows_and_opendyv_itself_are_refused_by_reason() {
        let allowlist = PrivacyPolicy {
            app_policy_mode: AppPolicyMode::Allowlist,
            app_rules: vec![rule(
                "editor",
                RuleMode::Allow,
                AppMatch { app_id: Some(EDITOR.into()), ..AppMatch::default() },
            )],
            ..PrivacyPolicy::default()
        };
        let gated = Gated::new(allowlist);
        gated.show(vec![focused(editor()), vault()]);
        assert!(gated.line("type ok").await.ok);
        refused(&gated.line("click 1100,150").await, "denied_app");
        gated.show(vec![editor(), focused(vault())]);
        refused(&gated.line("type no").await, "denied_app");

        let unknown = PrivacyPolicy {
            shields: AutoShieldConfig { mask_unknown_windows: true, ..AutoShieldConfig::default() },
            ..PrivacyPolicy::default()
        };
        let gated = Gated::new(unknown);
        gated.show(vec![focused(vault())]);
        refused(&gated.line("type no").await, "unknown_window");
        refused(&gated.line("click 1100,150").await, "unknown_window");

        let own = PrivacyPolicy {
            shields: AutoShieldConfig { mask_self: true, ..AutoShieldConfig::default() },
            ..PrivacyPolicy::default()
        };
        let gated = Gated::new(own);
        gated.show(vec![editor(), focused(WindowInfo { is_self: true, ..vault() })]);
        refused(&gated.line("press a").await, "self_window");
        refused(&gated.line("click 1100,150").await, "self_window");
        assert!(gated.line("click 200,150").await.ok);
        assert_eq!(gated.take_events().len(), 3);
    }

    #[tokio::test]
    async fn missing_stale_or_focusless_window_data_fails_closed() {
        let gated = Gated::new(deny_vault());
        for line in ["type a", "click 200,150", "hotkey ctrl+c"] {
            refused(&gated.line(line).await, "window_tracking_unavailable");
        }
        gated.show_aged(Duration::from_secs(30), vec![focused(editor())], true);
        refused(&gated.line("click 200,150").await, "window_tracking_unavailable");
        gated.show_aged(Duration::ZERO, vec![editor()], false);
        refused(&gated.line("type a").await, "window_tracking_unavailable");
        assert!(gated.line("click 200,150").await.ok);
        gated.fail_windows("query failed");
        refused(&gated.line("click 200,150").await, "window_tracking_unavailable");
        assert!(!gated.take_events().is_empty());
    }

    #[tokio::test]
    async fn denied_hotkeys_match_held_and_synthesized_chords() {
        let denied = ["ctrl+q", "ctrl+plus"].map(|text| Hotkey::parse(text).unwrap());
        let gated = Gated::new(PrivacyPolicy {
            input_gates: InputGateConfig { denied_hotkeys: denied.into_iter().collect(), ..InputGateConfig::default() },
            ..PrivacyPolicy::default()
        });
        for line in ["hotkey ctrl+q", "hotkey ctrl+Q", "hotkey ctrl+shift+=", "hotkey ctrl+plus"] {
            refused(&gated.line(line).await, "denied_hotkey");
        }
        assert!(gated.take_events().is_empty());
        let ctrl = [
            DriverEvent::Key { key: Key::Control, direction: Direction::Press },
            DriverEvent::Key { key: Key::Control, direction: Direction::Release },
        ];
        for line in ["press q", "hold q", "type q", "type xq", "hotkey shift+="] {
            assert!(gated.line("hold ctrl").await.ok);
            refused(&gated.line(line).await, "denied_hotkey");
            assert_eq!(gated.take_events(), ctrl, "{line}");
        }
        for line in ["hotkey ctrl+w", "hotkey ctrl+=", "press q", "type q+"] {
            let result = gated.line(line).await;
            assert!(result.ok, "{line}: {result:?}");
        }
    }

    #[tokio::test]
    async fn screen_lock_refuses_input_even_without_a_video_frame_until_local_resume() {
        let mut policy = PrivacyPolicy::default();
        policy.shields.blank_on_screen_lock = true;
        let gated = Gated::new(policy);
        let handle = gated.provider.policy();
        handle.publish_lock(Instant::now(), Ok(false));
        gated.hold_shift().await;
        handle.publish_lock(Instant::now(), Ok(true));
        refused(&gated.line("type a").await, "curtain_active");
        assert_eq!(gated.take_events(), SHIFT_HELD);
        assert!(handle.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).is_err());
        handle.publish_lock(Instant::now(), Ok(false));
        assert!(handle.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Mcp).is_err());
        refused(&gated.line("click 10,20").await, "curtain_active");
        assert!(gated.take_events().is_empty());
        gated.curtain(false);
        assert!(gated.line("click 10,20").await.ok);

        handle.publish_lock(Instant::now() - Duration::from_secs(6), Ok(false));
        refused(&gated.line("type a").await, "mask_source_unavailable");
        handle.publish_lock(Instant::now(), Err(SourceFault::Failed));
        refused(&gated.line("type a").await, "mask_source_unavailable");
        assert!(handle.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).is_err());
    }

    #[tokio::test]
    async fn the_curtain_refuses_everything_but_release() {
        let gated = Gated::new(PrivacyPolicy::default());
        gated.hold_shift().await;
        gated.curtain(true);
        let commands = [
            parse_dsl_line("click 10,20").unwrap(),
            parse_dsl_line("click").unwrap(),
            parse_dsl_line("move 10,20").unwrap(),
            parse_dsl_line("scroll -120,0").unwrap(),
            parse_dsl_line("type a").unwrap(),
            parse_dsl_line("press a").unwrap(),
            parse_dsl_line("hotkey ctrl+c").unwrap(),
            parse_dsl_line("hold left").unwrap(),
            drag(Some((10.0, 10.0)), (20.0, 20.0)),
        ];
        for (index, cmd) in commands.iter().enumerate() {
            refused(&gated.run(cmd).await, "curtain_active");
            let expected: &[DriverEvent] = if index == 0 { &SHIFT_HELD } else { &[] };
            assert_eq!(gated.take_events(), expected, "{cmd:?}");
        }
        assert!(gated.line("release").await.ok);
        gated.curtain(false);
        assert!(gated.line("click 10,20").await.ok);
    }

    #[tokio::test]
    async fn raising_the_curtain_releases_held_input_without_another_command() {
        let gated = Gated::new(PrivacyPolicy::default());
        gated.hold_shift().await;
        gated.take_events();
        gated.curtain(true);
        let shift_up = DriverEvent::Key { key: Key::Shift, direction: Direction::Release };
        let deadline = Instant::now() + Duration::from_secs(5);
        while gated.driver.lock().unwrap().events.is_empty() && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(gated.take_events(), [shift_up]);
        gated.curtain(false);
        gated.curtain(true);
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(gated.take_events().is_empty(), "nothing is held, so nothing is released");
    }

    #[tokio::test]
    async fn raising_the_curtain_stops_input_already_running() {
        let gated = Gated::new(PrivacyPolicy::default());
        gated.hold_shift().await;
        gated.take_events();
        let policy = gated.provider.policy().clone();
        gated.after_event(1, move || {
            policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
        });
        refused(&gated.line("type meeting notes for today").await, "curtain_active");
        let deadline = Instant::now() + Duration::from_secs(5);
        while gated.driver.lock().unwrap().events.len() < 2 && Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let shift_up = DriverEvent::Key { key: Key::Shift, direction: Direction::Release };
        assert_eq!(gated.take_events(), [DriverEvent::Text("meeting ".into()), shift_up]);
    }

    #[tokio::test]
    async fn a_curtain_lowered_before_the_next_check_still_stops_the_command_it_cut() {
        let gated = Gated::new(PrivacyPolicy::default());
        let policy = gated.provider.policy().clone();
        gated.after_event(1, move || {
            policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
            policy.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();
        });
        refused(&gated.line("type meeting notes for today").await, "curtain_active");
        assert_eq!(gated.take_events(), [DriverEvent::Text("meeting ".into())]);
        assert!(gated.line("type a").await.ok, "a command issued after the lowering runs");
    }

    #[tokio::test]
    async fn a_display_guard_refuses_pointer_and_keyboard_input_until_it_ends() {
        let gated = Gated::new(PrivacyPolicy::default());
        let guard = gated.provider.policy().guard_display(&test_display(), "Selecting a mask zone").unwrap();
        gated.point_at(300, 500);
        for line in ["click", "click 900,300", "move 200,200", "scroll -120,40", "press escape", "type hello"] {
            refused(&gated.line(line).await, "masked_region");
            assert!(gated.take_events().is_empty(), "{line}");
        }
        guard.release_at(Instant::now() - crate::privacy::GUARD_LINGER);
        assert!(gated.line("press escape").await.ok, "input runs again once the guard is gone");
        assert!(gated.line("click 900,300").await.ok);
    }

    #[tokio::test]
    async fn an_area_guard_refuses_pointer_input_inside_it_only() {
        let gated = Gated::new(PrivacyPolicy::default());
        let strip = NormalizedRect::new(0.45, 0.0, 0.1, 1.0).unwrap();
        let _guard = gated.provider.policy().guard(&test_display(), strip, "").unwrap();
        gated.point_at(300, 500);
        refused(&gated.line("click 1000,300").await, "masked_region");
        refused(&gated.line("move 900,300").await, "masked_region");
        assert!(gated.take_events().is_empty());
        assert!(gated.line("click 100,100").await.ok);
        assert!(gated.line("press a").await.ok, "an area guard leaves the keyboard alone");
    }

    #[tokio::test]
    async fn opening_a_selector_stops_input_already_running() {
        let gated = Gated::new(PrivacyPolicy::default());
        let policy = gated.provider.policy().clone();
        let guards = Arc::new(Mutex::new(Vec::new()));
        let held = Arc::clone(&guards);
        gated.after_event(1, move || {
            held.lock().unwrap().push(policy.guard_display(&test_display(), "Selecting a mask zone").unwrap());
        });
        refused(&gated.line("type meeting notes for today").await, "masked_region");
        assert_eq!(gated.take_events(), [DriverEvent::Text("meeting ".into())]);
        assert_eq!(guards.lock().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn dry_run_reports_the_gate_verdict_without_a_driver() {
        let gated = Gated::with(band(), true);
        refused(&gated.line("click 900,300").await, "masked_region");
        refused(&gated.line("click").await, "pointer_unknown");
        refused(&gated.run(&relative(10.0, 0.0)).await, "pointer_unknown");
        let allowed = gated.line("click 100,100").await;
        assert!(allowed.ok);
        assert_eq!(allowed.output.as_deref(), Some("dry-run"));
        assert!(gated.line("type a").await.ok);
        gated.curtain(true);
        refused(&gated.line("type a").await, "curtain_active");
        assert!(!gated.driver_built.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn an_unreadable_pointer_refuses_pointer_input_that_needs_it_under_spatial_rules() {
        let gated = Gated::new(band());
        gated.driver.lock().unwrap().no_location = true;
        for cmd in [
            parse_dsl_line("click").unwrap(),
            parse_dsl_line("scroll -120,0").unwrap(),
            parse_dsl_line("hold left").unwrap(),
            relative(10.0, 0.0),
            drag(None, (100.0, 100.0)),
        ] {
            refused(&gated.run(&cmd).await, "pointer_unknown");
        }
        assert!(gated.line("click 100,100").await.ok);
        let free = Gated::new(PrivacyPolicy::default());
        free.driver.lock().unwrap().no_location = true;
        assert!(free.line("click").await.ok);
    }

    #[tokio::test]
    async fn an_uncertain_release_refuses_everything_until_a_release_succeeds() {
        let gated = Gated::new(PrivacyPolicy::default());
        gated.hold_shift().await;
        let stick = || {
            gated.driver.lock().unwrap().fail_on_key = Some((Key::Shift, Direction::Release, "release failed".into()));
        };
        stick();
        assert!(!gated.line("release").await.ok);
        stick();
        refused(&gated.line("type a").await, "release_uncertain");
        stick();
        refused(&gated.line("click 10,20").await, "release_uncertain");
        assert_eq!(gated.take_events(), SHIFT_HELD[..1]);
        assert!(gated.line("release").await.ok);
        assert_eq!(gated.take_events(), SHIFT_HELD[1..]);
        assert!(gated.line("type a").await.ok);
        assert_eq!(gated.take_events(), [DriverEvent::Text("a".into())]);
    }

    #[tokio::test]
    async fn a_spotlight_refuses_points_outside_it() {
        let gated = Gated::new(PrivacyPolicy {
            regions: vec![region("spot", RegionKind::Spotlight, (0.0, 0.0, 0.5, 1.0))],
            ..PrivacyPolicy::default()
        });
        refused(&gated.line("click 1500,100").await, "outside_geofence");
        refused(&gated.run(&drag(Some((100.0, 100.0)), (1500.0, 100.0))).await, "outside_geofence");
        assert!(gated.line("click 100,100").await.ok);
        assert!(gated.line("type a").await.ok);
    }

    #[tokio::test]
    async fn the_last_encoded_mask_and_a_failed_source_fail_closed() {
        let gated = Gated::new(PrivacyPolicy::default());
        let frame = |mask| FrameMask {
            revision: 0,
            protect_epoch: 0,
            snapshot_serial: None,
            lens_revision: None,
            area: DesktopRect::from_origin_size(100.0, 50.0, 1920.0, 1080.0),
            mask,
        };
        let mut covered = EncodedMask::default();
        covered.cover_frame((640, 360));
        gated.provider.health().publish_frame_mask(Arc::new(frame(covered)));
        refused(&gated.line("click 100,100").await, "masked_region");
        refused(&gated.line("type a").await, "masked_region");
        refused(&gated.line("hotkey ctrl+c").await, "masked_region");
        let mut clear = EncodedMask::default();
        clear.clear((640, 360));
        gated.provider.health().publish_frame_mask(Arc::new(frame(clear)));
        assert!(gated.line("click 100,100").await.ok);
        let failed = Unavailable { source: MaskSource::Windows, fault: SourceFault::Stale };
        gated.provider.health().set_fail_closed(Some(failed));
        refused(&gated.line("click 100,100").await, "mask_source_unavailable");
        refused(&gated.line("type a").await, "mask_source_unavailable");
    }

    #[tokio::test]
    async fn a_change_before_the_next_driver_call_is_checked_again() {
        let gated = Gated::new(deny_vault());
        gated.show(vec![focused(editor())]);
        let on_event =
            |hook: Box<dyn Fn() + Send + Sync>| gated.driver.lock().unwrap().on_event = Some(Arc::from(hook));
        let windows = gated.windows.clone();
        on_event(Box::new(move || {
            windows.publish_query(query(vec![focused(editor())]));
        }));
        assert!(gated.line("click 1100,150").await.ok);
        assert_eq!(gated.take_events().len(), 3);
        let windows = gated.windows.clone();
        on_event(Box::new(move || {
            windows.publish_query(query(vec![focused(editor()), vault()]));
        }));
        refused(&gated.line("click 1100,150").await, "denied_app");
        assert_eq!(gated.take_events(), [DriverEvent::Move { x: 1200, y: 200, coord: enigo::Coordinate::Abs }]);
        let aging = Gated::new(deny_vault());
        aging.show_aged(Duration::from_secs(4), vec![focused(editor())], true);
        aging.driver.lock().unwrap().on_event = Some(Arc::new(|| std::thread::sleep(Duration::from_millis(1500))));
        refused(&aging.line("click 200,150").await, "window_tracking_unavailable");
        assert_eq!(aging.take_events(), [DriverEvent::Move { x: 300, y: 200, coord: enigo::Coordinate::Abs }]);
        let provider = Arc::clone(&gated.provider);
        gated.show(vec![focused(editor())]);
        on_event(Box::new(move || {
            provider.policy().update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
        }));
        refused(&gated.line("hotkey ctrl+c").await, "curtain_active");
        let events = gated.take_events();
        assert_eq!(events.first(), Some(&DriverEvent::Key { key: Key::Control, direction: Direction::Press }));
        assert!(!events.contains(&DriverEvent::Key { key: Key::Unicode('c'), direction: Direction::Press }));
        assert_eq!(events.last(), Some(&DriverEvent::Key { key: Key::Control, direction: Direction::Release }));
    }

    #[tokio::test]
    async fn an_uncertain_driver_hold_refuses_everything_but_release() {
        let gated = Gated::new(PrivacyPolicy::default());
        assert!(gated.line("type a").await.ok);
        gated.driver.lock().unwrap().uncertain_hold = true;
        refused(&gated.line("type a").await, "release_uncertain");
        refused(&gated.line("click 10,20").await, "release_uncertain");
        assert!(gated.line("release").await.ok);
        gated.driver.lock().unwrap().uncertain_hold = false;
        assert!(gated.line("type a").await.ok);
    }

    #[tokio::test]
    async fn text_goes_one_grapheme_per_call_only_while_a_window_rule_is_active() {
        let gated = Gated::new(deny_vault());
        gated.show(vec![focused(editor()), vault()]);
        let typed = gated.run(&command("type x", |cmd| cmd.text = Some("ne\u{301}e!".into()))).await;
        assert!(typed.ok, "{typed:?}");
        assert_eq!(gated.take_events(), ["n", "e\u{301}", "e", "!"].map(|text| DriverEvent::Text(text.into())));
        let regions = Gated::new(band());
        assert!(regions.line("type notes for today").await.ok);
        assert_eq!(regions.take_events(), ["notes fo", "r today"].map(|text| DriverEvent::Text(text.into())));
    }

    #[tokio::test]
    async fn a_focus_change_mid_command_stops_it_before_the_next_event_and_releases_held_input() {
        let gated = Gated::new(deny_vault());
        let windows = gated.windows.clone();
        let steal_focus = move || {
            windows.publish_query(query(vec![editor(), focused(vault())]));
        };
        let shift_up = DriverEvent::Key { key: Key::Shift, direction: Direction::Release };

        gated.show(vec![focused(editor()), vault()]);
        gated.hold_shift().await;
        gated.take_events();
        gated.after_event(1, steal_focus.clone());
        refused(&gated.line("type notes").await, "denied_app");
        assert_eq!(gated.take_events(), [DriverEvent::Text("n".into()), shift_up.clone()]);

        gated.show(vec![focused(editor()), vault()]);
        gated.hold_shift().await;
        gated.take_events();
        gated.after_event(1, steal_focus);
        refused(&gated.line("hotkey ctrl+c").await, "denied_app");
        assert_eq!(
            gated.take_events(),
            [
                DriverEvent::Key { key: Key::Control, direction: Direction::Press },
                DriverEvent::Key { key: Key::Control, direction: Direction::Release },
                shift_up.clone(),
            ]
        );

        gated.show(vec![focused(editor()), vault()]);
        gated.hold_shift().await;
        gated.take_events();
        let windows = gated.windows.clone();
        gated.after_event(2, move || {
            let moved = window(1, VAULT, VAULT_TITLE, (350, 150, 200, 200));
            windows.publish_query(query(vec![focused(editor()), moved]));
        });
        refused(&gated.run(&drag(Some((200.0, 150.0)), (300.0, 150.0))).await, "denied_app");
        assert_eq!(
            gated.take_events(),
            [
                DriverEvent::Move { x: 300, y: 200, coord: enigo::Coordinate::Abs },
                DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                DriverEvent::Button { button: Button::Left, direction: Direction::Release },
                shift_up,
            ]
        );
    }

    #[tokio::test]
    async fn a_pointer_moved_or_lost_mid_command_is_checked_before_the_next_click_or_scroll_tick() {
        let gated = Gated::new(deny_vault());
        gated.show(vec![focused(editor()), vault()]);
        let onto_vault = |after| gated.driver.lock().unwrap().cursor_after = Some((after, Some((1200, 200))));

        gated.point_at(300, 200);
        onto_vault(2);
        refused(&gated.run(&command("click", |cmd| cmd.action = Some("double".into()))).await, "denied_app");
        assert_eq!(
            gated.take_events(),
            [
                DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                DriverEvent::Button { button: Button::Left, direction: Direction::Release },
            ]
        );

        gated.point_at(300, 200);
        onto_vault(1);
        refused(&gated.line("scroll -360,0").await, "denied_app");
        assert_eq!(gated.take_events(), [DriverEvent::Scroll { length: -1, axis: Axis::Vertical }]);

        gated.point_at(300, 200);
        gated.driver.lock().unwrap().cursor_after = Some((2, None));
        refused(&gated.run(&command("click", |cmd| cmd.action = Some("double".into()))).await, "pointer_unknown");
        assert_eq!(gated.take_events().len(), 2);
    }

    #[test]
    fn a_point_check_refuses_once_a_window_rule_turns_on() {
        let windows = WindowSnapshotPublisher::new();
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, band()).unwrap();
        let provider = Arc::new(PrivacyMaskProvider::new(handle).with_windows(windows.clone()));
        windows.publish_query(query(vec![focused(editor()), vault()]));
        let privacy = InputPrivacy {
            provider: Arc::clone(&provider),
            max_snapshot_age: Duration::from_secs(5),
            settle: Duration::ZERO,
        };
        let gate = Arc::new(PrivacyGate::new(privacy, test_display()));
        let cmd = parse_dsl_line("click").unwrap();
        let input = GateInput {
            coord_mode: CoordMode::X11I16,
            pointer: Pointer::At((300, 200)),
            held: Held::none(),
            lens: None,
        };
        let consent = Consent::default();
        let approval = Approval::grant(&gate, &cmd, input, &consent).unwrap();
        assert!(approval.confirm_at(Some((300, 200))).is_ok());
        let by_app = AppMatch { app_id: Some(VAULT.into()), ..AppMatch::default() };
        let deny = AppRule { scope: RuleScope::Session, ..rule("vault", RuleMode::Deny, by_app) };
        provider.policy().update(PolicyEdit::AddAppRule(deny), PolicyOrigin::Session).unwrap();
        let refusal = approval.confirm_at(Some((300, 200))).unwrap_err();
        assert!(matches!(refusal, PlatformError::Blocked(BlockReason::WindowTrackingUnavailable)), "{refusal:?}");
        assert!(matches!(approval.confirm_at(None), Err(PlatformError::Blocked(_))));
    }

    #[tokio::test]
    async fn a_window_rule_turned_on_mid_command_stops_input_sent_without_one() {
        let sends = [
            ("type notes for today", DriverEvent::Text("notes fo".into())),
            ("click 200,150", DriverEvent::Move { x: 300, y: 200, coord: enigo::Coordinate::Abs }),
        ];
        for (line, first) in sends {
            let gated = Gated::new(band());
            gated.show(vec![focused(editor()), vault()]);
            let provider = Arc::clone(&gated.provider);
            gated.after_event(1, move || {
                let by_app = AppMatch { app_id: Some(VAULT.into()), ..AppMatch::default() };
                let deny = AppRule { scope: RuleScope::Session, ..rule("vault", RuleMode::Deny, by_app) };
                let edit = PolicyEdit::AddAppRule(deny);
                provider.policy().update(edit, PolicyOrigin::Session).unwrap();
            });
            refused(&gated.line(line).await, "window_tracking_unavailable");
            assert_eq!(gated.take_events(), [first]);
        }
    }

    #[tokio::test]
    async fn terminal_typing_releases_held_input_and_asks_before_any_driver_call() {
        let gated = Gated::new(gates(|gates| gates.confirm_on_terminal_type = true));
        gated.show(vec![editor(), focused(terminal(3))]);
        let middle = command("click 700,150", |cmd| cmd.button = Some("middle".into()));
        let mut risky = vec![line("type ls"), line("press enter"), line("hotkey ctrl+shift+v"), middle];
        if cfg!(not(target_os = "macos")) {
            risky.push(line("hotkey shift+insert"));
        }
        let left = |direction| DriverEvent::Button { button: Button::Left, direction };
        for (index, cmd) in risky.iter().enumerate() {
            assert!(gated.line("hold left").await.ok);
            let request = asked(gated.outcome("risky", cmd, &[]).await);
            assert_eq!(gated.take_events(), [left(Direction::Press), left(Direction::Release)], "{cmd:?}");
            assert_eq!(
                (request.command_id(), request.gate(), request.window(), request.revision()),
                ("risky", InputGate::ConfirmOnTerminalType, WindowId(3), gated.revision()),
                "{index}"
            );
            assert_eq!(request.app(), Some("org.gnome.Terminal"));
            let result = ran(gated.outcome("risky", cmd, &[request.approve()]).await);
            assert!(result.ok, "{cmd:?}: {result:?}");
            assert!(!gated.take_events().is_empty(), "{cmd:?}");
        }
        for cmd in [line("press a"), line("hotkey ctrl+c"), line("click 200,150"), line("move 700,150")] {
            assert!(ran(gated.outcome("safe", &cmd, &[]).await).ok, "{cmd:?}");
        }
        gated.show(vec![focused(editor()), terminal(3)]);
        assert!(ran(gated.outcome("editor", &line("type ls"), &[]).await).ok);
        assert_eq!(gated.take_events().last(), Some(&DriverEvent::Text("s".into())));
    }

    #[tokio::test]
    async fn an_approval_covers_one_command_revision_target_and_gate() {
        let gated = Gated::new(gates(|gates| gates.confirm_on_terminal_type = true));
        gated.show(vec![focused(terminal(3)), terminal(4)]);
        let typing = line("type ls");
        let approval = asked(gated.outcome("first", &typing, &[]).await).approve();
        asked(gated.outcome("second", &typing, std::slice::from_ref(&approval)).await);
        gated.show(vec![focused(terminal(3)), terminal(4)]);
        assert!(ran(gated.outcome("first", &typing, std::slice::from_ref(&approval)).await).ok);
        assert_eq!(gated.take_events(), ["l", "s"].map(|text| DriverEvent::Text(text.into())));
        asked(gated.outcome("first", &typing, &[approval]).await);
        asked(gated.outcome("third", &typing, &[]).await);

        let approval = asked(gated.outcome("first", &typing, &[]).await).approve();
        gated.show(vec![terminal(3), focused(terminal(4))]);
        refused(&ran(gated.outcome("first", &typing, &[approval]).await), "confirmation_unavailable");
        let moved = asked(gated.outcome("first", &typing, &[]).await);
        assert_eq!(moved.window(), WindowId(4));

        let revision = moved.revision();
        let approval = moved.approve();
        gated.curtain(true);
        gated.curtain(false);
        refused(&ran(gated.outcome("first", &typing, &[approval]).await), "confirmation_unavailable");
        let renewed = asked(gated.outcome("first", &typing, &[]).await);
        assert_eq!((renewed.window(), renewed.revision()), (WindowId(4), gated.revision()));
        assert_ne!(renewed.revision(), revision);

        assert!(gated.take_events().is_empty());
        gated.refresh();
        let refused_here = gated.exec.execute_cancellable("plain", &typing, None).await;
        refused(&refused_here, "confirmation_unavailable");

        let approval = renewed.approve();
        gated
            .provider
            .policy()
            .update(PolicyEdit::SetInputGate(InputGate::ConfirmOnTerminalType, false), PolicyOrigin::Session)
            .unwrap();
        refused(&ran(gated.outcome("first", &typing, &[approval]).await), "confirmation_unavailable");
    }

    #[tokio::test]
    async fn an_approval_lapses_when_the_command_no_longer_reaches_what_was_approved() {
        let gated = Gated::new(gates(|gates| gates.confirm_on_terminal_type = true));
        gated.show(vec![editor(), focused(terminal(3))]);
        let typing = line("type ls");
        let approval = asked(gated.outcome("typing", &typing, &[]).await).approve();
        gated.show(vec![focused(editor()), terminal(3)]);
        refused(&ran(gated.outcome("typing", &typing, &[approval]).await), "confirmation_unavailable");
        assert!(gated.take_events().is_empty());

        let gated = Gated::new(gates(|gates| gates.confirm_on_app_switch = true));
        gated.show(vec![focused(editor()), vault()]);
        assert!(ran(gated.outcome("start", &line("type a"), &[]).await).ok);
        let sibling = window(6, VAULT, VAULT_TITLE, (1100, 450, 300, 200));
        gated.show(vec![editor(), focused(vault()), sibling.clone()]);
        let typing = line("type cd");
        let approval = asked(gated.outcome("switch", &typing, &[]).await).approve();
        gated.show(vec![editor(), vault(), focused(sibling.clone())]);
        refused(&ran(gated.outcome("switch", &typing, &[approval]).await), "confirmation_unavailable");
        for back in
            [vec![editor(), vault(), focused(sibling.clone())], vec![focused(editor()), vault(), sibling.clone()]]
        {
            gated.show(vec![editor(), focused(vault()), sibling.clone()]);
            let approval = asked(gated.outcome("switch", &typing, &[]).await).approve();
            gated.take_events();
            let windows = gated.windows.clone();
            gated.after_event(1, move || {
                windows.publish_query(query(back.clone()));
            });
            let midway = ran(gated.outcome("switch", &typing, &[approval]).await);
            refused(&midway, "confirmation_unavailable");
            assert_eq!(gated.take_events(), [DriverEvent::Text("c".into())]);
        }
    }

    #[tokio::test]
    async fn a_held_key_refuses_an_ask_since_releasing_it_would_change_the_command() {
        let release = |key| DriverEvent::Key { key, direction: Direction::Release };
        let gated = Gated::new(gates(|gates| gates.confirm_on_terminal_type = true));
        gated.show(vec![editor(), focused(terminal(3))]);
        for (hold, key, cmd) in [("hold shift", Key::Shift, "press enter"), ("hold ctrl", Key::Control, "press v")] {
            assert!(gated.line(hold).await.ok);
            gated.take_events();
            refused(&ran(gated.outcome("held", &line(cmd), &[]).await), "confirmation_unavailable");
            assert_eq!(gated.take_events(), [release(key)], "{cmd}");
        }
        asked(gated.outcome("held", &line("press enter"), &[]).await);

        let gated = Gated::new(gates(|gates| gates.confirm_on_app_switch = true));
        gated.show(vec![focused(editor()), vault()]);
        assert!(gated.line("type a").await.ok);
        assert!(gated.line("hold ctrl").await.ok);
        gated.take_events();
        let link = line("click 1100,150");
        refused(&ran(gated.outcome("link", &link, &[]).await), "confirmation_unavailable");
        assert_eq!(gated.take_events(), [release(Key::Control)]);
        assert_eq!(asked(gated.outcome("link", &link, &[]).await).gate(), InputGate::ConfirmOnAppSwitch);
    }

    #[tokio::test]
    async fn a_command_reads_windows_taken_after_the_input_or_approval_before_it() {
        let gated = Gated::new(gates(|gates| gates.confirm_on_terminal_type = true));
        let typing = line("type ls");
        let tracker_shows = |windows: Vec<WindowInfo>| {
            let publisher = gated.windows.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(50)).await;
                publisher.publish_query(query(windows));
            })
        };
        gated.show(vec![focused(editor()), terminal(3)]);
        assert!(gated.line("click 800,150").await.ok);
        let focus_follows = tracker_shows(vec![editor(), focused(terminal(3))]);
        let request = asked(gated.exec.execute_confirmable("typing", &typing, None, &[]).await);
        focus_follows.await.unwrap();
        assert_eq!(request.window(), WindowId(3));

        gated.show(vec![editor(), focused(terminal(3))]);
        let approval = asked(gated.outcome("typing", &typing, &[]).await).approve();
        let answered_elsewhere = tracker_shows(vec![focused(editor()), terminal(3)]);
        let retried = gated.exec.execute_confirmable("typing", &typing, None, &[approval]).await;
        answered_elsewhere.await.unwrap();
        refused(&ran(retried), "confirmation_unavailable");
        assert_eq!(
            gated.take_events(),
            [
                DriverEvent::Move { x: 900, y: 200, coord: enigo::Coordinate::Abs },
                DriverEvent::Button { button: Button::Left, direction: Direction::Press },
                DriverEvent::Button { button: Button::Left, direction: Direction::Release }
            ]
        );
    }

    #[tokio::test]
    async fn a_command_reads_windows_taken_after_a_late_release_before_it() {
        let gated = Gated::new(gates(|gates| gates.confirm_on_terminal_type = true));
        let typing = line("type ls");
        gated.show(vec![editor(), focused(terminal(3))]);
        assert!(gated.line("hold left").await.ok);
        let (released, reached_release) = oneshot::channel();
        let (resume, paused) = mpsc::channel();
        {
            let mut driver = gated.driver.lock().unwrap();
            driver.fail_on_button = Some((Button::Left, Direction::Release, "release failed".into()));
            driver.pause_release = Some((released, paused));
        }
        let publisher = gated.windows.clone();
        let before_focus_moves = tokio::spawn(async move {
            reached_release.await.unwrap();
            publisher.publish_query(query(vec![focused(editor()), terminal(3)]));
            resume.send(()).unwrap();
        });
        assert_eq!(asked(gated.outcome("first", &typing, &[]).await).window(), WindowId(3));
        before_focus_moves.await.unwrap();
        gated.take_events();

        let publisher = gated.windows.clone();
        let focus_follows = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            publisher.publish_query(query(vec![editor(), focused(terminal(3))]));
        });
        let next = asked(gated.exec.execute_confirmable("next", &typing, None, &[]).await);
        focus_follows.await.unwrap();
        assert_eq!(next.window(), WindowId(3));
        assert!(gated.take_events().is_empty());
    }

    #[tokio::test]
    async fn a_hotkey_is_checked_at_every_key_it_presses() {
        let gated = Gated::new(PrivacyPolicy {
            input_gates: InputGateConfig {
                confirm_on_terminal_type: true,
                denied_hotkeys: [Hotkey::parse("ctrl+c").unwrap()].into_iter().collect(),
                ..InputGateConfig::default()
            },
            ..PrivacyPolicy::default()
        });
        gated.show(vec![editor(), focused(terminal(3))]);
        let mut chords = vec!["hotkey enter+a", "hotkey ctrl+v+a"];
        if cfg!(not(target_os = "macos")) {
            chords.push("hotkey shift+insert+a");
        }
        for cmd in chords {
            assert_eq!(asked(gated.outcome("chord", &line(cmd), &[]).await).gate(), InputGate::ConfirmOnTerminalType);
        }
        refused(&gated.line("hotkey ctrl+c+a").await, "denied_hotkey");
        assert!(gated.take_events().is_empty());
    }

    #[tokio::test]
    async fn an_approval_stays_spent_when_held_input_is_not_released_before_the_next_ask() {
        let typing = line("type ls");
        for cancel in [false, true] {
            let gated = Gated::new(gates(|gates| {
                gates.confirm_on_app_switch = true;
                gates.confirm_on_terminal_type = true;
            }));
            gated.show(vec![focused(editor()), terminal(3)]);
            assert!(gated.line("type x").await.ok);
            gated.show(vec![editor(), focused(terminal(3))]);
            let approvals = [asked(gated.outcome("first", &typing, &[]).await).approve()];
            gated.show(vec![focused(editor()), terminal(3)]);
            assert!(gated.line("hold left").await.ok);
            gated.show(vec![editor(), focused(terminal(3))]);
            if cancel {
                let (released, reached_release) = oneshot::channel();
                let (resume, paused) = mpsc::channel();
                {
                    let mut driver = gated.driver.lock().unwrap();
                    driver.fail_on_button = Some((Button::Left, Direction::Release, "release failed".into()));
                    driver.pause_release = Some((released, paused));
                }
                tokio::select! {
                    _ = gated.outcome("first", &typing, &approvals) => panic!("finished before cancellation"),
                    released = reached_release => released.unwrap(),
                }
                resume.send(()).unwrap();
            } else {
                gated.driver.lock().unwrap().stuck_button = Some(Button::Left);
                refused(&ran(gated.outcome("first", &typing, &approvals).await), "release_uncertain");
                gated.driver.lock().unwrap().stuck_button = None;
            }
            assert!(gated.line("release").await.ok);
            let again = asked(gated.outcome("first", &typing, &approvals).await);
            assert_eq!(again.gate(), InputGate::ConfirmOnAppSwitch);
        }
    }

    #[tokio::test]
    async fn an_app_switch_asks_for_the_new_app_once_and_then_follows_it() {
        let gated = Gated::new(gates(|gates| gates.confirm_on_app_switch = true));
        gated.show(vec![focused(editor()), vault()]);
        assert!(ran(gated.outcome("start", &line("type a"), &[]).await).ok);
        assert!(ran(gated.outcome("same", &line("click 200,150"), &[]).await).ok);
        let sibling = window(5, EDITOR, "Other notes", (150, 600, 200, 200));
        gated.show(vec![editor(), focused(sibling.clone()), vault()]);
        assert!(ran(gated.outcome("sibling", &line("type b"), &[]).await).ok);

        gated.show(vec![focused(editor()), vault()]);
        assert!(gated.line("hold left").await.ok);
        gated.take_events();
        gated.show(vec![editor(), focused(vault())]);
        let request = asked(gated.outcome("switch", &line("type c"), &[]).await);
        assert_eq!(
            (request.gate(), request.window(), request.app()),
            (InputGate::ConfirmOnAppSwitch, WindowId(1), Some(VAULT))
        );
        assert_eq!(gated.take_events(), [DriverEvent::Button { button: Button::Left, direction: Direction::Release }]);
        assert!(ran(gated.outcome("switch", &line("type c"), &[request.approve()]).await).ok);
        assert!(ran(gated.outcome("stay", &line("type d"), &[]).await).ok);

        let back = asked(gated.outcome("back", &line("click 200,150"), &[]).await);
        assert_eq!((back.gate(), back.window()), (InputGate::ConfirmOnAppSwitch, WindowId(2)));
        let drag_back = asked(gated.outcome("drag", &drag(Some((1100.0, 150.0)), (100.0, 150.0)), &[]).await);
        assert_eq!(drag_back.window(), WindowId(2));
        let dragged = gated.outcome("drag", &drag(Some((1100.0, 150.0)), (100.0, 150.0)), &[drag_back.approve()]).await;
        assert!(ran(dragged).ok);
        gated.show(vec![focused(editor()), vault()]);
        assert!(ran(gated.outcome("editor", &line("type e"), &[]).await).ok);
    }

    #[tokio::test]
    async fn a_new_target_mid_command_refuses_the_rest_and_releases_held_input() {
        let gated = Gated::new(gates(|gates| {
            gates.confirm_on_app_switch = true;
            gates.confirm_on_terminal_type = true;
        }));
        gated.show(vec![focused(editor()), terminal(3)]);
        assert!(ran(gated.outcome("start", &line("type a"), &[]).await).ok);
        gated.hold_shift().await;
        gated.take_events();
        let windows = gated.windows.clone();
        gated.after_event(1, move || {
            windows.publish_query(query(vec![editor(), focused(terminal(3))]));
        });
        let result = ran(gated.outcome("typing", &line("type notes"), &[]).await);
        refused(&result, "confirmation_unavailable");
        assert_eq!(
            gated.take_events(),
            [DriverEvent::Text("n".into()), DriverEvent::Key { key: Key::Shift, direction: Direction::Release }]
        );
    }

    #[tokio::test]
    async fn denied_focus_precedes_password_confirmation() {
        let mut policy = deny_vault();
        policy.input_gates.confirm_on_password_field = true;
        let gated = Gated::new(policy);
        gated.show(vec![focused(WindowInfo { pid: Some(7), ..vault() })]);
        gated.provider.set_password_reading(Err(crate::privacy::ProbeError));
        refused(&gated.line("press enter").await, "denied_app");
        assert!(gated.take_events().is_empty());
    }

    #[tokio::test]
    async fn password_confirmation_binds_the_window_and_rechecks_focus() {
        use crate::privacy::{ProbeError, a11y::Reading};
        let gated = Gated::new(gates(|gates| gates.confirm_on_password_field = true));
        gated.show(vec![focused(WindowInfo { pid: Some(7), ..editor() })]);
        let cmd = line("press enter");
        let focus = |focused| gated.provider.set_password_reading(Ok(Reading { focused, ..Reading::default() }));
        focus(Some(true));
        let request = asked(gated.outcome("prompt", &cmd, &[]).await);
        assert_eq!(request.gate(), InputGate::ConfirmOnPasswordField);
        assert_eq!(request.window(), WindowId(2));
        assert!(gated.take_events().is_empty());
        assert!(ran(gated.outcome("prompt", &cmd, &[request.approve()]).await).ok);
        assert!(!gated.take_events().is_empty());
        let approval = asked(gated.outcome("moved", &cmd, &[]).await).approve();
        focus(Some(false));
        refused(&ran(gated.outcome("moved", &cmd, &[approval]).await), "confirmation_unavailable");
        assert!(ran(gated.outcome("ordinary", &cmd, &[]).await).ok);
        focus(None);
        refused(&ran(gated.outcome("unknown", &cmd, &[]).await), "mask_source_unavailable");
        gated.provider.set_password_reading(Err(ProbeError));
        refused(&ran(gated.outcome("offline", &cmd, &[]).await), "mask_source_unavailable");
    }

    #[tokio::test]
    async fn confirmation_gates_without_their_source_fail_closed() {
        let gated = Gated::new(gates(|gates| gates.confirm_on_password_field = true));
        gated.show(vec![focused(editor())]);
        for text in ["type hunter2", "press enter", "hotkey ctrl+v", "hold a"] {
            refused(&ran(gated.outcome("password", &line(text), &[]).await), "mask_source_unavailable");
        }
        assert!(ran(gated.outcome("click", &line("click 200,150"), &[]).await).ok);

        let gated = Gated::new(gates(|gates| gates.confirm_on_app_switch = true));
        for text in ["type a", "click 200,150"] {
            refused(&ran(gated.outcome("blind", &line(text), &[]).await), "window_tracking_unavailable");
        }
        assert!(ran(gated.outcome("move", &line("move 200,150"), &[]).await).ok);
        gated.show_aged(Duration::ZERO, vec![editor()], false);
        refused(&ran(gated.outcome("focus", &line("type a"), &[]).await), "window_tracking_unavailable");
    }

    #[tokio::test]
    async fn a_dry_run_asks_too_and_runs_nothing() {
        let gated = Gated::with(gates(|gates| gates.confirm_on_terminal_type = true), true);
        gated.show(vec![focused(terminal(3))]);
        let request = asked(gated.outcome("dry", &line("type ls"), &[]).await);
        let result = ran(gated.outcome("dry", &line("type ls"), &[request.approve()]).await);
        assert_eq!(result.output.as_deref(), Some("dry-run"));
        assert!(!gated.driver_built.load(Ordering::SeqCst));
    }

    #[cfg(target_os = "linux")]
    #[derive(Default)]
    struct Grab {
        windows: Vec<WindowInfo>,
        pointer: Option<(i32, i32)>,
        sent: Vec<X11VerifiedPointerAction>,
        moves: Vec<(i32, i32)>,
    }

    /// A session whose X11 pointer input goes through a stand-in for the server grab, which
    /// reads `Grab::windows` and `Grab::pointer` and records each action it would send. Each of
    /// `Grab::moves` is a later grab of the same command, as a long scroll takes, with the
    /// pointer read there.
    #[cfg(target_os = "linux")]
    fn grabbing(policy: PrivacyPolicy) -> (Gated, Arc<Mutex<Grab>>) {
        let grab = Arc::new(Mutex::new(Grab::default()));
        let shared = Arc::clone(&grab);
        let route: X11PointerRoute = Box::new(move |selected, _, validate| {
            let mut grab = shared.lock().unwrap();
            let right = u32::try_from(selected.x).unwrap() + selected.width;
            let bottom = u32::try_from(selected.y).unwrap() + selected.height;
            let snapshot = X11InputSnapshot {
                layout: DisplayDiscovery::with_authority(
                    vec![selected.clone()],
                    DisplayCoordinateSpace::Physical,
                    true,
                ),
                crtc: Some((selected.x, selected.y, selected.width, selected.height)),
                active_outputs: vec![selected.id],
                root_size: Some((right, bottom)),
                windows: Some(Ok(query(grab.windows.clone()))),
            };
            let pointers: Vec<_> = std::iter::once(grab.pointer).chain(grab.moves.drain(..).map(Some)).collect();
            for pointer in pointers {
                let action = validate(&snapshot, pointer)
                    .map_err(|error| X11DispatchError { error, unreleased_button: None })?;
                grab.sent.push(action);
            }
            Ok(())
        });
        let gated = Gated::build(policy, false, move |config, overlay, factory| {
            DesktopCommandExecutor::new_with_x11_route(config, overlay, factory, CoordMode::X11I16, route)
        });
        (gated, grab)
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn x11_pointer_input_under_a_window_rule_goes_through_the_grab_and_never_the_driver() {
        let (gated, grab) = grabbing(deny_vault());
        gated.show(vec![focused(editor()), vault()]);
        {
            let mut grab = grab.lock().unwrap();
            grab.windows = vec![focused(editor()), vault()];
            grab.pointer = Some((300, 200));
        }
        gated.point_at(1200, 200);
        let commands = [
            parse_dsl_line("click 200,150").unwrap(),
            command("click", |cmd| cmd.action = Some("double".into())),
            parse_dsl_line("move 400,300").unwrap(),
            relative(50.0, 0.0),
            drag(Some((200.0, 150.0)), (300.0, 250.0)),
            drag(None, (250.0, 150.0)),
            parse_dsl_line("scroll -120,40").unwrap(),
        ];
        for cmd in &commands {
            let result = gated.run(cmd).await;
            assert!(result.ok, "{cmd:?}: {result:?}");
        }
        let held = gated.line("hold left").await;
        assert!(!held.ok && !held.error.as_deref().unwrap().starts_with("blocked_by_privacy_policy"), "{held:?}");
        let bounds = (100, 50, 2019, 1129);
        assert_eq!(
            grab.lock().unwrap().sent,
            [
                X11VerifiedPointerAction::Click { position: Some((300, 200)), bounds, button: 1, repeat: 1 },
                X11VerifiedPointerAction::Click { position: None, bounds, button: 1, repeat: 2 },
                X11VerifiedPointerAction::Move { x: 500, y: 350, verify_destination: false },
                X11VerifiedPointerAction::Move { x: 350, y: 200, verify_destination: true },
                X11VerifiedPointerAction::Drag { from_x: 300, from_y: 200, to_x: 400, to_y: 300, button: 1 },
                X11VerifiedPointerAction::Drag { from_x: 300, from_y: 200, to_x: 350, to_y: 200, button: 1 },
                X11VerifiedPointerAction::Scroll { bounds, dy: -1, dx: 1 },
            ]
        );
        let driver = gated.driver.lock().unwrap();
        assert!(driver.events.is_empty(), "{:?}", driver.events);
        assert_eq!(driver.location_reads, 0);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_grab_refuses_by_the_windows_and_pointer_it_reads_and_releases_held_input() {
        let (gated, grab) = grabbing(deny_vault());
        gated.show(vec![focused(editor())]);
        {
            let mut grab = grab.lock().unwrap();
            grab.windows = vec![focused(editor()), vault()];
            grab.pointer = Some((1200, 200));
        }
        gated.point_at(300, 200);
        gated.hold_shift().await;
        gated.take_events();
        let reads = gated.driver.lock().unwrap().location_reads;
        refused(&gated.line("click 1100,150").await, "denied_app");
        assert_eq!(gated.take_events(), SHIFT_HELD[1..]);
        for cmd in [
            parse_dsl_line("click").unwrap(),
            parse_dsl_line("scroll -120,0").unwrap(),
            command("scroll -120,0", |cmd| cmd.dy = Some(0.0)),
            relative(-900.0, 0.0),
            drag(Some((200.0, 150.0)), (1100.0, 150.0)),
            drag(None, (200.0, 150.0)),
        ] {
            refused(&gated.run(&cmd).await, "denied_app");
        }
        assert!(grab.lock().unwrap().sent.is_empty());
        assert!(gated.take_events().is_empty());
        assert_eq!(gated.driver.lock().unwrap().location_reads, reads);

        let (regions, grab) = grabbing(band());
        assert!(regions.line("click 100,100").await.ok);
        assert!(!regions.take_events().is_empty());
        assert!(grab.lock().unwrap().sent.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_later_grab_that_leaves_the_approved_app_refuses_the_rest() {
        let (gated, grab) = grabbing(gates(|gates| gates.confirm_on_app_switch = true));
        gated.show(vec![focused(editor()), vault()]);
        grab.lock().unwrap().windows = vec![focused(editor()), vault()];
        assert!(gated.line("type a").await.ok);
        grab.lock().unwrap().pointer = Some((1200, 200));
        let scroll: CommandBody = serde_json::from_str(r#"{"type":"scroll","dy":40}"#).unwrap();
        let request = asked(gated.outcome("scroll", &scroll, &[]).await);
        assert_eq!((request.gate(), request.window()), (InputGate::ConfirmOnAppSwitch, WindowId(1)));
        grab.lock().unwrap().moves = vec![(300, 200)];
        let scrolled = ran(gated.outcome("scroll", &scroll, &[request.approve()]).await);
        refused(&scrolled, "confirmation_unavailable");
        assert_eq!(grab.lock().unwrap().sent.len(), 1);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_grab_asks_for_the_window_under_the_pointer_it_reads() {
        let (gated, grab) = grabbing(gates(|gates| gates.confirm_on_terminal_type = true));
        gated.show(vec![focused(editor()), terminal(3)]);
        {
            let mut grab = grab.lock().unwrap();
            grab.windows = vec![focused(editor()), terminal(3)];
            grab.pointer = Some((800, 200));
        }
        gated.point_at(300, 200);
        let paste = command("click", |cmd| cmd.button = Some("middle".into()));
        let request = asked(gated.outcome("paste", &paste, &[]).await);
        assert_eq!((request.gate(), request.window()), (InputGate::ConfirmOnTerminalType, WindowId(3)));
        assert!(grab.lock().unwrap().sent.is_empty());
        assert!(ran(gated.outcome("paste", &paste, &[request.approve()]).await).ok);
        assert_eq!(grab.lock().unwrap().sent.len(), 1);
    }

    #[tokio::test]
    async fn a_refusal_leaves_what_it_saw_for_the_local_audit_and_not_the_result() {
        let gated = Gated::new(deny_vault());
        gated.show(vec![focused(editor()), vault()]);
        let result = gated.line("click 1100,150").await;
        refused(&result, "denied_app");
        let wire = format!("{result:?}");
        assert!(!wire.contains(VAULT_TITLE) && !wire.contains("Rule"), "{wire}");
        let seen = BlockDetail { label: Some("Rule vault".into()), title: Some(VAULT_TITLE.into()) };
        assert_eq!(gated.exec.block_detail(), seen);
        assert_eq!(gated.exec.block_detail(), BlockDetail::default(), "reading it clears it");
        refused(&gated.line("click 1100,150").await, "denied_app");
        assert!(gated.line("click 200,150").await.ok);
        assert_eq!(gated.exec.block_detail(), BlockDetail::default(), "a command that runs clears it");

        let gated = Gated::new(band());
        gated.show(vec![focused(editor())]);
        refused(&gated.line("click 900,300").await, "masked_region");
        assert_eq!(gated.exec.block_detail(), BlockDetail { label: Some("Payroll band".into()), title: None });
        gated.curtain(true);
        refused(&gated.line("click 100,100").await, "curtain_active");
        assert_eq!(gated.exec.block_detail(), BlockDetail::default());
    }

    mod lens {
        use super::*;
        use crate::display::PictureSize;
        use crate::lens::{LensError, LensPause, LensScope, LensSlot, LensStep, LensTarget};
        use crate::window_tracking::ShownWorkspace;

        const EDITOR_ID: LensTarget = LensTarget::Window(WindowId(2));

        fn frame(width: u32, height: u32) -> PictureSize {
            PictureSize { width, height }
        }

        /// A gate with the editor shown and focused, and a HiDPI lens on it: its 500 x 400 desktop
        /// rectangle at (150, 100) encoded as 1000 x 800 pixels, after an unmasked encoded frame.
        fn lensed(dry_run: bool) -> (Gated, Arc<LensSlot>) {
            let (gated, slot) = lensed_before_a_frame(dry_run);
            encode_unmasked(&gated, &slot);
            (gated, slot)
        }

        /// Publishes an unmasked frame of the whole desktop for the lens in `slot` now.
        fn encode_unmasked(gated: &Gated, slot: &LensSlot) {
            let area = DesktopRect::from_origin_size(0.0, 0.0, 4096.0, 2160.0);
            let mask = EncodedMask::excluding((4096, 2160), Vec::new());
            encode(gated, slot, area, mask);
        }

        fn encode(gated: &Gated, slot: &LensSlot, area: DesktopRect, mask: EncodedMask) {
            let lens_revision = slot.load().map(|lens| lens.revision());
            let frame = FrameMask { revision: 0, protect_epoch: 0, snapshot_serial: None, lens_revision, area, mask };
            gated.provider.health().publish_frame_mask(Arc::new(frame));
        }

        fn lensed_before_a_frame(dry_run: bool) -> (Gated, Arc<LensSlot>) {
            let gated = Gated::with(PrivacyPolicy::default(), dry_run);
            gated.show(vec![focused(editor()), vault()]);
            let slot = gated.exec.lens().expect("a privacy gate carries a lens");
            slot.show(EDITOR_ID, editor().bounds, frame(1000, 800)).unwrap();
            (gated, slot)
        }

        fn moves(events: &[DriverEvent]) -> Vec<(i32, i32)> {
            events
                .iter()
                .filter_map(|event| match event {
                    DriverEvent::Move { x, y, .. } => Some((*x, *y)),
                    _ => None,
                })
                .collect()
        }

        fn pressed(events: &[DriverEvent]) -> bool {
            events.iter().any(|event| matches!(event, DriverEvent::Button { direction: Direction::Press, .. }))
        }

        #[tokio::test]
        async fn pointer_commands_land_where_the_lens_shows_across_moves_and_resizes() {
            let (gated, slot) = lensed(false);
            for (line, at) in
                [("click 200,100", (250, 150)), ("click 0.5,0.5", (400, 300)), ("move 999,799", (649, 499))]
            {
                assert!(gated.line(line).await.ok, "{line}");
                assert_eq!(moves(&gated.take_events()), [at], "{line}");
            }

            let moved = WindowInfo { bounds: WindowRect::new(900, 300, 500, 400), ..editor() };
            gated.show(vec![focused(moved.clone())]);
            slot.reshape(moved.bounds, frame(1000, 800)).unwrap();
            assert!(gated.line("click 200,100").await.ok);
            assert_eq!(moves(&gated.take_events()), [(1000, 350)]);
            assert!(gated.line("click 0.5,0.5").await.ok);
            assert_eq!(moves(&gated.take_events()), [(1150, 500)]);

            let resized = WindowInfo { bounds: WindowRect::new(900, 300, 800, 600), ..moved };
            gated.show(vec![focused(resized.clone())]);
            slot.reshape(resized.bounds, frame(800, 600)).unwrap();
            assert!(gated.line("click 200,100").await.ok);
            assert_eq!(moves(&gated.take_events()), [(1100, 400)]);
            assert!(gated.run(&drag(Some((10.0, 10.0)), (400.0, 300.0))).await.ok);
            assert_eq!(moves(&gated.take_events()), [(910, 310), (1300, 600)]);
            gated.point_at(1000, 400);
            assert!(gated.run(&relative(100.0, -40.0)).await.ok);
            assert_eq!(moves(&gated.take_events()), [(100, -40)]);
        }

        #[tokio::test]
        async fn pointer_input_outside_the_lens_reaches_no_driver_and_releases_held_input() {
            let (gated, _slot) = lensed(false);
            gated.point_at(300, 300);
            let aimed = [
                parse_dsl_line("click 1001,10").unwrap(),
                parse_dsl_line("move 10,-1").unwrap(),
                drag(Some((10.0, 10.0)), (10.0, 900.0)),
                relative(1000.0, 0.0),
                relative(0.0, -500.0),
            ];
            for cmd in &aimed {
                gated.hold_shift().await;
                refused(&gated.run(cmd).await, "outside_geofence");
                assert_eq!(gated.take_events(), SHIFT_HELD, "{cmd:?}");
                assert_eq!(gated.exec.block_detail(), BlockDetail { label: Some("App Lens".into()), title: None });
            }

            gated.point_at(700, 300);
            for line in ["click", "scroll -120,40", "hold left"] {
                refused(&gated.line(line).await, "outside_geofence");
                assert_eq!(gated.take_events(), [], "{line}");
            }
            gated.point_at(300, 300);
            for line in ["click", "scroll -120,40"] {
                assert!(gated.line(line).await.ok, "{line}");
            }
            assert!(gated.run(&relative(600.0, 0.0)).await.ok);
            assert_eq!(moves(&gated.take_events()), [(300, 0)]);
        }

        #[tokio::test]
        async fn pointer_input_on_a_foreign_window_over_the_lens_is_refused() {
            let (gated, slot) = lensed(false);
            let over = WindowInfo { z_index: 0, ..window(9, VAULT, VAULT_TITLE, (300, 200, 200, 100)) };
            gated.show(vec![over.clone(), focused(editor())]);
            gated.hold_shift().await;
            for cmd in [
                parse_dsl_line("click 400,200").unwrap(),
                drag(Some((20.0, 220.0)), (900.0, 220.0)),
                drag(Some((100.0, 100.0)), (800.0, 600.0)),
            ] {
                refused(&gated.run(&cmd).await, "outside_geofence");
                let seen = BlockDetail { label: Some("App Lens".into()), title: Some(VAULT_TITLE.into()) };
                assert_eq!(gated.exec.block_detail(), seen, "{cmd:?}");
            }
            assert_eq!(gated.take_events(), SHIFT_HELD);
            gated.point_at(350, 250);
            refused(&gated.line("click").await, "outside_geofence");
            refused(&gated.line("scroll -120,40").await, "outside_geofence");
            for line in ["click 100,100", "click 900,700"] {
                assert!(gated.line(line).await.ok, "{line}");
            }

            let under = WindowInfo { z_index: 5, ..over };
            gated.show(vec![focused(editor()), under]);
            assert!(gated.line("click 400,200").await.ok, "a window under the lensed one takes no input there");

            slot.reshape(WindowRect::new(150, 100, 700, 400), frame(700, 400)).unwrap();
            gated.show(vec![focused(editor())]);
            refused(&gated.line("click 600,200").await, "outside_geofence");
            assert!(gated.line("click 400,200").await.ok);

            gated.fail_windows("tracker gone");
            refused(&gated.line("click 400,200").await, "window_tracking_unavailable");
        }

        #[tokio::test]
        async fn a_foreign_window_over_the_lens_is_masked_in_the_video_and_takes_no_click() {
            use openh264::decoder::Decoder;

            use crate::capture::H264ScreenCapturer;

            const MAGENTA: [u8; 4] = [255, 0, 255, 255];
            let (gated, slot) = lensed(false);
            let over = WindowInfo { z_index: 0, ..window(9, VAULT, VAULT_TITLE, (300, 200, 200, 100)) };
            let shown = vec![over.clone(), focused(editor())];
            gated.show(shown.clone());
            let display = test_display();
            let (width, height) = (display.width as usize, display.height as usize);
            let mut rgba = Vec::with_capacity(width * height * 4);
            for y in 0..height as i32 {
                for x in 0..width as i32 {
                    let on_vault = over.bounds.contains(x + display.x, y + display.y);
                    rgba.extend_from_slice(&if on_vault { MAGENTA } else { [128, 128, 128, 255] });
                }
            }
            let mut capturer = H264ScreenCapturer::from_rgba_frames(display, vec![rgba], 1920, 4).unwrap();
            capturer.set_privacy(Arc::clone(&gated.provider));
            capturer.set_lens(Arc::clone(&slot));
            let encoded = capturer.lens_frame_size(editor().bounds).unwrap();
            assert_eq!(encoded, frame(500, 400), "the lens follows the editor at the capture's own scale");
            let done = AtomicBool::new(false);
            let frame = std::thread::scope(|scope| {
                scope.spawn(|| {
                    while !done.load(Ordering::SeqCst) {
                        gated.windows.publish_query(query(shown.clone()));
                        std::thread::sleep(Duration::from_millis(5));
                    }
                });
                let frame = capturer.capture_and_encode();
                done.store(true, Ordering::SeqCst);
                frame
            })
            .unwrap();

            assert_eq!((frame.width, frame.height), (500, 400));
            let mut decoder = Decoder::new().unwrap();
            let yuv = decoder.decode(&frame.annex_b).unwrap().expect("a decodable frame");
            let mut rgb = vec![0; 500 * 400 * 3];
            yuv.write_rgb8(&mut rgb);
            let pixel = |x: usize, y: usize| &rgb[(y * 500 + x) * 3..(y * 500 + x) * 3 + 3];
            let magenta = rgb
                .as_chunks::<3>()
                .0
                .iter()
                .filter(|[r, g, b]| r.saturating_sub(*g) > 48 && b.saturating_sub(*g) > 48)
                .count();
            assert_eq!(magenta, 0, "the foreign window never reaches the video");
            for (x, y) in [(155, 105), (250, 150), (345, 195)] {
                assert!(pixel(x, y).iter().all(|&channel| channel < 48), "lens pixel ({x}, {y}) is masked");
            }
            for (x, y) in [(50, 300), (450, 50), (25, 25)] {
                assert!(pixel(x, y).iter().all(|&channel| channel > 96), "lens pixel ({x}, {y}) shows the editor");
            }
            let mask = gated.provider.health().frame_mask().unwrap();
            assert!(mask.masks_point(350.0, 250.0));

            gated.hold_shift().await;
            refused(&gated.line("click 200,150").await, "outside_geofence");
            assert_eq!(gated.take_events(), SHIFT_HELD, "the click on the masked overlap reaches no driver");
            assert!(gated.line("click 50,300").await.ok);
            assert_eq!(moves(&gated.take_events()), [(200, 400)]);
        }

        #[tokio::test]
        async fn pointer_input_stays_on_the_bound_display_when_the_lens_runs_past_it() {
            let gated = Gated::with(PrivacyPolicy::default(), false);
            let edge = window(4, EDITOR, "Notes", (1900, 500, 400, 300));
            gated.show(vec![focused(edge.clone())]);
            let slot = gated.exec.lens().unwrap();
            slot.show(LensTarget::Window(WindowId(4)), edge.bounds, frame(400, 300)).unwrap();
            gated.point_at(2010, 600);
            let relative_click = |x: f64| command(&format!("click {x},0"), |cmd| cmd.relative = Some(true));
            refused(&gated.run(&relative_click(30.0)).await, "outside_geofence");
            refused(&gated.run(&relative(30.0, 0.0)).await, "outside_geofence");
            refused(&gated.run(&drag(None, (150.0, 100.0))).await, "outside_geofence");
            assert_eq!(gated.take_events(), []);
            assert!(gated.run(&relative_click(5.0)).await.ok);
            assert_eq!(moves(&gated.take_events()), [(5, 0)]);
            gated.point_at(2030, 600);
            refused(&gated.line("click").await, "outside_geofence");
        }

        #[tokio::test]
        async fn keyboard_input_on_a_tracker_without_popups_needs_the_lens_to_show_the_window() {
            let (gated, slot) = lensed(false);
            let outputs = vec![
                ShownWorkspace { name: "1".into(), bounds: WindowRect::new(0, 0, 1000, 1200) },
                ShownWorkspace { name: "2".into(), bounds: WindowRect::new(1000, 0, 1000, 1200) },
            ];
            let sway = |windows: Vec<WindowInfo>| {
                *gated.shown.lock().unwrap() = None;
                let query = WindowQuery { popups_known: false, shown_workspaces: outputs.clone(), ..query(windows) };
                gated.windows.publish_query(query);
            };
            let chat = window(3, "org.example.Chat", "Chat", (700, 600, 100, 100));

            sway(vec![focused(editor()), vault()]);
            refused(&gated.line("type a").await, "outside_geofence");
            assert_eq!(gated.take_events(), []);

            slot.show(LensScope { target: EDITOR_ID, children: true }, editor().bounds, frame(1000, 800)).unwrap();
            encode_unmasked(&gated, &slot);
            sway(vec![focused(editor()), vault()]);
            assert!(gated.line("type a").await.ok, "another output's window hides nothing in the lens");
            assert!(!gated.take_events().is_empty());

            sway(vec![focused(editor()), vault(), chat]);
            refused(&gated.line("type a").await, "outside_geofence");
            assert_eq!(gated.take_events(), []);
        }

        #[tokio::test]
        async fn the_annotation_overlay_over_the_lens_takes_no_input_and_hides_nothing() {
            let (gated, _slot) = lensed(false);
            let overlay = WindowInfo {
                id: WindowId(77),
                bounds: WindowRect::new(100, 50, 1920, 1080),
                z_index: 0,
                is_visible: true,
                is_override_redirect: true,
                ..WindowInfo::default()
            };
            gated.show(vec![overlay, focused(editor()), vault()]);
            refused(&gated.line("type a").await, "outside_geofence");
            refused(&gated.line("click 100,600").await, "outside_geofence");
            assert_eq!(gated.take_events(), []);

            gated.provider.set_overlay_window(Some(WindowId(77)));
            assert!(gated.line("type a").await.ok, "the session's own overlay hides nothing");
            assert!(gated.line("click 100,600").await.ok);
            assert!(moves(&gated.take_events()).contains(&(200, 400)));
        }

        #[tokio::test]
        async fn the_x11_desktop_overlay_allows_pointer_input_under_unknown_window_and_allowlist_with_or_without_lens()
        {
            use crate::overlay::OverlayLink;
            use crate::privacy::WindowScope;
            use crate::window_tracking::{KnownWindows, WindowSnapshot};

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
            let overlay = overlay_like(77, 0, WindowRect::new(100, 50, 1920, 1080));
            let impostor = overlay_like(88, 1, WindowRect::new(450, 150, 150, 120));
            let editor_win = focused(editor()); // (150, 100, 500, 400)
            let shown = vec![overlay, impostor, editor_win.clone()];

            let unknown_policy = PrivacyPolicy {
                shields: AutoShieldConfig { mask_unknown_windows: true, ..AutoShieldConfig::default() },
                ..PrivacyPolicy::default()
            };
            let allowlist_policy = PrivacyPolicy {
                app_policy_mode: AppPolicyMode::Allowlist,
                app_rules: vec![AppRule {
                    enabled: true,
                    id: "allow-editor".into(),
                    label: "Editor".into(),
                    mode: RuleMode::Allow,
                    matcher: AppMatch { app_id: Some(EDITOR.into()), ..AppMatch::default() },
                    scope: RuleScope::Persistent,
                }],
                ..PrivacyPolicy::default()
            };

            let known_editor = {
                let snap = WindowSnapshot::new(1, query(vec![editor_win.clone()])).unwrap();
                KnownWindows::seeded_from(&snap)
            };

            for (mode_name, policy, seed_known, expected_impostor_reason) in [
                ("mask_unknown_windows", unknown_policy, true, "unknown_window"),
                ("allowlist", allowlist_policy, false, "denied_app"),
            ] {
                for lens_on in [false, true] {
                    let gated = Gated::with(policy.clone(), false);
                    if seed_known {
                        gated.provider.set_window_scope(WindowScope {
                            known_windows: known_editor.clone(),
                            ..WindowScope::default()
                        });
                    }
                    let link = OverlayLink::new(frame(1920, 1080));
                    gated.provider.set_desktop_overlay(Some(link.clone()));
                    if lens_on {
                        let slot = gated.exec.lens().unwrap();
                        slot.show(EDITOR_ID, editor().bounds, frame(1000, 800)).unwrap();
                        encode_unmasked(&gated, &slot);
                    }
                    gated.show(shown.clone());

                    // Permitted point inside Editor (desktop 200, 400 -> lens 100, 600; non-lens 100, 350).
                    let permitted_click = if lens_on { "click 100,600" } else { "click 100,350" };
                    // Impostor point inside (450..600, 150..270) -> desktop (500, 200):
                    // lens (700, 200), non-lens (400, 150).
                    let impostor_click = if lens_on { "click 700,200" } else { "click 400,150" };

                    // 1. Before recording overlay id, overlay blocks permitted pointer input.
                    refused(&gated.line(permitted_click).await, expected_impostor_reason);
                    assert_eq!(gated.take_events(), [], "{mode_name} (lens={lens_on})");

                    // 2. With live OverlayLink recording window id 77 (works even without video frames):
                    //    permitted click and typing succeed; impostor click stays refused.
                    link.set_window(Some(77));
                    assert!(
                        gated.line(permitted_click).await.ok,
                        "{mode_name} (lens={lens_on}): overlay must not block pointer access to permitted content"
                    );
                    assert!(moves(&gated.take_events()).contains(&(200, 400)));
                    assert!(
                        gated.line("type a").await.ok,
                        "{mode_name} (lens={lens_on}): overlay must not block keyboard input to permitted content"
                    );
                    let _ = gated.take_events();

                    refused(&gated.line(impostor_click).await, expected_impostor_reason);
                    assert_eq!(
                        gated.take_events(),
                        [],
                        "{mode_name} (lens={lens_on}): foreign window copying overlay class/name must block pointer"
                    );

                    // 3. Clearing the overlay window id immediately revokes the exemption.
                    link.set_window(None);
                    refused(&gated.line(permitted_click).await, expected_impostor_reason);
                    assert_eq!(gated.take_events(), []);
                }
            }
        }

        #[tokio::test]
        async fn the_x11_desktop_overlay_does_not_shadow_pointer_confirmation_targets() {
            use crate::overlay::OverlayLink;

            let policy = PrivacyPolicy {
                input_gates: InputGateConfig {
                    confirm_on_app_switch: true,
                    confirm_on_terminal_type: true,
                    ..InputGateConfig::default()
                },
                ..PrivacyPolicy::default()
            };
            let gated = Gated::with(policy, false);
            let link = OverlayLink::new(frame(1920, 1080));
            link.set_window(Some(77));
            gated.provider.set_desktop_overlay(Some(link));

            let overlay = WindowInfo {
                id: WindowId(77),
                wm_class: Some("opendyv annotations".into()),
                wm_instance: Some("opendyv annotations".into()),
                title: Some("opendyv annotations".into()),
                bounds: WindowRect::new(100, 50, 1920, 1080),
                z_index: 0,
                is_visible: true,
                is_override_redirect: true,
                ..WindowInfo::default()
            };
            let term_win = terminal(3);
            gated.show(vec![overlay, focused(editor()), term_win]);

            // First click inside Editor establishes Editor as the reached app (not the overlay!).
            assert!(gated.line("click 100,350").await.ok);
            let _ = gated.take_events();

            // Middle-clicking into the terminal beneath the overlay must trigger confirm_on_app_switch
            // targeting the real terminal window, and once approved, trigger confirm_on_terminal_type.
            let mut middle_click = parse_dsl_line("click 700,200").unwrap();
            middle_click.button = Some("middle".into());
            let switch = asked(gated.outcome("term-paste", &middle_click, &[]).await);
            assert_eq!(
                (switch.gate(), switch.window(), switch.app()),
                (InputGate::ConfirmOnAppSwitch, WindowId(3), Some("org.gnome.Terminal"))
            );
            let term = asked(gated.outcome("term-paste", &middle_click, &[switch.approve()]).await);
            assert_eq!(
                (term.gate(), term.window(), term.app()),
                (InputGate::ConfirmOnTerminalType, WindowId(3), Some("org.gnome.Terminal"))
            );
            assert_eq!(gated.take_events(), []);
        }

        #[tokio::test]
        async fn keyboard_input_needs_part_of_the_window_left_by_every_mask_on_the_display() {
            let covering = PrivacyPolicy {
                regions: vec![region("editor", RegionKind::Exclude, (0.0, 0.0, 0.3, 0.45))],
                ..PrivacyPolicy::default()
            };
            let gated = Gated::with(covering, false);
            gated.show(vec![focused(editor()), vault()]);
            let slot = gated.exec.lens().unwrap();
            slot.show(EDITOR_ID, editor().bounds, frame(1000, 800)).unwrap();
            refused(&gated.line("type a").await, "outside_geofence");

            let (gated, slot) = lensed(false);
            let straddling = WindowInfo { bounds: WindowRect::new(-300, 100, 500, 400), ..editor() };
            let on_display = window(9, VAULT, VAULT_TITLE, (100, 100, 100, 400));
            gated.show(vec![WindowInfo { z_index: 0, ..on_display }, focused(straddling.clone())]);
            slot.reshape(straddling.bounds, frame(1000, 800)).unwrap();
            refused(&gated.line("type a").await, "outside_geofence");

            let (gated, _slot) = lensed(false);
            let strip = |id: u64, bounds: (i32, i32, u32, u32)| WindowInfo {
                z_index: id as u32,
                ..window(id, VAULT, VAULT_TITLE, bounds)
            };
            let mut shown: Vec<WindowInfo> =
                (0..200).map(|i| strip(10 + i, (151 + 2 * i as i32, 100, 1, 400))).collect();
            shown.extend((0..20).map(|i| strip(300 + i, (150, 101 + 2 * i as i32, 500, 1))));
            shown.push(strip(400, (150, 100, 500, 400)));
            shown.push(WindowInfo { z_index: 500, ..focused(editor()) });
            gated.show(shown);
            refused(&gated.line("type a").await, "outside_geofence");
            assert_eq!(gated.take_events(), []);
        }

        #[tokio::test]
        async fn keyboard_input_needs_the_window_in_the_encoded_frame_and_past_redactions() {
            let (gated, _slot) = lensed_before_a_frame(false);
            refused(&gated.line("type a").await, "outside_geofence");
            assert_eq!(gated.take_events(), []);
            let (gated, slot) = lensed(false);
            let publish = |exclusion: (u32, u32, u32, u32)| {
                let (x0, y0, x1, y1) = exclusion;
                let mask = EncodedMask::excluding((1000, 800), vec![crate::privacy::PixelRect { x0, y0, x1, y1 }]);
                encode(&gated, &slot, DesktopRect::from_origin_size(150.0, 100.0, 500.0, 400.0), mask);
            };
            publish((0, 0, 1000, 800));
            refused(&gated.line("type a").await, "outside_geofence");
            publish((0, 0, 500, 800));
            assert!(gated.line("type a").await.ok);
            gated.take_events();
            slot.reshape(editor().bounds, frame(1000, 800)).unwrap();
            refused(&gated.line("type a").await, "outside_geofence");
            assert_eq!(gated.take_events(), [], "a frame of the lens before it moved shows nothing");
            publish((0, 0, 500, 800));
            assert!(gated.line("type a").await.ok);
            gated.take_events();

            let mut policy = PrivacyPolicy::default();
            policy.shields.mask_password_fields = true;
            let gated = Gated::with(policy, false);
            gated.show(vec![focused(editor()), vault()]);
            let slot = gated.exec.lens().unwrap();
            slot.show(EDITOR_ID, editor().bounds, frame(1000, 800)).unwrap();
            encode_unmasked(&gated, &slot);
            let redacting =
                |rect| crate::privacy::a11y::Reading { rects: vec![(rect, "Password")], focused: Some(false) };
            gated.provider.set_password_reading(Ok(redacting(editor().bounds)));
            refused(&gated.line("type a").await, "outside_geofence");
            assert_eq!(gated.take_events(), []);
            gated.provider.set_password_reading(Ok(redacting(WindowRect::new(160, 110, 50, 20))));
            assert!(gated.line("type a").await.ok);
        }

        #[tokio::test]
        async fn keyboard_input_reaches_only_a_focused_window_the_lens_holds() {
            let (gated, slot) = lensed(false);
            for line in ["type notes", "press enter", "hotkey ctrl+s", "hold shift", "release"] {
                assert!(gated.line(line).await.ok, "{line}");
            }
            gated.take_events();

            gated.show(vec![editor(), focused(vault())]);
            for line in ["type notes", "press enter", "hotkey ctrl+s", "hold shift"] {
                refused(&gated.line(line).await, "outside_geofence");
                let seen = BlockDetail { label: Some("App Lens".into()), title: Some(VAULT_TITLE.into()) };
                assert_eq!(gated.exec.block_detail(), seen, "{line}");
            }
            gated.show(vec![editor(), vault()]);
            refused(&gated.line("type notes").await, "outside_geofence");
            gated.show_aged(Duration::ZERO, vec![editor(), vault()], false);
            refused(&gated.line("type notes").await, "window_tracking_unavailable");
            gated.show_aged(Duration::from_secs(6), vec![focused(editor())], true);
            refused(&gated.line("type notes").await, "window_tracking_unavailable");
            gated.fail_windows("tracker gone");
            refused(&gated.line("type notes").await, "window_tracking_unavailable");
            assert_eq!(gated.take_events(), []);

            let on = |id: u64, workspace: &str| WindowInfo { workspace: Some(workspace.into()), ..terminal(id) };
            slot.show(LensTarget::Workspace("2".into()), WindowRect::new(100, 50, 1920, 1080), frame(1920, 1080))
                .unwrap();
            encode_unmasked(&gated, &slot);
            let (lens_output, other_output) =
                (WindowRect::new(100, 50, 1920, 1080), WindowRect::new(2020, 50, 1920, 1080));
            let showing = |outputs: &[(&str, WindowRect)], windows: Vec<WindowInfo>| {
                let shown_workspaces =
                    outputs.iter().map(|&(name, bounds)| ShownWorkspace { name: name.into(), bounds }).collect();
                gated.show_query(Duration::ZERO, WindowQuery { shown_workspaces, ..query(windows) });
            };
            showing(&[("2", lens_output)], vec![focused(on(5, "2")), on(6, "3")]);
            assert!(gated.line("type notes").await.ok);
            gated.point_at(200, 200);
            assert!(gated.line("click").await.ok, "bare desktop on the workspace takes a click");
            gated.take_events();
            showing(&[("2", lens_output)], vec![on(5, "2"), focused(on(6, "3"))]);
            refused(&gated.line("type notes").await, "outside_geofence");
            showing(&[("3", lens_output)], vec![focused(on(5, "2")), on(6, "3")]);
            refused(&gated.line("type notes").await, "outside_geofence");
            showing(&[("3", lens_output), ("2", other_output)], vec![focused(on(5, "2")), on(6, "3")]);
            refused(&gated.line("type notes").await, "outside_geofence");
            refused(&gated.line("click").await, "outside_geofence");
            assert_eq!(gated.take_events(), []);
            gated.show(vec![focused(on(5, "2")), on(6, "3")]);
            refused(&gated.line("type notes").await, "outside_geofence");

            let by_app = AppMatch { app_id: Some(EDITOR.into()), ..AppMatch::default() };
            slot.show(LensTarget::App(by_app), editor().bounds, frame(1000, 800)).unwrap();
            encode_unmasked(&gated, &slot);
            let dialog = window(7, EDITOR, "Save as", (300, 200, 200, 100));
            gated.show(vec![focused(dialog), editor(), vault()]);
            assert!(gated.line("type notes").await.ok);
            gated.show(vec![editor(), focused(vault())]);
            refused(&gated.line("type notes").await, "outside_geofence");
        }

        #[tokio::test]
        async fn a_paused_lens_refuses_every_input_but_release_and_never_widens() {
            let (gated, slot) = lensed(false);
            gated.point_at(300, 300);
            gated.hold_shift().await;
            slot.pause(LensPause::Hidden).unwrap();
            for line in
                ["click 200,100", "click", "move 0.5,0.5", "scroll -120,40", "type a", "press enter", "hold left"]
            {
                refused(&gated.line(line).await, "lens_paused");
            }
            assert_eq!(gated.take_events(), SHIFT_HELD);
            assert!(gated.line("release").await.ok);
            let inspected = gated.line("inspect").await;
            assert_eq!(inspected.output, Some(format!("display=none os={} lens=paused", std::env::consts::OS)));

            slot.reshape(editor().bounds, frame(1000, 800)).unwrap();
            assert!(gated.line("click 200,100").await.ok);
            assert_eq!(moves(&gated.take_events()), [(250, 150)]);
        }

        #[tokio::test]
        async fn an_unanchored_portal_window_lens_refuses_every_input_but_release_and_reports_watch_only() {
            for dry_run in [false, true] {
                let (gated, slot) = lensed(dry_run);
                gated.point_at(300, 300);
                gated.hold_shift().await;
                let watched = slot.show_portal_window(frame(1000, 800)).unwrap();
                encode_unmasked(&gated, &slot);
                assert!(watched.is_unanchored() && watched.transform().is_none());
                let aimed = [
                    parse_dsl_line("click 200,100").unwrap(),
                    parse_dsl_line("click 0.5,0.5").unwrap(),
                    parse_dsl_line("click").unwrap(),
                    parse_dsl_line("move 999,799").unwrap(),
                    parse_dsl_line("scroll -120,40").unwrap(),
                    drag(Some((10.0, 10.0)), (400.0, 300.0)),
                    relative(10.0, 0.0),
                    parse_dsl_line("hold left").unwrap(),
                    parse_dsl_line("type notes").unwrap(),
                    parse_dsl_line("press enter").unwrap(),
                    parse_dsl_line("hotkey ctrl+s").unwrap(),
                ];
                for cmd in &aimed {
                    refused(&gated.run(cmd).await, "lens_unanchored");
                }
                let events = gated.take_events();
                assert!(moves(&events).is_empty() && !pressed(&events), "dry_run={dry_run}: {events:?}");
                assert!(gated.line("release").await.ok);
                let inspected = gated.line("inspect").await;
                assert_eq!(
                    inspected.output,
                    Some(format!("display=1000x800 os={} lens=watch_only", std::env::consts::OS)),
                    "inspect reports the window frame's size and that the session can only watch"
                );
            }
        }

        #[tokio::test]
        async fn a_portal_window_lens_never_takes_a_desktop_rectangle_or_follows_the_tracker() {
            let (gated, slot) = lensed(false);
            let watched = slot.show_portal_window(frame(1000, 800)).unwrap();
            assert_eq!(slot.reshape(editor().bounds, frame(1000, 800)), Err(LensError::PortalWindow));
            assert_eq!(
                slot.show(LensTarget::PortalWindow, editor().bounds, frame(1000, 800)),
                Err(LensError::PortalWindow)
            );
            assert_eq!(slot.load().unwrap().revision(), watched.revision());
            slot.clear();
            assert_eq!(slot.load(), Some(Arc::clone(&watched)), "the lens stays on the window it streams");
            assert_eq!(
                slot.show(EDITOR_ID, editor().bounds, frame(1000, 800)),
                Err(LensError::PortalWindow),
                "and never takes a desktop rectangle"
            );
            let snapshot = gated.provider.windows().unwrap().load();
            let display = WindowRect::new(0, 0, 4096, 2160);
            assert_eq!(watched.follow(&snapshot, display, Instant::now(), Duration::from_secs(5)), LensStep::Keep);
            refused(&gated.line("click 200,100").await, "lens_unanchored");
        }

        #[tokio::test]
        async fn following_the_lens_releases_held_input_when_it_pauses_and_refuses_input_until_it_resumes() {
            let (gated, slot) = lensed(false);
            let following = async {
                gated.exec.follow_lens().await;
                unreachable!("the lens outlives the session");
            };
            let session = async {
                tokio::task::yield_now().await;
                gated.point_at(300, 300);
                assert!(gated.line("hold left").await.ok);
                gated.hold_shift().await;
                let held = gated.take_events();
                assert!(pressed(&held), "{held:?}");

                slot.reshape(WindowRect::new(160, 100, 500, 400), frame(1000, 800)).unwrap();
                tokio::time::sleep(Duration::from_millis(50)).await;
                assert!(
                    !gated.take_events().iter().any(|event| matches!(event, DriverEvent::Key { .. })),
                    "a reshape keeps held input down"
                );

                slot.pause(LensPause::Closed).unwrap();
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut released = Vec::new();
                while Instant::now() < deadline && !released.contains(&SHIFT_HELD[1]) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    released.extend(gated.take_events());
                }
                assert!(released.contains(&SHIFT_HELD[1]), "the pause releases the held key: {released:?}");
                assert!(
                    released
                        .iter()
                        .any(|event| matches!(event, DriverEvent::Button { direction: Direction::Release, .. })),
                    "and the held button: {released:?}"
                );
                for line in ["click 200,100", "type a", "hold shift"] {
                    refused(&gated.line(line).await, "lens_paused");
                }
                assert_eq!(gated.take_events(), []);

                slot.reshape(editor().bounds, frame(1000, 800)).unwrap();
                encode_unmasked(&gated, &slot);
                assert!(gated.line("click 200,100").await.ok);
                assert_eq!(moves(&gated.take_events()), [(250, 150)]);
            };
            tokio::select! {
                () = following => {}
                () = session => {}
            }
        }

        #[tokio::test]
        async fn following_the_lens_releases_held_input_for_a_pause_it_only_hears_of_after_a_resume() {
            let (gated, slot) = lensed(false);
            gated.hold_shift().await;
            assert_eq!(gated.take_events(), SHIFT_HELD[..1]);
            slot.pause(LensPause::Hidden).unwrap();
            slot.reshape(editor().bounds, frame(1000, 800)).unwrap();
            let following = async {
                gated.exec.follow_lens().await;
                unreachable!("the lens outlives the session");
            };
            let released = async {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut events = Vec::new();
                while Instant::now() < deadline && !events.contains(&SHIFT_HELD[1]) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    events.extend(gated.take_events());
                }
                assert_eq!(events, SHIFT_HELD[1..], "the skipped pause still releases the held key");
            };
            tokio::select! {
                () = following => {}
                () = released => {}
            }
        }

        #[tokio::test]
        async fn following_the_lens_releases_held_input_once_it_turns_into_a_portal_window_lens() {
            let (gated, slot) = lensed(false);
            gated.hold_shift().await;
            assert_eq!(gated.take_events(), SHIFT_HELD[..1]);
            let before = slot.pauses();
            slot.show_portal_window(frame(1000, 800)).unwrap();
            slot.show_portal_window(frame(800, 600)).unwrap();
            assert_eq!(slot.pauses(), before + 1, "becoming unanchored counts once, a resize does not");
            let following = async {
                gated.exec.follow_lens().await;
                unreachable!("the lens outlives the session");
            };
            let released = async {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut events = Vec::new();
                while Instant::now() < deadline && !events.contains(&SHIFT_HELD[1]) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    events.extend(gated.take_events());
                }
                assert_eq!(events, SHIFT_HELD[1..], "held input from before the portal lens is released");
            };
            tokio::select! {
                () = following => {}
                () = released => {}
            }
        }

        #[tokio::test]
        async fn following_without_a_privacy_gate_returns_at_once() {
            let exec = DesktopCommandExecutor::new(
                ExecutorConfig {
                    dry_run: true,
                    display: test_display(),
                    force_backend: None,
                    ghost: None,
                    privacy: None,
                },
                Arc::new(crate::overlay::OverlayState::new()),
            )
            .unwrap();
            tokio::time::timeout(Duration::from_secs(1), exec.follow_lens()).await.unwrap();
        }

        #[tokio::test]
        async fn inspect_reports_the_lens_frame_instead_of_the_display() {
            let (gated, slot) = lensed(false);
            let os = std::env::consts::OS;
            assert_eq!(gated.line("inspect").await.output, Some(format!("display=1000x800 os={os} lens=active")));
            slot.clear();
            assert_eq!(gated.line("inspect").await.output, Some(format!("display=1920x1080 os={os}")));
            assert!(gated.line("click 200,100").await.ok);
            assert_eq!(moves(&gated.take_events()), [(300, 150)], "a cleared lens addresses the display again");
        }

        #[tokio::test]
        async fn inspect_reports_lens_geometry_and_omits_denied_window_and_display_metadata() {
            let mut policy = PrivacyPolicy::default();
            policy.app_rules.push(AppRule {
                enabled: true,
                id: "secret-bank".into(),
                label: "SecretBankRuleLabel".into(),
                mode: RuleMode::Deny,
                matcher: AppMatch { app_id: Some("org.example.SecretBank".into()), ..AppMatch::default() },
                scope: RuleScope::Persistent,
            });
            let display = crate::DisplayInfo { name: "Secret-Display-Monitor-999".into(), ..test_display() };
            let gated = Gated::build(policy, false, move |mut config, overlay, factory| {
                config.display = display;
                DesktopCommandExecutor::new_with_driver_factory(config, overlay, factory, CoordMode::X11I16)
            });
            let denied = WindowInfo {
                id: WindowId(99),
                app_id: Some("org.example.SecretBank".into()),
                wm_class: Some("SecretBankClass".into()),
                title: Some("Private Bank Account 4242".into()),
                bounds: WindowRect::new(0, 0, 1920, 1080),
                z_index: 2,
                is_visible: true,
                is_focused: true,
                ..WindowInfo::default()
            };
            gated.show(vec![editor(), denied]);
            let slot = gated.exec.lens().unwrap();
            let os = std::env::consts::OS;
            let forbidden = [
                "Secret-Display-Monitor-999",
                "org.example.SecretBank",
                "SecretBankClass",
                "Private Bank Account 4242",
                "SecretBankRuleLabel",
                "org.example.Editor",
            ];
            let check = |output: Option<String>, expected: String| {
                let text = output.expect("inspect returned output");
                assert_eq!(text, expected);
                for secret in forbidden {
                    assert!(!text.contains(secret), "inspect leaked {secret:?}: {text:?}");
                }
            };
            check(gated.line("inspect").await.output, format!("display=1920x1080 os={os}"));
            slot.show(EDITOR_ID, editor().bounds, frame(1000, 800)).unwrap();
            check(gated.line("inspect").await.output, format!("display=1000x800 os={os} lens=active"));
            slot.reshape(WindowRect::new(200, 120, 320, 240), frame(640, 480)).unwrap();
            check(gated.line("inspect").await.output, format!("display=640x480 os={os} lens=active"));
            slot.pause(LensPause::Hidden).unwrap();
            check(gated.line("inspect").await.output, format!("display=none os={os} lens=paused"));
            slot.show_portal_window(frame(800, 600)).unwrap();
            check(gated.line("inspect").await.output, format!("display=800x600 os={os} lens=watch_only"));
        }

        #[tokio::test]
        async fn a_lens_that_changes_after_a_command_was_mapped_refuses_the_rest_of_it() {
            let drag = drag(Some((10.0, 10.0)), (400.0, 300.0));
            for change in [
                |slot: &LensSlot| {
                    drop(slot.reshape(WindowRect::new(160, 100, 500, 400), PictureSize { width: 1000, height: 800 }))
                },
                |slot: &LensSlot| slot.clear(),
                |slot: &LensSlot| drop(slot.pause(LensPause::Hidden)),
            ] {
                let (gated, slot) = lensed(false);
                let changing = Arc::clone(&slot);
                gated.after_event(1, move || change(&changing));
                let result = gated.run(&drag).await;
                assert!(!result.ok, "{result:?}");
                let events = gated.take_events();
                assert_eq!(moves(&events), [(155, 105)]);
                assert!(!pressed(&events), "{events:?}");
            }

            let (gated, slot) = lensed(false);
            slot.clear();
            let showing = Arc::clone(&slot);
            gated.after_event(1, move || {
                drop(showing.show(EDITOR_ID, editor().bounds, PictureSize { width: 500, height: 400 }))
            });
            refused(&gated.run(&drag).await, "window_tracking_unavailable");
            assert!(!pressed(&gated.take_events()));
        }

        #[tokio::test]
        async fn a_dry_run_maps_and_checks_lens_coordinates_without_a_driver() {
            let (gated, _slot) = lensed(true);
            assert_eq!(gated.line("click 200,100").await.output.as_deref(), Some("dry-run"));
            refused(&gated.line("click 1001,10").await, "outside_geofence");
            assert!(!gated.driver_built.load(Ordering::SeqCst));
        }

        #[tokio::test]
        async fn clearing_or_switching_a_lens_releases_held_input() {
            let (gated, slot) = lensed(false);
            gated.hold_shift().await;
            assert_eq!(gated.take_events(), SHIFT_HELD[..1]);
            slot.clear();
            let following = async {
                gated.exec.follow_lens().await;
                unreachable!("the lens outlives the session");
            };
            let released = async {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut events = Vec::new();
                while Instant::now() < deadline && !events.contains(&SHIFT_HELD[1]) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    events.extend(gated.take_events());
                }
                assert_eq!(events, SHIFT_HELD[1..], "exiting App Lens releases held input before full desktop resumes");
            };
            tokio::select! {
                () = following => {}
                () = released => {}
            }

            // Switching onto a lens from full desktop also releases held input.
            let (gated, slot) = lensed(false);
            slot.clear();
            gated.hold_shift().await;
            assert_eq!(gated.take_events(), SHIFT_HELD[..1]);
            slot.switch_to(EDITOR_ID, editor().bounds, frame(1000, 800)).unwrap();
            let following = async {
                gated.exec.follow_lens().await;
                unreachable!("the lens outlives the session");
            };
            let released = async {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut events = Vec::new();
                while Instant::now() < deadline && !events.contains(&SHIFT_HELD[1]) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                    events.extend(gated.take_events());
                }
                assert_eq!(events, SHIFT_HELD[1..], "live switching into App Lens releases held input");
            };
            tokio::select! {
                () = following => {}
                () = released => {}
            }
        }

        #[tokio::test]
        async fn input_during_lens_exit_or_switch_gap_never_runs_with_held_input() {
            // Do NOT spawn `follow_lens`: simulate a remote command arriving immediately after
            // `slot.clear()` before any async watcher could run.
            let (gated, slot) = lensed(false);
            gated.hold_shift().await;
            assert_eq!(gated.take_events(), SHIFT_HELD[..1]);

            slot.clear();
            let res = gated.line("type a").await;
            assert!(res.ok, "full-desktop command after clear failed: {:?}", res.error);
            let events = gated.take_events();
            assert_eq!(
                events,
                vec![SHIFT_HELD[1].clone(), DriverEvent::Text("a".into())],
                "held Shift must be released before full-desktop typing runs"
            );
            assert!(!slot.release_pending());

            // Same guarantee when switching live from full desktop into an App Lens (with a
            // periodic window refresher like a real session's WindowRefresh so `await_windows`
            // sees a post-release snapshot after held input is released).
            gated.hold_shift().await;
            assert_eq!(gated.take_events(), SHIFT_HELD[..1]);
            slot.switch_to(EDITOR_ID, editor().bounds, frame(1000, 800)).unwrap();
            encode_unmasked(&gated, &slot);
            let refresh_stop = Arc::new(AtomicBool::new(false));
            let refresh_flag = Arc::clone(&refresh_stop);
            let windows = gated.windows.clone();
            let refresher = tokio::spawn(async move {
                while !refresh_flag.load(Ordering::Acquire) {
                    windows.publish_query(WindowQuery {
                        taken_at: Instant::now(),
                        capability: WindowTrackingCapability::Full,
                        windows: vec![focused(editor()), vault()],
                        shown_workspaces: Vec::new(),
                        focus_known: true,
                        popups_known: true,
                    });
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            });
            let res = gated.line("type b").await;
            refresh_stop.store(true, Ordering::Release);
            let _ = refresher.await;
            assert!(res.ok, "lensed command after switch_to failed: {:?}", res.error);
            let events = gated.take_events();
            assert_eq!(
                events,
                vec![SHIFT_HELD[1].clone(), DriverEvent::Text("b".into())],
                "held Shift must be released before switched-lens typing runs"
            );
            assert!(!slot.release_pending());

            // If releasing held input fails during `slot.clear()`, subsequent full-desktop input
            // must be refused fail-closed and `release_pending()` stays true until release works.
            gated.driver.lock().unwrap().cursor = (250, 150);
            assert!(gated.line("hold left").await.ok);
            assert_eq!(
                gated.take_events(),
                [DriverEvent::Button { button: Button::Left, direction: Direction::Press }]
            );
            gated.driver.lock().unwrap().stuck_button = Some(Button::Left);
            slot.clear();
            refused(&gated.line("type c").await, "release_uncertain");
            assert!(slot.release_pending(), "capture must stay curtained while release failed");
            assert!(gated.take_events().is_empty(), "must not emit text while Left button is still stuck");
            gated.driver.lock().unwrap().stuck_button = None;
            assert!(gated.line("release").await.ok);
            assert_eq!(
                gated.take_events(),
                [DriverEvent::Button { button: Button::Left, direction: Direction::Release }]
            );
            assert!(!slot.release_pending(), "successful explicit release lifts the transition curtain");
            assert!(gated.line("type c").await.ok);
            assert_eq!(gated.take_events(), [DriverEvent::Text("c".into())]);

            // If the input worker has already exited after a driver was initialized (e.g., final
            // release failed on worker shutdown), a subsequent lens clear/switch must keep
            // `release_pending()` true (fail-closed curtain) instead of falsely acknowledging it.
            slot.show(EDITOR_ID, editor().bounds, frame(1000, 800)).unwrap();
            if let Some(worker) = &gated.exec.worker {
                worker.shutdown();
            }
            slot.clear();
            assert!(
                slot.release_pending(),
                "undeliverable ReleaseAll after driver initialization must keep transition pending"
            );
        }

        #[tokio::test]
        async fn pre_registration_switch_uncurtains_startup_capture_while_post_registration_failures_stay_fail_closed()
        {
            let windows = WindowSnapshotPublisher::new();
            windows.publish_query(WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: vec![focused(editor()), vault()],
                shown_workspaces: Vec::new(),
                focus_known: true,
                popups_known: true,
            });
            let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
            let provider = Arc::new(PrivacyMaskProvider::new(handle).with_windows(windows.clone()));
            let slot = Arc::clone(provider.lens());

            // Simulate GUI calling `switch_to` after `SessionPrivacy::bind_with_meta` and BEFORE
            // `DesktopCommandExecutor` is constructed during startup.
            slot.switch_to(EDITOR_ID, editor().bounds, frame(1000, 800)).unwrap();
            assert!(!slot.release_pending());

            let driver = Arc::new(Mutex::new(MockDriverState::default()));
            driver.lock().unwrap().track_cursor_on_abs = true;
            let state = Arc::clone(&driver);
            let factory: DriverFactory = Box::new(move |_| {
                Ok((Box::new(MockDriver { state, x11_mode: true }) as Box<dyn InputDriver>, CoordMode::X11I16))
            });
            let exec = DesktopCommandExecutor::new_with_driver_factory(
                ExecutorConfig {
                    dry_run: false,
                    display: test_display(),
                    ghost: None,
                    force_backend: Some(InputBackendKind::Enigo),
                    privacy: Some(InputPrivacy {
                        provider: Arc::clone(&provider),
                        max_snapshot_age: Duration::from_secs(5),
                        settle: Duration::ZERO,
                    }),
                },
                Arc::new(OverlayState::new()),
                factory,
                CoordMode::X11I16,
            )
            .unwrap();

            // Registration must NOT leave startup capture curtained in `release_pending`.
            assert!(!slot.release_pending(), "startup must uncurtain without a second switch or command");

            // Capture directly produces an uncurtained frame on the very first call.
            let display = test_display();
            let width = display.width;
            let frames = vec![[0x20, 0xCC, 0x40, 0xFF].repeat((display.width * display.height) as usize); 4];
            let mut capturer = crate::H264ScreenCapturer::from_rgba_frames(display, frames, width, 10).unwrap();
            capturer.set_privacy(Arc::clone(&provider));
            capturer.set_lens(Arc::clone(&slot));
            let refresh_stop = Arc::new(AtomicBool::new(false));
            let refresh_flag = Arc::clone(&refresh_stop);
            let win_clone = windows.clone();
            let feeder = std::thread::spawn(move || {
                while !refresh_flag.load(Ordering::Acquire) {
                    win_clone.publish_query(WindowQuery {
                        taken_at: Instant::now(),
                        capability: WindowTrackingCapability::Full,
                        windows: vec![focused(editor()), vault()],
                        shown_workspaces: Vec::new(),
                        focus_known: true,
                        popups_known: true,
                    });
                    std::thread::sleep(Duration::from_millis(5));
                }
            });
            let first = capturer.capture_and_encode().unwrap();
            refresh_stop.store(true, Ordering::Release);
            let _ = feeder.join();
            assert!(first.is_keyframe);
            assert_eq!(provider.health().fail_closed(), None);
            let mask = provider.health().frame_mask().unwrap();
            assert_eq!(mask.lens_revision, slot.load().map(|l| l.revision()));
            assert!(!mask.mask.is_full(), "startup lensed window must be uncurtained on the first frame");
            assert!(!mask.mask.masks(250, 200), "interior of lensed editor must be unmasked on the first frame");

            // Post-registration release failures still fail closed.
            driver.lock().unwrap().cursor = (250, 150);
            assert!(exec.execute("h1", &parse_dsl_line("hold left").unwrap()).await.ok);
            driver.lock().unwrap().stuck_button = Some(Button::Left);
            slot.clear();
            let res = exec.execute("c1", &parse_dsl_line("type a").unwrap()).await;
            refused(&res, "release_uncertain");
            assert!(slot.release_pending(), "failed release must keep capture curtained fail-closed");
            std::thread::spawn(move || drop(exec)).join().unwrap();
        }

        #[test]
        fn only_a_privacy_gate_can_carry_a_lens() {
            let config = ExecutorConfig {
                dry_run: true,
                display: test_display(),
                ghost: None,
                force_backend: Some(InputBackendKind::Enigo),
                privacy: None,
            };
            let factory: DriverFactory = Box::new(|_| Err(PlatformError::Input("unused".into())));
            let exec = DesktopCommandExecutor::new_with_driver_factory(
                config,
                Arc::new(OverlayState::new()),
                factory,
                CoordMode::X11I16,
            )
            .unwrap();
            assert!(exec.lens().is_none());
        }
    }
}
