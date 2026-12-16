use std::io::{BufRead, Write};
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Mutex;
use std::time::Duration;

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
    Ok(state.join("opendyv/fork"))
}

pub(crate) fn create_storage(workspace: &Path, storage: &Path) -> Result<()> {
    let storage = &std::path::absolute(storage)?;
    let workspace =
        workspace.canonicalize().with_context(|| format!("cannot open the workspace {}", workspace.display()))?;
    let existing = storage.ancestors().find(|dir| dir.exists()).context("fork storage has no existing parent")?;
    let mut resolved = existing.canonicalize()?;
    if let Ok(rest) = storage.strip_prefix(existing) {
        resolved.push(rest);
    }
    anyhow::ensure!(
        !resolved.starts_with(&workspace) && !workspace.starts_with(&resolved),
        "fork storage {} overlaps the workspace; choose storage outside it",
        storage.display()
    );
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(storage)?;
    Ok(())
}

pub(crate) fn encode(event: &Event) -> Value {
    match event {
        Event::Checkpoint(summary) => json!({
            "event": "checkpoint",
            "source": summary.source.display().to_string(),
            "storage": summary.storage.display().to_string(),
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
            json!({ "event": "kept", "id": branch, "name": name, "destination": destination.display().to_string() })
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
    output: impl FnMut(Value) -> std::io::Result<()> + Send,
) -> Closing
where
    R: BranchRunner,
    R::Guard: Send + Sync + 'static,
{
    let (commands, received) = mpsc::unbounded_channel();
    let output = Mutex::new((output, None::<String>));
    let interrupt = commands.downgrade();
    let print = |value: Value| {
        let (output, broken) = &mut *output.lock().unwrap_or_else(|err| err.into_inner());
        if broken.is_none()
            && let Err(error) = output(value)
        {
            *broken = Some(format!("lost the event stream: {error}"));
            if let Some(commands) = interrupt.upgrade() {
                let _ = commands.send(Command::Stop);
            }
        }
    };
    let closing = Mutex::new(Closing::Stopped);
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
    let closing = closing.into_inner().unwrap_or_else(|err| err.into_inner());
    match output.into_inner().unwrap_or_else(|err| err.into_inner()).1 {
        Some(broken) if !matches!(closing, Closing::Failed(_)) => Closing::Failed(broken),
        _ => closing,
    }
}

pub(crate) struct Options {
    pub workspace: PathBuf,
    pub storage: Option<PathBuf>,
    pub max_concurrent: usize,
    pub dry_run: bool,
    pub session: RunOptions,
    pub size: (u32, u32),
    pub launch: Vec<Box<[String]>>,
    pub branches: Vec<(String, String)>,
}

const DRAIN: Duration = Duration::from_secs(5);

fn stdout_writer() -> Result<(std::sync::mpsc::Sender<Value>, std::sync::mpsc::Receiver<()>)> {
    let (lines, pending) = std::sync::mpsc::channel::<Value>();
    let (done, written) = std::sync::mpsc::channel();
    std::thread::Builder::new().name("fork-stdout".into()).spawn(move || {
        let mut stdout = std::io::stdout().lock();
        for value in pending {
            if writeln!(stdout, "{value}").and_then(|()| stdout.flush()).is_err() {
                break;
            }
        }
        let _ = done.send(());
    })?;
    Ok((lines, written))
}

pub(crate) async fn run(options: Options) -> Result<ExitCode> {
    let (lines, written) = stdout_writer()?;
    let storage = match options.storage.map_or_else(default_storage, Ok) {
        Ok(storage) => storage,
        Err(error) => {
            let _ = lines.send(encode(&Event::Closed(Closing::Failed(super::control::message(&error)))));
            drop(lines);
            let _ = written.recv_timeout(DRAIN);
            return Ok(ExitCode::FAILURE);
        }
    };
    let setup = Setup {
        workspace: options.workspace,
        storage,
        max_concurrent: options.max_concurrent,
        dry_run: options.dry_run,
    };
    let (workspace, storage) = (setup.workspace.clone(), setup.storage.clone());
    let prepare: Prepare = Box::new(move || {
        create_storage(&workspace, &storage)?;
        preflight()
    });
    let runner = GhostRunner::new(options.session, options.size, options.launch);
    let endpoints = runner.endpoints();
    let (send, received) = mpsc::unbounded_channel();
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
    let output = lines;
    let closing = serve(setup, runner, Some(endpoints), prepare, options.branches, received, move |value| {
        output.send(value).map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))
    })
    .await;
    let _ = written.recv_timeout(DRAIN);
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
                sender.send(v).map_err(|_| std::io::Error::from(std::io::ErrorKind::BrokenPipe))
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
    async fn a_lost_event_stream_stops_every_branch_and_fails() {
        let mut fixture = Fixture::new().unwrap();
        let (script, task) = start(&fixture, false, &[("only", "edit")]);
        let edit = fixture.edit().await;
        let Script { lines, output } = script;
        drop(output);
        lines.send(r#"{"cmd":"status"}"#.into()).unwrap();
        let closing = timeout(Duration::from_secs(5), task).await.unwrap().unwrap();
        assert!(matches!(closing, Closing::Failed(error) if error.contains("lost the event stream")));
        assert!(edit.finish.is_closed());
        fixture.clean(1).unwrap();
    }

    #[test]
    fn events_with_non_utf8_paths_still_encode() {
        use std::os::unix::ffi::OsStrExt;
        let path = PathBuf::from(std::ffi::OsStr::from_bytes(b"ws-\xff"));
        let kept = encode(&Event::Kept { branch: Uuid::nil(), name: "a".into(), destination: path.clone() });
        assert_eq!(kept["destination"], "ws-\u{fffd}");
        let summary = super::super::control::Summary {
            source: path.clone(),
            storage: path,
            files: Vec::new(),
            directories: 0,
            bytes: 0,
        };
        assert_eq!(encode(&Event::Checkpoint(summary))["source"], "ws-\u{fffd}");
    }

    #[test]
    fn storage_is_created_private_and_never_inside_the_workspace() {
        use std::os::unix::fs::PermissionsExt;
        let base = tempfile::tempdir().unwrap();
        let workspace = base.path().join("home");
        fs::create_dir(&workspace).unwrap();
        let inside = workspace.join(".local/state/opendyv/fork");
        let error = create_storage(&workspace, &inside).unwrap_err().to_string();
        assert!(error.contains("overlaps the workspace"), "{error}");
        assert_eq!(fs::read_dir(&workspace).unwrap().count(), 0);
        std::os::unix::fs::symlink(&workspace, base.path().join("alias")).unwrap();
        assert!(create_storage(&workspace, &base.path().join("alias/state")).is_err());
        assert!(create_storage(&workspace.join("sub"), &workspace).is_err());
        assert_eq!(fs::read_dir(&workspace).unwrap().count(), 0);
        let outside = base.path().join("state/opendyv/fork");
        create_storage(&workspace, &outside).unwrap();
        assert_eq!(fs::metadata(&outside).unwrap().permissions().mode() & 0o777, 0o700);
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
