use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::fs;

use opendyv_platform::OverlayDrawable;
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;

use super::*;
use crate::procedure::Status;
use crate::procedure::tests::{author, bindings};

const SCOPE: &str = "orders/main/table";

fn display() -> DisplayInfo {
    DisplayInfo { id: 12, name: "main".into(), x: 0, y: 0, width: 800, height: 600, scale_factor: 1., is_primary: true }
}

const SOURCE: &str =
    "order_id,status,quantity,notes\r\n\"a,b\",open,1,\"line\n2\"\r\nb,closed,2,c\r\nc,open,3,d\r\nc,open,3,e";
const GOOD: &str = "order_id,quantity\nc,3\n\"a,b\",1\nc,3\n";

fn session(mode: Mode) -> (tempfile::TempDir, watch::Sender<bool>, Session) {
    let dir = tempfile::tempdir().unwrap();
    let mut values = bindings("fresh");
    for (name, data) in [("orders", SOURCE), ("output", GOOD)] {
        let path = dir.path().join(&values[name]);
        fs::write(&path, data).unwrap();
        values.insert(name.into(), path.to_str().unwrap().into());
    }
    let (stop, cancel) = watch::channel(false);
    let file = dir.path().join("procedure.json");
    author().save(&file).unwrap();
    let procedure = Procedure::open(&file).unwrap();
    (
        dir,
        stop,
        Session {
            procedure,
            mode,
            values,
            ui_port: Some(1),
            scope: SCOPE.into(),
            privacy: PrivacyOptions {
                preferences: Some(crate::preferences::Preferences::default()),
                ..PrivacyOptions::default()
            },
            cancel,
            overlay: Arc::default(),
            canvas: watch::channel((0, 0)).0,
        },
    )
}

fn control(role: &str, name: &str) -> Control {
    Control {
        role: role.into(),
        name: name.into(),
        x: 530,
        y: 345,
        width: 100,
        height: 20,
        focused: role == "textbox",
        owns_center: true,
    }
}

fn export() -> Control {
    control("button", "Export")
}
fn dialog() -> Control {
    control("dialog", "Export orders")
}

struct Screen(VecDeque<Vec<Control>>);

impl Observer for Screen {
    async fn snapshot(&mut self) -> Option<Snapshot> {
        Some(Snapshot {
            scope: SCOPE.into(),
            display: display(),
            coordinate_space: DisplayCoordinateSpace::Physical,
            controls: self.0.pop_front()?,
        })
    }
}

#[derive(Default)]
struct Driver {
    sent: RefCell<Vec<CommandBody>>,
    held: Cell<bool>,
    stop: Option<watch::Sender<bool>>,
    shutdown: Cell<bool>,
    export: Option<&'static str>,
}

impl Input for &Driver {
    fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
        static DISPLAY: std::sync::LazyLock<DisplayInfo> = std::sync::LazyLock::new(display);
        (&DISPLAY, DisplayCoordinateSpace::Physical)
    }

    async fn send(&self, command: CommandBody, _: &watch::Receiver<bool>) -> Result<()> {
        if command.kind != CommandKind::Release {
            if let (Some(data), Some(path)) = (self.export, &command.text) {
                fs::write(path, data)?;
            }
            self.sent.borrow_mut().push(command);
            if let Some(stop) = &self.stop {
                self.held.set(true);
                stop.send_replace(true);
                std::future::pending::<()>().await;
            }
        }
        Ok(())
    }

    async fn shutdown(&self) -> Result<()> {
        self.held.set(false);
        self.shutdown.set(true);
        Ok(())
    }
}

async fn forbidden(_: Arc<OverlayState>, _: bool, _: PrivacyOptions) -> Result<&'static Driver> {
    panic!("unexpected input backend initialization")
}

async fn no_consent() -> bool {
    panic!("unexpected control request")
}

#[tokio::test]
async fn verify_is_read_only_and_compares_exact_columns_and_row_multiplicities() {
    let (dir, _stop, mut session) = session(Mode::Verify);
    let output = session.values["output"].clone();
    let source = session.values["orders"].clone();
    let before = fs::metadata(&source).unwrap().modified().unwrap();
    for (data, status) in [
        (GOOD, "passed"),
        ("order_id,quantity\nc,3\n\"a,b\",1", "failed"),
        ("order_id,quantity\nc,3\nc,3\nc,3", "failed"),
        ("order_id,quantity,notes\nc,3,d\n\"a,b\",1,e\nc,3,f", "failed"),
        ("order_id,quantity\nc,3\nc,3\n\"a,b\",\"1", "failed"),
    ] {
        fs::write(&output, data).unwrap();
        let timestamp = fs::metadata(&output).unwrap().modified().unwrap();
        let mut lines = Vec::new();
        let result = session.execute(&mut None, |s| lines.push(s), no_consent(), forbidden).await;
        assert_eq!(result.is_ok(), status == "passed");
        assert_eq!(lines.len(), 1);
        assert!(lines[0].starts_with(&format!("Check 1 {status} - ")), "{lines:?}");
        assert_eq!(fs::read_to_string(&output).unwrap(), data);
        assert_eq!(fs::metadata(&output).unwrap().modified().unwrap(), timestamp);
    }
    assert_eq!(fs::read_to_string(&source).unwrap(), SOURCE);
    assert_eq!(fs::metadata(&source).unwrap().modified().unwrap(), before);
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 3);
}

#[tokio::test]
async fn missing_evidence_never_passes_or_prevents_reporting_other_checks() {
    for missing in ["orders", "output"] {
        let (_dir, _stop, mut session) = session(Mode::Verify);
        session.procedure.edit_checks().push(Check::FileExists { input: "output".into() });
        fs::remove_file(&session.values[missing]).unwrap();
        for _ in 0..2 {
            let mut lines = Vec::new();
            assert!(session.execute(&mut None, |s| lines.push(s), no_consent(), forbidden).await.is_err());
            assert!(lines[0].contains("unverifiable"));
            assert_eq!(lines[1].contains("passed"), missing == "orders");
            session.values.remove(missing);
        }
    }
}

#[tokio::test(start_paused = true)]
async fn teach_advances_on_shortcut_without_a_click_or_backend_and_validates_fresh_inputs() {
    for mode in [Mode::Teach, Mode::Validate { example: bindings("old"), example_session: None }] {
        let (dir, _stop, mut session) = session(mode);
        let overlay = session.overlay.clone();
        let output = session.values["output"].clone();
        fs::remove_file(&output).unwrap();
        let mut screen = Screen(
            [vec![export()], vec![], vec![], vec![dialog()], vec![control("textbox", "Filename")], vec![]].into(),
        );
        let mut lines = Vec::new();
        session
            .execute(
                &mut screen,
                |line| {
                    if line.starts_with("Target at") {
                        if overlay.status_label().unwrap().contains("Step 2") {
                            fs::write(&output, GOOD).unwrap();
                        }
                        assert!(matches!(overlay.snapshot().as_slice(), [OverlayDrawable::Rect { .. }]));
                    }
                    lines.push(line);
                },
                no_consent(),
                forbidden,
            )
            .await
            .unwrap();
        assert!(lines[0].contains("Open the export dialog"));
        assert!(lines[1].contains("530"));
        assert!(lines.iter().any(|l| l.contains("Step 2 passed")));
        assert!(overlay.snapshot().is_empty());
        assert!(overlay.status_label().is_none());
        if matches!(session.mode, Mode::Validate { .. }) {
            assert_eq!(session.procedure.status(), Status::Verified);
            let file = dir.path().join("verified.json");
            session.procedure.save(&file).unwrap();
            let text = fs::read_to_string(&file).unwrap();
            assert!(!text.contains("fresh-") && !text.contains("old-"));
            assert!(text.contains("\"verified\""));
            assert_eq!(Procedure::open(&file).unwrap().status(), Status::Draft);
        }
    }
}

#[tokio::test]
async fn dry_run_and_denied_or_cancelled_consent_never_open_a_backend() {
    let (_dir, stop, mut session) = session(Mode::DryRun);
    let lines = RefCell::new(Vec::new());
    session.execute(&mut None, |s| lines.borrow_mut().push(s), no_consent(), forbidden).await.unwrap();
    assert!(lines.borrow()[1].contains("Type input output"));
    assert!(!lines.borrow().join("").contains("fresh-"));
    session.mode = Mode::Run;
    for cancel in [false, true] {
        lines.borrow_mut().clear();
        let consent = async {
            assert_eq!(lines.borrow().len(), 3);
            stop.send_replace(cancel);
            cancel
        };
        assert!(session.execute(&mut None, |s| lines.borrow_mut().push(s), consent, forbidden).await.is_err());
    }
}

#[tokio::test]
async fn live_run_resolves_moved_target_checks_focus_and_verifies_afterwards() {
    for focused in [true, false] {
        let (_dir, _stop, mut session) = session(Mode::Run);
        let mut field = control("textbox", "Filename");
        field.focused = focused;
        let mut screen = Screen([vec![export()], vec![dialog()], vec![field]].into());
        fs::remove_file(&session.values["output"]).unwrap();
        let driver = Driver { export: Some(GOOD), ..Default::default() };
        let driver_ref = &driver;
        let result = session
            .execute(
                &mut screen,
                |_| {},
                async { true },
                |_, private_text, _| async move {
                    assert!(private_text);
                    Ok(driver_ref)
                },
            )
            .await;
        assert_eq!(result.is_ok(), focused);
        let sent = driver.sent.borrow();
        assert_eq!(sent[0].kind, CommandKind::Click);
        assert_eq!((sent[0].x, sent[0].y), (Some(580.), Some(355.)));
        if focused {
            assert_eq!(sent[1].text.as_ref(), Some(&session.values["output"]));
        } else {
            assert_eq!(sent.len(), 1);
        }
        assert!(driver.shutdown.get());
    }
}

#[tokio::test(start_paused = true)]
async fn run_stops_on_missing_or_ambiguous_target_post_state_drift_or_cancellation() {
    for (controls, count, cancel) in [
        (vec![], 0, false),
        (vec![export(), export()], 0, false),
        (vec![export()], 1, false),
        (vec![export()], 1, true),
    ] {
        let (_dir, stop, mut session) = session(Mode::Run);
        let driver = Driver { stop: cancel.then(|| stop.clone()), ..Default::default() };
        let mut screen = Screen([controls].into());
        let error =
            session.execute(&mut screen, |_| {}, async { true }, |_, _, _| async { Ok(&driver) }).await.unwrap_err();
        assert!(error.to_string().contains(if cancel { "cancelled" } else { "paused" }));
        assert_eq!(driver.sent.borrow().len(), count);
        assert!(!driver.held.get() && driver.shutdown.get());
    }
}

#[tokio::test]
async fn observer_rejects_out_of_display_and_malformed_geometry() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let mut port = Some(listener.local_addr().unwrap().port());
    let responses = async {
        for x in ["0", "800", "4294967295", "-1"] {
            let (mut stream, _) = listener.accept().await.unwrap();
            let json = format!(
                r#"{{"display":{},"scope":"{SCOPE}","coordinate_space":"physical","controls":[{{"role":"button","name":"Export","x":{x},"y":50,"width":60,"height":10}}]}}"#,
                serde_json::to_string(&display()).unwrap()
            );
            stream.write_all(json.as_bytes()).await.unwrap();
        }
    };
    let read = async {
        assert!(port.snapshot().await.unwrap().unique(author().steps()[0].target.as_ref().unwrap()).is_ok());
        for _ in 0..3 {
            assert!(port.snapshot().await.is_none());
        }
    };
    tokio::join!(responses, read);
}

#[tokio::test]
async fn run_rejects_an_aliased_output_and_fails_incorrect_final_assertions() {
    let (_dir, _stop, mut session) = session(Mode::Run);
    let output = session.values["output"].clone();
    let source = session.values["orders"].clone();
    session.values.insert("output".into(), source);
    assert!(session.execute(&mut None, |_| {}, no_consent(), forbidden).await.is_err());
    fs::remove_file(&output).unwrap();
    session.values.insert("output".into(), output);
    let mut screen = Screen([vec![export()], vec![dialog()], vec![control("textbox", "Filename")]].into());
    let driver = Driver { export: Some("order_id,quantity\nmissing,1"), ..Default::default() };
    let mut lines = Vec::new();
    let result = session.execute(&mut screen, |s| lines.push(s), async { true }, |_, _, _| async { Ok(&driver) }).await;
    assert!(result.is_err() && driver.shutdown.get());
    assert!(lines.last().unwrap().contains("Check 1 failed"));
}

#[tokio::test(start_paused = true)]
async fn stale_files_do_not_prove_a_live_or_validation_step_or_final_result() {
    let (_dir, _stop, mut session) = session(Mode::Run);
    let driver = Driver::default();
    let mut screen = Screen([vec![export()], vec![dialog()], vec![control("textbox", "Filename")]].into());
    let err = session.execute(&mut screen, |_| {}, async { true }, |_, _, _| async { Ok(&driver) }).await.unwrap_err();
    assert!(err.to_string().contains("no fresh output"));
    session.procedure.remove_step(1).unwrap();
    session.mode = Mode::Validate { example: bindings("old"), example_session: None };
    let mut lines = Vec::new();
    let mut screen = Screen([vec![export()], vec![dialog()]].into());
    assert!(session.execute(&mut screen, |s| lines.push(s), no_consent(), forbidden).await.is_err());
    assert!(lines.last().unwrap().contains("unverifiable - no fresh output"));
    assert_eq!(session.procedure.status(), Status::Draft);
}

#[tokio::test]
async fn teaching_and_validation_require_a_unique_initial_highlight_even_if_the_post_state_exists() {
    for mode in [Mode::Teach, Mode::Validate { example: bindings("old"), example_session: None }] {
        let (_dir, _stop, mut session) = session(mode);
        for controls in [vec![dialog()], vec![export(), export(), dialog()]] {
            let mut screen = Screen([controls].into());
            let mut lines = Vec::new();
            let err = session.execute(&mut screen, |s| lines.push(s), no_consent(), forbidden).await.unwrap_err();
            assert!(err.to_string().contains("target"));
            assert!(!lines.iter().any(|line| line.contains("passed")));
        }
    }
}

#[tokio::test]
async fn same_named_focused_field_in_another_scope_or_display_cannot_receive_text() {
    struct Once(Option<Snapshot>);
    impl Observer for Once {
        async fn snapshot(&mut self) -> Option<Snapshot> {
            self.0.take()
        }
    }
    for drift in 0..7 {
        let (_dir, _stop, mut session) = session(Mode::Run);
        session.procedure.remove_step(0).unwrap();
        let mut snapshot = Screen([vec![control("textbox", "Filename")]].into()).snapshot().await.unwrap();
        match drift {
            0 => snapshot.scope = "other/main/table".into(),
            1 => snapshot.scope = "orders/other/table".into(),
            2 => snapshot.scope = "orders/main/other".into(),
            3 => snapshot.display.id += 1,
            4 => snapshot.display.x += 800,
            5 => snapshot.display.scale_factor = 2.,
            _ => snapshot.coordinate_space = DisplayCoordinateSpace::Logical,
        }
        let driver = Driver::default();
        let err = session
            .execute(&mut Once(Some(snapshot)), |_| {}, async { true }, |_, _, _| async { Ok(&driver) })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("paused"));
        assert!(driver.sent.borrow().is_empty() && driver.shutdown.get());
    }
}

