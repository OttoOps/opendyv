use std::io::{BufRead, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Mutex;

use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use uuid::Uuid;

use super::control::{Closing, Command, Event, Prepare, Setup, State, drive, hex};
use super::ghost::{Endpoints, GhostRunner, preflight};
use super::manager::BranchRunner;
use crate::runner::RunOptions;

#[derive(Debug, Deserialize)]
#[serde(tag = "cmd", rename_all = "snake_case", deny_unknown_fields)]
enum Line {
    Branch {
        name: String,
        instruction: String,
        #[serde(default)]
        signaling_url: Option<String>,
    },
    Cancel {
        branch: String,
    },
    Continue {
        branch: String,
        instruction: String,
    },
    Approve {
        branch: String,
        review: Uuid,
    },
    Keep {
        branch: String,
        review: Uuid,
        destination: PathBuf,
    },
    Discard {},
    Stop {},
    Status {},
}

pub(crate) fn default_storage() -> Result<PathBuf> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|home| PathBuf::from(home).join(".local/state")))
        .context("set HOME or pass a fork storage directory")?;
    let storage = state.join("opendyv/fork");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&storage)?;
    Ok(storage)
}

pub(crate) fn encode(event: &Event) -> Value {
    match event {
        Event::Checkpoint(summary) => json!({
            "event": "checkpoint",
            "source": summary.source,
            "storage": summary.storage,
            "file_count": summary.files.len(),
            "directories": summary.directories,
            "bytes": summary.bytes,
            "files": summary.files.iter().map(|file| json!({
                "path": file.path,
                "size": file.size,
                "sha256": file.sha256,
            })).collect::<Vec<_>>(),
        }),
        Event::Branch(row) => {
            let mut value = json!({
                "event": "branch",
                "id": row.id,
                "name": row.name,
                "instruction": row.instruction,
                "status": row.state.label(),
            });
            match &row.state {
                State::Failed(error) => value["error"] = json!(error),
                State::Completed(outcome) => {
                    value["review"] = json!(outcome.review);
                    value["approved"] = json!(outcome.approved);
                    value["digest"] = json!(outcome.digest);
                    value["preview"] = outcome.frame.as_ref().map_or(Value::Null, |frame| {
                        let sha256 = hex(&Sha256::digest(&frame.rgba));
                        json!({ "width": frame.width, "height": frame.height, "rgba_sha256": sha256 })
                    });
                    value["changes"] = outcome
                        .changes
                        .iter()
                        .map(|change| json!({ "path": change.path, "kind": change.kind, "diff": change.diff }))
                        .collect();
                }
                _ => {}
            }
            value
        }
        Event::Kept { branch, name, destination } => {
            json!({ "event": "kept", "id": branch, "name": name, "destination": destination })
        }
        Event::Rejected(message) => json!({ "event": "rejected", "message": message }),
        Event::Closed(closing) => {
            let mut value = json!({ "event": "closed", "reason": closing.label() });
            if let Closing::Failed(message) = closing {
                value["message"] = json!(message);
            }
            value
        }
    }
}

fn parse(line: &str) -> Result<Command> {
    let line: Line = serde_json::from_str(line).context("expected one JSON command per line")?;
    Ok(match line {
        Line::Branch { name, instruction, signaling_url } => {
            if let Some(url) = &signaling_url {
                opendyv_transceiver::normalize_signaling_url(url).context("invalid signaling_url")?;
            }
            Command::Branch { name, instruction, endpoint: signaling_url }
        }
        Line::Cancel { branch } => Command::Cancel(branch),
        Line::Continue { branch, instruction } => Command::Continue { branch, instruction },
        Line::Approve { branch, review } => Command::Approve { branch, review },
        Line::Keep { branch, review, destination } => Command::Keep { branch, review, destination },
        Line::Discard {} => Command::Discard,
        Line::Stop {} => Command::Stop,
        Line::Status {} => Command::Status,
    })
}

