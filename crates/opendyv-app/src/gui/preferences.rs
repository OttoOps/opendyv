use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use anyhow::{Result, bail};
use eframe::egui;
use opendyv_platform::privacy::{SecretPattern, SecretPatterns};
use opendyv_platform::{
    DisplayInfo, H264ScreenCapturer, Hotkey, InputGate, Lens, LensPause, LensScope, LensSlot, LensSource, LensStep,
    LensTarget, PictureSize, PolicyEdit, PolicyLock, PrivacyPolicyHandle, PrivacyPolicyState, PrivacyProfile,
    ProfileLens, Shield, WindowRect, WindowTrackingCapability,
};

use crate::preferences::{
    CliPrivacy, LauncherMasks, LauncherPolicy, LauncherSlot, Preferences, ProfileEdit, ProfileEditError,
    preferences_path,
};
use crate::privacy_args::{LensChoice, LensRequest, SessionLens, parse_app, parse_window_id, parse_workspace_lens};

mod badge;
mod reveal;
mod rules;

pub(super) use reveal::Reveals;

pub(super) const LOCK: &str = "🔒 Locked by launch flag";
const QUICK: [&str; 4] = ["ctrl+q", "alt+f4", "super+l", "ctrl+alt+del"];

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct PreferencesAction {
    pub pick_window: bool,
    pub open_windows: bool,
}

#[derive(Default)]
pub(super) struct Panel {
    pub open: bool,
    ghost: bool,
    cli_lens: Option<LensChoice>,
    badge: badge::Badge,
    drafts: Vec<SaveDraft>,
    live: Option<LauncherSlot>,
    editor: Option<Result<Editor>>,
    pub(super) masks: Arc<LauncherMasks>,
}

struct SaveDraft {
    path: PathBuf,
    saved: Preferences,
    baseline: Preferences,
    error: Option<String>,
}

impl Panel {
    pub fn new(masks: Arc<LauncherMasks>, ghost: bool, cli_lens: Option<LensChoice>) -> Self {
        Self { masks, ghost, cli_lens, ..Self::default() }
    }

    pub fn bind(&mut self, live: Option<LauncherSlot>) {
        self.badge = badge::Badge::default();
        self.live = live;
        if let Some(Ok(editor)) = self.editor.take()
            && let Some(baseline) = editor.unsaved_from
        {
            self.drafts.push(SaveDraft { path: editor.path, saved: editor.saved, baseline, error: None });
        }
    }

    pub fn live_session(&self) -> Option<Arc<LauncherPolicy>> {
        self.live.as_ref()?.get().cloned()
    }

    pub fn wants_windows(&self) -> bool {
        self.open && matches!(&self.editor, Some(Ok(editor)) if matches!(editor.fields.section, Section::Profiles))
    }

    pub fn refresh_saved_badge(&mut self) {
        if self.live.is_none() {
            self.badge.saved = self.editor.as_ref().and_then(|editor| {
                let editor = editor.as_ref().ok()?;
                badge::saved_summary(editor.unsaved_from.as_ref().unwrap_or(&editor.saved))
            });
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, cli: &CliPrivacy) -> PreferencesAction {
        let mut actions = PreferencesAction::default();
        let mut bounds = ctx.content_rect();
        bounds.min.y += 46.0;
        egui::Window::new("Preferences")
            .open(&mut self.open)
            .collapsible(false)
            .constrain_to(bounds)
            .default_width(430.0)
            .default_height(340.0)
            .max_height(bounds.height() - 50.0)
            .show(ctx, |ui| {
                let live = match &self.live {
                    Some(slot) => {
                        let Some(handle) = slot.get() else {
                            ui.label("Waiting for the session privacy policy…");
                            ctx.request_repaint_after(Duration::from_millis(100));
                            return;
                        };
                        Some(handle)
                    }
                    None => None,
                };
                let masks = &self.masks;
                let drafts = &mut self.drafts;
                let ghost = self.ghost;
                let cli_lens = self.cli_lens.as_ref();
                match self.editor.get_or_insert_with(|| {
                    Editor::load_with_drafts_and_lens(preferences_path()?, cli, cli_lens, live, ghost, masks, drafts)
                }) {
                    Ok(editor) => {
                        actions = editor.ui(ui, cli);
                    }
                    Err(_) => {
                        ui.label("Cannot load privacy preferences. Check opendyv doctor and the launch flags.");
                        if ui.button("Reload").clicked() {
                            self.editor = None;
                        }
                    }
                }
            });
        self.refresh_saved_badge();
        if !self.open {
            if self.live.is_none() {
                if let Some(Ok(editor)) = self.editor.take()
                    && let Some(baseline) = editor.unsaved_from
                {
                    self.drafts.push(SaveDraft { path: editor.path, saved: editor.saved, baseline, error: None });
                }
            } else if !matches!(&self.editor, Some(Ok(editor)) if editor.unsaved_from.is_some()) {
                self.editor = None;
            }
        }
        actions
    }
}

/// The policy the mask editor edits: the running session's, or before one starts the launcher's
/// own, which Preferences shows too.
pub(super) enum Access<'a> {
    Waiting,
    Failed,
    Ready(Policy<'a>),
}

pub(super) struct Policy<'a> {
    editor: &'a mut Editor,
    cli: &'a CliPrivacy,
}

