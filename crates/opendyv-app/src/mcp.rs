use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use opendyv_auth::{AuthSource, Credentials, resolve_credentials};
use opendyv_protocol::{ClientEvent, CloseReason, CommandKind, MAX_EVENT_BYTES, SafetyOutcome};
use semver::Version;
use serde::Serialize;
use serde_json::{Value, json};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::preferences::PrivacyDiagnostics;
use crate::runner::{
    ConfirmHandler, ConfirmResponse, RunOptions, SessionEvent, SessionHooks, ShutdownReason, command_kind_label,
    run_with_hooks,
};
use crate::update::{self, Installed, check};
use crate::{DoctorReport, collect_diagnostics, inspect_doctor_auth};

const VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_LINE: usize = 8 * MAX_EVENT_BYTES;

fn tools() -> Value {
    let none = json!({"type":"object","properties":{},"additionalProperties":false});
    json!({"tools":[
        {"name":"opendyv_doctor","description":"Check local platform and sign-in readiness.",
         "inputSchema":none},
        {"name":"opendyv_update_check",
         "description":"Look up the latest opendyv release and say how this installation updates.",
         "inputSchema":none,"annotations":{"readOnlyHint":true,"openWorldHint":true}},
        {"name":"opendyv_update_dismiss",
         "description":"Hide the opendyv update notice on the screen overlay and in the CLI until a newer release is out.",
         "inputSchema":none,
         "annotations":{"readOnlyHint":false,"destructiveHint":false,"idempotentHint":true,"openWorldHint":false}},
        {"name":"opendyv_update",
         "description":"Install the latest opendyv release over this standalone binary, or return the package manager's \
             update instructions. Restart the MCP server afterwards to run the new version.",
         "inputSchema":none,
         "annotations":{"readOnlyHint":false,"destructiveHint":true,"idempotentHint":true,"openWorldHint":true}},
        {"name":"skydive_task","description":"Run one Skydive desktop task. Can control the desktop unless started with --dry-run.",
         "inputSchema":{"type":"object","properties":{
             "prompt":{"type":"string","minLength":1,"maxLength":MAX_EVENT_BYTES,"pattern":r"\S",
                 "description":format!("The encoded Skydive event must fit in {MAX_EVENT_BYTES} bytes.")},
             "timeout_secs":{"type":"number","exclusiveMinimum":0}
         },"required":["prompt"],"additionalProperties":false}}
    ]})
}

struct TaskArgs {
    prompt: String,
    deadline: Option<Instant>,
}

impl TaskArgs {
    fn parse(args: &Value) -> Option<Self> {
        if args.as_object()?.keys().any(|key| !matches!(key.as_str(), "prompt" | "timeout_secs")) {
            return None;
        }
        let prompt = args["prompt"].as_str()?;
        if prompt.trim().is_empty() || prompt.len() > MAX_EVENT_BYTES {
            return None;
        }
        ClientEvent::text_prompt(prompt).to_wire_bytes().ok()?;
        let deadline = match args.get("timeout_secs") {
            None => None,
            Some(value) => {
                let secs = value.as_f64()?;
                if !secs.is_finite() || secs <= 0.0 {
                    return None;
                }
                Some(Instant::now().checked_add(Duration::try_from_secs_f64(secs).ok()?)?)
            }
        };
        Some(Self { prompt: prompt.into(), deadline })
    }
}

#[derive(Clone)]
struct Output {
    messages: mpsc::Sender<Value>,
    failed: watch::Sender<bool>,
    secrets: Arc<Mutex<Vec<Credentials>>>,
}

impl Output {
    fn remember(&self, creds: &Credentials) {
        let mut secrets = self.secrets.lock().unwrap();
        if !secrets.iter().any(|c| c.access_token == creds.access_token && c.account_id == creds.account_id) {
            secrets.push(creds.clone());
        }
    }

    fn send(&self, mut message: Value) {
        for creds in self.secrets.lock().unwrap().iter() {
            creds.redact_json(&mut message);
        }
        if self.messages.try_send(message).is_err() {
            self.failed.send_replace(true);
        }
    }

    fn result(&self, id: &Value, result: Value) {
        self.send(json!({"jsonrpc":"2.0","id":id,"result":result}));
    }

    fn tool(&self, id: &Value, mut data: Value, error: bool) {
        for creds in self.secrets.lock().unwrap().iter() {
            creds.redact_json(&mut data);
        }
        self.result(
            id,
            json!({"content":[{"type":"text","text":data.to_string()}],"structuredContent":data,"isError":error}),
        );
    }