pub(crate) async fn serve<R>(
    setup: Setup,
    runner: R,
    endpoints: Option<Endpoints>,
    prepare: Prepare,
    branches: Vec<(String, String)>,
    mut lines: mpsc::UnboundedReceiver<String>,
    output: impl FnMut(Value) + Send,
) -> Closing
where
    R: BranchRunner,
    R::Guard: Send + Sync + 'static,
{
    let output = Mutex::new(output);
    let print = |value: Value| (output.lock().unwrap_or_else(|err| err.into_inner()))(value);
    let closing = Mutex::new(Closing::Stopped);
    let (commands, received) = mpsc::unbounded_channel();
    for (name, instruction) in branches {
        let _ = commands.send(Command::Branch { name, instruction, endpoint: None });
    }
    let driver = drive(setup, runner, endpoints, prepare, received, |event| {
        if let Event::Closed(reason) = &event {
            *closing.lock().unwrap_or_else(|err| err.into_inner()) = reason.clone();
        }
        print(encode(&event));
    });
    let reader = async move {
        loop {
            let Some(line) = lines.recv().await else { break };
            if line.trim().is_empty() {
                continue;
            }
            match parse(&line) {
                Ok(command) => {
                    if commands.send(command).is_err() {
                        break;
                    }
                }
                Err(error) => print(encode(&Event::Rejected(super::control::message(&error)))),
            }
        }
    };
    {
        tokio::pin!(driver);
        tokio::select! {
            _ = &mut driver => {}
            _ = reader => driver.await,
        }
    }
    closing.into_inner().unwrap_or_else(|err| err.into_inner())
}

pub(crate) struct Options {
    pub setup: Setup,
    pub session: RunOptions,
    pub size: (u32, u32),
    pub launch: Vec<Box<[String]>>,
    pub branches: Vec<(String, String)>,
}

