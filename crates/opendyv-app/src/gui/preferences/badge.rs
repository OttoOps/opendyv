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

fn summary(policy: &PrivacyPolicy) -> String {
    let counts = privacy_counts(policy);
    let mode = match policy.app_policy_mode {
        AppPolicyMode::Allowlist => "allowlist",
        AppPolicyMode::Denylist => "denylist",
    };
    let lens = policy.lens.as_ref().map(|lens| format!(" · Lens {}", lens.kind().name())).unwrap_or_default();
    format!(
        "Privacy: {mode} · Apps {} deny / {} allow · Zones {} · Spotlights {}{lens}",
        counts.deny, counts.allow, counts.exclude, counts.spotlight
    )
}

fn with_curtain(text: &str, curtain: bool) -> String {
    match text.strip_prefix("Privacy: ") {
        Some(rest) if curtain => format!("Privacy: CURTAIN ON · {rest}"),
        _ => text.to_owned(),
    }
}

fn show(ui: &mut egui::Ui, text: &str, curtain: bool) {
    let label = with_curtain(text, curtain);
    if curtain {
        ui.colored_label(ui.visuals().warn_fg_color, label);
    } else {
        ui.small(label);
    }
}

pub(super) fn saved_summary(saved: &Preferences) -> Option<String> {
    saved.profile(&saved.active_profile).map(|policy| summary(&policy))
}

impl Panel {
    pub(in crate::gui) fn badge(&mut self, ui: &mut egui::Ui, cli: &CliPrivacy, interactive: bool, curtain: bool) {
        let Some(slot) = &self.live else {
            let text = self.badge.saved.get_or_insert_with(|| {
                preferences_path()
                    .and_then(|path| Preferences::load(&path))
                    .ok()
                    .and_then(|saved| saved_summary(&saved.unwrap_or_default()))
                    .unwrap_or_else(|| "Privacy: preferences unavailable".into())
            });
            show(ui, text, curtain);
            self.retry_disconnected(ui);
            return;
        };
        ui.ctx().request_repaint_after(Duration::from_millis(200));
        let Some(session) = slot.get().cloned() else {
            show(ui, "Privacy: connecting…", curtain);
            return;
        };
        let state = session.provider.policy().load();
        let curtain = state.curtain_active() || session.provider.health().fail_closed().is_some();
        let pending = session.provider.pending_windows(&session.display, session.fps);
        ui.horizontal_wrapped(|ui| {
            show(ui, &summary(state.policy()), curtain);
            let revealed = session.provider.reveals(&session.display, session.fps).len();
            if revealed > 0 {
                ui.colored_label(ui.visuals().warn_fg_color, format!("{revealed} revealed"));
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

    fn retry_disconnected(&mut self, ui: &mut egui::Ui) {
        let count = self.drafts.len();
        let Some(draft) = self.drafts.last_mut() else { return };
        let mut done = false;
        ui.horizontal_wrapped(|ui| {
            ui.colored_label(ui.visuals().error_fg_color, format!("Unsaved preferences ({count})"));
            if ui.small_button("Retry save").clicked() {
                match draft.saved.retry_save(&draft.path, &draft.baseline) {
                    Ok(()) => {
                        self.badge.saved = saved_summary(&draft.saved);
                        done = true;
                    }
                    Err(error) => draft.error = Some(edit_error(&error.into())),
                }
            }
            if ui.small_button("Discard unsaved changes").clicked() {
                done = true;
            }
            if let Some(error) = &draft.error {
                ui.small(error);
            }
        });
        if done {
            self.drafts.pop();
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
            let masks = &self.masks;
            let ghost = self.ghost;
            let cli_lens = self.cli_lens.as_ref();
            let drafts = &mut self.drafts;
            let editor = self.editor.get_or_insert_with(|| {
                Editor::load_with_drafts_and_lens(
                    preferences_path()?,
                    cli,
                    cli_lens,
                    Some(&session),
                    ghost,
                    masks,
                    drafts,
                )
            });
            let Ok(editor) = editor else { bail!("Cannot load preferences") };
            editor.apply(cli, ProfileEdit::Pending(session, Box::new(window.clone()), mode))?;
        } else {
            session.provider.decide_pending(&session.display, session.fps, window, None)?;
        }
        Ok(())
    }
}