#[tokio::test]
async fn clicks_require_a_positive_cross_window_hit_test_at_the_center() {
    let (_dir, _stop, mut session) = session(Mode::Run);
    let mut covered = export();
    covered.owns_center = false;
    let unknown =
        serde_json::from_str(r#"{"role":"button","name":"Export","x":20,"y":50,"width":120,"height":40}"#).unwrap();
    for button in [covered, unknown] {
        let driver = Driver::default();
        let mut screen = Screen([vec![button]].into());
        let err =
            session.execute(&mut screen, |_| {}, async { true }, |_, _, _| async { Ok(&driver) }).await.unwrap_err();
        assert!(err.to_string().contains("click point"));
        assert!(driver.sent.borrow().is_empty() && driver.shutdown.get());
    }
}

#[tokio::test]
async fn text_controls_are_rejected_before_consent_or_an_earlier_click() {
    let (_dir, _stop, mut session) = session(Mode::Run);
    for key in ['\t', '\n', '\r', '\0', '\u{1b}'] {
        session.values.insert("output".into(), format!("start{key}private-value"));
        let err = session.execute(&mut None, |_| panic!(), no_consent(), forbidden).await.unwrap_err();
        assert_eq!(err.to_string(), "text input contains a control character");
    }
}

#[tokio::test]
async fn existing_ui_postcondition_cannot_certify_a_step_or_trigger_another_click() {
    for mode in [Mode::Teach, Mode::Validate { example: bindings("old"), example_session: None }, Mode::Run] {
        let (_dir, _stop, mut session) = session(mode);
        session.procedure.remove_step(1).unwrap();
        let mut screen = Screen([vec![export(), dialog()], vec![export(), dialog()]].into());
        let driver = Driver::default();
        let err =
            session.execute(&mut screen, |_| {}, async { true }, |_, _, _| async { Ok(&driver) }).await.unwrap_err();
        assert!(err.to_string().contains("already visible"));
        assert!(driver.sent.borrow().is_empty());
        assert_eq!(session.procedure.status(), Status::Draft);
    }
}

#[tokio::test]
async fn teaching_and_validation_reject_aliases_before_instructing_the_user() {
    for mode in [Mode::Teach, Mode::Validate { example: bindings("old"), example_session: None }] {
        let (_dir, _stop, mut session) = session(mode);
        let output = &session.values["output"];
        fs::remove_file(output).unwrap();
        fs::hard_link(&session.values["orders"], output).unwrap();
        let err = session.execute(&mut None, |_| panic!(), no_consent(), forbidden).await.unwrap_err();
        assert!(err.to_string().contains("independent files"));
        assert!(session.overlay.snapshot().is_empty());
    }
}

mod privacy_enforcement {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use opendyv_platform::{
        AppMatch, AppRule, InputGateConfig, NormalizedRect, PolicyEdit, PolicyOrigin, PrivacyPolicy, PrivacyProfile,
        RegionKind, RegionMask, RuleMode, RuleScope, WindowId, WindowInfo, WindowQuery, WindowRect, WindowTracker,
        WindowTrackingCapability,
    };

    use super::*;
    use crate::preferences::{CliPrivacy, LauncherCurtain, LauncherMasks, Preferences, TestTracker};

    const DENIED_APP: &str = "org.example.SecretVault";
    const DENIED_TITLE: &str = "TopSecret-Vault-Title-777";
    const REGION_LABEL: &str = "SensitiveCornerMask";

    struct StaticTracker {
        windows: Arc<Mutex<Vec<WindowInfo>>>,
        fail: Arc<Mutex<Option<String>>>,
    }

    impl WindowTracker for StaticTracker {
        fn capability(&self) -> WindowTrackingCapability {
            WindowTrackingCapability::Full
        }

        fn query(&self) -> std::result::Result<WindowQuery, String> {
            if let Some(reason) = self.fail.lock().unwrap().clone() {
                return Err(reason);
            }
            Ok(WindowQuery {
                taken_at: std::time::Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: self.windows.lock().unwrap().clone(),
                shown_workspaces: Vec::new(),
                focus_known: true,
                popups_known: true,
            })
        }
    }

    fn tracked_window(id: u64, app_id: &str, title: &str, bounds: WindowRect, focused: bool, z: u32) -> WindowInfo {
        WindowInfo {
            id: WindowId(id),
            app_id: Some(app_id.into()),
            title: Some(title.into()),
            bounds,
            z_index: z,
            is_visible: true,
            is_focused: focused,
            ..Default::default()
        }
    }

    fn policy_options(policy: PrivacyPolicy, tracker: Option<TestTracker>) -> PrivacyOptions {
        let profiles = BTreeMap::from([(PrivacyProfile::Default, policy)]);
        PrivacyOptions {
            preferences: Some(Preferences { active_profile: PrivacyProfile::Default, profiles }),
            test_tracker: tracker,
            no_tracker: Some("no window tracker in unit test"),
            ..PrivacyOptions::default()
        }
    }

    fn tracker_factory(windows: Arc<Mutex<Vec<WindowInfo>>>, fail: Arc<Mutex<Option<String>>>) -> TestTracker {
        TestTracker::new(move || Ok(Box::new(StaticTracker { windows: Arc::clone(&windows), fail: Arc::clone(&fail) })))
    }

    /// Wraps a real `SessionPrivacy` and real `DesktopCommandExecutor::new_with_text_privacy` (in
    /// dry-run driver mode, where `PrivacyGate` still runs synchronously before dispatch) and
    /// records every command that survived the gate.
    struct RealGatedInput {
        display: DisplayInfo,
        privacy: SessionPrivacy,
        executor: DesktopCommandExecutor,
        sent: Arc<Mutex<Vec<CommandBody>>>,
        shutdown: Arc<std::sync::atomic::AtomicBool>,
        export: Option<&'static str>,
        bypass_precheck: bool,
    }

    impl RealGatedInput {
        async fn open(
            overlay: Arc<OverlayState>,
            private_text: bool,
            options: PrivacyOptions,
            sent: Arc<Mutex<Vec<CommandBody>>>,
            shutdown: Arc<std::sync::atomic::AtomicBool>,
            export: Option<&'static str>,
            bypass_precheck: bool,
        ) -> Result<Self> {
            assert!(private_text, "procedure with private input must preserve private_text");
            let disp = display();
            let bound = SessionPrivacy::bind_for_procedure(&options, options.tracker(), &disp, PROCEDURE_FPS).await?;
            let config = ExecutorConfig {
                display: disp.clone(),
                dry_run: true,
                force_backend: None,
                ghost: None,
                privacy: Some(bound.input(PROCEDURE_FPS)),
            };
            let executor = DesktopCommandExecutor::new_with_text_privacy(config, overlay, private_text)?;
            Ok(Self { display: disp, privacy: bound, executor, sent, shutdown, export, bypass_precheck })
        }
    }

    impl Input for RealGatedInput {
        fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
            (&self.display, DisplayCoordinateSpace::Physical)
        }

        fn enforces_privacy(&self) -> bool {
            !self.bypass_precheck
        }

        fn needs_windows(&self, check_focus: bool) -> bool {
            if self.bypass_precheck {
                return false;
            }
            let now = std::time::Instant::now();
            if check_focus {
                self.privacy.provider().needs_windows_for_focus(&self.display, now)
            } else {
                self.privacy.provider().needs_windows(now)
            }
        }

        fn windows_taken_at(&self) -> Option<std::time::Instant> {
            self.privacy.provider().windows_taken_at()
        }

        fn check_screen(&self) -> std::result::Result<(), BlockReason> {
            if self.bypass_precheck {
                Ok(())
            } else {
                self.privacy.provider().check_screen(&self.display, PROCEDURE_FPS)
            }
        }

        fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
            if self.bypass_precheck {
                Ok(())
            } else {
                self.privacy.provider().check_target(&self.display, rect, check_focus, PROCEDURE_FPS)
            }
        }

        async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
            if !self.bypass_precheck { wait_for_provider_windows(&self.privacy, after, cancel).await } else { false }
        }

        async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
            let result = self.executor.execute_cancellable("procedure", &command, Some(cancel)).await;
            if let Some(_line) = crate::runner::refusal_line(&command.kind, &result, &self.executor.block_detail()) {
                bail!("{}", result.error.as_deref().unwrap_or("blocked_by_privacy_policy"));
            }
            ensure!(result.ok, "desktop action failed");
            if command.kind != CommandKind::Release {
                if let (Some(data), Some(path)) = (self.export, &command.text) {
                    fs::write(path, data)?;
                }
                self.sent.lock().unwrap().push(command);
            }
            Ok(())
        }

        async fn shutdown(&self) -> Result<()> {
            self.executor.shutdown().await?;
            self.shutdown.store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(())
        }
    }

    fn deny_vault_policy() -> PrivacyPolicy {
        PrivacyPolicy {
            app_rules: vec![AppRule {
                enabled: true,
                id: "deny-vault".into(),
                label: "VaultLabel".into(),
                mode: RuleMode::Deny,
                matcher: AppMatch { app_id: Some(DENIED_APP.into()), ..AppMatch::default() },
                scope: RuleScope::Persistent,
            }],
            ..PrivacyPolicy::default()
        }
    }

    fn mask_right_half_policy() -> PrivacyPolicy {
        PrivacyPolicy {
            regions: vec![RegionMask {
                id: "right".into(),
                label: REGION_LABEL.into(),
                kind: RegionKind::Exclude,
                display: None,
                rect: NormalizedRect::new(0.5, 0.0, 0.5, 1.0).unwrap(),
                enabled: true,
                scope: RuleScope::Persistent,
            }],
            ..PrivacyPolicy::default()
        }
    }

    #[tokio::test]
    async fn replay_fails_closed_before_input_for_masked_region_and_spotlight_without_skipping() {
        // Export button is at (530, 345, 100x20), inside the right half [400..800, 0..600].
        for (policy, expected_code) in [
            (mask_right_half_policy(), "masked_region"),
            (
                PrivacyPolicy {
                    regions: vec![RegionMask {
                        id: "left-spot".into(),
                        label: String::new(),
                        kind: RegionKind::Spotlight,
                        display: None,
                        rect: NormalizedRect::new(0.0, 0.0, 0.5, 1.0).unwrap(),
                        enabled: true,
                        scope: RuleScope::Persistent,
                    }],
                    ..PrivacyPolicy::default()
                },
                "outside_geofence",
            ),
        ] {
            for bypass_precheck in [false, true] {
                let (_dir, _stop, mut session) = session(Mode::Run);
                fs::remove_file(&session.values["output"]).unwrap();
                session.privacy = policy_options(policy.clone(), None);
                let mut screen = Screen(
                    [vec![export()], vec![export()], vec![dialog()], vec![control("textbox", "Filename")]].into(),
                );
                let sent = Arc::new(Mutex::new(Vec::new()));
                let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
                let sent_open = Arc::clone(&sent);
                let shutdown_open = Arc::clone(&shutdown);
                let mut lines = Vec::new();
                let err = session
                    .execute(
                        &mut screen,
                        |s| lines.push(s),
                        async { true },
                        move |overlay, private_text, privacy| {
                            RealGatedInput::open(
                                overlay,
                                private_text,
                                privacy,
                                sent_open,
                                shutdown_open,
                                Some(GOOD),
                                bypass_precheck,
                            )
                        },
                    )
                    .await
                    .unwrap_err();
                let msg = err.to_string();
                assert_eq!(msg, format!("blocked_by_privacy_policy:{expected_code}"), "bypass={bypass_precheck}");
                assert!(!msg.contains(REGION_LABEL));
                assert!(sent.lock().unwrap().is_empty(), "blocked step must not inject input or skip to step 2");
                assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst), "executor must shut down on refusal");
                assert!(!std::path::Path::new(&session.values["output"]).exists());
            }
        }
    }

    #[tokio::test]
    async fn replay_fails_closed_for_denied_app_on_click_and_on_step_two_type_without_leaking_metadata() {
        // Case 1: Step 1 click targets a control covered by a denied app window.
        for bypass_precheck in [false, true] {
            let (_dir, _stop, mut session) = session(Mode::Run);
            fs::remove_file(&session.values["output"]).unwrap();
            let windows = Arc::new(Mutex::new(vec![tracked_window(
                10,
                DENIED_APP,
                DENIED_TITLE,
                WindowRect::new(400, 0, 400, 600),
                true,
                2,
            )]));
            let fail = Arc::new(Mutex::new(None));
            session.privacy = policy_options(deny_vault_policy(), Some(tracker_factory(windows, fail)));
            let mut screen =
                Screen([vec![export()], vec![export()], vec![dialog()], vec![control("textbox", "Filename")]].into());
            let sent = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut lines = Vec::new();
            let err = session
                .execute(&mut screen, |s| lines.push(s), async { true }, {
                    let (sent, shutdown) = (Arc::clone(&sent), Arc::clone(&shutdown));
                    move |overlay, private_text, privacy| {
                        RealGatedInput::open(
                            overlay,
                            private_text,
                            privacy,
                            sent,
                            shutdown,
                            Some(GOOD),
                            bypass_precheck,
                        )
                    }
                })
                .await
                .unwrap_err();
            let report = format!("{err} {}", lines.join(" "));
            assert_eq!(err.to_string(), "blocked_by_privacy_policy:denied_app");
            for secret in [DENIED_APP, DENIED_TITLE, "VaultLabel"] {
                assert!(!report.contains(secret), "refusal leaked {secret}: {report}");
            }
            assert!(sent.lock().unwrap().is_empty());
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }

        // Case 2: Step 1 click succeeds in an allowed region of an allowed app; before Step 2 Type,
        // focus moves to a denied app (or Step 2 textbox sits in a masked region). Step 2 must fail
        // closed before typing, without skipping.
        for target_in_masked_region in [false, true] {
            let (_dir, _stop, mut session) = session(Mode::Run);
            fs::remove_file(&session.values["output"]).unwrap();
            let mut allowed_btn = export();
            allowed_btn.x = 50;
            allowed_btn.y = 50;
            let mut allowed_dialog = dialog();
            allowed_dialog.x = 50;
            allowed_dialog.y = 120;
            let mut field = control("textbox", "Filename");
            field.x = if target_in_masked_region { 530 } else { 50 };
            field.y = 200;

            let windows = Arc::new(Mutex::new(vec![
                tracked_window(1, "org.example.Orders", "Orders", WindowRect::new(0, 0, 400, 600), true, 1),
                tracked_window(2, DENIED_APP, DENIED_TITLE, WindowRect::new(400, 0, 400, 600), false, 2),
            ]));
            let fail = Arc::new(Mutex::new(None));
            let policy = if target_in_masked_region { mask_right_half_policy() } else { deny_vault_policy() };
            session.privacy = policy_options(policy, Some(tracker_factory(Arc::clone(&windows), fail)));

            struct SwitchingScreen {
                allowed_btn: Control,
                allowed_dialog: Control,
                field: Control,
                sent: Arc<Mutex<Vec<CommandBody>>>,
                dialog_reads_left: usize,
                windows: Arc<Mutex<Vec<WindowInfo>>>,
                switch_focus_on_step_2: bool,
            }
            impl Observer for SwitchingScreen {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    let controls = if self.sent.lock().unwrap().is_empty() {
                        vec![Control {
                            role: self.allowed_btn.role.clone(),
                            name: self.allowed_btn.name.clone(),
                            ..self.allowed_btn
                        }]
                    } else if self.dialog_reads_left > 0 {
                        self.dialog_reads_left -= 1;
                        vec![Control {
                            role: self.allowed_dialog.role.clone(),
                            name: self.allowed_dialog.name.clone(),
                            ..self.allowed_dialog
                        }]
                    } else {
                        if self.switch_focus_on_step_2 {
                            {
                                let mut guard = self.windows.lock().unwrap();
                                guard[0].is_focused = false;
                                guard[1].is_focused = true;
                            }
                            // Wait for WindowRefresh (125ms period at 4 FPS) to publish the focus change.
                            tokio::time::sleep(Duration::from_millis(200)).await;
                        }
                        vec![Control { role: self.field.role.clone(), name: self.field.name.clone(), ..self.field }]
                    };
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls,
                    })
                }
            }

            let sent = Arc::new(Mutex::new(Vec::new()));
            let mut screen = SwitchingScreen {
                allowed_btn,
                allowed_dialog,
                field,
                sent: Arc::clone(&sent),
                dialog_reads_left: if target_in_masked_region { 1 } else { 2 },
                windows,
                switch_focus_on_step_2: !target_in_masked_region,
            };
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown) = (Arc::clone(&sent), Arc::clone(&shutdown));
                    move |overlay, private_text, privacy| {
                        RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, Some(GOOD), false)
                    }
                })
                .await
                .unwrap_err();
            let expected = if target_in_masked_region { "masked_region" } else { "denied_app" };
            assert_eq!(err.to_string(), format!("blocked_by_privacy_policy:{expected}"));
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1, "step 1 ran, step 2 must not inject text");
            assert_eq!(sent[0].kind, CommandKind::Click);
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
            assert!(!std::path::Path::new(&session.values["output"]).exists());
        }
    }

    #[tokio::test]
    async fn replay_enforces_curtain_confirmation_gate_and_missing_window_tracker() {
        // 1. Launcher curtain blocks replay before input.
        let (_dir, _stop, mut session) = session(Mode::Run);
        let curtain = Arc::new(LauncherCurtain::default());
        curtain.set(true);
        session.privacy.launcher_curtain = Some(curtain);
        let mut screen = Screen([vec![export()]].into());
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let err = session
            .execute(&mut screen, |_| {}, async { true }, {
                let (sent, shutdown) = (Arc::clone(&sent), Arc::clone(&shutdown));
                move |overlay, private_text, privacy| {
                    RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, Some(GOOD), false)
                }
            })
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "blocked_by_privacy_policy:curtain_active");
        assert!(sent.lock().unwrap().is_empty());
        assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));

        // 2. Local confirmation gate (confirm_on_terminal_type) fails closed with confirmation_unavailable before typing.
        let (_dir, _stop, mut session) = super::session(Mode::Run);
        session.procedure.remove_step(0).unwrap();
        let windows = Arc::new(Mutex::new(vec![tracked_window(
            1,
            "Alacritty",
            "shell",
            WindowRect::new(0, 0, 800, 600),
            true,
            1,
        )]));
        let fail = Arc::new(Mutex::new(None));
        let policy = PrivacyPolicy {
            input_gates: InputGateConfig { confirm_on_terminal_type: true, ..InputGateConfig::default() },
            ..PrivacyPolicy::default()
        };
        session.privacy = policy_options(policy, Some(tracker_factory(windows, fail)));
        struct StaticFieldObserver;
        impl Observer for StaticFieldObserver {
            async fn snapshot(&mut self) -> Option<Snapshot> {
                Some(Snapshot {
                    scope: SCOPE.into(),
                    display: display(),
                    coordinate_space: DisplayCoordinateSpace::Physical,
                    controls: vec![control("textbox", "Filename")],
                })
            }
        }
        let mut screen = StaticFieldObserver;
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let err = session
            .execute(&mut screen, |_| {}, async { true }, {
                let (sent, shutdown) = (Arc::clone(&sent), Arc::clone(&shutdown));
                move |overlay, private_text, privacy| {
                    RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, Some(GOOD), false)
                }
            })
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "blocked_by_privacy_policy:confirmation_unavailable");
        assert!(sent.lock().unwrap().is_empty());
        assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));

        // 3. Missing window tracker fails closed before opening executor when app rules are active.
        let (_dir, _stop, mut session) = super::session(Mode::Run);
        session.privacy = policy_options(deny_vault_policy(), None);
        let mut screen = Screen([vec![export()]].into());
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let err = session
            .execute(&mut screen, |_| {}, async { true }, {
                let (sent, shutdown) = (Arc::clone(&sent), Arc::clone(&shutdown));
                move |overlay, private_text, privacy| {
                    RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, Some(GOOD), false)
                }
            })
            .await
            .unwrap_err();
        assert!(err.to_string().contains("privacy policy cannot be enforced"), "{err}");
        assert!(sent.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn invalid_privacy_flags_fail_closed_even_in_dry_run_and_verify() {
        let conflicting = CliPrivacy {
            profile: Some(PrivacyProfile::SingleApp),
            restrictions: vec![PolicyEdit::AddAppRule(AppRule {
                enabled: true,
                id: "cli-allow-1".into(),
                label: String::new(),
                mode: RuleMode::Allow,
                matcher: AppMatch { app_id: Some("org.example.Orders".into()), ..AppMatch::default() },
                scope: RuleScope::Session,
            })],
        };
        for mode in [Mode::DryRun, Mode::Verify, Mode::Run] {
            let (_dir, _stop, mut session) = session(mode);
            session.privacy.cli = conflicting.clone();
            let err = session.execute(&mut None, |_| {}, no_consent(), forbidden).await.unwrap_err();
            assert!(err.to_string().contains("privacy flags cannot be applied"), "{err}");
        }
        // Valid privacy flags preserve inert DryRun behavior without touching display or backend.
        let (_dir, _stop, mut session) = session(Mode::DryRun);
        session.privacy = policy_options(deny_vault_policy(), None);
        let mut lines = Vec::new();
        session.execute(&mut None, |s| lines.push(s), no_consent(), forbidden).await.unwrap();
        assert!(lines.last().unwrap().contains("Dry run complete"));
    }

    #[tokio::test]
    async fn teach_and_validate_fail_closed_before_highlighting_masked_or_denied_targets_and_checks() {
        // 1. Step target inside a masked region or denied app fails closed before overlay highlight or target coordinates.
        for use_denied_app in [false, true] {
            for mode in [Mode::Teach, Mode::Validate { example: bindings("old"), example_session: None }] {
                let (dir, _stop, mut session) = session(mode);
                fs::remove_file(&session.values["output"]).unwrap();
                if use_denied_app {
                    let windows = Arc::new(Mutex::new(vec![tracked_window(
                        1,
                        DENIED_APP,
                        DENIED_TITLE,
                        WindowRect::new(400, 0, 400, 600),
                        false,
                        2,
                    )]));
                    session.privacy =
                        policy_options(deny_vault_policy(), Some(tracker_factory(windows, Arc::new(Mutex::new(None)))));
                } else {
                    session.privacy = policy_options(mask_right_half_policy(), None);
                }
                let mut screen = Screen([vec![export()], vec![export()], vec![dialog()]].into());
                let mut lines = Vec::new();
                let err = session.execute(&mut screen, |s| lines.push(s), no_consent(), forbidden).await.unwrap_err();
                let expected = if use_denied_app { "denied_app" } else { "masked_region" };
                assert_eq!(err.to_string(), format!("blocked_by_privacy_policy:{expected}"));
                assert!(
                    lines.is_empty(),
                    "must not emit target coordinates or step prompt before privacy check: {lines:?}"
                );
                assert!(session.overlay.snapshot().is_empty());
                assert!(session.overlay.status_label().is_none());
                assert_eq!(session.procedure.status(), Status::Draft);
                assert!(!dir.path().join("verified.json").exists());
            }
        }

        // 2. Step target is unmasked, but expected Check::UiVisible control sits inside a masked region:
        //    must fail closed and never certify the step or mark Validate as Verified.
        let (_dir, _stop, mut session) = session(Mode::Validate { example: bindings("old"), example_session: None });
        fs::remove_file(&session.values["output"]).unwrap();
        session.privacy = policy_options(mask_right_half_policy(), None);
        let mut allowed_btn = export();
        allowed_btn.x = 50;
        let masked_dialog = dialog(); // x = 530, inside right half mask
        let mut screen = Screen([vec![allowed_btn], vec![masked_dialog]].into());
        let mut lines = Vec::new();
        let err = session.execute(&mut screen, |s| lines.push(s), no_consent(), forbidden).await.unwrap_err();
        assert_eq!(err.to_string(), "blocked_by_privacy_policy:masked_region");
        assert!(!lines.iter().any(|l| l.contains("passed")), "masked UI must never pass step: {lines:?}");
        assert_eq!(session.procedure.status(), Status::Draft);

        // 3. LauncherMasks session-only zone also blocks Teach.
        let (_dir, _stop, mut session) = super::session(Mode::Teach);
        let masks = Arc::new(LauncherMasks::default());
        let handle = opendyv_platform::PrivacyPolicyHandle::default();
        handle
            .update(
                PolicyEdit::AddRegion(RegionMask {
                    id: "launcher-zone".into(),
                    label: "DrawnZone".into(),
                    kind: RegionKind::Exclude,
                    display: None,
                    rect: NormalizedRect::new(0.5, 0.0, 0.5, 1.0).unwrap(),
                    enabled: true,
                    scope: RuleScope::Session,
                }),
                PolicyOrigin::Session,
            )
            .unwrap();
        masks.follow(&handle.load(), Some("launcher-zone"));
        session.privacy.launcher_masks = Some(masks);
        let mut screen = Screen([vec![export()]].into());
        let err = session.execute(&mut screen, |_| {}, no_consent(), forbidden).await.unwrap_err();
        assert_eq!(err.to_string(), "blocked_by_privacy_policy:masked_region");
    }

    #[tokio::test]
    async fn verify_never_passes_ui_visible_from_masked_region_denied_app_or_curtain() {
        for case in 0..3 {
            let (_dir, _stop, mut session) = session(Mode::Verify);
            session
                .procedure
                .edit_checks()
                .insert(0, Check::UiVisible { target: Target { role: "dialog".into(), name: "Export orders".into() } });
            let expected_code = match case {
                0 => {
                    session.privacy = policy_options(mask_right_half_policy(), None);
                    "masked_region"
                }
                1 => {
                    let windows = Arc::new(Mutex::new(vec![tracked_window(
                        1,
                        DENIED_APP,
                        DENIED_TITLE,
                        WindowRect::new(400, 0, 400, 600),
                        false,
                        2,
                    )]));
                    session.privacy =
                        policy_options(deny_vault_policy(), Some(tracker_factory(windows, Arc::new(Mutex::new(None)))));
                    "denied_app"
                }
                _ => {
                    let curtain = Arc::new(LauncherCurtain::default());
                    curtain.set(true);
                    session.privacy.launcher_curtain = Some(curtain);
                    "curtain_active"
                }
            };
            let mut screen = Screen([vec![dialog()], vec![dialog()]].into());
            let mut lines = Vec::new();
            let err = session.execute(&mut screen, |s| lines.push(s), no_consent(), forbidden).await.unwrap_err();
            assert!(err.to_string().contains("verification incomplete or failed"), "{err}");
            assert_eq!(lines.len(), 2, "must still report subsequent file checks: {lines:?}");
            assert_eq!(lines[0], format!("Check 1 unverifiable - blocked_by_privacy_policy:{expected_code}"));
            assert!(lines[1].contains("Check 2 passed"));
            let combined = lines.join(" ");
            for secret in [DENIED_APP, DENIED_TITLE, REGION_LABEL, "VaultLabel"] {
                assert!(!combined.contains(secret), "verify output leaked {secret}");
            }
        }
    }

    #[tokio::test]
    async fn replay_type_under_region_mask_rechecks_focus_and_stops_when_focus_moves_into_masked_region() {
        // Case 1: Region mask active, unmasked textbox, NO window tracker -> fails closed before any text is sent.
        {
            let (_dir, _stop, mut session) = super::session(Mode::Run);
            session.procedure.remove_step(0).unwrap();
            session.privacy = policy_options(mask_right_half_policy(), None);
            let mut field = control("textbox", "Filename");
            field.x = 50;
            field.y = 200;
            let mut screen = Screen([vec![field]].into());
            let sent = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown) = (Arc::clone(&sent), Arc::clone(&shutdown));
                    move |overlay, private_text, privacy| {
                        RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false)
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "blocked_by_privacy_policy:window_tracking_unavailable");
            assert!(sent.lock().unwrap().is_empty());
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }

        // Case 2: Intra-window focus moves from unmasked `Filename` to a masked textbox after the first character.
        {
            let (_dir, _stop, mut session) = super::session(Mode::Run);
            session.procedure.remove_step(0).unwrap();
            let windows = Arc::new(Mutex::new(vec![tracked_window(
                1,
                "org.example.Orders",
                "Orders",
                WindowRect::new(0, 0, 800, 600),
                true,
                1,
            )]));
            session.privacy =
                policy_options(mask_right_half_policy(), Some(tracker_factory(windows, Arc::new(Mutex::new(None)))));

            struct ShiftFieldAfterFirstChar {
                sent: Arc<Mutex<Vec<CommandBody>>>,
            }
            impl Observer for ShiftFieldAfterFirstChar {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    let shifted = !self.sent.lock().unwrap().is_empty();
                    let mut allowed = control("textbox", "Filename");
                    allowed.x = 50;
                    allowed.y = 200;
                    allowed.focused = !shifted;
                    let controls = if !shifted {
                        vec![allowed]
                    } else {
                        let mut masked = control("textbox", "SecretNotes");
                        masked.x = 530;
                        masked.y = 200;
                        masked.focused = true;
                        vec![allowed, masked]
                    };
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls,
                    })
                }
            }
            let sent = Arc::new(Mutex::new(Vec::new()));
            let mut screen = ShiftFieldAfterFirstChar { sent: Arc::clone(&sent) };
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown) = (Arc::clone(&sent), Arc::clone(&shutdown));
                    move |overlay, private_text, privacy| {
                        RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false)
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "blocked_by_privacy_policy:masked_region");
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1, "only the first char before focus moved may be sent: {sent:?}");
            assert_eq!(sent[0].text.as_deref(), Some(&session.values["output"][..1]));
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }

        // Case 3: Native window focus moves to a window inside the masked region after the first character.
        {
            let (_dir, _stop, mut session) = super::session(Mode::Run);
            session.procedure.remove_step(0).unwrap();
            let windows = Arc::new(Mutex::new(vec![
                tracked_window(1, "org.example.Orders", "Orders", WindowRect::new(0, 0, 400, 600), true, 1),
                tracked_window(2, "org.example.Chat", "Chat", WindowRect::new(400, 0, 400, 600), false, 2),
            ]));
            session.privacy = policy_options(
                mask_right_half_policy(),
                Some(tracker_factory(Arc::clone(&windows), Arc::new(Mutex::new(None)))),
            );

            struct ShiftNativeFocus {
                sent: Arc<Mutex<Vec<CommandBody>>>,
                shifted: bool,
                windows: Arc<Mutex<Vec<WindowInfo>>>,
            }
            impl Observer for ShiftNativeFocus {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    if !self.shifted && !self.sent.lock().unwrap().is_empty() {
                        self.shifted = true;
                        let mut guard = self.windows.lock().unwrap();
                        guard[0].is_focused = false;
                        guard[1].is_focused = true;
                    }
                    let mut field = control("textbox", "Filename");
                    field.x = 50;
                    field.y = 200;
                    field.focused = true;
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls: vec![field],
                    })
                }
            }

            let sent = Arc::new(Mutex::new(Vec::new()));
            let mut screen = ShiftNativeFocus { sent: Arc::clone(&sent), shifted: false, windows };
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown) = (Arc::clone(&sent), Arc::clone(&shutdown));
                    move |overlay, private_text, privacy| {
                        RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false)
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "blocked_by_privacy_policy:masked_region");
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1, "typing must halt before char 2 once native focus enters masked region");
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }

        // Case 4: No spatial mask exists before char 1; Preferences adds a region mask dynamically
        // mid-typing and focus moves into the newly masked field before char 2.
        {
            let (_dir, _stop, mut session) = super::session(Mode::Run);
            session.procedure.remove_step(0).unwrap();
            let slot: crate::preferences::LauncherSlot = Arc::new(std::sync::OnceLock::new());
            let windows = Arc::new(Mutex::new(vec![tracked_window(
                1,
                "org.example.Orders",
                "Orders",
                WindowRect::new(0, 0, 800, 600),
                true,
                1,
            )]));
            let mut opts = policy_options(
                PrivacyPolicy::default(),
                Some(tracker_factory(Arc::clone(&windows), Arc::new(Mutex::new(None)))),
            );
            opts.launcher_policy = Some(Arc::clone(&slot));
            session.privacy = opts;

            let added = Arc::new(std::sync::atomic::AtomicBool::new(false));
            struct MidTypeMaskObserver {
                added: Arc<std::sync::atomic::AtomicBool>,
            }
            impl Observer for MidTypeMaskObserver {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    let shifted = self.added.load(std::sync::atomic::Ordering::SeqCst);
                    let mut allowed = control("textbox", "Filename");
                    allowed.x = 50;
                    allowed.y = 200;
                    allowed.focused = !shifted;
                    let mut masked = control("textbox", "SecretNotes");
                    masked.x = 530;
                    masked.y = 200;
                    masked.focused = shifted;
                    let controls = if !shifted { vec![allowed] } else { vec![allowed, masked] };
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls,
                    })
                }
            }

            struct MidTypeMaskInput {
                inner: RealGatedInput,
                slot: crate::preferences::LauncherSlot,
                added: Arc<std::sync::atomic::AtomicBool>,
            }
            impl Input for MidTypeMaskInput {
                fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                    self.inner.display()
                }
                fn enforces_privacy(&self) -> bool {
                    self.inner.enforces_privacy()
                }
                fn needs_windows(&self, check_focus: bool) -> bool {
                    self.inner.needs_windows(check_focus)
                }
                fn windows_taken_at(&self) -> Option<std::time::Instant> {
                    self.inner.windows_taken_at()
                }
                fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                    self.inner.check_screen()
                }
                fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                    self.inner.check_target(rect, check_focus)
                }
                async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                    self.inner.wait_for_windows(after, cancel).await
                }
                async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                    let is_text = command.kind == CommandKind::Text;
                    self.inner.send(command, cancel).await?;
                    if is_text && !self.added.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        let policy = self.slot.get().expect("procedure bound launcher slot").provider.policy();
                        policy
                            .update(
                                opendyv_platform::PolicyEdit::AddRegion(RegionMask {
                                    id: "mid-type-right".into(),
                                    label: REGION_LABEL.into(),
                                    kind: RegionKind::Exclude,
                                    display: None,
                                    rect: NormalizedRect::new(0.5, 0.0, 0.5, 1.0).unwrap(),
                                    enabled: true,
                                    scope: RuleScope::Session,
                                }),
                                opendyv_platform::PolicyOrigin::Session,
                            )
                            .unwrap();
                    }
                    Ok(())
                }
                async fn shutdown(&self) -> Result<()> {
                    self.inner.shutdown().await
                }
            }

            let mut screen = MidTypeMaskObserver { added: Arc::clone(&added) };
            let sent = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown, slot, added) =
                        (Arc::clone(&sent), Arc::clone(&shutdown), Arc::clone(&slot), Arc::clone(&added));
                    move |overlay, private_text, privacy| async move {
                        let inner =
                            RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                        Ok(MidTypeMaskInput { inner, slot, added })
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "blocked_by_privacy_policy:masked_region");
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1, "only char 1 before the mid-typing region mask may be sent: {sent:?}");
            assert_eq!(sent[0].text.as_deref(), Some(&session.values["output"][..1]));
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }

        // Case 5: Only an app rule is active (no spatial masks); intra-window focus moves to a
        // different control after char 1. Typing must stop before char 2.
        {
            let (_dir, _stop, mut session) = super::session(Mode::Run);
            session.procedure.remove_step(0).unwrap();
            let windows = Arc::new(Mutex::new(vec![tracked_window(
                1,
                "org.example.Orders",
                "Orders",
                WindowRect::new(0, 0, 800, 600),
                true,
                1,
            )]));
            session.privacy =
                policy_options(deny_vault_policy(), Some(tracker_factory(windows, Arc::new(Mutex::new(None)))));

            struct ShiftOtherFieldAfterFirstChar {
                sent: Arc<Mutex<Vec<CommandBody>>>,
            }
            impl Observer for ShiftOtherFieldAfterFirstChar {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    let shifted = !self.sent.lock().unwrap().is_empty();
                    let mut target = control("textbox", "Filename");
                    target.x = 50;
                    target.y = 200;
                    target.focused = !shifted;
                    let controls = if !shifted {
                        vec![target]
                    } else {
                        let mut other = control("textbox", "OtherField");
                        other.x = 220;
                        other.y = 200;
                        other.focused = true;
                        vec![target, other]
                    };
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls,
                    })
                }
            }
            let sent = Arc::new(Mutex::new(Vec::new()));
            let mut screen = ShiftOtherFieldAfterFirstChar { sent: Arc::clone(&sent) };
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown) = (Arc::clone(&sent), Arc::clone(&shutdown));
                    move |overlay, private_text, privacy| {
                        RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false)
                    }
                })
                .await
                .unwrap_err();
            assert!(err.to_string().contains("text target lacks unique focus"), "{err}");
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1, "only char 1 before intra-window focus shift may be sent: {sent:?}");
            assert_eq!(sent[0].text.as_deref(), Some(&session.values["output"][..1]));
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }

        // Case 6: Only an app rule is active (no spatial masks); native window focus switches to
        // another allowed window that does not contain the target control after char 1.
        {
            let (_dir, _stop, mut session) = super::session(Mode::Run);
            session.procedure.remove_step(0).unwrap();
            let windows = Arc::new(Mutex::new(vec![
                tracked_window(1, "org.example.Orders", "Orders", WindowRect::new(0, 0, 400, 600), true, 1),
                tracked_window(2, "org.example.Notes", "Notes", WindowRect::new(400, 0, 400, 600), false, 2),
            ]));
            session.privacy = policy_options(
                deny_vault_policy(),
                Some(tracker_factory(Arc::clone(&windows), Arc::new(Mutex::new(None)))),
            );

            struct ShiftToOtherAllowedWindow {
                sent: Arc<Mutex<Vec<CommandBody>>>,
                shifted: bool,
                windows: Arc<Mutex<Vec<WindowInfo>>>,
            }
            impl Observer for ShiftToOtherAllowedWindow {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    if !self.shifted && !self.sent.lock().unwrap().is_empty() {
                        self.shifted = true;
                        let mut guard = self.windows.lock().unwrap();
                        guard[0].is_focused = false;
                        guard[1].is_focused = true;
                    }
                    let mut field = control("textbox", "Filename");
                    field.x = 50;
                    field.y = 200;
                    field.focused = true;
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls: vec![field],
                    })
                }
            }

            let sent = Arc::new(Mutex::new(Vec::new()));
            let mut screen = ShiftToOtherAllowedWindow { sent: Arc::clone(&sent), shifted: false, windows };
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown) = (Arc::clone(&sent), Arc::clone(&shutdown));
                    move |overlay, private_text, privacy| {
                        RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false)
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "blocked_by_privacy_policy:window_tracking_unavailable");
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1, "only char 1 before switching to another allowed window may be sent: {sent:?}");
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn replay_type_under_region_mask_waits_for_delayed_tracker_revalidates_ui_and_fails_closed() {
        use std::sync::Condvar;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

        // Case A: Region-only policy (no app rules) with a deterministically delayed tracker after
        // char 1. Native focus moves into the masked right half right after char 1, while the
        // tracker holds its next query behind a condvar gate until released well past 200ms. Char
        // 2 must wait for the fresh post-settle snapshot instead of reusing char 1's snapshot,
        // revalidate the UI after waiting, and stop with masked_region after exactly 1 character.
        {
            let (_dir, _stop, mut session) = super::session(Mode::Run);
            session.procedure.remove_step(0).unwrap();

            struct Gate {
                state: Mutex<(bool, bool)>,
                cv: Condvar,
            }
            let gate = Arc::new(Gate { state: Mutex::new((false, false)), cv: Condvar::new() });
            let armed = Arc::new(AtomicBool::new(false));
            let query_started = Arc::new(AtomicBool::new(false));
            let query_finished = Arc::new(AtomicBool::new(false));
            let windows = Arc::new(Mutex::new(vec![
                tracked_window(1, "org.example.Orders", "Orders", WindowRect::new(0, 0, 400, 600), true, 1),
                tracked_window(2, "org.example.Chat", "Chat", WindowRect::new(400, 0, 400, 600), false, 2),
            ]));

            struct DelayedRegionTracker {
                windows: Arc<Mutex<Vec<WindowInfo>>>,
                armed: Arc<AtomicBool>,
                gate: Arc<Gate>,
                query_started: Arc<AtomicBool>,
                query_finished: Arc<AtomicBool>,
            }
            impl WindowTracker for DelayedRegionTracker {
                fn capability(&self) -> WindowTrackingCapability {
                    WindowTrackingCapability::Full
                }
                fn query(&self) -> Result<WindowQuery, String> {
                    if self.armed.load(Ordering::SeqCst) && !self.query_started.swap(true, Ordering::SeqCst) {
                        let mut guard = self.gate.state.lock().unwrap();
                        guard.0 = true;
                        self.gate.cv.notify_all();
                        while !guard.1 {
                            let (g, timeout) = self.gate.cv.wait_timeout(guard, Duration::from_secs(2)).unwrap();
                            guard = g;
                            if timeout.timed_out() {
                                break;
                            }
                        }
                        self.query_finished.store(true, Ordering::SeqCst);
                    }
                    Ok(WindowQuery {
                        taken_at: std::time::Instant::now(),
                        capability: WindowTrackingCapability::Full,
                        windows: self.windows.lock().unwrap().clone(),
                        shown_workspaces: Vec::new(),
                        focus_known: true,
                        popups_known: true,
                    })
                }
            }

            session.privacy = policy_options(
                mask_right_half_policy(),
                Some(TestTracker::new({
                    let (windows, armed, gate, query_started, query_finished) = (
                        Arc::clone(&windows),
                        Arc::clone(&armed),
                        Arc::clone(&gate),
                        Arc::clone(&query_started),
                        Arc::clone(&query_finished),
                    );
                    move || {
                        Ok(Box::new(DelayedRegionTracker {
                            windows: Arc::clone(&windows),
                            armed: Arc::clone(&armed),
                            gate: Arc::clone(&gate),
                            query_started: Arc::clone(&query_started),
                            query_finished: Arc::clone(&query_finished),
                        }))
                    }
                })),
            );

            let sent = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(AtomicBool::new(false));
            let post_release_observes = Arc::new(AtomicUsize::new(0));

            struct CountingObserver {
                query_finished: Arc<AtomicBool>,
                post_release_observes: Arc<AtomicUsize>,
            }
            impl Observer for CountingObserver {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    if self.query_finished.load(Ordering::SeqCst) {
                        self.post_release_observes.fetch_add(1, Ordering::SeqCst);
                    }
                    let mut field = control("textbox", "Filename");
                    field.x = 50;
                    field.y = 200;
                    field.focused = true;
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls: vec![field],
                    })
                }
            }

            struct ArmAfterFirstCharInput {
                inner: RealGatedInput,
                windows: Arc<Mutex<Vec<WindowInfo>>>,
                armed: Arc<AtomicBool>,
                gate: Arc<Gate>,
            }
            impl Input for ArmAfterFirstCharInput {
                fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                    self.inner.display()
                }
                fn enforces_privacy(&self) -> bool {
                    self.inner.enforces_privacy()
                }
                fn needs_windows(&self, check_focus: bool) -> bool {
                    self.inner.needs_windows(check_focus)
                }
                fn windows_taken_at(&self) -> Option<std::time::Instant> {
                    self.inner.windows_taken_at()
                }
                fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                    self.inner.check_screen()
                }
                fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                    self.inner.check_target(rect, check_focus)
                }
                async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                    self.inner.wait_for_windows(after, cancel).await
                }
                async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                    let is_text = command.kind == CommandKind::Text;
                    self.inner.send(command, cancel).await?;
                    if is_text && !self.armed.swap(true, Ordering::SeqCst) {
                        {
                            let mut guard = self.windows.lock().unwrap();
                            guard[0].is_focused = false;
                            guard[1].is_focused = true;
                        }
                        let gate = Arc::clone(&self.gate);
                        std::thread::spawn(move || {
                            let mut guard = gate.state.lock().unwrap();
                            while !guard.0 {
                                let (g, timeout) = gate.cv.wait_timeout(guard, Duration::from_secs(2)).unwrap();
                                guard = g;
                                if timeout.timed_out() {
                                    return;
                                }
                            }
                            drop(guard);
                            // Hold the tracker past the old 200ms sleep but within staleness_limit(4).
                            std::thread::sleep(Duration::from_millis(220));
                            let mut guard = gate.state.lock().unwrap();
                            guard.1 = true;
                            gate.cv.notify_all();
                        });
                    }
                    Ok(())
                }
                async fn shutdown(&self) -> Result<()> {
                    {
                        let mut guard = self.gate.state.lock().unwrap();
                        guard.1 = true;
                        self.gate.cv.notify_all();
                    }
                    self.inner.shutdown().await
                }
            }

            let mut screen = CountingObserver {
                query_finished: Arc::clone(&query_finished),
                post_release_observes: Arc::clone(&post_release_observes),
            };
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown, windows, armed, gate) = (
                        Arc::clone(&sent),
                        Arc::clone(&shutdown),
                        Arc::clone(&windows),
                        Arc::clone(&armed),
                        Arc::clone(&gate),
                    );
                    move |overlay, private_text, privacy| async move {
                        let inner =
                            RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                        assert!(
                            !inner.needs_windows(false) && inner.needs_windows(true),
                            "region-only policy must require fresh windows for focus checks"
                        );
                        Ok(ArmAfterFirstCharInput { inner, windows, armed, gate })
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "blocked_by_privacy_policy:masked_region");
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1, "delayed tracker must still halt before char 2: {sent:?}");
            assert_eq!(sent[0].text.as_deref(), Some(&session.values["output"][..1]));
            assert!(query_finished.load(Ordering::SeqCst), "delayed tracker gate must have completed");
            assert!(
                post_release_observes.load(Ordering::SeqCst) >= 1,
                "UI must be revalidated after waiting for the delayed native window snapshot"
            );
            assert!(shutdown.load(Ordering::SeqCst));
        }

        // Case B: UI focus shifts into the masked right half while waiting for the delayed native
        // snapshot before char 2. Explicit synchronization ensures char 2's initial observation
        // sees the unshifted field and only the post-wait UI revalidation sees the masked shift.
        {
            let (_dir, _stop, mut session) = super::session(Mode::Run);
            session.procedure.remove_step(0).unwrap();

            struct UiShiftGate {
                state: Mutex<(bool, Option<std::time::Instant>, bool)>, // (char2_observed, wait_after, shutdown)
                cv: Condvar,
            }
            let ui_gate = Arc::new(UiShiftGate { state: Mutex::new((false, None, false)), cv: Condvar::new() });
            let shift_ui = Arc::new(AtomicBool::new(false));
            let armed = Arc::new(AtomicBool::new(false));
            let saw_unshifted_char2 = Arc::new(AtomicBool::new(false));
            let saw_shifted_after_wait = Arc::new(AtomicBool::new(false));
            let windows = Arc::new(Mutex::new(vec![tracked_window(
                1,
                "org.example.Orders",
                "Orders",
                WindowRect::new(0, 0, 800, 600),
                true,
                1,
            )]));

            struct ShiftUiDuringQueryTracker {
                windows: Arc<Mutex<Vec<WindowInfo>>>,
                armed: Arc<AtomicBool>,
                shift_ui: Arc<AtomicBool>,
                ui_gate: Arc<UiShiftGate>,
            }
            impl WindowTracker for ShiftUiDuringQueryTracker {
                fn capability(&self) -> WindowTrackingCapability {
                    WindowTrackingCapability::Full
                }
                fn query(&self) -> Result<WindowQuery, String> {
                    if self.armed.load(Ordering::SeqCst) && !self.shift_ui.load(Ordering::SeqCst) {
                        let wait_after = {
                            let mut guard = self.ui_gate.state.lock().unwrap();
                            while !(guard.0 && guard.1.is_some()) && !guard.2 {
                                let (g, timeout) = self.ui_gate.cv.wait_timeout(guard, Duration::from_secs(2)).unwrap();
                                guard = g;
                                if timeout.timed_out() {
                                    break;
                                }
                            }
                            guard.1
                        };
                        if let Some(after) = wait_after {
                            let now = std::time::Instant::now();
                            if now < after {
                                std::thread::sleep(after - now);
                            }
                            self.shift_ui.store(true, Ordering::SeqCst);
                        }
                    }
                    Ok(WindowQuery {
                        taken_at: std::time::Instant::now(),
                        capability: WindowTrackingCapability::Full,
                        windows: self.windows.lock().unwrap().clone(),
                        shown_workspaces: Vec::new(),
                        focus_known: true,
                        popups_known: true,
                    })
                }
            }

            session.privacy = policy_options(
                mask_right_half_policy(),
                Some(TestTracker::new({
                    let (windows, armed, shift_ui, ui_gate) =
                        (Arc::clone(&windows), Arc::clone(&armed), Arc::clone(&shift_ui), Arc::clone(&ui_gate));
                    move || {
                        Ok(Box::new(ShiftUiDuringQueryTracker {
                            windows: Arc::clone(&windows),
                            armed: Arc::clone(&armed),
                            shift_ui: Arc::clone(&shift_ui),
                            ui_gate: Arc::clone(&ui_gate),
                        }))
                    }
                })),
            );

            struct ShiftOnFlagObserver {
                armed: Arc<AtomicBool>,
                shift_ui: Arc<AtomicBool>,
                ui_gate: Arc<UiShiftGate>,
                saw_unshifted_char2: Arc<AtomicBool>,
                saw_shifted_after_wait: Arc<AtomicBool>,
            }
            impl Observer for ShiftOnFlagObserver {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    let shifted = if self.armed.load(Ordering::SeqCst)
                        && !self.saw_unshifted_char2.swap(true, Ordering::SeqCst)
                    {
                        assert!(
                            !self.shift_ui.load(Ordering::SeqCst),
                            "UI shift must not happen before char 2's initial observation"
                        );
                        {
                            let mut guard = self.ui_gate.state.lock().unwrap();
                            guard.0 = true;
                            self.ui_gate.cv.notify_all();
                        }
                        false
                    } else {
                        let shifted = self.shift_ui.load(Ordering::SeqCst);
                        if shifted {
                            self.saw_shifted_after_wait.store(true, Ordering::SeqCst);
                        }
                        shifted
                    };
                    let mut allowed = control("textbox", "Filename");
                    allowed.x = 50;
                    allowed.y = 200;
                    allowed.focused = !shifted;
                    let controls = if !shifted {
                        vec![allowed]
                    } else {
                        let mut masked = control("textbox", "SecretNotes");
                        masked.x = 530;
                        masked.y = 200;
                        masked.focused = true;
                        vec![allowed, masked]
                    };
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls,
                    })
                }
            }

            struct ArmFlagInput {
                inner: RealGatedInput,
                armed: Arc<AtomicBool>,
                ui_gate: Arc<UiShiftGate>,
            }
            impl Input for ArmFlagInput {
                fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                    self.inner.display()
                }
                fn enforces_privacy(&self) -> bool {
                    self.inner.enforces_privacy()
                }
                fn needs_windows(&self, check_focus: bool) -> bool {
                    self.inner.needs_windows(check_focus)
                }
                fn windows_taken_at(&self) -> Option<std::time::Instant> {
                    self.inner.windows_taken_at()
                }
                fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                    self.inner.check_screen()
                }
                fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                    self.inner.check_target(rect, check_focus)
                }
                async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                    if self.armed.load(Ordering::SeqCst) {
                        let mut guard = self.ui_gate.state.lock().unwrap();
                        if guard.1.is_none() {
                            guard.1 = Some(after);
                            self.ui_gate.cv.notify_all();
                        }
                    }
                    self.inner.wait_for_windows(after, cancel).await
                }
                async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                    let is_text = command.kind == CommandKind::Text;
                    self.inner.send(command, cancel).await?;
                    if is_text {
                        self.armed.store(true, Ordering::SeqCst);
                    }
                    Ok(())
                }
                async fn shutdown(&self) -> Result<()> {
                    {
                        let mut guard = self.ui_gate.state.lock().unwrap();
                        guard.2 = true;
                        self.ui_gate.cv.notify_all();
                    }
                    self.inner.shutdown().await
                }
            }

            let sent = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(AtomicBool::new(false));
            let mut screen = ShiftOnFlagObserver {
                armed: Arc::clone(&armed),
                shift_ui: Arc::clone(&shift_ui),
                ui_gate: Arc::clone(&ui_gate),
                saw_unshifted_char2: Arc::clone(&saw_unshifted_char2),
                saw_shifted_after_wait: Arc::clone(&saw_shifted_after_wait),
            };
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown, armed, ui_gate) =
                        (Arc::clone(&sent), Arc::clone(&shutdown), Arc::clone(&armed), Arc::clone(&ui_gate));
                    move |overlay, private_text, privacy| async move {
                        let inner =
                            RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                        Ok(ArmFlagInput { inner, armed, ui_gate })
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "blocked_by_privacy_policy:masked_region");
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1, "UI shift during window wait must block char 2: {sent:?}");
            assert!(saw_unshifted_char2.load(Ordering::SeqCst), "char 2 initial observation must see unshifted field");
            assert!(
                saw_shifted_after_wait.load(Ordering::SeqCst),
                "post-wait UI revalidation must observe the shifted masked field"
            );
            assert!(shutdown.load(Ordering::SeqCst));
        }

        // Case C: Region-only policy where tracker stalls past the bounded staleness deadline
        // after char 1 must fail closed with window_tracking_unavailable, and cancellation during
        // the wait aborts promptly without sending char 2.
        for cancel_during_wait in [false, true] {
            let (_dir, stop, mut session) = super::session(Mode::Run);
            session.procedure.remove_step(0).unwrap();

            let frozen_at: Arc<Mutex<Option<std::time::Instant>>> = Arc::new(Mutex::new(None));
            struct StallingRegionTracker {
                frozen_at: Arc<Mutex<Option<std::time::Instant>>>,
            }
            impl WindowTracker for StallingRegionTracker {
                fn capability(&self) -> WindowTrackingCapability {
                    WindowTrackingCapability::Full
                }
                fn query(&self) -> Result<WindowQuery, String> {
                    let taken_at = self.frozen_at.lock().unwrap().unwrap_or_else(std::time::Instant::now);
                    Ok(WindowQuery {
                        taken_at,
                        capability: WindowTrackingCapability::Full,
                        windows: vec![tracked_window(
                            1,
                            "org.example.Orders",
                            "Orders",
                            WindowRect::new(0, 0, 400, 600),
                            true,
                            1,
                        )],
                        shown_workspaces: Vec::new(),
                        focus_known: true,
                        popups_known: true,
                    })
                }
            }
            session.privacy = policy_options(
                mask_right_half_policy(),
                Some(TestTracker::new({
                    let frozen_at = Arc::clone(&frozen_at);
                    move || Ok(Box::new(StallingRegionTracker { frozen_at: Arc::clone(&frozen_at) }))
                })),
            );

            struct StaticAllowedObserver;
            impl Observer for StaticAllowedObserver {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    let mut field = control("textbox", "Filename");
                    field.x = 50;
                    field.y = 200;
                    field.focused = true;
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls: vec![field],
                    })
                }
            }

            struct FreezeAfterFirstCharInput {
                inner: RealGatedInput,
                frozen_at: Arc<Mutex<Option<std::time::Instant>>>,
                stop: Option<watch::Sender<bool>>,
                cancel_started: Arc<Mutex<Option<std::time::Instant>>>,
            }
            impl Input for FreezeAfterFirstCharInput {
                fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                    self.inner.display()
                }
                fn enforces_privacy(&self) -> bool {
                    self.inner.enforces_privacy()
                }
                fn needs_windows(&self, check_focus: bool) -> bool {
                    self.inner.needs_windows(check_focus)
                }
                fn windows_taken_at(&self) -> Option<std::time::Instant> {
                    self.inner.windows_taken_at()
                }
                fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                    self.inner.check_screen()
                }
                fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                    self.inner.check_target(rect, check_focus)
                }
                async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                    self.inner.wait_for_windows(after, cancel).await
                }
                async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                    let is_text = command.kind == CommandKind::Text;
                    self.inner.send(command, cancel).await?;
                    if is_text {
                        *self.frozen_at.lock().unwrap() = Some(std::time::Instant::now() - Duration::from_secs(1));
                        if let Some(stop) = self.stop.clone() {
                            *self.cancel_started.lock().unwrap() = Some(std::time::Instant::now());
                            tokio::spawn(async move {
                                tokio::time::sleep(Duration::from_millis(30)).await;
                                let _ = stop.send(true);
                            });
                        }
                    }
                    Ok(())
                }
                async fn shutdown(&self) -> Result<()> {
                    self.inner.shutdown().await
                }
            }

            let sent = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(AtomicBool::new(false));
            let cancel_started: Arc<Mutex<Option<std::time::Instant>>> = Arc::new(Mutex::new(None));
            let mut screen = StaticAllowedObserver;
            let started = std::time::Instant::now();
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown, frozen_at, stop, cancel_started) = (
                        Arc::clone(&sent),
                        Arc::clone(&shutdown),
                        Arc::clone(&frozen_at),
                        cancel_during_wait.then(|| stop.clone()),
                        Arc::clone(&cancel_started),
                    );
                    move |overlay, private_text, privacy| async move {
                        let inner =
                            RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                        Ok(FreezeAfterFirstCharInput { inner, frozen_at, stop, cancel_started })
                    }
                })
                .await
                .unwrap_err();
            if cancel_during_wait {
                assert_eq!(err.to_string(), "procedure cancelled");
                let elapsed = cancel_started.lock().unwrap().expect("cancel timer armed after char 1").elapsed();
                assert!(
                    elapsed < Duration::from_millis(500),
                    "cancellation during delayed focus wait must be prompt: {elapsed:?}"
                );
            } else {
                assert_eq!(err.to_string(), "blocked_by_privacy_policy:window_tracking_unavailable");
                assert!(
                    started.elapsed() < Duration::from_secs(3),
                    "stalled focus refresh must fail closed within bounded deadline: {:?}",
                    started.elapsed()
                );
            }
            let sent = sent.lock().unwrap();
            assert_eq!(sent.len(), 1, "stalled/cancelled refresh must not send char 2: {sent:?}");
            assert!(shutdown.load(Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn click_into_another_window_then_type_waits_for_native_focus_refresh() {
        let (_dir, _stop, mut session) = super::session(Mode::Run);
        fs::remove_file(&session.values["output"]).unwrap();
        let output_path = session.values["output"].clone();
        // Keep the typed value short so char-by-char re-observation completes quickly.
        let short_output = std::path::Path::new(&output_path).with_file_name("o");
        session.values.insert("output".into(), short_output.display().to_string());

        let windows = Arc::new(Mutex::new(vec![
            tracked_window(1, "org.example.Orders", "Orders", WindowRect::new(0, 0, 400, 600), true, 1),
            tracked_window(2, "org.example.SaveDialog", "Save", WindowRect::new(400, 0, 400, 600), false, 2),
        ]));
        // Default no-rule policy with a Full-geometry window tracker.
        session.privacy = policy_options(
            PrivacyPolicy::default(),
            Some(tracker_factory(Arc::clone(&windows), Arc::new(Mutex::new(None)))),
        );

        let mut btn = export();
        btn.x = 50;
        btn.y = 50;
        let mut dlg = dialog();
        dlg.x = 450;
        dlg.y = 100;
        let mut field = control("textbox", "Filename");
        field.x = 450;
        field.y = 200;
        field.focused = true;

        struct CrossWindowObserver {
            clicked: Arc<std::sync::atomic::AtomicBool>,
            btn: Control,
            dlg: Control,
            field: Control,
        }
        impl Observer for CrossWindowObserver {
            async fn snapshot(&mut self) -> Option<Snapshot> {
                let controls = if !self.clicked.load(std::sync::atomic::Ordering::SeqCst) {
                    vec![Control { role: self.btn.role.clone(), name: self.btn.name.clone(), ..self.btn }]
                } else {
                    vec![
                        Control { role: self.dlg.role.clone(), name: self.dlg.name.clone(), ..self.dlg },
                        Control { role: self.field.role.clone(), name: self.field.name.clone(), ..self.field },
                    ]
                };
                Some(Snapshot {
                    scope: SCOPE.into(),
                    display: display(),
                    coordinate_space: DisplayCoordinateSpace::Physical,
                    controls,
                })
            }
        }

        struct CrossWindowClickInput {
            inner: RealGatedInput,
            windows: Arc<Mutex<Vec<WindowInfo>>>,
            clicked: Arc<std::sync::atomic::AtomicBool>,
            typed: Arc<Mutex<String>>,
            target_file: String,
        }
        impl Input for CrossWindowClickInput {
            fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                self.inner.display()
            }
            fn enforces_privacy(&self) -> bool {
                self.inner.enforces_privacy()
            }
            fn needs_windows(&self, check_focus: bool) -> bool {
                self.inner.needs_windows(check_focus)
            }
            fn windows_taken_at(&self) -> Option<std::time::Instant> {
                self.inner.windows_taken_at()
            }
            fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                self.inner.check_screen()
            }
            fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                self.inner.check_target(rect, check_focus)
            }
            async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                self.inner.wait_for_windows(after, cancel).await
            }
            async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                let kind = command.kind.clone();
                let text = command.text.clone();
                self.inner.send(command, cancel).await?;
                if kind == CommandKind::Click {
                    // Clicking opens/focuses Window 2 immediately; WindowRefresh publishes the new
                    // native focus on its next 125ms tick.
                    {
                        let mut guard = self.windows.lock().unwrap();
                        guard[0].is_focused = false;
                        guard[1].is_focused = true;
                    }
                    self.clicked.store(true, std::sync::atomic::Ordering::SeqCst);
                } else if kind == CommandKind::Text
                    && let Some(piece) = text
                {
                    let mut typed = self.typed.lock().unwrap();
                    typed.push_str(&piece);
                    if *typed == self.target_file {
                        fs::write(&self.target_file, GOOD)?;
                    }
                }
                Ok(())
            }
            async fn shutdown(&self) -> Result<()> {
                self.inner.shutdown().await
            }
        }

        let clicked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let typed = Arc::new(Mutex::new(String::new()));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let target_file = short_output.display().to_string();
        let mut screen = CrossWindowObserver { clicked: Arc::clone(&clicked), btn, dlg, field };
        session
            .execute(&mut screen, |_| {}, async { true }, {
                let (sent, shutdown, windows, clicked, typed, target_file) = (
                    Arc::clone(&sent),
                    Arc::clone(&shutdown),
                    Arc::clone(&windows),
                    Arc::clone(&clicked),
                    Arc::clone(&typed),
                    target_file.clone(),
                );
                move |overlay, private_text, privacy| async move {
                    let inner =
                        RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                    Ok(CrossWindowClickInput { inner, windows, clicked, typed, target_file })
                }
            })
            .await
            .expect("step 2 typing must wait for the post-click native focus refresh instead of aborting");
        assert_eq!(*typed.lock().unwrap(), target_file);
        assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn same_window_field_focus_shift_during_window_wait_sends_zero_text() {
        // Native focus is initially on Window 1 while the observer reports `Filename` focused in
        // Window 2, triggering `wait_for_windows`. During that wait, native focus moves to Window 2
        // (so containment passes) while intra-window focus shifts to a different field in Window 2
        // (both an unmasked field and a masked field). Zero text may be sent in either case.
        for shift_to_masked in [false, true] {
            let (_dir, _stop, mut session) = super::session(Mode::Run);
            session.procedure.remove_step(0).unwrap();

            let windows = Arc::new(Mutex::new(vec![
                tracked_window(1, "org.example.Orders", "Orders", WindowRect::new(0, 0, 400, 600), true, 1),
                tracked_window(2, "org.example.SaveDialog", "Save", WindowRect::new(400, 0, 400, 600), false, 2),
            ]));
            let policy = if shift_to_masked {
                PrivacyPolicy {
                    regions: vec![RegionMask {
                        id: "lower-right".into(),
                        label: REGION_LABEL.into(),
                        kind: RegionKind::Exclude,
                        display: None,
                        rect: NormalizedRect::new(0.5, 0.5, 0.5, 0.5).unwrap(),
                        enabled: true,
                        scope: RuleScope::Persistent,
                    }],
                    ..PrivacyPolicy::default()
                }
            } else {
                PrivacyPolicy::default()
            };
            session.privacy =
                policy_options(policy, Some(tracker_factory(Arc::clone(&windows), Arc::new(Mutex::new(None)))));

            let mut target_focused = control("textbox", "Filename");
            target_focused.x = 450;
            target_focused.y = 100;
            target_focused.focused = true;

            let mut target_unfocused = control("textbox", "Filename");
            target_unfocused.x = 450;
            target_unfocused.y = 100;
            target_unfocused.focused = false;

            let mut other_focused = control("textbox", if shift_to_masked { "SecretNotes" } else { "OtherField" });
            other_focused.x = 450;
            other_focused.y = if shift_to_masked { 350 } else { 200 };
            other_focused.focused = true;

            struct ShiftDuringWaitInput {
                inner: RealGatedInput,
                windows: Arc<Mutex<Vec<WindowInfo>>>,
            }
            impl Input for ShiftDuringWaitInput {
                fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                    self.inner.display()
                }
                fn enforces_privacy(&self) -> bool {
                    self.inner.enforces_privacy()
                }
                fn needs_windows(&self, check_focus: bool) -> bool {
                    self.inner.needs_windows(check_focus)
                }
                fn windows_taken_at(&self) -> Option<std::time::Instant> {
                    self.inner.windows_taken_at()
                }
                fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                    self.inner.check_screen()
                }
                fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                    self.inner.check_target(rect, check_focus)
                }
                async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                    // Simulate native focus arriving on Window 2 during the settle wait.
                    {
                        let mut guard = self.windows.lock().unwrap();
                        guard[0].is_focused = false;
                        guard[1].is_focused = true;
                    }
                    self.inner.wait_for_windows(after, cancel).await
                }
                async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                    self.inner.send(command, cancel).await
                }
                async fn shutdown(&self) -> Result<()> {
                    self.inner.shutdown().await
                }
            }

            let mut screen = Screen([vec![target_focused], vec![target_unfocused, other_focused]].into());
            let sent = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown, windows) = (Arc::clone(&sent), Arc::clone(&shutdown), Arc::clone(&windows));
                    move |overlay, private_text, privacy| async move {
                        let inner =
                            RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                        Ok(ShiftDuringWaitInput { inner, windows })
                    }
                })
                .await
                .unwrap_err();
            if shift_to_masked {
                assert_eq!(err.to_string(), "blocked_by_privacy_policy:masked_region");
            } else {
                assert!(err.to_string().contains("text target lacks unique focus"), "{err}");
            }
            assert!(sent.lock().unwrap().is_empty(), "zero text may be sent when field focus shifts during wait");
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn ui_visible_evidence_waits_for_post_action_window_snapshot_and_blocks_new_denied_dialog() {
        let (_dir, _stop, mut session) = super::session(Mode::Run);
        fs::remove_file(&session.values["output"]).unwrap();

        // Deny rule matches the title of the dialog that opens after clicking Export.
        let policy = PrivacyPolicy {
            app_rules: vec![AppRule {
                enabled: true,
                id: "deny-secret-dialog".into(),
                label: "SecretDialogRule".into(),
                mode: RuleMode::Deny,
                matcher: AppMatch { title_glob: Some("*Vault Export*".into()), ..AppMatch::default() },
                scope: RuleScope::Persistent,
            }],
            ..PrivacyPolicy::default()
        };
        let windows = Arc::new(Mutex::new(vec![tracked_window(
            1,
            "org.example.Orders",
            "Orders",
            WindowRect::new(0, 0, 800, 600),
            true,
            1,
        )]));
        session.privacy =
            policy_options(policy, Some(tracker_factory(Arc::clone(&windows), Arc::new(Mutex::new(None)))));

        struct DeniedDialogObserver {
            clicked: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Observer for DeniedDialogObserver {
            async fn snapshot(&mut self) -> Option<Snapshot> {
                let controls = if !self.clicked.load(std::sync::atomic::Ordering::SeqCst) {
                    vec![export()]
                } else {
                    vec![dialog()]
                };
                Some(Snapshot {
                    scope: SCOPE.into(),
                    display: display(),
                    coordinate_space: DisplayCoordinateSpace::Physical,
                    controls,
                })
            }
        }

        struct OpenDeniedDialogInput {
            inner: RealGatedInput,
            windows: Arc<Mutex<Vec<WindowInfo>>>,
            clicked: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Input for OpenDeniedDialogInput {
            fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                self.inner.display()
            }
            fn enforces_privacy(&self) -> bool {
                self.inner.enforces_privacy()
            }
            fn needs_windows(&self, check_focus: bool) -> bool {
                self.inner.needs_windows(check_focus)
            }
            fn windows_taken_at(&self) -> Option<std::time::Instant> {
                self.inner.windows_taken_at()
            }
            fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                self.inner.check_screen()
            }
            fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                self.inner.check_target(rect, check_focus)
            }
            async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                self.inner.wait_for_windows(after, cancel).await
            }
            async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                let is_click = command.kind == CommandKind::Click;
                self.inner.send(command, cancel).await?;
                if is_click {
                    // Opening the dialog immediately changes native window state (picked up on the
                    // next WindowRefresh tick) and the observer immediately reports the new dialog.
                    let mut guard = self.windows.lock().unwrap();
                    guard[0].is_focused = false;
                    guard.push(tracked_window(
                        2,
                        "org.example.Orders",
                        "Vault Export",
                        WindowRect::new(400, 0, 400, 600),
                        true,
                        2,
                    ));
                    self.clicked.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                Ok(())
            }
            async fn shutdown(&self) -> Result<()> {
                self.inner.shutdown().await
            }
        }

        let clicked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut screen = DeniedDialogObserver { clicked: Arc::clone(&clicked) };
        let err = session
            .execute(&mut screen, |_| {}, async { true }, {
                let (sent, shutdown, windows, clicked) =
                    (Arc::clone(&sent), Arc::clone(&shutdown), Arc::clone(&windows), Arc::clone(&clicked));
                move |overlay, private_text, privacy| async move {
                    let inner =
                        RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                    Ok(OpenDeniedDialogInput { inner, windows, clicked })
                }
            })
            .await
            .unwrap_err();
        assert_eq!(
            err.to_string(),
            "blocked_by_privacy_policy:denied_app",
            "step 1 UiVisible must wait for post-click native window reading and fail closed on newly opened denied dialog"
        );
        assert_eq!(sent.lock().unwrap().len(), 1, "only step 1 click ran; step 2 must never run");
        assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn stalled_tracker_fails_closed_and_cancels_promptly_during_window_wait() {
        // Case 1: Tracker stops producing fresh readings (returns stale `taken_at` / stalls) after
        // startup; `UiVisible` evidence fails closed with `window_tracking_unavailable`.
        {
            let (_dir, _stop, mut session) = super::session(Mode::Run);
            fs::remove_file(&session.values["output"]).unwrap();

            let policy = deny_vault_policy();
            let frozen_at = Arc::new(Mutex::new(None::<std::time::Instant>));
            let tracker_frozen = Arc::clone(&frozen_at);
            struct FreezingTracker {
                frozen_at: Arc<Mutex<Option<std::time::Instant>>>,
            }
            impl WindowTracker for FreezingTracker {
                fn capability(&self) -> WindowTrackingCapability {
                    WindowTrackingCapability::Full
                }
                fn query(&self) -> Result<WindowQuery, String> {
                    let taken_at = (*self.frozen_at.lock().unwrap()).unwrap_or_else(std::time::Instant::now);
                    Ok(WindowQuery {
                        taken_at,
                        capability: WindowTrackingCapability::Full,
                        windows: vec![tracked_window(
                            1,
                            "org.example.Orders",
                            "Orders",
                            WindowRect::new(0, 0, 800, 600),
                            true,
                            1,
                        )],
                        shown_workspaces: Vec::new(),
                        focus_known: true,
                        popups_known: true,
                    })
                }
            }
            session.privacy = policy_options(
                policy,
                Some(TestTracker::new(move || {
                    Ok(Box::new(FreezingTracker { frozen_at: Arc::clone(&tracker_frozen) }))
                })),
            );

            struct FreezeOnClickInput {
                inner: RealGatedInput,
                frozen_at: Arc<Mutex<Option<std::time::Instant>>>,
                clicked: Arc<std::sync::atomic::AtomicBool>,
            }
            impl Input for FreezeOnClickInput {
                fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                    self.inner.display()
                }
                fn enforces_privacy(&self) -> bool {
                    self.inner.enforces_privacy()
                }
                fn needs_windows(&self, check_focus: bool) -> bool {
                    self.inner.needs_windows(check_focus)
                }
                fn windows_taken_at(&self) -> Option<std::time::Instant> {
                    self.inner.windows_taken_at()
                }
                fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                    self.inner.check_screen()
                }
                fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                    self.inner.check_target(rect, check_focus)
                }
                async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                    self.inner.wait_for_windows(after, cancel).await
                }
                async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                    let is_click = command.kind == CommandKind::Click;
                    self.inner.send(command, cancel).await?;
                    if is_click {
                        // Freeze tracker timestamp before the click so no post-click reading arrives.
                        *self.frozen_at.lock().unwrap() = Some(std::time::Instant::now() - Duration::from_secs(1));
                        self.clicked.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    Ok(())
                }
                async fn shutdown(&self) -> Result<()> {
                    self.inner.shutdown().await
                }
            }

            struct PostClickDialogObserver {
                clicked: Arc<std::sync::atomic::AtomicBool>,
            }
            impl Observer for PostClickDialogObserver {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    let controls = if !self.clicked.load(std::sync::atomic::Ordering::SeqCst) {
                        vec![export()]
                    } else {
                        vec![dialog()]
                    };
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls,
                    })
                }
            }

            let clicked = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let sent = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut screen = PostClickDialogObserver { clicked: Arc::clone(&clicked) };
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown, frozen_at, clicked) =
                        (Arc::clone(&sent), Arc::clone(&shutdown), Arc::clone(&frozen_at), Arc::clone(&clicked));
                    move |overlay, private_text, privacy| async move {
                        let inner =
                            RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                        Ok(FreezeOnClickInput { inner, frozen_at, clicked })
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "blocked_by_privacy_policy:window_tracking_unavailable");
            assert_eq!(sent.lock().unwrap().len(), 1, "stalled tracker must not allow step 2");
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }

        // Case 2: Cancelling while waiting for a stalled tracker aborts promptly instead of waiting
        // for the full staleness deadline.
        {
            let (_dir, stop, mut session) = super::session(Mode::Run);
            fs::remove_file(&session.values["output"]).unwrap();

            let frozen_at = Arc::new(Mutex::new(None::<std::time::Instant>));
            let tracker_frozen = Arc::clone(&frozen_at);
            struct CancellingTracker {
                frozen_at: Arc<Mutex<Option<std::time::Instant>>>,
            }
            impl WindowTracker for CancellingTracker {
                fn capability(&self) -> WindowTrackingCapability {
                    WindowTrackingCapability::Full
                }
                fn query(&self) -> Result<WindowQuery, String> {
                    let taken_at = (*self.frozen_at.lock().unwrap()).unwrap_or_else(std::time::Instant::now);
                    Ok(WindowQuery {
                        taken_at,
                        capability: WindowTrackingCapability::Full,
                        windows: vec![tracked_window(
                            1,
                            "org.example.Orders",
                            "Orders",
                            WindowRect::new(0, 0, 800, 600),
                            true,
                            1,
                        )],
                        shown_workspaces: Vec::new(),
                        focus_known: true,
                        popups_known: true,
                    })
                }
            }
            session.privacy = policy_options(
                deny_vault_policy(),
                Some(TestTracker::new(move || {
                    Ok(Box::new(CancellingTracker { frozen_at: Arc::clone(&tracker_frozen) }))
                })),
            );

            struct CancelWaitInput {
                inner: RealGatedInput,
                frozen_at: Arc<Mutex<Option<std::time::Instant>>>,
                clicked: Arc<std::sync::atomic::AtomicBool>,
                stop: watch::Sender<bool>,
            }
            impl Input for CancelWaitInput {
                fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                    self.inner.display()
                }
                fn enforces_privacy(&self) -> bool {
                    self.inner.enforces_privacy()
                }
                fn needs_windows(&self, check_focus: bool) -> bool {
                    self.inner.needs_windows(check_focus)
                }
                fn windows_taken_at(&self) -> Option<std::time::Instant> {
                    self.inner.windows_taken_at()
                }
                fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                    self.inner.check_screen()
                }
                fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                    self.inner.check_target(rect, check_focus)
                }
                async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                    if self.clicked.load(std::sync::atomic::Ordering::SeqCst) {
                        let stop = self.stop.clone();
                        tokio::spawn(async move {
                            tokio::time::sleep(Duration::from_millis(30)).await;
                            let _ = stop.send(true);
                        });
                    }
                    self.inner.wait_for_windows(after, cancel).await
                }
                async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                    let is_click = command.kind == CommandKind::Click;
                    self.inner.send(command, cancel).await?;
                    if is_click {
                        *self.frozen_at.lock().unwrap() = Some(std::time::Instant::now() - Duration::from_secs(1));
                        self.clicked.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    Ok(())
                }
                async fn shutdown(&self) -> Result<()> {
                    self.inner.shutdown().await
                }
            }

            struct PostClickObserver {
                clicked: Arc<std::sync::atomic::AtomicBool>,
            }
            impl Observer for PostClickObserver {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    let controls = if !self.clicked.load(std::sync::atomic::Ordering::SeqCst) {
                        vec![export()]
                    } else {
                        vec![dialog()]
                    };
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls,
                    })
                }
            }

            let clicked = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let sent = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut screen = PostClickObserver { clicked: Arc::clone(&clicked) };
            let started = std::time::Instant::now();
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown, frozen_at, clicked, stop) = (
                        Arc::clone(&sent),
                        Arc::clone(&shutdown),
                        Arc::clone(&frozen_at),
                        Arc::clone(&clicked),
                        stop.clone(),
                    );
                    move |overlay, private_text, privacy| async move {
                        let inner =
                            RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                        Ok(CancelWaitInput { inner, frozen_at, clicked, stop })
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "procedure cancelled");
            assert!(
                started.elapsed() < Duration::from_millis(750),
                "cancellation during window wait must be bounded: {:?}",
                started.elapsed()
            );
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn type_preflights_whole_value_before_sending_first_character() {
        let (_dir, _stop, mut session) = super::session(Mode::Run);
        session.procedure.remove_step(0).unwrap();
        session.values.insert("output".into(), "café".into());
        let windows = Arc::new(Mutex::new(vec![tracked_window(
            1,
            "org.example.Orders",
            "Orders",
            WindowRect::new(0, 0, 800, 600),
            true,
            1,
        )]));
        session.privacy =
            policy_options(PrivacyPolicy::default(), Some(tracker_factory(windows, Arc::new(Mutex::new(None)))));

        struct AsciiOnlyInput {
            inner: RealGatedInput,
        }
        impl Input for AsciiOnlyInput {
            fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                self.inner.display()
            }
            fn enforces_privacy(&self) -> bool {
                self.inner.enforces_privacy()
            }
            fn needs_windows(&self, check_focus: bool) -> bool {
                self.inner.needs_windows(check_focus)
            }
            fn windows_taken_at(&self) -> Option<std::time::Instant> {
                self.inner.windows_taken_at()
            }
            fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                self.inner.check_screen()
            }
            fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                self.inner.check_target(rect, check_focus)
            }
            async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                self.inner.wait_for_windows(after, cancel).await
            }
            async fn validate_text(&self, text: &str, _cancel: &watch::Receiver<bool>) -> Result<()> {
                ensure!(text.is_ascii(), "desktop action failed");
                Ok(())
            }
            async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                self.inner.send(command, cancel).await
            }
            async fn shutdown(&self) -> Result<()> {
                self.inner.shutdown().await
            }
        }

        let mut field = control("textbox", "Filename");
        field.x = 50;
        field.y = 200;
        field.focused = true;
        let mut screen = Screen([vec![field]].into());
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let err = session
            .execute(&mut screen, |_| {}, async { true }, {
                let (sent, shutdown) = (Arc::clone(&sent), Arc::clone(&shutdown));
                move |overlay, private_text, privacy| async move {
                    let inner =
                        RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                    Ok(AsciiOnlyInput { inner })
                }
            })
            .await
            .unwrap_err();
        assert_eq!(err.to_string(), "desktop action failed");
        assert!(sent.lock().unwrap().is_empty(), "unsupported later character must reject before typing any prefix");
        assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn focus_shift_during_text_preflight_sends_zero_text() {
        for shift_to_masked in [false, true] {
            let (_dir, _stop, mut session) = super::session(Mode::Run);
            session.procedure.remove_step(0).unwrap();
            let windows = Arc::new(Mutex::new(vec![tracked_window(
                1,
                "org.example.Orders",
                "Orders",
                WindowRect::new(0, 0, 800, 600),
                true,
                1,
            )]));
            let policy = if shift_to_masked { mask_right_half_policy() } else { PrivacyPolicy::default() };
            session.privacy = policy_options(policy, Some(tracker_factory(windows, Arc::new(Mutex::new(None)))));

            let preflight_done = Arc::new(std::sync::atomic::AtomicBool::new(false));
            struct ShiftDuringPreflightObserver {
                preflight_done: Arc<std::sync::atomic::AtomicBool>,
                shift_to_masked: bool,
            }
            impl Observer for ShiftDuringPreflightObserver {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    let shifted = self.preflight_done.load(std::sync::atomic::Ordering::SeqCst);
                    let mut target = control("textbox", "Filename");
                    target.x = 50;
                    target.y = 200;
                    target.focused = !shifted;
                    let controls = if !shifted {
                        vec![target]
                    } else {
                        let mut other =
                            control("textbox", if self.shift_to_masked { "SecretNotes" } else { "OtherField" });
                        other.x = if self.shift_to_masked { 530 } else { 220 };
                        other.y = 200;
                        other.focused = true;
                        vec![target, other]
                    };
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls,
                    })
                }
            }

            struct ShiftDuringPreflightInput {
                inner: RealGatedInput,
                preflight_done: Arc<std::sync::atomic::AtomicBool>,
            }
            impl Input for ShiftDuringPreflightInput {
                fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                    self.inner.display()
                }
                fn enforces_privacy(&self) -> bool {
                    self.inner.enforces_privacy()
                }
                fn needs_windows(&self, check_focus: bool) -> bool {
                    self.inner.needs_windows(check_focus)
                }
                fn windows_taken_at(&self) -> Option<std::time::Instant> {
                    self.inner.windows_taken_at()
                }
                fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                    self.inner.check_screen()
                }
                fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                    self.inner.check_target(rect, check_focus)
                }
                async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                    self.inner.wait_for_windows(after, cancel).await
                }
                async fn validate_text(&self, _text: &str, _cancel: &watch::Receiver<bool>) -> Result<()> {
                    // Simulate intra-window focus moving to another control while preflight runs.
                    self.preflight_done.store(true, std::sync::atomic::Ordering::SeqCst);
                    Ok(())
                }
                async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                    self.inner.send(command, cancel).await
                }
                async fn shutdown(&self) -> Result<()> {
                    self.inner.shutdown().await
                }
            }

            let mut screen =
                ShiftDuringPreflightObserver { preflight_done: Arc::clone(&preflight_done), shift_to_masked };
            let sent = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown, preflight_done) =
                        (Arc::clone(&sent), Arc::clone(&shutdown), Arc::clone(&preflight_done));
                    move |overlay, private_text, privacy| async move {
                        let inner =
                            RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                        Ok(ShiftDuringPreflightInput { inner, preflight_done })
                    }
                })
                .await
                .unwrap_err();
            if shift_to_masked {
                assert_eq!(err.to_string(), "blocked_by_privacy_policy:masked_region");
            } else {
                assert!(err.to_string().contains("text target lacks unique focus"), "{err}");
            }
            assert!(sent.lock().unwrap().is_empty(), "zero text may be sent when focus shifts during preflight");
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn moved_target_during_initial_evidence_wait_is_revalidated_before_click() {
        #[derive(Clone, Copy)]
        enum Mutation {
            MoveAllowed,
            LoseOwnsCenter,
            MoveIntoMask,
        }
        for mutation in [Mutation::MoveAllowed, Mutation::LoseOwnsCenter, Mutation::MoveIntoMask] {
            let (_dir, _stop, mut session) = super::session(Mode::Run);
            fs::remove_file(&session.values["output"]).unwrap();
            let mut policy = deny_vault_policy();
            policy.regions.push(RegionMask {
                id: "right".into(),
                label: REGION_LABEL.into(),
                kind: RegionKind::Exclude,
                display: None,
                rect: NormalizedRect::new(0.5, 0.0, 0.5, 1.0).unwrap(),
                enabled: true,
                scope: RuleScope::Persistent,
            });
            let windows = Arc::new(Mutex::new(vec![tracked_window(
                1,
                "org.example.Orders",
                "Orders",
                WindowRect::new(0, 0, 800, 600),
                true,
                1,
            )]));
            session.privacy = policy_options(policy, Some(tracker_factory(windows, Arc::new(Mutex::new(None)))));

            let waited = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let clicked = Arc::new(std::sync::atomic::AtomicBool::new(false));

            struct MovingButtonObserver {
                waited: Arc<std::sync::atomic::AtomicBool>,
                clicked: Arc<std::sync::atomic::AtomicBool>,
                mutation: Mutation,
            }
            impl Observer for MovingButtonObserver {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    if self.clicked.load(std::sync::atomic::Ordering::SeqCst) {
                        let mut dlg = dialog();
                        dlg.x = 50;
                        dlg.y = 120;
                        return Some(Snapshot {
                            scope: SCOPE.into(),
                            display: display(),
                            coordinate_space: DisplayCoordinateSpace::Physical,
                            controls: vec![dlg],
                        });
                    }
                    let mut btn = export();
                    btn.x = 50;
                    btn.y = 50;
                    btn.owns_center = true;
                    if self.waited.load(std::sync::atomic::Ordering::SeqCst) {
                        match self.mutation {
                            Mutation::MoveAllowed => {
                                btn.x = 200;
                                btn.y = 180;
                            }
                            Mutation::LoseOwnsCenter => {
                                btn.owns_center = false;
                            }
                            Mutation::MoveIntoMask => {
                                btn.x = 530;
                                btn.y = 345;
                            }
                        }
                    }
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls: vec![btn],
                    })
                }
            }

            struct RecordingWaitInput {
                inner: RealGatedInput,
                waited: Arc<std::sync::atomic::AtomicBool>,
                clicked: Arc<std::sync::atomic::AtomicBool>,
            }
            impl Input for RecordingWaitInput {
                fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                    self.inner.display()
                }
                fn enforces_privacy(&self) -> bool {
                    self.inner.enforces_privacy()
                }
                fn needs_windows(&self, check_focus: bool) -> bool {
                    self.inner.needs_windows(check_focus)
                }
                fn windows_taken_at(&self) -> Option<std::time::Instant> {
                    self.inner.windows_taken_at()
                }
                fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                    self.inner.check_screen()
                }
                fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                    self.inner.check_target(rect, check_focus)
                }
                async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                    let did_wait = self.inner.wait_for_windows(after, cancel).await;
                    if did_wait {
                        self.waited.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    did_wait
                }
                async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                    let is_click = command.kind == CommandKind::Click;
                    self.inner.send(command, cancel).await?;
                    if is_click {
                        self.clicked.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    Ok(())
                }
                async fn shutdown(&self) -> Result<()> {
                    self.inner.shutdown().await
                }
            }

            let mut screen =
                MovingButtonObserver { waited: Arc::clone(&waited), clicked: Arc::clone(&clicked), mutation };
            let sent = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown, waited, clicked) =
                        (Arc::clone(&sent), Arc::clone(&shutdown), Arc::clone(&waited), Arc::clone(&clicked));
                    move |overlay, private_text, privacy| async move {
                        let inner =
                            RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                        Ok(RecordingWaitInput { inner, waited, clicked })
                    }
                })
                .await
                .unwrap_err();
            assert!(waited.load(std::sync::atomic::Ordering::SeqCst), "test must exercise initial evidence wait");
            let sent = sent.lock().unwrap();
            match mutation {
                Mutation::MoveAllowed => {
                    assert_eq!(sent.len(), 1);
                    assert_eq!(sent[0].x, Some(250.0));
                    assert_eq!(sent[0].y, Some(190.0));
                    assert!(err.to_string().contains("target missing"), "{err}");
                }
                Mutation::LoseOwnsCenter => {
                    assert!(err.to_string().contains("owns the click point"), "{err}");
                    assert!(sent.is_empty(), "must not click when target loses owns_center during wait");
                }
                Mutation::MoveIntoMask => {
                    assert_eq!(err.to_string(), "blocked_by_privacy_policy:masked_region");
                    assert!(sent.is_empty(), "must not click when target moves into a masked region during wait");
                }
            }
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }
    }

    #[tokio::test]
    async fn transiently_stale_window_snapshot_waits_for_fresh_reading_before_checking_privacy() {
        let (_dir, _stop, mut session) = super::session(Mode::Run);
        fs::remove_file(&session.values["output"]).unwrap();

        // Tracker emits a fresh startup reading (passes bind_for_procedure), then a transiently
        // stale reading (>500ms old) on the next tick, then fresh readings again.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let tracker_calls = Arc::clone(&calls);
        struct TransientStaleTracker {
            calls: Arc<std::sync::atomic::AtomicUsize>,
        }
        impl WindowTracker for TransientStaleTracker {
            fn capability(&self) -> WindowTrackingCapability {
                WindowTrackingCapability::Full
            }
            fn query(&self) -> Result<WindowQuery, String> {
                let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let taken_at =
                    if n == 1 { std::time::Instant::now() - Duration::from_secs(2) } else { std::time::Instant::now() };
                Ok(WindowQuery {
                    taken_at,
                    capability: WindowTrackingCapability::Full,
                    windows: vec![tracked_window(
                        1,
                        "org.example.Orders",
                        "Orders",
                        WindowRect::new(0, 0, 800, 600),
                        true,
                        1,
                    )],
                    shown_workspaces: Vec::new(),
                    focus_known: true,
                    popups_known: true,
                })
            }
        }
        session.privacy = policy_options(
            deny_vault_policy(),
            Some(TestTracker::new(move || Ok(Box::new(TransientStaleTracker { calls: Arc::clone(&tracker_calls) })))),
        );

        let clicked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct WaitForStaleObserver {
            calls: Arc<std::sync::atomic::AtomicUsize>,
            clicked: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Observer for WaitForStaleObserver {
            async fn snapshot(&mut self) -> Option<Snapshot> {
                if self.clicked.load(std::sync::atomic::Ordering::SeqCst) {
                    let mut dlg = dialog();
                    dlg.x = 50;
                    dlg.y = 120;
                    return Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls: vec![dlg],
                    });
                }
                // Wait until the tracker has published the transiently stale snapshot (call #1)
                // before returning the first observation.
                while self.calls.load(std::sync::atomic::Ordering::SeqCst) < 2 {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                let mut btn = export();
                btn.x = 50;
                btn.y = 50;
                Some(Snapshot {
                    scope: SCOPE.into(),
                    display: display(),
                    coordinate_space: DisplayCoordinateSpace::Physical,
                    controls: vec![btn],
                })
            }
        }

        struct MarkClickInput {
            inner: RealGatedInput,
            clicked: Arc<std::sync::atomic::AtomicBool>,
        }
        impl Input for MarkClickInput {
            fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                self.inner.display()
            }
            fn enforces_privacy(&self) -> bool {
                self.inner.enforces_privacy()
            }
            fn needs_windows(&self, check_focus: bool) -> bool {
                self.inner.needs_windows(check_focus)
            }
            fn windows_taken_at(&self) -> Option<std::time::Instant> {
                self.inner.windows_taken_at()
            }
            fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                self.inner.check_screen()
            }
            fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                self.inner.check_target(rect, check_focus)
            }
            async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                self.inner.wait_for_windows(after, cancel).await
            }
            async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                let is_click = command.kind == CommandKind::Click;
                self.inner.send(command, cancel).await?;
                if is_click {
                    self.clicked.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                Ok(())
            }
            async fn shutdown(&self) -> Result<()> {
                self.inner.shutdown().await
            }
        }

        let mut screen = WaitForStaleObserver { calls: Arc::clone(&calls), clicked: Arc::clone(&clicked) };
        let sent = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let err = session
            .execute(&mut screen, |_| {}, async { true }, {
                let (sent, shutdown, clicked) = (Arc::clone(&sent), Arc::clone(&shutdown), Arc::clone(&clicked));
                move |overlay, private_text, privacy| async move {
                    let inner =
                        RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                    Ok(MarkClickInput { inner, clicked })
                }
            })
            .await
            .unwrap_err();
        // Step 1 waited for the fresh reading instead of aborting with window_tracking_unavailable,
        // sent the click, certified UiVisible, and then paused on Step 2 (no Filename control).
        assert_eq!(sent.lock().unwrap().len(), 1, "step 1 click must succeed after freshness wait");
        assert!(err.to_string().contains("target missing"), "{err}");
        assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[tokio::test]
    async fn disappearing_ui_evidence_during_window_wait_never_passes_from_stale_snapshot() {
        // Case 1: Final Check::UiVisible in Mode::Verify sees the dialog before ensure_windows_fresh
        // waits, then the dialog disappears during the wait. Verify must fail instead of passing.
        {
            let (_dir, _stop, mut session) = super::session(Mode::Verify);
            session
                .procedure
                .edit_checks()
                .insert(0, Check::UiVisible { target: Target { role: "dialog".into(), name: "Export orders".into() } });
            let windows = Arc::new(Mutex::new(vec![tracked_window(
                1,
                "org.example.Orders",
                "Orders",
                WindowRect::new(0, 0, 800, 600),
                true,
                1,
            )]));
            session.privacy =
                policy_options(deny_vault_policy(), Some(tracker_factory(windows, Arc::new(Mutex::new(None)))));

            let mut dlg = dialog();
            dlg.x = 50;
            dlg.y = 120;
            let mut screen = Screen([vec![dlg], vec![], vec![]].into());
            let mut lines = Vec::new();
            let err = session.execute(&mut screen, |s| lines.push(s), no_consent(), forbidden).await.unwrap_err();
            assert!(err.to_string().contains("verification incomplete or failed"), "{err}");
            assert!(lines[0].contains("failed"), "final UiVisible must not pass from pre-wait snapshot: {lines:?}");
        }

        // Case 2: Post-step Check::UiVisible sees the dialog before ensure_windows_fresh waits,
        // then the dialog disappears during the wait. Step 1 must NOT pass from stale evidence.
        {
            let (_dir, stop, mut session) = super::session(Mode::Run);
            fs::remove_file(&session.values["output"]).unwrap();
            let windows = Arc::new(Mutex::new(vec![tracked_window(
                1,
                "org.example.Orders",
                "Orders",
                WindowRect::new(0, 0, 800, 600),
                true,
                1,
            )]));
            session.privacy =
                policy_options(deny_vault_policy(), Some(tracker_factory(windows, Arc::new(Mutex::new(None)))));

            let clicked = Arc::new(std::sync::atomic::AtomicBool::new(false));
            struct VanishingDialogObserver {
                clicked: Arc<std::sync::atomic::AtomicBool>,
                post_click_calls: usize,
                stop: watch::Sender<bool>,
            }
            impl Observer for VanishingDialogObserver {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    if !self.clicked.load(std::sync::atomic::Ordering::SeqCst) {
                        let mut btn = export();
                        btn.x = 50;
                        btn.y = 50;
                        return Some(Snapshot {
                            scope: SCOPE.into(),
                            display: display(),
                            coordinate_space: DisplayCoordinateSpace::Physical,
                            controls: vec![btn],
                        });
                    }
                    self.post_click_calls += 1;
                    if self.post_click_calls == 1 {
                        let mut dlg = dialog();
                        dlg.x = 50;
                        dlg.y = 120;
                        return Some(Snapshot {
                            scope: SCOPE.into(),
                            display: display(),
                            coordinate_space: DisplayCoordinateSpace::Physical,
                            controls: vec![dlg],
                        });
                    }
                    if self.post_click_calls >= 3 {
                        let _ = self.stop.send(true);
                    }
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls: vec![],
                    })
                }
            }

            struct ClickFlagInput {
                inner: RealGatedInput,
                clicked: Arc<std::sync::atomic::AtomicBool>,
            }
            impl Input for ClickFlagInput {
                fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                    self.inner.display()
                }
                fn enforces_privacy(&self) -> bool {
                    self.inner.enforces_privacy()
                }
                fn needs_windows(&self, check_focus: bool) -> bool {
                    self.inner.needs_windows(check_focus)
                }
                fn windows_taken_at(&self) -> Option<std::time::Instant> {
                    self.inner.windows_taken_at()
                }
                fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                    self.inner.check_screen()
                }
                fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                    self.inner.check_target(rect, check_focus)
                }
                async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                    self.inner.wait_for_windows(after, cancel).await
                }
                async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                    let is_click = command.kind == CommandKind::Click;
                    self.inner.send(command, cancel).await?;
                    if is_click {
                        self.clicked.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    Ok(())
                }
                async fn shutdown(&self) -> Result<()> {
                    self.inner.shutdown().await
                }
            }

            let mut screen =
                VanishingDialogObserver { clicked: Arc::clone(&clicked), post_click_calls: 0, stop: stop.clone() };
            let sent = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let mut lines = Vec::new();
            let err = session
                .execute(&mut screen, |s| lines.push(s), async { true }, {
                    let (sent, shutdown, clicked) = (Arc::clone(&sent), Arc::clone(&shutdown), Arc::clone(&clicked));
                    move |overlay, private_text, privacy| async move {
                        let inner =
                            RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                        Ok(ClickFlagInput { inner, clicked })
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "procedure cancelled");
            assert!(
                !lines.iter().any(|l| l.contains("Step 1 passed")),
                "step 1 must not pass when UiVisible target vanished during window wait: {lines:?}"
            );
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }

        // Case 3: A denied window appears right after the first window wait finishes and the
        // refreshed UI moves the live Click target into that denied window. Stabilization must
        // pair the refreshed UI with a newer window reading and fail closed with `denied_app`.
        {
            let (_dir, _stop, mut session) = super::session(Mode::Run);
            fs::remove_file(&session.values["output"]).unwrap();
            let windows = Arc::new(Mutex::new(vec![tracked_window(
                1,
                "org.example.Orders",
                "Orders",
                WindowRect::new(0, 0, 800, 600),
                true,
                1,
            )]));
            session.privacy = policy_options(
                deny_vault_policy(),
                Some(tracker_factory(Arc::clone(&windows), Arc::new(Mutex::new(None)))),
            );

            let appeared = Arc::new(std::sync::atomic::AtomicBool::new(false));
            struct DeniedWindowAppearObserver {
                appeared: Arc<std::sync::atomic::AtomicBool>,
            }
            impl Observer for DeniedWindowAppearObserver {
                async fn snapshot(&mut self) -> Option<Snapshot> {
                    let mut btn = export();
                    if self.appeared.load(std::sync::atomic::Ordering::SeqCst) {
                        btn.x = 530;
                        btn.y = 345;
                    } else {
                        btn.x = 50;
                        btn.y = 50;
                    }
                    Some(Snapshot {
                        scope: SCOPE.into(),
                        display: display(),
                        coordinate_space: DisplayCoordinateSpace::Physical,
                        controls: vec![btn],
                    })
                }
            }

            struct SpawnDeniedAfterFirstWaitInput {
                inner: RealGatedInput,
                windows: Arc<Mutex<Vec<WindowInfo>>>,
                appeared: Arc<std::sync::atomic::AtomicBool>,
            }
            impl Input for SpawnDeniedAfterFirstWaitInput {
                fn display(&self) -> (&DisplayInfo, DisplayCoordinateSpace) {
                    self.inner.display()
                }
                fn enforces_privacy(&self) -> bool {
                    self.inner.enforces_privacy()
                }
                fn needs_windows(&self, check_focus: bool) -> bool {
                    self.inner.needs_windows(check_focus)
                }
                fn windows_taken_at(&self) -> Option<std::time::Instant> {
                    self.inner.windows_taken_at()
                }
                fn check_screen(&self) -> std::result::Result<(), BlockReason> {
                    self.inner.check_screen()
                }
                fn check_target(&self, rect: WindowRect, check_focus: bool) -> std::result::Result<(), BlockReason> {
                    self.inner.check_target(rect, check_focus)
                }
                async fn wait_for_windows(&self, after: std::time::Instant, cancel: &watch::Receiver<bool>) -> bool {
                    let did_wait = self.inner.wait_for_windows(after, cancel).await;
                    if did_wait && !self.appeared.swap(true, std::sync::atomic::Ordering::SeqCst) {
                        // Denied Vault window appears AFTER W1 was read, right before the refreshed
                        // UI moves the button into Vault's bounds.
                        self.windows.lock().unwrap().push(tracked_window(
                            2,
                            DENIED_APP,
                            DENIED_TITLE,
                            WindowRect::new(400, 0, 400, 600),
                            false,
                            2,
                        ));
                    }
                    did_wait
                }
                async fn send(&self, command: CommandBody, cancel: &watch::Receiver<bool>) -> Result<()> {
                    self.inner.send(command, cancel).await
                }
                async fn shutdown(&self) -> Result<()> {
                    self.inner.shutdown().await
                }
            }

            let mut screen = DeniedWindowAppearObserver { appeared: Arc::clone(&appeared) };
            let sent = Arc::new(Mutex::new(Vec::new()));
            let shutdown = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let err = session
                .execute(&mut screen, |_| {}, async { true }, {
                    let (sent, shutdown, windows, appeared) =
                        (Arc::clone(&sent), Arc::clone(&shutdown), Arc::clone(&windows), Arc::clone(&appeared));
                    move |overlay, private_text, privacy| async move {
                        let inner =
                            RealGatedInput::open(overlay, private_text, privacy, sent, shutdown, None, false).await?;
                        Ok(SpawnDeniedAfterFirstWaitInput { inner, windows, appeared })
                    }
                })
                .await
                .unwrap_err();
            assert_eq!(err.to_string(), "blocked_by_privacy_policy:denied_app");
            assert!(
                sent.lock().unwrap().is_empty(),
                "must never click a refreshed target inside a newly appeared denied window"
            );
            assert!(shutdown.load(std::sync::atomic::Ordering::SeqCst));
        }
    }
}
