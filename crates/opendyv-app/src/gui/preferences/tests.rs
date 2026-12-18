use super::*;
use crate::preferences::PrivacyOptions;
use crate::runner::SessionPrivacy;
use egui::{Event, FullOutput, Modifiers, Pos2};
use opendyv_platform::{
    AppMatch, AppPolicyMode, AppRule, DisplayInfo, MaskStyle, NormalizedRect, PolicyOrigin, PrivacyPolicy, RegionKind,
    RegionMask, RevealFor, RevealTarget, RuleMode, RuleScope, SensitiveAppPreset, WindowIdentity,
};

struct Launcher {
    _dir: tempfile::TempDir,
    ctx: egui::Context,
    editor: Editor,
    cli: CliPrivacy,
    runner: PrivacyPolicyHandle,
}

impl Launcher {
    async fn new(cli: CliPrivacy) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config/preferences.json");
        let mut saved = Preferences::default();
        saved.profiles.insert(named("Demo"), PrivacyPolicy::default());
        saved.save(&path).unwrap();
        let slot = Arc::new(OnceLock::new());
        let options = PrivacyOptions {
            cli: cli.clone(),
            preferences: Some(saved),
            launcher_policy: Some(slot.clone()),
            ..Default::default()
        };
        let display = DisplayInfo {
            id: 1,
            name: "Test".into(),
            x: 0,
            y: 0,
            width: 320,
            height: 200,
            scale_factor: 1.0,
            is_primary: true,
        };
        let session = SessionPrivacy::bind(&options, Err("no tracker".into()), &display, 4).await.unwrap();
        let runner = session.input(4).provider.policy().clone();
        let editor = Editor::load(path, &cli, Some(slot.get().unwrap()), false, &Arc::default()).unwrap();
        Self { _dir: dir, ctx: egui::Context::default(), editor, cli, runner }
    }

    fn frame(&mut self, events: Vec<Event>) -> FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(465., 840.))),
            events,
            ..Default::default()
        };
        let mut output = self.ctx.run_ui(input, |ui| {
            self.editor.ui(ui, &self.cli);
        });
        output.textures_delta.clear();
        output
    }

    fn position(&mut self, text: &str) -> Pos2 {
        self.frame(vec![])
            .shapes
            .iter()
            .find_map(|s| match &s.shape {
                egui::Shape::Text(label) if label.galley.text() == text => Some(label.visual_bounding_rect().center()),
                _ => None,
            })
            .unwrap_or_else(|| panic!("missing {text}, error {:?}", self.editor.fields.error))
    }

    fn press(&mut self, text: &str) -> FullOutput {
        self.frame(vec![]);
        let pos = self.position(text);
        let pointer = |pressed| {
            vec![
                Event::PointerMoved(pos),
                Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE },
            ]
        };
        self.frame(pointer(true));
        self.frame(pointer(false))
    }

    fn click(&mut self, text: &str) -> FullOutput {
        let out = self.press(text);
        assert_eq!(self.editor.fields.error, None, "{text}");
        let disk = self.disk();
        assert_eq!(disk, self.editor.saved, "{text}");
        let state = self.runner.load();
        let active = self.cli.profile.as_ref().unwrap_or(&disk.active_profile);
        assert_eq!(state.active_profile().name(), active.name(), "{text}");
        assert_eq!(&disk.profile(active).unwrap(), state.persistent_policy(), "{text}");
        out
    }

    fn disk(&self) -> Preferences {
        Preferences::load(&self.editor.path).unwrap().unwrap()
    }
}

fn named(name: &str) -> PrivacyProfile {
    PrivacyProfile::try_from(name.to_owned()).unwrap()
}

#[tokio::test]
async fn switching_creating_duplicating_renaming_and_deleting_follow_the_saved_policy() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    app.click("Automatic Shields");
    app.click("Mask notifications and popups");
    app.click("Profiles");
    app.editor.fields.name = "Fresh".into();
    app.click("Create");
    assert_eq!(app.disk().profile(&named("Fresh")), Some(PrivacyPolicy::default()));
    app.editor.fields.name = "Copy".into();
    app.click("Duplicate");
    assert!(app.disk().profile(&named("Copy")).unwrap().shields.mask_notifications);
    assert_eq!(app.disk().active_profile, PrivacyProfile::Default);
    app.click("Fresh");
    app.click("Use profile");
    assert!(!app.runner.load().policy().shields.mask_notifications);
    for name in ["Work", "WORK"] {
        app.editor.fields.name = name.into();
        app.click("Rename");
        assert_eq!(app.runner.load().active_profile().name(), name);
    }
    app.click("Delete");
    assert!(app.disk().profiles.contains_key(&named("Work")));
    app.click("Confirm delete");
    assert!(!app.disk().profiles.contains_key(&named("Work")));
    assert_eq!(app.runner.load().active_profile(), PrivacyProfile::Default);
    assert!(app.runner.load().policy().shields.mask_notifications);
    app.click("Strict");
    app.click("Use profile");
    assert_eq!(app.runner.load().policy(), &PrivacyProfile::Strict.template().unwrap());
}

#[tokio::test]
async fn every_shield_gate_and_hotkey_reaches_disk_and_the_runner() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    app.click("Automatic Shields");
    for (shield, label) in Shield::ALL.into_iter().zip([
        "Hide the launcher and dialogs",
        "Mask notifications and popups",
        "Mask password fields",
        "Redact secret patterns",
        "Mask unknown windows",
        "Blank video on screen lock",
        "Mute microphone during curtain",
    ]) {
        for enabled in [true, false] {
            app.click(label);
            assert_eq!(app.runner.load().policy().shields.get(shield), enabled, "{label}");
        }
    }
    app.click("Action Gates & Hotkeys");
    for (gate, label) in InputGate::ALL.into_iter().zip([
        "Confirm before switching apps",
        "Confirm before typing into password fields",
        "Confirm before typing into terminals",
    ]) {
        for enabled in [true, false] {
            app.click(label);
            assert_eq!(app.runner.load().policy().input_gates.get(gate), enabled, "{label}");
        }
    }
    app.editor.fields.chord = "ctrl+w".into();
    for (button, text) in std::iter::once(("Add", "ctrl+w")).chain(QUICK.map(|s| (s, s))) {
        app.click(button);
        assert!(app.runner.load().policy().input_gates.denies(&Hotkey::parse(text).unwrap()));
        app.click("Remove");
        assert!(app.runner.load().policy().input_gates.denied_hotkeys.is_empty());
    }
}

#[tokio::test]
async fn launch_locks_render_read_only_and_never_leak_into_saved_profiles() {
    let cli = CliPrivacy {
        profile: Some(named("Demo")),
        restrictions: vec![
            PolicyEdit::SetShield(Shield::MuteMicOnCurtain, true),
            PolicyEdit::AddDeniedHotkey(Hotkey::parse("ctrl+q").unwrap()),
        ],
    };
    let mut app = Launcher::new(cli).await;
    app.runner.update(PolicyEdit::SetInputGate(InputGate::ConfirmOnAppSwitch, true), PolicyOrigin::Cli).unwrap();
    let locked = app.runner.load();
    let before = app.disk();
    app.position(LOCK);
    for text in [
        "Rename",
        "Delete",
        "Default",
        "Use profile",
        "Automatic Shields",
        "Mute microphone during curtain",
        "Action Gates & Hotkeys",
        "Confirm before switching apps",
        "Remove",
        "ctrl+q",
    ] {
        app.click(text);
        app.position(LOCK);
    }
    assert_eq!(locked, app.runner.load());
    assert_eq!(before, app.disk());
    app.click("alt+f4");
    let disk = app.disk();
    assert_eq!(disk.active_profile, PrivacyProfile::Default);
    let policy = disk.profile(&named("Demo")).unwrap();
    assert!(!policy.shields.mute_mic_on_curtain && !policy.input_gates.confirm_on_app_switch);
    assert_eq!(policy.input_gates.denied_hotkeys.len(), 1);
    assert_eq!(app.runner.load().policy().input_gates.denied_hotkeys.len(), 2);
}

#[tokio::test]
async fn export_and_import_only_carry_the_saved_profile() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    app.click("Coding");
    app.click("Use profile");
    app.runner.update(PolicyEdit::AddDeniedHotkey(Hotkey::parse("ctrl+k").unwrap()), PolicyOrigin::Session).unwrap();
    let output = app.click("Export JSON");
    let json = output
        .platform_output
        .commands
        .into_iter()
        .find_map(|cmd| match cmd {
            egui::OutputCommand::CopyText(text) => Some(text),
            _ => None,
        })
        .unwrap();
    assert!(!json.contains("ctrl+k"));
    app.click("Import JSON");
    app.ctx.global_style_mut(|style| style.animation_time = 0.0);
    app.editor.fields.name = "Imported".into();
    app.editor.fields.json = json;
    app.click("Import as new profile");
    assert_eq!(app.disk().profile(&named("Imported")), PrivacyProfile::Coding.template());
    let before = app.disk();
    let live = app.runner.load();
    for text in [
        r#"{"schema":3,"profiles":{"Default":{}}}"#,
        r#"{"schema":2,"profiles":{"Default":{"future":true}}}"#,
        r#"{"schema":2,"active_profile":"Missing","profiles":{"Default":{}}}"#,
        r#"{"schema":2,"profiles":{"Default":{},"Demo":{}}}"#,
        r#"{"schema":2,"profiles":{"Default":{"input_gates":{"denied_hotkeys":["a+b"]}}}}"#,
    ] {
        let edit = ProfileEdit::Import { name: named("Invalid"), json: text.into() };
        assert!(app.editor.apply(&app.cli, edit).is_err());
        assert_eq!(app.disk(), before);
        assert_eq!(app.runner.load(), live);
    }
}

#[tokio::test]
async fn managing_an_inactive_profile_does_not_switch_the_session() {
    let mut app = Launcher::new(CliPrivacy { profile: Some(named("Demo")), ..Default::default() }).await;
    let before = app.runner.load();
    app.editor.fields.name = "Other".into();
    app.click("Create");
    app.click("Other");
    app.editor.fields.name = "Renamed".into();
    app.click("Rename");
    assert!(app.disk().profiles.contains_key(&named("Renamed")));
    app.click("Delete");
    app.click("Confirm delete");
    assert!(!app.disk().profiles.contains_key(&named("Renamed")));
    assert_eq!(app.runner.load(), before);
}

