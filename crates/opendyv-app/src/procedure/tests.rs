use super::*;
use crate::runner::{SessionEvent, SessionHooks};
use opendyv_protocol::{CloseReason, CommandKind, SafetyOutcome};
use std::sync::Arc;
use tokio::sync::mpsc;

fn session() -> (SessionTrace, SessionHooks) {
    let (_, input) = mpsc::channel(1);
    let mut hooks =
        SessionHooks { confirm: None, quiet_stdout: false, input, observe: Arc::new(|_| {}), overlay: Arc::default() };
    (SessionTrace::attach(&mut hooks), hooks)
}

fn command(hooks: &SessionHooks, seq: u64, kind: CommandKind) {
    command_with_result(hooks, seq, kind, true);
}

fn command_with_result(hooks: &SessionHooks, seq: u64, kind: CommandKind, ok: bool) {
    (hooks.observe)(SessionEvent::Action { seq, kind: kind.clone(), non_default_click: false });
    (hooks.observe)(SessionEvent::CommandResult {
        seq,
        command_id: seq.to_string(),
        kind,
        ok,
        error: None,
        output: None,
    });
}

fn draft() -> Procedure {
    let (trace, hooks) = session();
    command(&hooks, 1, CommandKind::Move);
    command(&hooks, 2, CommandKind::Click);
    command(&hooks, 3, CommandKind::Text);
    command(&hooks, 4, CommandKind::Stop);
    (hooks.observe)(SessionEvent::Ended { ok: true });
    trace.draft().unwrap()
}

fn target(role: &str, name: &str) -> Target {
    Target { role: role.into(), name: name.into() }
}

pub(super) fn author() -> Procedure {
    let mut procedure = draft();
    assert!(procedure.review().is_err());
    procedure.remove_step(0).unwrap();
    procedure.parameterize(1, Input { name: "output".into(), private: true }).unwrap();
    procedure
        .edit_inputs()
        .extend([Input { name: "orders".into(), private: true }, Input { name: "status".into(), private: false }]);
    let step = procedure.edit_step(0).unwrap();
    step.explanation = "Open the export dialog".into();
    step.target = Some(target("button", "Export"));
    step.expected = Some(Check::UiVisible { target: target("dialog", "Export orders") });
    let step = procedure.edit_step(1).unwrap();
    step.explanation = "Choose the export location".into();
    step.target = Some(target("textbox", "Filename"));
    step.expected = Some(Check::FileExists { input: "output".into() });
    assert!(procedure.review().is_err());
    procedure.edit_checks().push(Check::CsvProjection {
        source: "orders".into(),
        output: "output".into(),
        filter_column: "status".into(),
        equals_input: "status".into(),
        columns: vec!["order_id".into(), "quantity".into()],
    });
    procedure
}

pub(super) fn bindings(prefix: &str) -> Bindings {
    Bindings::from([
        ("orders".into(), format!("{prefix}-input.csv")),
        ("output".into(), format!("{prefix}-result.csv")),
        ("status".into(), "open".into()),
    ])
}

