use super::*;
use crate::preferences::PrivacyOptions;
use crate::runner::SessionPrivacy;
use egui::{Event, FullOutput, Modifiers, Pos2};
use opendyv_platform::{DisplayInfo, PolicyOrigin, PrivacyPolicy};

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
        let editor = Editor::load(path, &cli, Some(slot.get().unwrap())).unwrap();
        Self { _dir: dir, ctx: egui::Context::default(), editor, cli, runner }
    }

    fn frame(&mut self, events: Vec<Event>) -> FullOutput {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(Pos2::ZERO, egui::vec2(465., 840.))),
            events,
            ..Default::default()
        };
        let mut output = self.ctx.run_ui(input, |ui| self.editor.ui(ui, &self.cli));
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
    let mut editor = Editor::load(path.clone(), &cli, None).unwrap();
    let edit = |enabled| ProfileEdit::Policy(PolicyEdit::SetShield(Shield::MaskSelf, enabled));
    editor.apply(&cli, edit(true)).unwrap();
    let mut reopened = Editor::load(path.clone(), &cli, None).unwrap();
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
    let mut other = Editor::load(app.editor.path.clone(), &app.cli, None).unwrap();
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
