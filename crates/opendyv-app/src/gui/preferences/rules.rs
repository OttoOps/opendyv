use std::time::Instant;

use anyhow::{Result, ensure};
use eframe::egui;
use opendyv_platform::{
    AppMatch, AppPolicyMode, AppRule, MaskStyle, PolicyEdit, PolicyLock, PrivacyPolicyState, RegionKind, RevealTarget,
    RuleMode, RuleScope, SensitiveAppPreset, WindowSource,
};

use super::{LOCK, PreferencesAction, ProfileEdit, Reveals, toggle};

fn scoped(scope: RuleScope, edit: PolicyEdit) -> ProfileEdit {
    match scope {
        RuleScope::Persistent => ProfileEdit::Policy(edit),
        _ => ProfileEdit::Session(edit),
    }
}

fn scope_label(scope: RuleScope) -> &'static str {
    match scope {
        RuleScope::Persistent => "Saved",
        RuleScope::Session => "Session only",
        RuleScope::TemporaryUntil(_) => "Temporary",
    }
}

fn choice<T: Copy + PartialEq>(ui: &mut egui::Ui, current: T, choices: [(T, &str); 2], locked: bool) -> Option<T> {
    let mut value = current;
    ui.horizontal_wrapped(|ui| {
        ui.add_enabled_ui(!locked, |ui| {
            for (option, label) in choices {
                ui.selectable_value(&mut value, option, label);
            }
        });
        if locked {
            ui.small(LOCK);
        }
    });
    (value != current).then_some(value)
}

#[derive(Default)]
pub(super) struct Applications {
    pub(super) draft: Option<AppRule>,
    /// Stores `(sanitized_display, raw_title_glob)` while editing a saved rule whose stored
    /// `title_glob` differs from `sanitize_local_text`, keeping raw ANSI/BiDi/control characters
    /// out of the editor while preserving exact matching semantics unless the user edits the glob.
    raw_title_glob: Option<(String, String)>,
}

