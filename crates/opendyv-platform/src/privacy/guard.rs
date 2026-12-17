use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use super::reveal::Enforced;
use super::{NormalizedRect, PrivacyPolicyHandle, RegionKind, RegionMask, RuleScope};
use crate::display::DisplayInfo;

#[cfg(target_os = "linux")]
mod desktop;

/// How long a guard outlives the window it covered: a frame can reach the capturer some time
/// after the compositor showed it.
pub const GUARD_LINGER: Duration = Duration::from_millis(500);

/// How many ended guards each registry keeps, with their areas, for frames that reach the masker
/// late, such as a PipeWire buffer that capture reuses on a still screen.
const KEPT: usize = 64;

#[derive(Debug, Clone)]
struct Entry {
    id: u64,
    region: RegionMask,
    from: Instant,
    until: Option<Instant>,
    holds_input: bool,
}

impl Entry {
    /// Whether the guard held at any moment from `from` to `now`.
    fn held(&self, from: Instant, now: Instant) -> bool {
        self.from <= now && self.until.is_none_or(|until| until > from)
    }
}

#[derive(Debug, Default)]
struct Guards {
    next: u64,
    entries: Vec<Entry>,
    /// The span from the earliest start to the latest end of the guards dropped from `entries`,
    /// per display. A frame whose pixels date from within it may show what one of them covered,
    /// so it is masked whole.
    pruned: HashMap<String, (Instant, Instant)>,
    /// Where the guards are shared with the other opendyv processes on this desktop, or why they
    /// cannot be. `None` keeps them to this process.
    #[cfg(target_os = "linux")]
    shared: Option<Result<desktop::Shared, &'static str>>,
    /// The private runtime directory the shared guards live under, when the session has one.
    #[cfg(target_os = "linux")]
    runtime: Option<std::path::PathBuf>,
}

/// The guards of the other processes on this desktop, as one registry last read them.
#[derive(Debug, Default)]
struct Seen {
    entries: Vec<Entry>,
    pruned: Vec<(String, Instant, Instant)>,
    /// What some other process guards could not be read, so every display is treated as guarded.
    unreadable: bool,
    /// Files of processes that died long enough ago to remove.
    #[cfg(target_os = "linux")]
    gone: Vec<std::path::PathBuf>,
    /// The spans the guards in `gone` covered, to keep for frames that reach the masker late.
    #[cfg(target_os = "linux")]
    retired: Vec<(String, Instant, Instant)>,
}

impl Guards {
    /// Opens the shared directory again if it could not be opened before, as when it was not
    /// private to the user for a while.
    #[cfg(target_os = "linux")]
    fn reopen(&mut self) {
        if let (Some(Err(_)), Some(runtime)) = (&self.shared, &self.runtime) {
            self.shared = Some(desktop::Shared::open(Some(runtime.clone())));
        }
    }

    fn shareable(&mut self) -> Result<(), &'static str> {
        #[cfg(target_os = "linux")]
        {
            self.reopen();
            if let Some(Err(reason)) = &self.shared {
                return Err(reason);
            }
        }
        Ok(())
    }

    fn publish(&mut self) -> Result<(), &'static str> {
        #[cfg(target_os = "linux")]
        if let Some(Ok(shared)) = &mut self.shared {
            return shared.publish(&self.entries, &self.pruned);
        }
        Ok(())
    }

    /// Reads the other processes' guards. A dead process's file is removed only once the spans of
    /// its guards are in this registry's own published record, so every reader keeps them; and a
    /// record that failed to publish, or whose file is gone, is published again. While a session
    /// with a runtime directory cannot open the shared one, what the others guard is unknown.
    fn others(&mut self, now: Instant) -> Seen {
        #[cfg(target_os = "linux")]
        {
            self.reopen();
            if matches!(self.shared, Some(Err(_))) && self.runtime.is_some() {
                return Seen { unreadable: true, ..Seen::default() };
            }
        }
        #[cfg(target_os = "linux")]
        if let Guards { entries, pruned, shared: Some(Ok(shared)), .. } = self {
            let seen = shared.read(now);
            if !seen.gone.is_empty() || shared.wants_publish() {
                for (display, from, until) in &seen.retired {
                    let span = pruned.entry(display.clone()).or_insert((*from, *until));
                    *span = (span.0.min(*from), span.1.max(*until));
                }
                if shared.publish(entries, pruned).is_ok() {
                    shared.retire(&seen.gone);
                }
            }
            return seen;
        }
        let _ = now;
        Seen::default()
    }
}