#[test]
fn disconnected_edits_survive_reopening_and_reject_a_stale_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config/preferences.json");
    let cli = CliPrivacy::default();
    let mut editor = Editor::load(path.clone(), &cli, None, false, &Arc::default()).unwrap();
    let edit = |enabled| ProfileEdit::Policy(PolicyEdit::SetShield(Shield::MaskSelf, enabled));
    editor.apply(&cli, edit(true)).unwrap();
    let mut reopened = Editor::load(path.clone(), &cli, None, false, &Arc::default()).unwrap();
    assert!(reopened.handle.load().policy().shields.mask_self);
    reopened.apply(&cli, ProfileEdit::Switch(PrivacyProfile::SingleApp)).unwrap();
    assert!(editor.apply(&cli, edit(false)).is_err());
    assert!(editor.handle.load().policy().shields.mask_self);
    assert_eq!(Preferences::load(&path).unwrap().unwrap().active_profile, PrivacyProfile::SingleApp);
}

#[tokio::test]
async fn a_failed_save_keeps_the_live_policy_and_can_be_retried() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    let before = app.disk();
    let lock = app.editor.path.with_file_name("preferences.lock");
    std::fs::create_dir(&lock).unwrap();
    app.editor.apply(&app.cli, ProfileEdit::Switch(named("Demo"))).unwrap();
    assert_eq!(app.runner.load().active_profile(), named("Demo"));
    let edit = ProfileEdit::Policy(PolicyEdit::SetShield(Shield::MaskSelf, true));
    app.editor.apply(&app.cli, edit).unwrap();
    assert!(app.runner.load().policy().shields.mask_self);
    assert_eq!(app.disk(), before);
    app.position("Save failed. Changes apply here only. New sessions use the file on disk.");
    std::fs::remove_dir(lock).unwrap();
    app.click("Retry save");
    assert!(app.editor.unsaved_from.is_none());
    assert_eq!(app.disk().active_profile, named("Demo"));
    assert!(app.disk().profile(&named("Demo")).unwrap().shields.mask_self);
}

#[tokio::test]
async fn retry_preserves_another_launchers_edits() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    let lock = app.editor.path.with_file_name("preferences.lock");
    std::fs::create_dir(&lock).unwrap();
    app.editor.apply(&app.cli, ProfileEdit::Switch(named("Demo"))).unwrap();
    std::fs::remove_dir(lock).unwrap();
    let mut other = Editor::load(app.editor.path.clone(), &app.cli, None, false, &Arc::default()).unwrap();
    other.apply(&app.cli, ProfileEdit::Switch(PrivacyProfile::Strict)).unwrap();
    app.editor.retry_save();
    assert!(app.editor.unsaved_from.is_some());
    assert!(app.editor.fields.error.as_ref().unwrap().contains("changed on disk"));
    assert_eq!(app.disk().active_profile, PrivacyProfile::Strict);
    assert_eq!(app.runner.load().active_profile(), named("Demo"));
}

#[tokio::test]
async fn custom_patterns_edit_only_the_profile_and_keep_launch_values_hidden() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    let cli = SecretPatterns::try_from(vec![SecretPattern::Literal("synthetic-flag".into())]).unwrap();
    for edit in [PolicyEdit::AddSecretPatterns(cli.clone()), PolicyEdit::SetShield(Shield::RedactSecretPatterns, true)]
    {
        app.runner.update(edit.clone(), PolicyOrigin::Cli).unwrap();
        app.cli.restrictions.push(edit);
    }
    app.click("Automatic Shields");
    app.click("Redact secret patterns");
    app.editor.fields.patterns.value = "synthetic-literal".into();
    app.click("Add pattern");
    assert_eq!(app.runner.load().policy().secret_patterns.entries().len(), 2);
    assert!(app.runner.load().policy().shields.redact_secret_patterns);
    app.click("Edit");
    assert_eq!(app.editor.fields.patterns.value, "synthetic-literal");
    let output = app.click("Regex");
    assert!(
        output
            .shapes
            .iter()
            .all(|s| !matches!(&s.shape, egui::Shape::Text(label) if label.galley.text().contains("synthetic-")))
    );
    app.editor.fields.patterns.value = "EXAMPLE_[0-9]+".into();
    app.click("Replace pattern");
    let saved = app.disk().profile(&PrivacyProfile::Default).unwrap();
    assert!(!saved.shields.redact_secret_patterns);
    assert_eq!(serde_json::to_value(&saved.secret_patterns).unwrap(), serde_json::json!([{"regex":"EXAMPLE_[0-9]+"}]));
    let export = app.disk().export_profile(&PrivacyProfile::Default).unwrap();
    assert!(export.contains("EXAMPLE_[0-9]+"));
    assert!(!export.contains("synthetic-flag"));
    app.click("Remove pattern");
    assert!(app.disk().profile(&PrivacyProfile::Default).unwrap().secret_patterns.is_empty());
    assert_eq!(app.runner.load().policy().secret_patterns, cli);
}

#[tokio::test]
async fn invalid_patterns_do_not_echo_input_save_or_change_the_live_policy() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    let before = app.disk();
    let live = app.runner.load();
    app.click("Automatic Shields");
    app.click("Regex");
    for invalid in ["synthetic-invalid[", ".*", &"a".repeat(513)] {
        app.editor.fields.patterns.value = invalid.to_string();
        app.press("Add pattern");
        assert!(!app.editor.fields.error.as_ref().unwrap().contains(invalid));
        assert_eq!(app.runner.load(), live);
        assert_eq!(app.disk(), before);
    }
}

#[tokio::test]
async fn applications_explain_missing_tracking_and_show_the_actual_preset_matches() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    app.ctx.global_style_mut(|style| style.animation_time = 0.0);
    app.click("Applications");
    app.position("Global window tracking unavailable");
    app.position("Alternatives include Portal App Lens, region masks, the panic curtain and --ghost.");
    app.editor.window_source = OnceLock::from(Some(opendyv_platform::WindowSource::X11));
    let out = app.click("Matches");
    assert!(
        out.shapes
            .iter()
            .all(|s| !matches!(&s.shape, egui::Shape::Text(t) if t.galley.text().contains("tracking unavailable")))
    );
    for (field, value) in SensitiveAppPreset::PasswordManagers.match_list() {
        app.position(&format!("{field} = {value}"));
    }
    app.click("Matches");
    for (preset, label) in SensitiveAppPreset::ALL.into_iter().zip([
        "Password managers",
        "2FA authenticators",
        "Authentication prompts",
        "Private browsing titles",
        "Chat & mail",
        "Terminals",
    ]) {
        for enabled in [true, false] {
            app.click(label);
            assert_eq!(app.runner.load().policy().presets.contains(&preset), enabled);
        }
    }
}

#[tokio::test]
async fn named_and_title_rules_edit_in_place_and_toggle_enforcement() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    app.click("Applications");
    app.click("New rule");
    let before = app.runner.load();
    app.press("Add rule");
    assert!(app.editor.fields.error.is_some());
    assert_eq!(before, app.runner.load());
    let draft = app.editor.fields.apps.draft.as_mut().unwrap();
    draft.label = "Vault".into();
    draft.matcher.app_id = Some("org.example.Vault".into());
    app.click("Add rule");
    let window = WindowIdentity { app_id: Some("org.example.Vault"), title: Some("Bank"), ..Default::default() };
    let protected =
        |state: &PrivacyPolicyState| state.policy().app_decision(&window, std::time::Instant::now()).is_protected();
    let first = app.runner.load();
    assert!(protected(&first));
    app.click("Edit");
    let draft = app.editor.fields.apps.draft.as_mut().unwrap();
    draft.matcher.title_glob = Some("*Bank*".into());
    let out = app.click("Save rule");
    assert!(out.shapes.iter().all(|s| !matches!(&s.shape, egui::Shape::Text(t) if t.galley.text().contains("Bank"))));
    let updated = app.runner.load();
    assert_eq!(updated.revision(), first.revision() + 1);
    assert_eq!(updated.policy().app_rules[0].id, first.policy().app_rules[0].id);
    assert!(protected(&updated));
    assert!(!updated.policy().app_rules[0].matcher.matches(&WindowIdentity { title: Some("Other"), ..window }));
    app.click("Enabled");
    assert!(!protected(&app.runner.load()));
    assert!(!app.runner.load().masks_pixels());
    app.click("Enabled");
    assert!(protected(&app.runner.load()));
    app.click("Remove");
    assert!(app.runner.load().policy().app_rules.is_empty());
    app.click("Allowlist");
    assert_eq!(app.runner.load().policy().app_policy_mode, AppPolicyMode::Allowlist);
    assert!(protected(&app.runner.load()));
    app.click("New rule");
    app.editor.fields.apps.draft.as_mut().unwrap().matcher.title_glob = Some("*Bank*".into());
    app.click("Add rule");
    assert!(!protected(&app.runner.load()));
    app.click("Enabled");
    assert!(protected(&app.runner.load()));
    app.click("Remove");
    app.click("Denylist");
    assert!(!protected(&app.runner.load()));
}

fn zone(kind: RegionKind, scope: RuleScope) -> RegionMask {
    RegionMask {
        id: "z1".into(),
        label: "Corner".into(),
        display: Some("DP-1".into()),
        enabled: true,
        rect: NormalizedRect::new(0.5, 0.25, 0.5, 0.75).unwrap(),
        kind,
        scope,
    }
}

