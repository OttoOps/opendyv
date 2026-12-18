use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::time::{Duration, Instant};

use eframe::egui;
use opendyv_platform::{
    AppDecision, AppMatch, AppPolicyMode, AppRule, DenyMatch, DisplayInfo, FallbackAppEntry, KnownWindows, Lens,
    LensTarget, PickedWindow, PolicyEdit, PolicyLock, PrivacyMaskProvider, PrivacyPolicy, PrivacyPolicyState,
    ProtectedSet, ProtectionReason, ResolveContext, RevealTarget, RuleMode, RuleScope, SensitiveAppPreset, WindowId,
    WindowInfo, WindowRect, WindowSnapshot, WindowSource, staleness_limit,
};

use crate::preferences::{LauncherPolicy, ProfileEdit};
use crate::privacy_cli::sanitize_local_text;

/// Live visual privacy status badge shown for each tracked window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowBadge {
    Visible,
    Masked,
    Denied,
    Pending,
    Lensed,
}

impl WindowBadge {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Visible => "Visible",
            Self::Masked => "Masked",
            Self::Denied => "Denied",
            Self::Pending => "Pending",
            Self::Lensed => "Lensed",
        }
    }

    pub(crate) fn colors(self) -> (egui::Color32, egui::Color32) {
        match self {
            Self::Visible => (egui::Color32::from_rgb(20, 48, 34), egui::Color32::from_rgb(134, 239, 172)),
            Self::Lensed => (egui::Color32::from_rgb(18, 46, 72), egui::Color32::from_rgb(125, 211, 252)),
            Self::Masked => (egui::Color32::from_rgb(66, 38, 18), egui::Color32::from_rgb(253, 186, 116)),
            Self::Pending => (egui::Color32::from_rgb(68, 54, 14), egui::Color32::from_rgb(253, 224, 71)),
            Self::Denied => (egui::Color32::from_rgb(76, 22, 26), egui::Color32::from_rgb(252, 165, 165)),
        }
    }
}

/// Sanitized local-only row in the live running-windows list.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TrackedWindowRow {
    pub id: WindowId,
    pub source: WindowSource,
    pub display_name: String,
    pub initials: String,
    pub badge_color: egui::Color32,
    pub primary_spec: Option<String>,
    pub primary_match: Option<AppMatch>,
    pub app_id: Option<String>,
    pub wm_class: Option<String>,
    pub executable: Option<String>,
    pub bundle_id: Option<String>,
    pub title: Option<String>,
    pub workspace: Option<String>,
    pub bounds: WindowRect,
    pub is_visible: bool,
    pub is_minimized: bool,
    pub is_focused: bool,
    pub is_self: bool,
    pub badge: WindowBadge,
    pub badge_detail: String,
    pub revealed: bool,
    pub picked: PickedWindow,
}

impl fmt::Debug for TrackedWindowRow {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TrackedWindowRow")
            .field("id", &self.id)
            .field("source", &self.source)
            .field("display_name", &self.display_name)
            .field("primary_spec", &self.primary_spec)
            .field("title", &self.title.as_ref().map(|_| "<redacted>"))
            .field("badge", &self.badge)
            .field("badge_detail", &self.badge_detail)
            .finish()
    }
}

/// Sanitized local-only target shown in the confirmation popover.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TargetApp {
    pub window_id: Option<WindowId>,
    pub source: Option<WindowSource>,
    pub display_name: String,
    pub initials: String,
    pub badge_color: egui::Color32,
    pub primary_match: Option<AppMatch>,
    pub primary_spec: Option<String>,
    pub identities: Vec<(&'static str, String)>,
    pub title: Option<String>,
    pub raw_title: Option<String>,
    pub bounds: Option<WindowRect>,
    pub is_self: bool,
}

impl fmt::Debug for TargetApp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TargetApp")
            .field("window_id", &self.window_id)
            .field("source", &self.source)
            .field("display_name", &self.display_name)
            .field("primary_spec", &self.primary_spec)
            .field("identities", &self.identities)
            .field("title", &self.title.as_ref().map(|_| "<redacted>"))
            .field("raw_title", &self.raw_title.as_ref().map(|_| "<redacted>"))
            .field("is_self", &self.is_self)
            .finish()
    }
}