fn exclusion(id: String, label: &str, display: &str, rect: NormalizedRect) -> RegionMask {
    RegionMask {
        id,
        label: label.to_owned(),
        kind: RegionKind::Exclude,
        display: Some(display.to_owned()),
        rect,
        enabled: true,
        scope: RuleScope::Session,
    }
}

fn whole_display() -> NormalizedRect {
    NormalizedRect::new(0.0, 0.0, 1.0, 1.0).expect("the whole display")
}

/// The guards one launcher holds. Every policy handle that shares them masks and refuses what
/// any of them guards, so a session started while a guard is up honours it from its first frame.
/// The default registry keeps its guards to the handles of this process; one from `on_desktop`
/// also shares them with every other opendyv process of this user on the machine.
#[derive(Debug, Clone, Default)]
pub struct ScreenGuards(Arc<Mutex<Guards>>);

impl ScreenGuards {
    /// A registry that publishes its guards in the user's private runtime directory and honours
    /// those every other opendyv process publishes there, so a session in another process never
    /// captures or drives what this one draws for the user. Where there is no such directory,
    /// taking a guard fails. Off Linux it is the default registry.
    #[must_use]
    pub fn on_desktop() -> Self {
        #[cfg(target_os = "linux")]
        {
            Self::shared_in(std::env::var_os("XDG_RUNTIME_DIR").map(std::path::PathBuf::from))
        }
        #[cfg(not(target_os = "linux"))]
        {
            Self::default()
        }
    }

    #[cfg(target_os = "linux")]
    fn shared_in(runtime: Option<std::path::PathBuf>) -> Self {
        let runtime = runtime.filter(|dir| dir.is_absolute());
        let shared = Some(desktop::Shared::open(runtime.clone()));
        let guards = Guards { shared, runtime, ..Guards::default() };
        let registry = Self(Arc::new(Mutex::new(guards)));
        if registry.lock().runtime.is_some() {
            let kept = Arc::downgrade(&registry.0);
            let _ = std::thread::Builder::new().name("opendyv-screen-guards".into()).spawn(move || keep(&kept));
        }
        registry
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Guards> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Writes the registry's record again whenever a write failed or its file went missing, until the
/// registry is dropped, so the others never keep reading guards it no longer holds or lose sight
/// of ones it does while it is idle.
#[cfg(target_os = "linux")]
fn keep(registry: &std::sync::Weak<Mutex<Guards>>) {
    loop {
        std::thread::sleep(GUARD_LINGER / 2);
        let Some(registry) = registry.upgrade() else { return };
        let mut guards = registry.lock().unwrap_or_else(PoisonError::into_inner);
        if let Guards { entries, pruned, shared: Some(Ok(shared)), .. } = &mut *guards
            && shared.wants_publish()
        {
            let _ = shared.publish(entries, pruned);
        }
    }
}

/// An area of one display that opendyv itself draws on for the user alone, such as the on-screen
/// mask selector or the border around mask zones. Capture masks it and the input gate refuses it
/// from the moment the guard exists until `GUARD_LINGER` after it is dropped, so it must be taken
/// before anything is drawn there and dropped only once the drawing is off the screen.
#[must_use = "dropping a guard ends it"]
pub struct ScreenGuard {
    guards: ScreenGuards,
    id: u64,
    released: bool,
}

impl ScreenGuard {
    /// Ends the guard as of `shown_until`, the last moment its area may have been on screen.
    pub fn release_at(mut self, shown_until: Instant) {
        self.release(shown_until);
        self.released = true;
    }

    fn release(&self, shown_until: Instant) {
        let mut guards = self.guards.lock();
        if let Some(entry) = guards.entries.iter_mut().find(|entry| entry.id == self.id) {
            entry.until = Some(shown_until + GUARD_LINGER);
            let _ = guards.publish();
        }
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        if !self.released {
            self.release(Instant::now());
        }
    }
}

impl std::fmt::Debug for ScreenGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenGuard").field("id", &self.id).finish()
    }
}

impl PrivacyPolicyHandle {
    /// Makes this handle hold its guards in `guards`, shared with every other handle given them.
    /// Guards it held before are left behind.
    pub fn share_guards(&self, guards: &ScreenGuards) {
        self.inner.guards.store(Arc::new(guards.clone()));
    }

    fn screen_guards(&self) -> ScreenGuards {
        ScreenGuards::clone(&self.inner.guards.load())
    }