    fn error(&self, id: &Value, code: i32, message: &str) {
        self.send(json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}}));
    }
}

#[derive(Default)]
struct Elicitation {
    pending: Mutex<Option<(String, oneshot::Sender<bool>)>>,
}

struct Pending<'a>(&'a Elicitation);

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        self.0.pending.lock().unwrap().take();
    }
}

impl Elicitation {
    fn handler(self: Arc<Self>, output: Output) -> ConfirmHandler {
        Arc::new(move |request| {
            let prompts = self.clone();
            let output = output.clone();
            Box::pin(async move {
                let id = uuid::Uuid::new_v4().to_string();
                let (tx, rx) = oneshot::channel();
                *prompts.pending.lock().unwrap() = Some((id.clone(), tx));
                let _pending = Pending(&prompts);
                output.send(json!({"jsonrpc":"2.0","method":"elicitation/create","id":id,"params":{
                    "message":request.prompt,
                    "requestedSchema":{"type":"object","properties":{
                        "approve":{"type":"boolean","title":"Approve this desktop action?","default":false}
                    },"required":["approve"]}
                }}));
                if rx.await.unwrap_or(false) {
                    ConfirmResponse::Approved
                } else {
                    ConfirmResponse::Denied { reason: "confirmation denied by MCP client".into() }
                }
            })
        })
    }

    fn answer(&self, message: &Value) {
        let mut pending = self.pending.lock().unwrap();
        if pending.as_ref().is_some_and(|(id, _)| message["id"] == *id) {
            let (_, tx) = pending.take().unwrap();
            let accept = message["jsonrpc"] == "2.0"
                && message.get("error").is_none()
                && message["result"]["action"] == "accept"
                && message["result"]["content"]["approve"] == true;
            let _ = tx.send(accept);
        }
    }
}

#[derive(Default, Serialize)]
struct Summary {
    #[serde(skip)]
    progress: u64,
    outcome: &'static str,
    last_label: Option<String>,
    executed_commands: usize,
    failed_commands: usize,
    safety_outcomes: Vec<SafetyOutcome>,
    close_reason: Option<CloseReason>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

type Stop = watch::Sender<Option<&'static str>>;

fn stop(tx: &Stop, outcome: &'static str) {
    tx.send_if_modified(|current| {
        if current.is_some() {
            return false;
        }
        *current = Some(outcome);
        true
    });
}

impl Summary {
    fn event(&mut self, event: SessionEvent, tx: &Stop) -> Option<String> {
        Some(match event {
            SessionEvent::Connected => "connected".into(),
            SessionEvent::Status(label) => {
                self.last_label = Some(label.clone());
                label
            }
            SessionEvent::Action { kind, .. } => {
                self.executed_commands += 1;
                format!("starting {}", command_kind_label(&kind))
            }
            SessionEvent::CommandResult { kind, ok, .. } => {
                if !ok {
                    self.failed_commands += 1;
                    if kind == CommandKind::Confirm {
                        self.outcome = "denied";
                    }
                } else if matches!(kind, CommandKind::Stop | CommandKind::Hangup) {
                    stop(tx, "finished");
                }
                format!("{} {}", command_kind_label(&kind), if ok { "succeeded" } else { "failed" })
            }
            SessionEvent::Safety { outcome, .. } => {
                self.safety_outcomes.push(outcome);
                if outcome != SafetyOutcome::Allowed {
                    self.outcome = "denied";
                }
                format!("safety: {outcome:?}")
            }
            SessionEvent::TaskFinished { .. } => {
                stop(tx, "finished");
                "task finished".into()
            }
            SessionEvent::SessionClosed { reason, .. } => {
                self.close_reason = reason;
                stop(tx, "closed");
                "session closed".into()
            }
            SessionEvent::Error(error) => {
                self.error = Some(error.clone());
                stop(tx, "error");
                error
            }
            SessionEvent::Stopping => "stopping".into(),
            _ => return None,
        })
    }
}

type Shutdown = Pin<Box<dyn Future<Output = ShutdownReason> + Send>>;
type Job = Pin<Box<dyn Future<Output = ()>>>;

struct Active {
    id: Value,
    stop: Stop,
    prompts: Arc<Elicitation>,
    job: Job,
}

impl Active {
    fn start<F: Future<Output = Result<()>> + 'static>(
        id: Value,
        mut opts: RunOptions,
        args: TaskArgs,
        progress: Option<Value>,
        elicit: bool,
        output: Output,
        runner: impl FnOnce(RunOptions, SessionHooks, Shutdown, Output) -> F,
    ) -> Self {
        let (tx, mut rx) = watch::channel(None);
        let prompts = Arc::new(Elicitation::default());
        let summary = Arc::new(Mutex::new(Summary::default()));
        let observe = {
            let output = output.clone();
            let summary = summary.clone();
            let tx = tx.clone();
            Arc::new(move |event| {
                let mut summary = summary.lock().unwrap();
                let message = summary.event(event, &tx);
                if let (Some(token), Some(message)) = (&progress, message) {
                    summary.progress += 1;
                    output.send(json!({"jsonrpc":"2.0","method":"notifications/progress",
                        "params":{"progressToken":token,"progress":summary.progress,"message":message}}));
                }
            })
        };
        let hooks = SessionHooks {
            quiet_stdout: true,
            overlay: Arc::default(),
            input: mpsc::channel(1).1,
            confirm: (elicit && !opts.dry_run).then(|| prompts.clone().handler(output.clone())),
            observe,
        };
        if let Some(ghost) = &mut opts.ghost {
            ghost.preview = Default::default();
        }
        opts.initial_prompt = Some(args.prompt);
        let timeout = tx.clone();
        let shutdown = Box::pin(async move {
            if let Some(deadline) = args.deadline {
                if tokio::time::timeout_at(deadline, rx.changed()).await.is_err() {
                    stop(&timeout, "timeout");
                }
            } else {
                let _ = rx.changed().await;
            }
            ShutdownReason::ExplicitQuit
        });
        let run = runner(opts, hooks, shutdown, output.clone());
        let request_id = id.clone();
        let finished = tx.clone();
        let job = Box::pin(async move {
            let result = run.await;
            let mut summary = summary.lock().unwrap();
            if let Err(err) = result {
                summary.error = Some(err.to_string());
            }
            summary.outcome = match *finished.borrow() {
                Some(outcome @ ("timeout" | "cancelled")) => outcome,
                _ if summary.error.is_some() => "error",
                _ if summary.outcome == "denied" => "denied",
                Some("closed") | None => "cancelled",
                Some(outcome) => outcome,
            };
            output.tool(&request_id, json!(*summary), summary.outcome != "finished");
        });
        Self { id, stop: tx, prompts, job }
    }
}