impl Policy<'_> {
    pub fn state(&self) -> Arc<PrivacyPolicyState> {
        self.editor.handle.load()
    }

    pub fn handle(&self) -> &PrivacyPolicyHandle {
        &self.editor.handle
    }

    /// The ids of the zones every saved profile holds.
    pub fn saved_region_ids(&self) -> Vec<String> {
        self.editor.saved.profiles.values().flat_map(|policy| policy.regions.iter().map(|r| r.id.clone())).collect()
    }

    /// The ids of the app rules every saved profile holds.
    pub fn saved_app_rule_ids(&self) -> Vec<String> {
        self.editor.saved.profiles.values().flat_map(|policy| policy.app_rules.iter().map(|r| r.id.clone())).collect()
    }

    pub fn is_live(&self) -> bool {
        self.editor.session.is_some()
    }

    pub fn session(&self) -> Option<Arc<LauncherPolicy>> {
        self.editor.session.clone()
    }

    pub fn reveals(&self) -> Reveals {
        Reveals::of(self.editor.session.as_ref())
    }

    pub fn save_failed(&self) -> bool {
        self.editor.unsaved_from.is_some()
    }

    pub fn apply_one(&mut self, edit: ProfileEdit) -> Result<(), String> {
        self.editor.apply(self.cli, edit).map_err(|error| edit_error(&error))
    }

    /// Applies each edit in order. When one is refused, it applies the undo of every edit before
    /// it, newest first, and returns the refusal.
    pub fn apply(&mut self, edits: impl IntoIterator<Item = (ProfileEdit, Option<ProfileEdit>)>) -> Result<(), String> {
        let mut undo = Vec::new();
        for (edit, back) in edits {
            if let Err(error) = self.editor.apply(self.cli, edit) {
                for back in undo.into_iter().rev() {
                    let _ = self.editor.apply(self.cli, back);
                }
                return Err(edit_error(&error));
            }
            undo.extend(back);
        }
        Ok(())
    }
}

impl Panel {
    pub(super) fn policy<'a>(&'a mut self, cli: &'a CliPrivacy) -> Access<'a> {
        let live = match &self.live {
            Some(slot) => match slot.get() {
                Some(session) => Some(Arc::clone(session)),
                None => return Access::Waiting,
            },
            None => None,
        };
        let masks = &self.masks;
        let drafts = &mut self.drafts;
        let ghost = self.ghost;
        let cli_lens = self.cli_lens.as_ref();
        match self.editor.get_or_insert_with(|| {
            Editor::load_with_drafts_and_lens(preferences_path()?, cli, cli_lens, live.as_ref(), ghost, masks, drafts)
        }) {
            Ok(editor) => Access::Ready(Policy { editor, cli }),
            Err(_) => Access::Failed,
        }
    }

    pub(super) fn reload(&mut self) {
        if !matches!(&self.editor, Some(Ok(editor)) if editor.unsaved_from.is_some()) {
            self.editor = None;
        }
    }

    /// The display the bound session captures.
    pub(super) fn session_display(&self) -> Option<DisplayInfo> {
        self.live.as_ref()?.get().map(|session| session.display.clone())
    }

    /// Effective privacy options for a procedure launched from the GUI: preserves any unsaved
    /// persistent Preferences edits (when saving to disk failed and disk still matches the draft's
    /// baseline) and any active session-only app rules or region masks currently held by the open
    /// Preferences editor. Fails closed if an unsaved draft or editor is stale relative to disk.
    pub(super) fn procedure_privacy(
        &self,
        base: crate::preferences::PrivacyOptions,
    ) -> Result<crate::preferences::PrivacyOptions> {
        let needs_disk_check =
            matches!(&self.editor, Some(Ok(editor)) if editor.unsaved_from.is_some()) || !self.drafts.is_empty();
        let path = needs_disk_check.then(preferences_path).transpose()?;
        self.procedure_privacy_at(base, path.as_deref())
    }

    fn procedure_privacy_at(
        &self,
        mut base: crate::preferences::PrivacyOptions,
        current_path: Option<&std::path::Path>,
    ) -> Result<crate::preferences::PrivacyOptions> {
        base.launcher_policy = None;
        base.lens = None;
        base.session_lens = None;
        let verify_baseline = |path: &std::path::Path, baseline: &Preferences| -> Result<()> {
            let Some(current_path) = current_path else {
                bail!("Saved profile changed outside the launcher");
            };
            if path != current_path {
                bail!("Saved profile changed outside the launcher");
            }
            let disk = Preferences::load(current_path)?.unwrap_or_default();
            if !baseline.same_document(&disk) {
                bail!("Saved profile changed outside the launcher");
            }
            Ok(())
        };
        if let Some(Ok(editor)) = &self.editor {
            if !self.drafts.is_empty() {
                bail!(
                    "Unsaved privacy preferences conflict with the current profile; retry or discard them before \
                     starting a procedure"
                );
            }
            if let Some(baseline) = &editor.unsaved_from {
                verify_baseline(&editor.path, baseline)?;
                base.preferences = Some(editor.saved.clone());
            }
            let now = std::time::Instant::now();
            let state = editor.handle.load();
            let persistent = state.persistent_policy();
            let policy = state.policy();
            for rule in &policy.app_rules {
                if rule.scope != opendyv_platform::RuleScope::Persistent
                    && rule.is_active(now)
                    && !state.is_locked(&PolicyLock::AppRule(rule.id.clone()))
                    && !persistent.app_rules.iter().any(|p| p.id == rule.id)
                {
                    base.session_edits.push(PolicyEdit::AddAppRule(rule.clone()));
                }
            }
            let mask_ids: std::collections::HashSet<String> = base
                .launcher_masks
                .as_ref()
                .into_iter()
                .flat_map(|masks| masks.regions().into_iter().map(|r| r.id))
                .collect();
            for region in &policy.regions {
                if region.scope != opendyv_platform::RuleScope::Persistent
                    && region.scope.is_active(now)
                    && !state.is_locked(&PolicyLock::Region(region.id.clone()))
                    && !mask_ids.contains(&region.id)
                    && !persistent.regions.iter().any(|p| p.id == region.id)
                {
                    base.session_edits.push(PolicyEdit::AddRegion(region.clone()));
                }
            }
        } else if let Some(draft) = self.drafts.last() {
            if self.drafts.len() > 1 {
                bail!(
                    "Multiple unsaved privacy preference drafts are pending; retry or discard them before starting a \
                     procedure"
                );
            }
            verify_baseline(&draft.path, &draft.baseline)?;
            base.preferences = Some(draft.saved.clone());
        }
        Ok(base)
    }