#[tokio::test]
async fn only_promotion_persists_a_session_zone() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    let before = app.disk();
    let region = zone(RegionKind::Exclude, RuleScope::Session);
    app.runner.update(PolicyEdit::AddRegion(region.clone()), PolicyOrigin::Session).unwrap();
    app.click("Desktop Regions");
    app.position("Corner");
    app.position("DP-1 · x 0.5  y 0.25  width 0.5  height 0.75");
    app.position("Exclude · Session only");
    app.click("Enabled");
    assert!(!app.runner.load().policy().regions[0].enabled);
    app.click("Delete");
    assert!(app.runner.load().policy().regions.is_empty());
    assert_eq!(app.disk(), before);
    let revision = app.runner.update(PolicyEdit::AddRegion(region.clone()), PolicyOrigin::Session).unwrap();
    app.click("Solid black");
    assert_eq!(app.runner.load().policy().mask_style, MaskStyle::SolidBlack);
    assert!(app.disk().profile(&PrivacyProfile::Default).unwrap().regions.is_empty());
    app.click("Promote to permanent");
    let promoted = app.runner.load();
    assert_eq!(promoted.revision(), revision + 2);
    assert_eq!(promoted.policy().regions, [RegionMask { scope: RuleScope::Persistent, ..region }]);
    assert_eq!(promoted.persistent_policy(), promoted.policy());
    app.position("Exclude · Saved");
    app.click("Enabled");
    assert!(!app.runner.load().policy().regions[0].enabled);
    app.click("Delete");
    assert!(app.runner.load().policy().regions.is_empty());
    app.click("Opaque labeled");
    assert_eq!(app.runner.load().policy().mask_style, MaskStyle::OpaqueLabeled);
}

#[tokio::test]
async fn launch_rules_presets_and_regions_cannot_be_changed_or_promoted() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    let rule = AppRule {
        id: "cli-deny-title-1".into(),
        label: String::new(),
        mode: RuleMode::Deny,
        enabled: true,
        matcher: AppMatch { title_glob: Some("*Bank*".into()), ..Default::default() },
        scope: RuleScope::Session,
    };
    let region = zone(RegionKind::Spotlight, RuleScope::Session);
    for edit in [
        PolicyEdit::AddAppRule(rule.clone()),
        PolicyEdit::AddPreset(SensitiveAppPreset::PasswordManagers),
        PolicyEdit::SetAppPolicyMode(AppPolicyMode::Allowlist),
        PolicyEdit::AddRegion(region.clone()),
        PolicyEdit::SetMaskStyle(MaskStyle::SolidBlack),
    ] {
        app.runner.update(edit.clone(), PolicyOrigin::Cli).unwrap();
        app.cli.restrictions.push(edit);
    }
    let before = app.disk();
    let locked = app.runner.load();
    app.click("Applications");
    app.position(LOCK);
    for label in ["Denylist", "Enabled", "Edit", "Remove", "Password managers"] {
        app.click(label);
        assert!(app.editor.fields.apps.draft.is_none());
    }
    app.click("Desktop Regions");
    app.position(LOCK);
    app.position("Spotlight · Session only");
    for label in ["Opaque labeled", "Enabled", "Promote to permanent", "Delete"] {
        app.click(label);
    }
    assert!(app.runner.update(PolicyEdit::PromoteRegion(region.id), PolicyOrigin::Profile).is_err());
    assert!(
        app.runner
            .update(PolicyEdit::UpdateAppRule(AppRule { enabled: false, ..rule }), PolicyOrigin::Session)
            .is_err()
    );
    assert_eq!(before, app.disk());
    assert_eq!(locked, app.runner.load());
    app.click("Applications");
    app.click("Terminals");
    let saved = app.disk().profile(&PrivacyProfile::Default).unwrap();
    assert_eq!(saved.app_rules, []);
    assert!(saved.regions.is_empty());
    assert_eq!(saved.presets, [SensitiveAppPreset::Terminals].into());
    assert_eq!(app.runner.load().policy().regions.len(), 1);
    assert_eq!(app.runner.load().policy().app_rules.len(), 1);
}

fn reveals(app: &Launcher) -> Vec<RevealTarget> {
    let session = app.editor.session.as_ref().unwrap();
    session.provider.reveals(&session.display, session.fps).into_iter().map(|reveal| reveal.target).collect()
}

fn shows(app: &mut Launcher, text: &str) -> bool {
    app.frame(vec![]);
    app.frame(vec![])
        .shapes
        .iter()
        .any(|s| matches!(&s.shape, egui::Shape::Text(label) if label.galley.text().starts_with(text)))
}

#[tokio::test]
async fn rules_presets_and_regions_reveal_for_a_while_and_save_nothing() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    let rule = AppRule {
        id: "vault".into(),
        label: "Vault".into(),
        mode: RuleMode::Deny,
        enabled: true,
        matcher: AppMatch { app_id: Some("org.example.Vault".into()), ..Default::default() },
        scope: RuleScope::Persistent,
    };
    for (section, edit, target) in [
        ("Applications", PolicyEdit::AddAppRule(rule), RevealTarget::AppRule("vault".into())),
        (
            "Applications",
            PolicyEdit::AddPreset(SensitiveAppPreset::PasswordManagers),
            RevealTarget::Preset(SensitiveAppPreset::PasswordManagers),
        ),
        (
            "Desktop Regions",
            PolicyEdit::AddRegion(zone(RegionKind::Exclude, RuleScope::Persistent)),
            RevealTarget::Region("z1".into()),
        ),
    ] {
        app.editor.apply(&app.cli, ProfileEdit::Policy(edit)).unwrap();
        let before = app.disk();
        app.click(section);
        app.click("Reveal");
        assert!(!shows(&mut app, "Reveal until its window loses focus"), "no tracker reports focus here");
        assert!(shows(&mut app, "This desktop doesn't report which window has focus"));
        app.click("Reveal for 15 seconds");
        assert_eq!(reveals(&app), std::slice::from_ref(&target));
        assert!(shows(&mut app, "Revealed · 1"), "{target:?} shows what is left");
        app.click("Reveal");
        app.click("Mask again now");
        assert!(reveals(&app).is_empty(), "{target:?}");
        assert!(!shows(&mut app, "Revealed"));
        assert_eq!(app.disk(), before);
        if let RevealTarget::AppRule(id) = target {
            app.editor.apply(&app.cli, ProfileEdit::Policy(PolicyEdit::RemoveAppRule(id))).unwrap();
        }
    }
}

#[tokio::test]
async fn launch_locked_masks_offer_no_reveal() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    let edits = [
        PolicyEdit::AddPreset(SensitiveAppPreset::PasswordManagers),
        PolicyEdit::AddRegion(zone(RegionKind::Exclude, RuleScope::Session)),
    ];
    for edit in edits {
        app.runner.update(edit.clone(), PolicyOrigin::Cli).unwrap();
        app.cli.restrictions.push(edit);
    }
    for section in ["Applications", "Desktop Regions"] {
        app.click(section);
        app.click("Reveal");
        assert!(!shows(&mut app, "Reveal for"), "{section}");
    }
    let session = Arc::clone(app.editor.session.as_ref().unwrap());
    let target = RevealTarget::Region("z1".into());
    assert!(app.editor.apply(&app.cli, ProfileEdit::Reveal(session, target, RevealFor::Seconds15)).is_err());
    assert!(reveals(&app).is_empty());
}

#[tokio::test]
async fn a_reveal_until_focus_loss_is_offered_where_the_tracker_reports_focus() {
    use opendyv_platform::{PrivacyMaskProvider, WindowSnapshotPublisher, WindowSource};
    let mut app = Launcher::new(CliPrivacy::default()).await;
    app.editor
        .apply(&app.cli, ProfileEdit::Policy(PolicyEdit::AddRegion(zone(RegionKind::Exclude, RuleScope::Persistent))))
        .unwrap();
    let session = app.editor.session.take().unwrap();
    let windows = WindowSnapshotPublisher::new();
    let provider = PrivacyMaskProvider::new(app.runner.clone()).with_windows(windows.clone());
    windows.publish_query(opendyv_platform::WindowQuery {
        taken_at: std::time::Instant::now(),
        capability: opendyv_platform::WindowTrackingCapability::Full,
        windows: vec![],
        focus_known: true,
        popups_known: true,
        shown_workspaces: vec![],
    });
    app.editor.session = Some(Arc::new(LauncherPolicy {
        provider: Arc::new(provider),
        display: session.display.clone(),
        fps: session.fps,
        max_width: 1280,
        video_enabled: true,
        cli_lens_locked: false,
        is_ghost: false,
        window_source: Some(WindowSource::X11),
        window_refresh: None,
    }));
    app.click("Desktop Regions");
    app.click("Reveal");
    assert!(!shows(&mut app, "This desktop doesn't report"));
    let revision = app.runner.load().revision();
    app.click("Reveal until its window loses focus");
    assert_eq!(app.runner.load().revision(), revision + 1);
    assert!(app.editor.session.as_ref().unwrap().provider.needs_windows(std::time::Instant::now()));
}

#[test]
fn a_reveal_needs_a_session() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config/preferences.json");
    Preferences::default().save(&path).unwrap();
    let cli = CliPrivacy::default();
    let mut editor = Editor::load(path, &cli, None, false, &Arc::default()).unwrap();
    editor
        .apply(&cli, ProfileEdit::Policy(PolicyEdit::AddRegion(zone(RegionKind::Exclude, RuleScope::Persistent))))
        .unwrap();
    let runner = editor.handle.clone();
    let mut app = Launcher { _dir: dir, ctx: egui::Context::default(), editor, cli, runner };
    app.click("Desktop Regions");
    app.click("Reveal");
    assert!(!shows(&mut app, "Reveal for"));
}

#[tokio::test]
async fn promoting_a_session_override_replaces_only_its_saved_zone() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    let original = zone(RegionKind::Exclude, RuleScope::Persistent);
    app.editor.apply(&app.cli, ProfileEdit::Policy(PolicyEdit::AddRegion(original))).unwrap();
    let moved = zone(RegionKind::Spotlight, RuleScope::Session);
    app.runner.update(PolicyEdit::UpdateRegion(moved.clone()), PolicyOrigin::Session).unwrap();
    app.click("Desktop Regions");
    app.position("This session overrides a saved zone. Promotion replaces the saved zone.");
    app.click("Promote to permanent");
    let promoted = app.runner.load();
    assert_eq!(promoted.policy().regions, [RegionMask { scope: RuleScope::Persistent, ..moved }]);
    assert_eq!(promoted.persistent_policy(), promoted.policy());
    app.runner.update(PolicyEdit::RemoveRegion("z1".into()), PolicyOrigin::Session).unwrap();
    app.position("Removed for this session. Editing restores the saved zone.");
    app.click("Enabled");
    assert_eq!(app.runner.load().policy(), promoted.policy());
}