impl TargetApp {
    pub(crate) fn from_picked(picked: &PickedWindow, desktop_names: &BTreeMap<String, String>) -> Self {
        let primary_match = picked.primary_app_match();
        let primary_spec =
            picked.primary_identity_spec().map(|(field, value)| format!("{field}={}", sanitize_local_text(value)));
        let display_name = friendly_app_name(
            picked.app_id.as_deref(),
            picked.wm_class.as_deref(),
            picked.executable.as_deref(),
            picked.bundle_id.as_deref(),
            picked.wm_instance.as_deref(),
            desktop_names,
        );
        let identities = collect_identities(
            picked.app_id.as_deref(),
            picked.wm_class.as_deref(),
            picked.executable.as_deref(),
            picked.bundle_id.as_deref(),
        );
        let color_key = primary_spec.as_deref().unwrap_or(&display_name);
        let title = picked.title.as_deref().map(sanitize_local_text).filter(|t| !t.is_empty());
        let raw_title = picked.title.clone().filter(|t| !t.trim().is_empty());
        Self {
            window_id: Some(picked.id),
            source: Some(picked.source),
            initials: app_initials(&display_name),
            badge_color: app_badge_color(color_key),
            display_name,
            primary_match,
            primary_spec,
            identities,
            title,
            raw_title,
            bounds: Some(picked.bounds),
            is_self: picked.is_self,
        }
    }

    pub(crate) fn from_fallback(entry: &FallbackAppEntry) -> Self {
        let primary_match = entry.primary_app_match();
        let primary_spec = entry.primary_cli_spec().map(|s| sanitize_local_text(&s));
        let display_name = sanitize_local_text(&entry.name);
        let display_name = if display_name.is_empty() { "Unknown app".into() } else { display_name };
        let identities =
            collect_identities(entry.app_id.as_deref(), entry.wm_class.as_deref(), entry.executable.as_deref(), None);
        let color_key = primary_spec.as_deref().unwrap_or(&display_name);
        Self {
            window_id: None,
            source: None,
            initials: app_initials(&display_name),
            badge_color: app_badge_color(color_key),
            display_name,
            primary_match,
            primary_spec,
            identities,
            title: None,
            raw_title: None,
            bounds: None,
            is_self: false,
        }
    }
}

fn collect_identities(
    app_id: Option<&str>,
    wm_class: Option<&str>,
    executable: Option<&str>,
    bundle_id: Option<&str>,
) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    for (label, raw) in
        [("App ID", app_id), ("WM_CLASS", wm_class), ("Executable", executable), ("Bundle ID", bundle_id)]
    {
        if let Some(value) = raw.map(sanitize_local_text).filter(|v| !v.is_empty()) {
            out.push((label, value));
        }
    }
    out
}

/// Builds a lookup table mapping lowercase `app_id`, `wm_class`, and `executable` to friendly
/// `.desktop` display names.
pub(crate) fn desktop_name_index(entries: &[FallbackAppEntry]) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for entry in entries {
        if !entry.is_desktop() {
            continue;
        }
        let name = sanitize_local_text(&entry.name);
        if name.is_empty() {
            continue;
        }
        for key in
            [entry.app_id.as_deref(), entry.wm_class.as_deref(), entry.executable.as_deref()].into_iter().flatten()
        {
            let lower = key.trim().to_ascii_lowercase();
            if !lower.is_empty() {
                map.entry(lower).or_insert_with(|| name.clone());
            }
        }
    }
    map
}