    #[cfg(test)]
    pub(super) fn loaded(
        path: PathBuf,
        cli: &CliPrivacy,
        live: Option<LauncherSlot>,
        masks: Arc<LauncherMasks>,
    ) -> Self {
        let session = live.as_ref().map(|slot| Arc::clone(slot.get().expect("a bound session")));
        let ghost = session.as_ref().is_some_and(|s| s.is_ghost);
        let editor = Editor::load(path, cli, session.as_ref(), ghost, &masks);
        Self { live, ghost, editor: Some(editor), masks, ..Self::default() }
    }

    #[cfg(test)]
    pub(super) fn show_unbounded(&mut self, ui: &mut egui::Ui, cli: &CliPrivacy) {
        if let Some(Ok(editor)) = self.editor.as_mut() {
            let _ = editor.ui(ui, cli);
        }
    }
}

#[derive(Debug, Default, PartialEq, Hash)]
enum Section {
    #[default]
    Profiles,
    Applications,
    Regions,
    Shields,
    Gates,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum LensEditorKind {
    #[default]
    None,
    App,
    Window,
    Workspace,
    Portal,
}

impl LensEditorKind {
    fn label(self) -> &'static str {
        match self {
            Self::None => "Full display (none)",
            Self::App => "App",
            Self::Window => "Window ID",
            Self::Workspace => "Workspace",
            Self::Portal => "Portal (watch-only)",
        }
    }
}

#[derive(Default)]
struct LensEditor {
    initialized: bool,
    kind: LensEditorKind,
    target: String,
    children: bool,
}

impl LensEditor {
    fn sync_from(&mut self, saved: Option<&ProfileLens>) {
        self.initialized = true;
        match saved {
            None => {
                self.kind = LensEditorKind::None;
                self.target.clear();
                self.children = false;
            }
            Some(ProfileLens::App { field, value, children }) => {
                self.kind = LensEditorKind::App;
                self.target = match field {
                    Some(field) => format!("{}={value}", field.name()),
                    None => value.clone(),
                };
                self.children = *children;
            }
            Some(ProfileLens::Window { id, children }) => {
                self.kind = LensEditorKind::Window;
                self.target = id.to_string();
                self.children = *children;
            }
            Some(ProfileLens::Workspace { name, children }) => {
                self.kind = LensEditorKind::Workspace;
                self.target.clone_from(name);
                self.children = *children;
            }
            Some(ProfileLens::Portal) => {
                self.kind = LensEditorKind::Portal;
                self.target.clear();
                self.children = false;
            }
        }
    }

    fn build_lens(&self) -> Result<Option<ProfileLens>> {
        match self.kind {
            LensEditorKind::None => Ok(None),
            LensEditorKind::Portal => Ok(Some(ProfileLens::Portal)),
            LensEditorKind::App => {
                let app = parse_app(&self.target).map_err(anyhow::Error::msg)?;
                Ok(Some(ProfileLens::App { field: app.field, value: app.value, children: self.children }))
            }
            LensEditorKind::Window => {
                let id = parse_window_id(&self.target).map_err(anyhow::Error::msg)?;
                Ok(Some(ProfileLens::Window { id, children: self.children }))
            }
            LensEditorKind::Workspace => {
                let LensRequest::Workspace(name) = parse_workspace_lens(&self.target).map_err(anyhow::Error::msg)?
                else {
                    unreachable!();
                };
                Ok(Some(ProfileLens::Workspace { name, children: self.children }))
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, state: &PrivacyPolicyState, live: bool) -> Result<Option<ProfileEdit>> {
        if !self.initialized {
            self.sync_from(state.persistent_policy().lens.as_ref());
        }
        let locked = state.is_locked(&PolicyLock::Lens);
        let saved = state.persistent_policy().lens.as_ref();
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.strong("Saved App Lens");
            if locked {
                ui.small(LOCK);
            }
        });
        ui.small(if live {
            "Saved for this profile. Desktop lenses apply immediately; Portal lenses require reconnecting."
        } else {
            "Optional lens saved in this profile. CLI --app-lens or --workspace-lens overrides it for one session."
        });
        let mut action = None;
        ui.add_enabled_ui(!locked, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.label("Lens");
                egui::ComboBox::from_id_salt("saved_profile_lens_kind").selected_text(self.kind.label()).show_ui(
                    ui,
                    |ui| {
                        for kind in [
                            LensEditorKind::None,
                            LensEditorKind::App,
                            LensEditorKind::Window,
                            LensEditorKind::Workspace,
                            LensEditorKind::Portal,
                        ] {
                            if ui.selectable_value(&mut self.kind, kind, kind.label()).changed()
                                && matches!(kind, LensEditorKind::None | LensEditorKind::Portal)
                            {
                                self.target.clear();
                                self.children = false;
                            }
                        }
                    },
                );
            });
            match self.kind {
                LensEditorKind::None => {}
                LensEditorKind::Portal => {
                    ui.small("Wayland desktop portal window chooser (watch-only; children/dialogs not supported).");
                }
                LensEditorKind::App => {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("App");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.target)
                                .hint_text("org.example.Editor or wm_class=Editor")
                                .desired_width(240.0),
                        );
                    });
                    ui.checkbox(&mut self.children, "Include child windows and dialogs");
                }
                LensEditorKind::Window => {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Window ID");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.target)
                                .hint_text("0x400003 or 4194307")
                                .desired_width(200.0),
                        );
                    });
                    ui.checkbox(&mut self.children, "Include child windows and dialogs");
                }
                LensEditorKind::Workspace => {
                    ui.horizontal_wrapped(|ui| {
                        ui.label("Workspace");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.target).hint_text("2 or mail").desired_width(200.0),
                        );
                    });
                    ui.checkbox(&mut self.children, "Include child windows and dialogs");
                }
            }
            ui.horizontal_wrapped(|ui| -> Result<()> {
                if ui.button("Save lens").clicked() {
                    action = Some(ProfileEdit::Policy(PolicyEdit::SetLens(self.build_lens()?)));
                }
                if saved.is_some() && ui.button("Clear lens").clicked() {
                    action = Some(ProfileEdit::Policy(PolicyEdit::SetLens(None)));
                }
                Ok(())
            })
            .inner
        })
        .inner?;
        Ok(action)
    }
}

