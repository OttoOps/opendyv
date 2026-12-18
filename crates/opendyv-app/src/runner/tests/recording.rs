use super::*;
use crate::procedure::{Action, Procedure, SessionTrace, Status};

#[tokio::test]
async fn opted_in_mock_session_records_only_portable_actions() {
    let (server, peer, mut session) = connect_mock_lab(MockPeer::new()).await;
    let overlay = Arc::new(OverlayState::new());
    let executor = dry_run_executor(Arc::clone(&overlay));
    let (_frame_tx, mut frames) = mpsc::channel(1);
    let (_stdin_tx, input) = mpsc::channel(1);
    let (tx, mut events) = mpsc::unbounded_channel();
    let mut hooks = SessionHooks {
        confirm: None,
        quiet_stdout: false,
        overlay,
        input,
        observe: Arc::new(move |event| tx.send(event).unwrap()),
    };
    let trace = SessionTrace::attach(&mut hooks);
    assert!(trace.draft().is_err());

    let config = EventLoopConfig {
        dry_run: true,
        observe: Some(hooks.observe),
        redactor: TokenRedactor(Some(synthetic_creds())),
        ..Default::default()
    };
    let controls = async {
        let payload = "example-order synthetic-secret-token-value acct-synthetic";
        peer.act(vec![
            PeerAction::Event(ServerEvent::ComputerLabelUpdated {
                label_id: Some("private-id".into()),
                title: Some(payload.into()),
            }),
            PeerAction::Event(ServerEvent::ComputerSafetyFinished {
                check_id: Some("private-check".into()),
                outcome: SafetyOutcome::Allowed,
                explanation: Some(payload.into()),
            }),
            PeerAction::commands(
                1,
                vec![
                    ready_update("private-command", parse_dsl_line("click").unwrap()),
                    ready_update("private-decision", CommandBody::empty(CommandKind::Confirm)),
                    ready_update("private-entry", parse_dsl_line("type example-path").unwrap()),
                ],
            ),
        ])
        .await
        .unwrap();
        peer.wait_until(Duration::from_secs(5), |o| !o.command_result_messages.is_empty()).await.unwrap();
        peer.act(vec![PeerAction::commands(2, vec![ready_update("end", CommandBody::empty(CommandKind::Stop))])])
            .await
            .unwrap();
        std::future::pending::<()>().await;
    };
    tokio::time::timeout(
        Duration::from_secs(10),
        run_event_loop_with_config(
            &mut session,
            &executor,
            &hooks.overlay,
            None,
            None,
            &mut frames,
            &mut hooks.input,
            config,
            controls,
        ),
    )
    .await
    .unwrap()
    .unwrap();
    peer.shutdown().await;
    server.shutdown().await;
    let mut actions = Vec::new();
    let mut results = Vec::new();
    let mut labels = Vec::new();
    let mut safety = Vec::new();
    while let Ok(event) = events.try_recv() {
        match event {
            SessionEvent::Action { seq, kind, .. } => actions.push((seq, kind)),
            SessionEvent::CommandResult { seq, ok, .. } => results.push((seq, ok)),
            SessionEvent::Status(title) => labels.push(title),
            SessionEvent::Safety { outcome, explanation } => safety.push((outcome, explanation)),
            _ => {}
        }
    }
    assert_eq!(
        actions,
        [(1, CommandKind::Click), (2, CommandKind::Confirm), (3, CommandKind::Text), (4, CommandKind::Stop)]
    );
    assert_eq!(results, [(1, true), (2, true), (3, true), (4, true)]);
    assert_eq!(labels.len(), 1);
    assert!(labels[0].starts_with("example-order"));
    assert_eq!(safety, [(SafetyOutcome::Allowed, Some(labels[0].clone()))]);
    let creds = synthetic_creds();
    assert!(!labels[0].contains(&creds.access_token));
    assert!(!labels[0].contains(&creds.account_id.unwrap()));

    let json = trace.draft().unwrap().to_json().unwrap();
    let recorded = format!("{trace:?} {json}").to_lowercase();
    for seed in
        ["example", "synthetic", "private-", "confirm", "approved", "denied", "allowed", "dry-run", "audio", "video"]
    {
        assert!(!recorded.contains(seed), "recorded {seed}");
    }
    let draft = Procedure::load(json.as_bytes()).unwrap();
    assert_eq!(draft.status(), Status::Draft);
    assert_eq!(draft.steps().len(), 2);
    assert!(matches!(draft.steps()[0].action, Action::Click {}));
    assert!(matches!(&draft.steps()[1].action, Action::Type { input } if input == "value_1"));
    assert!(draft.inputs()[0].private);
}