pub(crate) fn friendly_app_name(
    app_id: Option<&str>,
    wm_class: Option<&str>,
    executable: Option<&str>,
    bundle_id: Option<&str>,
    wm_instance: Option<&str>,
    desktop_names: &BTreeMap<String, String>,
) -> String {
    for candidate in [app_id, wm_class, executable, bundle_id, wm_instance].into_iter().flatten() {
        let key = candidate.trim().to_ascii_lowercase();
        if let Some(name) = desktop_names.get(&key) {
            return name.clone();
        }
    }
    if let Some(raw) = app_id.or(bundle_id) {
        let clean = sanitize_local_text(raw);
        if !clean.is_empty() {
            let short = clean.rsplit('.').next().filter(|part| !part.is_empty()).unwrap_or(&clean);
            return short.to_owned();
        }
    }
    for raw in [wm_class, executable, wm_instance].into_iter().flatten() {
        let clean = sanitize_local_text(raw);
        if !clean.is_empty() {
            return clean;
        }
    }
    "Unknown app".into()
}

pub(crate) fn app_initials(name: &str) -> String {
    let mut words = name
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .filter_map(|part| part.chars().next());
    match (words.next(), words.next()) {
        (Some(a), Some(b)) => format!("{}{}", a.to_ascii_uppercase(), b.to_ascii_uppercase()),
        (Some(a), None) => {
            let mut chars = name.chars().filter(|c| c.is_alphanumeric());
            let first = chars.next().unwrap_or(a).to_ascii_uppercase();
            match chars.next() {
                Some(second) => format!("{first}{}", second.to_ascii_uppercase()),
                None => first.to_string(),
            }
        }
        _ => "?".into(),
    }
}