#[derive(Default)]
struct Fields {
    section: Section,
    name: String,
    template: PrivacyProfile,
    selected: Option<PrivacyProfile>,
    json: String,
    chord: String,
    lens: LensEditor,
    patterns: PatternEditor,
    apps: rules::Applications,
    deleting: Option<PrivacyProfile>,
    error: Option<String>,
}

struct Editor {
    path: PathBuf,
    session: Option<Arc<LauncherPolicy>>,
    ghost: bool,
    window_source: OnceLock<Option<opendyv_platform::WindowSource>>,
    saved: Preferences,
    unsaved_from: Option<Preferences>,
    handle: PrivacyPolicyHandle,
    masks: Arc<LauncherMasks>,
    fields: Fields,
}

impl Editor {
    #[cfg(test)]
    fn load(
        path: PathBuf,
        cli: &CliPrivacy,
        live: Option<&Arc<LauncherPolicy>>,
        ghost: bool,
        masks: &Arc<LauncherMasks>,
    ) -> Result<Self> {
        Self::load_with_drafts(path, cli, live, ghost, masks, &mut Vec::new())
    }

    #[cfg(test)]
    fn load_with_drafts(
        path: PathBuf,
        cli: &CliPrivacy,
        live: Option<&Arc<LauncherPolicy>>,
        ghost: bool,
        masks: &Arc<LauncherMasks>,
        drafts: &mut Vec<SaveDraft>,
    ) -> Result<Self> {
        Self::load_with_drafts_and_lens(path, cli, None, live, ghost, masks, drafts)
    }

    fn load_with_drafts_and_lens(
        path: PathBuf,
        cli: &CliPrivacy,
        cli_lens: Option<&LensChoice>,
        live: Option<&Arc<LauncherPolicy>>,
        ghost: bool,
        masks: &Arc<LauncherMasks>,
        drafts: &mut Vec<SaveDraft>,
    ) -> Result<Self> {
        let disk = Preferences::load(&path)?.unwrap_or_default();
        let (saved, unsaved_from, handle) = match live {
            None => {
                if let Some(index) =
                    drafts.iter().rposition(|draft| draft.path == path && draft.baseline.same_document(&disk))
                {
                    let handle = drafts[index].saved.policy_handle_with_lens(cli, cli_lens)?;
                    masks.apply(&handle)?;
                    let draft = drafts.remove(index);
                    (draft.saved, Some(draft.baseline), handle)
                } else {
                    let handle = disk.policy_handle_with_lens(cli, cli_lens)?;
                    masks.apply(&handle)?;
                    (disk, None, handle)
                }
            }
            Some(session) => {
                let handle = session.provider.policy();
                let state = handle.load();
                let active = cli.profile.as_ref().unwrap_or(&disk.active_profile);
                if active == &state.active_profile() && disk.profile(active).as_ref() == Some(state.persistent_policy())
                {
                    (disk, None, handle.clone())
                } else if let Some(index) = drafts.iter().rposition(|draft| {
                    let draft_active = cli.profile.as_ref().unwrap_or(&draft.saved.active_profile);
                    draft.path == path
                        && draft.baseline.same_document(&disk)
                        && draft_active == &state.active_profile()
                        && draft.saved.profile(draft_active).as_ref() == Some(state.persistent_policy())
                }) {
                    let draft = drafts.remove(index);
                    (draft.saved, Some(draft.baseline), handle.clone())
                } else {
                    bail!("Saved profile changed outside the launcher");
                }
            }
        };
        let window_source = if let Some(session) = live {
            OnceLock::from(session.window_source)
        } else if ghost {
            // Ghost sessions track only their own isolated Sway compositor; never probe host windows.
            OnceLock::from(cfg!(target_os = "linux").then_some(opendyv_platform::WindowSource::Sway))
        } else {
            OnceLock::default()
        };
        if let Some(session) = live {
            session.wake_windows();
        }
        Ok(Self {
            path,
            session: live.cloned(),
            ghost,
            window_source,
            saved,
            unsaved_from,
            handle,
            masks: Arc::clone(masks),
            fields: Fields::default(),
        })
    }

    fn apply(&mut self, cli: &CliPrivacy, edit: ProfileEdit) -> Result<()> {
        let added = match &edit {
            ProfileEdit::Session(PolicyEdit::AddRegion(region)) => Some(region.id.clone()),
            _ => None,
        };
        let result = self.apply_edit(cli, edit);
        self.masks.follow(&self.handle.load(), added.as_deref());
        if result.is_ok()
            && let Some(session) = &self.session
        {
            session.wake_windows();
        }
        result
    }

    fn target_profile_lens(&self, cli: &CliPrivacy, edit: &ProfileEdit) -> Option<Option<ProfileLens>> {
        match edit {
            ProfileEdit::Policy(PolicyEdit::SetLens(lens)) => Some(lens.clone()),
            ProfileEdit::Switch(name) => {
                let resolved = self.saved.resolve(name)?;
                Some(self.saved.profile(&resolved)?.lens)
            }
            ProfileEdit::Delete(source) if *source == self.saved.active_profile && cli.profile.is_none() => {
                Some(self.saved.profile(&PrivacyProfile::Default)?.lens)
            }
            _ => None,
        }
    }