    /// Masks `rect` of `display` in capture and refuses input there until the guard ends. The
    /// policy itself is left alone, so nothing is saved and no revision is published, but the next
    /// frame is encoded as a keyframe. Fails, guarding nothing, when the guard cannot reach the
    /// other opendyv processes its registry shares with; nothing may then be drawn there.
    pub fn guard(&self, display: &DisplayInfo, rect: NormalizedRect, label: &str) -> Result<ScreenGuard, &'static str> {
        self.add_guard(display, rect, label, false)
    }

    /// Masks the whole of `display` in capture and refuses every input command there, keyboard
    /// included, until the guard ends: nothing the model sends can reach a window that takes the
    /// user's pointer and keyboard over the display. Fails as `guard` does.
    pub fn guard_display(&self, display: &DisplayInfo, label: &str) -> Result<ScreenGuard, &'static str> {
        self.add_guard(display, whole_display(), label, true)
    }

    fn add_guard(
        &self,
        display: &DisplayInfo,
        rect: NormalizedRect,
        label: &str,
        holds_input: bool,
    ) -> Result<ScreenGuard, &'static str> {
        let shared = self.screen_guards();
        let mut guards = shared.lock();
        guards.shareable()?;
        let now = Instant::now();
        let Guards { entries, pruned, .. } = &mut *guards;
        let ended = |entry: &Entry| entry.until.filter(|&until| until + GUARD_LINGER <= now);
        let mut ends: Vec<Instant> = entries.iter().filter_map(ended).collect();
        if ends.len() > KEPT {
            ends.sort_unstable();
            let oldest_kept = ends[ends.len() - KEPT];
            entries.retain(|entry| match ended(entry) {
                Some(until) if until < oldest_kept => {
                    if let Some(name) = &entry.region.display {
                        let span = pruned.entry(name.clone()).or_insert((entry.from, until));
                        *span = (span.0.min(entry.from), span.1.max(until));
                    }
                    false
                }
                _ => true,
            });
        }
        guards.next += 1;
        let id = guards.next;
        let region = exclusion(format!("screen-guard-{id}"), label, &display.name, rect);
        guards.entries.push(Entry { id, region, from: now, until: None, holds_input });
        if let Err(reason) = guards.publish() {
            guards.entries.pop();
            return Err(reason);
        }
        drop(guards);
        self.health().raise_protect_epoch();
        Ok(ScreenGuard { guards: shared, id, released: false })
    }

    /// The guarded areas of `display` that held at any moment from `from` to `now`, as exclusions.
    pub(crate) fn guards(&self, display: &DisplayInfo, from: Instant, now: Instant) -> Vec<RegionMask> {
        let shared = self.screen_guards();
        let mut guards = shared.lock();
        let seen = guards.others(now);
        if seen.unreadable {
            return vec![exclusion("screen-guard-unknown".into(), "", &display.name, whole_display())];
        }
        let on =
            |entry: &&Entry| entry.held(from, now) && entry.region.display.as_deref() == Some(display.name.as_str());
        let mut held: Vec<_> =
            guards.entries.iter().chain(&seen.entries).filter(on).map(|entry| entry.region.clone()).collect();
        let others = seen.pruned.iter().filter(|(name, ..)| *name == display.name).map(|&(_, start, end)| (start, end));
        let mut pruned = guards.pruned.get(&display.name).copied().into_iter().chain(others);
        if pruned.any(|(start, end)| start <= from && from < end) {
            held.push(exclusion("screen-guard-pruned".into(), "", &display.name, whole_display()));
        }
        held
    }

    /// Whether a guard from `guard_display` holds `display` at `now`.
    pub(crate) fn holds_input(&self, display: &DisplayInfo, now: Instant) -> bool {
        let shared = self.screen_guards();
        let mut guards = shared.lock();
        let seen = guards.others(now);
        seen.unreadable
            || guards.entries.iter().chain(&seen.entries).any(|entry| {
                entry.holds_input
                    && entry.held(now, now)
                    && entry.region.display.as_deref() == Some(display.name.as_str())
            })
    }

    /// Whether any guard holds now, on any display.
    pub fn guarded(&self) -> bool {
        let now = Instant::now();
        let shared = self.screen_guards();
        let mut guards = shared.lock();
        let seen = guards.others(now);
        seen.unreadable || guards.entries.iter().chain(&seen.entries).any(|entry| entry.held(now, now))
    }
}