#[tokio::test]
async fn session_edits_keep_the_retry_for_an_unsaved_profile_change() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    let region = zone(RegionKind::Exclude, RuleScope::Session);
    app.runner.update(PolicyEdit::AddRegion(region), PolicyOrigin::Session).unwrap();
    app.click("Desktop Regions");
    let before = app.disk();
    let lock = app.editor.path.with_file_name("preferences.lock");
    std::fs::create_dir(&lock).unwrap();
    app.press("Solid black");
    assert_eq!(app.runner.load().policy().mask_style, MaskStyle::SolidBlack);
    std::fs::remove_dir(lock).unwrap();
    app.press("Enabled");
    assert!(!app.runner.load().policy().regions[0].enabled);
    assert_eq!(app.editor.unsaved_from.as_ref(), Some(&before));
    assert_eq!(app.disk(), before);
    app.click("Retry save");
    assert!(app.editor.unsaved_from.is_none());
    let saved = app.disk().profile(&PrivacyProfile::Default).unwrap();
    assert_eq!(saved.mask_style, MaskStyle::SolidBlack);
    assert!(saved.regions.is_empty());
}

#[tokio::test]
async fn unmatched_fields_warn_before_saving_and_enabling_a_rule_for_another_desktop() {
    use opendyv_platform::WindowSource;
    let mut app = Launcher::new(CliPrivacy::default()).await;
    app.editor.window_source = OnceLock::from(Some(WindowSource::X11));
    app.click("Applications");
    app.click("New rule");
    let draft = app.editor.fields.apps.draft.as_mut().unwrap();
    draft.matcher.app_id = Some("org.example.Vault".into());
    draft.matcher.title_glob = Some("*Bank*".into());
    app.position("This rule cannot match on X11. Use WM_CLASS instead of App ID.");
    app.click("Add rule");
    app.click("Enabled");
    app.position("This rule cannot match on X11. Use WM_CLASS instead of App ID.");
    app.click("Enabled");
    assert!(app.runner.load().policy().app_rules[0].enabled);
    app.editor.window_source = OnceLock::from(Some(WindowSource::Sway));
    let out = app.click("Edit");
    assert!(
        out.shapes
            .iter()
            .all(|s| !matches!(&s.shape, egui::Shape::Text(t) if t.galley.text().contains("cannot match")))
    );
    for source in [WindowSource::X11, WindowSource::Sway, WindowSource::Win32] {
        app.editor.window_source = OnceLock::from(Some(source));
        app.editor.fields.apps.draft.as_mut().unwrap().matcher = AppMatch {
            bundle_id: Some("org.example.Vault".into()),
            executable: Some("/opt/bin/vault".into()),
            ..Default::default()
        };
        app.position("This rule cannot match here. The tracker does not report Bundle ID.");
        app.position("This rule cannot match here. Enter the executable name without its path.");
    }
    app.editor.window_source = OnceLock::from(Some(WindowSource::Win32));
    app.editor.fields.apps.draft.as_mut().unwrap().matcher =
        AppMatch { wm_class: Some("Chrome_WidgetWin_1".into()), ..Default::default() };
    app.position("This rule cannot match on Windows. Use Executable or Title glob instead.");
    app.editor.window_source = OnceLock::from(Some(WindowSource::CoreGraphics));
    app.editor.fields.apps.draft.as_mut().unwrap().matcher =
        AppMatch { bundle_id: Some("com.1password.1password".into()), ..Default::default() };
    let mac_bundle_out = app.frame(vec![]);
    assert!(
        mac_bundle_out
            .shapes
            .iter()
            .all(|s| !matches!(&s.shape, egui::Shape::Text(t) if t.galley.text().contains("cannot match"))),
        "macOS CoreGraphics supports Bundle ID without warning"
    );
    app.editor.fields.apps.draft.as_mut().unwrap().matcher =
        AppMatch { app_id: Some("org.example.Vault".into()), ..Default::default() };
    app.position("This rule cannot match on macOS. Use Bundle ID, Executable or Title glob instead.");
}

#[tokio::test]
async fn a_launch_spotlight_locks_only_enabling_an_overlapping_saved_spotlight() {
    let mut app = Launcher::new(CliPrivacy::default()).await;
    let mut saved = zone(RegionKind::Spotlight, RuleScope::Persistent);
    saved.enabled = false;
    app.editor.apply(&app.cli, ProfileEdit::Policy(PolicyEdit::AddRegion(saved))).unwrap();
    let mut cli = zone(RegionKind::Spotlight, RuleScope::Session);
    cli.id = "cli-spotlight".into();
    cli.display = None;
    app.runner.update(PolicyEdit::AddRegion(cli), PolicyOrigin::Cli).unwrap();
    app.click("Desktop Regions");
    let before = app.runner.load();
    app.click("Enabled");
    assert_eq!(app.runner.load(), before);
    app.position("🔒 Locked by launch flag · Spotlight");
    app.click("Delete");
    assert!(app.runner.load().persistent_policy().regions.is_empty());
    let exclude = zone(RegionKind::Exclude, RuleScope::Persistent);
    app.editor.apply(&app.cli, ProfileEdit::Policy(PolicyEdit::AddRegion(exclude))).unwrap();
    app.click("Enabled");
    assert!(!app.runner.load().persistent_policy().regions[0].enabled);
    assert!(app.runner.load().policy().regions[1].enabled);
}

#[test]
fn procedure_privacy_inherits_unsaved_and_session_only_preferences_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cfg").join("preferences.json");
    let cli = CliPrivacy::default();
    let masks = Arc::new(LauncherMasks::default());
    let mut panel = Panel::loaded(path.clone(), &cli, None, Arc::clone(&masks));

    let session_rule = AppRule {
        enabled: true,
        id: "session-deny-vault".into(),
        label: "SessionVault".into(),
        mode: RuleMode::Deny,
        matcher: AppMatch { app_id: Some("org.example.SessionVault".into()), ..AppMatch::default() },
        scope: RuleScope::Session,
    };
    panel
        .editor
        .as_mut()
        .unwrap()
        .as_mut()
        .unwrap()
        .apply(&cli, ProfileEdit::Session(PolicyEdit::AddAppRule(session_rule.clone())))
        .unwrap();

    let unsaved_rule = AppRule {
        enabled: true,
        id: "unsaved-deny-mail".into(),
        label: "UnsavedMail".into(),
        mode: RuleMode::Deny,
        matcher: AppMatch { app_id: Some("org.example.UnsavedMail".into()), ..AppMatch::default() },
        scope: RuleScope::Persistent,
    };
    {
        let editor = panel.editor.as_mut().unwrap().as_mut().unwrap();
        let before = editor.saved.clone();
        let mut policy = editor.saved.profile(&PrivacyProfile::Default).unwrap();
        policy.app_rules.push(unsaved_rule);
        editor.saved.profiles.insert(PrivacyProfile::Default, policy);
        editor.unsaved_from = Some(before);
    }

    let base = crate::preferences::PrivacyOptions {
        launcher_masks: Some(masks),
        ..crate::preferences::PrivacyOptions::default()
    };
    let effective = panel.procedure_privacy_at(base, Some(&path)).unwrap();
    assert!(effective.preferences.is_some(), "unsaved preferences must be carried to procedures");
    assert_eq!(effective.session_edits, vec![PolicyEdit::AddAppRule(session_rule)]);
    let handle = effective.policy_handle().unwrap();
    for edit in &effective.session_edits {
        handle.update(edit.clone(), PolicyOrigin::Session).unwrap();
    }
    let state = handle.load();
    let ids: Vec<&str> = state.policy().app_rules.iter().map(|r| r.id.as_str()).collect();
    assert!(ids.contains(&"session-deny-vault"), "missing session-only rule: {ids:?}");
    assert!(ids.contains(&"unsaved-deny-mail"), "missing unsaved persistent rule: {ids:?}");

    // If another process modifies preferences.json on disk while the open editor holds unsaved edits,
    // procedure_privacy_at must fail closed rather than silently overriding the newer saved policy.
    let mut external = Preferences::default();
    external.profiles.entry(PrivacyProfile::Default).or_default().shields.mask_self = true;
    external.save(&path).unwrap();
    let err = panel.procedure_privacy_at(crate::preferences::PrivacyOptions::default(), Some(&path)).unwrap_err();
    assert!(err.to_string().contains("Saved profile changed outside the launcher"), "{err}");
}

