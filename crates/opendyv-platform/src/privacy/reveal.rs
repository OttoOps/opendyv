use std::borrow::Cow;
use std::sync::{Arc, PoisonError};
use std::time::{Duration, Instant};

use super::{
    AppRule, PolicyEdit, PolicyLock, PolicyOrigin, PolicyRefusal, PrivacyMaskProvider, PrivacyPolicy,
    PrivacyPolicyHandle, PrivacyPolicyState, RegionKind, RegionMask, RuleMode, SensitiveAppPreset, staleness_limit,
};
use crate::display::DisplayInfo;
use crate::window_tracking::{
    WindowId, WindowInfo, WindowRect, WindowSnapshot, WindowTracker, WindowTrackingCapability,
};

/// How long a reveal that ends with its window's focus waits for that window to take focus. The
/// user starts the reveal in the launcher, which holds focus then.
const FOCUS_GRACE: Duration = Duration::from_secs(15);

/// The one mask a reveal lifts. Every other mask over the same pixels stays.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RevealTarget {
    Region(String),
    AppRule(String),
    Preset(SensitiveAppPreset),
}

#[derive(PartialEq)]
enum Mask<'a> {
    Region(&'a RegionMask),
    AppRule(&'a AppRule),
    Preset,
}

impl RevealTarget {
    pub fn lock(&self) -> PolicyLock {
        match self {
            Self::Region(id) => PolicyLock::Region(id.clone()),
            Self::AppRule(id) => PolicyLock::AppRule(id.clone()),
            Self::Preset(preset) => PolicyLock::Preset(*preset),
        }
    }

    /// The mask this names in `policy`, if it hides anything. A spotlight shows its own area, so
    /// there is nothing under it to reveal.
    fn mask<'a>(&self, policy: &'a PrivacyPolicy) -> Option<Mask<'a>> {
        match self {
            Self::Region(id) => policy
                .regions
                .iter()
                .find(|region| region.id == *id && region.enabled && region.kind == RegionKind::Exclude)
                .map(Mask::Region),
            Self::AppRule(id) => policy
                .app_rules
                .iter()
                .find(|rule| rule.id == *id && rule.enabled && rule.mode == RuleMode::Deny)
                .map(Mask::AppRule),
            Self::Preset(preset) => policy.presets.contains(preset).then_some(Mask::Preset),
        }
    }

    pub(super) fn masks_in(&self, policy: &PrivacyPolicy) -> bool {
        self.mask(policy).is_some()
    }

    /// Whether `next` still holds the mask exactly as `previous` did. An edit to a revealed mask
    /// ends its reveal, so a moved zone or a changed rule never starts out lifted.
    pub(super) fn unchanged(&self, previous: &PrivacyPolicy, next: &PrivacyPolicy) -> bool {
        self.mask(next).is_some_and(|mask| Some(mask) == self.mask(previous))
    }

    fn lift(&self, policy: &mut PrivacyPolicy) {
        match self {
            Self::Region(id) => policy.regions.retain(|region| region.id != *id),
            Self::AppRule(id) => policy.app_rules.retain(|rule| rule.id != *id),
            Self::Preset(preset) => {
                policy.presets.remove(preset);
            }
        }
    }

    /// Whether the mask hides `window`, or part of it. The launcher's own windows never count,
    /// since the user starts a reveal from one.
    fn hides(&self, policy: &PrivacyPolicy, display: &DisplayInfo, window: &WindowInfo) -> bool {
        if window.is_self || !window.is_shown() {
            return false;
        }
        match self.mask(policy) {
            Some(Mask::Region(region)) => {
                WindowRect::covering(region.rect.on(display)).intersection_area(&window.bounds) > 0
            }
            Some(Mask::AppRule(rule)) => rule.matcher.matches(&window.identity()),
            Some(Mask::Preset) => {
                let prompts = *self == Self::Preset(SensitiveAppPreset::AuthPrompts);
                matches!(self, Self::Preset(preset) if preset.matches(&window.identity()))
                    || (prompts && window.is_auth_prompt)
            }
            None => false,
        }
    }
}

/// How long a reveal lasts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RevealFor {
    Seconds15,
    Seconds60,
    /// Until the window under the mask that next takes focus loses it.
    WindowFocus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FocusedWindow {
    id: WindowId,
    lifetime: Option<u64>,
    pid: Option<u32>,
}