async fn record_finish_batch(
    overlay: Arc<OverlayState>,
    executor: &impl CommandRunner,
    after_finish: Option<CommandUpdate>,
) -> (SessionTrace, Vec<SessionEvent>, Vec<CommandExecutionResult>) {
    let (tx, rx) = mpsc::channel(1);
    let (mut session, _closed) = FakeSession::new(rx);
    session.disconnect_diagnostics.lock().unwrap().push_back(ServerEvent::SessionClosed {
        reason: Some(CloseReason::ServerClosed),
        message: Some("example".into()),
    });
    let mut updates = vec![
        ready_update("click", parse_dsl_line("click").unwrap()),
        ready_update("finish", CommandBody::empty(CommandKind::TaskFinish)),
    ];
    updates.extend(after_finish);
    updates.push(ready_update("stop", CommandBody::empty(CommandKind::Stop)));
    tx.try_send(commands(1, updates)).unwrap();
    let (send, mut events) = mpsc::unbounded_channel();
    let (_stdin, input) = mpsc::channel(1);
    let mut hooks = SessionHooks {
        confirm: None,
        quiet_stdout: false,
        overlay,
        input,
        observe: Arc::new(move |e| send.send(e).unwrap()),
    };
    let trace = SessionTrace::attach(&mut hooks);
    let config = EventLoopConfig { observe: Some(hooks.observe), dry_run: true, ..Default::default() };
    let (_frames, mut frames) = mpsc::channel(1);
    run_event_loop_with_config(
        &mut session,
        executor,
        &hooks.overlay,
        None,
        None,
        &mut frames,
        &mut hooks.input,
        config,
        std::future::pending(),
    )
    .await
    .unwrap();
    let events = std::iter::from_fn(|| events.try_recv().ok()).collect();
    let mut sent = std::mem::take(&mut *session.sent_results.lock().unwrap());
    assert_eq!(sent.len(), 1);
    (trace, events, sent.pop().unwrap().1)
}

#[tokio::test]
async fn finish_signal_is_distinct_from_execution_and_teardown_close() {
    let overlay = Arc::default();
    let executor = dry_run_executor(Arc::clone(&overlay));
    let (trace, events, _) = record_finish_batch(overlay, &executor, None).await;
    let mut seen = Vec::new();
    for event in events {
        match event {
            SessionEvent::CommandResult { seq: 2, kind: CommandKind::TaskFinish, ok: true, .. } => seen.push("result"),
            SessionEvent::CommandResult { seq: 3, kind: CommandKind::Stop, ok: true, .. } => seen.push("stop"),
            SessionEvent::TaskFinished { seq: 2 } => seen.push("finish"),
            SessionEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), .. } => seen.push("closed"),
            SessionEvent::Ended { ok: true } => seen.push("ended"),
            _ => {}
        }
    }
    assert_eq!(seen, ["result", "stop", "finish", "closed", "ended"]);
    let draft = trace.draft().unwrap();
    assert!(matches!(draft.steps(), [crate::procedure::Step { action: Action::Click {}, .. }]));
}

#[tokio::test]
async fn skipped_text_after_task_finish_prevents_a_partial_draft() {
    for (fail_first_release, reason) in
        [(false, "skipped after task finish"), (true, "skipped after earlier command failure")]
    {
        let runner = FakeRunner { fail_first_release, ..Default::default() };
        let text = ready_update("text", parse_dsl_line("type example").unwrap());
        let (trace, events, results) = record_finish_batch(Arc::default(), &runner, Some(text)).await;
        assert_eq!(*runner.executed_ids.lock().unwrap(), ["click", "stop"]);
        let [click, finish, text, stop] = results.as_slice() else { panic!("expected four results") };
        assert!(click.ok && stop.ok);
        assert_eq!(finish.ok, !fail_first_release);
        assert_eq!(text.command_id, "text");
        assert!(!text.ok);
        assert_eq!(text.error.as_deref(), Some(reason));
        assert!(matches!(events.last(), Some(SessionEvent::Ended { ok: true })));
        assert!(trace.draft().is_err());

        let mut skipped = Vec::new();
        for event in events {
            match event {
                SessionEvent::Action { kind: CommandKind::Text, .. } => panic!("skipped text announced as an action"),
                SessionEvent::CommandResult { kind: CommandKind::Text, seq, command_id, ok, error, .. } => {
                    assert_eq!(seq, 3);
                    assert_eq!(command_id, text.command_id);
                    assert!(!ok);
                    skipped.push(error.unwrap());
                }
                _ => {}
            }
        }
        assert_eq!(skipped, [reason]);
    }
}

#[tokio::test]
async fn non_default_clicks_need_author_review() {
    let (tx, rx) = mpsc::channel(1);
    let (mut session, _closed) = FakeSession::new(rx);
    let mut updates = Vec::new();
    for (id, button, action) in [
        ("context", "right", None),
        ("middle", "Middle", None),
        ("double", "left", Some(" Double ")),
        ("triple", "left", Some("triple")),
    ] {
        let mut click = parse_dsl_line("click").unwrap();
        click.button = Some(button.into());
        click.action = action.map(String::from);
        updates.push(ready_update(id, click));
    }
    updates.push(ready_update("stop", CommandBody::empty(CommandKind::Stop)));
    tx.send(commands(1, updates)).await.unwrap();
    let (_stdin, input) = mpsc::channel(1);
    let mut hooks =
        SessionHooks { confirm: None, quiet_stdout: false, overlay: Arc::default(), input, observe: Arc::new(|_| {}) };
    let trace = SessionTrace::attach(&mut hooks);
    let config = EventLoopConfig { observe: Some(hooks.observe), dry_run: true, ..Default::default() };
    let (_frames, mut frames) = mpsc::channel(1);
    run_event_loop_with_config(
        &mut session,
        &dry_run_executor(Arc::clone(&hooks.overlay)),
        &hooks.overlay,
        None,
        None,
        &mut frames,
        &mut hooks.input,
        config,
        std::future::pending(),
    )
    .await
    .unwrap();
    let json = trace.draft().unwrap().to_json().unwrap();
    let draft = Procedure::load(json.as_bytes()).unwrap();
    assert_eq!(draft.steps().len(), 4);
    assert!(draft.steps().iter().all(|step| matches!(step.action, Action::Unresolved { .. })));
}