#[test]
fn unsaved_preferences_can_reopen_and_edit_live_during_procedure() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cfg").join("preferences.json");
    let baseline = Preferences::default();
    baseline.save(&path).unwrap();
    let cli = CliPrivacy::default();
    let masks = Arc::new(LauncherMasks::default());
    let mut panel = Panel::loaded(path.clone(), &cli, None, Arc::clone(&masks));

    // Simulate a failed persistent save before launching a procedure.
    let lock = path.with_file_name("preferences.lock");
    let _ = std::fs::remove_file(&lock);
    std::fs::create_dir(&lock).unwrap();
    let unsaved_rule = AppRule {
        enabled: true,
        id: "unsaved-deny-vault".into(),
        label: "UnsavedVault".into(),
        mode: RuleMode::Deny,
        matcher: AppMatch { app_id: Some("org.example.UnsavedVault".into()), ..AppMatch::default() },
        scope: RuleScope::Persistent,
    };
    panel
        .editor
        .as_mut()
        .unwrap()
        .as_mut()
        .unwrap()
        .apply(&cli, ProfileEdit::Policy(PolicyEdit::AddAppRule(unsaved_rule)))
        .unwrap();
    assert!(panel.editor.as_ref().unwrap().as_ref().unwrap().unsaved_from.is_some());

    // Launch a procedure with the unsaved preferences and bind its live policy slot.
    let options = panel
        .procedure_privacy_at(
            crate::preferences::PrivacyOptions {
                launcher_masks: Some(Arc::clone(&masks)),
                ..crate::preferences::PrivacyOptions::default()
            },
            Some(&path),
        )
        .unwrap();
    let live_handle = options.policy_handle().unwrap();
    let session = Arc::new(LauncherPolicy {
        provider: Arc::new(opendyv_platform::PrivacyMaskProvider::new(live_handle.clone())),
        window_source: None,
        fps: 4,
        max_width: 1280,
        video_enabled: true,
        cli_lens_locked: false,
        is_ghost: false,
        window_refresh: None,
        display: DisplayInfo {
            id: 1,
            name: "Test".into(),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
            scale_factor: 1.0,
            is_primary: true,
        },
    });
    let slot: LauncherSlot = Arc::new(OnceLock::from(Arc::clone(&session)));
    panel.bind(Some(Arc::clone(&slot)));
    assert!(panel.editor.is_none());
    assert_eq!(panel.drafts.len(), 1);

    // Reopening Preferences against the live procedure restores the unsaved draft instead of erroring.
    let mut editor = Editor::load_with_drafts(path.clone(), &cli, Some(&session), false, &masks, &mut panel.drafts)
        .expect("live Preferences must reopen when unsaved edits were carried into the procedure");
    assert!(panel.drafts.is_empty(), "restored draft should move back into the active editor");
    assert!(editor.unsaved_from.is_some());

    // Live session edits during the procedure immediately update the running procedure's handle.
    let live_rule = AppRule {
        enabled: true,
        id: "live-deny-chat".into(),
        label: "LiveChat".into(),
        mode: RuleMode::Deny,
        matcher: AppMatch { app_id: Some("org.example.LiveChat".into()), ..AppMatch::default() },
        scope: RuleScope::Session,
    };
    editor.apply(&cli, ProfileEdit::Session(PolicyEdit::AddAppRule(live_rule))).unwrap();
    let live_ids: Vec<String> = live_handle.load().policy().app_rules.iter().map(|r| r.id.clone()).collect();
    assert!(live_ids.contains(&"unsaved-deny-vault".into()));
    assert!(live_ids.contains(&"live-deny-chat".into()));

    // Unbinding at procedure end preserves the unsaved draft for retry, and an external disk edit
    // still refuses both reopening Preferences and launching another procedure with the stale draft.
    panel.editor = Some(Ok(editor));
    panel.bind(None);
    assert_eq!(panel.drafts.len(), 1);
    std::fs::remove_dir(&lock).unwrap();
    // Stale draft with a different preferences path must fail closed.
    let other_path = dir.path().join("other").join("preferences.json");
    let err = panel.procedure_privacy_at(crate::preferences::PrivacyOptions::default(), Some(&other_path)).unwrap_err();
    assert!(err.to_string().contains("Saved profile changed outside the launcher"), "{err}");
    // Another process adds a deny rule to preferences.json; launching another procedure must fail closed.
    let mut external = baseline;
    external.profiles.entry(PrivacyProfile::Default).or_default().app_rules.push(AppRule {
        enabled: true,
        id: "external-deny-bank".into(),
        label: "Bank".into(),
        mode: RuleMode::Deny,
        matcher: AppMatch { app_id: Some("org.example.Bank".into()), ..AppMatch::default() },
        scope: RuleScope::Persistent,
    });
    external.save(&path).unwrap();
    let err = panel.procedure_privacy_at(crate::preferences::PrivacyOptions::default(), Some(&path)).unwrap_err();
    assert!(err.to_string().contains("Saved profile changed outside the launcher"), "{err}");
    let err = Editor::load_with_drafts(path, &cli, Some(&session), false, &masks, &mut panel.drafts)
        .err()
        .expect("external disk edit must still fail to load");
    assert!(err.to_string().contains("Saved profile changed outside the launcher"), "{err}");
}

#[test]
fn procedure_privacy_excludes_renamed_cli_rules_and_regions() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cfg").join("preferences.json");
    let mut saved = Preferences::default();
    let default_policy = saved.profiles.entry(PrivacyProfile::Default).or_default();
    default_policy.app_rules.push(AppRule {
        enabled: true,
        id: "cli-deny-title-1".into(),
        label: "SavedTitle".into(),
        mode: RuleMode::Deny,
        matcher: AppMatch { title_glob: Some("*Saved*".into()), ..AppMatch::default() },
        scope: RuleScope::Persistent,
    });
    default_policy.regions.push(RegionMask {
        id: "cli-exclude-1".into(),
        label: "SavedRegion".into(),
        kind: RegionKind::Exclude,
        display: None,
        rect: NormalizedRect::new(0.0, 0.0, 0.25, 0.25).unwrap(),
        enabled: true,
        scope: RuleScope::Persistent,
    });
    saved.save(&path).unwrap();

    // CLI adds rules/regions whose generated IDs collide with the saved IDs above and get renamed
    // by `Preferences::policy_handle` (`cli-deny-title-1-2`, `cli-exclude-1-2`).
    let cli = CliPrivacy {
        restrictions: vec![
            PolicyEdit::AddAppRule(AppRule {
                enabled: true,
                id: "cli-deny-title-1".into(),
                label: "CliTitle".into(),
                mode: RuleMode::Deny,
                matcher: AppMatch { title_glob: Some("*Secret*".into()), ..AppMatch::default() },
                scope: RuleScope::Session,
            }),
            PolicyEdit::AddRegion(RegionMask {
                id: "cli-exclude-1".into(),
                label: "CliRegion".into(),
                kind: RegionKind::Exclude,
                display: None,
                rect: NormalizedRect::new(0.5, 0.0, 0.5, 0.5).unwrap(),
                enabled: true,
                scope: RuleScope::Session,
            }),
        ],
        ..CliPrivacy::default()
    };
    let masks = Arc::new(LauncherMasks::default());
    let panel = Panel::loaded(path.clone(), &cli, None, Arc::clone(&masks));

    let base = crate::preferences::PrivacyOptions {
        cli,
        launcher_masks: Some(masks),
        preferences: Some(saved),
        ..crate::preferences::PrivacyOptions::default()
    };
    let effective = panel.procedure_privacy_at(base, Some(&path)).unwrap();
    assert!(
        effective.session_edits.is_empty(),
        "renamed CLI rules/regions must not be duplicated into session_edits: {:?}",
        effective.session_edits
    );
    crate::runner::SessionPrivacy::validate_options(&effective)
        .expect("validating GUI procedure options with colliding CLI IDs must succeed");
}

#[test]
fn reopening_disconnected_preferences_preserves_or_rejects_pending_draft() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cfg").join("preferences.json");
    let baseline = Preferences::default();
    baseline.save(&path).unwrap();
    let cli = CliPrivacy::default();
    let masks = Arc::new(LauncherMasks::default());
    let mut panel = Panel::loaded(path.clone(), &cli, None, Arc::clone(&masks));

    // Create a failed persistent save and move it into `panel.drafts` via `bind(None)`.
    let lock = path.with_file_name("preferences.lock");
    let _ = std::fs::remove_file(&lock);
    std::fs::create_dir(&lock).unwrap();
    let unsaved_rule = AppRule {
        enabled: true,
        id: "unsaved-deny-notes".into(),
        label: "UnsavedNotes".into(),
        mode: RuleMode::Deny,
        matcher: AppMatch { app_id: Some("org.example.UnsavedNotes".into()), ..AppMatch::default() },
        scope: RuleScope::Persistent,
    };
    panel
        .editor
        .as_mut()
        .unwrap()
        .as_mut()
        .unwrap()
        .apply(&cli, ProfileEdit::Policy(PolicyEdit::AddAppRule(unsaved_rule)))
        .unwrap();
    panel.bind(None);
    assert!(panel.editor.is_none());
    assert_eq!(panel.drafts.len(), 1);

    // Case 1: Reopening disconnected Preferences while disk still matches the draft's baseline
    // restores the draft into the editor so the next procedure keeps the unsaved deny rule.
    let editor = Editor::load_with_drafts(path.clone(), &cli, None, false, &masks, &mut panel.drafts).unwrap();
    assert!(panel.drafts.is_empty());
    assert!(editor.unsaved_from.is_some());
    panel.editor = Some(Ok(editor));
    let effective = panel
        .procedure_privacy_at(
            crate::preferences::PrivacyOptions {
                launcher_masks: Some(Arc::clone(&masks)),
                ..crate::preferences::PrivacyOptions::default()
            },
            Some(&path),
        )
        .unwrap();
    let ids: Vec<String> =
        effective.policy_handle().unwrap().load().policy().app_rules.iter().map(|r| r.id.clone()).collect();
    assert!(ids.contains(&"unsaved-deny-notes".into()), "missing restored unsaved rule: {ids:?}");

    // Case 2: Move draft back to `panel.drafts`, modify disk externally, then reopen disconnected
    // Preferences. Because disk diverged, the pending draft stays queued alongside the disk editor
    // and launching a procedure must fail closed instead of silently bypassing the pending draft.
    panel.bind(None);
    assert_eq!(panel.drafts.len(), 1);
    std::fs::remove_dir(&lock).unwrap();
    let mut external = baseline;
    external.profiles.entry(PrivacyProfile::Default).or_default().shields.mask_self = true;
    external.save(&path).unwrap();
    let editor = Editor::load_with_drafts(path.clone(), &cli, None, false, &masks, &mut panel.drafts).unwrap();
    assert!(editor.unsaved_from.is_none());
    assert_eq!(panel.drafts.len(), 1, "conflicting draft must stay queued");
    panel.editor = Some(Ok(editor));
    let err = panel.procedure_privacy_at(crate::preferences::PrivacyOptions::default(), Some(&path)).unwrap_err();
    assert!(err.to_string().contains("Unsaved privacy preferences conflict"), "{err}");
}