    fn apply_edit(&mut self, cli: &CliPrivacy, edit: ProfileEdit) -> Result<()> {
        let session_only = matches!(edit, ProfileEdit::Session(_) | ProfileEdit::Reveal(..));
        let lens_transition = self
            .session
            .as_ref()
            .filter(|_| self.target_profile_lens(cli, &edit).is_some())
            .map(|session| session.provider.lens().begin_transition());
        let live_lens_sync = self.prepare_live_lens_sync(cli, &edit)?;
        let prev_live_lens = match &live_lens_sync {
            LiveLensSync::Install { session, transition } => {
                let slot = session.provider.lens();
                let previous = slot.load();
                install_live_lens(slot, transition)?;
                Some((Arc::clone(session), previous))
            }
            LiveLensSync::None | LiveLensSync::Clear(_) => None,
        };

        let before = self.saved.clone();
        let outcome = self.saved.edit_profiles(&self.path, cli, &self.handle, self.unsaved_from.as_ref(), edit);
        let live_updated = match &outcome {
            Ok(()) | Err(ProfileEditError::Save(_)) => !before.same_document(&self.saved) || session_only,
            Err(_) => false,
        };
        if !live_updated && let Some((session, previous)) = prev_live_lens {
            rollback_live_lens(session.provider.lens(), previous);
        }
        if live_updated && let LiveLensSync::Clear(session) = live_lens_sync {
            let slot = session.provider.lens();
            if slot.load().is_some_and(|lens| lens.source() == Some(LensSource::Profile)) {
                slot.clear();
            }
        }
        drop(lens_transition);
        match outcome {
            Err(ProfileEditError::StaleWindow) => {}
            Ok(()) if session_only => {}
            Ok(()) => self.unsaved_from = None,
            Err(ProfileEditError::Save(_)) if !before.same_document(&self.saved) => {
                self.unsaved_from.get_or_insert(before);
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    fn prepare_live_lens_sync(&self, cli: &CliPrivacy, edit: &ProfileEdit) -> Result<LiveLensSync> {
        let Some(session) = &self.session else {
            return Ok(LiveLensSync::None);
        };
        let Some(next_lens) = self.target_profile_lens(cli, edit) else {
            return Ok(LiveLensSync::None);
        };
        let state = self.handle.load();
        if session.cli_lens_locked || state.is_locked(&PolicyLock::Lens) {
            return Ok(LiveLensSync::None);
        }
        if matches!(edit, ProfileEdit::Switch(_) | ProfileEdit::Delete(_)) && state.is_locked(&PolicyLock::Profile) {
            return Ok(LiveLensSync::None);
        }
        if let ProfileEdit::Delete(source) = edit
            && (source.is_builtin() || cli.profile.as_ref() == Some(source))
        {
            return Ok(LiveLensSync::None);
        }
        let current_lens = &state.persistent_policy().lens;
        if &next_lens == current_lens {
            return Ok(LiveLensSync::None);
        }
        let active_portal =
            session.provider.lens().load().is_some_and(|lens| matches!(lens.target(), LensTarget::PortalWindow));
        if active_portal {
            if next_lens == Some(ProfileLens::Portal) {
                return Ok(LiveLensSync::None);
            }
            bail!("Disconnect before switching away from a Portal App Lens.");
        }
        let Some(saved_lens) = next_lens else {
            return Ok(LiveLensSync::Clear(Arc::clone(session)));
        };
        if saved_lens.is_portal() {
            bail!("Disconnect before switching to a profile with a Portal App Lens.");
        }
        if !session.video_enabled {
            bail!("App Lens requires video (--no-video is set).");
        }
        let choice = LensChoice::from_profile(&saved_lens);
        let flag = choice.flag();
        let unavailable = |reason: &str| {
            anyhow::anyhow!(
                "{flag} needs to know where windows are, and {reason}, so the lens cannot be activated. On GNOME or \
                 KDE, --app-lens portal shares one window you pick, watch-only"
            )
        };
        let snapshot = session
            .provider
            .latest_windows()
            .ok_or_else(|| unavailable("window tracking is unavailable for this session"))?;
        match snapshot.capability() {
            WindowTrackingCapability::Full => {}
            WindowTrackingCapability::IdentityOnly => {
                return Err(unavailable("this desktop's window tracker reads no window positions"));
            }
            WindowTrackingCapability::Unavailable { reason } => return Err(unavailable(reason)),
        }
        let SessionLens::Desktop(scope) = choice.resolve(&snapshot).map_err(anyhow::Error::msg)? else {
            bail!("Disconnect before switching to a profile with a Portal App Lens.");
        };
        let display_rect = WindowRect::from(&session.display);
        let display_encoded =
            H264ScreenCapturer::lens_encoded_dimensions(display_rect, &session.display, session.max_width, session.fps)
                .map_err(|err| anyhow::anyhow!("Cannot size App Lens frame: {err}"))?;
        let probe_slot = LensSlot::default();
        let probe = probe_slot
            .show(scope.clone(), display_rect, display_encoded)
            .map_err(|err| anyhow::anyhow!("Cannot activate App Lens: {err}"))?;
        let transition = match probe.follow(&snapshot, display_rect, std::time::Instant::now(), Duration::MAX) {
            LensStep::Show(rect) => {
                let encoded =
                    H264ScreenCapturer::lens_encoded_dimensions(rect, &session.display, session.max_width, session.fps)
                        .map_err(|err| anyhow::anyhow!("Cannot size App Lens frame: {err}"))?;
                LiveLensTransition::Show { scope, rect, encoded }
            }
            LensStep::Pause(reason) => LiveLensTransition::Paused { scope, reason },
            LensStep::Keep => LiveLensTransition::Show { scope, rect: display_rect, encoded: display_encoded },
        };
        Ok(LiveLensSync::Install { session: Arc::clone(session), transition })
    }

    fn retry_save(&mut self) {
        if let Some(baseline) = &self.unsaved_from {
            match self.saved.retry_save(&self.path, baseline) {
                Ok(()) => {
                    self.unsaved_from = None;
                    self.fields.error = None;
                }
                Err(err) => self.fields.error = Some(edit_error(&err.into())),
            }
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, cli: &CliPrivacy) -> PreferencesAction {
        let mut launcher_actions = PreferencesAction::default();
        let state = self.handle.load();
        if self.unsaved_from.is_some() {
            ui.horizontal_wrapped(|ui| {
                ui.colored_label(
                    ui.visuals().error_fg_color,
                    "Save failed. Changes apply here only. New sessions use the file on disk.",
                );
                if ui.button("Retry save").clicked() {
                    self.retry_save();
                }
            });
        }
        let live = self.session.is_some();
        let reveals = Reveals::of(self.session.as_ref());
        let fields = &mut self.fields;
        ui.horizontal_wrapped(|ui| {
            ui.strong(format!("Active profile · {}", state.active_profile()));
            if state.is_locked(&PolicyLock::Profile) {
                ui.small(LOCK);
            }
        });
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut fields.section, Section::Profiles, "Profiles");
            ui.selectable_value(&mut fields.section, Section::Applications, "Applications");
            ui.selectable_value(&mut fields.section, Section::Regions, "Desktop Regions");
            ui.selectable_value(&mut fields.section, Section::Shields, "Automatic Shields");
            ui.selectable_value(&mut fields.section, Section::Gates, "Action Gates & Hotkeys");
        });
        ui.separator();
        if let Some(error) = &fields.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        let action = egui::ScrollArea::vertical()
            .id_salt(("privacy_settings", &fields.section))
            .auto_shrink([false, false])
            .show(ui, |ui| match fields.section {
                Section::Profiles => {
                    let profile = fields.profiles(ui, &state, &self.saved)?;
                    let lens = fields.lens.ui(ui, &state, live)?;
                    Ok(profile.or(lens))
                }
                Section::Applications => {
                    let ghost = self.ghost;
                    let source = *self.window_source.get_or_init(|| {
                        if ghost {
                            return cfg!(target_os = "linux").then_some(opendyv_platform::WindowSource::Sway);
                        }
                        let probe = opendyv_platform::probe_window_tracking();
                        probe.source.filter(|_| probe.capability == opendyv_platform::WindowTrackingCapability::Full)
                    });
                    fields.apps.ui(ui, &state, source, live, &reveals, &mut launcher_actions)
                }
                Section::Regions => Ok(rules::regions(ui, &state, &reveals)),
                Section::Shields => {
                    let shield = shields(ui, &state);
                    let patterns = fields.patterns.ui(ui, &state, cli, live)?;
                    Ok(shield.or(patterns).map(ProfileEdit::Policy))
                }
                Section::Gates => Ok(fields.gates(ui, &state)?.map(ProfileEdit::Policy)),
            })
            .inner;
        let result = action.and_then(|action| {
            let Some(edit) = action else { return Ok(()) };
            let adding = matches!(edit, ProfileEdit::Policy(PolicyEdit::AddDeniedHotkey(_)));
            let naming = matches!(
                edit,
                ProfileEdit::Create { .. }
                    | ProfileEdit::Duplicate { .. }
                    | ProfileEdit::Rename { .. }
                    | ProfileEdit::Import { .. }
            );
            let importing = matches!(edit, ProfileEdit::Import { .. });
            let selected = match &edit {
                ProfileEdit::Rename { name, .. } => Some(name.clone()),
                ProfileEdit::Delete(_) | ProfileEdit::Switch(_) => None,
                _ => self.fields.selected.clone(),
            };
            let reset_patterns = matches!(
                edit,
                ProfileEdit::Policy(PolicyEdit::SetSecretPatterns(_)) | ProfileEdit::Switch(_) | ProfileEdit::Delete(_)
            );
            let reset_apps = matches!(
                edit,
                ProfileEdit::Policy(
                    PolicyEdit::AddAppRule(_) | PolicyEdit::UpdateAppRule(_) | PolicyEdit::RemoveAppRule(_)
                ) | ProfileEdit::Session(PolicyEdit::UpdateAppRule(_) | PolicyEdit::RemoveAppRule(_))
                    | ProfileEdit::Switch(_)
                    | ProfileEdit::Delete(_)
            );
            let reset_lens = matches!(
                edit,
                ProfileEdit::Policy(PolicyEdit::SetLens(_)) | ProfileEdit::Switch(_) | ProfileEdit::Delete(_)
            );
            self.apply(cli, edit)?;
            if reset_lens {
                self.fields.lens = LensEditor::default();
            }
            if reset_apps {
                self.fields.apps = rules::Applications::default();
            }
            if reset_patterns {
                self.fields.patterns = PatternEditor::default();
            }
            self.fields.selected = selected;
            self.fields.deleting = None;
            self.fields.error = None;
            if adding {
                self.fields.chord.clear();
            }
            if naming {
                self.fields.name.clear();
            }
            if importing {
                self.fields.json.clear();
            }
            ui.ctx().request_repaint();
            Ok(())
        });
        if let Err(err) = result {
            self.fields.error = Some(edit_error(&err));
            ui.ctx().request_repaint();
        }
        launcher_actions
    }
}

enum LiveLensTransition {
    Show { scope: LensScope, rect: WindowRect, encoded: PictureSize },
    Paused { scope: LensScope, reason: LensPause },
}

enum LiveLensSync {
    None,
    Install { session: Arc<LauncherPolicy>, transition: LiveLensTransition },
    Clear(Arc<LauncherPolicy>),
}

fn install_live_lens(slot: &LensSlot, transition: &LiveLensTransition) -> Result<()> {
    match transition {
        LiveLensTransition::Show { scope, rect, encoded } => {
            slot.switch_to_with_source(scope.clone(), *rect, *encoded, Some(LensSource::Profile))
                .map_err(|err| anyhow::anyhow!("Cannot activate App Lens: {err}"))?;
        }
        LiveLensTransition::Paused { scope, reason } => {
            slot.switch_to_paused_with_source(scope.clone(), *reason, Some(LensSource::Profile))
                .map_err(|err| anyhow::anyhow!("Cannot activate App Lens: {err}"))?;
        }
    }
    Ok(())
}

fn rollback_live_lens(slot: &LensSlot, previous: Option<Arc<Lens>>) {
    match previous {
        None => slot.clear(),
        Some(prev) => {
            if let Some(transform) = prev.transform() {
                let _ = slot.switch_to_with_source(
                    prev.scope().clone(),
                    transform.rect(),
                    transform.encoded(),
                    prev.source(),
                );
            } else if let Some(reason) = prev.pause_reason() {
                let _ = slot.switch_to_paused_with_source(prev.scope().clone(), reason, prev.source());
            }
        }
    }
}

fn edit_error(err: &anyhow::Error) -> String {
    match err.downcast_ref::<ProfileEditError>() {
        Some(ProfileEditError::Save(_)) => "Cannot save preferences. Check file permissions and free space.".into(),
        _ => err.to_string(),
    }
}

impl Fields {
    fn name(&self) -> Result<PrivacyProfile> {
        PrivacyProfile::try_from(self.name.clone()).map_err(anyhow::Error::msg)
    }

