use super::*;
use crate::runner::privacy_counts;
use opendyv_auth::sanitize_diagnostic_text;
use opendyv_platform::{AppPolicyMode, PendingWindow, PrivacyPolicy, RuleMode};

#[derive(Default)]
pub(super) struct Badge {
    pub(super) saved: Option<String>,
    open: bool,
    error: bool,
}

fn summary(policy: &PrivacyPolicy, curtain: bool) -> String {
    let counts = privacy_counts(policy);
    let mode = match policy.app_policy_mode {
        AppPolicyMode::Allowlist => "allowlist",
        AppPolicyMode::Denylist => "denylist",
    };
    let curtain = if curtain { "CURTAIN ON · " } else { "" };
    format!(
        "Privacy: {curtain}{mode} · Apps {} deny / {} allow · Zones {} · Spotlights {}",
        counts.deny, counts.allow, counts.exclude, counts.spotlight
    )
}

pub(super) fn saved_summary(saved: &Preferences) -> Option<String> {
    saved.profile(&saved.active_profile).map(|policy| summary(&policy, false))
}

impl Panel {
    pub(in crate::gui) fn badge(&mut self, ui: &mut egui::Ui, cli: &CliPrivacy, interactive: bool) {
        let Some(slot) = &self.live else {
            let text = self.badge.saved.get_or_insert_with(|| {
                preferences_path()
                    .and_then(|path| Preferences::load(&path))
                    .ok()
                    .and_then(|saved| saved_summary(&saved.unwrap_or_default()))
                    .unwrap_or_else(|| "Privacy: preferences unavailable".into())
            });
            ui.small(text.as_str());
            return;
        };
        ui.ctx().request_repaint_after(Duration::from_millis(200));
        let Some(session) = slot.get().cloned() else {
            ui.small("Privacy: connecting…");
            return;
        };
        let state = session.provider.policy().load();
        let curtain = state.curtain_active() || session.provider.health().fail_closed().is_some();
        let pending = session.provider.pending_windows(&session.display, session.fps);
        ui.horizontal_wrapped(|ui| {
            let label = summary(state.policy(), curtain);
            if curtain {
                ui.colored_label(ui.visuals().warn_fg_color, label);
            } else {
                ui.small(label);
            }
            if !pending.is_empty()
                && ui
                    .add_enabled(interactive, egui::Button::new(format!("{} pending", pending.len())).small())
                    .clicked()
            {
                self.badge.open = !self.badge.open;
            }
            if self.badge.error {
                ui.colored_label(ui.visuals().error_fg_color, "Cannot update privacy preferences.");
            }
            if let Some(Ok(editor)) = &mut self.editor
                && editor.unsaved_from.is_some()
                && !self.open
            {
                ui.colored_label(ui.visuals().error_fg_color, "Changes not saved");
                if ui.small_button("Retry save").clicked() {
                    editor.retry_save();
                }
            }
        });
        if pending.is_empty() || !interactive {
            self.badge.open = false;
        }
        if !self.badge.open {
            return;
        }
        let mut action = None;
        let mut bounds = ui.ctx().content_rect();
        bounds.min.y += 46.0;
        egui::Window::new("Pending windows")
            .open(&mut self.badge.open)
            .constrain_to(bounds)
            .default_width(385.)
            .max_height((bounds.height() - 50.).clamp(80., 260.))
            .vscroll(true)
            .show(ui.ctx(), |ui| {
                ui.small("Reveal applies to one window. Always allow and Always block apply to the app.");
                let locked = PendingWindow::locked(&state);
                if locked {
                    ui.small(LOCK);
                }
                for window in &pending {
                    ui.push_id(window, |ui| {
                        ui.separator();
                        let app = window.app().map(sanitize_diagnostic_text).unwrap_or_else(|| "Unknown app".into());
                        ui.add(egui::Label::new(format!("{} · {app}", window.id())).truncate());
                        ui.horizontal_wrapped(|ui| {
                            for (label, mode) in [
                                ("Reveal once (this session)", None),
                                ("Always allow", Some(RuleMode::Allow)),
                                ("Always block", Some(RuleMode::Deny)),
                            ] {
                                let enabled = (!locked || mode == Some(RuleMode::Deny))
                                    && (mode.is_none() || window.app().is_some());
                                if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
                                    action = Some((window, mode));
                                }
                            }
                        });
                    });
                }
            });
        if let Some((window, mode)) = action {
            self.badge.error = self.decide(cli, session, window, mode).is_err();
            ui.ctx().request_repaint();
        }
    }

    fn decide(
        &mut self,
        cli: &CliPrivacy,
        session: Arc<LauncherPolicy>,
        window: &PendingWindow,
        mode: Option<RuleMode>,
    ) -> Result<()> {
        if let Some(mode) = mode {
            let editor = self.editor.get_or_insert_with(|| Editor::load(preferences_path()?, cli, Some(&session)));
            let Ok(editor) = editor else { bail!("Cannot load preferences") };
            editor.apply(cli, ProfileEdit::Pending(session, Box::new(window.clone()), mode))?;
        } else {
            session.provider.decide_pending(&session.display, session.fps, window, None)?;
        }
        Ok(())
    }
}
