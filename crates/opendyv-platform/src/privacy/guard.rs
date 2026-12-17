use std::borrow::Cow;
use std::sync::PoisonError;
use std::time::{Duration, Instant};

use super::reveal::Enforced;
use super::{NormalizedRect, PrivacyPolicyHandle, RegionKind, RegionMask, RuleScope};
use crate::display::DisplayInfo;

/// How long a guard outlives the window it covered: a frame can reach the capturer some time
/// after the compositor showed it.
pub const GUARD_LINGER: Duration = Duration::from_millis(500);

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
pub(super) struct Guards {
    next: u64,
    entries: Vec<Entry>,
}

/// An area of one display that opendyv itself draws on for the user alone, such as the on-screen
/// mask selector or the border around mask zones. Capture masks it and the input gate refuses it
/// from the moment the guard exists until `GUARD_LINGER` after it is dropped, so it must be taken
/// before anything is drawn there and dropped only once the drawing is off the screen.
#[must_use = "dropping a guard ends it"]
pub struct ScreenGuard {
    handle: PrivacyPolicyHandle,
    id: u64,
}

impl ScreenGuard {
    /// Ends the guard as of `shown_until`, the last moment its area may have been on screen.
    pub fn release_at(self, shown_until: Instant) {
        self.handle.release_guard(self.id, shown_until);
        std::mem::forget(self);
    }
}

impl Drop for ScreenGuard {
    fn drop(&mut self) {
        self.handle.release_guard(self.id, Instant::now());
    }
}

impl std::fmt::Debug for ScreenGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScreenGuard").field("id", &self.id).finish()
    }
}

impl PrivacyPolicyHandle {
    /// Masks `rect` of `display` in capture and refuses input there until the guard ends. The
    /// policy itself is left alone, so nothing is saved and no revision is published, but the next
    /// frame is encoded as a keyframe.
    pub fn guard(&self, display: &DisplayInfo, rect: NormalizedRect, label: &str) -> ScreenGuard {
        self.add_guard(display, rect, label, false)
    }

    /// Masks the whole of `display` in capture and refuses every input command there, keyboard
    /// included, until the guard ends: nothing the model sends can reach a window that takes the
    /// user's pointer and keyboard over the display.
    pub fn guard_display(&self, display: &DisplayInfo, label: &str) -> ScreenGuard {
        let whole = NormalizedRect::new(0.0, 0.0, 1.0, 1.0).expect("the whole display");
        self.add_guard(display, whole, label, true)
    }

    fn add_guard(&self, display: &DisplayInfo, rect: NormalizedRect, label: &str, holds_input: bool) -> ScreenGuard {
        let mut guards = self.inner.guards.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        guards.entries.retain(|entry| entry.until.is_none_or(|until| until + GUARD_LINGER > now));
        guards.next += 1;
        let id = guards.next;
        let region = RegionMask {
            id: format!("screen-guard-{id}"),
            label: label.to_owned(),
            kind: RegionKind::Exclude,
            display: Some(display.name.clone()),
            rect,
            enabled: true,
            scope: RuleScope::Session,
        };
        guards.entries.push(Entry { id, region, from: now, until: None, holds_input });
        drop(guards);
        self.health().raise_protect_epoch();
        ScreenGuard { handle: self.clone(), id }
    }

    fn release_guard(&self, id: u64, shown_until: Instant) {
        let mut guards = self.inner.guards.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = guards.entries.iter_mut().find(|entry| entry.id == id) {
            entry.until = Some(shown_until + GUARD_LINGER);
        }
    }

    /// The guarded areas of `display` that held at any moment from `from` to `now`, as exclusions.
    pub(crate) fn guards(&self, display: &DisplayInfo, from: Instant, now: Instant) -> Vec<RegionMask> {
        let guards = self.inner.guards.lock().unwrap_or_else(PoisonError::into_inner);
        guards
            .entries
            .iter()
            .filter(|entry| entry.held(from, now) && entry.region.display.as_deref() == Some(display.name.as_str()))
            .map(|entry| entry.region.clone())
            .collect()
    }

    /// Whether a guard from `guard_display` holds `display` at `now`.
    pub(crate) fn holds_input(&self, display: &DisplayInfo, now: Instant) -> bool {
        let guards = self.inner.guards.lock().unwrap_or_else(PoisonError::into_inner);
        guards.entries.iter().any(|entry| {
            entry.holds_input && entry.held(now, now) && entry.region.display.as_deref() == Some(display.name.as_str())
        })
    }

    /// Whether any guard holds now, on any display.
    pub fn guarded(&self) -> bool {
        let now = Instant::now();
        let guards = self.inner.guards.lock().unwrap_or_else(PoisonError::into_inner);
        guards.entries.iter().any(|entry| entry.held(now, now))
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
        let guard = handle.guard_display(&main, "Selecting a mask zone");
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
        let area = handle.guard(&main, NormalizedRect::new(0.0, 0.0, 0.5, 0.5).unwrap(), "");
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
    fn dropped_guards_end_now() {
        let handle = PrivacyPolicyHandle::default();
        let main = display("DP-1");
        drop(handle.guard(&main, whole(), ""));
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
    fn guards_never_reach_the_published_policy() {
        let handle = PrivacyPolicyHandle::default();
        let _guard = handle.guard(&display("DP-1"), whole(), "");
        assert!(handle.load().policy().regions.is_empty());
        assert!(!handle.load().masks_pixels());
    }
}