pub(crate) fn app_badge_color(key: &str) -> egui::Color32 {
    const PALETTE: [egui::Color32; 8] = [
        egui::Color32::from_rgb(56, 128, 196),
        egui::Color32::from_rgb(74, 148, 118),
        egui::Color32::from_rgb(164, 108, 62),
        egui::Color32::from_rgb(122, 92, 184),
        egui::Color32::from_rgb(184, 86, 116),
        egui::Color32::from_rgb(64, 148, 168),
        egui::Color32::from_rgb(142, 134, 64),
        egui::Color32::from_rgb(98, 116, 148),
    ];
    let mut hash: u32 = 2166136261;
    for byte in key.bytes() {
        hash ^= u32::from(byte.to_ascii_lowercase());
        hash = hash.wrapping_mul(16777619);
    }
    PALETTE[(hash as usize) % PALETTE.len()]
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CurtainState {
    Off,
    Manual,
    FailClosed,
    LensReleasePending,
}

/// Evaluates every tracked window in `snapshot` against the real effective policy, reveals,
/// curtain/fail-closed state, and active desktop App Lens.
pub(crate) fn classify_tracked_windows(
    snapshot: &WindowSnapshot,
    source: WindowSource,
    state: &PrivacyPolicyState,
    session: Option<&LauncherPolicy>,
    curtain_up: bool,
    desktop_names: &BTreeMap<String, String>,
) -> Vec<TrackedWindowRow> {
    let now = Instant::now();
    let active_lens = session.and_then(|s| s.provider.lens().load());
    let fail_closed = session.and_then(|s| s.provider.health().fail_closed());
    let lens_release_pending = session.is_some_and(|s| s.provider.lens().release_pending());
    let curtain = if fail_closed.is_some() {
        CurtainState::FailClosed
    } else if curtain_up || state.curtain_active() {
        CurtainState::Manual
    } else if lens_release_pending {
        CurtainState::LensReleasePending
    } else {
        CurtainState::Off
    };

    let (effective_policy, any_revealed) = match session {
        Some(s) => s.provider.enforced_policy(state, &s.display, Some(snapshot), now, staleness_limit(s.fps)),
        None => (state.policy().clone(), false),
    };
    let raw_policy = state.policy();
    let scope = session.map(|s| s.provider.window_scope());
    let empty_known = KnownWindows::default();
    let empty_workspaces = BTreeSet::new();
    let known = scope.as_deref().map_or(&empty_known, |s| &s.known_windows);
    let excluded_workspaces = scope.as_deref().map_or(&empty_workspaces, |s| &s.excluded_workspaces);
    let excluded_displays = scope.as_deref().map_or(&[][..], |s| s.excluded_displays.as_slice());

    let fallback_display = DisplayInfo {
        id: 0,
        name: String::new(),
        x: 0,
        y: 0,
        width: 0,
        height: 0,
        scale_factor: 1.0,
        is_primary: true,
    };
    let display = session.map_or(&fallback_display, |s| &s.display);
    let has_display_geometry = session.is_some() && display.width > 0 && display.height > 0;

    let mut eval_effective = effective_policy.clone();
    if !snapshot.popups_known() {
        eval_effective.shields.mask_notifications = false;
    }
    if !has_display_geometry {
        eval_effective.regions.clear();
    }
    let context = ResolveContext {
        now,
        pixels_at: snapshot.taken_at(),
        display,
        max_snapshot_age: Duration::MAX,
        known_windows: known,
        excluded_workspaces,
        excluded_displays,
        overlay_window: session.and_then(|s| s.provider.overlay_window()),
    };
    let resolved = ProtectedSet::resolve(&eval_effective, Some(snapshot), &context).ok();

    let raw_resolved = if any_revealed {
        let mut eval_raw = raw_policy.clone();
        if !snapshot.popups_known() {
            eval_raw.shields.mask_notifications = false;
        }
        if !has_display_geometry {
            eval_raw.regions.clear();
        }
        ProtectedSet::resolve(&eval_raw, Some(snapshot), &context).ok()
    } else {
        None
    };

    let windows = snapshot.windows();
    let held_by_lens: Option<Vec<bool>> = active_lens
        .as_deref()
        .filter(|lens| !matches!(lens.target(), LensTarget::PortalWindow))
        .map(|lens| lens.held(windows));

    windows
        .iter()
        .enumerate()
        .map(|(index, window)| {
            let picked = PickedWindow::from_window(source, window);
            let primary_match = picked.primary_app_match();
            let primary_spec =
                picked.primary_identity_spec().map(|(field, value)| format!("{field}={}", sanitize_local_text(value)));
            let display_name = friendly_app_name(
                window.app_id.as_deref(),
                window.wm_class.as_deref(),
                window.executable.as_deref(),
                window.bundle_id.as_deref(),
                window.wm_instance.as_deref(),
                desktop_names,
            );
            let color_key = primary_spec.as_deref().unwrap_or(&display_name);
            let lens_held = held_by_lens.as_ref().is_some_and(|held| held[index]);
            let (badge, badge_detail, revealed) = classify_one(
                window,
                &eval_effective,
                resolved.as_ref(),
                raw_resolved.as_ref(),
                active_lens.as_deref(),
                lens_held,
                curtain,
                has_display_geometry,
                now,
            );
            TrackedWindowRow {
                id: window.id,
                source,
                initials: app_initials(&display_name),
                badge_color: app_badge_color(color_key),
                display_name,
                primary_spec,
                primary_match,
                app_id: window.app_id.as_deref().map(sanitize_local_text),
                wm_class: window.wm_class.as_deref().map(sanitize_local_text),
                executable: window.executable.as_deref().map(sanitize_local_text),
                bundle_id: window.bundle_id.as_deref().map(sanitize_local_text),
                title: window.title.as_deref().map(sanitize_local_text).filter(|t| !t.is_empty()),
                workspace: window.workspace.as_deref().map(sanitize_local_text),
                bounds: window.bounds,
                is_visible: window.is_visible,
                is_minimized: window.is_minimized,
                is_focused: window.is_focused,
                is_self: window.is_self,
                badge,
                badge_detail,
                revealed,
                picked,
            }
        })
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn classify_one(
    window: &WindowInfo,
    policy: &PrivacyPolicy,
    resolved: Option<&ProtectedSet>,
    raw_resolved: Option<&ProtectedSet>,
    active_lens: Option<&Lens>,
    lens_held: bool,
    curtain: CurtainState,
    has_display_geometry: bool,
    now: Instant,
) -> (WindowBadge, String, bool) {
    let identity = window.identity();
    let was_protected_before_reveal = raw_resolved.is_some_and(|raw| raw.window(window.id).is_some())
        && resolved.is_none_or(|r| r.window(window.id).is_none());

    if let Some(set) = resolved
        && let Some(protection) = set.window(window.id)
    {
        return match protection.reason {
            ProtectionReason::DeniedApp => {
                let detail = match policy.app_decision(&identity, now) {
                    AppDecision::Denied(DenyMatch::Rule(rule)) => {
                        let scope = if rule.scope == RuleScope::Persistent { "saved rule" } else { "session rule" };
                        format!("Denied by {scope}")
                    }
                    AppDecision::Denied(DenyMatch::Preset(preset)) => format!("Denied by {} preset", preset.name()),
                    _ if window.is_auth_prompt && policy.presets.contains(&SensitiveAppPreset::AuthPrompts) => {
                        "Denied by auth prompts preset".into()
                    }
                    _ => "Denied by privacy policy".into(),
                };
                (WindowBadge::Denied, detail, false)
            }
            ProtectionReason::NotAllowlisted => {
                (WindowBadge::Denied, "Blocked in Allowlist mode (not allowlisted)".into(), false)
            }
            ProtectionReason::UnknownWindow => {
                (WindowBadge::Pending, "Masked until accepted (Mask unknown windows)".into(), false)
            }
            ProtectionReason::SelfWindow => (WindowBadge::Masked, "Hidden by Hide launcher (mask_self)".into(), false),
            ProtectionReason::Notification => {
                (WindowBadge::Masked, "Masked by Mask notifications shield".into(), false)
            }
            ProtectionReason::ProtectedOwner => {
                (WindowBadge::Masked, "Masked because its owner window is protected".into(), false)
            }
            ProtectionReason::UnownedPopup => (WindowBadge::Masked, "Masked unowned popup".into(), false),
            ProtectionReason::MaskedRegion => (WindowBadge::Masked, "Masked by a desktop region".into(), false),
            ProtectionReason::ExcludedWorkspace => (WindowBadge::Masked, "On an excluded workspace".into(), false),
            ProtectionReason::ExcludedDisplay => (WindowBadge::Masked, "On an excluded display".into(), false),
            ProtectionReason::OutsideLens => (WindowBadge::Masked, "Hidden outside active App Lens".into(), false),
        };
    }

    if let Some(set) = resolved
        && has_display_geometry
        && !window.bounds.is_empty()
        && area_masks_window(window.bounds, set)
    {
        return (WindowBadge::Masked, "Covered by a mask zone or outside spotlight".into(), false);
    }

    match curtain {
        CurtainState::FailClosed => {
            return (WindowBadge::Masked, "Hidden by fail-closed privacy curtain".into(), false);
        }
        CurtainState::Manual => {
            return (WindowBadge::Masked, "Hidden while privacy curtain is on".into(), false);
        }
        CurtainState::LensReleasePending => {
            return (WindowBadge::Masked, "Hidden by privacy curtain while releasing held input".into(), false);
        }
        CurtainState::Off => {}
    }

    if let Some(lens) = active_lens {
        if matches!(lens.target(), LensTarget::PortalWindow) {
            return (WindowBadge::Masked, "Portal App Lens streams only the portal-chosen window".into(), false);
        }
        if lens_held {
            if let Some(reason) = lens.pause_reason() {
                return (
                    WindowBadge::Masked,
                    format!("App Lens paused ({}); sending a privacy curtain", reason.caption()),
                    false,
                );
            }
            let detail = if was_protected_before_reveal {
                "Shared through App Lens (temporarily revealed)".into()
            } else {
                "Shared exclusively through App Lens".into()
            };
            return (WindowBadge::Lensed, detail, was_protected_before_reveal);
        }
        return (WindowBadge::Masked, "Hidden outside active App Lens".into(), false);
    }

    let detail = if was_protected_before_reveal {
        "Visible (temporarily revealed)".into()
    } else if window.is_minimized {
        "Minimized (would be visible when shown)".into()
    } else if !window.is_visible {
        "Hidden or on another workspace".into()
    } else {
        "Visible to the session".into()
    };
    (WindowBadge::Visible, detail, was_protected_before_reveal)
}

fn area_masks_window(bounds: WindowRect, set: &ProtectedSet) -> bool {
    let hit_cover = set.rects().iter().any(|rect| {
        rect.window.is_none()
            && rect.rect.intersection_area(&bounds) > 0
            && matches!(rect.protection.reason, ProtectionReason::UnownedPopup | ProtectionReason::MaskedRegion)
    });
    if hit_cover {
        return true;
    }
    let spotlights = set.spotlights();
    !spotlights.is_empty() && !is_fully_covered(bounds, spotlights)
}

fn is_fully_covered(target: WindowRect, covers: &[WindowRect]) -> bool {
    let mut pieces = vec![(
        i64::from(target.x),
        i64::from(target.y),
        i64::from(target.x) + i64::from(target.width),
        i64::from(target.y) + i64::from(target.height),
    )];
    for cover in covers {
        if cover.is_empty() {
            continue;
        }
        let (cl, ct, cr, cb) = (
            i64::from(cover.x),
            i64::from(cover.y),
            i64::from(cover.x) + i64::from(cover.width),
            i64::from(cover.y) + i64::from(cover.height),
        );
        let mut next = Vec::new();
        for (l, t, r, b) in pieces {
            if cr <= l || cl >= r || cb <= t || ct >= b {
                next.push((l, t, r, b));
                continue;
            }
            let bt = t.max(ct);
            let bb = b.min(cb);
            for rect in [(l, t, r, bt), (l, bb, r, b), (l, bt, cl, bb), (cr, bt, r, bb)] {
                if rect.0 < rect.2 && rect.1 < rect.3 {
                    next.push(rect);
                }
            }
        }
        pieces = next;
        if pieces.is_empty() {
            return true;
        }
    }
    false
}

/// Case-insensitive substring search across visible fields of a tracked window row.
pub(crate) fn row_matches_query(row: &TrackedWindowRow, query: &str, include_title: bool) -> bool {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return true;
    }
    let contains = |text: &str| text.to_ascii_lowercase().contains(&query);
    contains(&row.display_name)
        || contains(row.badge.label())
        || row.primary_spec.as_deref().is_some_and(contains)
        || row.app_id.as_deref().is_some_and(contains)
        || row.wm_class.as_deref().is_some_and(contains)
        || row.executable.as_deref().is_some_and(contains)
        || row.bundle_id.as_deref().is_some_and(contains)
        || (include_title && row.title.as_deref().is_some_and(contains))
}

/// Case-insensitive substring search across a fallback running-process / `.desktop` entry.
pub(crate) fn fallback_matches_query(entry: &FallbackAppEntry, query: &str) -> bool {
    let query = query.trim().to_ascii_lowercase();
    if query.is_empty() {
        return true;
    }
    let contains = |text: &str| text.to_ascii_lowercase().contains(&query);
    contains(&entry.name)
        || entry.app_id.as_deref().is_some_and(contains)
        || entry.wm_class.as_deref().is_some_and(contains)
        || entry.executable.as_deref().is_some_and(contains)
}

pub(crate) enum RulePlan {
    AlreadyPresent(&'static str),
    EndedReveals(Vec<ProfileEdit>),
    Apply(Vec<ProfileEdit>),
}

/// Plans a persistent or session-only `AppRule` edit, deduplicating or re-enabling existing
/// matching rules, ending any active temporary reveals on matching deny rules so re-blocking
/// takes effect immediately while preserving unrelated reveals, and keeping deny rule mask labels
/// empty so shared frames never leak app names.
pub(crate) fn plan_app_rule(
    state: &PrivacyPolicyState,
    saved_ids: &[String],
    active_reveals: &[RevealTarget],
    matcher: AppMatch,
    mode: RuleMode,
    scope: RuleScope,
) -> RulePlan {
    let end_reveals: Vec<ProfileEdit> = if mode == RuleMode::Deny {
        state
            .policy()
            .app_rules
            .iter()
            .filter(|rule| rule.enabled && rule.mode == RuleMode::Deny && same_matcher(&rule.matcher, &matcher))
            .map(|rule| RevealTarget::AppRule(rule.id.clone()))
            .filter(|target| active_reveals.contains(target))
            .map(|target| ProfileEdit::Session(PolicyEdit::EndReveal(target)))
            .collect()
    } else {
        Vec::new()
    };

    let rules = match scope {
        RuleScope::Persistent => &state.persistent_policy().app_rules,
        _ => &state.policy().app_rules,
    };
    let existing: Vec<&AppRule> =
        rules.iter().filter(|rule| rule.mode == mode && same_matcher(&rule.matcher, &matcher)).collect();
    if existing.iter().any(|rule| rule.enabled) {
        if !end_reveals.is_empty() {
            return RulePlan::EndedReveals(end_reveals);
        }
        let msg = match (mode, scope) {
            (RuleMode::Deny, RuleScope::Persistent) => "Already blocked in this profile.",
            (RuleMode::Deny, _) => "Already blocked in this session.",
            (RuleMode::Allow, _) => "Already allowed in this profile.",
        };
        return RulePlan::AlreadyPresent(msg);
    }
    if let Some(disabled) =
        existing.into_iter().find(|rule| rule.scope == scope && !state.is_locked(&PolicyLock::AppRule(rule.id.clone())))
    {
        let label = if mode == RuleMode::Deny { String::new() } else { disabled.label.clone() };
        let edit = PolicyEdit::UpdateAppRule(AppRule { enabled: true, label, ..disabled.clone() });
        let wrapped = match scope {
            RuleScope::Persistent => ProfileEdit::Policy(edit),
            _ => ProfileEdit::Session(edit),
        };
        let mut edits = vec![wrapped];
        edits.extend(end_reveals);
        return RulePlan::Apply(edits);
    }
    let prefix = match scope {
        RuleScope::Persistent => "gui-app",
        _ => "gui-session-app",
    };
    let id = free_app_rule_id(prefix, state, saved_ids);
    let rule = AppRule { enabled: true, id, label: String::new(), mode, matcher, scope };
    let edit = PolicyEdit::AddAppRule(rule);
    let wrapped = match scope {
        RuleScope::Persistent => ProfileEdit::Policy(edit),
        _ => ProfileEdit::Session(edit),
    };
    let mut edits = vec![wrapped];
    edits.extend(end_reveals);
    RulePlan::Apply(edits)
}

pub(crate) fn free_app_rule_id(prefix: &str, state: &PrivacyPolicyState, saved_ids: &[String]) -> String {
    let taken = |id: &str| {
        state.policy().app_rules.iter().chain(&state.persistent_policy().app_rules).any(|r| r.id == id)
            || saved_ids.iter().any(|saved| saved == id)
    };
    (1..).map(|i| format!("{prefix}-{i}")).find(|id| !taken(id)).expect("free app rule id")
}

pub(crate) fn same_matcher(a: &AppMatch, b: &AppMatch) -> bool {
    opt_eq_ascii(a.app_id.as_deref(), b.app_id.as_deref())
        && opt_eq_ascii(a.wm_class.as_deref(), b.wm_class.as_deref())
        && opt_eq_ascii(a.executable.as_deref(), b.executable.as_deref())
        && opt_eq_ascii(a.bundle_id.as_deref(), b.bundle_id.as_deref())
        && opt_eq_folded(a.title_glob.as_deref(), b.title_glob.as_deref())
}

fn opt_eq_ascii(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (None, None) => true,
        _ => false,
    }
}

fn opt_eq_folded(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => fold_case(a) == fold_case(b),
        (None, None) => true,
        _ => false,
    }
}