#[test]
fn failed_disconnected_reopen_retains_pending_draft() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cfg").join("preferences.json");
    let baseline = Preferences::default();
    baseline.save(&path).unwrap();
    let cli = CliPrivacy::default();
    let masks = Arc::new(LauncherMasks::default());
    let mut panel = Panel::loaded(path.clone(), &cli, None, Arc::clone(&masks));

    // Create a failed persistent save and queue it in `panel.drafts` via `bind(None)`.
    let lock = path.with_file_name("preferences.lock");
    let _ = std::fs::remove_file(&lock);
    std::fs::create_dir(&lock).unwrap();
    let unsaved_rule = AppRule {
        enabled: true,
        id: "unsaved-retain-deny".into(),
        label: "RetainVault".into(),
        mode: RuleMode::Deny,
        matcher: AppMatch { app_id: Some("org.example.RetainVault".into()), ..AppMatch::default() },
        scope: RuleScope::Persistent,
    };
    panel
        .editor
        .as_mut()
        .unwrap()
        .as_mut()
        .unwrap()
        .apply(&cli, ProfileEdit::Policy(PolicyEdit::AddAppRule(unsaved_rule)))
        .unwrap();
    panel.bind(None);
    assert!(panel.editor.is_none());
    assert_eq!(panel.drafts.len(), 1);

    // Reopen disconnected Preferences with a CLI flag that fails `policy_handle(cli)?`
    // (unknown profile). The draft must stay queued rather than being lost before the error.
    let bad_cli = CliPrivacy { profile: Some(named("NoSuchProfile")), ..CliPrivacy::default() };
    let err = Editor::load_with_drafts(path.clone(), &bad_cli, None, false, &masks, &mut panel.drafts).err();
    assert!(err.is_some(), "unknown CLI profile must fail Editor::load_with_drafts");
    assert_eq!(panel.drafts.len(), 1, "failed reconstruction must retain the pending draft");

    // Launching a procedure still enforces the retained unsaved draft instead of falling back to disk.
    let effective = panel
        .procedure_privacy_at(
            crate::preferences::PrivacyOptions {
                launcher_masks: Some(Arc::clone(&masks)),
                ..crate::preferences::PrivacyOptions::default()
            },
            Some(&path),
        )
        .unwrap();
    let ids: Vec<String> =
        effective.policy_handle().unwrap().load().policy().app_rules.iter().map(|r| r.id.clone()).collect();
    assert!(ids.contains(&"unsaved-retain-deny".into()), "retained draft must still protect procedure: {ids:?}");
}

mod pending {
    use super::*;
    use opendyv_platform::{
        PrivacyMaskProvider, WindowId, WindowInfo, WindowQuery, WindowSnapshotPublisher, WindowTrackingCapability,
    };
    use std::time::Instant;

    struct Chip {
        _dir: tempfile::TempDir,
        path: PathBuf,
        ctx: egui::Context,
        panel: Panel,
        cli: CliPrivacy,
        session: Arc<LauncherPolicy>,
        windows: WindowSnapshotPublisher,
        curtain: bool,
    }

    fn window(pid: u32) -> WindowInfo {
        WindowInfo {
            id: WindowId(42),
            pid: Some(pid),
            app_id: Some("org.example.Notebook".into()),
            title: Some("Private notebook".into()),
            is_visible: true,
            ..Default::default()
        }
    }

    impl Chip {
        async fn new() -> Self {
            let Launcher { _dir, ctx, mut editor, cli, runner } = Launcher::new(CliPrivacy::default()).await;
            editor.apply(&cli, ProfileEdit::Policy(PolicyEdit::SetShield(Shield::MaskUnknownWindows, true))).unwrap();
            ctx.global_style_mut(|style| style.animation_time = 0.0);
            let windows = WindowSnapshotPublisher::new();
            let session = Arc::new(LauncherPolicy {
                provider: Arc::new(PrivacyMaskProvider::new(runner).with_windows(windows.clone())),
                window_source: None,
                fps: 1,
                max_width: 1280,
                video_enabled: true,
                cli_lens_locked: false,
                is_ghost: false,
                window_refresh: None,
                display: DisplayInfo {
                    id: 1,
                    name: "Test".into(),
                    x: 0,
                    y: 0,
                    width: 320,
                    height: 200,
                    scale_factor: 1.,
                    is_primary: true,
                },
            });
            let path = editor.path.clone();
            let panel = Panel {
                live: Some(Arc::new(OnceLock::from(session.clone()))),
                editor: Some(Ok(editor)),
                ..Default::default()
            };
            let chip = Self { _dir, path, ctx, panel, cli, session, windows, curtain: false };
            chip.show(vec![window(1)]);
            chip
        }

        fn show(&self, windows: Vec<WindowInfo>) {
            self.windows.publish_query(WindowQuery {
                windows,
                capability: WindowTrackingCapability::Full,
                taken_at: Instant::now(),
                popups_known: true,
                focus_known: true,
                shown_workspaces: vec![],
            });
        }