    fn profiles(
        &mut self,
        ui: &mut egui::Ui,
        state: &PrivacyPolicyState,
        saved: &Preferences,
    ) -> Result<Option<ProfileEdit>> {
        let active = state.active_profile();
        let locked = state.is_locked(&PolicyLock::Profile);
        ui.small("Choose a profile to manage. Use profile applies it immediately.");
        let names =
            PrivacyProfile::BUILT_INS.into_iter().chain(saved.profiles.keys().filter(|p| !p.is_builtin()).cloned());
        let mut action = None;
        let mut selected = self.selected.clone().unwrap_or_else(|| active.clone());
        ui.horizontal_wrapped(|ui| {
            for name in names {
                if ui.selectable_value(&mut selected, name.clone(), name.name()).changed() {
                    self.selected = Some(selected.clone());
                    self.deleting = None;
                }
            }
        });
        let source = selected;
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(!locked && source != active, egui::Button::new("Use profile")).clicked() {
                action = Some(ProfileEdit::Switch(source.clone()));
            }
            let scans = saved.profiles.get(&source).map_or_else(
                || source.template().is_some_and(|p| p.shields.redact_secret_patterns),
                |p| p.shields.redact_secret_patterns,
            );
            if scans {
                ui.small("This profile requires Linux accessibility for secret scanning.");
            }
        });
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.label("New name");
            ui.add(egui::TextEdit::singleline(&mut self.name).hint_text("Team demo").desired_width(200.0));
        });
        ui.horizontal_wrapped(|ui| -> Result<()> {
            ui.label("Template");
            egui::ComboBox::from_id_salt("template").selected_text(self.template.name()).show_ui(ui, |ui| {
                for template in PrivacyProfile::BUILT_INS {
                    ui.selectable_value(&mut self.template, template.clone(), template.name());
                }
            });
            if ui.button("Create").clicked() {
                action = Some(ProfileEdit::Create { name: self.name()?, template: self.template.clone() });
            }
            Ok(())
        })
        .inner?;
        ui.horizontal_wrapped(|ui| -> Result<()> {
            if ui.button("Duplicate").clicked() {
                action = Some(ProfileEdit::Duplicate { name: self.name()?, source: source.clone() });
            }
            let editable = !(source.is_builtin() || locked && source == active);
            if ui.add_enabled(editable, egui::Button::new("Rename")).clicked() {
                action = Some(ProfileEdit::Rename { source: source.clone(), name: self.name()? });
            }
            if ui.add_enabled(editable, egui::Button::new("Delete")).clicked() {
                self.deleting = Some(source.clone());
            }
            Ok(())
        })
        .inner?;
        if self.deleting.as_ref() == Some(&source) {
            ui.horizontal_wrapped(|ui| {
                ui.label(if source == saved.active_profile {
                    format!("Delete {source} and select Default as the saved profile?")
                } else {
                    format!("Delete {source}?")
                });
                if ui.button("Confirm delete").clicked() {
                    action = Some(ProfileEdit::Delete(source.clone()));
                }
                if ui.button("Cancel").clicked() {
                    self.deleting = None;
                }
            });
        }
        ui.separator();
        ui.small("Export copies saved rules to the clipboard, including custom secrets and title matches. Session rules and flags are excluded.");
        if ui.button("Export JSON").clicked() {
            ui.ctx().copy_text(saved.export_profile(&source)?);
        }
        ui.collapsing("Import JSON", |ui| -> Result<()> {
            ui.label("Paste one exported profile and enter a new name above.");
            ui.add(egui::TextEdit::multiline(&mut self.json).password(true).desired_rows(2));
            if ui.button("Import as new profile").clicked() {
                action = Some(ProfileEdit::Import { name: self.name()?, json: self.json.clone() });
            }
            Ok(())
        })
        .body_returned
        .transpose()?;
        Ok(action)
    }

    fn gates(&mut self, ui: &mut egui::Ui, state: &PrivacyPolicyState) -> Result<Option<PolicyEdit>> {
        let gates = &state.policy().input_gates;
        let mut action = None;
        for (gate, label) in [
            (InputGate::ConfirmOnAppSwitch, "Confirm before switching apps"),
            (InputGate::ConfirmOnPasswordField, "Confirm before typing into password fields"),
            (InputGate::ConfirmOnTerminalType, "Confirm before typing into terminals"),
        ] {
            if let Some(on) = toggle(ui, label, gates.get(gate), state.is_locked(&PolicyLock::InputGate(gate))) {
                action = Some(PolicyEdit::SetInputGate(gate, on));
            }
        }
        ui.separator();
        ui.strong("Denied hotkeys");
        ui.horizontal_wrapped(|ui| -> Result<()> {
            ui.add(egui::TextEdit::singleline(&mut self.chord).hint_text("ctrl+w").desired_width(180.0));
            if ui.button("Add").clicked() {
                let key = Hotkey::parse(&self.chord).map_err(|_| anyhow::anyhow!("Enter a valid hotkey."))?;
                if gates.denies(&key) {
                    bail!("That hotkey is already denied.");
                }
                action = Some(PolicyEdit::AddDeniedHotkey(key));
            }
            Ok(())
        })
        .inner?;
        ui.horizontal_wrapped(|ui| {
            ui.small("Quick add");
            for text in QUICK {
                let key = Hotkey::parse(text).expect("valid quick-add chord");
                if ui.add_enabled(!gates.denies(&key), egui::Button::new(text)).clicked() {
                    action = Some(PolicyEdit::AddDeniedHotkey(key));
                }
            }
        });
        for key in &gates.denied_hotkeys {
            ui.horizontal_wrapped(|ui| {
                ui.monospace(key.to_string());
                let locked = state.is_locked(&PolicyLock::DeniedHotkey(key.clone()));
                if ui.add_enabled(!locked, egui::Button::new("Remove")).clicked() {
                    action = Some(PolicyEdit::RemoveDeniedHotkey(key.clone()));
                }
                if locked {
                    ui.small(LOCK);
                }
            });
        }
        Ok(action)
    }
}

