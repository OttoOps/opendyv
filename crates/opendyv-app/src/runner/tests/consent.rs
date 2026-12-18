use opendyv_platform::{
    AppMatch, AppRule, InputGateConfig, PrivacyPolicy, PrivacyProfile, RuleMode, RuleScope, WindowId, WindowInfo,
    WindowQuery, WindowRect, WindowTrackingCapability,
};

use super::*;

const TERMINAL: &str = "org.gnome.Terminal";
const EDITOR: &str = "org.example.Editor";
const MAIL: &str = "org.example.Mail";
const TERMINAL_ASK: &str = "Allow the next action to type into a terminal?";
const SWITCH_ASK: &str = "Allow the next action to switch to another app?";
const TITLE: &str = "synthetic title";

type Audit = (PrivacyAction, Option<String>, Option<String>);

#[derive(Debug, PartialEq)]
struct Asked {
    command_id: String,
    prompt: String,
    released: bool,
}

/// A stand-in for the window tracker: it publishes the desktop last shown again before each
/// command, as the tracker does between commands.
#[derive(Clone)]
struct Tracker {
    publisher: WindowSnapshotPublisher,
    shown: Arc<Mutex<Option<Vec<WindowInfo>>>>,
}

impl Tracker {
    fn show(&self, windows: Vec<WindowInfo>) {
        *self.shown.lock().unwrap() = Some(windows);
        self.refresh();
    }

    fn refresh(&self) {
        if let Some(windows) = self.shown.lock().unwrap().clone() {
            publish(&self.publisher, windows);
        }
    }
}

/// A dry-run executor behind the real input gate, counting the releases and approvals the
/// runner hands it.
struct Desk {
    exec: DesktopCommandExecutor,
    policy: PrivacyPolicyHandle,
    windows: Tracker,
    releases: Arc<AtomicUsize>,
    approvals: Mutex<Vec<usize>>,
    asked: Arc<Mutex<Vec<Asked>>>,
}

impl Desk {
    fn new(input_gates: InputGateConfig) -> Self {
        Self::guarding(PrivacyPolicy { input_gates, ..PrivacyPolicy::default() })
    }

    fn guarding(policy: PrivacyPolicy) -> Self {
        let windows = WindowSnapshotPublisher::new();
        let policy = PrivacyPolicyHandle::new(PrivacyProfile::Default, policy).unwrap();
        let provider = Arc::new(PrivacyMaskProvider::new(policy.clone()).with_windows(windows.clone()));
        let privacy = InputPrivacy { provider, max_snapshot_age: Duration::from_secs(60), settle: Duration::ZERO };
        let display = DisplayInfo {
            id: 0,
            name: "Synthetic".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: true,
        };
        let config =
            ExecutorConfig { dry_run: true, display, ghost: None, force_backend: None, privacy: Some(privacy) };
        Self {
            exec: DesktopCommandExecutor::new(config, Arc::default()).unwrap(),
            policy,
            windows: Tracker { publisher: windows, shown: Arc::default() },
            releases: Arc::default(),
            approvals: Mutex::default(),
            asked: Arc::default(),
        }
    }

    fn show(&self, windows: Vec<WindowInfo>) {
        self.windows.show(windows);
    }

    fn answering(&self, approve: Option<bool>) -> EventLoopConfig {
        let (asked, releases) = (Arc::clone(&self.asked), Arc::clone(&self.releases));
        let confirm: Option<ConfirmHandler> = approve.map(|approve| {
            Arc::new(move |request: ConfirmRequest| {
                assert!(matches!(request.source, ConfirmSource::Privacy));
                let released = releases.load(Ordering::SeqCst) > 0;
                asked.lock().unwrap().push(Asked { command_id: request.command_id, prompt: request.prompt, released });
                Box::pin(async move {
                    if approve {
                        ConfirmResponse::Approved
                    } else {
                        ConfirmResponse::Denied { reason: "declined".into() }
                    }
                }) as Pin<Box<dyn Future<Output = ConfirmResponse> + Send>>
            }) as ConfirmHandler
        });
        EventLoopConfig { confirm, quiet_stdout: true, ..Default::default() }
    }