impl Applications {
    pub(super) fn ui(
        &mut self,
        ui: &mut egui::Ui,
        state: &PrivacyPolicyState,
        source: Option<WindowSource>,
        live: bool,
        reveals: &Reveals,
        launcher_actions: &mut PreferencesAction,
    ) -> Result<Option<ProfileEdit>> {
        if source.is_none() {
            ui.colored_label(ui.visuals().warn_fg_color, "Global window tracking unavailable");
            ui.label("On desktops such as GNOME or KDE Wayland, rules that need tracking prevent full-display sharing from starting. During sharing they block video and input.");
            ui.small("Alternatives include Portal App Lens, region masks, the panic curtain and --ghost.");
            ui.separator();
        }
        let policy = state.policy();
        let locked = state.is_locked(&PolicyLock::AppPolicyMode);
        let mut action = choice(
            ui,
            policy.app_policy_mode,
            [(AppPolicyMode::Denylist, "Denylist"), (AppPolicyMode::Allowlist, "Allowlist")],
            locked,
        )
        .map(|mode| ProfileEdit::Policy(PolicyEdit::SetAppPolicyMode(mode)));
        ui.small(match policy.app_policy_mode {
            AppPolicyMode::Denylist => "Share by default. Deny rules and presets block matches.",
            AppPolicyMode::Allowlist => "Share only Allow matches. Deny rules and presets take priority.",
        });
        ui.separator();
        ui.strong("Application rules");
        if let Some(draft) = &mut self.draft {
            if let Some(edit) = rule_form(ui, draft, self.raw_title_glob.as_ref(), state, live, source)? {
                action = Some(edit);
            } else if ui.button("Cancel").clicked() {
                self.draft = None;
                self.raw_title_glob = None;
            }
        } else {
            ui.horizontal_wrapped(|ui| {
                if ui.button("New rule").clicked() {
                    let mode = if policy.app_policy_mode == AppPolicyMode::Allowlist && !locked {
                        RuleMode::Allow
                    } else {
                        RuleMode::Deny
                    };
                    self.raw_title_glob = None;
                    self.draft = Some(AppRule {
                        id: String::new(),
                        label: String::new(),
                        enabled: true,
                        scope: RuleScope::Persistent,
                        mode,
                        matcher: AppMatch::default(),
                    });
                }
                if ui
                    .button("Pick window")
                    .on_hover_text(
                        "Click a window on screen (or open the fallback app list) to block, allow, or lens it",
                    )
                    .clicked()
                {
                    launcher_actions.pick_window = true;
                }
                if ui
                    .button("Running windows")
                    .on_hover_text("Open the live searchable running-windows list with status badges and quick actions")
                    .clicked()
                {
                    launcher_actions.open_windows = true;
                }
            });
            for rule in &policy.app_rules {
                let rule_locked = state.is_locked(&PolicyLock::AppRule(rule.id.clone()));
                ui.push_id(&rule.id, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.strong(if rule.label.is_empty() { &rule.id } else { &rule.label });
                        ui.label(format!("{:?} · {}", rule.mode, scope_label(rule.scope)));
                        if rule_locked {
                            ui.small(LOCK);
                        }
                    });
                    let m = &rule.matcher;
                    for (name, value) in [
                        ("App ID", &m.app_id),
                        ("WM_CLASS", &m.wm_class),
                        ("Executable", &m.executable),
                        ("Bundle ID", &m.bundle_id),
                        ("Title glob", &m.title_glob),
                    ] {
                        if let Some(value) = value {
                            if live && name == "Title glob" {
                                ui.small("Title glob hidden during sharing");
                            } else {
                                ui.small(format!("{name} = {}", crate::privacy_cli::sanitize_local_text(value)));
                            }
                        }
                    }
                    match_warnings(ui, m, source);
                    ui.horizontal_wrapped(|ui| {
                        let mut enabled = rule.enabled;
                        let cannot_enable = locked && rule.mode == RuleMode::Allow && !enabled;
                        if ui
                            .add_enabled(!rule_locked && !cannot_enable, egui::Checkbox::new(&mut enabled, "Enabled"))
                            .changed()
                        {
                            action = Some(scoped(
                                rule.scope,
                                PolicyEdit::UpdateAppRule(AppRule { enabled, ..rule.clone() }),
                            ));
                        }
                        if ui.add_enabled(!rule_locked, egui::Button::new("Edit")).clicked() {
                            let mut cloned = rule.clone();
                            self.raw_title_glob = rule.matcher.title_glob.as_deref().and_then(|raw| {
                                let sanitized = crate::privacy_cli::sanitize_local_text(raw);
                                if sanitized != raw {
                                    let raw_owned = raw.to_owned();
                                    cloned.matcher.title_glob = (!sanitized.is_empty()).then_some(sanitized.clone());
                                    Some((sanitized, raw_owned))
                                } else {
                                    None
                                }
                            });
                            self.draft = Some(cloned);
                        }
                        if ui.add_enabled(!rule_locked, egui::Button::new("Remove")).clicked() {
                            action = Some(scoped(rule.scope, PolicyEdit::RemoveAppRule(rule.id.clone())));
                        }
                        if rule.mode == RuleMode::Deny && rule.is_active(Instant::now()) {
                            let reveal = reveals.button(ui, state, &RevealTarget::AppRule(rule.id.clone()));
                            action = reveal.or(action.take());
                        }
                    });
                });
            }
        }
        ui.separator();
        ui.strong("Block sensitive applications");
        ui.small("Each preset blocks any match in its read-only list.");
        for preset in SensitiveAppPreset::ALL {
            let label = match preset {
                SensitiveAppPreset::PasswordManagers => "Password managers",
                SensitiveAppPreset::Authenticators => "2FA authenticators",
                SensitiveAppPreset::AuthPrompts => "Authentication prompts",
                SensitiveAppPreset::PrivateBrowsing => "Private browsing titles",
                SensitiveAppPreset::ChatMail => "Chat & mail",
                SensitiveAppPreset::Terminals => "Terminals",
            };
            ui.push_id(preset, |ui| {
                if let Some(on) =
                    toggle(ui, label, policy.presets.contains(&preset), state.is_locked(&PolicyLock::Preset(preset)))
                {
                    action = Some(ProfileEdit::Policy(if on {
                        PolicyEdit::AddPreset(preset)
                    } else {
                        PolicyEdit::RemovePreset(preset)
                    }));
                }
                if policy.presets.contains(&preset) {
                    ui.horizontal_wrapped(|ui| {
                        let reveal = reveals.button(ui, state, &RevealTarget::Preset(preset));
                        action = reveal.or(action.take());
                    });
                }
                ui.collapsing("Matches", |ui| {
                    for (field, value) in preset.match_list() {
                        ui.monospace(format!("{field} = {value}"));
                    }
                });
            });
        }
        Ok(action)
    }
}

