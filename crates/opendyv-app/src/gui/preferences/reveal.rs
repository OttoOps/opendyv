use std::sync::Arc;
use std::time::Duration;

use eframe::egui;
use opendyv_platform::{ActiveReveal, PolicyEdit, PrivacyPolicyState, RevealFor, RevealTarget};

use super::{LOCK, LauncherPolicy, ProfileEdit};

const NO_SESSION: &str = "Start a session to reveal a mask for a while";
const NO_FOCUS: &str = "This desktop doesn't report which window has focus, so a reveal here always ends on a timer.";

/// The menu that lifts one mask for a while, which the mask editor and Preferences share.
pub(in crate::gui) struct Reveals {
    session: Option<Arc<LauncherPolicy>>,
    active: Vec<ActiveReveal>,
}

impl Reveals {
    pub(super) fn of(session: Option<&Arc<LauncherPolicy>>) -> Self {
        let active = session.map(|session| session.provider.reveals(&session.display, session.fps));
        Self { session: session.cloned(), active: active.unwrap_or_default() }
    }

    pub(in crate::gui) fn active(&self, target: &RevealTarget) -> bool {
        self.find(target).is_some()
    }

    fn find(&self, target: &RevealTarget) -> Option<&ActiveReveal> {
        self.active.iter().find(|reveal| reveal.target == *target)
    }

    /// The menu's button, and what is left of a running reveal.
    pub(in crate::gui) fn button(
        &self,
        ui: &mut egui::Ui,
        state: &PrivacyPolicyState,
        target: &RevealTarget,
    ) -> Option<ProfileEdit> {
        let locked = state.is_locked(&target.lock());
        let edit = ui
            .add_enabled_ui(!locked && self.session.is_some(), |ui| {
                let menu = ui.menu_button("Reveal", |ui| self.items(ui, state, target));
                menu.response.on_disabled_hover_text(if locked { LOCK } else { NO_SESSION });
                menu.inner.flatten()
            })
            .inner;
        if let Some(reveal) = self.find(target) {
            ui.colored_label(ui.visuals().warn_fg_color, left(reveal));
            ui.ctx().request_repaint_after(Duration::from_millis(250));
        }
        edit
    }

    pub(in crate::gui) fn items(
        &self,
        ui: &mut egui::Ui,
        state: &PrivacyPolicyState,
        target: &RevealTarget,
    ) -> Option<ProfileEdit> {
        ui.set_max_width(240.0);
        let Some(session) = self.session.as_ref().filter(|_| !state.is_locked(&target.lock())) else {
            ui.small(if self.session.is_some() { LOCK } else { NO_SESSION });
            return None;
        };
        let tracked = session.window_source.is_some() && session.provider.tracks_focus();
        let mut edit = None;
        for (label, span) in [
            ("Reveal for 15 seconds", RevealFor::Seconds15),
            ("Reveal for 60 seconds", RevealFor::Seconds60),
            ("Reveal until its window loses focus", RevealFor::WindowFocus),
        ] {
            if (span != RevealFor::WindowFocus || tracked) && ui.button(label).clicked() {
                edit = Some(ProfileEdit::Reveal(Arc::clone(session), target.clone(), span));
            }
        }
        if !tracked {
            ui.small(NO_FOCUS);
        }
        if self.active(target) && ui.button("Mask again now").clicked() {
            edit = Some(ProfileEdit::Session(PolicyEdit::EndReveal(target.clone())));
        }
        edit
    }
}

fn left(reveal: &ActiveReveal) -> String {
    match reveal.left {
        Some(left) => format!("Revealed · {} s left", left.as_secs_f32().ceil()),
        None => "Revealed until its window loses focus".into(),
    }
}
