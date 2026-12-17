use std::collections::BTreeSet;
use std::fmt;
use std::time::{Duration, Instant};

use super::{DesktopRect, NormalizedRect, PrivacyPolicy, RegionMask};
use crate::display::DisplayInfo;
use crate::window_tracking::{ProtectedSet, WindowSourceUnavailable};

pub(super) const MIN_STALE_AFTER: Duration = Duration::from_millis(250);
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MaskSource {
    Windows,
    PasswordFields,
    SecretPatterns,
    LockState,
}

impl MaskSource {
    pub(crate) const ALL: [Self; 4] = [Self::Windows, Self::PasswordFields, Self::SecretPatterns, Self::LockState];

    pub fn name(self) -> &'static str {
        match self {
            Self::Windows => "window tracking",
            Self::PasswordFields => "password field detection",
            Self::SecretPatterns => "secret scanning",
            Self::LockState => "screen lock monitor",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceFault {
    Missing,
    Failed,
    Stale,
}

impl SourceFault {
    pub(crate) const ALL: [Self; 3] = [Self::Missing, Self::Failed, Self::Stale];

    pub fn name(self) -> &'static str {
        match self {
            Self::Missing => "unavailable",
            Self::Failed => "failed",
            Self::Stale => "stale",
        }
    }
}

/// The policy needs a mask source that is missing, failed or stale, so nothing it protects can be
/// located and the frame fails closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Unavailable {
    pub source: MaskSource,
    pub fault: SourceFault,
}

impl Unavailable {
    pub(crate) fn code(self) -> u8 {
        1 + self.source as u8 * SourceFault::ALL.len() as u8 + self.fault as u8
    }

    pub(crate) fn from_code(code: u8) -> Option<Self> {
        let index = usize::from(code.checked_sub(1)?);
        let source = *MaskSource::ALL.get(index / SourceFault::ALL.len())?;
        Some(Self { source, fault: SourceFault::ALL[index % SourceFault::ALL.len()] })
    }

    /// The caption a fail-closed frame carries: the kind of failure and nothing else.
    pub fn caption(self) -> String {
        format!("[PRIVACY PAUSED: {} {}]", self.source.name(), self.fault.name()).to_ascii_uppercase()
    }
}

impl fmt::Display for Unavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} is {}", self.source.name(), self.fault.name())
    }
}

impl From<&WindowSourceUnavailable> for Unavailable {
    fn from(unavailable: &WindowSourceUnavailable) -> Self {
        let fault = match unavailable {
            WindowSourceUnavailable::Missing
            | WindowSourceUnavailable::IdentityOnly
            | WindowSourceUnavailable::FocusUnknown
            | WindowSourceUnavailable::NotificationsUntracked => SourceFault::Missing,
            WindowSourceUnavailable::Failed(_) => SourceFault::Failed,
            WindowSourceUnavailable::Stale { .. } | WindowSourceUnavailable::Pruned => SourceFault::Stale,
        };
        Self { source: MaskSource::Windows, fault }
    }
}

/// How old a window snapshot may be when the masker reads it: `max(2 frame intervals, 250 ms)`.
pub fn staleness_limit(fps: u32) -> Duration {
    (Duration::from_secs(2) / fps.max(1)).max(MIN_STALE_AFTER)
}

impl PrivacyPolicy {
    /// Whether frames need masking at `now`. Rules and regions only ever lapse, so a value taken
    /// when the policy changes stays true for as long as any of them can still hide a pixel.
    pub(crate) fn masks_pixels(&self, now: Instant) -> bool {
        self.places_masks(now) || self.shields.blank_on_screen_lock
    }

    /// Whether some rule at `now` masks a place on the desktop rather than the whole frame: a
    /// window rule, a region or spotlight, or a password or secret shield.
    pub(crate) fn places_masks(&self, now: Instant) -> bool {
        ProtectedSet::needs_window_tracking(self, &BTreeSet::new(), &[], now)
            || self.regions.iter().any(|region| region.enabled && region.scope.is_active(now))
            || self.accessibility_source().is_some()
    }

    pub(crate) fn accessibility_source(&self) -> Option<MaskSource> {
        if self.shields.redact_secret_patterns {
            Some(MaskSource::SecretPatterns)
        } else {
            self.shields.mask_password_fields.then_some(MaskSource::PasswordFields)
        }
    }
}

impl RegionMask {
    pub(crate) fn applies_to(&self, display: &DisplayInfo, now: Instant) -> bool {
        self.enabled && self.scope.is_active(now) && self.display.as_deref().is_none_or(|name| name == display.name)
    }
}