        fn frame(&mut self, events: Vec<Event>) -> Vec<(String, Pos2)> {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(500., 320.))),
                events,
                ..Default::default()
            };
            let mut out = self.ctx.run_ui(input, |ui| self.panel.badge(ui, &self.cli, true, self.curtain));
            out.textures_delta.clear();
            out.shapes
                .into_iter()
                .filter_map(|shape| {
                    let egui::Shape::Text(t) = shape.shape else { return None };
                    Some((t.galley.text().to_string(), t.visual_bounding_rect().center()))
                })
                .collect()
        }

        fn position(&mut self, label: &str) -> Pos2 {
            self.frame(vec![]);
            let labels = self.frame(vec![]);
            labels.iter().find(|(s, _)| s == label).unwrap_or_else(|| panic!("missing {label} in {labels:?}")).1
        }

        fn pointer(&mut self, pos: Pos2, pressed: bool) {
            self.frame(vec![
                Event::PointerMoved(pos),
                Event::PointerButton { pos, button: egui::PointerButton::Primary, pressed, modifiers: Modifiers::NONE },
            ]);
        }

        fn click(&mut self, label: &str) {
            let pos = self.position(label);
            self.pointer(pos, true);
            self.pointer(pos, false);
        }

        fn disk(&self) -> PrivacyPolicy {
            let saved = Preferences::load(&self.path).unwrap().unwrap();
            saved.profile(&saved.active_profile).unwrap()
        }
    }

    #[tokio::test]
    async fn badge_counts_enabled_rules_and_regions_without_names_and_resets_on_disconnect() {
        let mut chip = Chip::new().await;
        let handle = chip.session.provider.policy().clone();
        for (id, mode, enabled) in
            [("Secret", RuleMode::Deny, true), ("Unused", RuleMode::Deny, false), ("Trusted", RuleMode::Allow, true)]
        {
            let rule = AppRule {
                id: id.into(),
                label: "Sensitive".into(),
                mode,
                enabled,
                scope: RuleScope::Session,
                matcher: AppMatch { title_glob: Some("*Bank*".into()), ..Default::default() },
            };
            handle.update(PolicyEdit::AddAppRule(rule), PolicyOrigin::Session).unwrap();
        }
        for (id, kind, enabled) in [
            ("one", RegionKind::Exclude, true),
            ("two", RegionKind::Exclude, false),
            ("three", RegionKind::Spotlight, true),
        ] {
            let region = RegionMask { id: id.into(), enabled, ..zone(kind, RuleScope::Session) };
            handle.update(PolicyEdit::AddRegion(region), PolicyOrigin::Session).unwrap();
        }
        chip.position("Privacy: denylist · Apps 1 deny / 1 allow · Zones 1 · Spotlights 1");
        chip.session.provider.policy().update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
        chip.position("Privacy: CURTAIN ON · denylist · Apps 1 deny / 1 allow · Zones 1 · Spotlights 1");
        chip.position("1 pending");
        handle.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();
        chip.session.provider.reveal(RevealTarget::Region("one".into()), RevealFor::Seconds60).unwrap();
        chip.position("1 revealed");
        handle.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
        assert!(chip.frame(vec![]).iter().all(|(s, _)| !s.ends_with("revealed")), "the curtain ends it");
        assert!(chip.frame(vec![]).iter().all(|(s, _)| {
            !["Notebook", "notebook", "Bank", "Corner", "Secret", "Sensitive", "Trusted"]
                .iter()
                .any(|name| s.contains(name))
        }));
        chip.panel.bind(None);
        assert!(chip.frame(vec![]).iter().all(|(s, _)| !s.contains("CURTAIN") && !s.contains("pending")));
        chip.curtain = true;
        let labels = chip.frame(vec![]);
        assert!(labels.iter().any(|(s, _)| s.starts_with("Privacy: CURTAIN ON · ")), "{labels:?}");
    }

    #[tokio::test]
    async fn reveal_once_only_accepts_this_instance_in_this_session() {
        let mut chip = Chip::new().await;
        let before = chip.disk();
        chip.click("1 pending");
        chip.click("Reveal once (this session)");
        let provider = &chip.session.provider;
        assert!(provider.pending_windows(&chip.session.display, 1).is_empty());
        assert_eq!(chip.disk(), before);
        chip.show(vec![window(1), WindowInfo { id: WindowId(43), z_index: 1, ..window(1) }]);
        assert_eq!(provider.pending_windows(&chip.session.display, 1)[0].id(), WindowId(43));
        let next = PrivacyMaskProvider::new(provider.policy().clone()).with_windows(chip.windows.clone());
        assert_eq!(next.pending_windows(&chip.session.display, 1).len(), 2);
        chip.show(vec![]);
        chip.show(vec![window(1)]);
        chip.position("1 pending");
    }

    #[tokio::test]
    async fn always_choices_apply_to_the_live_profile_and_retry_disk_failure() {
        for (label, mode) in [("Always allow", RuleMode::Allow), ("Always block", RuleMode::Deny)] {
            let mut chip = Chip::new().await;
            let before = chip.disk();
            let lock = chip.path.with_file_name("preferences.lock");
            std::fs::remove_file(&lock).unwrap();
            std::fs::create_dir(&lock).unwrap();
            chip.click("1 pending");
            chip.click(label);
            let state = chip.session.provider.policy().load();
            let rule = &state.persistent_policy().app_rules[0];
            assert_eq!(rule.mode, mode);
            assert_eq!(rule.matcher.app_id, window(1).app_id);
            assert_eq!(rule.matcher.title_glob, None);
            assert!(chip.session.provider.pending_windows(&chip.session.display, 1).is_empty());
            assert!(chip.session.provider.window_scope().known_windows.is_empty());
            assert_eq!(chip.disk(), before);
            std::fs::remove_dir(lock).unwrap();
            chip.click("Retry save");
            assert_eq!(&chip.disk(), state.persistent_policy());
        }
    }

    #[tokio::test]
    async fn locked_allowlist_permits_only_blocking() {
        let mut chip = Chip::new().await;
        chip.session
            .provider
            .policy()
            .update(PolicyEdit::SetAppPolicyMode(AppPolicyMode::Allowlist), PolicyOrigin::Cli)
            .unwrap();
        let before = chip.disk();
        chip.click("1 pending");
        chip.position(LOCK);
        chip.click("Always allow");
        chip.click("Reveal once (this session)");
        assert_eq!(chip.disk(), before);
        assert!(chip.session.provider.window_scope().known_windows.is_empty());
        chip.click("Always block");
        assert_eq!(chip.disk().app_rules[0].mode, RuleMode::Deny);
    }

    #[tokio::test]
    async fn failed_block_can_be_saved_after_disconnect_without_retaining_session_state() {
        let mut chip = Chip::new().await;
        let lock = chip.path.with_file_name("preferences.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        chip.click("1 pending");
        chip.click("Always block");
        chip.panel.bind(None);
        assert!(chip.panel.editor.is_none());
        chip.click("Retry save");
        assert!(chip.disk().app_rules.is_empty());
        std::fs::remove_dir(lock).unwrap();
        chip.click("Retry save");
        assert_eq!(chip.disk().app_rules[0].mode, RuleMode::Deny);
        chip.position("Privacy: denylist · Apps 1 deny / 0 allow · Zones 0 · Spotlights 0");
        assert!(chip.panel.drafts.is_empty());
    }

    #[tokio::test]
    async fn stale_save_cannot_erase_a_previous_retry() {
        let mut chip = Chip::new().await;
        let lock = chip.path.with_file_name("preferences.lock");
        std::fs::remove_file(&lock).unwrap();
        std::fs::create_dir(&lock).unwrap();
        let editor = chip.panel.editor.as_mut().unwrap().as_mut().unwrap();
        editor.apply(&chip.cli, ProfileEdit::Policy(PolicyEdit::SetShield(Shield::MaskSelf, true))).unwrap();
        let stale = chip.session.provider.pending_windows(&chip.session.display, 1).pop().unwrap();
        chip.show(vec![]);
        std::fs::remove_dir(lock).unwrap();
        let editor = chip.panel.editor.as_mut().unwrap().as_mut().unwrap();
        editor.apply(&chip.cli, ProfileEdit::Pending(chip.session.clone(), Box::new(stale), RuleMode::Allow)).unwrap();
        chip.click("Retry save");
        assert!(chip.disk().shields.mask_self);
        assert!(chip.disk().app_rules.is_empty());
    }

    #[tokio::test]
    async fn a_replacement_between_press_and_release_cannot_receive_a_choice() {
        let mut chip = Chip::new().await;
        let before = chip.disk();
        chip.click("1 pending");
        let pos = chip.position("Always allow");
        chip.pointer(pos, true);
        chip.show(vec![window(2)]);
        chip.pointer(pos, false);
        assert_eq!(chip.disk(), before);
        chip.position("1 pending");
    }

    #[tokio::test]
    async fn profile_lens_saves_clears_and_respects_cli_lock_in_preferences_and_badge() {
        use opendyv_platform::{LensAppField, LensSource, ProfileLens, WindowRect};

        let mut chip = Chip::new().await;
        let mut target = window(2);
        target.id = WindowId(77);
        target.app_id = Some("org.example.SecretGuiApp".into());
        target.bounds = WindowRect::new(10, 10, 200, 140);
        chip.show(vec![target]);
        let saved_lens = ProfileLens::App {
            field: Some(LensAppField::AppId),
            value: "org.example.SecretGuiApp".into(),
            children: true,
        };
        {
            let editor = chip.panel.editor.as_mut().unwrap().as_mut().unwrap();
            editor.session = Some(Arc::clone(&chip.session));
            editor.apply(&chip.cli, ProfileEdit::Policy(PolicyEdit::SetLens(Some(saved_lens.clone())))).unwrap();
        }
        assert_eq!(chip.disk().lens, Some(saved_lens.clone()));
        assert_eq!(chip.session.provider.lens().load().and_then(|l| l.source()), Some(LensSource::Profile));
        chip.position("Privacy: denylist · Apps 0 deny / 0 allow · Zones 0 · Spotlights 0 · Lens app");

        // Clearing removes the saved lens, clears the live profile lens, and restores the plain badge.
        {
            let editor = chip.panel.editor.as_mut().unwrap().as_mut().unwrap();
            editor.apply(&chip.cli, ProfileEdit::Policy(PolicyEdit::SetLens(None))).unwrap();
        }
        assert_eq!(chip.disk().lens, None);
        assert!(chip.session.provider.lens().load().is_none());
        chip.position("Privacy: denylist · Apps 0 deny / 0 allow · Zones 0 · Spotlights 0");

        // Save the lens back, then verify a CLI lens lock prevents modifying it and leaves disk intact.
        {
            let editor = chip.panel.editor.as_mut().unwrap().as_mut().unwrap();
            editor.apply(&chip.cli, ProfileEdit::Policy(PolicyEdit::SetLens(Some(saved_lens.clone())))).unwrap();
        }
        let cli_lens = crate::privacy_args::LensChoice {
            request: crate::privacy_args::LensRequest::Workspace("2".into()),
            children: false,
        };
        let mut locked_editor = Editor::load_with_drafts_and_lens(
            chip.path.clone(),
            &chip.cli,
            Some(&cli_lens),
            None,
            false,
            &chip.panel.masks,
            &mut Vec::new(),
        )
        .unwrap();
        assert!(locked_editor.handle.load().is_locked(&PolicyLock::Lens));
        assert!(locked_editor.apply(&chip.cli, ProfileEdit::Policy(PolicyEdit::SetLens(None))).is_err());
        assert_eq!(chip.disk().lens, Some(saved_lens));
    }

    #[tokio::test]
    async fn live_profile_switch_synchronizes_lens_slot_and_crops_emitted_frames() {
        use opendyv_platform::{
            H264ScreenCapturer, LensAppField, LensSource, PrivacyMaskProvider, ProfileLens, WindowId, WindowInfo,
            WindowQuery, WindowRect, WindowSnapshotPublisher, WindowSource, WindowTrackingCapability,
        };

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config/preferences.json");
        let disp = DisplayInfo {
            id: 1,
            name: "TEST-1".into(),
            x: 0,
            y: 0,
            width: 640,
            height: 400,
            scale_factor: 1.0,
            is_primary: true,
        };
        let editor_win = WindowInfo {
            id: WindowId(7),
            app_id: Some("org.example.Editor".into()),
            bounds: WindowRect::new(40, 20, 280, 200),
            z_index: 1,
            is_visible: true,
            is_focused: true,
            ..WindowInfo::default()
        };
        let mut prefs = Preferences::default();
        prefs.profiles.insert(PrivacyProfile::Default, PrivacyPolicy::default());
        prefs.profiles.insert(
            named("EditorOnly"),
            PrivacyPolicy {
                lens: Some(ProfileLens::App {
                    field: Some(LensAppField::AppId),
                    value: "org.example.Editor".into(),
                    children: false,
                }),
                ..PrivacyPolicy::default()
            },
        );
        prefs
            .profiles
            .insert(named("PortalOnly"), PrivacyPolicy { lens: Some(ProfileLens::Portal), ..PrivacyPolicy::default() });
        prefs.save(&path).unwrap();

        let windows = WindowSnapshotPublisher::new();
        windows.publish_query(WindowQuery {
            taken_at: std::time::Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: vec![editor_win.clone()],
            shown_workspaces: Vec::new(),
            focus_known: true,
            popups_known: true,
        });
        let cli = CliPrivacy::default();
        let handle = prefs.policy_handle(&cli).unwrap();
        let provider = Arc::new(PrivacyMaskProvider::new(handle).with_windows(windows.clone()));
        let slot = Arc::clone(provider.lens());

        let frames = vec![[0x20, 0xCC, 0x40, 0xFF].repeat((disp.width * disp.height) as usize); 8];
        let mut capturer = H264ScreenCapturer::from_rgba_frames(disp.clone(), frames, disp.width, 4).unwrap();
        capturer.set_privacy(Arc::clone(&provider));
        capturer.set_lens(Arc::clone(&slot));

        let session = Arc::new(LauncherPolicy {
            provider: Arc::clone(&provider),
            display: disp.clone(),
            fps: 4,
            max_width: disp.width,
            video_enabled: true,
            cli_lens_locked: false,
            is_ghost: false,
            window_source: Some(WindowSource::X11),
            window_refresh: None,
        });
        let mut editor = Editor::load(path.clone(), &cli, Some(&session), false, &Arc::default()).unwrap();

        // 1. Initial lensless profile streams full display.
        let before = capturer.capture_and_encode().unwrap();
        assert_eq!((before.width, before.height), (640, 400));
        assert!(slot.load().is_none());

        // 2. Live switch to `EditorOnly` installs the profile lens, raises protect_epoch, and crops the next frame.
        let epoch_before = provider.health().protect_epoch();
        editor.apply(&cli, ProfileEdit::Switch(named("EditorOnly"))).unwrap();
        assert!(provider.health().protect_epoch() > epoch_before);
        let active = slot.load().expect("live switch must install the profile lens");
        assert_eq!(active.source(), Some(LensSource::Profile));
        let expected_enc =
            H264ScreenCapturer::lens_encoded_dimensions(editor_win.bounds, &disp, disp.width, 4).unwrap();
        let cropped = capturer.capture_and_encode().unwrap();
        assert!(cropped.is_keyframe, "post-switch lens frame must be an IDR");
        assert_eq!((cropped.width, cropped.height), (expected_enc.width, expected_enc.height));
        assert!(cropped.protect_epoch > epoch_before);

        // 3. Live switch to `PortalOnly` is refused and preserves `EditorOnly` and its active lens.
        let err = editor.apply(&cli, ProfileEdit::Switch(named("PortalOnly"))).unwrap_err();
        assert!(err.to_string().contains("Disconnect before switching to a profile with a Portal App Lens"), "{err}");
        assert_eq!(editor.handle.load().active_profile(), named("EditorOnly"));
        assert!(slot.load().is_some());

        // 4. Reverse switch back to `Default` clears the profile lens, raises protect_epoch, and restores full display.
        let epoch_before_clear = provider.health().protect_epoch();
        editor.apply(&cli, ProfileEdit::Switch(PrivacyProfile::Default)).unwrap();
        assert!(provider.health().protect_epoch() > epoch_before_clear);
        assert!(slot.load().is_none(), "clearing back to a lensless profile must clear the profile lens");
        let full = capturer.capture_and_encode().unwrap();
        assert!(full.is_keyframe);
        assert_eq!((full.width, full.height), (640, 400));

        // 5. Live switch to a desktop-lens profile without window tracking fails closed and leaves Default active.
        let untracked_provider = Arc::new(PrivacyMaskProvider::new(prefs.policy_handle(&cli).unwrap()));
        let untracked_session = Arc::new(LauncherPolicy {
            provider: Arc::clone(&untracked_provider),
            display: disp,
            fps: 4,
            max_width: 640,
            video_enabled: true,
            cli_lens_locked: false,
            is_ghost: false,
            window_source: None,
            window_refresh: None,
        });
        let mut untracked_editor = Editor::load(path, &cli, Some(&untracked_session), false, &Arc::default()).unwrap();
        let err = untracked_editor.apply(&cli, ProfileEdit::Switch(named("EditorOnly"))).unwrap_err();
        assert!(err.to_string().contains("needs to know where windows are"), "{err}");
        assert_eq!(untracked_editor.handle.load().active_profile(), PrivacyProfile::Default);
        assert!(untracked_provider.lens().load().is_none());
        assert!(!untracked_provider.lens().in_transition());
    }

    #[tokio::test]
    async fn live_profile_switch_curtains_mid_transition_and_rolls_back_on_refusal() {
        use opendyv_platform::{
            DesktopCommandExecutor, ExecutorConfig, H264ScreenCapturer, InputPrivacy, LensAppField, LensScope,
            LensSource, LensTarget, OverlayState, PrivacyMaskProvider, ProfileLens, WindowId, WindowInfo, WindowQuery,
            WindowRect, WindowSnapshotPublisher, WindowSource, WindowTrackingCapability,
        };
        use opendyv_protocol::parse_dsl_line;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config/preferences.json");
        let disp = DisplayInfo {
            id: 1,
            name: "TEST-1".into(),
            x: 0,
            y: 0,
            width: 640,
            height: 400,
            scale_factor: 1.0,
            is_primary: true,
        };
        let app_b = WindowInfo {
            id: WindowId(11),
            app_id: Some("org.example.AppB".into()),
            bounds: WindowRect::new(40, 20, 280, 200),
            z_index: 1,
            is_visible: true,
            is_focused: true,
            ..WindowInfo::default()
        };
        let app_b_policy = PrivacyPolicy {
            lens: Some(ProfileLens::App {
                field: Some(LensAppField::AppId),
                value: "org.example.AppB".into(),
                children: false,
            }),
            regions: vec![RegionMask {
                id: "mask-b".into(),
                label: "Secret pane in B".into(),
                display: Some("TEST-1".into()),
                rect: NormalizedRect::new(0.1, 0.1, 0.2, 0.2).unwrap(),
                kind: RegionKind::Exclude,
                scope: RuleScope::Persistent,
                enabled: true,
            }],
            ..PrivacyPolicy::default()
        };
        let mut prefs = Preferences::default();
        prefs.profiles.insert(PrivacyProfile::Default, PrivacyPolicy::default());
        prefs.profiles.insert(named("AppB"), app_b_policy.clone());
        prefs.save(&path).unwrap();

        let cli = CliPrivacy::default();
        let handle = prefs.policy_handle(&cli).unwrap();
        let windows = WindowSnapshotPublisher::new();
        windows.publish_query(WindowQuery {
            taken_at: std::time::Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: vec![app_b.clone()],
            focus_known: true,
            popups_known: true,
            shown_workspaces: vec![],
        });
        let provider = Arc::new(PrivacyMaskProvider::new(handle.clone()).with_windows(windows.clone()));
        let slot = Arc::clone(provider.lens());
        let frames = vec![[0x20, 0x90, 0x40, 0xff].repeat((disp.width * disp.height) as usize); 8];
        let mut capturer = H264ScreenCapturer::from_rgba_frames(disp.clone(), frames, disp.width, 4).unwrap();
        capturer.set_privacy(Arc::clone(&provider));
        capturer.set_lens(Arc::clone(&slot));

        let stop_windows = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let bg_stop = Arc::clone(&stop_windows);
        let bg_windows = windows.clone();
        let bg_app = app_b.clone();
        let publisher_thread = std::thread::spawn(move || {
            while !bg_stop.load(std::sync::atomic::Ordering::Relaxed) {
                bg_windows.publish_query(WindowQuery {
                    taken_at: std::time::Instant::now(),
                    capability: WindowTrackingCapability::Full,
                    windows: vec![bg_app.clone()],
                    focus_known: true,
                    popups_known: true,
                    shown_workspaces: vec![],
                });
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        });

        let input_privacy = InputPrivacy {
            provider: Arc::clone(&provider),
            max_snapshot_age: opendyv_platform::staleness_limit(4),
            settle: std::time::Duration::ZERO,
        };
        let exec = DesktopCommandExecutor::new(
            ExecutorConfig {
                display: disp.clone(),
                dry_run: true,
                ghost: None,
                force_backend: None,
                privacy: Some(input_privacy),
            },
            Arc::new(OverlayState::new()),
        )
        .unwrap();

        // 1. Mid-transition: lens for AppB is installed while Default (weaker, unmasked) policy is
        //    still live. The transition guard must curtain capture and block input until both agree.
        let _initial = capturer.capture_and_encode().unwrap();
        let expected_enc = H264ScreenCapturer::lens_encoded_dimensions(app_b.bounds, &disp, disp.width, 4).unwrap();
        let guard = slot.begin_transition();
        slot.switch_to_with_source(
            LensScope {
                target: LensTarget::App(AppMatch { app_id: Some("org.example.AppB".into()), ..Default::default() }),
                children: false,
            },
            app_b.bounds,
            expected_enc,
            Some(LensSource::Profile),
        )
        .unwrap();
        let mid_frame = capturer.capture_and_encode().unwrap();
        let mid_full_curtain = provider.health().frame_mask().is_some_and(|frame| frame.mask.is_full());
        let blocked = exec.execute("c1", &parse_dsl_line("click 100,100").unwrap()).await;

        // Publish AppB's policy and release the guard: next frame must be a cropped IDR with AppB's mask.
        handle.update(PolicyEdit::SwitchProfile(named("AppB"), Box::new(app_b_policy)), PolicyOrigin::Profile).unwrap();
        drop(guard);
        let post_frame = capturer.capture_and_encode().unwrap();
        let post_mask = provider.health().frame_mask();
        stop_windows.store(true, std::sync::atomic::Ordering::Relaxed);
        publisher_thread.join().unwrap();

        assert_eq!((mid_frame.width, mid_frame.height), (640, 400), "mid-transition must not emit AppB crop");
        assert!(mid_full_curtain, "mid-transition frame must be fully curtained while lens and policy disagree");
        assert_eq!(blocked.error.as_deref(), Some("blocked_by_privacy_policy:curtain_active"));
        assert!(post_frame.is_keyframe, "post-transition frame must be an IDR");
        assert_eq!((post_frame.width, post_frame.height), (expected_enc.width, expected_enc.height));
        let mask = post_mask.expect("AppB mask must apply after transition");
        assert!(!mask.mask.is_full() && !mask.mask.is_empty(), "AppB region mask must cover only its pane");

        // 2. Refused live switch (`ProfileEditError::Changed`) rolls back `LensSlot` while curtained
        //    and releases the transition guard cleanly.
        let session_handle = prefs.policy_handle(&cli).unwrap();
        let session_windows = WindowSnapshotPublisher::new();
        session_windows.publish_query(WindowQuery {
            taken_at: std::time::Instant::now(),
            capability: WindowTrackingCapability::Full,
            windows: vec![app_b],
            focus_known: true,
            popups_known: true,
            shown_workspaces: vec![],
        });
        let session_provider = Arc::new(PrivacyMaskProvider::new(session_handle).with_windows(session_windows));
        let session = Arc::new(LauncherPolicy {
            provider: Arc::clone(&session_provider),
            display: disp,
            fps: 4,
            max_width: 640,
            video_enabled: true,
            cli_lens_locked: false,
            is_ghost: false,
            window_source: Some(WindowSource::X11),
            window_refresh: None,
        });
        let mut editor = Editor::load(path.clone(), &cli, Some(&session), false, &Arc::default()).unwrap();
        // Mutate preferences.json externally so `edit_profiles` refuses with `ProfileEditError::Changed`.
        let mut external = prefs.clone();
        external.profiles.insert(named("External"), PrivacyPolicy::default());
        external.save(&path).unwrap();

        let err = editor.apply(&cli, ProfileEdit::Switch(named("AppB"))).unwrap_err();
        assert!(err.to_string().contains("changed"), "{err}");
        assert!(!session_provider.lens().in_transition(), "transition guard must release on refusal");
        assert!(session_provider.lens().load().is_none(), "refused live switch must roll back LensSlot");
        assert_eq!(editor.handle.load().active_profile(), PrivacyProfile::Default);
    }
}

#[test]
fn ghost_preferences_editor_never_probes_host_window_tracking() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config/preferences.json");
    Preferences::default().save(&path).unwrap();
    let cli = CliPrivacy::default();
    let masks = Arc::new(LauncherMasks::default());
    let editor = Editor::load(path, &cli, None, true, &masks).unwrap();
    assert!(editor.ghost);
    #[cfg(target_os = "linux")]
    let expected_source = Some(Some(opendyv_platform::WindowSource::Sway));
    #[cfg(not(target_os = "linux"))]
    let expected_source = Some(None);
    assert_eq!(
        editor.window_source.get().copied(),
        expected_source,
        "disconnected ghost editor uses static ghost WindowSource without probing host"
    );

    let ctx = egui::Context::default();
    let runner = editor.handle.clone();
    let mut app = Launcher { _dir: dir, ctx, editor, cli, runner };
    app.click("Applications");
    app.click("New rule");
    // Give any accidental background probe thread a moment; ghost mode must never spawn one.
    std::thread::sleep(std::time::Duration::from_millis(50));
    assert_eq!(
        app.editor.window_source.get().copied(),
        expected_source,
        "disconnected ghost editor must keep static ghost window source instead of probing host desktop"
    );
}