pub(crate) async fn run(options: Options) -> Result<ExitCode> {
    let runner = GhostRunner::new(options.session, options.size, options.launch);
    let endpoints = runner.endpoints();
    let (send, lines) = mpsc::unbounded_channel();
    let interrupt = send.downgrade();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok()
            && let Some(interrupt) = interrupt.upgrade()
        {
            let _ = interrupt.send(r#"{"cmd":"stop"}"#.into());
        }
    });
    std::thread::Builder::new().name("fork-stdin".into()).spawn(move || {
        for line in std::io::stdin().lock().lines() {
            let Ok(line) = line else { break };
            if send.send(line).is_err() {
                break;
            }
        }
    })?;
    let closing =
        serve(options.setup, runner, Some(endpoints), Box::new(preflight), options.branches, lines, |value| {
            let mut stdout = std::io::stdout().lock();
            let _ = writeln!(stdout, "{value}");
            let _ = stdout.flush();
        })
        .await;
    Ok(match closing {
        Closing::Failed(_) => ExitCode::FAILURE,
        _ => ExitCode::SUCCESS,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use tokio::time::timeout;

    use super::super::testing::Fixture;
    use super::*;

    struct Script {
        lines: mpsc::UnboundedSender<String>,
        output: mpsc::UnboundedReceiver<Value>,
    }

    impl Script {
        fn send(&self, line: Value) {
            self.lines.send(line.to_string()).unwrap();
        }

        async fn until(&mut self, mut matches: impl FnMut(&Value) -> bool) -> Value {
            timeout(Duration::from_secs(5), async {
                loop {
                    let value = self.output.recv().await.expect("fork CLI stopped");
                    if matches(&value) {
                        return value;
                    }
                }
            })
            .await
            .expect("fork CLI test timed out")
        }

        async fn status(&mut self, name: &str, status: &str) -> Value {
            self.until(|v| v["event"] == "branch" && v["name"] == name && v["status"] == status).await
        }
    }

    fn start(
        fixture: &Fixture,
        dry_run: bool,
        branches: &[(&str, &str)],
    ) -> (Script, tokio::task::JoinHandle<Closing>) {
        let (lines, received) = mpsc::unbounded_channel();
        let (sender, output) = mpsc::unbounded_channel();
        let branches = branches.iter().map(|(name, text)| ((*name).into(), (*text).into())).collect();
        let setup = fixture.setup(2, dry_run);
        let task =
            tokio::spawn(serve(setup, fixture.runner(), None, Box::new(|| Ok(())), branches, received, move |v| {
                let _ = sender.send(v);
            }));
        (Script { lines, output }, task)
    }

    #[test]
    fn command_lines_are_strict_json() {
        for bad in [
            "branch a do it",
            r#"{"cmd":"branch","name":"a"}"#,
            r#"{"cmd":"discard","extra":1}"#,
            r#"{"cmd":"approve","branch":"a","review":"not-a-review"}"#,
            r#"{"cmd":"branch","name":"a","instruction":"x","signaling_url":"ftp://example.invalid"}"#,
        ] {
            assert!(parse(bad).is_err(), "{bad}");
        }
        let line = r#"{"cmd":"branch","name":"a","instruction":"x","signaling_url":"http://127.0.0.1:9/sd"}"#;
        let Command::Branch { endpoint, .. } = parse(line).unwrap() else { panic!("expected a branch") };
        assert_eq!(endpoint.as_deref(), Some("http://127.0.0.1:9/sd"));
        assert!(matches!(parse(r#"{"cmd":"stop"}"#).unwrap(), Command::Stop));
    }

    #[tokio::test]
    async fn scripted_session_checkpoints_compares_and_keeps_one_reviewed_branch() {
        let mut fixture = Fixture::new().unwrap();
        let (mut script, task) = start(&fixture, false, &[("first", "one"), ("second", "two")]);
        let checkpoint = script.until(|v| v["event"] == "checkpoint").await;
        assert_eq!(checkpoint["file_count"], 1);
        assert_eq!(checkpoint["bytes"], 8);
        assert_eq!(checkpoint["files"][0]["path"], "draft");
        let first = fixture.edit().await;
        let second = fixture.edit().await;
        assert!(first.live && second.live);
        let (first, second) = if first.branch.name == "first" { (first, second) } else { (second, first) };
        second.finish();
        let done = script.status("second", "completed").await;
        assert_eq!(done["approved"], false);
        assert_eq!(done["changes"][0]["kind"], "modified");
        assert!(done["changes"][0]["diff"].as_str().unwrap().contains("+two"));
        first.finish.send(Err(anyhow::anyhow!("edit failed"))).unwrap();
        let failed = script.status("first", "failed").await;
        assert_eq!(failed["error"], "edit failed");
        script.lines.send("not json".into()).unwrap();
        script.until(|v| v["event"] == "rejected").await;
        let review = done["review"].clone();
        let destination = fixture.base().join("kept");
        script.send(json!({ "cmd": "keep", "branch": "second", "review": review, "destination": destination }));
        let rejected = script.until(|v| v["event"] == "rejected").await;
        assert!(rejected["message"].as_str().unwrap().contains("approve"));
        script.send(json!({ "cmd": "approve", "branch": "second", "review": review }));
        script.until(|v| v["event"] == "branch" && v["approved"] == true).await;
        script.send(json!({ "cmd": "keep", "branch": done["id"], "review": review, "destination": destination }));
        let kept = script.until(|v| v["event"] == "kept").await;
        assert_eq!(kept["name"], "second");
        assert_eq!(script.until(|v| v["event"] == "closed").await["reason"], "kept");
        assert_eq!(timeout(Duration::from_secs(5), task).await.unwrap().unwrap(), Closing::Kept);
        assert_eq!(fs::read_to_string(destination.join("draft")).unwrap(), "two");
        fixture.clean(2).unwrap();
    }

    #[tokio::test]
    async fn end_of_input_stops_every_branch_without_exporting() {
        let mut fixture = Fixture::new().unwrap();
        let (mut script, task) = start(&fixture, true, &[("only", "look")]);
        let edit = fixture.edit().await;
        assert!(!edit.live);
        script.status("only", "running").await;
        drop(std::mem::replace(&mut script.lines, mpsc::unbounded_channel().0));
        assert_eq!(script.until(|v| v["event"] == "closed").await["reason"], "stopped");
        assert_eq!(timeout(Duration::from_secs(5), task).await.unwrap().unwrap(), Closing::Stopped);
        assert!(edit.finish.is_closed());
        assert_eq!(fs::read_dir(fixture.base()).unwrap().count(), 2);
        fixture.clean(0).unwrap();
    }

    #[tokio::test]
    async fn a_refused_checkpoint_fails_the_command() {
        let fixture = Fixture::new().unwrap();
        fs::set_permissions(fixture.storage(), std::os::unix::fs::PermissionsExt::from_mode(0o777)).unwrap();
        let (mut script, task) = start(&fixture, false, &[]);
        let closed = script.until(|v| v["event"] == "closed").await;
        assert_eq!(closed["reason"], "failed");
        assert!(closed["message"].as_str().unwrap().contains("writable only by the owner"));
        assert!(matches!(timeout(Duration::from_secs(5), task).await.unwrap().unwrap(), Closing::Failed(_)));
    }
}