impl NormalizedRect {
    pub(crate) fn on(&self, display: &DisplayInfo) -> DesktopRect {
        let (x, y) = (f64::from(display.x), f64::from(display.y));
        let (width, height) = (f64::from(display.width), f64::from(display.height));
        DesktopRect::from_edges(
            x + self.x() * width,
            y + self.y() * height,
            x + (self.x() + self.width()) * width,
            y + (self.y() + self.height()) * height,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::privacy::{
        AppMatch, AppRule, PolicyEdit, PolicyOrigin, PrivacyPolicyHandle, PrivacyPolicyState, PrivacyProfile,
        RegionKind, RuleMode, RuleScope, Shield,
    };

    fn state(policy: PrivacyPolicy) -> Arc<PrivacyPolicyState> {
        PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap().load()
    }

    fn deny(id: &str, scope: RuleScope) -> AppRule {
        AppRule {
            enabled: true,
            id: id.into(),
            label: "Vault".into(),
            mode: RuleMode::Deny,
            matcher: AppMatch { app_id: Some("org.example.Vault".into()), ..AppMatch::default() },
            scope,
        }
    }

    #[test]
    fn accessibility_shields_require_masking() {
        for (shield, source) in [
            (Shield::MaskPasswordFields, MaskSource::PasswordFields),
            (Shield::RedactSecretPatterns, MaskSource::SecretPatterns),
        ] {
            let mut policy = PrivacyPolicy::default();
            policy.shields.set(shield, true);
            assert_eq!(policy.accessibility_source(), Some(source), "{shield:?}");
            assert!(state(policy).masks_pixels(), "{shield:?}");
        }
        assert_eq!(PrivacyPolicy::default().accessibility_source(), None);
    }

    #[test]
    fn lapsed_rules_and_allow_rules_mask_nothing() {
        let now = Instant::now();
        let handle = PrivacyPolicyHandle::default();
        let lapsed = deny("old", RuleScope::TemporaryUntil(now));
        let allow = AppRule { mode: RuleMode::Allow, ..deny("allow", RuleScope::Session) };
        for rule in [lapsed, allow] {
            handle.update(PolicyEdit::AddAppRule(rule), PolicyOrigin::Session).unwrap();
        }
        assert!(!handle.load().masks_pixels());
        let live = deny("live", RuleScope::TemporaryUntil(now + Duration::from_secs(60)));
        handle.update(PolicyEdit::AddAppRule(live), PolicyOrigin::Session).unwrap();
        assert!(handle.load().masks_pixels());
        assert!(!handle.load().policy().masks_pixels(now + Duration::from_secs(61)));
    }

    #[test]
    fn policies_that_hide_nothing_mask_no_pixels() {
        let mut policy = PrivacyProfile::Default.template().unwrap();
        policy.shields.set(Shield::MuteMicOnCurtain, true);
        policy.input_gates.confirm_on_app_switch = true;
        assert!(!state(policy).masks_pixels());
        assert!(!PrivacyPolicyHandle::default().load().masks_pixels());
        for profile in [PrivacyProfile::Strict, PrivacyProfile::Coding, PrivacyProfile::SingleApp] {
            assert!(state(profile.template().unwrap()).masks_pixels(), "{profile}");
        }
        let region = RegionMask {
            id: "r".into(),
            label: "Chat".into(),
            kind: RegionKind::Exclude,
            display: None,
            rect: NormalizedRect::try_from([0.0, 0.0, 0.5, 0.5]).unwrap(),
            enabled: false,
            scope: RuleScope::Persistent,
        };
        let disabled = PrivacyPolicy { regions: vec![region.clone()], ..PrivacyPolicy::default() };
        assert!(!state(disabled).masks_pixels());
        let enabled =
            PrivacyPolicy { regions: vec![RegionMask { enabled: true, ..region }], ..PrivacyPolicy::default() };
        assert!(state(enabled).masks_pixels());
    }

    #[test]
    fn unavailable_round_trips_through_its_code_and_names_only_the_failure() {
        for source in MaskSource::ALL {
            for fault in SourceFault::ALL {
                let unavailable = Unavailable { source, fault };
                assert_ne!(unavailable.code(), 0);
                assert_eq!(Unavailable::from_code(unavailable.code()), Some(unavailable));
                assert!(unavailable.caption().is_ascii());
            }
        }
        assert_eq!(Unavailable::from_code(0), None);
        assert_eq!(Unavailable::from_code(u8::MAX), None);
        let failed = Unavailable { source: MaskSource::Windows, fault: SourceFault::Failed };
        assert_eq!(failed.caption(), "[PRIVACY PAUSED: WINDOW TRACKING FAILED]");
    }

    #[test]
    fn window_source_failures_map_to_their_fault_without_the_reason() {
        let cases = [
            (WindowSourceUnavailable::Missing, SourceFault::Missing),
            (WindowSourceUnavailable::IdentityOnly, SourceFault::Missing),
            (WindowSourceUnavailable::Failed("sway IPC closed".into()), SourceFault::Failed),
            (
                WindowSourceUnavailable::Stale { age: Duration::from_secs(1), limit: MIN_STALE_AFTER },
                SourceFault::Stale,
            ),
            (WindowSourceUnavailable::Pruned, SourceFault::Stale),
        ];
        for (unavailable, fault) in cases {
            assert_eq!(Unavailable::from(&unavailable), Unavailable { source: MaskSource::Windows, fault });
        }
    }

    #[test]
    fn staleness_limit_is_two_frames_or_a_quarter_second() {
        assert_eq!(staleness_limit(30), Duration::from_millis(250));
        assert_eq!(staleness_limit(4), Duration::from_millis(500));
        assert_eq!(staleness_limit(0), Duration::from_secs(2));
    }
}