async fn session(opts: RunOptions, hooks: SessionHooks, shutdown: Shutdown, output: Output) -> Result<()> {
    let credentials = async {
        let creds = resolve_credentials().await?;
        output.remember(&creds);
        Ok(creds)
    };
    run_with_hooks(opts, credentials, Some(hooks), shutdown).await
}

async fn doctor(output: Output, id: Value) {
    #[cfg(target_os = "macos")]
    let platform = collect_diagnostics();
    #[cfg(not(target_os = "macos"))]
    let Ok(platform) = tokio::task::spawn_blocking(collect_diagnostics).await else {
        return output.error(&id, -32603, "Could not collect diagnostics");
    };
    let Ok(privacy) = tokio::task::spawn_blocking(PrivacyDiagnostics::inspect).await else {
        return output.error(&id, -32603, "Could not inspect privacy preferences");
    };
    let auth = inspect_doctor_auth(|creds| output.remember(creds)).await;
    output.tool(&id, DoctorReport::new(platform, auth, privacy).to_mcp_json(), false);
}

fn installed() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("package version is semver")
}

async fn check_update(restart: Option<Version>) -> Result<Value> {
    if update::packaged()? {
        bail!(update::STORE);
    }
    let installed = installed();
    let release = check::check_now().await?;
    let latest = release.latest;
    let available = latest > installed && restart.as_ref().is_none_or(|pending| latest > *pending);
    let (install, manager) = match release.install {
        Some(check::InstallKind::Standalone) => ("standalone", None),
        Some(check::InstallKind::Managed(manager)) => ("managed", Some(manager)),
        None => ("unknown", None),
    };
    let next_step = next_step(available, restart.as_ref(), manager);
    Ok(json!({
        "installed": installed.to_string(),
        "latest": latest.to_string(),
        "update_available": available,
        "notice_dismissed": check::dismissed(&latest),
        "install": install,
        "manager": manager,
        "restart_required": restart.is_some(),
        "next_step": next_step,
        "save_error": release.unsaved,
    }))
}

fn next_step(available: bool, restart: Option<&Version>, manager: Option<&str>) -> Option<String> {
    match (restart, manager) {
        (Some(pending), _) => Some(restart_line(pending, "is installed")),
        _ if !available => None,
        (None, Some(manager)) => Some(update::managed_instructions(manager)),
        (None, None) => Some("Call opendyv_update to install it.".to_owned()),
    }
}