fn fold_case(text: &str) -> Vec<char> {
    text.chars().flat_map(char::to_lowercase).map(|c| if c == 'ς' { 'σ' } else { c }).collect()
}

/// Returns an advisory note when saving an `Allow` rule may not immediately expose the app
/// (for example in Denylist mode or when a Deny rule / preset takes precedence).
pub(crate) fn allow_advisory(state: &PrivacyPolicyState, matcher: &AppMatch) -> Option<String> {
    let policy = state.policy();
    let mut notes = Vec::new();
    if policy.app_policy_mode == AppPolicyMode::Denylist && !policy.shields.mask_unknown_windows {
        notes.push("Allow rules take effect in Allowlist mode or with Mask unknown windows enabled.");
    }
    let probe = opendyv_platform::WindowIdentity {
        app_id: matcher.app_id.as_deref(),
        wm_class: matcher.wm_class.as_deref(),
        wm_instance: None,
        executable: matcher.executable.as_deref(),
        bundle_id: matcher.bundle_id.as_deref(),
        title: matcher.title_glob.as_deref(),
    };
    if matches!(policy.app_decision(&probe, Instant::now()), AppDecision::Denied(_)) {
        notes.push("An existing Deny rule or preset still takes precedence over Allow.");
    }
    (!notes.is_empty()).then(|| notes.join(" "))
}

