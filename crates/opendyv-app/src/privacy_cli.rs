use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use clap::Subcommand;
use opendyv_platform::{
    AppDecision, AppMatch, AppPolicyMode, AppRule, AutoShieldConfig, DenyMatch, DisplayDiscovery, DisplayInfo,
    InputGate, InputGateConfig, KnownWindows, MaskStyle, PlatformError, PolicyEdit, PolicyOrigin, PolicyRefusal,
    PrivacyPolicy, PrivacyPolicyHandle, PrivacyProfile, ProtectedSet, ProtectionReason, RegionKind, RegionMask,
    ResolveContext, RuleMode, RuleScope, SensitiveAppPreset, Shield, WindowId, WindowIdentity, WindowInfo, WindowRect,
    WindowSnapshot, WindowSource, WindowTrackingCapability, WindowTrackingProbe, WindowType, list_displays_detailed,
    probe_portal_window_lens, snapshot_window_tracking,
};
use serde::Serialize;

use crate::preferences::{Preferences, PreferencesError, ProfileEditError, preferences_path};
use crate::privacy_args::{AppField, AppMatcher, ParseProfile, parse_app, parse_title};
use crate::runner::privacy_counts;

const MAX_LOCAL_TEXT_CHARS: usize = 512;

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Show the active privacy profile, rule counts and compositor window-tracking capability
    Status {
        /// Inspect a specific saved or built-in profile instead of the active profile
        #[arg(long, value_name = "NAME", value_parser = ParseProfile)]
        profile: Option<PrivacyProfile>,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// List tracked windows and saved privacy rules
    List {
        /// Inspect a specific saved or built-in profile instead of the active profile
        #[arg(long, value_name = "NAME", value_parser = ParseProfile)]
        profile: Option<PrivacyProfile>,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
    /// Permanently block an application in saved privacy preferences
    #[command(name = "block-app")]
    BlockApp {
        /// App identity as [FIELD=]ID (app_id, wm_class, executable or bundle_id; any without FIELD=)
        #[arg(value_name = "NAME", value_parser = parse_app)]
        name: AppMatcher,
        /// Narrow the rule to windows whose title matches GLOB (* and ?)
        #[arg(long, value_name = "GLOB", value_parser = parse_title)]
        title: Option<String>,
        /// Edit a specific saved or built-in profile instead of the active profile
        #[arg(long, value_name = "NAME", value_parser = ParseProfile)]
        profile: Option<PrivacyProfile>,
    },
    /// Permanently allow an application in saved privacy preferences
    #[command(name = "allow-app")]
    AllowApp {
        /// App identity as [FIELD=]ID (app_id, wm_class, executable or bundle_id; any without FIELD=)
        #[arg(value_name = "NAME", value_parser = parse_app)]
        name: AppMatcher,
        /// Narrow the rule to windows whose title matches GLOB (* and ?)
        #[arg(long, value_name = "GLOB", value_parser = parse_title)]
        title: Option<String>,
        /// Edit a specific saved or built-in profile instead of the active profile
        #[arg(long, value_name = "NAME", value_parser = ParseProfile)]
        profile: Option<PrivacyProfile>,
    },
    /// Remove saved block rules for an application from privacy preferences
    #[command(name = "unblock-app")]
    UnblockApp {
        /// App identity as [FIELD=]ID (app_id, wm_class, executable or bundle_id; any without FIELD=)
        #[arg(value_name = "NAME", value_parser = parse_app)]
        name: AppMatcher,
        /// Remove only block rules matching this title glob
        #[arg(long, value_name = "GLOB", value_parser = parse_title)]
        title: Option<String>,
        /// Edit a specific saved or built-in profile instead of the active profile
        #[arg(long, value_name = "NAME", value_parser = ParseProfile)]
        profile: Option<PrivacyProfile>,
    },
}

pub fn run(command: Command) -> Result<()> {
    let path = preferences_path()?;
    match command {
        Command::Status { profile, json } => {
            let (probe, _) = snapshot_window_tracking();
            let report = build_status(
                &path,
                profile.as_ref(),
                probe,
                probe_portal_window_lens(),
                opendyv_platform::privacy::at_spi_available(),
                opendyv_platform::privacy::lock_monitor_available(),
            )?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_status_human(&report));
            }
            Ok(())
        }
        Command::List { profile, json } => {
            let (probe, snapshot) = snapshot_window_tracking();
            let displays = if snapshot.is_some() { authoritative_displays(list_displays_detailed()) } else { None };
            let report = build_list(&path, profile.as_ref(), probe, snapshot.as_ref(), displays.as_deref())?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else {
                print!("{}", format_list_human(&report));
            }
            Ok(())
        }
        Command::BlockApp { name, title, profile } => {
            let outcome = save_app_rule(&path, profile.as_ref(), &name, title.as_deref(), RuleMode::Deny)?;
            print!("{}", format_save_outcome(&outcome));
            Ok(())
        }
        Command::AllowApp { name, title, profile } => {
            let outcome = save_app_rule(&path, profile.as_ref(), &name, title.as_deref(), RuleMode::Allow)?;
            print!("{}", format_save_outcome(&outcome));
            Ok(())
        }
        Command::UnblockApp { name, title, profile } => {
            let outcome = unblock_app(&path, profile.as_ref(), &name, title.as_deref())?;
            print!("{}", format_unblock_outcome(&outcome));
            Ok(())
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct PreferencesMeta {
    path: String,
    status: &'static str,
}

#[derive(Debug, Clone, Serialize)]
struct StatusCounts {
    app_rules: usize,
    deny_app_rules: usize,
    allow_app_rules: usize,
    disabled_app_rules: usize,
    presets: usize,
    regions: usize,
    exclude_regions: usize,
    spotlights: usize,
    enabled_shields: usize,
    enabled_input_gates: usize,
    denied_hotkeys: usize,
    secret_patterns: usize,
}

#[derive(Debug, Clone, Serialize)]
struct AppLensCapability {
    desktop: bool,
    portal_window: bool,
}

#[derive(Debug, Clone, Serialize)]
struct Availability {
    available: bool,
}

#[derive(Debug, Clone, Serialize)]
struct StatusReport {
    preferences: PreferencesMeta,
    active_profile: PrivacyProfile,
    profile: PrivacyProfile,
    profiles: Vec<PrivacyProfile>,
    app_policy_mode: AppPolicyMode,
    mask_style: MaskStyle,
    counts: StatusCounts,
    presets: Vec<SensitiveAppPreset>,
    shields: AutoShieldConfig,
    input_gates: InputGateConfig,
    window_tracking: WindowTrackingProbe,
    app_lens: AppLensCapability,
    at_spi: Availability,
    lock_monitor: Availability,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum WindowStatus {
    Visible,
    Masked,
    Denied,
    NotAllowlisted,
    Pending,
    SelfWindow,
    Notification,
    Unknown,
}

impl WindowStatus {
    fn as_str(self) -> &'static str {
        match self {
            Self::Visible => "visible",
            Self::Masked => "masked",
            Self::Denied => "denied",
            Self::NotAllowlisted => "not_allowlisted",
            Self::Pending => "pending",
            Self::SelfWindow => "self_window",
            Self::Notification => "notification",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct ListedWindow {
    id: WindowId,
    app_id: Option<String>,
    wm_class: Option<String>,
    wm_instance: Option<String>,
    executable: Option<String>,
    bundle_id: Option<String>,
    title: Option<String>,
    workspace: Option<String>,
    window_type: WindowType,
    bounds: WindowRect,
    is_visible: bool,
    is_minimized: bool,
    is_focused: bool,
    is_self: bool,
    status: WindowStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_rule: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    matched_preset: Option<SensitiveAppPreset>,
}

#[derive(Debug, Clone, Serialize)]
struct ListedAppRule {
    id: String,
    label: String,
    mode: RuleMode,
    enabled: bool,
    #[serde(rename = "match")]
    matcher: AppMatch,
}

impl From<&AppRule> for ListedAppRule {
    fn from(rule: &AppRule) -> Self {
        Self {
            id: rule.id.clone(),
            label: rule.label.clone(),
            mode: rule.mode,
            enabled: rule.enabled,
            matcher: rule.matcher.clone(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
struct ListReport {
    active_profile: PrivacyProfile,
    profile: PrivacyProfile,
    evaluation_scope: &'static str,
    app_policy_mode: AppPolicyMode,
    window_tracking: WindowTrackingProbe,
    windows: Vec<ListedWindow>,
    presets: Vec<SensitiveAppPreset>,
    app_rules: Vec<ListedAppRule>,
    regions: Vec<RegionMask>,
}

#[derive(Debug, Clone)]
struct SaveOutcome {
    profile: PrivacyProfile,
    mode: RuleMode,
    spec: String,
    added: usize,
    enabled_existing: usize,
    already_enabled: usize,
    app_policy_mode: AppPolicyMode,
    mask_unknown_windows: bool,
    deny_rules_present: bool,
    matching_presets: Vec<SensitiveAppPreset>,
}

#[derive(Debug, Clone)]
struct UnblockOutcome {
    profile: PrivacyProfile,
    spec: String,
    removed: usize,
    matching_presets: Vec<SensitiveAppPreset>,
}

#[derive(Debug, thiserror::Error)]
enum CliEditError {
    #[error(transparent)]
    Edit(#[from] ProfileEditError),
    #[error(transparent)]
    Preferences(#[from] PreferencesError),
    #[error(transparent)]
    Refused(#[from] PolicyRefusal),
    #[error("{0}")]
    Message(String),
}

fn load_selected(
    path: &Path,
    profile: Option<&PrivacyProfile>,
) -> Result<(Preferences, &'static str, PrivacyProfile, PrivacyPolicy)> {
    let loaded = Preferences::load(path)?;
    let status = if loaded.is_some() { "loaded" } else { "missing" };
    let preferences = loaded.unwrap_or_default();
    let requested = profile.unwrap_or(&preferences.active_profile);
    let selected = preferences.resolve(requested).ok_or_else(|| {
        anyhow::anyhow!("unknown privacy profile `{}`; check the saved profiles in preferences.json", requested)
    })?;
    let policy =
        preferences.profile(&selected).ok_or_else(|| anyhow::anyhow!("unknown privacy profile `{selected}`"))?;
    // Validate the saved policy through PrivacyPolicyHandle so corrupt rules fail closed.
    let handle = PrivacyPolicyHandle::new(selected.clone(), policy)?;
    let policy = handle.load().persistent_policy().clone();
    Ok((preferences, status, selected, policy))
}

fn available_profiles(preferences: &Preferences) -> Vec<PrivacyProfile> {
    let mut names = PrivacyProfile::BUILT_INS.to_vec();
    for name in preferences.profiles.keys() {
        if !name.is_builtin() {
            names.push(name.clone());
        }
    }
    names
}

fn build_status(
    path: &Path,
    profile: Option<&PrivacyProfile>,
    window_tracking: WindowTrackingProbe,
    portal_window: bool,
    at_spi_available: bool,
    lock_monitor_available: bool,
) -> Result<StatusReport> {
    let (preferences, status, selected, policy) = load_selected(path, profile)?;
    let counts = privacy_counts(&policy);
    let disabled_app_rules = policy.app_rules.iter().filter(|rule| !rule.enabled).count();
    let enabled_shields = Shield::ALL.into_iter().filter(|&shield| policy.shields.get(shield)).count();
    let enabled_input_gates = InputGate::ALL.into_iter().filter(|&gate| policy.input_gates.get(gate)).count();
    let desktop_lens = window_tracking.capability == WindowTrackingCapability::Full;
    Ok(StatusReport {
        preferences: PreferencesMeta { path: path.display().to_string(), status },
        active_profile: preferences.active_profile.clone(),
        profile: selected,
        profiles: available_profiles(&preferences),
        app_policy_mode: policy.app_policy_mode,
        mask_style: policy.mask_style,
        counts: StatusCounts {
            app_rules: policy.app_rules.len(),
            deny_app_rules: counts.deny,
            allow_app_rules: counts.allow,
            disabled_app_rules,
            presets: policy.presets.len(),
            regions: policy.regions.len(),
            exclude_regions: counts.exclude,
            spotlights: counts.spotlight,
            enabled_shields,
            enabled_input_gates,
            denied_hotkeys: policy.input_gates.denied_hotkeys.len(),
            secret_patterns: policy.secret_patterns.entries().len(),
        },
        presets: policy.presets.iter().copied().collect(),
        shields: policy.shields,
        input_gates: policy.input_gates.clone(),
        window_tracking,
        app_lens: AppLensCapability { desktop: desktop_lens, portal_window },
        at_spi: Availability { available: at_spi_available },
        lock_monitor: Availability { available: lock_monitor_available },
    })
}

fn authoritative_displays(discovery: Result<DisplayDiscovery, PlatformError>) -> Option<Vec<DisplayInfo>> {
    discovery
        .ok()
        .filter(|discovery| discovery.geometry_authoritative && !discovery.displays.is_empty())
        .map(|discovery| discovery.displays)
}

fn build_list(
    path: &Path,
    profile: Option<&PrivacyProfile>,
    window_tracking: WindowTrackingProbe,
    snapshot: Option<&WindowSnapshot>,
    displays: Option<&[DisplayInfo]>,
) -> Result<ListReport> {
    let (preferences, _, selected, policy) = load_selected(path, profile)?;
    let now = Instant::now();
    let has_enabled_regions = policy.regions.iter().any(|region| region.enabled);
    let windows = snapshot
        .map(|snapshot| {
            let resolved = resolve_per_display(&policy, snapshot, displays, now);
            snapshot
                .windows()
                .iter()
                .map(|window| list_window(window, &policy, &resolved, displays, has_enabled_regions, now))
                .collect()
        })
        .unwrap_or_default();
    Ok(ListReport {
        active_profile: preferences.active_profile.clone(),
        profile: selected,
        evaluation_scope: "saved_profile",
        app_policy_mode: policy.app_policy_mode,
        window_tracking,
        windows,
        presets: policy.presets.iter().copied().collect(),
        app_rules: policy.app_rules.iter().map(ListedAppRule::from).collect(),
        regions: policy.regions.clone(),
    })
}

fn resolve_per_display(
    policy: &PrivacyPolicy,
    snapshot: &WindowSnapshot,
    displays: Option<&[DisplayInfo]>,
    now: Instant,
) -> Vec<(Option<DisplayInfo>, ProtectedSet)> {
    let mut eval_policy = policy.clone();
    if !snapshot.popups_known() {
        // Keep listing saved-policy statuses on Sway even when mask_notifications is enabled
        // (the Sway limit is already reported in window_tracking.limits).
        eval_policy.shields.mask_notifications = false;
    }
    let known = KnownWindows::default();
    let excluded_workspaces = BTreeSet::new();
    let resolve_for = |policy: &PrivacyPolicy, display: &DisplayInfo| {
        let context = ResolveContext {
            now,
            pixels_at: snapshot.taken_at(),
            display,
            max_snapshot_age: Duration::MAX,
            known_windows: &known,
            excluded_workspaces: &excluded_workspaces,
            excluded_displays: &[],
        };
        ProtectedSet::resolve(policy, Some(snapshot), &context).ok()
    };
    let Some(displays) = displays.filter(|displays| !displays.is_empty()) else {
        // Without display geometry, evaluate only window-level rules and fail closed for regions.
        eval_policy.regions.clear();
        let fallback = DisplayInfo {
            id: 0,
            name: String::new(),
            x: 0,
            y: 0,
            width: 0,
            height: 0,
            scale_factor: 1.0,
            is_primary: true,
        };
        return resolve_for(&eval_policy, &fallback).map(|set| vec![(None, set)]).unwrap_or_default();
    };
    displays
        .iter()
        .filter_map(|display| resolve_for(&eval_policy, display).map(|set| (Some(display.clone()), set)))
        .collect()
}

fn list_window(
    window: &WindowInfo,
    policy: &PrivacyPolicy,
    resolved: &[(Option<DisplayInfo>, ProtectedSet)],
    displays: Option<&[DisplayInfo]>,
    has_enabled_regions: bool,
    now: Instant,
) -> ListedWindow {
    let (status, matched_rule, matched_preset) =
        classify_window(window, policy, resolved, displays.is_some_and(|d| !d.is_empty()), has_enabled_regions, now);
    ListedWindow {
        id: window.id,
        app_id: window.app_id.as_deref().map(sanitize_local_text),
        wm_class: window.wm_class.as_deref().map(sanitize_local_text),
        wm_instance: window.wm_instance.as_deref().map(sanitize_local_text),
        executable: window.executable.as_deref().map(sanitize_local_text),
        bundle_id: window.bundle_id.as_deref().map(sanitize_local_text),
        title: window.title.as_deref().map(sanitize_local_text),
        workspace: window.workspace.as_deref().map(sanitize_local_text),
        window_type: window.window_type,
        bounds: window.bounds,
        is_visible: window.is_visible,
        is_minimized: window.is_minimized,
        is_focused: window.is_focused,
        is_self: window.is_self,
        status,
        matched_rule,
        matched_preset,
    }
}

fn classify_window(
    window: &WindowInfo,
    policy: &PrivacyPolicy,
    resolved: &[(Option<DisplayInfo>, ProtectedSet)],
    displays_known: bool,
    has_enabled_regions: bool,
    now: Instant,
) -> (WindowStatus, Option<String>, Option<SensitiveAppPreset>) {
    let identity = window.identity();
    if let Some((_, first_set)) = resolved.first() {
        if let Some(protection) = first_set.window(window.id) {
            return match protection.reason {
                ProtectionReason::SelfWindow => (WindowStatus::SelfWindow, None, None),
                ProtectionReason::DeniedApp => match policy.app_decision(&identity, now) {
                    AppDecision::Denied(DenyMatch::Rule(rule)) => (WindowStatus::Denied, Some(rule.id.clone()), None),
                    AppDecision::Denied(DenyMatch::Preset(preset)) => (WindowStatus::Denied, None, Some(preset)),
                    _ if window.is_auth_prompt && policy.presets.contains(&SensitiveAppPreset::AuthPrompts) => {
                        (WindowStatus::Denied, None, Some(SensitiveAppPreset::AuthPrompts))
                    }
                    _ => (WindowStatus::Denied, None, None),
                },
                ProtectionReason::NotAllowlisted => (WindowStatus::NotAllowlisted, None, None),
                ProtectionReason::UnknownWindow => (WindowStatus::Pending, None, None),
                ProtectionReason::Notification => (WindowStatus::Notification, None, None),
                ProtectionReason::ProtectedOwner
                | ProtectionReason::UnownedPopup
                | ProtectionReason::MaskedRegion
                | ProtectionReason::ExcludedWorkspace
                | ProtectionReason::ExcludedDisplay
                | ProtectionReason::OutsideLens => (WindowStatus::Masked, None, None),
            };
        }
        if !window.bounds.is_empty()
            && any_display_area_masks_window(window, resolved, displays_known && has_enabled_regions)
        {
            return (WindowStatus::Masked, None, None);
        }
        if has_enabled_regions && !displays_known {
            return (WindowStatus::Unknown, None, None);
        }
        return (WindowStatus::Visible, None, None);
    }

    if window.is_self && policy.shields.mask_self {
        return (WindowStatus::SelfWindow, None, None);
    }
    match policy.app_decision(&identity, now) {
        AppDecision::Denied(DenyMatch::Rule(rule)) => {
            return (WindowStatus::Denied, Some(rule.id.clone()), None);
        }
        AppDecision::Denied(DenyMatch::Preset(preset)) => {
            return (WindowStatus::Denied, None, Some(preset));
        }
        AppDecision::NotAllowlisted => {
            if window.is_auth_prompt && policy.presets.contains(&SensitiveAppPreset::AuthPrompts) {
                return (WindowStatus::Denied, None, Some(SensitiveAppPreset::AuthPrompts));
            }
            if window.is_notification && policy.shields.mask_notifications {
                return (WindowStatus::Notification, None, None);
            }
            return (WindowStatus::NotAllowlisted, None, None);
        }
        AppDecision::Allowed => {}
    }
    if window.is_auth_prompt && policy.presets.contains(&SensitiveAppPreset::AuthPrompts) {
        return (WindowStatus::Denied, None, Some(SensitiveAppPreset::AuthPrompts));
    }
    if window.is_notification && policy.shields.mask_notifications {
        return (WindowStatus::Notification, None, None);
    }
    if policy.shields.mask_unknown_windows
        && !policy
            .app_rules
            .iter()
            .any(|rule| rule.mode == RuleMode::Allow && rule.is_active(now) && rule.matcher.matches(&identity))
    {
        return (WindowStatus::Pending, None, None);
    }
    if has_enabled_regions && !displays_known {
        return (WindowStatus::Unknown, None, None);
    }
    (WindowStatus::Visible, None, None)
}

fn any_display_area_masks_window(
    window: &WindowInfo,
    resolved: &[(Option<DisplayInfo>, ProtectedSet)],
    check_regions: bool,
) -> bool {
    let mut overlapped_any = false;
    for (display, set) in resolved {
        let Some(display) = display else { continue };
        let Some(portion) = intersect_rect(window.bounds, WindowRect::from(display)) else {
            continue;
        };
        overlapped_any = true;
        if area_masks_window(portion, set, check_regions) {
            return true;
        }
    }
    if !overlapped_any {
        let fallback = window
            .display
            .and_then(|id| resolved.iter().find(|(d, _)| d.as_ref().is_some_and(|d| d.id == id)).map(|(_, set)| set))
            .or_else(|| resolved.iter().find(|(d, _)| d.as_ref().is_some_and(|d| d.is_primary)).map(|(_, set)| set))
            .or_else(|| resolved.first().map(|(_, set)| set));
        if let Some(set) = fallback {
            return area_masks_window(window.bounds, set, check_regions);
        }
    }
    false
}

fn intersect_rect(a: WindowRect, b: WindowRect) -> Option<WindowRect> {
    let left = i64::from(a.x).max(i64::from(b.x));
    let top = i64::from(a.y).max(i64::from(b.y));
    let right = (i64::from(a.x) + i64::from(a.width)).min(i64::from(b.x) + i64::from(b.width));
    let bottom = (i64::from(a.y) + i64::from(a.height)).min(i64::from(b.y) + i64::from(b.height));
    if left < right && top < bottom {
        Some(WindowRect::new(left as i32, top as i32, (right - left) as u32, (bottom - top) as u32))
    } else {
        None
    }
}

fn area_masks_window(bounds: WindowRect, set: &ProtectedSet, check_regions: bool) -> bool {
    let hit_cover = set.rects().iter().any(|rect| {
        rect.window.is_none()
            && rect.rect.intersection_area(&bounds) > 0
            && (rect.protection.reason == ProtectionReason::UnownedPopup
                || (check_regions && rect.protection.reason == ProtectionReason::MaskedRegion))
    });
    if hit_cover {
        return true;
    }
    if check_regions {
        let spotlights = set.spotlights();
        return !spotlights.is_empty() && !is_fully_covered(bounds, spotlights);
    }
    false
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

fn save_app_rule(
    path: &Path,
    profile: Option<&PrivacyProfile>,
    name: &AppMatcher,
    title: Option<&str>,
    mode: RuleMode,
) -> Result<SaveOutcome> {
    if matches!(name.field, Some(AppField::Executable) | None) && name.value.contains(['/', '\\']) {
        bail!(
            "executable rules take the executable name without a path (for example, `executable=keepassxc`), because window trackers report the executable basename rather than its full path"
        );
    }
    let spec = format_target_spec(name, title);
    let prefix = match mode {
        RuleMode::Deny => "cli-block-app",
        RuleMode::Allow => "cli-allow-app",
    };
    let matchers = build_matchers(name, title);
    let result: std::result::Result<SaveOutcome, CliEditError> =
        Preferences::edit_profile_file(path, profile, |target, handle| {
            let mut added = 0;
            let mut enabled_existing = 0;
            let mut already_enabled = 0;
            for matcher in &matchers {
                let existing = handle
                    .load()
                    .persistent_policy()
                    .app_rules
                    .iter()
                    .filter(|rule| rule.mode == mode && same_matcher(&rule.matcher, matcher))
                    .cloned()
                    .collect::<Vec<_>>();
                if existing.iter().any(|rule| rule.enabled) {
                    already_enabled += 1;
                    continue;
                }
                if let Some(disabled) = existing.into_iter().next() {
                    let label = if mode == RuleMode::Deny { String::new() } else { disabled.label };
                    handle.update(
                        PolicyEdit::UpdateAppRule(AppRule { enabled: true, label, ..disabled }),
                        PolicyOrigin::Profile,
                    )?;
                    enabled_existing += 1;
                    continue;
                }
                let id = next_rule_id(prefix, &handle.load().persistent_policy().app_rules);
                let rule = AppRule {
                    enabled: true,
                    id,
                    label: String::new(),
                    mode,
                    matcher: matcher.clone(),
                    scope: RuleScope::Persistent,
                };
                handle.update(PolicyEdit::AddAppRule(rule), PolicyOrigin::Profile)?;
                added += 1;
            }
            let state = handle.load();
            let policy = state.persistent_policy();
            let deny_rules_present = mode == RuleMode::Allow
                && policy.app_rules.iter().any(|rule| {
                    rule.enabled
                        && rule.mode == RuleMode::Deny
                        && (rule_matches_target(rule, name, title)
                            || (rule.matcher.title_glob.is_none() && rule_matches_target(rule, name, None)))
                });
            let matching_presets =
                if mode == RuleMode::Allow { presets_matching_target(policy, name, title) } else { Vec::new() };
            let changed = added > 0 || enabled_existing > 0;
            Ok((
                changed,
                SaveOutcome {
                    profile: target.clone(),
                    mode,
                    spec: spec.clone(),
                    added,
                    enabled_existing,
                    already_enabled,
                    app_policy_mode: policy.app_policy_mode,
                    mask_unknown_windows: policy.shields.mask_unknown_windows,
                    deny_rules_present,
                    matching_presets,
                },
            ))
        });
    match result {
        Ok(outcome) => Ok(outcome),
        Err(CliEditError::Edit(ProfileEditError::Unknown)) => {
            if let Some(requested) = profile {
                bail!("unknown privacy profile `{requested}`; check the saved profiles in preferences.json");
            }
            bail!("unknown privacy profile");
        }
        Err(err) => Err(err.into()),
    }
}

fn unblock_app(
    path: &Path,
    profile: Option<&PrivacyProfile>,
    name: &AppMatcher,
    title: Option<&str>,
) -> Result<UnblockOutcome> {
    let spec = format_target_spec(name, title);
    let result: std::result::Result<UnblockOutcome, CliEditError> =
        Preferences::edit_profile_file(path, profile, |target, handle| {
            let state = handle.load();
            let policy = state.persistent_policy();
            let ids: Vec<String> = policy
                .app_rules
                .iter()
                .filter(|rule| rule.mode == RuleMode::Deny && rule_matches_target(rule, name, title))
                .map(|rule| rule.id.clone())
                .collect();
            let matching_presets = presets_matching_target(policy, name, title);
            if ids.is_empty() {
                let mut msg = format!("no saved block rule in profile {target} matches {spec}");
                if !matching_presets.is_empty() {
                    let names = matching_presets.iter().map(|preset| preset.name()).collect::<Vec<_>>().join(", ");
                    let _ = write!(msg, "; preset(s) {names} still block this app");
                }
                return Err(CliEditError::Message(msg));
            }
            let removed = ids.len();
            for id in ids {
                handle.update(PolicyEdit::RemoveAppRule(id), PolicyOrigin::Profile)?;
            }
            Ok((true, UnblockOutcome { profile: target.clone(), spec: spec.clone(), removed, matching_presets }))
        });
    match result {
        Ok(outcome) => Ok(outcome),
        Err(CliEditError::Edit(ProfileEditError::Unknown)) => {
            if let Some(requested) = profile {
                bail!("unknown privacy profile `{requested}`; check the saved profiles in preferences.json");
            }
            bail!("unknown privacy profile");
        }
        Err(err) => Err(err.into()),
    }
}

fn build_matchers(name: &AppMatcher, title: Option<&str>) -> Vec<AppMatch> {
    let fields = name.field.map_or(AppField::ALL.to_vec(), |field| vec![field]);
    fields
        .into_iter()
        .map(|field| {
            let mut matcher = field.matcher(&name.value);
            matcher.title_glob = title.map(str::to_owned);
            matcher
        })
        .collect()
}

fn next_rule_id(prefix: &str, existing: &[AppRule]) -> String {
    (1..)
        .map(|n| format!("{prefix}-{n}"))
        .find(|id| !existing.iter().any(|rule| rule.id == *id))
        .expect("unbounded rule id sequence")
}

fn same_matcher(a: &AppMatch, b: &AppMatch) -> bool {
    opt_eq_ascii(a.app_id.as_deref(), b.app_id.as_deref())
        && opt_eq_ascii(a.wm_class.as_deref(), b.wm_class.as_deref())
        && opt_eq_ascii(a.executable.as_deref(), b.executable.as_deref())
        && opt_eq_ascii(a.bundle_id.as_deref(), b.bundle_id.as_deref())
        && opt_eq_folded(a.title_glob.as_deref(), b.title_glob.as_deref())
}

fn field_value_matches(field: AppField, query: &str, rule_value: &str) -> bool {
    match field {
        AppField::Executable if !query.contains(['/', '\\']) => {
            let basename = rule_value.rsplit(['/', '\\']).next().unwrap_or(rule_value);
            basename.eq_ignore_ascii_case(query)
        }
        _ => rule_value.eq_ignore_ascii_case(query),
    }
}

fn rule_matches_target(rule: &AppRule, name: &AppMatcher, title: Option<&str>) -> bool {
    let m = &rule.matcher;
    let identity_fields = [
        (AppField::AppId, m.app_id.as_deref()),
        (AppField::WmClass, m.wm_class.as_deref()),
        (AppField::Executable, m.executable.as_deref()),
        (AppField::BundleId, m.bundle_id.as_deref()),
    ];
    let identity_ok = match name.field {
        Some(target_field) => identity_fields.iter().any(|&(field, value)| {
            field == target_field && value.is_some_and(|v| field_value_matches(field, &name.value, v))
        }),
        None => identity_fields
            .iter()
            .any(|&(field, value)| value.is_some_and(|v| field_value_matches(field, &name.value, v))),
    };
    if !identity_ok {
        return false;
    }
    match title {
        Some(glob) => m.title_glob.as_deref().is_some_and(|existing| fold_case(existing) == fold_case(glob)),
        None => true,
    }
}

fn presets_matching_target(policy: &PrivacyPolicy, name: &AppMatcher, title: Option<&str>) -> Vec<SensitiveAppPreset> {
    let fields = name.field.map_or(AppField::ALL.to_vec(), |field| vec![field]);
    policy
        .presets
        .iter()
        .copied()
        .filter(|preset| {
            fields.iter().any(|&field| {
                let mut identity = WindowIdentity { title, ..WindowIdentity::default() };
                match field {
                    AppField::AppId => identity.app_id = Some(&name.value),
                    AppField::WmClass => identity.wm_class = Some(&name.value),
                    AppField::Executable => identity.executable = Some(&name.value),
                    AppField::BundleId => identity.bundle_id = Some(&name.value),
                }
                preset.matches(&identity)
            })
        })
        .collect()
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

fn format_target_spec(name: &AppMatcher, title: Option<&str>) -> String {
    let base = match name.field {
        Some(field) => format!("{}={}", field.name(), sanitize_local_text(&name.value)),
        None => sanitize_local_text(&name.value),
    };
    match title {
        Some(glob) => format!("{base} (title {})", sanitize_local_text(glob)),
        None => base,
    }
}

/// Removes terminal escape sequences (CSI, OSC, DCS/APC/PM/SOS, Fe/Fp/Fs), control characters,
/// and Unicode bidirectional override/isolate controls so untrusted local window titles and labels
/// are safe to print in single-line terminal output and local JSON.
pub(crate) fn sanitize_local_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len().min(MAX_LOCAL_TEXT_CHARS));
    let mut chars = text.chars().peekable();
    let mut prev_space = false;
    let mut written_chars = 0usize;
    let push_space = |out: &mut String, prev_space: &mut bool, written_chars: &mut usize| {
        if !*prev_space && !out.is_empty() && *written_chars < MAX_LOCAL_TEXT_CHARS {
            out.push(' ');
            *prev_space = true;
            *written_chars += 1;
        }
    };
    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    for next in chars.by_ref() {
                        if ('@'..='~').contains(&next) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x07' {
                            break;
                        }
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some('P' | '_' | '^' | 'X') => {
                    chars.next();
                    while let Some(next) = chars.next() {
                        if next == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                Some('(' | ')' | '*' | '+') => {
                    chars.next();
                    chars.next();
                }
                Some(next) if (' '..='~').contains(&next) => {
                    chars.next();
                }
                _ => {}
            }
            push_space(&mut out, &mut prev_space, &mut written_chars);
            continue;
        }
        if ch == '\u{009b}' {
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            push_space(&mut out, &mut prev_space, &mut written_chars);
            continue;
        }
        if is_bidi_control(ch) {
            continue;
        }
        if ch.is_control() || ch.is_whitespace() {
            push_space(&mut out, &mut prev_space, &mut written_chars);
            continue;
        }
        if written_chars >= MAX_LOCAL_TEXT_CHARS {
            break;
        }
        out.push(ch);
        prev_space = false;
        written_chars += 1;
    }
    out.trim_end().to_owned()
}

fn is_bidi_control(ch: char) -> bool {
    matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

fn format_mode(mode: AppPolicyMode) -> &'static str {
    match mode {
        AppPolicyMode::Denylist => "denylist",
        AppPolicyMode::Allowlist => "allowlist",
    }
}

fn format_mask_style(style: MaskStyle) -> &'static str {
    match style {
        MaskStyle::OpaqueLabeled => "opaque_labeled",
        MaskStyle::SolidBlack => "solid_black",
    }
}

fn format_tracking_summary(probe: &WindowTrackingProbe) -> String {
    let source = probe.source.map(|source| match source {
        WindowSource::X11 => "x11",
        WindowSource::Sway => "sway",
    });
    let raw = match (&probe.capability, source) {
        (WindowTrackingCapability::Full, Some(source)) => format!("full ({source})"),
        (WindowTrackingCapability::Full, None) => "full".into(),
        (WindowTrackingCapability::IdentityOnly, Some(source)) => format!("identity only ({source})"),
        (WindowTrackingCapability::IdentityOnly, None) => "identity only".into(),
        (WindowTrackingCapability::Unavailable { reason }, Some(source)) => format!("unavailable ({source}: {reason})"),
        (WindowTrackingCapability::Unavailable { reason }, None) => format!("unavailable ({reason})"),
    };
    sanitize_local_text(&raw)
}

fn format_status_human(report: &StatusReport) -> String {
    let mut out = String::new();
    let prefs_desc = match report.preferences.status {
        "loaded" => format!("loaded ({})", sanitize_local_text(&report.preferences.path)),
        _ => format!("none saved, using defaults ({})", sanitize_local_text(&report.preferences.path)),
    };
    let _ = writeln!(out, "Privacy status");
    let _ = writeln!(out, "  Preferences    : {prefs_desc}");
    let _ = writeln!(out, "  Active profile : {}", report.active_profile);
    if report.profile != report.active_profile {
        let _ = writeln!(out, "  Shown profile  : {}", report.profile);
    }
    let profiles = report.profiles.iter().map(PrivacyProfile::name).collect::<Vec<_>>().join(", ");
    let _ = writeln!(out, "  Profiles       : {profiles}");
    let _ = writeln!(out, "  App mode       : {}", format_mode(report.app_policy_mode));
    let _ = writeln!(out, "  Mask style     : {}", format_mask_style(report.mask_style));
    let c = &report.counts;
    let _ = writeln!(
        out,
        "  App rules      : {} total ({} deny, {} allow, {} disabled)",
        c.app_rules, c.deny_app_rules, c.allow_app_rules, c.disabled_app_rules
    );
    let _ = writeln!(
        out,
        "  Regions        : {} total ({} exclude, {} spotlight)",
        c.regions, c.exclude_regions, c.spotlights
    );
    let presets = if report.presets.is_empty() {
        "none".to_owned()
    } else {
        report.presets.iter().map(|preset| preset.name()).collect::<Vec<_>>().join(", ")
    };
    let _ = writeln!(out, "  Presets        : {} ({presets})", c.presets);
    let shields: Vec<&str> =
        Shield::ALL.into_iter().filter(|&shield| report.shields.get(shield)).map(Shield::name).collect();
    let shields_str = if shields.is_empty() { "none".to_owned() } else { shields.join(", ") };
    let _ = writeln!(out, "  Shields        : {} ({shields_str})", c.enabled_shields);
    let gates: Vec<&str> =
        InputGate::ALL.into_iter().filter(|&gate| report.input_gates.get(gate)).map(InputGate::name).collect();
    let gates_str = if gates.is_empty() { "none".to_owned() } else { gates.join(", ") };
    let _ = writeln!(out, "  Input gates    : {} ({gates_str})", c.enabled_input_gates);
    let hotkeys = if report.input_gates.denied_hotkeys.is_empty() {
        "none".to_owned()
    } else {
        report.input_gates.denied_hotkeys.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
    };
    let _ = writeln!(out, "  Denied hotkeys : {} ({hotkeys})", c.denied_hotkeys);
    let _ = writeln!(out, "  Secret patterns: {}", c.secret_patterns);
    let _ = writeln!(out, "  Tracking       : {}", format_tracking_summary(&report.window_tracking));
    for limit in &report.window_tracking.limits {
        let _ = writeln!(out, "  Limit          : {}", sanitize_local_text(limit));
    }
    let lens = match (report.app_lens.desktop, report.app_lens.portal_window) {
        (true, true) => "--app-lens and --workspace-lens; --app-lens portal, watch-only",
        (true, false) => "--app-lens and --workspace-lens",
        (false, true) => "--app-lens portal only, watch-only, since no window positions are readable",
        (false, false) => "unavailable, since no window positions are readable",
    };
    let _ = writeln!(out, "  App Lens       : {lens}");
    let _ = writeln!(out, "  AT-SPI2        : {}", if report.at_spi.available { "available" } else { "unavailable" });
    let _ =
        writeln!(out, "  Lock monitor   : {}", if report.lock_monitor.available { "available" } else { "unavailable" });
    out
}

fn format_list_human(report: &ListReport) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Profile: {} (active: {}, mode: {}, scope: saved profile)",
        report.profile,
        report.active_profile,
        format_mode(report.app_policy_mode)
    );
    let _ = writeln!(out, "Tracking: {}", format_tracking_summary(&report.window_tracking));
    for limit in &report.window_tracking.limits {
        let _ = writeln!(out, "  Limit: {}", sanitize_local_text(limit));
    }

    let _ = writeln!(out, "\nTracked windows ({}):", report.windows.len());
    if report.windows.is_empty() {
        if matches!(report.window_tracking.capability, WindowTrackingCapability::Unavailable { .. }) {
            let _ = writeln!(out, "  (window tracking unavailable)");
        } else {
            let _ = writeln!(out, "  (none)");
        }
    } else {
        for window in &report.windows {
            let app = window
                .app_id
                .as_deref()
                .or(window.wm_class.as_deref())
                .or(window.executable.as_deref())
                .or(window.bundle_id.as_deref())
                .or(window.wm_instance.as_deref())
                .unwrap_or("(unknown app)");
            let title = window.title.as_deref().unwrap_or("");
            let mut tags = vec![window.status.as_str().to_owned()];
            if let Some(rule) = &window.matched_rule {
                tags.push(format!("rule={}", sanitize_local_text(rule)));
            }
            if let Some(preset) = window.matched_preset {
                tags.push(format!("preset={}", preset.name()));
            }
            if window.is_focused {
                tags.push("focused".into());
            }
            if window.is_minimized {
                tags.push("minimized".into());
            } else if !window.is_visible {
                tags.push("hidden".into());
            }
            if let Some(ws) = &window.workspace {
                tags.push(format!("ws={ws}"));
            }
            if title.is_empty() {
                let _ = writeln!(out, "  {}  [{}]  {}", window.id, tags.join(", "), app);
            } else {
                let _ = writeln!(out, "  {}  [{}]  {} - {}", window.id, tags.join(", "), app, title);
            }
        }
    }

    let _ = writeln!(out, "\nSaved app rules ({}):", report.app_rules.len());
    if report.app_rules.is_empty() {
        let _ = writeln!(out, "  (none)");
    } else {
        for rule in &report.app_rules {
            let mode = match rule.mode {
                RuleMode::Deny => "deny",
                RuleMode::Allow => "allow",
            };
            let state = if rule.enabled { "enabled" } else { "disabled" };
            let matcher = format_matcher(&rule.matcher);
            if rule.label.is_empty() {
                let _ = writeln!(out, "  {}  [{mode}, {state}]  {matcher}", sanitize_local_text(&rule.id));
            } else {
                let _ = writeln!(
                    out,
                    "  {}  [{mode}, {state}]  {} ({})",
                    sanitize_local_text(&rule.id),
                    matcher,
                    sanitize_local_text(&rule.label)
                );
            }
        }
    }

    if !report.presets.is_empty() {
        let names = report.presets.iter().map(|preset| preset.name()).collect::<Vec<_>>().join(", ");
        let _ = writeln!(out, "\nEnabled presets ({}): {names}", report.presets.len());
    }
    if !report.regions.is_empty() {
        let _ = writeln!(out, "\nSaved regions ({}):", report.regions.len());
        for region in &report.regions {
            let kind = match region.kind {
                RegionKind::Exclude => "exclude",
                RegionKind::Spotlight => "spotlight",
            };
            let state = if region.enabled { "enabled" } else { "disabled" };
            let display = region.display.as_deref().map(sanitize_local_text);
            let display = display.as_deref().unwrap_or("all displays");
            let r = region.rect;
            let _ = writeln!(
                out,
                "  {}  [{kind}, {state}]  {display}  [{:.3}, {:.3}, {:.3}, {:.3}]",
                sanitize_local_text(&region.id),
                r.x(),
                r.y(),
                r.width(),
                r.height()
            );
        }
    }
    out
}

fn format_matcher(matcher: &AppMatch) -> String {
    let mut parts = Vec::new();
    for (name, value) in [
        ("app_id", matcher.app_id.as_deref()),
        ("wm_class", matcher.wm_class.as_deref()),
        ("executable", matcher.executable.as_deref()),
        ("bundle_id", matcher.bundle_id.as_deref()),
        ("title_glob", matcher.title_glob.as_deref()),
    ] {
        if let Some(value) = value {
            parts.push(format!("{name}={}", sanitize_local_text(value)));
        }
    }
    parts.join(" AND ")
}

fn format_save_outcome(outcome: &SaveOutcome) -> String {
    let mut out = String::new();
    let verb = match outcome.mode {
        RuleMode::Deny => "block",
        RuleMode::Allow => "allow",
    };
    let present_verb = match outcome.mode {
        RuleMode::Deny => "blocks",
        RuleMode::Allow => "allows",
    };
    let changed = outcome.added + outcome.enabled_existing;
    if changed == 0 {
        let _ = writeln!(out, "Profile {} already {present_verb} {}.", outcome.profile, outcome.spec);
    } else {
        let noun = if changed == 1 { "rule" } else { "rules" };
        let mut details = Vec::new();
        if outcome.added > 0 {
            details.push(format!("{} added", outcome.added));
        }
        if outcome.enabled_existing > 0 {
            details.push(format!("{} enabled", outcome.enabled_existing));
        }
        if outcome.already_enabled > 0 {
            details.push(format!("{} already present", outcome.already_enabled));
        }
        let _ = writeln!(
            out,
            "Saved {verb} {noun} for {} in profile {} ({}).",
            outcome.spec,
            outcome.profile,
            details.join(", ")
        );
    }
    if outcome.mode == RuleMode::Allow {
        if outcome.app_policy_mode == AppPolicyMode::Denylist && !outcome.mask_unknown_windows {
            let _ = writeln!(
                out,
                "Note: profile {} uses denylist mode without unknown-window masking; allow rules take effect in allowlist mode or with mask_unknown_windows enabled.",
                outcome.profile
            );
        }
        if outcome.deny_rules_present {
            let _ = writeln!(
                out,
                "Note: profile {} also has an enabled deny rule matching {}; deny rules take precedence over allow rules.",
                outcome.profile, outcome.spec
            );
        }
        if !outcome.matching_presets.is_empty() {
            let names = outcome.matching_presets.iter().map(|preset| preset.name()).collect::<Vec<_>>().join(", ");
            let _ = writeln!(
                out,
                "Note: preset(s) {names} in profile {} also block this app; presets take precedence over allow rules.",
                outcome.profile
            );
        }
    }
    out
}

fn format_unblock_outcome(outcome: &UnblockOutcome) -> String {
    let mut out = String::new();
    let noun = if outcome.removed == 1 { "rule" } else { "rules" };
    let _ = writeln!(
        out,
        "Removed {} block {noun} for {} from profile {}.",
        outcome.removed, outcome.spec, outcome.profile
    );
    if !outcome.matching_presets.is_empty() {
        let names = outcome.matching_presets.iter().map(|preset| preset.name()).collect::<Vec<_>>().join(", ");
        let _ = writeln!(out, "Note: preset(s) {names} still block this app in profile {}.", outcome.profile);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use opendyv_platform::{NormalizedRect, WindowQuery};

    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        dir
    }

    fn unavailable_probe() -> WindowTrackingProbe {
        WindowTrackingProbe {
            capability: WindowTrackingCapability::Unavailable { reason: "test unavailable".into() },
            source: None,
            limits: Vec::new(),
        }
    }

    #[test]
    fn sanitize_local_text_strips_ansi_osc_c1_control_and_bidi() {
        let raw = "\x1b]0;spoof\x07Bank \x1b[31mSecret\x1b[0m\r\n\t\u{202e}evil\u{009b}2K\x1bc end";
        let clean = sanitize_local_text(raw);
        assert_eq!(clean, "Bank Secret evil end");
        assert!(!clean.chars().any(char::is_control));
        assert!(!clean.chars().any(is_bidi_control));
    }

    #[test]
    fn app_and_title_combine_into_single_conjunctive_matchers_without_broadening() {
        let dir = private_dir();
        let path = dir.path().join("preferences.json");
        let name = parse_app("app_id=org.example.Browser").unwrap();
        let outcome = save_app_rule(&path, None, &name, Some("*Bank*"), RuleMode::Deny).unwrap();
        assert_eq!(outcome.added, 1);

        let prefs = Preferences::load(&path).unwrap().unwrap();
        let policy = prefs.profile(&PrivacyProfile::Default).unwrap();
        assert_eq!(policy.app_rules.len(), 1);
        let rule = &policy.app_rules[0];
        assert!(rule.label.is_empty(), "mask label must remain empty to avoid leaking app/title names");
        assert_eq!(rule.matcher.app_id.as_deref(), Some("org.example.Browser"));
        assert_eq!(rule.matcher.title_glob.as_deref(), Some("*Bank*"));

        let now = Instant::now();
        let bank = WindowIdentity {
            app_id: Some("org.example.Browser"),
            title: Some("Online Bank - Login"),
            ..Default::default()
        };
        let docs = WindowIdentity {
            app_id: Some("org.example.Browser"),
            title: Some("Docs - Reference"),
            ..Default::default()
        };
        let other_app_bank =
            WindowIdentity { app_id: Some("org.example.Notes"), title: Some("Bank Notes"), ..Default::default() };
        assert!(policy.app_decision(&bank, now).is_protected());
        assert!(!policy.app_decision(&docs, now).is_protected());
        assert!(!policy.app_decision(&other_app_bank, now).is_protected());
    }

    #[test]
    fn bare_name_with_title_requires_title_on_every_generated_rule() {
        let dir = private_dir();
        let path = dir.path().join("preferences.json");
        let name = parse_app("Firefox").unwrap();
        let outcome =
            save_app_rule(&path, Some(&PrivacyProfile::SingleApp), &name, Some("*Docs*"), RuleMode::Allow).unwrap();
        assert_eq!(outcome.added, 4);

        let prefs = Preferences::load(&path).unwrap().unwrap();
        let policy = prefs.profile(&PrivacyProfile::SingleApp).unwrap();
        assert_eq!(policy.app_rules.len(), 4);
        assert!(policy.app_rules.iter().all(|rule| rule.matcher.title_glob.as_deref() == Some("*Docs*")));

        let now = Instant::now();
        let allowed = WindowIdentity { wm_class: Some("firefox"), title: Some("Rust Docs"), ..Default::default() };
        let other_tab = WindowIdentity { wm_class: Some("firefox"), title: Some("Private Mail"), ..Default::default() };
        let other_app = WindowIdentity { wm_class: Some("Mail"), title: Some("Rust Docs"), ..Default::default() };
        assert_eq!(policy.app_decision(&allowed, now), AppDecision::Allowed);
        assert_eq!(policy.app_decision(&other_tab, now), AppDecision::NotAllowlisted);
        assert_eq!(policy.app_decision(&other_app, now), AppDecision::NotAllowlisted);
    }

    #[test]
    fn status_omits_sensitive_rule_region_and_secret_pattern_names() {
        let dir = private_dir();
        let path = dir.path().join("preferences.json");
        let mut prefs = Preferences::default();
        let mut policy = PrivacyPolicy::default();
        policy.app_rules.push(AppRule {
            enabled: true,
            id: "r-secret".into(),
            label: "SuperSecretVault".into(),
            mode: RuleMode::Deny,
            matcher: AppMatch {
                app_id: Some("org.example.SecretVault".into()),
                title_glob: Some("*Payroll*".into()),
                ..Default::default()
            },
            scope: RuleScope::Persistent,
        });
        policy.regions.push(RegionMask {
            id: "z-secret".into(),
            label: "PrivateChatZone".into(),
            kind: RegionKind::Exclude,
            display: None,
            rect: NormalizedRect::new(0.0, 0.0, 0.2, 0.2).unwrap(),
            enabled: true,
            scope: RuleScope::Persistent,
        });
        policy.secret_patterns = serde_json::from_str(r#"[{"literal":"SYNTHETIC_TOKEN_XYZ"}]"#).unwrap();
        prefs.profiles.insert(PrivacyProfile::Default, policy);
        prefs.save(&path).unwrap();

        let report = build_status(&path, None, unavailable_probe(), false, false, false).unwrap();
        let rendered = format!("{}\n{}", format_status_human(&report), serde_json::to_string(&report).unwrap());
        for forbidden in ["SuperSecretVault", "SecretVault", "Payroll", "PrivateChatZone", "SYNTHETIC_TOKEN_XYZ"] {
            assert!(!rendered.contains(forbidden), "status leaked {forbidden}: {rendered}");
        }
        assert_eq!(report.counts.app_rules, 1);
        assert_eq!(report.counts.deny_app_rules, 1);
        assert_eq!(report.counts.regions, 1);
        assert_eq!(report.counts.secret_patterns, 1);
    }

    #[test]
    fn list_classifies_windows_and_sanitizes_titles() {
        let dir = private_dir();
        let path = dir.path().join("preferences.json");
        save_app_rule(&path, None, &parse_app("app_id=org.example.Vault").unwrap(), None, RuleMode::Deny).unwrap();
        let snapshot = WindowSnapshot::new(
            1,
            WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: vec![
                    WindowInfo {
                        id: WindowId(1),
                        app_id: Some("org.example.Vault".into()),
                        title: Some("\x1b[31mVault\x1b[0m\nTitle".into()),
                        z_index: 0,
                        is_visible: true,
                        is_focused: true,
                        ..Default::default()
                    },
                    WindowInfo {
                        id: WindowId(2),
                        app_id: Some("org.example.Editor".into()),
                        title: Some("Notes \u{202e}txt".into()),
                        z_index: 1,
                        is_visible: true,
                        ..Default::default()
                    },
                ],
                shown_workspaces: Vec::new(),
                focus_known: true,
                popups_known: true,
            },
        )
        .unwrap();
        let probe = WindowTrackingProbe {
            capability: WindowTrackingCapability::Full,
            source: Some(WindowSource::Sway),
            limits: Vec::new(),
        };
        let report = build_list(&path, None, probe, Some(&snapshot), None).unwrap();
        assert_eq!(report.windows.len(), 2);
        assert_eq!(report.windows[0].status, WindowStatus::Denied);
        assert_eq!(report.windows[0].title.as_deref(), Some("Vault Title"));
        assert_eq!(report.windows[1].status, WindowStatus::Visible);
        assert_eq!(report.windows[1].title.as_deref(), Some("Notes txt"));
    }

    #[test]
    fn list_marks_windows_masked_by_saved_exclude_regions_and_spotlights() {
        let dir = private_dir();
        let path = dir.path().join("preferences.json");
        let dp1 = DisplayInfo {
            id: 1,
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width: 1000,
            height: 1000,
            scale_factor: 1.0,
            is_primary: true,
        };
        let dp2 = DisplayInfo {
            id: 2,
            name: "DP-2".into(),
            x: 1000,
            y: 0,
            width: 1000,
            height: 1000,
            scale_factor: 1.0,
            is_primary: false,
        };
        let snapshot = WindowSnapshot::new(
            1,
            WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: vec![
                    WindowInfo {
                        id: WindowId(1),
                        app_id: Some("org.example.Left".into()),
                        bounds: WindowRect::new(0, 0, 400, 400),
                        display: Some(1),
                        z_index: 0,
                        is_visible: true,
                        ..Default::default()
                    },
                    WindowInfo {
                        id: WindowId(2),
                        app_id: Some("org.example.Right".into()),
                        bounds: WindowRect::new(600, 0, 400, 400),
                        display: Some(1),
                        z_index: 1,
                        is_visible: true,
                        ..Default::default()
                    },
                    WindowInfo {
                        id: WindowId(3),
                        app_id: Some("org.example.Spanning".into()),
                        bounds: WindowRect::new(700, 500, 500, 300),
                        display: Some(1),
                        z_index: 2,
                        is_visible: true,
                        ..Default::default()
                    },
                ],
                shown_workspaces: Vec::new(),
                focus_known: true,
                popups_known: true,
            },
        )
        .unwrap();
        let probe = WindowTrackingProbe {
            capability: WindowTrackingCapability::Full,
            source: Some(WindowSource::X11),
            limits: Vec::new(),
        };

        // 1. Exclude region covering the left half of DP-1 masks Left, leaves Right & Spanning visible.
        let mut prefs = Preferences::default();
        prefs.profiles.insert(
            PrivacyProfile::Default,
            PrivacyPolicy {
                regions: vec![RegionMask {
                    id: "z-left".into(),
                    label: String::new(),
                    kind: RegionKind::Exclude,
                    display: Some("DP-1".into()),
                    rect: NormalizedRect::new(0.0, 0.0, 0.5, 1.0).unwrap(),
                    enabled: true,
                    scope: RuleScope::Persistent,
                }],
                ..PrivacyPolicy::default()
            },
        );
        prefs.save(&path).unwrap();
        let both = [dp1.clone(), dp2.clone()];
        let report = build_list(&path, None, probe.clone(), Some(&snapshot), Some(&both)).unwrap();
        assert_eq!(report.windows[0].status, WindowStatus::Masked);
        assert_eq!(report.windows[1].status, WindowStatus::Visible);
        assert_eq!(report.windows[2].status, WindowStatus::Visible);

        // 2. Exclude region on DP-2 covering the spanning window's DP-2 portion masks Spanning even
        // though its primary display is DP-1.
        prefs.profiles.insert(
            PrivacyProfile::Default,
            PrivacyPolicy {
                regions: vec![RegionMask {
                    id: "z-dp2".into(),
                    label: String::new(),
                    kind: RegionKind::Exclude,
                    display: Some("DP-2".into()),
                    rect: NormalizedRect::new(0.0, 0.0, 0.25, 1.0).unwrap(),
                    enabled: true,
                    scope: RuleScope::Persistent,
                }],
                ..PrivacyPolicy::default()
            },
        );
        prefs.save(&path).unwrap();
        let report = build_list(&path, None, probe.clone(), Some(&snapshot), Some(&both)).unwrap();
        assert_eq!(report.windows[0].status, WindowStatus::Visible);
        assert_eq!(report.windows[1].status, WindowStatus::Visible);
        assert_eq!(report.windows[2].status, WindowStatus::Masked);

        // 3. Spotlight covering only the right half of DP-1 leaves Right visible and masks Left;
        // a DP-2 spotlight excluding the spanning window's DP-2 portion also masks Spanning.
        prefs.profiles.insert(
            PrivacyProfile::Default,
            PrivacyPolicy {
                regions: vec![
                    RegionMask {
                        id: "s-right".into(),
                        label: String::new(),
                        kind: RegionKind::Spotlight,
                        display: Some("DP-1".into()),
                        rect: NormalizedRect::new(0.5, 0.0, 0.5, 1.0).unwrap(),
                        enabled: true,
                        scope: RuleScope::Persistent,
                    },
                    RegionMask {
                        id: "s-dp2-far".into(),
                        label: String::new(),
                        kind: RegionKind::Spotlight,
                        display: Some("DP-2".into()),
                        rect: NormalizedRect::new(0.5, 0.0, 0.5, 1.0).unwrap(),
                        enabled: true,
                        scope: RuleScope::Persistent,
                    },
                ],
                ..PrivacyPolicy::default()
            },
        );
        prefs.save(&path).unwrap();
        let report = build_list(&path, None, probe.clone(), Some(&snapshot), Some(&both)).unwrap();
        assert_eq!(report.windows[0].status, WindowStatus::Masked);
        assert_eq!(report.windows[1].status, WindowStatus::Visible);
        assert_eq!(report.windows[2].status, WindowStatus::Masked);

        // 4. If display discovery fails or reports non-authoritative geometry while enabled
        // regions exist, fail closed as `unknown` rather than reporting windows `visible`.
        let non_authoritative = authoritative_displays(Ok(DisplayDiscovery::with_authority(
            both.to_vec(),
            opendyv_platform::DisplayCoordinateSpace::Physical,
            false,
        )));
        assert!(non_authoritative.is_none());
        let report = build_list(&path, None, probe, Some(&snapshot), non_authoritative.as_deref()).unwrap();
        assert!(report.windows.iter().all(|w| w.status == WindowStatus::Unknown), "{:?}", report.windows);
    }
}