impl Enforced<'_> {
    /// Adds `guards` to the masks this policy enforces.
    pub(crate) fn with_guards(mut self, guards: &[RegionMask]) -> Self {
        if !guards.is_empty() {
            let policy = Cow::to_mut(&mut self.policy);
            policy.regions.extend(guards.iter().cloned());
        }
        self
    }
}

/// What the on-screen border outlines for the user.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Outline {
    Exclude(NormalizedRect),
    Spotlight(NormalizedRect),
    /// The curtain hides the whole display.
    Curtain,
}

impl super::PrivacyPolicyState {
    /// The masks to outline on `display` at `now`: every enabled zone there that no reveal lifts,
    /// or the whole display while the curtain is up.
    pub fn outlines(&self, display: &DisplayInfo, now: Instant) -> Vec<Outline> {
        if self.curtain_active() {
            return vec![Outline::Curtain];
        }
        let revealed = |region: &RegionMask| {
            self.layers
                .reveals
                .iter()
                .any(|reveal| *reveal.target() == super::RevealTarget::Region(region.id.clone()) && !reveal.lapsed(now))
        };
        self.policy()
            .regions
            .iter()
            .filter(|region| region.applies_to(display, now) && !revealed(region))
            .map(|region| match region.kind {
                RegionKind::Exclude => Outline::Exclude(region.rect),
                RegionKind::Spotlight => Outline::Spotlight(region.rect),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::{PrivacyPolicy, PrivacyProfile};

    fn display(name: &str) -> DisplayInfo {
        DisplayInfo {
            id: 1,
            name: name.into(),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            scale_factor: 1.0,
            is_primary: true,
        }
    }

    fn whole() -> NormalizedRect {
        NormalizedRect::new(0.0, 0.0, 1.0, 1.0).unwrap()
    }

    #[test]
    fn guards_mask_their_display_until_they_linger_out() {
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
        let (main, side) = (display("DP-1"), display("DP-2"));
        let epoch = handle.health().protect_epoch();
        let revision = handle.load().revision();
        let before = Instant::now();
        let guard = handle.guard_display(&main, "Selecting a mask zone").unwrap();
        assert!(handle.health().protect_epoch() > epoch, "a new guard must force a keyframe");
        assert_eq!(handle.load().revision(), revision, "a guard publishes no policy");
        let now = Instant::now();
        let held = handle.guards(&main, before, now);
        assert_eq!(held.len(), 1);
        assert_eq!(held[0].kind, RegionKind::Exclude);
        assert_eq!(held[0].label, "Selecting a mask zone");
        assert!(held[0].applies_to(&main, now));
        assert!(handle.guards(&side, before, now).is_empty(), "a guard masks only its own display");
        assert!(handle.guarded());
        assert!(handle.holds_input(&main, now) && !handle.holds_input(&side, now));
        let area = handle.guard(&main, NormalizedRect::new(0.0, 0.0, 0.5, 0.5).unwrap(), "").unwrap();
        assert_eq!(handle.guards(&main, before, Instant::now()).len(), 2);
        drop(area);

        let shown_until = Instant::now();
        guard.release_at(shown_until);
        assert_eq!(handle.guards(&main, shown_until, shown_until).len(), 2, "pixels from then can show it");
        assert!(handle.holds_input(&main, shown_until));
        let later = shown_until + GUARD_LINGER + Duration::from_millis(1);
        assert!(handle.guards(&main, later, later).is_empty());
        assert!(!handle.holds_input(&main, later));
        assert_eq!(
            handle.guards(&main, shown_until, later).len(),
            2,
            "a frame whose pixels date from before the end stays masked however late it is judged"
        );
    }

    #[test]
    fn frames_from_while_a_forgotten_guard_held_are_masked_whole() {
        let handle = PrivacyPolicyHandle::default();
        let (main, side) = (display("DP-1"), display("DP-2"));
        let area = NormalizedRect::new(0.0, 0.0, 0.25, 0.25).unwrap();
        let before = Instant::now();
        let first = handle.guard(&main, area, "").unwrap();
        let during = Instant::now();
        first.release_at(during);
        std::thread::sleep(2 * GUARD_LINGER + Duration::from_millis(20));
        for _ in 0..KEPT {
            handle.guard(&main, area, "").unwrap().release_at(Instant::now() - 2 * GUARD_LINGER);
        }
        let _next = handle.guard(&main, area, "").unwrap();
        assert_eq!(handle.screen_guards().lock().entries.len(), KEPT + 1, "the oldest ended guard is forgotten");
        let now = Instant::now();
        let whole_masked = |from| handle.guards(&main, from, now).iter().any(|region| region.rect == whole());
        assert!(whole_masked(during), "a frame from while it held");
        assert!(!whole_masked(before), "a frame from before it began never showed it");
        assert!(!whole_masked(now), "nor does a frame from after it ended");
        assert!(handle.guards(&side, during, now).is_empty(), "another display keeps its own record");
    }

    #[test]
    fn released_guards_let_go_of_the_registry() {
        let guards = ScreenGuards::default();
        let handle = PrivacyPolicyHandle::default();
        handle.share_guards(&guards);
        let main = display("DP-1");
        let shown = Instant::now();
        handle.guard(&main, whole(), "").unwrap().release_at(shown);
        assert_eq!(Arc::strong_count(&guards.0), 2, "the registry and the handle's copy, no guard");
        let now = Instant::now();
        assert!(handle.guards(&main, shown, now).len() == 1, "release_at keeps its end, not the drop's");
        let late = shown + GUARD_LINGER + Duration::from_millis(1);
        assert!(handle.guards(&main, late, late).is_empty());
    }

    #[test]
    fn dropped_guards_end_now() {
        let handle = PrivacyPolicyHandle::default();
        let main = display("DP-1");
        drop(handle.guard(&main, whole(), "").unwrap());
        let now = Instant::now();
        assert_eq!(handle.guards(&main, now, now).len(), 1);
        let late = now + GUARD_LINGER + Duration::from_millis(1);
        assert!(handle.guards(&main, late, late).is_empty());
    }

    #[test]
    fn outlines_follow_zones_reveals_and_the_curtain() {
        use crate::privacy::{PolicyEdit, PolicyOrigin, Reveal, RevealFor, RevealTarget};

        let zone = |id: &str, kind, display: Option<&str>, enabled| RegionMask {
            id: id.into(),
            label: String::new(),
            kind,
            display: display.map(Into::into),
            rect: NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap(),
            enabled,
            scope: RuleScope::Session,
        };
        let policy = PrivacyPolicy {
            regions: vec![
                zone("chat", RegionKind::Exclude, None, true),
                zone("light", RegionKind::Spotlight, Some("DP-1"), true),
                zone("off", RegionKind::Exclude, None, false),
                zone("side", RegionKind::Exclude, Some("DP-2"), true),
            ],
            ..PrivacyPolicy::default()
        };
        let handle = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
        for region in policy.regions {
            handle.update(PolicyEdit::AddRegion(region), PolicyOrigin::Session).unwrap();
        }
        let main = display("DP-1");
        let rect = NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap();
        let now = Instant::now();
        assert_eq!(handle.load().outlines(&main, now), [Outline::Exclude(rect), Outline::Spotlight(rect)]);

        let reveal = Reveal::new(RevealTarget::Region("chat".into()), RevealFor::Seconds15, now);
        handle.update(PolicyEdit::Reveal(reveal), PolicyOrigin::Session).unwrap();
        assert_eq!(handle.load().outlines(&main, now), [Outline::Spotlight(rect)], "a revealed zone shows nothing");
        let lapsed = now + Duration::from_secs(16);
        assert_eq!(handle.load().outlines(&main, lapsed).len(), 2, "the outline comes back when the mask does");

        handle.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
        assert_eq!(handle.load().outlines(&main, now), [Outline::Curtain]);
    }

    #[test]
    fn handles_that_share_guards_honour_each_others() {
        let guards = ScreenGuards::default();
        let (launcher, session, other) =
            (PrivacyPolicyHandle::default(), PrivacyPolicyHandle::default(), PrivacyPolicyHandle::default());
        launcher.share_guards(&guards);
        let main = display("DP-1");
        let held = launcher.guard_display(&main, "").unwrap();
        session.share_guards(&guards);
        let now = Instant::now();
        assert!(session.holds_input(&main, now), "a session started under a guard honours it");
        assert_eq!(session.guards(&main, now, now).len(), 1);
        assert!(!other.holds_input(&main, now), "handles that share nothing stay apart");
        held.release_at(now - GUARD_LINGER);
        assert!(!session.holds_input(&main, Instant::now()));
    }

    #[test]
    fn guards_never_reach_the_published_policy() {
        let handle = PrivacyPolicyHandle::default();
        let _guard = handle.guard(&display("DP-1"), whole(), "").unwrap();
        assert!(handle.load().policy().regions.is_empty());
        assert!(!handle.load().masks_pixels());
    }
}