fn restart_line(version: &Version, state: &str) -> String {
    format!("opendyv {version} {state}. Restart the opendyv MCP server to run it.")
}

async fn install_update(
    restart: Option<Version>,
    interrupted: oneshot::Receiver<()>,
) -> Result<(Value, Option<Version>)> {
    if let Some(pending) = restart {
        let message = restart_line(&pending, "is already installed");
        let data = json!({"outcome":"restart_required","latest":pending.to_string(),"restart_required":true,
            "message":message});
        return Ok((data, None));
    }
    if update::packaged()? {
        bail!(update::STORE);
    }
    let (installed, latest, outcome) = update::install_latest(async {
        let _ = interrupted.await;
    })
    .await?;
    let (installed, version) = (installed.to_string(), latest.to_string());
    Ok(match outcome {
        Installed::Current => {
            let data = json!({"outcome":"up_to_date","installed":installed,"latest":version,"restart_required":false,
                "message":"opendyv is up to date."});
            (data, None)
        }
        Installed::Managed(manager) => {
            let data = json!({"outcome":"managed","installed":installed,"latest":version,"manager":manager,
                "restart_required":false,"message":update::managed_instructions(manager)});
            (data, None)
        }
        Installed::Updated(provenance) => {
            let message = format!("Updated opendyv to {latest}. Restart the opendyv MCP server to run it.");
            let data = json!({"outcome":"updated","installed":installed,"latest":version,"provenance":provenance,
                "restart_required":true,"message":message});
            (data, Some(latest))
        }
    })
}

fn dismiss_update() -> (Value, bool) {
    let Some(update) = check::available().filter(|update| !update.dismissed) else {
        return (json!({"dismissed":null,"message":"No update notice to dismiss."}), false);
    };
    let latest = update.latest.to_string();
    match check::dismiss(&update.latest) {
        Ok(()) => (json!({"dismissed":latest,"message":format!("Dismissed the notice for opendyv {latest}.")}), false),
        Err(err) => (json!({"dismissed":null,"error":format!("{err:#}")}), true),
    }
}

/// An update check or install. Dropping `cancel` interrupts it; an install stops only where
/// `opendyv update` stops on a signal, so it never leaves a partly written binary.
struct Upkeep {
    id: Value,
    cancel: Option<oneshot::Sender<()>>,
    job: Pin<Box<dyn Future<Output = Option<Version>>>>,
}

impl Upkeep {
    fn start(id: Value, install: bool, restart: Option<Version>, output: Output) -> Self {
        let (cancel, cancelled) = oneshot::channel();
        let work = tokio::spawn(async move {
            if install {
                return install_update(restart, cancelled).await;
            }
            tokio::select! {
                result = check_update(restart) => result.map(|data| (data, None)),
                _ = cancelled => Err(anyhow!("update check cancelled")),
            }
        });
        let request = id.clone();
        let job = Box::pin(async move {
            match work.await {
                Ok(Ok((data, installed))) => {
                    output.tool(&request, data, false);
                    installed
                }
                Ok(Err(err)) => {
                    output.tool(&request, json!({"error":format!("{err:#}")}), true);
                    None
                }
                Err(_) => {
                    output.error(&request, -32603, "Update task failed");
                    None
                }
            }
        });
        Self { id, cancel: Some(cancel), job }
    }
}

struct Server {
    options: RunOptions,
    output: Output,
    elicitation: Option<bool>,
    initialized: bool,
    active: Option<Active>,
    doctor: Option<Job>,
    upkeep: Option<Upkeep>,
    restart: Option<Version>,
}

