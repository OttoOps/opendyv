use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::Path;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
#[cfg(target_os = "linux")]
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use clap::Subcommand;
use opendyv_platform::{
    AppDecision, AppMatch, AppPolicyMode, AppRule, AutoShieldConfig, DenyMatch, DisplayDiscovery, DisplayInfo,
    FallbackAppEntry, FallbackAppSource, InputGate, InputGateConfig, KnownWindows, MaskStyle, PickOptions, PickOutcome,
    PickedWindow, PickerCancellation, PickerFallback, PlatformError, PolicyEdit, PolicyOrigin, PolicyRefusal,
    PortalWindowLensFallback, PrivacyPolicy, PrivacyPolicyHandle, PrivacyProfile, ProtectedSet, ProtectionReason,
    RegionKind, RegionMask, ResolveContext, RuleMode, RuleScope, SensitiveAppPreset, Shield, WindowId, WindowIdentity,
    WindowInfo, WindowRect, WindowSnapshot, WindowSource, WindowTrackingCapability, WindowTrackingProbe, WindowType,
    list_displays_detailed, pick_window, probe_portal_window_lens, snapshot_window_tracking,
};
use serde::Serialize;

use crate::preferences::{LensDiagnostic, Preferences, PreferencesError, ProfileEditError, preferences_path};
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
    /// Interactively click a window to inspect its local identity and optionally block or allow it
    Pick {
        /// Permanently block the picked application in saved privacy preferences
        #[arg(long, conflicts_with = "allow", group = "persist")]
        block: bool,
        /// Permanently allow the picked application in saved privacy preferences
        #[arg(long, conflicts_with = "block", group = "persist")]
        allow: bool,
        /// Narrow the saved rule to windows whose title matches GLOB (* and ?)
        #[arg(long, value_name = "GLOB", value_parser = parse_title, requires = "persist")]
        title: Option<String>,
        /// Save to a specific saved or built-in profile instead of the active profile
        #[arg(long, value_name = "NAME", value_parser = ParseProfile)]
        profile: Option<PrivacyProfile>,
        /// Emit machine-readable JSON
        #[arg(long)]
        json: bool,
    },
}

pub fn run(command: Command) -> Result<ExitCode> {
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
            Ok(ExitCode::SUCCESS)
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
            Ok(ExitCode::SUCCESS)
        }
        Command::BlockApp { name, title, profile } => {
            let outcome = save_app_rule(&path, profile.as_ref(), &name, title.as_deref(), RuleMode::Deny)?;
            print!("{}", format_save_outcome(&outcome));
            Ok(ExitCode::SUCCESS)
        }
        Command::AllowApp { name, title, profile } => {
            let outcome = save_app_rule(&path, profile.as_ref(), &name, title.as_deref(), RuleMode::Allow)?;
            print!("{}", format_save_outcome(&outcome));
            Ok(ExitCode::SUCCESS)
        }
        Command::UnblockApp { name, title, profile } => {
            let outcome = unblock_app(&path, profile.as_ref(), &name, title.as_deref())?;
            print!("{}", format_unblock_outcome(&outcome));
            Ok(ExitCode::SUCCESS)
        }
        Command::Pick { block, allow, title, profile, json } => {
            let mode = if block {
                Some(RuleMode::Deny)
            } else if allow {
                Some(RuleMode::Allow)
            } else {
                None
            };
            // Validate saved preferences and requested profile before grabbing the pointer/overlay.
            let _ = load_selected(&path, profile.as_ref())?;
            let cancel = Arc::new(AtomicBool::new(false));
            let _interrupt_guard = install_interrupt_flag(Arc::clone(&cancel));
            let options = PickOptions::default().with_cancel(cancel).with_on_ready(|| {
                let _ = writeln!(std::io::stderr(), "Click a window to target (Esc or right-click to cancel)...");
                let _ = std::io::stderr().flush();
            });
            let outcome = pick_window(options)?;
            let report = handle_pick_outcome(&path, profile.as_ref(), mode, title.as_deref(), outcome)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&report)?);
            } else if report.is_success() {
                print!("{}", format_pick_human(&report, mode));
            } else {
                eprint!("{}", format_pick_human(&report, mode));
            }
            Ok(if report.is_success() { ExitCode::SUCCESS } else { ExitCode::FAILURE })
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
    saved_lens: Option<LensDiagnostic>,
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
        saved_lens: policy.lens.as_ref().map(LensDiagnostic::from_profile),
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
            overlay_window: None,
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
    let saved_lens = match report.saved_lens {
        Some(lens) => match lens.kind {
            opendyv_platform::ProfileLensKind::Portal => "portal, watch-only (from profile)".to_owned(),
            _ if lens.children => format!("{} with children (from profile)", lens.kind.name()),
            _ => format!("{} (from profile)", lens.kind.name()),
        },
        None => "none".to_owned(),
    };
    let _ = writeln!(out, "  Saved lens     : {saved_lens}");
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