    fn asked(&self) -> Vec<(String, String)> {
        let asked = self.asked.lock().unwrap();
        assert!(asked.iter().all(|asked| asked.released), "held input is released before each prompt: {asked:?}");
        asked.iter().map(|asked| (asked.command_id.clone(), asked.prompt.clone())).collect()
    }

    fn approvals(&self) -> Vec<usize> {
        self.approvals.lock().unwrap().clone()
    }

    async fn run(&self, config: EventLoopConfig, lines: &[&str]) -> Vec<CommandExecutionResult> {
        self.run_commands(config, lines.iter().map(|line| parse_dsl_line(line).unwrap()).collect()).await
    }

    async fn run_commands(&self, config: EventLoopConfig, bodies: Vec<CommandBody>) -> Vec<CommandExecutionResult> {
        let (tx, rx) = mpsc::channel(4);
        let (mut session, _closed) = FakeSession::new(rx);
        let updates = bodies.into_iter().enumerate().map(|(i, command)| ready_update(&format!("c{i}"), command));
        tx.try_send(commands(1, updates.collect())).unwrap();
        close_after_results(tx, session.results_watcher(), 1);
        tokio::time::timeout(
            Duration::from_secs(5),
            run_event_loop_with_config(
                &mut session,
                self,
                &OverlayState::new(),
                None,
                None,
                &mut mpsc::channel(1).1,
                &mut mpsc::channel(1).1,
                config,
                std::future::pending(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let mut sent = std::mem::take(&mut *session.sent_results.lock().unwrap());
        assert_eq!(sent.len(), 1);
        let results = sent.remove(0).1;
        let wire = format!("{results:?}");
        assert!(![TERMINAL, EDITOR, MAIL, TITLE].iter().any(|app| wire.contains(app)), "{wire}");
        results
    }
}

impl CommandRunner for Desk {
    async fn execute_cancellable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        cancellation: Option<&watch::Receiver<bool>>,
    ) -> CommandExecutionResult {
        self.exec.execute_cancellable(command_id, cmd, cancellation).await
    }

    async fn execute_confirmable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        cancellation: Option<&watch::Receiver<bool>>,
        approvals: &[InputApproval],
    ) -> InputOutcome {
        self.approvals.lock().unwrap().push(approvals.len());
        self.windows.refresh();
        self.exec.execute_confirmable(command_id, cmd, cancellation, approvals).await
    }

    async fn cancel_owned_input(&self) {
        self.exec.cancel_owned_input().await;
    }

    async fn release_all(&self) -> Result<(), PlatformError> {
        self.releases.fetch_add(1, Ordering::SeqCst);
        self.exec.release_all().await
    }

    fn block_detail(&self) -> BlockDetail {
        self.exec.block_detail()
    }
}

fn publish(publisher: &WindowSnapshotPublisher, windows: Vec<WindowInfo>) {
    publisher.publish_query(WindowQuery {
        taken_at: Instant::now(),
        capability: WindowTrackingCapability::Full,
        windows,
        focus_known: true,
        popups_known: true,
        shown_workspaces: Vec::new(),
    });
}

fn window(id: u64, app: &str, (x, y, width, height): (i32, i32, u32, u32)) -> WindowInfo {
    WindowInfo {
        id: WindowId(id),
        app_id: Some(app.into()),
        title: Some(TITLE.into()),
        bounds: WindowRect::new(x, y, width, height),
        z_index: id as u32,
        is_visible: true,
        ..WindowInfo::default()
    }
}

fn focused(window: WindowInfo) -> WindowInfo {
    WindowInfo { is_focused: true, ..window }
}

/// The editor spans 0..600 x 0..600, mail 700..1300 x 100..500 and the terminal 1400..1800 x 100..500.
fn desktop(focus: &str) -> Vec<WindowInfo> {
    [
        window(1, EDITOR, (0, 0, 600, 600)),
        window(2, MAIL, (700, 100, 600, 400)),
        window(3, TERMINAL, (1400, 100, 400, 400)),
    ]
    .into_iter()
    .map(|window| if window.app_id.as_deref() == Some(focus) { focused(window) } else { window })
    .collect()
}

fn gates(app_switch: bool, password_field: bool, terminal_type: bool) -> InputGateConfig {
    InputGateConfig {
        confirm_on_app_switch: app_switch,
        confirm_on_password_field: password_field,
        confirm_on_terminal_type: terminal_type,
        ..InputGateConfig::default()
    }
}

/// Keeps the privacy audit events a session writes.
fn auditing(config: EventLoopConfig) -> (EventLoopConfig, Arc<Mutex<Vec<Audit>>>) {
    let audits = Arc::<Mutex<Vec<Audit>>>::default();
    let sink = Arc::clone(&audits);
    let observe: Observer = Arc::new(move |event| {
        if let SessionEvent::PrivacyAudit { action, label, title, .. } = event {
            sink.lock().unwrap().push((action, label, title));
        }
    });
    (EventLoopConfig { observe: Some(observe), ..config }, audits)
}

fn ids(asks: &[(&str, &str)]) -> Vec<(String, String)> {
    asks.iter().map(|(id, prompt)| ((*id).into(), (*prompt).into())).collect()
}

#[track_caller]
fn ran(results: &[CommandExecutionResult], count: usize) {
    assert_eq!(results.len(), count, "{results:?}");
    for result in results {
        assert!(result.ok, "{result:?}");
        assert_eq!(result.output.as_deref(), Some("dry-run"), "{result:?}");
    }
}

#[track_caller]
fn refused(result: &CommandExecutionResult, code: &str) {
    assert!(!result.ok, "{result:?}");
    assert_eq!(result.error.as_deref(), Some(format!("blocked_by_privacy_policy:{code}").as_str()), "{result:?}");
}

#[tokio::test]
async fn terminal_typing_asks_the_session_hook_with_no_server_confirm_once_per_command() {
    let desk = Desk::new(gates(false, false, true));
    desk.show(desktop(TERMINAL));
    let lines = ["type ls", "press enter", "hotkey ctrl+shift+v", "hotkey ctrl+c"];
    let results = desk.run(desk.answering(Some(true)), &lines).await;
    ran(&results, 4);
    assert_eq!(desk.asked(), ids(&[("c0", TERMINAL_ASK), ("c1", TERMINAL_ASK), ("c2", TERMINAL_ASK)]));
    assert_eq!(desk.approvals(), [0, 1, 0, 1, 0, 1, 0]);
}

#[tokio::test]
async fn an_app_switch_asks_the_session_hook_for_the_new_app_and_not_again_after() {
    let desk = Desk::new(gates(true, false, false));
    desk.show(desktop(EDITOR));
    let results =
        desk.run(desk.answering(Some(true)), &["type a", "click 800,200", "click 900,300", "click 100,100"]).await;
    ran(&results, 4);
    assert_eq!(desk.asked(), ids(&[("c1", SWITCH_ASK), ("c3", SWITCH_ASK)]));
    assert_eq!(desk.approvals(), [0, 0, 1, 0, 0, 1]);
}

#[tokio::test]
async fn the_password_gate_fails_closed_without_asking_until_it_has_a_source() {
    let desk = Desk::new(gates(false, true, false));
    desk.show(desktop(EDITOR));
    let results = desk.run(desk.answering(Some(true)), &["type hunter2", "click 100,100"]).await;
    refused(&results[0], "mask_source_unavailable");
    assert_eq!(results[1].error.as_deref(), Some("skipped after earlier command failure"));
    assert!(desk.asked().is_empty());
}

#[tokio::test]
async fn a_declined_prompt_refuses_the_command_and_skips_the_rest() {
    let desk = Desk::new(gates(false, false, true));
    desk.show(desktop(TERMINAL));
    let results = desk.run(desk.answering(Some(false)), &["type rm -rf build", "type ls"]).await;
    refused(&results[0], "confirmation_denied");
    assert_eq!(results[1].error.as_deref(), Some("skipped after earlier command failure"));
    assert_eq!(desk.asked(), ids(&[("c0", TERMINAL_ASK)]));
    assert_eq!(desk.approvals(), [0]);
}

#[tokio::test]
async fn focus_that_moves_while_the_person_answers_voids_the_approval() {
    let desk = Desk::new(gates(false, false, true));
    desk.show(desktop(TERMINAL));
    let mut config = desk.answering(Some(true));
    let (answer, windows) = (config.confirm.take().unwrap(), desk.windows.clone());
    config.confirm = Some(Arc::new(move |request| {
        windows.show(desktop(EDITOR));
        answer(request)
    }));
    let results = desk.run(config, &["type rm -rf build"]).await;
    refused(&results[0], "confirmation_unavailable");
    assert_eq!(desk.asked(), ids(&[("c0", TERMINAL_ASK)]));
    assert_eq!(desk.approvals(), [0, 1]);
}

#[tokio::test]
async fn with_no_handler_and_no_terminal_the_gate_refuses_as_unavailable() {
    let desk = Desk::new(gates(true, false, true));
    desk.show(desktop(TERMINAL));
    let results = desk.run(desk.answering(None), &["type ls"]).await;
    refused(&results[0], "confirmation_unavailable");
    assert_eq!(desk.approvals(), [0]);
    assert!(desk.releases.load(Ordering::SeqCst) > 0);
}

#[tokio::test]
async fn a_dry_run_session_simulates_the_approval_without_asking() {
    let desk = Desk::new(gates(true, false, true));
    desk.show(desktop(TERMINAL));
    let config = EventLoopConfig { dry_run: true, ..desk.answering(Some(false)) };
    let results = desk.run(config, &["type ls"]).await;
    ran(&results, 1);
    assert!(desk.asked().is_empty());
    assert_eq!(desk.approvals(), [0, 1]);
}

#[tokio::test]
async fn the_terminal_prompt_names_the_app_and_takes_the_challenge_answer() {
    let desk = Desk::new(gates(false, false, true));
    desk.show(desktop(TERMINAL));
    let InputOutcome::Confirm(request) =
        desk.exec.execute_confirmable("c0", &parse_dsl_line("type ls").unwrap(), None, &[]).await
    else {
        panic!("the terminal gate asks");
    };
    let (handler, terminal) = local_confirm_prompts(&request);
    assert_eq!(handler, TERMINAL_ASK);
    assert_eq!(terminal, format!("Allow the next action to type into a terminal ({TERMINAL})?"));

    for approve in [true, false] {
        let desk = Desk::new(gates(false, false, true));
        desk.show(desktop(TERMINAL));
        let (tx, rx) = mpsc::channel(4);
        let (mut session, _closed) = FakeSession::new(rx);
        tx.try_send(commands(1, vec![ready_update("c0", parse_dsl_line("type ls").unwrap())])).unwrap();
        close_after_results(tx, session.results_watcher(), 1);
        let (stdin_tx, mut stdin) = mpsc::channel(4);
        let (challenges, mut challenge) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            let code = challenge.recv().await.unwrap();
            let answer = if approve { format!("y {code}") } else { "n".into() };
            stdin_tx.send(StdinLine::now(answer)).await.unwrap();
            std::future::pending::<()>().await;
        });
        let config = EventLoopConfig {
            interactive_stdin: true,
            quiet_stdout: true,
            confirm_observer: Some(challenges),
            ..Default::default()
        };
        tokio::time::timeout(
            Duration::from_secs(5),
            run_event_loop_with_config(
                &mut session,
                &desk,
                &OverlayState::new(),
                None,
                None,
                &mut mpsc::channel(1).1,
                &mut stdin,
                config,
                std::future::pending(),
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let results = &session.sent_results.lock().unwrap()[0].1;
        if approve {
            ran(results, 1);
        } else {
            refused(&results[0], "confirmation_denied");
        }
        assert_eq!(desk.approvals(), if approve { vec![0, 1] } else { vec![0] });
    }
}

#[tokio::test]
async fn a_declined_ask_is_audited_here_naming_the_window_only_when_turned_on() {
    for titles in [false, true] {
        let desk = Desk::new(gates(false, false, true));
        desk.show(desktop(TERMINAL));
        let (config, audits) = auditing(EventLoopConfig { audit_window_titles: titles, ..desk.answering(Some(false)) });
        let results = desk.run(config, &["type rm -rf build"]).await;
        refused(&results[0], "confirmation_denied");
        let title = titles.then(|| TITLE.to_owned());
        assert_eq!(
            *audits.lock().unwrap(),
            [
                (PrivacyAction::Asked(InputGate::ConfirmOnTerminalType), None, title.clone()),
                (PrivacyAction::Refused("confirmation_denied".into()), Some("confirm_on_terminal_type".into()), title),
            ]
        );
    }
}

#[tokio::test]
async fn an_approved_ask_is_audited_once_and_nothing_is_refused() {
    let desk = Desk::new(gates(true, false, false));
    desk.show(desktop(EDITOR));
    let (config, audits) = auditing(desk.answering(Some(true)));
    ran(&desk.run(config, &["type a", "click 800,200", "click 900,300"]).await, 3);
    assert_eq!(*audits.lock().unwrap(), [(PrivacyAction::Asked(InputGate::ConfirmOnAppSwitch), None, None)]);
}

fn deny_mail() -> PrivacyPolicy {
    let rule = AppRule {
        enabled: true,
        id: "mail".into(),
        label: "Inbox".into(),
        mode: RuleMode::Deny,
        matcher: AppMatch { app_id: Some(MAIL.into()), ..AppMatch::default() },
        scope: RuleScope::Persistent,
    };
    PrivacyPolicy { app_rules: vec![rule], ..PrivacyPolicy::default() }
}

#[tokio::test]
async fn a_refusal_by_rule_is_audited_with_the_rule_label_and_never_sent() {
    for titles in [false, true] {
        let desk = Desk::guarding(deny_mail());
        desk.show(desktop(EDITOR));
        let (config, audits) = auditing(EventLoopConfig { audit_window_titles: titles, ..desk.answering(Some(true)) });
        let results = desk.run(config, &["click 800,200"]).await;
        refused(&results[0], "denied_app");
        assert!(!format!("{results:?}").contains("Inbox"));
        let audit = (PrivacyAction::Refused("denied_app".into()), Some("Inbox".into()), titles.then(|| TITLE.into()));
        assert_eq!(*audits.lock().unwrap(), [audit]);
    }
}

#[tokio::test]
async fn a_refusal_with_no_window_to_name_is_audited_by_its_code_alone() {
    let desk = Desk::new(gates(false, false, false));
    desk.show(desktop(EDITOR));
    desk.policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
    let (config, audits) = auditing(EventLoopConfig { audit_window_titles: true, ..desk.answering(Some(true)) });
    refused(&desk.run(config, &["click 100,100"]).await[0], "curtain_active");
    assert_eq!(*audits.lock().unwrap(), [(PrivacyAction::Refused("curtain_active".into()), None, None)]);
}

#[test]
fn the_audit_line_names_the_title_only_when_given_one() {
    let refused = PrivacyAction::Refused("denied_app".into());
    let asked = PrivacyAction::Asked(InputGate::ConfirmOnTerminalType);
    let click = CommandKind::Click;
    assert_eq!(privacy_audit_line(&click, &refused, Some("Inbox"), None), "refused click: denied_app (Inbox)");
    assert_eq!(
        privacy_audit_line(&click, &refused, None, Some(TITLE)),
        format!("refused click: denied_app in \"{TITLE}\"")
    );
    assert_eq!(
        privacy_audit_line(&CommandKind::Text, &asked, None, None),
        "asking before text: confirm_on_terminal_type"
    );
}

#[tokio::test]
async fn an_ask_nobody_can_answer_is_audited_as_the_refusal_alone() {
    let unavailable =
        (PrivacyAction::Refused("confirmation_unavailable".into()), Some("confirm_on_terminal_type".into()));
    for config in [None, Some(EventLoopConfig { dry_run: true, ..Default::default() })] {
        let desk = Desk::new(gates(false, false, true));
        desk.show(desktop(TERMINAL));
        let dry_run = config.is_some();
        let answering = desk.answering(None);
        let (config, audits) = auditing(config.map_or(answering, |dry| EventLoopConfig { observe: None, ..dry }));
        let results = desk.run(config, &["type ls"]).await;
        let audits = audits.lock().unwrap().clone();
        if dry_run {
            ran(&results, 1);
            assert!(audits.is_empty(), "{audits:?}");
        } else {
            refused(&results[0], "confirmation_unavailable");
            assert_eq!(audits, [(unavailable.0.clone(), unavailable.1.clone(), None)]);
        }
    }
}

#[tokio::test]
async fn an_approval_voided_while_answering_is_audited_with_the_question_it_answered() {
    let desk = Desk::new(gates(false, false, true));
    desk.show(desktop(TERMINAL));
    let (mut config, audits) = auditing(EventLoopConfig { audit_window_titles: true, ..desk.answering(Some(true)) });
    let (answer, windows) = (config.confirm.take().unwrap(), desk.windows.clone());
    config.confirm = Some(Arc::new(move |request| {
        windows.show(desktop(EDITOR));
        answer(request)
    }));
    refused(&desk.run(config, &["type rm -rf build"]).await[0], "confirmation_unavailable");
    let gate = Some("confirm_on_terminal_type".to_owned());
    assert_eq!(
        *audits.lock().unwrap(),
        [
            (PrivacyAction::Asked(InputGate::ConfirmOnTerminalType), None, Some(TITLE.into())),
            (PrivacyAction::Refused("confirmation_unavailable".into()), gate, Some(TITLE.into())),
        ]
    );
}

#[tokio::test]
async fn a_question_cancelled_before_it_is_asked_is_not_audited_as_asked() {
    let desk = Desk::new(gates(false, false, true));
    desk.show(desktop(TERMINAL));
    let (config, audits) = auditing(desk.answering(Some(true)));
    let cancel = CommandBody::empty(CommandKind::CancelConfirmation);
    let results = desk.run_commands(config, vec![parse_dsl_line("type ls").unwrap(), cancel]).await;
    assert!(!results[0].ok, "{results:?}");
    assert_eq!(desk.asked(), ids(&[]));
    let audits = audits.lock().unwrap();
    assert!(!audits.iter().any(|(action, ..)| matches!(action, PrivacyAction::Asked(_))), "{audits:?}");
}

#[tokio::test]
async fn exec_prints_the_refusal_with_its_rule_label_and_no_title() {
    let desk = Desk::guarding(deny_mail());
    desk.show(desktop(EDITOR));
    let click = parse_dsl_line("click 800,200").unwrap();
    let result = desk.exec.execute("local-exec", &click).await;
    refused(&result, "denied_app");
    let line = refusal_line(&click.kind, &result, &desk.exec.block_detail());
    assert_eq!(line.as_deref(), Some("[privacy] refused click: denied_app (Inbox)"));
    desk.windows.refresh();
    let ran = desk.exec.execute("local-exec", &parse_dsl_line("click 100,100").unwrap()).await;
    assert!(ran.ok, "{ran:?}");
    assert_eq!(refusal_line(&click.kind, &ran, &desk.exec.block_detail()), None);
}

pub(crate) async fn send_refusals(observe: Observer) {
    for (command, code, approve) in [
        ("hotkey ctrl+q", "denied_hotkey", None),
        ("type x", "confirmation_denied", Some(false)),
        ("type x", "confirmation_unavailable", None),
        ("click 800,200", "denied_app", None),
    ] {
        let mut policy = deny_mail();
        policy.input_gates = gates(false, false, true);
        policy.input_gates.denied_hotkeys.insert("ctrl+q".to_owned().try_into().unwrap());
        policy.app_rules[0].label = "Inbox synthetic-token\n".into();
        let desk = Desk::guarding(policy);
        desk.show(desktop(TERMINAL));
        let config = EventLoopConfig {
            observe: Some(observe.clone()),
            redactor: TokenRedactor::new(Some("synthetic-token".into())),
            audit_window_titles: true,
            ..desk.answering(approve)
        };
        refused(&desk.run(config, &[command]).await[0], code);
    }
}

#[tokio::test]
async fn blocked_errors_telemetry_and_tracing_logs_omit_titles_passwords_and_secrets() {
    let (_guard, logs) = capture_logs();
    let secret_title = "Private-Vault-Statement-777";
    let secret_rule = "VaultRuleLabel-888";
    let secret_password = "SyntheticPassword!Secret99";
    let secret_token = "sk-proj-synthetic_secret_payload_123456";

    let mut policy = PrivacyPolicy::default();
    policy.app_rules.push(AppRule {
        enabled: true,
        id: "vault".into(),
        label: secret_rule.into(),
        mode: RuleMode::Deny,
        matcher: AppMatch { app_id: Some(MAIL.into()), ..AppMatch::default() },
        scope: RuleScope::Persistent,
    });
    policy.input_gates = gates(false, false, true);
    let desk = Desk::guarding(policy);

    let mail = WindowInfo { title: Some(secret_title.into()), ..window(2, MAIL, (700, 100, 600, 400)) };
    let term =
        WindowInfo { title: Some(secret_title.into()), is_focused: true, ..window(3, TERMINAL, (1400, 100, 400, 400)) };
    desk.show(vec![window(1, EDITOR, (0, 0, 600, 600)), mail, term]);

    let run_with_telemetry = |bodies: Vec<CommandBody>, approve: Option<bool>| {
        let desk = &desk;
        async move {
            let (tx, rx) = mpsc::channel(4);
            let (mut session, _closed) = FakeSession::new(rx);
            let updates = bodies.into_iter().enumerate().map(|(i, cmd)| ready_update(&format!("c{i}"), cmd));
            tx.try_send(commands(1, updates.collect())).unwrap();
            close_after_results(tx, session.results_watcher(), 1);
            let config =
                EventLoopConfig { send_telemetry_reports: true, audit_window_titles: false, ..desk.answering(approve) };
            run_event_loop_with_config(
                &mut session,
                desk,
                &OverlayState::new(),
                None,
                None,
                &mut mpsc::channel(1).1,
                &mut mpsc::channel(1).1,
                config,
                std::future::pending(),
            )
            .await
            .unwrap();
            let results: Vec<_> =
                session.sent_results.lock().unwrap().iter().flat_map(|(_, batch)| batch.iter().cloned()).collect();
            let events = session.sent_events.lock().unwrap().clone();
            (results, events)
        }
    };

    let (results1, events1) = run_with_telemetry(
        vec![parse_dsl_line("inspect").unwrap(), parse_dsl_line("click 800,200").unwrap()],
        Some(true),
    )
    .await;
    assert!(results1[0].ok);
    assert_eq!(results1[0].output.as_deref(), Some(format!("display=1920x1080 os={}", std::env::consts::OS).as_str()));
    refused(&results1[1], "denied_app");

    let (results2, events2) = run_with_telemetry(
        vec![parse_dsl_line(&format!("type {secret_password} {secret_token}")).unwrap()],
        Some(false),
    )
    .await;
    refused(&results2[0], "confirmation_denied");

    let captured_logs = logs();
    let wire_json = serde_json::to_string(&(&results1, &results2, &events1, &events2)).unwrap();
    for forbidden in [secret_title, secret_rule, secret_password, secret_token, MAIL, TERMINAL] {
        assert!(!wire_json.contains(forbidden), "wire/telemetry leaked {forbidden:?}: {wire_json}");
        assert!(!captured_logs.contains(forbidden), "tracing logs leaked {forbidden:?}: {captured_logs}");
    }
    assert!(
        events1.iter().chain(&events2).any(|ev| matches!(ev, ClientEvent::TelemetryReport(_))),
        "expected telemetry reports to be emitted"
    );
}