impl Server {
    fn dispatch<F: Future<Output = Result<()>> + 'static>(
        &mut self,
        request: Value,
        runner: impl FnOnce(RunOptions, SessionHooks, Shutdown, Output) -> F,
    ) {
        let output = &self.output;
        let params = &request["params"];
        if request.get("method").is_none() && request.get("id").is_some() {
            if let Some(active) = &self.active {
                active.prompts.answer(&request);
            }
            return;
        }
        let Some(method) = request["method"].as_str().filter(|_| request["jsonrpc"] == "2.0") else {
            return output.error(&Value::Null, -32600, "Invalid Request");
        };
        let Some(id) = request.get("id") else {
            if method == "notifications/initialized" && self.elicitation.is_some() {
                self.initialized = true;
            }
            if method == "notifications/cancelled"
                && let Some(active) = &self.active
                && params["requestId"] == active.id
            {
                stop(&active.stop, "cancelled");
            }
            if method == "notifications/cancelled"
                && let Some(upkeep) = &mut self.upkeep
                && params["requestId"] == upkeep.id
            {
                upkeep.cancel.take();
            }
            return;
        };
        if !id.is_string() && !id.is_number() {
            return output.error(&Value::Null, -32600, "Invalid request id");
        }
        match method {
            "initialize" if self.elicitation.is_some() => output.error(id, -32600, "Already initialized"),
            "initialize" => {
                let version = VERSIONS.into_iter().find(|v| params["protocolVersion"] == *v).unwrap_or(VERSIONS[0]);
                self.elicitation = Some(params["capabilities"]["elicitation"].is_object());
                output.result(
                    id,
                    json!({"protocolVersion":version,"capabilities":{"tools":{}},
                    "serverInfo":{"name":"opendyv","version":env!("CARGO_PKG_VERSION")}}),
                );
            }
            "ping" => output.result(id, json!({})),
            _ if !self.initialized => output.error(id, -32002, "Server not initialized"),
            "tools/list" => output.result(id, tools()),
            "tools/call" => {
                let empty = json!({});
                let args = params.get("arguments").unwrap_or(&empty);
                match params["name"].as_str() {
                    Some("opendyv_doctor") if args == &empty => {
                        if self.doctor.is_some() {
                            return output.error(id, -32000, "Diagnostics busy");
                        }
                        self.doctor = Some(Box::pin(doctor(output.clone(), id.clone())));
                    }
                    Some(name @ ("opendyv_update_check" | "opendyv_update")) if args == &empty => {
                        if self.upkeep.is_some() {
                            return output.error(id, -32000, "Update busy");
                        }
                        let install = name == "opendyv_update";
                        self.upkeep = Some(Upkeep::start(id.clone(), install, self.restart.clone(), output.clone()));
                    }
                    Some("opendyv_update_dismiss") if args == &empty => {
                        if self.upkeep.is_some() {
                            return output.error(id, -32000, "Update busy");
                        }
                        let (data, error) = dismiss_update();
                        output.tool(id, data, error);
                    }
                    Some("skydive_task") => {
                        let Some(args) = TaskArgs::parse(args) else {
                            return output.error(id, -32602, "Expected prompt and optional positive timeout_secs");
                        };
                        if self.active.is_some() {
                            return output.error(id, -32000, "Session busy");
                        }
                        let progress = params["_meta"].get("progressToken").filter(|t| t.is_string() || t.is_number());
                        self.active = Some(Active::start(
                            id.clone(),
                            self.options.clone(),
                            args,
                            progress.cloned(),
                            self.elicitation == Some(true),
                            output.clone(),
                            runner,
                        ));
                    }
                    _ => output.error(id, -32602, "Unknown tool or invalid arguments"),
                }
            }
            _ => output.error(id, -32601, "Method not found"),
        }
    }
}

async fn serve<F: Future<Output = Result<()>> + 'static>(
    options: RunOptions,
    mut input: impl AsyncBufRead + Unpin,
    mut writer: impl AsyncWrite + Unpin,
    runner: impl Fn(RunOptions, SessionHooks, Shutdown, Output) -> F,
) -> Result<()> {
    let (messages, mut queue) = mpsc::channel(128);
    let (failed, mut failure) = watch::channel(false);
    let output = Output { messages, failed, secrets: Arc::default() };
    let env = Credentials {
        access_token: std::env::var("OPENDYV_ACCESS_TOKEN").unwrap_or_default().trim().into(),
        account_id: std::env::var("OPENDYV_ACCOUNT_ID").ok().map(|s| s.trim().into()),
        source: AuthSource::EnvVar,
    };
    output.remember(&env);
    if env.access_token.is_empty()
        && let Some(path) = opendyv_auth::codex::codex_auth_json_path()
        && let Ok(creds) = opendyv_auth::resolve_from_auth_file(&path)
    {
        output.remember(&creds);
    }
    let mut server = Server {
        options,
        output,
        elicitation: None,
        initialized: false,
        active: None,
        doctor: None,
        upkeep: None,
        restart: None,
    };
    let write = async {
        while let Some(message) = queue.recv().await {
            let mut line = serde_json::to_vec(&message)?;
            line.push(b'\n');
            writer.write_all(&line).await?;
            writer.flush().await?;
        }
        Ok::<_, anyhow::Error>(())
    };
    tokio::pin!(write);
    let mut line = Vec::new();
    let result = loop {
        let mut bounded = (&mut input).take((MAX_LINE - line.len()) as u64);
        tokio::select! {
            result = &mut write => break result,
            _ = failure.changed() => break Err(anyhow::anyhow!("MCP output queue full")),
            _ = async { server.active.as_mut().unwrap().job.as_mut().await }, if server.active.is_some() => server.active = None,
            _ = async { server.doctor.as_mut().unwrap().as_mut().await }, if server.doctor.is_some() => server.doctor = None,
            installed = async { server.upkeep.as_mut().unwrap().job.as_mut().await }, if server.upkeep.is_some() => {
                server.upkeep = None;
                server.restart = installed.or(server.restart.take());
            }
            read = bounded.read_until(b'\n', &mut line) => {
                match read {
                    Ok(0) => break Ok(()),
                    Ok(_) if !line.ends_with(b"\n") && line.len() < MAX_LINE => break Ok(()),
                    Err(e) => break Err(e.into()),
                    _ if line.len() == MAX_LINE => break Err(anyhow::anyhow!("MCP message too large")),
                    _ => {}
                }
                match serde_json::from_slice(&line) {
                    Ok(request) => server.dispatch(request, &runner),
                    Err(_) => server.output.error(&Value::Null, -32700, "Parse error"),
                }
                line.clear();
            }
        }
    };
    wind_down(server.active.take(), server.doctor.take(), server.upkeep.take()).await;
    drop(server);
    result?;
    write.await
}