const MAX_HUMAN_FALLBACK_SECTION: usize = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum PickReportOutcome {
    Picked,
    Cancelled,
    NoTarget,
    Ambiguous,
    Unsupported,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PickedWindowReport {
    pub id: WindowId,
    pub source: WindowSource,
    pub app_id: Option<String>,
    pub wm_class: Option<String>,
    pub wm_instance: Option<String>,
    pub executable: Option<String>,
    pub bundle_id: Option<String>,
    pub title: Option<String>,
    pub pid: Option<u32>,
    pub workspace: Option<String>,
    pub window_type: WindowType,
    pub bounds: WindowRect,
    pub is_self: bool,
    pub is_notification: bool,
    pub is_auth_prompt: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_spec: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct PickSavedReport {
    profile: PrivacyProfile,
    mode: RuleMode,
    spec: String,
    added: usize,
    enabled_existing: usize,
    already_enabled: usize,
    app_policy_mode: AppPolicyMode,
    mask_unknown_windows: bool,
    deny_rules_present: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    matching_presets: Vec<SensitiveAppPreset>,
}

impl From<SaveOutcome> for PickSavedReport {
    fn from(outcome: SaveOutcome) -> Self {
        Self {
            profile: outcome.profile,
            mode: outcome.mode,
            spec: outcome.spec,
            added: outcome.added,
            enabled_existing: outcome.enabled_existing,
            already_enabled: outcome.already_enabled,
            app_policy_mode: outcome.app_policy_mode,
            mask_unknown_windows: outcome.mask_unknown_windows,
            deny_rules_present: outcome.deny_rules_present,
            matching_presets: outcome.matching_presets,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct FallbackAppReport {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub wm_class: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub executable: Option<String>,
    pub sources: Vec<FallbackAppSource>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid_count: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rule_spec: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct PickerFallbackReport {
    pub reason: String,
    pub portal_window_lens: PortalWindowLensFallback,
    pub apps: Vec<FallbackAppReport>,
}

#[derive(Debug, Clone, Serialize)]
struct PickReport {
    outcome: PickReportOutcome,
    saved: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cancellation: Option<PickerCancellation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    window: Option<PickedWindowReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    rule: Option<PickSavedReport>,
    #[serde(skip_serializing_if = "Option::is_none")]
    fallback: Option<PickerFallbackReport>,
}

impl PickReport {
    fn is_success(&self) -> bool {
        self.outcome == PickReportOutcome::Picked
    }
}

/// Converts a picked window's preferred stable identity into a single-field `AppMatcher`.
/// Shared between `opendyv privacy pick` and GUI confirmation flows.
pub(crate) fn app_matcher_from_picked(picked: &PickedWindow) -> Option<AppMatcher> {
    let (field_name, value) = picked.primary_identity_spec()?;
    let field = match field_name {
        "app_id" => AppField::AppId,
        "wm_class" => AppField::WmClass,
        "executable" => AppField::Executable,
        "bundle_id" => AppField::BundleId,
        _ => return None,
    };
    Some(AppMatcher { field: Some(field), value: value.to_owned() })
}

/// Converts a fallback application entry into a single-field `AppMatcher`.
/// Shared between CLI fallback suggestions and GUI unsupported-compositor pickers.
#[allow(dead_code)]
pub(crate) fn app_matcher_from_fallback(entry: &FallbackAppEntry) -> Option<AppMatcher> {
    let matcher = entry.primary_app_match()?;
    if let Some(app_id) = matcher.app_id {
        Some(AppMatcher { field: Some(AppField::AppId), value: app_id })
    } else if let Some(wm_class) = matcher.wm_class {
        Some(AppMatcher { field: Some(AppField::WmClass), value: wm_class })
    } else {
        matcher.executable.map(|executable| AppMatcher { field: Some(AppField::Executable), value: executable })
    }
}

/// Produces a sanitized local-only representation of a picked window safe for CLI or GUI display.
pub(crate) fn sanitize_picked_window(picked: &PickedWindow) -> PickedWindowReport {
    let rule_spec =
        picked.primary_identity_spec().map(|(field, value)| format!("{field}={}", sanitize_local_text(value)));
    PickedWindowReport {
        id: picked.id,
        source: picked.source,
        app_id: picked.app_id.as_deref().map(sanitize_local_text),
        wm_class: picked.wm_class.as_deref().map(sanitize_local_text),
        wm_instance: picked.wm_instance.as_deref().map(sanitize_local_text),
        executable: picked.executable.as_deref().map(sanitize_local_text),
        bundle_id: picked.bundle_id.as_deref().map(sanitize_local_text),
        title: picked.title.as_deref().map(sanitize_local_text),
        pid: picked.pid,
        workspace: picked.workspace.as_deref().map(sanitize_local_text),
        window_type: picked.window_type,
        bounds: picked.bounds,
        is_self: picked.is_self,
        is_notification: picked.is_notification,
        is_auth_prompt: picked.is_auth_prompt,
        rule_spec,
    }
}

/// Produces a sanitized local-only representation of an unsupported-compositor fallback payload.
pub(crate) fn sanitize_picker_fallback(fallback: &PickerFallback) -> PickerFallbackReport {
    PickerFallbackReport {
        reason: sanitize_local_text(&fallback.reason),
        portal_window_lens: PortalWindowLensFallback {
            available: fallback.portal_window_lens.available,
            activatable: fallback.portal_window_lens.activatable,
            command: sanitize_local_text(&fallback.portal_window_lens.command),
            note: sanitize_local_text(&fallback.portal_window_lens.note),
        },
        apps: fallback
            .apps
            .iter()
            .map(|entry| FallbackAppReport {
                name: sanitize_local_text(&entry.name),
                app_id: entry.app_id.as_deref().map(sanitize_local_text),
                wm_class: entry.wm_class.as_deref().map(sanitize_local_text),
                executable: entry.executable.as_deref().map(sanitize_local_text),
                sources: entry.sources.clone(),
                pid_count: entry.pid_count,
                rule_spec: entry.primary_cli_spec().map(|spec| sanitize_local_text(&spec)),
            })
            .collect(),
    }
}

fn handle_pick_outcome(
    path: &Path,
    profile: Option<&PrivacyProfile>,
    mode: Option<RuleMode>,
    title: Option<&str>,
    outcome: PickOutcome,
) -> Result<PickReport> {
    match outcome {
        PickOutcome::Picked(picked) => {
            let window = sanitize_picked_window(&picked);
            let Some(matcher) = app_matcher_from_picked(&picked) else {
                return Ok(PickReport {
                    outcome: PickReportOutcome::Ambiguous,
                    saved: false,
                    cancellation: None,
                    reason: Some(
                        "the picked window has no stable app identity \
                         (app_id, bundle_id, wm_class or executable); no preferences were changed"
                            .into(),
                    ),
                    window: Some(window),
                    rule: None,
                    fallback: None,
                });
            };
            if let Some(rule_mode) = mode {
                let saved = save_app_rule(path, profile, &matcher, title, rule_mode)?;
                return Ok(PickReport {
                    outcome: PickReportOutcome::Picked,
                    saved: true,
                    cancellation: None,
                    reason: None,
                    window: Some(window),
                    rule: Some(saved.into()),
                    fallback: None,
                });
            }
            Ok(PickReport {
                outcome: PickReportOutcome::Picked,
                saved: false,
                cancellation: None,
                reason: None,
                window: Some(window),
                rule: None,
                fallback: None,
            })
        }
        PickOutcome::Cancelled(reason) => Ok(PickReport {
            outcome: PickReportOutcome::Cancelled,
            saved: false,
            cancellation: Some(reason),
            reason: Some(format!("window selection cancelled ({}); no preferences were changed", reason.label())),
            window: None,
            rule: None,
            fallback: None,
        }),
        PickOutcome::NoTarget { reason } => Ok(PickReport {
            outcome: PickReportOutcome::NoTarget,
            saved: false,
            cancellation: None,
            reason: Some(sanitize_local_text(&reason)),
            window: None,
            rule: None,
            fallback: None,
        }),
        PickOutcome::Ambiguous { reason } => Ok(PickReport {
            outcome: PickReportOutcome::Ambiguous,
            saved: false,
            cancellation: None,
            reason: Some(sanitize_local_text(&reason)),
            window: None,
            rule: None,
            fallback: None,
        }),
        PickOutcome::Unsupported(fallback) => Ok(PickReport {
            outcome: PickReportOutcome::Unsupported,
            saved: false,
            cancellation: None,
            reason: Some(sanitize_local_text(&fallback.reason)),
            window: None,
            rule: None,
            fallback: Some(sanitize_picker_fallback(&fallback)),
        }),
    }
}

fn format_pick_human(report: &PickReport, requested_mode: Option<RuleMode>) -> String {
    let suggested_cmd = match requested_mode {
        Some(RuleMode::Allow) => "allow-app",
        Some(RuleMode::Deny) | None => "block-app",
    };
    let mut out = String::new();
    match report.outcome {
        PickReportOutcome::Picked => {
            if let Some(window) = &report.window {
                let source = match window.source {
                    WindowSource::X11 => "x11",
                    WindowSource::Sway => "sway",
                };
                let _ = writeln!(out, "Picked window {} ({source})", window.id);
                if let Some(app_id) = &window.app_id {
                    let _ = writeln!(out, "  app_id      : {app_id}");
                }
                if let Some(wm_class) = &window.wm_class {
                    let _ = writeln!(out, "  wm_class    : {wm_class}");
                }
                if let Some(wm_instance) = &window.wm_instance {
                    let _ = writeln!(out, "  wm_instance : {wm_instance}");
                }
                if let Some(executable) = &window.executable {
                    let _ = writeln!(out, "  executable  : {executable}");
                }
                if let Some(bundle_id) = &window.bundle_id {
                    let _ = writeln!(out, "  bundle_id   : {bundle_id}");
                }
                if let Some(title) = &window.title
                    && !title.is_empty()
                {
                    let _ = writeln!(out, "  title       : {title} (local only)");
                }
                if let Some(pid) = window.pid {
                    let _ = writeln!(out, "  pid         : {pid}");
                }
                if let Some(workspace) = &window.workspace {
                    let _ = writeln!(out, "  workspace   : {workspace}");
                }
                if let Some(spec) = &window.rule_spec
                    && report.rule.is_none()
                {
                    let _ = writeln!(out, "  rule target : {spec}");
                }
            }
            if let Some(rule) = &report.rule {
                let outcome = SaveOutcome {
                    profile: rule.profile.clone(),
                    mode: rule.mode,
                    spec: rule.spec.clone(),
                    added: rule.added,
                    enabled_existing: rule.enabled_existing,
                    already_enabled: rule.already_enabled,
                    app_policy_mode: rule.app_policy_mode,
                    mask_unknown_windows: rule.mask_unknown_windows,
                    deny_rules_present: rule.deny_rules_present,
                    matching_presets: rule.matching_presets.clone(),
                };
                out.push_str(&format_save_outcome(&outcome));
            }
        }
        PickReportOutcome::Cancelled => {
            if let Some(reason) = &report.reason {
                let _ = writeln!(out, "{reason}");
            }
        }
        PickReportOutcome::NoTarget | PickReportOutcome::Ambiguous => {
            if let Some(reason) = &report.reason {
                let _ = writeln!(out, "{reason}");
            }
            if let Some(window) = &report.window {
                let _ = writeln!(out, "Picked window {} had no usable app identifier.", window.id);
            }
        }
        PickReportOutcome::Unsupported => {
            let _ = writeln!(out, "Interactive window picking is unavailable on this desktop.");
            if let Some(fallback) = &report.fallback {
                let _ = writeln!(out, "  Reason: {}", fallback.reason);
                let _ = writeln!(out, "\nAlternative 1 - Share a single window via XDG ScreenCast App Lens:");
                let portal = &fallback.portal_window_lens;
                let portal_state = if portal.available {
                    "ready"
                } else if portal.activatable {
                    "D-Bus activatable"
                } else {
                    "unavailable"
                };
                let _ = writeln!(out, "  Portal  : {portal_state} ({})", portal.note);
                let _ = writeln!(out, "  Command : {}", portal.command);

                let _ = writeln!(
                    out,
                    "\nAlternative 2 - Target an app by name from running processes and installed .desktop entries ({}):",
                    fallback.apps.len()
                );
                if fallback.apps.is_empty() {
                    let _ = writeln!(out, "  (no running processes or installed .desktop applications found)");
                } else {
                    let running: Vec<&FallbackAppReport> = fallback
                        .apps
                        .iter()
                        .filter(|app| app.sources.contains(&FallbackAppSource::RunningProcess))
                        .collect();
                    let installed_only: Vec<&FallbackAppReport> = fallback
                        .apps
                        .iter()
                        .filter(|app| {
                            !app.sources.contains(&FallbackAppSource::RunningProcess)
                                && app.sources.contains(&FallbackAppSource::InstalledDesktop)
                        })
                        .collect();
                    let write_entries = |out: &mut String, heading: &str, list: &[&FallbackAppReport]| {
                        if list.is_empty() {
                            return;
                        }
                        let _ = writeln!(out, "  {heading} ({}):", list.len());
                        for app in list.iter().take(MAX_HUMAN_FALLBACK_SECTION) {
                            let source_tags = app
                                .sources
                                .iter()
                                .map(|source| match source {
                                    FallbackAppSource::RunningProcess => "running",
                                    FallbackAppSource::InstalledDesktop => "desktop",
                                })
                                .collect::<Vec<_>>()
                                .join(", ");
                            if let Some(spec) = &app.rule_spec {
                                let _ = writeln!(
                                    out,
                                    "    [{source_tags}] {} -> opendyv privacy {suggested_cmd} {spec}",
                                    app.name
                                );
                            } else {
                                let _ = writeln!(out, "    [{source_tags}] {}", app.name);
                            }
                        }
                        if list.len() > MAX_HUMAN_FALLBACK_SECTION {
                            let extra = list.len() - MAX_HUMAN_FALLBACK_SECTION;
                            let _ = writeln!(out, "    ... and {extra} more (pass `--json` for the full list)");
                        }
                    };
                    write_entries(&mut out, "Running", &running);
                    write_entries(&mut out, "Installed .desktop applications", &installed_only);
                }
            }
        }
    }
    out
}

#[cfg(target_os = "linux")]
struct InterruptGuard {
    ids: Vec<signal_hook_registry::SigId>,
}

#[cfg(target_os = "linux")]
impl Drop for InterruptGuard {
    fn drop(&mut self) {
        for id in self.ids.drain(..) {
            signal_hook_registry::unregister(id);
        }
    }
}

#[cfg(target_os = "linux")]
fn install_interrupt_flag(cancel: Arc<AtomicBool>) -> InterruptGuard {
    let mut ids = Vec::new();
    for sig in [libc::SIGINT, libc::SIGTERM] {
        let flag = Arc::clone(&cancel);
        // SAFETY: closure only sets an AtomicBool, which is async-signal-safe.
        if let Ok(id) = unsafe {
            signal_hook_registry::register(sig, move || {
                flag.store(true, Ordering::Release);
            })
        } {
            ids.push(id);
        }
    }
    InterruptGuard { ids }
}

#[cfg(not(target_os = "linux"))]
struct InterruptGuard;

#[cfg(not(target_os = "linux"))]
fn install_interrupt_flag(_cancel: Arc<AtomicBool>) -> InterruptGuard {
    InterruptGuard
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
        policy.lens = Some(opendyv_platform::ProfileLens::App {
            field: None,
            value: "org.example.SecretLensApp".into(),
            children: true,
        });
        prefs.profiles.insert(PrivacyProfile::Default, policy);
        prefs.save(&path).unwrap();

        let report = build_status(&path, None, unavailable_probe(), false, false, false).unwrap();
        let rendered = format!("{}\n{}", format_status_human(&report), serde_json::to_string(&report).unwrap());
        for forbidden in
            ["SuperSecretVault", "SecretVault", "Payroll", "PrivateChatZone", "SYNTHETIC_TOKEN_XYZ", "SecretLensApp"]
        {
            assert!(!rendered.contains(forbidden), "status leaked {forbidden}: {rendered}");
        }
        assert!(rendered.contains("Saved lens     : app with children (from profile)\n"), "{rendered}");
        assert_eq!(
            report.saved_lens.map(|l| (l.kind, l.children)),
            Some((opendyv_platform::ProfileLensKind::App, true))
        );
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

    #[test]
    fn handle_pick_outcome_persists_block_and_allow_and_sanitizes_titles() {
        let dir = private_dir();
        let path = dir.path().join("preferences.json");

        let picked = PickedWindow {
            id: WindowId(0x201),
            source: WindowSource::Sway,
            app_id: Some("org.example.Vault".into()),
            wm_class: None,
            wm_instance: None,
            executable: Some("vault".into()),
            bundle_id: None,
            title: Some("\x1b]0;spoof\x07Secret \u{202e}Vault".into()),
            pid: Some(4242),
            bounds: WindowRect::new(10, 20, 400, 300),
            workspace: Some("1".into()),
            window_type: WindowType::Normal,
            is_self: false,
            is_notification: false,
            is_auth_prompt: false,
        };

        // 1. Inspect-only pick does not create preferences.json and sanitizes title.
        let inspect = handle_pick_outcome(&path, None, None, None, PickOutcome::Picked(picked.clone())).unwrap();
        assert!(inspect.is_success());
        assert!(!inspect.saved);
        assert!(!path.exists());
        let win = inspect.window.as_ref().unwrap();
        assert_eq!(win.title.as_deref(), Some("Secret Vault"));
        assert_eq!(win.rule_spec.as_deref(), Some("app_id=org.example.Vault"));

        // 2. --block persists a single deny rule with empty mask label and optional title glob.
        let blocked = handle_pick_outcome(
            &path,
            Some(&PrivacyProfile::Coding),
            Some(RuleMode::Deny),
            Some("*Private*"),
            PickOutcome::Picked(picked.clone()),
        )
        .unwrap();
        assert!(blocked.is_success());
        assert!(blocked.saved);
        let prefs = Preferences::load(&path).unwrap().unwrap();
        let coding = prefs.profile(&PrivacyProfile::Coding).unwrap();
        let added_rule = coding
            .app_rules
            .iter()
            .find(|rule| rule.matcher.app_id.as_deref() == Some("org.example.Vault"))
            .expect("picked Vault deny rule saved in Coding");
        assert_eq!(added_rule.mode, RuleMode::Deny);
        assert!(added_rule.label.is_empty());
        assert_eq!(added_rule.matcher.title_glob.as_deref(), Some("*Private*"));
        let coding_count = coding.app_rules.len();

        // 3. --allow persists an allow rule for an X11 WM_CLASS window without disturbing Coding.
        let x11_picked = PickedWindow {
            id: WindowId(0x305),
            source: WindowSource::X11,
            app_id: None,
            wm_class: Some("ExampleEditor".into()),
            wm_instance: Some("example-editor".into()),
            executable: Some("editor".into()),
            bundle_id: None,
            title: Some("Notes".into()),
            pid: Some(5000),
            bounds: WindowRect::new(0, 0, 640, 480),
            workspace: Some("0".into()),
            window_type: WindowType::Normal,
            is_self: false,
            is_notification: false,
            is_auth_prompt: false,
        };
        let allowed = handle_pick_outcome(
            &path,
            Some(&PrivacyProfile::SingleApp),
            Some(RuleMode::Allow),
            None,
            PickOutcome::Picked(x11_picked),
        )
        .unwrap();
        assert!(allowed.is_success());
        assert!(allowed.saved);
        let prefs2 = Preferences::load(&path).unwrap().unwrap();
        assert_eq!(prefs2.profile(&PrivacyProfile::Coding).unwrap().app_rules.len(), coding_count);
        let single = prefs2.profile(&PrivacyProfile::SingleApp).unwrap();
        assert_eq!(single.app_rules.len(), 1);
        assert_eq!(single.app_rules[0].mode, RuleMode::Allow);
        assert_eq!(single.app_rules[0].matcher.wm_class.as_deref(), Some("ExampleEditor"));
    }

    #[test]
    fn handle_pick_outcome_never_edits_on_cancel_ambiguity_no_target_missing_id_or_unsupported() {
        let dir = private_dir();
        let path = dir.path().join("preferences.json");

        let nameless = PickedWindow {
            id: WindowId(0x99),
            source: WindowSource::X11,
            app_id: None,
            wm_class: None,
            wm_instance: None,
            executable: None,
            bundle_id: None,
            title: Some("Untitled".into()),
            pid: None,
            bounds: WindowRect::new(0, 0, 100, 100),
            workspace: None,
            window_type: WindowType::Normal,
            is_self: false,
            is_notification: false,
            is_auth_prompt: false,
        };

        let cases = [
            PickOutcome::Cancelled(PickerCancellation::Escape),
            PickOutcome::Cancelled(PickerCancellation::RightClick),
            PickOutcome::Cancelled(PickerCancellation::Interrupted),
            PickOutcome::NoTarget { reason: "clicked background".into() },
            PickOutcome::Ambiguous { reason: "ambiguous popup".into() },
            PickOutcome::Picked(nameless),
            PickOutcome::Unsupported(PickerFallback {
                reason: "unsupported compositor".into(),
                portal_window_lens: PortalWindowLensFallback {
                    available: true,
                    activatable: false,
                    command: "opendyv run --app-lens portal".into(),
                    note: "ready".into(),
                },
                apps: vec![FallbackAppEntry {
                    name: "KeePassXC".into(),
                    app_id: Some("org.keepassxc.KeePassXC".into()),
                    wm_class: Some("KeePassXC".into()),
                    executable: Some("keepassxc".into()),
                    sources: vec![FallbackAppSource::InstalledDesktop],
                    pid_count: None,
                }],
            }),
        ];

        for outcome in cases {
            for mode in [None, Some(RuleMode::Deny), Some(RuleMode::Allow)] {
                let report = handle_pick_outcome(&path, None, mode, None, outcome.clone()).unwrap();
                assert!(!report.is_success(), "expected failure for {outcome:?} (mode={mode:?})");
                assert!(!report.saved, "must not save for {outcome:?} (mode={mode:?})");
                assert!(!path.exists(), "preferences.json must not be created for {outcome:?} (mode={mode:?})");
            }
        }

        // Verify fallback app matcher conversion for shared GUI reuse.
        let fallback_entry = FallbackAppEntry {
            name: "KeePassXC".into(),
            app_id: Some("org.keepassxc.KeePassXC".into()),
            wm_class: Some("KeePassXC".into()),
            executable: Some("keepassxc".into()),
            sources: vec![FallbackAppSource::RunningProcess, FallbackAppSource::InstalledDesktop],
            pid_count: Some(1),
        };
        let matcher = app_matcher_from_fallback(&fallback_entry).unwrap();
        assert_eq!(matcher.field, Some(AppField::AppId));
        assert_eq!(matcher.value, "org.keepassxc.KeePassXC");
    }
}