impl FocusedWindow {
    fn of(window: &WindowInfo) -> Self {
        Self { id: window.id, lifetime: window.lifetime, pid: window.pid }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Until {
    Deadline(Instant),
    Focus(Instant),
    FocusLoss(FocusedWindow),
}

/// A mask the user lifted for a while. The policy keeps the mask; capture and the input gate leave
/// it out for as long as the reveal holds at the moment they read it, so the mask is back on the
/// next read after the reveal ends whether or not anything has run since.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reveal {
    target: RevealTarget,
    until: Until,
}

impl Reveal {
    pub fn new(target: RevealTarget, span: RevealFor, now: Instant) -> Self {
        let until = match span {
            RevealFor::Seconds15 => Until::Deadline(now + Duration::from_secs(15)),
            RevealFor::Seconds60 => Until::Deadline(now + Duration::from_secs(60)),
            RevealFor::WindowFocus => Until::Focus(now + FOCUS_GRACE),
        };
        Self { target, until }
    }

    pub fn target(&self) -> &RevealTarget {
        &self.target
    }

    fn follows_focus(&self) -> bool {
        !matches!(self.until, Until::Deadline(_))
    }

    pub(super) fn lapsed(&self, now: Instant) -> bool {
        matches!(self.until, Until::Deadline(at) | Until::Focus(at) if now >= at)
    }

    fn holds(&self, policy: &PrivacyPolicy, reading: &Reading<'_>) -> bool {
        if self.lapsed(reading.now) {
            return false;
        }
        match self.until {
            Until::Deadline(_) => true,
            Until::Focus(_) => reading.focused().is_some(),
            Until::FocusLoss(held) => reading.focused().flatten().is_some_and(|window| {
                FocusedWindow::of(window) == held && self.target.hides(policy, reading.display, window)
            }),
        }
    }

    /// What is left of the reveal once the tracker has read `reading`, or `None` when it ended.
    fn follow(self, policy: &PrivacyPolicy, reading: &Reading<'_>) -> Option<Self> {
        if !self.follows_focus() {
            return Some(self);
        }
        if !self.holds(policy, reading) {
            return None;
        }
        let taken = reading.focused().flatten().filter(|window| self.target.hides(policy, reading.display, window));
        let until = taken.map_or(self.until, |window| Until::FocusLoss(FocusedWindow::of(window)));
        Some(Self { until, ..self })
    }
}

struct Reading<'a> {
    display: &'a DisplayInfo,
    windows: Option<&'a WindowSnapshot>,
    now: Instant,
    limit: Duration,
}

impl<'a> Reading<'a> {
    /// The window with focus, if any, or `None` when the tracker cannot say or is stale.
    fn focused(&self) -> Option<Option<&'a WindowInfo>> {
        let windows = self.windows.filter(|windows| windows.check_fresh(self.now, self.limit).is_ok())?;
        windows.focused().ok()
    }
}

/// The policy to enforce at one moment: the published one without the masks revealed then.
pub(crate) struct Enforced<'a> {
    pub(crate) policy: Cow<'a, PrivacyPolicy>,
    pub(crate) revealed: Vec<&'a RevealTarget>,
}

impl PrivacyPolicyState {
    /// `latest` is the state published once `windows` was read. The tracker ends reveals before it
    /// publishes newer windows, so those windows never bring back a reveal that only `self` holds.
    fn enforced(
        &self,
        latest: &Self,
        display: &DisplayInfo,
        windows: Option<&WindowSnapshot>,
        now: Instant,
        limit: Duration,
    ) -> Enforced<'_> {
        self.enforced_where(|reveal| {
            let reading = Reading { display, windows, now, limit };
            reveal.holds(&self.policy, &reading) && latest.reveals(&reveal.target, &reading)
        })
    }

    fn enforced_where(&self, holds: impl Fn(&Reveal) -> bool) -> Enforced<'_> {
        let revealed: Vec<&RevealTarget> =
            self.layers.reveals.iter().filter(|reveal| holds(reveal)).map(|reveal| &reveal.target).collect();
        let mut policy = Cow::Borrowed(&self.policy);
        for target in &revealed {
            target.lift(policy.to_mut());
        }
        Enforced { policy, revealed }
    }

    fn reveals(&self, target: &RevealTarget, reading: &Reading<'_>) -> bool {
        self.layers.reveals.iter().any(|reveal| reveal.target == *target && reveal.holds(&self.policy, reading))
    }

    /// Whether a reveal waits on window focus, so a tracker has to keep publishing.
    pub(crate) fn follows_focus(&self) -> bool {
        self.layers.reveals.iter().any(Reveal::follows_focus)
    }
}

impl PrivacyPolicyHandle {
    fn follow_focus(&self, reading: &Reading<'_>) {
        let _writer = self.inner.writer.lock().unwrap_or_else(PoisonError::into_inner);
        let current = self.load();
        let mut layers = current.layers.clone();
        layers.reveals.retain_mut(|reveal| match reveal.clone().follow(&current.policy, reading) {
            Some(next) => {
                *reveal = next;
                true
            }
            None => false,
        });
        if layers == current.layers {
            return;
        }
        let ended = layers.reveals.len() < current.layers.reveals.len();
        if let Ok(next) = current.succeed(layers) {
            self.inner.current.store(next.into());
            if ended {
                self.health().raise_protect_epoch();
            }
        }
    }
}

