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

fn forbidden(_: Arc<OverlayState>, _: bool) -> Result<&'static Driver> {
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
        let result = session
            .execute(
                &mut screen,
                |_| {},
                async { true },
                |_, private_text| {
                    assert!(private_text);
                    Ok(&driver)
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
        let error = session.execute(&mut screen, |_| {}, async { true }, |_, _| Ok(&driver)).await.unwrap_err();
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
    let result = session.execute(&mut screen, |s| lines.push(s), async { true }, |_, _| Ok(&driver)).await;
    assert!(result.is_err() && driver.shutdown.get());
    assert!(lines.last().unwrap().contains("Check 1 failed"));
}

#[tokio::test(start_paused = true)]
async fn stale_files_do_not_prove_a_live_or_validation_step_or_final_result() {
    let (_dir, _stop, mut session) = session(Mode::Run);
    let driver = Driver::default();
    let mut screen = Screen([vec![export()], vec![dialog()], vec![control("textbox", "Filename")]].into());
    let err = session.execute(&mut screen, |_| {}, async { true }, |_, _| Ok(&driver)).await.unwrap_err();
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
        let err =
            session.execute(&mut Once(Some(snapshot)), |_| {}, async { true }, |_, _| Ok(&driver)).await.unwrap_err();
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
        let err = session.execute(&mut screen, |_| {}, async { true }, |_, _| Ok(&driver)).await.unwrap_err();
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
        let err = session.execute(&mut screen, |_| {}, async { true }, |_, _| Ok(&driver)).await.unwrap_err();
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