fn toggle(ui: &mut egui::Ui, label: &str, mut on: bool, locked: bool) -> Option<bool> {
    ui.horizontal_wrapped(|ui| {
        let response = ui.add_enabled(!locked, egui::Checkbox::new(&mut on, label));
        if locked {
            ui.small(LOCK);
        }
        response.changed().then_some(on)
    })
    .inner
}

fn shields(ui: &mut egui::Ui, state: &PrivacyPolicyState) -> Option<PolicyEdit> {
    let mut action = None;
    for (shield, label) in [
        (Shield::MaskSelf, "Hide the launcher and dialogs"),
        (Shield::MaskNotifications, "Mask notifications and popups"),
        (Shield::MaskUnknownWindows, "Mask unknown windows"),
        (Shield::MaskPasswordFields, "Mask password fields"),
        (Shield::RedactSecretPatterns, "Redact secret patterns"),
        (Shield::BlankOnScreenLock, "Blank video on screen lock"),
        (Shield::MuteMicOnCurtain, "Mute microphone during curtain"),
    ] {
        if let Some(on) =
            toggle(ui, label, state.policy().shields.get(shield), state.is_locked(&PolicyLock::Shield(shield)))
        {
            action = Some(PolicyEdit::SetShield(shield, on));
        }
        if shield == Shield::RedactSecretPatterns {
            ui.small("Requires Linux accessibility. An unavailable scanner pauses video and blocks startup.");
        }
    }
    action
}