fn match_warnings(ui: &mut egui::Ui, matcher: &AppMatch, source: Option<WindowSource>) {
    let Some(source) = source else { return };
    let color = ui.visuals().warn_fg_color;
    match source {
        WindowSource::X11 => {
            if matcher.app_id.is_some() {
                ui.colored_label(color, "This rule cannot match on X11. Use WM_CLASS instead of App ID.");
            }
        }
        WindowSource::Sway => {
            if matcher.app_id.is_some() && matcher.wm_class.is_some() {
                ui.colored_label(color, "Use separate rules for native App ID and XWayland WM_CLASS on Sway.");
            }
        }
        WindowSource::Win32 => {
            if matcher.app_id.is_some() || matcher.wm_class.is_some() {
                ui.colored_label(color, "This rule cannot match on Windows. Use Executable or Title glob instead.");
            }
        }
        WindowSource::CoreGraphics => {
            if matcher.app_id.is_some() || matcher.wm_class.is_some() {
                ui.colored_label(
                    color,
                    "This rule cannot match on macOS. Use Bundle ID, Executable or Title glob instead.",
                );
            }
        }
    }
    if source != WindowSource::CoreGraphics && matcher.bundle_id.is_some() {
        ui.colored_label(color, "This rule cannot match here. The tracker does not report Bundle ID.");
    }
    if matcher.executable.as_deref().is_some_and(|exe| exe.contains(['/', '\\'])) {
        ui.colored_label(color, "This rule cannot match here. Enter the executable name without its path.");
    }
}

fn rule_form(
    ui: &mut egui::Ui,
    draft: &mut AppRule,
    raw_title_glob: Option<&(String, String)>,
    state: &PrivacyPolicyState,
    live: bool,
    source: Option<WindowSource>,
) -> Result<Option<ProfileEdit>> {
    let adding = draft.id.is_empty();
    ui.horizontal_wrapped(|ui| {
        ui.selectable_value(&mut draft.mode, RuleMode::Deny, "Deny");
        ui.add_enabled_ui(!state.is_locked(&PolicyLock::AppPolicyMode), |ui| {
            ui.selectable_value(&mut draft.mode, RuleMode::Allow, "Allow");
        });
        ui.small(scope_label(draft.scope));
    });
    ui.small("Fill at least one match field. All filled fields must match. Use * or ? in a title glob.");
    ui.small("Labels can appear on shared masks. Leave the label blank for a generic mask.");
    if let Some(source) = source {
        ui.small(match source {
            WindowSource::X11 => "X11 can report WM_CLASS, executable name and title.",
            WindowSource::Sway => {
                "Sway can report App ID for native windows, WM_CLASS for XWayland, executable name and title."
            }
            WindowSource::Win32 => "Windows can report executable name and title.",
            WindowSource::CoreGraphics => "macOS can report Bundle ID, executable name and title.",
        });
    }
    let m = &mut draft.matcher;
    egui::Grid::new("rule_fields").show(ui, |ui| {
        ui.label("Label");
        ui.text_edit_singleline(&mut draft.label);
        ui.end_row();
        for (name, field, hidden) in [
            ("App ID", &mut m.app_id, false),
            ("WM_CLASS", &mut m.wm_class, false),
            ("Executable", &mut m.executable, false),
            ("Bundle ID", &mut m.bundle_id, false),
            ("Title glob", &mut m.title_glob, live),
        ] {
            ui.label(name);
            let value = field.get_or_insert_default();
            ui.add(egui::TextEdit::singleline(value).password(hidden));
            if value.is_empty() {
                *field = None;
            }
            ui.end_row();
        }
    });
    if let Some((sanitized, _)) = raw_title_glob
        && m.title_glob.as_deref().unwrap_or("") == sanitized
    {
        ui.small("Unedited title glob keeps its exact saved pattern.");
    }
    match_warnings(ui, m, source);
    if !ui.button(if adding { "Add rule" } else { "Save rule" }).clicked() {
        return Ok(None);
    }
    let mut rule = draft.clone();
    if let Some((sanitized, raw)) = raw_title_glob
        && rule.matcher.title_glob.as_deref().unwrap_or("") == sanitized
    {
        rule.matcher.title_glob = Some(raw.clone());
    }
    ensure!(rule.matcher != AppMatch::default(), "Enter an app identifier or a title glob.");
    if adding {
        rule.id = (1..)
            .map(|i| format!("gui-app-{i}"))
            .find(|id| {
                !state.policy().app_rules.iter().chain(&state.persistent_policy().app_rules).any(|r| &r.id == id)
            })
            .expect("free app rule id");
        Ok(Some(ProfileEdit::Policy(PolicyEdit::AddAppRule(rule))))
    } else {
        Ok(Some(scoped(rule.scope, PolicyEdit::UpdateAppRule(rule))))
    }
}