/// Interrupts an update before waiting on the task and the doctor, whose teardown can take long
/// enough for the update to replace the binary.
async fn wind_down(active: Option<Active>, doctor: Option<Job>, upkeep: Option<Upkeep>) {
    let upkeep = upkeep.map(|mut upkeep| {
        upkeep.cancel.take();
        upkeep.job
    });
    if let Some(active) = active {
        stop(&active.stop, "cancelled");
        active.job.await;
    }
    if let Some(doctor) = doctor {
        doctor.await;
    }
    if let Some(job) = upkeep {
        job.await;
    }
}

pub async fn run(opts: RunOptions) -> Result<()> {
    check::refresh_in_background();
    serve(opts, BufReader::new(tokio::io::stdin()), tokio::io::stdout(), session).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use opendyv_protocol::CommandBody;
    use tokio::io::{DuplexStream, Lines, duplex};
    use tokio::time::timeout;

    use crate::runner::tests::run_mock_commands;
    use crate::{Cli, Commands};

    fn options(flags: &[&str]) -> RunOptions {
        let Commands::Mcp(args) = Cli::try_parse_from([&["opendyv", "mcp"], flags].concat()).unwrap().command else {
            panic!()
        };
        args.into()
    }

    #[test]
    fn registration_controls_media_and_live_input() {
        let defaults = options(&[]);
        assert!(defaults.no_audio && !defaults.dry_run && !defaults.no_video && defaults.ghost.is_none());
        let private = options(&["--ghost", "--ghost-size", "960x640", "--launch", "editor file"]);
        assert!(private.no_audio && private.initial_prompt.is_none());
        let ghost = private.ghost.unwrap();
        assert_eq!(ghost.size, (960, 640));
        assert_eq!(&*ghost.launch[0], &["editor", "file"]);
        assert!(options(&["--no-audio"]).no_audio);
        assert!(!options(&["--audio"]).no_audio);
        for flags in [&["--audio", "--no-audio"][..], &["prompt"], &["--listen", "1234"], &["--port", "8080"]] {
            assert!(Cli::try_parse_from([&["opendyv", "mcp"], flags].concat()).is_err());
        }
        for command in ["run", "gui"] {
            let (Commands::Run(args) | Commands::Gui(crate::GuiArgs { args, .. })) =
                Cli::try_parse_from(["opendyv", command, "hello"]).unwrap().command
            else {
                panic!()
            };
            let opts = RunOptions::from(args);
            assert!(!opts.no_audio);
            assert_eq!(opts.initial_prompt.as_deref(), Some("hello"));
        }
    }

    const SECRET: &str = "resolved-token";
    const ACCOUNT: &str = "resolved-account";

    async fn send(client: &mut DuplexStream, mut message: Value) {
        message["jsonrpc"] = json!("2.0");
        client.write_all(format!("{message}\n").as_bytes()).await.unwrap();
    }

    async fn read(lines: &mut Lines<BufReader<DuplexStream>>) -> Value {
        let line = lines.next_line().await.unwrap().unwrap();
        assert!(!line.contains(SECRET) && !line.contains(ACCOUNT) && !line.contains("frame-payload"));
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn handshake_recovers_after_parse_errors_and_rejects_early_calls() {
        for (version, expected) in [("2024-11-05", "2024-11-05"), ("2025-03-26", "2025-03-26"), ("future", VERSIONS[0])]
        {
            let (mut writer, input) = duplex(4096);
            let (output, response) = duplex(4096);
            let mut lines = BufReader::new(response).lines();
            let run =
                serve(options(&[]), BufReader::new(input), output, |_, _, _, _| async { panic!("unexpected session") });
            let client = async {
                writer.write_all(b"{invalid}\n").await.unwrap();
                assert_eq!(read(&mut lines).await["error"]["code"], -32700);
                send(
                    &mut writer,
                    json!({"id":1,"method":"initialize","params":{"protocolVersion":version,"capabilities":{}}}),
                )
                .await;
                assert_eq!(read(&mut lines).await["result"]["protocolVersion"], expected);
                send(&mut writer,json!({"id":2,"method":"tools/call","params":{"name":"skydive_task","arguments":{"prompt":"early"}}})).await;
                assert_eq!(read(&mut lines).await["error"]["code"], -32002);
                send(&mut writer, json!({"method":"notifications/initialized"})).await;
                send(&mut writer, json!({"id":3,"method":"ping"})).await;
                assert_eq!(read(&mut lines).await["result"], json!({}));
                drop(writer);
            };
            let (server, ()) = tokio::join!(run, client);
            server.unwrap();
        }
    }

    #[tokio::test]
    async fn update_tools_take_no_arguments() {
        let (mut writer, input) = duplex(4096);
        let (output, response) = duplex(4096);
        let mut lines = BufReader::new(response).lines();
        let run =
            serve(options(&[]), BufReader::new(input), output, |_, _, _, _| async { panic!("unexpected session") });
        let client = async {
            let init =
                json!({"id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{}}});
            send(&mut writer, init).await;
            read(&mut lines).await;
            send(&mut writer, json!({"method":"notifications/initialized"})).await;
            for (id, name) in [(2, "opendyv_update_check"), (3, "opendyv_update_dismiss"), (4, "opendyv_update")] {
                let call =
                    json!({"id":id,"method":"tools/call","params":{"name":name,"arguments":{"version":"v1.0.0"}}});
                send(&mut writer, call).await;
                assert_eq!(read(&mut lines).await["error"]["code"], -32602, "{name}");
            }
            drop(writer);
        };
        let (server, ()) = tokio::join!(run, client);
        server.unwrap();
    }

    #[tokio::test]
    async fn closing_interrupts_an_update_before_waiting_on_other_jobs() {
        let (cancel, cancelled) = oneshot::channel::<()>();
        let (stopped, update_stopped) = oneshot::channel();
        let work = tokio::spawn(async move {
            let _ = cancelled.await;
            let _ = stopped.send(());
        });
        let update: Pin<Box<dyn Future<Output = Option<Version>>>> = Box::pin(async move {
            let _ = work.await;
            None
        });
        let upkeep = Upkeep { id: json!(1), cancel: Some(cancel), job: update };
        let doctor: Job = Box::pin(async move {
            let _ = update_stopped.await;
        });
        timeout(Duration::from_secs(5), wind_down(None, Some(doctor), Some(upkeep)))
            .await
            .expect("the update ran on while the doctor's teardown was awaited");
    }

    #[test]
    fn a_pending_restart_comes_before_any_newer_release() {
        let pending = Version::new(0, 2, 0);
        let restart = "opendyv 0.2.0 is installed. Restart the opendyv MCP server to run it.";
        assert_eq!(next_step(true, Some(&pending), None).as_deref(), Some(restart));
        assert_eq!(next_step(false, Some(&pending), None).as_deref(), Some(restart));
        assert_eq!(next_step(true, None, None).as_deref(), Some("Call opendyv_update to install it."));
        assert_eq!(next_step(false, None, Some("snap")), None);
    }

    async fn exercise(case: &'static str) {
        let (mut client, input) = duplex(4096);
        let (output, response) = duplex(4096);
        let mut lines = BufReader::new(response).lines();
        let holding = case.starts_with("hold");
        let elicit = case != "unsupported";
        let run = serve(options(&[]), BufReader::new(input), output, move |opts, hooks, shutdown, output| async move {
            assert!(!opts.dry_run && !opts.no_video && opts.no_audio);
            assert_eq!(opts.initial_prompt.as_deref(), Some("inspect"));
            assert!(hooks.quiet_stdout);
            assert_eq!(hooks.confirm.is_some(), elicit);
            output.remember(&Credentials {
                access_token: SECRET.into(),
                account_id: Some(ACCOUNT.into()),
                source: AuthSource::EnvVar,
            });
            (hooks.observe)(SessionEvent::Log("frame-payload".into()));
            let mut batch = if holding {
                let mut sleep = CommandBody::empty(CommandKind::Sleep);
                sleep.ms = Some(10000);
                vec![CommandBody::empty(CommandKind::Hold), sleep]
            } else {
                let mut confirm = CommandBody::empty(CommandKind::Confirm);
                confirm.title = Some(format!("Allow {SECRET} {ACCOUNT}?"));
                vec![confirm]
            };
            batch.push(CommandBody::empty(CommandKind::Click));
            batch.push(CommandBody::empty(CommandKind::TaskFinish));
            let executed = run_mock_commands(hooks, shutdown, batch).await?;
            assert_eq!(executed.contains(&CommandKind::Click), case == "approve", "{case}");
            if holding {
                assert_eq!(executed, [CommandKind::Hold, CommandKind::Sleep]);
            }
            Ok(())
        });
        let drive = async {
            let capabilities = if elicit { json!({"elicitation":{}}) } else { json!({}) };
            send(&mut client,json!({"method":"initialize","id":1,"params":{"protocolVersion":"2025-06-18","capabilities":capabilities}})).await;
            assert_eq!(read(&mut lines).await["id"], 1);
            send(&mut client, json!({"method":"notifications/initialized"})).await;
            let mut args = json!({"prompt":"inspect"});
            if case == "timeout" {
                args["timeout_secs"] = json!(0.15);
            }
            send(&mut client,json!({"method":"tools/call","id":"task","params":{"name":"skydive_task","arguments":args,"_meta":{"progressToken":0}}})).await;
            let mut asked = false;
            let mut interrupted = false;
            loop {
                let message = read(&mut lines).await;
                if message["id"] == "task" {
                    let outcome = match case {
                        "approve" => "finished",
                        "cancel" | "eof" | "hold-cancel" | "hold-eof" => "cancelled",
                        "timeout" => "timeout",
                        _ => "denied",
                    };
                    assert_eq!(message["result"]["structuredContent"]["outcome"], outcome, "{case} {message}");
                    assert_eq!(asked, elicit && !holding);
                    break;
                }
                if message["method"] == "notifications/progress" {
                    if !holding || message["params"]["message"] != "starting sleep" {
                        continue;
                    }
                } else {
                    assert_eq!(message["method"], "elicitation/create");
                    assert!(!asked && elicit && !holding);
                    asked = true;
                    assert_eq!(message["params"]["message"], "Allow <redacted> <redacted>?");
                    assert_eq!(message["params"]["requestedSchema"]["properties"]["approve"]["default"], false);
                }
                assert!(!interrupted);
                interrupted = true;
                if case.ends_with("eof") {
                    client.shutdown().await.unwrap();
                    continue;
                }
                if case.ends_with("cancel") {
                    send(&mut client, json!({"method":"notifications/cancelled","params":{"requestId":"task"}})).await;
                    if holding {
                        continue;
                    }
                }
                let id = &message["id"];
                let mut reply = json!({"id":id,"result":{"action":"accept","content":{"approve":true}}});
                match case {
                    "timeout" => continue,
                    "decline" | "dismiss" => {
                        reply["result"]["action"] = json!(if case == "dismiss" { "cancel" } else { "decline" })
                    }
                    "false" => reply["result"]["content"]["approve"] = json!(false),
                    "string" => reply["result"]["content"]["approve"] = json!("true"),
                    "missing" => reply["result"]["content"] = json!({}),
                    "error" => reply["error"] = json!({"code":-32603,"message":"error"}),
                    "approve" | "cancel" => {}
                    _ => panic!("{case}"),
                }
                send(&mut client, reply).await;
            }
            drop(client);
            assert!(lines.next_line().await.unwrap().is_none());
        };
        let (result, ()) = timeout(Duration::from_secs(4), async { tokio::join!(run, drive) }).await.unwrap();
        result.unwrap();
    }

    #[tokio::test]
    async fn live_confirmation_requires_client_capability_and_explicit_boolean() {
        for case in ["approve", "decline", "dismiss", "false", "string", "missing", "error", "unsupported"] {
            exercise(case).await;
        }
    }

    #[tokio::test]
    async fn shutdown_interrupts_elicitation_and_releases_held_input() {
        for case in ["cancel", "eof", "timeout", "hold-cancel", "hold-eof"] {
            exercise(case).await;
        }
    }
}