/// A reveal that holds now, and how long it has left unless it ends with its window's focus.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveReveal {
    pub target: RevealTarget,
    pub left: Option<Duration>,
}

impl PrivacyMaskProvider {
    /// Lifts one mask for a while in this session. A reveal that ends with focus needs a tracker
    /// that reports it, and is refused without one.
    pub fn reveal(&self, target: RevealTarget, span: RevealFor) -> Result<u64, PolicyRefusal> {
        if self.policy().load().is_locked(&target.lock()) {
            return Err(PolicyRefusal::Locked(target.lock()));
        }
        if span == RevealFor::WindowFocus && !self.tracks_focus() {
            return Err(PolicyRefusal::FocusUntracked);
        }
        let mut followed = self.followed.lock().unwrap_or_else(PoisonError::into_inner);
        if !self.policy().load().follows_focus() {
            *followed = (span == RevealFor::WindowFocus).then(Instant::now);
        }
        let reveal = Reveal::new(target, span, Instant::now());
        self.policy().update(PolicyEdit::Reveal(reveal), PolicyOrigin::Session)
    }

    /// Whether this session can tell when a window loses focus, by its last window reading.
    pub fn tracks_focus(&self) -> bool {
        self.windows().is_some_and(|windows| {
            let latest = windows.load();
            *latest.capability() == WindowTrackingCapability::Full && latest.focused().is_ok()
        })
    }