#[test]
fn review_and_fresh_validation_cover_all_post_states_and_final_checks() {
    let mut procedure = author();
    let example = bindings("example");
    let fresh = bindings("fresh");
    for invalid in [&example, &Bindings::new()] {
        assert!(procedure.review().unwrap().validate(&example, invalid, |_, _| panic!()).is_err());
    }
    for failed in 0..3 {
        let mut n = 0;
        let result = procedure.review().unwrap().validate(&example, &fresh, |_, actual| {
            assert_eq!(actual, &fresh);
            n += 1;
            if n != failed + 1 {
                Outcome::Passed
            } else if failed == 2 {
                Outcome::Unverifiable
            } else {
                Outcome::Failed
            }
        });
        assert!(result.is_err());
        assert_eq!(procedure.status(), Status::Draft);
    }

    let mut checked = Vec::new();
    procedure
        .review()
        .unwrap()
        .validate(&example, &fresh, |check, _| {
            checked.push(match check {
                Check::UiVisible { .. } => "ui",
                Check::FileExists { .. } => "file",
                Check::CsvProjection { .. } => "csv",
            });
            Outcome::Passed
        })
        .unwrap();
    assert_eq!(checked, ["ui", "file", "csv"]);
    let json = procedure.to_json().unwrap();
    assert!(json.contains(r#""version":1,"status":"verified""#));
    for seed in ["example-", "fresh-", "value_1", ".csv"] {
        assert!(!json.contains(seed));
    }
    assert_eq!(procedure.status(), Status::Verified);
    procedure.edit_step(0).unwrap().explanation.clear();
    assert_eq!(procedure.status(), Status::Draft);
    assert!(procedure.review().is_err());

    let mut loaded = Procedure::load(json.as_bytes()).unwrap();
    assert_eq!(loaded.status(), Status::Draft);
    assert_eq!(loaded.to_json().unwrap(), json.replace("verified", "draft"));
    loaded.review().unwrap().validate(&example, &fresh, |_, _| Outcome::Passed).unwrap();
    assert_eq!(loaded.to_json().unwrap(), json);
    loaded.edit_checks().clear();
    assert_eq!(loaded.status(), Status::Draft);
    assert!(loaded.review().is_err());
}

#[test]
fn editing_and_removing_text_preserves_only_referenced_inputs() {
    let mut procedure = draft();
    assert!(procedure.remove_step(30).is_err());
    assert!(procedure.parameterize(0, Input { name: "path".into(), private: true }).is_err());
    assert!(procedure.parameterize(2, Input { name: "raw path".into(), private: true }).is_err());
    procedure.remove_step(2).unwrap();
    assert!(procedure.inputs().is_empty());
    let mut procedure = author();
    procedure.remove_step(1).unwrap();
    assert!(procedure.inputs().iter().any(|i| i.name == "output"));
    assert!(procedure.to_json().is_ok());
}

#[test]
fn rejects_incomplete_failed_cancelled_or_oversized_recordings() {
    for event in [
        SessionEvent::Error("example".into()),
        SessionEvent::Safety { outcome: SafetyOutcome::Blocked, explanation: Some("example".into()) },
        SessionEvent::SessionClosed { message: None, reason: Some(CloseReason::Expired) },
        SessionEvent::Ended { ok: false },
        SessionEvent::Action { seq: 2, kind: CommandKind::Text, non_default_click: false },
    ] {
        let (trace, hooks) = session();
        command(&hooks, 1, CommandKind::Click);
        (hooks.observe)(event);
        command(&hooks, 3, CommandKind::Stop);
        (hooks.observe)(SessionEvent::Ended { ok: true });
        assert!(trace.draft().is_err());
    }
    let (trace, hooks) = session();
    for n in 0..=MAX_STEPS {
        command(&hooks, n as u64, CommandKind::Click);
    }
    (hooks.observe)(SessionEvent::SessionClosed { message: None, reason: Some(CloseReason::ServerClosed) });
    (hooks.observe)(SessionEvent::Ended { ok: true });
    assert!(trace.draft().is_err());
}

#[test]
fn loading_is_data_only_and_rejects_unknown_content() {
    let json = author().to_json().unwrap();
    let file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(file.path(), &json).unwrap();
    let loaded = Procedure::load(std::fs::File::open(file.path()).unwrap()).unwrap();
    assert_eq!(loaded.steps().len(), 2);
    assert_eq!(loaded.checks().len(), 1);
    assert_eq!(std::fs::read_to_string(file.path()).unwrap(), json);
    let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
    let original = value.clone();
    for (pointer, bad) in [
        ("/version", serde_json::json!(2)),
        ("/status", serde_json::json!("approved")),
        ("/steps/0/action", serde_json::json!({"kind":"click","x":1})),
        ("/steps/0/target", serde_json::json!({"role":"button","name":"Export","command":"other"})),
        ("/steps/1/action", serde_json::json!({"kind":"type","input":"unknown"})),
        ("/inputs/0", serde_json::json!({"name":"output","private":true,"value":"example"})),
        ("/inputs/1/name", serde_json::json!("output")),
        ("/checks/0", serde_json::json!({"kind":"script"})),
        ("/checks/0/columns", serde_json::json!(["quantity", "quantity"])),
    ] {
        *value.pointer_mut(pointer).unwrap() = bad;
        assert!(Procedure::load(value.to_string().as_bytes()).is_err(), "{pointer}");
        value.clone_from(&original);
    }
    for invalid in [
        json.replacen('{', r#"{"version":1,"#, 1),
        json.replacen('{', r#"{"consent":true,"#, 1),
        draft().to_json().unwrap().replace("draft", "verified"),
        format!("{json}{}", " ".repeat(MAX_BYTES)),
    ] {
        assert!(Procedure::load(invalid.as_bytes()).is_err());
    }
}

#[test]
fn changing_only_public_or_some_private_bindings_is_insufficient() {
    let mut procedure = author();
    let example = bindings("example");
    for name in ["orders", "output", "status"] {
        let mut partial = example.clone();
        partial.insert(name.into(), "different".into());
        assert!(procedure.review().unwrap().validate(&example, &partial, |_, _| Outcome::Passed).is_err());
        assert_eq!(procedure.status(), Status::Draft);
    }
}

#[test]
fn unsuccessful_revalidation_revokes_verified_status() {
    let mut procedure = author();
    let example = bindings("example");
    let fresh = bindings("fresh");
    for outcome in [Outcome::Failed, Outcome::Unverifiable] {
        procedure.review().unwrap().validate(&example, &fresh, |_, _| Outcome::Passed).unwrap();
        assert_eq!(procedure.status(), Status::Verified);
        assert!(procedure.review().unwrap().validate(&example, &fresh, |_, _| outcome).is_err());
        assert_eq!(procedure.status(), Status::Draft);
        assert!(!procedure.to_json().unwrap().contains("verified"));
    }
}

#[test]
fn input_free_procedures_require_fresh_session_evidence() {
    let (trace, hooks) = session();
    command(&hooks, 1, CommandKind::Click);
    command(&hooks, 2, CommandKind::Stop);
    (hooks.observe)(SessionEvent::Ended { ok: true });
    let mut procedure = trace.draft().unwrap();
    let step = procedure.edit_step(0).unwrap();
    step.target = Some(target("button", "Details"));
    step.explanation = "Show details".into();
    step.expected = Some(Check::UiVisible { target: target("dialog", "Details") });
    procedure.edit_checks().push(Check::UiVisible { target: target("table", "Items") });
    let example = Uuid::new_v4();
    let fresh = Uuid::new_v4();
    assert!(procedure.review().unwrap().validate_in_session(example, example, |_, _| panic!()).is_err());
    assert!(procedure.review().unwrap().validate_in_session(example, Uuid::nil(), |_, _| panic!()).is_err());
    assert!(author().review().unwrap().validate_in_session(example, fresh, |_, _| panic!()).is_err());
    let mut checks = 0;
    procedure
        .review()
        .unwrap()
        .validate_in_session(example, fresh, |_, bindings| {
            assert!(bindings.is_empty());
            checks += 1;
            Outcome::Passed
        })
        .unwrap();
    assert_eq!(checks, 2);
    assert_eq!(procedure.status(), Status::Verified);
    assert!(!procedure.to_json().unwrap().contains(&fresh.to_string()));
    assert!(procedure.review().unwrap().validate_in_session(example, example, |_, _| panic!()).is_err());
    assert_eq!(procedure.status(), Status::Draft);
}

#[test]
fn task_finish_cannot_replace_a_clean_end_or_hide_a_failed_action() {
    for failed_action in [false, true] {
        let (trace, hooks) = session();
        command(&hooks, 1, CommandKind::Click);
        if failed_action {
            command_with_result(&hooks, 2, CommandKind::Text, false);
        }
        command(&hooks, 3, CommandKind::TaskFinish);
        (hooks.observe)(SessionEvent::TaskFinished { seq: 3 });
        if failed_action {
            command(&hooks, 4, CommandKind::Stop);
        }
        (hooks.observe)(SessionEvent::Ended { ok: true });
        assert!(trace.draft().is_err());
    }
}

#[test]
fn privacy_audit_refusals_invalidate_trace_and_never_leak_metadata() {
    use crate::runner::PrivacyAction;
    use opendyv_platform::InputGate;

    // A refused privacy audit invalidates the trace even without a failed CommandResult.
    let (trace, hooks) = session();
    command(&hooks, 1, CommandKind::Click);
    (hooks.observe)(SessionEvent::PrivacyAudit {
        seq: 2,
        kind: CommandKind::Click,
        action: PrivacyAction::Refused("denied_app".into()),
        label: Some("SensitiveVaultLabel".into()),
        title: Some("TopSecret-Vault-Window-Title".into()),
    });
    command(&hooks, 3, CommandKind::Stop);
    (hooks.observe)(SessionEvent::Ended { ok: true });
    assert!(trace.draft().is_err());
    let debug = format!("{trace:?}");
    for secret in ["SensitiveVaultLabel", "TopSecret-Vault-Window-Title", "denied_app"] {
        assert!(!debug.contains(secret), "trace leaked {secret}");
    }

    // An approved local confirmation ask leaves the trace valid and keeps label/title out of trace and draft.
    let (trace, hooks) = session();
    command(&hooks, 1, CommandKind::Click);
    (hooks.observe)(SessionEvent::PrivacyAudit {
        seq: 2,
        kind: CommandKind::Text,
        action: PrivacyAction::Asked(InputGate::ConfirmOnTerminalType),
        label: Some("TerminalRuleLabel".into()),
        title: Some("Private-Terminal-Title".into()),
    });
    command(&hooks, 2, CommandKind::Text);
    command(&hooks, 3, CommandKind::Stop);
    (hooks.observe)(SessionEvent::Ended { ok: true });
    let json = trace.draft().unwrap().to_json().unwrap();
    let combined = format!("{trace:?} {json}");
    for secret in ["TerminalRuleLabel", "Private-Terminal-Title", "confirm_on_terminal_type"] {
        assert!(!combined.contains(secret), "artifact leaked {secret}");
    }
}