/// Builds a default editable title glob from a sanitized local window title.
pub(crate) fn default_title_glob(title: Option<&str>) -> String {
    let Some(title) = title.map(str::trim).filter(|t| !t.is_empty()) else {
        return String::new();
    };
    wrap_title_glob(title)
}

/// Builds a default raw title glob from the original tracker title without trimming edge
/// whitespace (such as leading/trailing NBSP or spaces) so matching never silently broadens.
pub(crate) fn default_raw_title_glob(title: Option<&str>) -> String {
    let Some(title) = title.filter(|t| !t.trim().is_empty()) else {
        return String::new();
    };
    wrap_title_glob(title)
}

fn wrap_title_glob(title: &str) -> String {
    let mut out = String::with_capacity(title.len() + 2);
    if !title.starts_with('*') {
        out.push('*');
    }
    out.push_str(title);
    if !title.ends_with('*') {
        out.push('*');
    }
    out
}

/// Resolves whether the target still exists in the live snapshot when activating an App Lens.
pub(crate) fn resolve_live_lens_rect(
    provider: &PrivacyMaskProvider,
    display: &DisplayInfo,
    target: &TargetApp,
    target_scope: &LensTarget,
) -> Result<(WindowRect, bool), String> {
    let snapshot =
        provider.latest_windows().ok_or_else(|| "Window tracking is unavailable for this session.".to_owned())?;
    let display_rect = WindowRect::from(display);
    let matching: Vec<&WindowInfo> = snapshot.windows().iter().filter(|w| target_scope.holds(w)).collect();
    if matching.is_empty() {
        return Err(format!("{} is no longer open.", target.display_name));
    }
    let hull = matching
        .iter()
        .filter(|w| w.is_shown() && !w.bounds.is_empty())
        .map(|w| w.bounds)
        .reduce(|a, b| a.hull(&b))
        .and_then(|hull| hull.intersection(&display_rect))
        .ok_or_else(|| format!("{} is currently hidden or off the captured display.", target.display_name))?;
    Ok((hull, !snapshot.popups_known()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use opendyv_platform::{LensScope, LensSlot, PictureSize, WindowId};

    #[test]
    fn lens_release_pending_curtain_reports_masked_instead_of_visible_or_lensed() {
        let window = WindowInfo {
            id: WindowId(1),
            app_id: Some("org.example.Editor".into()),
            bounds: WindowRect::new(0, 0, 640, 400),
            is_visible: true,
            ..WindowInfo::default()
        };
        let policy = PrivacyPolicy::default();
        let now = Instant::now();

        let (badge, detail, _) =
            classify_one(&window, &policy, None, None, None, false, CurtainState::LensReleasePending, true, now);
        assert_eq!(badge, WindowBadge::Masked);
        assert!(detail.contains("releasing held input"), "{detail}");

        let slot = LensSlot::default();
        let lens = slot
            .show(
                LensScope::from(LensTarget::Window(WindowId(1))),
                window.bounds,
                PictureSize { width: 640, height: 400 },
            )
            .unwrap();
        let (badge, detail, _) = classify_one(
            &window,
            &policy,
            None,
            None,
            Some(lens.as_ref()),
            true,
            CurtainState::LensReleasePending,
            true,
            now,
        );
        assert_eq!(badge, WindowBadge::Masked);
        assert!(detail.contains("releasing held input"), "{detail}");
    }
}