    pub(crate) fn enforced<'a>(
        &self,
        state: &'a PrivacyPolicyState,
        display: &DisplayInfo,
        now: Instant,
        limit: Duration,
    ) -> Enforced<'a> {
        let windows = self.windows().filter(|_| state.follows_focus()).map(|windows| windows.load());
        self.enforced_on(state, display, windows.as_deref(), now, limit)
    }

    /// The policy to enforce on pixels captured while `bracket` was read. A reveal that follows
    /// focus has to hold in every reading of the bracket, so a window that took focus before the
    /// capture and after the newest reading the tracker had then stays masked.
    pub(crate) fn enforced_over<'a>(
        &self,
        state: &'a PrivacyPolicyState,
        display: &DisplayInfo,
        bracket: &[Arc<WindowSnapshot>],
        now: Instant,
        limit: Duration,
    ) -> Enforced<'a> {
        let now_held = self.enforced(state, display, now, limit).revealed;
        state.enforced_where(|reveal| {
            now_held.contains(&&reveal.target)
                && (!reveal.follows_focus()
                    || (!bracket.is_empty()
                        && bracket.iter().all(|windows| {
                            let at = Reading { display, windows: Some(windows), now: windows.taken_at(), limit };
                            reveal.holds(&state.policy, &at)
                        })))
        })
    }

    /// The policy to enforce on `windows`, which the caller read after `state`.
    pub(crate) fn enforced_on<'a>(
        &self,
        state: &'a PrivacyPolicyState,
        display: &DisplayInfo,
        windows: Option<&WindowSnapshot>,
        now: Instant,
        limit: Duration,
    ) -> Enforced<'a> {
        state.enforced(&self.policy().load(), display, windows, now, limit)
    }

    /// The reveals capture and the input gate honour now.
    pub fn reveals(&self, display: &DisplayInfo, fps: u32) -> Vec<ActiveReveal> {
        let state = self.policy().load();
        let now = Instant::now();
        let held = self.enforced(&state, display, now, staleness_limit(fps)).revealed;
        let left = |until| match until {
            Until::Deadline(at) => Some(at.saturating_duration_since(now)),
            Until::Focus(_) | Until::FocusLoss(_) => None,
        };
        let reveals = state.layers.reveals.iter().filter(|reveal| held.contains(&&reveal.target));
        reveals.map(|reveal| ActiveReveal { target: reveal.target.clone(), left: left(reveal.until) }).collect()
    }

    /// Reads the windows again and ends every reveal whose window lost focus.
    pub fn track_windows(&self, tracker: &dyn WindowTracker, display: &DisplayInfo, fps: u32) {
        let Some(publisher) = self.windows() else { return };
        let limit = staleness_limit(fps);
        let windows = publisher.refresh_after(tracker, |taken_at| self.end_after_gap(taken_at, display, limit));
        self.follow_focus(&windows, display, limit);
        if !windows.is_failed() {
            self.mark_desktop_resume_windows_settled(windows.taken_at());
        }
    }

    /// Ends every reveal that follows focus when the tracker read nothing for more than `limit`
    /// before `taken_at`, because focus may have left and come back meanwhile. This runs before the
    /// new reading is published, so no reader pairs it with a reveal from before the gap.
    fn end_after_gap(&self, taken_at: Instant, display: &DisplayInfo, limit: Duration) {
        let followed = self.followed.lock().unwrap_or_else(PoisonError::into_inner);
        if followed.is_some_and(|last| taken_at.saturating_duration_since(last) > limit) {
            self.policy().follow_focus(&Reading { display, windows: None, now: Instant::now(), limit });
        }
    }

    /// Ends the reveals `windows` ends.
    pub(crate) fn follow_focus(&self, windows: &WindowSnapshot, display: &DisplayInfo, limit: Duration) {
        let mut followed = self.followed.lock().unwrap_or_else(PoisonError::into_inner);
        if self.policy().load().follows_focus() {
            self.policy().follow_focus(&Reading { display, windows: Some(windows), now: Instant::now(), limit });
        }
        *followed = self.policy().load().follows_focus().then(|| windows.taken_at());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::{AppMatch, NormalizedRect, PolicyError, PrivacyProfile, RuleScope};
    use crate::window_tracking::{WindowQuery, WindowSnapshotPublisher};

    type Fault<'a> = (&'a str, &'a dyn Fn(&Session));

    const LIMIT: Duration = Duration::from_millis(500);
    const VAULT: &str = "org.example.Vault";

    fn display() -> DisplayInfo {
        DisplayInfo {
            id: 1,
            name: "DP-1".into(),
            x: 100,
            y: 0,
            width: 1000,
            height: 500,
            scale_factor: 1.0,
            is_primary: true,
        }
    }

    fn zone(id: &str, kind: RegionKind) -> RegionMask {
        RegionMask {
            id: id.into(),
            label: String::new(),
            kind,
            display: None,
            rect: NormalizedRect::new(0.0, 0.0, 0.5, 1.0).unwrap(),
            enabled: true,
            scope: RuleScope::Persistent,
        }
    }

    fn rule(id: &str, mode: RuleMode, app: &str) -> AppRule {
        AppRule {
            id: id.into(),
            label: String::new(),
            mode,
            enabled: true,
            matcher: AppMatch { app_id: Some(app.into()), ..AppMatch::default() },
            scope: RuleScope::Persistent,
        }
    }

    fn policy() -> PrivacyPolicy {
        PrivacyPolicy {
            regions: vec![
                zone("chat", RegionKind::Exclude),
                zone("over", RegionKind::Exclude),
                RegionMask { enabled: false, ..zone("off", RegionKind::Exclude) },
                zone("light", RegionKind::Spotlight),
            ],
            app_rules: vec![
                rule("vault", RuleMode::Deny, VAULT),
                rule("editor", RuleMode::Allow, "org.example.Editor"),
                AppRule { enabled: false, ..rule("idle", RuleMode::Deny, "org.example.Idle") },
            ],
            presets: [SensitiveAppPreset::PasswordManagers, SensitiveAppPreset::AuthPrompts].into(),
            ..PrivacyPolicy::default()
        }
    }

    fn handle() -> PrivacyPolicyHandle {
        PrivacyPolicyHandle::new(PrivacyProfile::Default, policy()).unwrap()
    }

    fn chat() -> RevealTarget {
        RevealTarget::Region("chat".into())
    }

    fn vault() -> RevealTarget {
        RevealTarget::AppRule("vault".into())
    }

    fn targets() -> [RevealTarget; 3] {
        [chat(), vault(), RevealTarget::Preset(SensitiveAppPreset::PasswordManagers)]
    }

    fn held(handle: &PrivacyPolicyHandle, now: Instant) -> Vec<RevealTarget> {
        let state = handle.load();
        state.enforced(&state, &display(), None, now, LIMIT).revealed.into_iter().cloned().collect()
    }

    fn window(id: u64, app: &str, x: i32) -> WindowInfo {
        WindowInfo {
            id: WindowId(id),
            lifetime: Some(1),
            pid: Some(id as u32),
            app_id: Some(app.into()),
            bounds: WindowRect::new(x, 0, 200, 200),
            z_index: id as u32,
            is_visible: true,
            ..WindowInfo::default()
        }
    }

    struct Shown(WindowQuery);

    impl WindowTracker for Shown {
        fn capability(&self) -> WindowTrackingCapability {
            self.0.capability.clone()
        }

        fn query(&self) -> Result<WindowQuery, String> {
            Ok(self.0.clone())
        }
    }

    /// A session whose tracker reads what the test shows it, on a clock the test moves.
    struct Session {
        provider: PrivacyMaskProvider,
        windows: WindowSnapshotPublisher,
    }

    impl Session {
        fn new() -> Self {
            let windows = WindowSnapshotPublisher::new();
            let session = Self { provider: PrivacyMaskProvider::new(handle()).with_windows(windows.clone()), windows };
            session.read(LIMIT * 2, None, &[]);
            session
        }

        fn read(&self, age: Duration, focus: Option<u64>, windows: &[WindowInfo]) {
            let windows = windows
                .iter()
                .map(|window| WindowInfo { is_focused: focus == Some(window.id.0), ..window.clone() })
                .collect();
            self.read_query(WindowQuery {
                taken_at: Instant::now() - age,
                capability: WindowTrackingCapability::Full,
                windows,
                focus_known: true,
                popups_known: true,
                shown_workspaces: Vec::new(),
            });
        }

        fn read_query(&self, query: WindowQuery) {
            self.publish(query);
            self.provider.follow_focus(&self.windows.load(), &display(), LIMIT);
        }

        /// What readers see once the tracker published `query` and before it ends any reveal.
        fn publish(&self, query: WindowQuery) {
            self.windows
                .refresh_after(&Shown(query), |taken_at| self.provider.end_after_gap(taken_at, &display(), LIMIT));
        }

        fn shows(&self, target: &RevealTarget) -> bool {
            let state = self.provider.policy().load();
            self.provider.enforced(&state, &display(), Instant::now(), LIMIT).revealed.contains(&target)
        }

        fn follows(&self) -> bool {
            self.provider.policy().load().follows_focus()
        }
    }

    #[test]
    fn a_timed_reveal_lifts_one_mask_and_lapses_on_time_without_another_edit() {
        for target in targets() {
            for (span, seconds) in [(RevealFor::Seconds15, 15), (RevealFor::Seconds60, 60)] {
                let handle = handle();
                let now = Instant::now();
                let reveal = Reveal::new(target.clone(), span, now);
                handle.update(PolicyEdit::Reveal(reveal), PolicyOrigin::Session).unwrap();
                let state = handle.load();
                assert_eq!(*state.policy(), policy(), "readers that know of no reveal still see the mask");
                assert_eq!(*state.persistent_policy(), policy(), "a reveal is never saved");

                let deadline = now + Duration::from_secs(seconds);
                let just_before = state.enforced(&state, &display(), None, deadline - Duration::from_millis(1), LIMIT);
                assert!(!target.masks_in(&just_before.policy), "{target:?}");
                let others = targets().into_iter().chain([
                    RevealTarget::Region("over".into()),
                    RevealTarget::Preset(SensitiveAppPreset::AuthPrompts),
                ]);
                for other in others.filter(|other| *other != target) {
                    assert!(other.masks_in(&just_before.policy), "{other:?} stays while {target:?} is revealed");
                }
                let after = state.enforced(&state, &display(), None, deadline, LIMIT);
                assert!(after.revealed.is_empty() && *after.policy == policy(), "{target:?}");
            }
        }
    }

    #[test]
    fn a_reveal_needs_a_mask_that_hides_something() {
        let handle = handle();
        let before = handle.load();
        for target in [
            RevealTarget::Region("light".into()),
            RevealTarget::Region("off".into()),
            RevealTarget::Region("gone".into()),
            RevealTarget::AppRule("editor".into()),
            RevealTarget::AppRule("idle".into()),
            RevealTarget::Preset(SensitiveAppPreset::Terminals),
        ] {
            let reveal = Reveal::new(target.clone(), RevealFor::Seconds15, Instant::now());
            assert_eq!(
                handle.update(PolicyEdit::Reveal(reveal), PolicyOrigin::Session),
                Err(PolicyRefusal::Invalid(PolicyError::NothingToReveal)),
                "{target:?}"
            );
        }
        assert_eq!(handle.load(), before);
    }

    #[test]
    fn a_mask_from_a_launch_flag_is_never_revealed() {
        let handle = PrivacyPolicyHandle::default();
        let session = RuleScope::Session;
        for edit in [
            PolicyEdit::AddRegion(RegionMask { scope: session, ..zone("chat", RegionKind::Exclude) }),
            PolicyEdit::AddAppRule(AppRule { scope: session, ..rule("vault", RuleMode::Deny, VAULT) }),
            PolicyEdit::AddPreset(SensitiveAppPreset::PasswordManagers),
        ] {
            handle.update(edit, PolicyOrigin::Cli).unwrap();
        }
        let windows = WindowSnapshotPublisher::new();
        let provider = PrivacyMaskProvider::new(handle.clone()).with_windows(windows);
        let before = handle.load();
        for target in targets() {
            for span in [RevealFor::Seconds15, RevealFor::Seconds60, RevealFor::WindowFocus] {
                assert_eq!(provider.reveal(target.clone(), span), Err(PolicyRefusal::Locked(target.lock())));
            }
        }
        assert_eq!(handle.load(), before);
    }

    #[test]
    fn a_launch_flag_for_a_revealed_mask_ends_its_reveal() {
        let handle = handle();
        let preset = RevealTarget::Preset(SensitiveAppPreset::PasswordManagers);
        let reveal = Reveal::new(preset.clone(), RevealFor::Seconds60, Instant::now());
        handle.update(PolicyEdit::Reveal(reveal), PolicyOrigin::Session).unwrap();
        handle.update(PolicyEdit::AddPreset(SensitiveAppPreset::PasswordManagers), PolicyOrigin::Cli).unwrap();
        assert!(handle.load().is_locked(&preset.lock()));
        assert!(held(&handle, Instant::now()).is_empty());
    }

    #[test]
    fn the_agent_and_launch_flags_cannot_reveal() {
        let handle = handle();
        for origin in [PolicyOrigin::Mcp, PolicyOrigin::Cli] {
            let reveal = Reveal::new(chat(), RevealFor::Seconds15, Instant::now());
            assert_eq!(
                handle.update(PolicyEdit::Reveal(reveal), origin),
                Err(PolicyRefusal::RestrictOnly(origin)),
                "{origin}"
            );
        }
    }

    #[test]
    fn the_curtain_a_profile_switch_and_an_edit_to_the_mask_end_its_reveal() {
        let moved =
            RegionMask { rect: NormalizedRect::new(0.5, 0.0, 0.5, 1.0).unwrap(), ..zone("chat", RegionKind::Exclude) };
        let ending = [
            vec![(PolicyEdit::SetCurtain(true), PolicyOrigin::Session)],
            vec![
                (PolicyEdit::SetCurtain(true), PolicyOrigin::Session),
                (PolicyEdit::SetCurtain(false), PolicyOrigin::Session),
            ],
            vec![(PolicyEdit::SwitchProfile(PrivacyProfile::Strict, Box::new(policy())), PolicyOrigin::Profile)],
            vec![(PolicyEdit::UpdateRegion(moved), PolicyOrigin::Profile)],
            vec![
                (PolicyEdit::RemoveRegion("chat".into()), PolicyOrigin::Profile),
                (PolicyEdit::AddRegion(zone("chat", RegionKind::Exclude)), PolicyOrigin::Profile),
            ],
            vec![(PolicyEdit::EndReveal(chat()), PolicyOrigin::Session)],
        ];
        for edits in ending {
            let handle = handle();
            let reveal = Reveal::new(chat(), RevealFor::Seconds60, Instant::now());
            handle.update(PolicyEdit::Reveal(reveal), PolicyOrigin::Session).unwrap();
            assert_eq!(held(&handle, Instant::now()), [chat()]);
            let epoch = handle.health().protect_epoch();
            for (edit, origin) in &edits {
                handle.update(edit.clone(), *origin).unwrap();
            }
            assert!(held(&handle, Instant::now()).is_empty(), "{edits:?}");
            assert!(handle.health().protect_epoch() > epoch, "{edits:?} forces an IDR");
        }

        let handle = handle();
        let reveal = Reveal::new(chat(), RevealFor::Seconds60, Instant::now());
        handle.update(PolicyEdit::Reveal(reveal), PolicyOrigin::Session).unwrap();
        let other = RegionMask { enabled: false, ..zone("over", RegionKind::Exclude) };
        handle.update(PolicyEdit::UpdateRegion(other), PolicyOrigin::Profile).unwrap();
        assert_eq!(held(&handle, Instant::now()), [chat()], "an edit to another mask leaves the reveal alone");
    }

    #[test]
    fn revealing_again_replaces_the_span() {
        let handle = handle();
        let now = Instant::now();
        for span in [RevealFor::Seconds60, RevealFor::Seconds15] {
            handle.update(PolicyEdit::Reveal(Reveal::new(chat(), span, now)), PolicyOrigin::Session).unwrap();
        }
        assert_eq!(held(&handle, now), [chat()]);
        assert!(held(&handle, now + Duration::from_secs(15)).is_empty());
    }

    #[test]
    fn a_focus_reveal_waits_for_its_window_and_ends_when_focus_leaves_it() {
        let windows =
            [window(1, VAULT, 100), window(2, VAULT, 800), WindowInfo { is_self: true, ..window(3, "opendyv", 100) }];
        for target in [chat(), vault()] {
            let session = Session::new();
            session.provider.reveal(target.clone(), RevealFor::WindowFocus).unwrap();
            assert!(session.provider.needs_windows(Instant::now()));
            assert!(!session.shows(&target), "nothing shows before the tracker reports focus");
            for focus in [Some(3), None, Some(3), Some(1), Some(1)] {
                session.read(Duration::ZERO, focus, &windows);
                assert!(session.shows(&target), "{target:?} with focus on {focus:?}");
            }
            let epoch = session.provider.health().protect_epoch();
            session.read(Duration::ZERO, Some(2), &windows);
            assert!(!session.shows(&target), "another window of the same app has focus");
            assert!(session.provider.health().protect_epoch() > epoch);
            session.read(Duration::ZERO, Some(1), &windows);
            assert!(!session.shows(&target) && !session.follows(), "focus coming back starts nothing");
        }
    }

    #[test]
    fn a_reader_masks_on_focus_loss_before_the_tracker_thread_ends_the_reveal() {
        let session = Session::new();
        session.provider.reveal(vault(), RevealFor::WindowFocus).unwrap();
        let windows = [window(1, VAULT, 100), window(2, "org.example.Editor", 800)];
        session.read(Duration::ZERO, Some(1), &windows);
        assert!(session.shows(&vault()));
        let query = WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: vec![windows[0].clone(), WindowInfo { is_focused: true, ..windows[1].clone() }],
            focus_known: true,
            popups_known: true,
            shown_workspaces: Vec::new(),
        };
        session.windows.publish_query(query);
        assert!(session.follows() && !session.shows(&vault()));
    }

    #[test]
    fn a_focus_reveal_whose_window_never_takes_focus_lapses() {
        let handle = handle();
        let now = Instant::now();
        let reveal = Reveal::new(vault(), RevealFor::WindowFocus, now);
        handle.update(PolicyEdit::Reveal(reveal), PolicyOrigin::Session).unwrap();
        let state = handle.load();
        let shown = |at: Instant| {
            let query = WindowQuery {
                taken_at: at,
                capability: WindowTrackingCapability::Full,
                windows: vec![window(1, VAULT, 100)],
                focus_known: true,
                popups_known: true,
                shown_workspaces: Vec::new(),
            };
            let windows = WindowSnapshotPublisher::new().publish_query(query);
            !state.enforced(&state, &display(), Some(&windows), at, LIMIT).revealed.is_empty()
        };
        assert!(shown(now + FOCUS_GRACE - Duration::from_millis(1)));
        assert!(!shown(now + FOCUS_GRACE));
    }

    #[test]
    fn a_focus_reveal_ends_when_its_window_leaves_the_zone_or_is_replaced() {
        let shown = window(1, VAULT, 100);
        for next in [
            WindowInfo { bounds: WindowRect::new(700, 0, 200, 200), ..shown.clone() },
            WindowInfo { is_visible: false, ..shown.clone() },
            WindowInfo { lifetime: Some(2), ..shown.clone() },
            WindowInfo { pid: Some(9), ..shown.clone() },
        ] {
            let session = Session::new();
            session.provider.reveal(chat(), RevealFor::WindowFocus).unwrap();
            session.read(Duration::ZERO, Some(1), std::slice::from_ref(&shown));
            assert!(session.shows(&chat()));
            session.read(Duration::ZERO, Some(1), std::slice::from_ref(&next));
            assert!(!session.shows(&chat()) && !session.follows(), "{next:?}");
        }
    }

    #[test]
    fn a_focus_reveal_ends_for_good_when_tracking_fails_goes_stale_or_skips() {
        let windows = [window(1, VAULT, 100)];
        let blind = |capability, focus_known| WindowQuery {
            taken_at: Instant::now(),
            capability,
            windows: vec![WindowInfo { is_focused: focus_known, ..windows[0].clone() }],
            focus_known,
            popups_known: true,
            shown_workspaces: Vec::new(),
        };
        let faults: [Fault<'_>; 5] = [
            ("failed", &|session| {
                let failed = session.windows.publish_failure(Instant::now(), "query failed");
                session.provider.follow_focus(&failed, &display(), LIMIT);
            }),
            ("stale", &|session| session.read(LIMIT * 2, Some(1), &windows)),
            ("focus unknown", &|session| session.read_query(blind(WindowTrackingCapability::Full, false))),
            ("identity only", &|session| session.read_query(blind(WindowTrackingCapability::IdentityOnly, true))),
            ("gap", &|session| {
                *session.provider.followed.lock().unwrap() = Some(Instant::now() - LIMIT * 2);
                session.read(Duration::ZERO, Some(1), &windows);
            }),
        ];
        for (name, fault) in faults {
            let session = Session::new();
            session.provider.reveal(vault(), RevealFor::WindowFocus).unwrap();
            session.read(Duration::ZERO, Some(1), &windows);
            assert!(session.shows(&vault()), "{name}");
            fault(&session);
            assert!(!session.shows(&vault()), "{name}");
            session.read(Duration::ZERO, Some(1), &windows);
            assert!(!session.shows(&vault()), "{name}: a recovered tracker starts nothing");
        }
    }

    #[test]
    fn a_tracker_that_recovers_after_a_gap_ends_the_reveal_before_it_publishes() {
        let session = Session::new();
        session.provider.reveal(vault(), RevealFor::WindowFocus).unwrap();
        session.read(Duration::ZERO, Some(1), &[window(1, VAULT, 100)]);
        *session.provider.followed.lock().unwrap() = Some(Instant::now() - LIMIT * 2);
        session.publish(WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: vec![WindowInfo { is_focused: true, ..window(1, VAULT, 100) }],
            focus_known: true,
            popups_known: true,
            shown_workspaces: Vec::new(),
        });
        assert!(!session.shows(&vault()) && !session.follows());
    }

    #[test]
    fn a_reader_that_loaded_the_policy_before_the_reveal_ended_masks_with_newer_windows() {
        let session = Session::new();
        session.provider.reveal(vault(), RevealFor::WindowFocus).unwrap();
        let windows = [window(1, VAULT, 100), window(2, "org.example.Editor", 800)];
        session.read(Duration::ZERO, Some(1), &windows);
        let earlier = session.provider.policy().load();
        session.read(Duration::ZERO, Some(2), &windows);
        session.read(Duration::ZERO, Some(1), &windows);
        let enforced = session.provider.enforced(&earlier, &display(), Instant::now(), LIMIT);
        assert!(enforced.revealed.is_empty());
    }

    #[test]
    fn a_tracker_that_stalls_before_its_first_reading_after_the_reveal_ends_it() {
        let session = Session::new();
        let windows = [window(1, VAULT, 100)];
        session.read(Duration::ZERO, Some(1), &windows);
        session.provider.reveal(vault(), RevealFor::WindowFocus).unwrap();
        assert!(session.shows(&vault()), "the reading before the reveal is fresh");
        session.publish(WindowQuery {
            taken_at: Instant::now() + LIMIT * 2,
            capability: WindowTrackingCapability::Full,
            windows: vec![WindowInfo { is_focused: true, ..windows[0].clone() }],
            focus_known: true,
            popups_known: true,
            shown_workspaces: Vec::new(),
        });
        assert!(!session.shows(&vault()) && !session.follows());
    }

    #[test]
    fn a_stalled_tracker_masks_before_it_reads_again() {
        let session = Session::new();
        session.provider.reveal(vault(), RevealFor::WindowFocus).unwrap();
        session.read(Duration::ZERO, Some(1), &[window(1, VAULT, 100)]);
        let state = session.provider.policy().load();
        let later = Instant::now() + LIMIT + Duration::from_millis(1);
        assert!(session.provider.enforced(&state, &display(), later, LIMIT).revealed.is_empty());
    }

    #[test]
    fn a_second_focus_reveal_does_not_forgive_a_gap_in_the_first() {
        let session = Session::new();
        let windows = [window(1, VAULT, 100)];
        session.provider.reveal(vault(), RevealFor::WindowFocus).unwrap();
        session.read(Duration::ZERO, Some(1), &windows);
        *session.provider.followed.lock().unwrap() = Some(Instant::now() - LIMIT * 2);
        session.provider.reveal(chat(), RevealFor::WindowFocus).unwrap();
        session.read(Duration::ZERO, Some(1), &windows);
        assert!(!session.shows(&vault()));
    }

    #[test]
    fn a_desktop_that_reports_no_focus_refuses_only_the_focus_reveal() {
        let untracked = PrivacyMaskProvider::new(handle());
        let unread = PrivacyMaskProvider::new(handle()).with_windows(WindowSnapshotPublisher::new());
        let unknown = Session::new();
        unknown.read_query(WindowQuery {
            taken_at: Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: Vec::new(),
            focus_known: false,
            popups_known: true,
            shown_workspaces: Vec::new(),
        });
        for provider in [&untracked, &unread, &unknown.provider] {
            assert!(!provider.tracks_focus());
            assert_eq!(provider.reveal(chat(), RevealFor::WindowFocus), Err(PolicyRefusal::FocusUntracked));
            provider.reveal(chat(), RevealFor::Seconds15).unwrap();
            let [active] = provider.reveals(&display(), 4).try_into().unwrap();
            assert_eq!(active.target, chat());
            assert!(active.left.is_some_and(|left| left > Duration::from_secs(14)));
        }
    }

    #[test]
    fn a_password_prompt_takes_the_focus_an_auth_prompt_reveal_waits_for() {
        let session = Session::new();
        let target = RevealTarget::Preset(SensitiveAppPreset::AuthPrompts);
        session.provider.reveal(target.clone(), RevealFor::WindowFocus).unwrap();
        let prompt = WindowInfo { is_auth_prompt: true, ..window(1, "org.example.Prompt", 100) };
        let windows = [prompt, window(2, "org.example.Editor", 800)];
        session.read(Duration::ZERO, Some(1), &windows);
        assert!(session.shows(&target));
        session.read(Duration::ZERO, Some(2), &windows);
        assert!(!session.shows(&target));
    }
}