pub(super) fn regions(ui: &mut egui::Ui, state: &PrivacyPolicyState, reveals: &Reveals) -> Option<ProfileEdit> {
    let policy = state.policy();
    ui.strong("Mask appearance");
    let mut action = choice(
        ui,
        policy.mask_style,
        [(MaskStyle::OpaqueLabeled, "Opaque labeled"), (MaskStyle::SolidBlack, "Solid black")],
        state.is_locked(&PolicyLock::MaskStyle),
    )
    .map(|style| ProfileEdit::Policy(PolicyEdit::SetMaskStyle(style)));
    ui.separator();
    ui.strong("Mask zones");
    let saved = &state.persistent_policy().regions;
    if policy.regions.is_empty() && saved.is_empty() {
        ui.label("No mask zones.");
    }
    let now = Instant::now();
    let hidden = saved.iter().filter(|saved| !policy.regions.iter().any(|r| r.id == saved.id));
    for region in policy.regions.iter().chain(hidden) {
        let overridden = region.scope == RuleScope::Persistent && !policy.regions.contains(region);
        let locked = state.is_locked(&PolicyLock::Region(region.id.clone()));
        let active = region.scope.is_active(now);
        let rect = region.rect;
        let kind = match region.kind {
            RegionKind::Exclude => "Exclude",
            RegionKind::Spotlight => "Spotlight",
        };
        ui.push_id(&region.id, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.strong(if region.label.is_empty() { &region.id } else { &region.label });
                ui.label(format!("{kind} · {}", if active { scope_label(region.scope) } else { "Expired" }));
                if locked {
                    ui.small(LOCK);
                }
            });
            ui.label(format!(
                "{} · x {}  y {}  width {}  height {}",
                region.display.as_deref().unwrap_or("All displays"),
                rect.x(),
                rect.y(),
                rect.width(),
                rect.height()
            ));
            if overridden {
                ui.small("Removed for this session. Editing restores the saved zone.");
            } else if region.scope != RuleScope::Persistent && saved.iter().any(|r| r.id == region.id) {
                ui.small("This session overrides a saved zone. Promotion replaces the saved zone.");
            }
            ui.horizontal_wrapped(|ui| {
                let mut updated = region.clone();
                if overridden {
                    updated.enabled = false;
                }
                let enable_locked = !updated.enabled && state.spotlight_lock(region).is_some();
                if ui
                    .add_enabled(
                        !locked && !enable_locked && active,
                        egui::Checkbox::new(&mut updated.enabled, "Enabled"),
                    )
                    .changed()
                {
                    action = Some(scoped(region.scope, PolicyEdit::UpdateRegion(updated)));
                }
                if enable_locked {
                    ui.small(format!("{LOCK} · Spotlight"));
                }
                if region.scope != RuleScope::Persistent
                    && ui.add_enabled(!locked && active, egui::Button::new("Promote to permanent")).clicked()
                {
                    action = Some(ProfileEdit::Policy(PolicyEdit::PromoteRegion(region.id.clone())));
                }
                if ui.add_enabled(!locked, egui::Button::new("Delete")).clicked() {
                    action = Some(scoped(region.scope, PolicyEdit::RemoveRegion(region.id.clone())));
                }
                if region.kind == RegionKind::Exclude && region.enabled && active && !overridden {
                    let reveal = reveals.button(ui, state, &RevealTarget::Region(region.id.clone()));
                    action = reveal.or(action.take());
                }
            });
            ui.separator();
        });
    }
    action
}