#[derive(Default)]
struct PatternEditor {
    index: Option<usize>,
    regex: bool,
    value: String,
    reveal: bool,
}

impl PatternEditor {
    fn ui(
        &mut self,
        ui: &mut egui::Ui,
        state: &PrivacyPolicyState,
        cli: &CliPrivacy,
        live: bool,
    ) -> Result<Option<PolicyEdit>> {
        ui.separator();
        ui.strong("Custom secret patterns");
        ui.small("Turn on Redact secret patterns to scan. Up to 16 patterns including launch flags, 512 bytes each.");
        if !live {
            ui.checkbox(&mut self.reveal, "Show values");
        }
        let reveal = self.reveal && !live;
        let saved = &state.persistent_policy().secret_patterns;
        let mut remove = None;
        for (i, pattern) in saved.entries().enumerate() {
            let (regex, value) = match pattern {
                SecretPattern::Literal(value) => (false, value),
                SecretPattern::Regex(value) => (true, value),
            };
            ui.horizontal_wrapped(|ui| {
                let kind = if regex { "Regex" } else { "Literal" };
                ui.label(format!("{kind} {}", i + 1));
                if ui.button("Edit").clicked() {
                    self.index = Some(i);
                    self.regex = regex;
                    self.value.clone_from(value);
                }
                if ui.button("Remove pattern").clicked() {
                    remove = Some(i);
                }
            });
            if reveal {
                ui.monospace(value);
            }
        }
        for edit in &cli.restrictions {
            if let PolicyEdit::AddSecretPatterns(patterns) = edit {
                ui.small(format!("{LOCK} · {} additional patterns", patterns.entries().len()));
            }
        }
        ui.horizontal_wrapped(|ui| {
            ui.selectable_value(&mut self.regex, false, "Literal");
            ui.selectable_value(&mut self.regex, true, "Regex");
            if let Some(index) = self.index {
                ui.label(format!("Editing pattern {}", index + 1));
            }
        });
        ui.add(egui::TextEdit::multiline(&mut self.value).password(!reveal).desired_rows(1).hint_text("Pattern"));
        let submit = ui
            .horizontal(|ui| {
                let clicked = ui.button(if self.index.is_some() { "Replace pattern" } else { "Add pattern" }).clicked();
                if self.index.is_some() && ui.button("Cancel").clicked() {
                    *self = Self::default();
                }
                clicked
            })
            .inner;
        if !submit && remove.is_none() {
            return Ok(None);
        }
        let mut next: Vec<_> = saved.entries().cloned().collect();
        if let Some(i) = remove {
            next.remove(i);
        } else {
            let entry = if self.regex {
                SecretPattern::Regex(self.value.clone())
            } else {
                SecretPattern::Literal(self.value.clone())
            };
            match self.index {
                Some(i) => next[i] = entry,
                None => next.push(entry),
            }
        }
        Ok(Some(PolicyEdit::SetSecretPatterns(SecretPatterns::try_from(next).map_err(anyhow::Error::msg)?)))
    }
}

#[cfg(test)]
mod tests;
