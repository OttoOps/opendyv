use std::collections::VecDeque;
use std::future::Future;
use std::io::BufRead;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow, bail};
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

use opendyv_auth::{
    AuthError, BackendClient, BackendHttpDiagnostic, Credentials, EngineDiscovery, resolve_credentials,
    sanitize_diagnostic_text, validate_discovered_signaling_url,
};
use opendyv_platform::{
    DesktopCommandExecutor, DisplayInfo, EncodedVideoFrame, ExecutorConfig, H264ScreenCapturer, InputBackendKind,
    OverlayState, PlatformError, detect_display_server, detect_input_backend, list_displays_detailed, primary_display,
};
use opendyv_protocol::{
    ClientEvent, CloseReason, CommandBody, CommandExecutionResult, CommandKind, CommandUpdate, CommandUpdateOp,
    ReasoningEffort, SafetyOutcome, ServerEvent,
};
use opendyv_transceiver::{PeerConfig, SessionConfig, SkydiveSession, TransceiverError};

const MAX_PENDING_EVENTS: usize = 64;
const MAX_PENDING_DIAGNOSTICS: usize = 64;
const MAX_PENDING_EVENT_BYTES: usize = 512 * 1024;
const MAX_PENDING_STDIN: usize = 16;
const MAX_PERFUNCTED_DEFERRED_EVENTS: usize = 256;

pub struct RunOptions {
    pub initial_prompt: Option<String>,
    pub signaling_url: Option<String>,
    pub backend_url: Option<String>,
    pub no_discovery: bool,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub fps: u32,
    pub max_width: u32,
    pub dry_run: bool,
    pub no_video: bool,
    pub ice_servers: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ResolvedTarget {
    signaling_url: Option<String>,
    model: Option<String>,
    discovered: bool,
}

async fn resolve_session_target(
    creds: &Credentials,
    signaling_url: Option<String>,
    backend_url: Option<&str>,
    no_discovery: bool,
    model: Option<String>,
) -> Result<ResolvedTarget> {
    if signaling_url.is_some() {
        return Ok(ResolvedTarget { signaling_url, model, discovered: false });
    }
    if no_discovery {
        info!("Skipping tbo/primary discovery (--no-discovery); using default signaling URL");
        return Ok(ResolvedTarget { signaling_url: None, model, discovered: false });
    }

    let client = match backend_url {
        Some(base) => BackendClient::with_base_url(base)?,
        None => BackendClient::new()?,
    };
    let backend_origin =
        sanitize_diagnostic_text(&creds.redact(&client.tbo_primary_url().origin().ascii_serialization()));
    info!("Discovering Skydive engine via tbo/primary at {backend_origin}");
    let result = client.fetch_tbo_primary(creds).await;
    apply_discovery_result(result, backend_url.is_some(), &client, model, creds)
}

fn apply_discovery_result(
    result: Result<EngineDiscovery, AuthError>,
    has_explicit_backend_url: bool,
    client: &BackendClient,
    explicit_model: Option<String>,
    creds: &Credentials,
) -> Result<ResolvedTarget> {
    let tbo_url = client.tbo_primary_url();
    let backend_origin = sanitize_diagnostic_text(&creds.redact(&tbo_url.origin().ascii_serialization()));
    match result {
        Ok(engine) => {
            let model = match (explicit_model, engine.default_model) {
                (Some(explicit), _) => Some(explicit),
                (None, Some(discovered)) => {
                    info!(
                        "Using default model from tbo/primary: {}",
                        sanitize_diagnostic_text(&creds.redact(&discovered))
                    );
                    Some(discovered)
                }
                (None, None) => None,
            };

            match engine.primary_url {
                Some(primary_url) => match validate_discovered_signaling_url(&primary_url, tbo_url) {
                    Err(reason) => {
                        bail!("tbo/primary returned a rejected signaling URL: {}", creds.redact(&reason));
                    }
                    Ok(origin) => {
                        info!(
                            "Discovered signaling origin from tbo/primary: {}",
                            sanitize_diagnostic_text(&creds.redact(&origin))
                        );
                        Ok(ResolvedTarget { signaling_url: Some(primary_url), model, discovered: true })
                    }
                },
                None if has_explicit_backend_url => {
                    bail!(
                        "tbo/primary at {backend_origin} returned no primary signaling URL; refusing to fall back to the default production signaling URL while --backend-url is set. Pass --signaling-url to target your signaling endpoint directly."
                    );
                }
                None => {
                    warn!("tbo/primary returned no primary signaling URL; falling back to default signaling URL");
                    Ok(ResolvedTarget { signaling_url: None, model, discovered: true })
                }
            }
        }
        Err(err) => {
            if let Some(diag) = err.http_diagnostic()
                && diag.is_actionable_rejection()
            {
                let bypass_hint = if has_explicit_backend_url {
                    "pass --signaling-url to target your signaling endpoint directly"
                } else {
                    "pass --signaling-url, or pass --no-discovery to connect directly to https://chatgpt.com/realtime/sd"
                };
                bail!(
                    "tbo/primary discovery failed at {backend_origin}: {} ({bypass_hint})",
                    creds.redact(&diag.to_string())
                );
            }
            if has_explicit_backend_url {
                bail!(
                    "tbo/primary discovery failed at {backend_origin}: {} (pass --signaling-url to target your signaling endpoint directly)",
                    creds.redact(&err.to_string())
                );
            }
            warn!(
                "tbo/primary discovery failed ({}); falling back to default signaling URL https://chatgpt.com/realtime/sd (pass --no-discovery to skip discovery)",
                creds.redact(&err.to_string())
            );
            Ok(ResolvedTarget { signaling_url: None, model: explicit_model, discovered: false })
        }
    }
}

fn format_connect_error(err: &TransceiverError, creds: &Credentials) -> anyhow::Error {
    if let TransceiverError::SignalingRejected { status, body } = err {
        let diag = BackendHttpDiagnostic::from_http_redacted(creds, *status, body);
        if diag.is_actionable_rejection() {
            return anyhow!("signaling rejected the session: {diag}");
        }
    }
    anyhow!("{}", creds.redact(&err.to_string()))
}

trait SessionTransport {
    fn next_event(&mut self) -> impl Future<Output = Option<ServerEvent>>;
    fn try_next_disconnect_diagnostic(&mut self) -> Option<ServerEvent>;
    fn closed_watcher(&self) -> watch::Receiver<bool>;
    fn push_video_frame(&self, frame: EncodedVideoFrame) -> impl Future<Output = Result<()>>;
    fn send_text(&self, text: String) -> impl Future<Output = Result<()>>;
    fn send_event(&self, ev: &ClientEvent) -> impl Future<Output = Result<()>>;
    fn send_command_results(
        &self,
        batch_seq: Option<u64>,
        results: Vec<CommandExecutionResult>,
    ) -> impl Future<Output = Result<()>>;
    fn close(&self) -> impl Future<Output = Result<()>>;
}

impl SessionTransport for SkydiveSession {
    async fn next_event(&mut self) -> Option<ServerEvent> {
        SkydiveSession::next_event(self).await
    }

    fn try_next_disconnect_diagnostic(&mut self) -> Option<ServerEvent> {
        SkydiveSession::try_next_disconnect_diagnostic(self)
    }

    fn closed_watcher(&self) -> watch::Receiver<bool> {
        SkydiveSession::closed_watcher(self)
    }

    async fn push_video_frame(&self, frame: EncodedVideoFrame) -> Result<()> {
        SkydiveSession::push_video_frame(self, frame.annex_b, frame.duration).await.map_err(Into::into)
    }

    async fn send_text(&self, text: String) -> Result<()> {
        SkydiveSession::send_text(self, text).await.map_err(Into::into)
    }

    async fn send_event(&self, ev: &ClientEvent) -> Result<()> {
        SkydiveSession::send_event(self, ev).await.map_err(Into::into)
    }

    async fn send_command_results(&self, batch_seq: Option<u64>, results: Vec<CommandExecutionResult>) -> Result<()> {
        SkydiveSession::send_command_results(self, batch_seq, results).await.map_err(Into::into)
    }

    async fn close(&self) -> Result<()> {
        SkydiveSession::close(self).await.map_err(Into::into)
    }
}

trait CommandRunner {
    fn execute(&self, command_id: &str, cmd: &CommandBody) -> impl Future<Output = CommandExecutionResult>;
    fn release_all(&self) -> impl Future<Output = Result<(), PlatformError>>;
    fn shutdown(&self) -> impl Future<Output = Result<(), PlatformError>>;
}

impl CommandRunner for DesktopCommandExecutor {
    async fn execute(&self, command_id: &str, cmd: &CommandBody) -> CommandExecutionResult {
        DesktopCommandExecutor::execute(self, command_id, cmd).await
    }

    async fn release_all(&self) -> Result<(), PlatformError> {
        DesktopCommandExecutor::release_all(self).await
    }

    async fn shutdown(&self) -> Result<(), PlatformError> {
        DesktopCommandExecutor::shutdown(self).await
    }
}

trait RunnerOutput {
    fn status(&mut self, title: &str);
    fn command_result(&mut self, command_id: &str, kind: &CommandKind, ok: bool);
    fn safety(&mut self, outcome: SafetyOutcome, explanation: Option<&str>);
    fn server_error(&mut self, code: Option<&str>, message: Option<&str>);
    fn session_closed(&mut self, reason: Option<CloseReason>, message: Option<&str>);
    fn transport_closed(&mut self);
    fn stream_closed(&mut self);
}

struct StdioOutput<'a> {
    creds: Option<&'a Credentials>,
}

impl<'a> StdioOutput<'a> {
    fn new(creds: &'a Credentials) -> Self {
        Self { creds: Some(creds) }
    }

    #[cfg(test)]
    fn unredacted() -> Self {
        Self { creds: None }
    }

    fn redact(&self, text: &str) -> String {
        self.creds.map_or_else(|| text.to_string(), |c| c.redact(text))
    }

    fn format_error(&self, code: Option<&str>, message: Option<&str>) -> String {
        let code = code.map(|c| self.redact(c));
        let message = message.map(|m| self.redact(m));
        format!("[error {:?}] {:?}", code, message)
    }

    fn format_closed(&self, reason: Option<CloseReason>, message: Option<&str>) -> String {
        let message = message.map(|m| self.redact(m));
        format!("[closed {:?}] {:?}", reason, message)
    }
}

impl RunnerOutput for StdioOutput<'_> {
    fn status(&mut self, title: &str) {
        println!("[status] {}", self.redact(title));
    }

    fn command_result(&mut self, command_id: &str, kind: &CommandKind, ok: bool) {
        println!("[cmd {command_id}] {kind:?} -> ok={ok}");
    }

    fn safety(&mut self, outcome: SafetyOutcome, explanation: Option<&str>) {
        let explanation = explanation.map(|e| self.redact(e));
        println!("[safety] {:?}: {:?}", outcome, explanation);
    }

    fn server_error(&mut self, code: Option<&str>, message: Option<&str>) {
        eprintln!("{}", self.format_error(code, message));
    }

    fn session_closed(&mut self, reason: Option<CloseReason>, message: Option<&str>) {
        println!("{}", self.format_closed(reason, message));
    }

    fn transport_closed(&mut self) {
        println!("Session transport closed.");
    }

    fn stream_closed(&mut self) {
        println!("Session stream closed.");
    }
}

fn emit_disconnect_diagnostic<O: RunnerOutput>(output: &mut O, event: ServerEvent) -> bool {
    match event {
        ServerEvent::Error { code, message } => {
            output.server_error(code.as_deref(), message.as_deref());
            false
        }
        ServerEvent::SessionClosed { reason, message } => {
            output.session_closed(reason, message.as_deref());
            true
        }
        _ => false,
    }
}

const TEARDOWN_DRAIN_IDLE_TIMEOUT: Duration = Duration::from_millis(20);
const TEARDOWN_DRAIN_MAX_WAIT: Duration = Duration::from_millis(75);

async fn drain_teardown_diagnostics<S, O>(
    session: &mut S,
    transport_closed: &watch::Receiver<bool>,
    buffered: impl Iterator<Item = ServerEvent>,
    drain_session_on_close: bool,
    output: &mut O,
) -> bool
where
    S: SessionTransport,
    O: RunnerOutput,
{
    // One shared deadline bounds the entire teardown drain (buffered output, synchronous queue
    // drain, and asynchronous reads even if `transport_closed` flips mid-drain), so neither an
    // active flood nor a slow inbound sender can stall process exit.
    let deadline = std::time::Instant::now() + TEARDOWN_DRAIN_MAX_WAIT;
    let mut saw_session_closed = false;
    for event in buffered {
        if std::time::Instant::now() >= deadline {
            return saw_session_closed;
        }
        if emit_disconnect_diagnostic(output, event) {
            saw_session_closed = true;
        }
    }

    while std::time::Instant::now() < deadline {
        let Some(event) = session.try_next_disconnect_diagnostic() else {
            break;
        };
        if emit_disconnect_diagnostic(output, event) {
            saw_session_closed = true;
        }
    }

    if drain_session_on_close {
        loop {
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                break;
            }
            let wait = if *transport_closed.borrow() { remaining } else { TEARDOWN_DRAIN_IDLE_TIMEOUT.min(remaining) };
            match tokio::time::timeout(wait, session.next_event()).await {
                Ok(Some(event)) => {
                    if emit_disconnect_diagnostic(output, event) {
                        saw_session_closed = true;
                    }
                }
                Ok(None) | Err(_) => break,
            }
        }
    }
    saw_session_closed
}

struct PendingEvents {
    queue: VecDeque<(ServerEvent, bool, usize)>,
    bytes: usize,
}

impl PendingEvents {
    fn new() -> Self {
        Self { queue: VecDeque::new(), bytes: 0 }
    }

    fn push(&mut self, ev: ServerEvent) -> bool {
        self.push_with_skip(ev, false)
    }

    fn push_with_skip(&mut self, ev: ServerEvent, skip_commands: bool) -> bool {
        let size = serde_json::to_vec(&ev).map(|v| v.len()).unwrap_or(0);
        if self.queue.len() >= MAX_PENDING_EVENTS || self.bytes.saturating_add(size) > MAX_PENDING_EVENT_BYTES {
            warn!(
                "Dropping deferred non-terminal event while busy (queued={}, bytes={})",
                self.queue.len(),
                self.bytes
            );
            return false;
        }
        self.bytes = self.bytes.saturating_add(size);
        self.queue.push_back((ev, skip_commands, size));
        true
    }

    fn mark_all_cancelled(&mut self) {
        for (_, skip_commands, _) in &mut self.queue {
            *skip_commands = true;
        }
    }

    fn drain_cancelled_command_results(&mut self) -> Vec<(Option<u64>, Vec<CommandExecutionResult>)> {
        let mut drained = Vec::new();
        let mut kept = VecDeque::new();
        let mut kept_bytes = 0usize;
        while let Some((ev, skip_commands, size)) = self.queue.pop_front() {
            match ev {
                ServerEvent::ComputerCommands { batch_seq, updates } => {
                    let skipped: Vec<CommandExecutionResult> = updates
                        .into_iter()
                        .filter(|u| u.op == CommandUpdateOp::Ready && u.command.is_some())
                        .map(|u| skipped_command(u.id, "input batch cancelled"))
                        .collect();
                    if !skipped.is_empty() {
                        drained.push((batch_seq, skipped));
                    }
                }
                other => {
                    kept_bytes = kept_bytes.saturating_add(size);
                    kept.push_back((other, skip_commands, size));
                }
            }
        }
        self.queue = kept;
        self.bytes = kept_bytes;
        drained
    }

    fn pop_front(&mut self) -> Option<(ServerEvent, bool)> {
        let (ev, skip_commands, size) = self.queue.pop_front()?;
        self.bytes = self.bytes.saturating_sub(size);
        Some((ev, skip_commands))
    }

    fn drain_all(&mut self) -> impl Iterator<Item = ServerEvent> + '_ {
        self.bytes = 0;
        self.queue.drain(..).map(|(ev, _, _)| ev)
    }
}

fn has_executable_command(updates: &[opendyv_protocol::CommandUpdate]) -> bool {
    updates.iter().any(|u| u.op == CommandUpdateOp::Ready && u.command.is_some())
}

/// Splits a batch's `CommandExecutionResult` list into chunks guaranteed to fit within
/// `opendyv_protocol::MAX_EVENT_BYTES` so large cancelled/terminal batches never fail `EventTooLarge`.
fn chunk_command_results(
    batch_seq: Option<u64>,
    results: Vec<CommandExecutionResult>,
) -> Vec<Vec<CommandExecutionResult>> {
    if results.is_empty() {
        return Vec::new();
    }
    if (ClientEvent::ComputerCommandResults { batch_seq, results: results.clone() }).to_wire_bytes().is_ok() {
        return vec![results];
    }
    let envelope_bytes = ClientEvent::ComputerCommandResults { batch_seq, results: Vec::new() }
        .to_wire_bytes()
        .map(|b| b.len())
        .unwrap_or(64);
    let max_payload = opendyv_protocol::MAX_EVENT_BYTES.saturating_sub(envelope_bytes);

    let mut chunks = Vec::new();
    let mut current = Vec::new();
    let mut current_bytes = 0usize;
    for item in results {
        let item_bytes = serde_json::to_vec(&item).map(|b| b.len()).unwrap_or(0);
        let sep = usize::from(!current.is_empty());
        if !current.is_empty() && current_bytes.saturating_add(sep).saturating_add(item_bytes) > max_payload {
            chunks.push(std::mem::take(&mut current));
            current_bytes = 0;
        }
        current_bytes = current_bytes.saturating_add(usize::from(!current.is_empty())).saturating_add(item_bytes);
        current.push(item);
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

async fn send_command_results_chunked<S: SessionTransport>(
    session: &S,
    batch_seq: Option<u64>,
    results: Vec<CommandExecutionResult>,
) -> Result<()> {
    for chunk in chunk_command_results(batch_seq, results) {
        session.send_command_results(batch_seq, chunk).await?;
    }
    Ok(())
}

async fn handle_stdin_line<S: SessionTransport>(session: &S, overlay: &OverlayState, line: String) -> bool {
    if line == "/quit" || line == "/exit" {
        return true;
    }
    if line == "/clear" {
        overlay.clear();
        let _ = session.send_event(&ClientEvent::AnnotationsClear {}).await;
        return false;
    }
    if let Err(err) = session.send_text(line).await {
        error!("Failed to send prompt: {err}");
    }
    false
}

async fn wait_for_closed(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    while rx.changed().await.is_ok() {
        if *rx.borrow() {
            return;
        }
    }
    std::future::pending::<()>().await;
}

enum DefaultLoopExit {
    Shutdown,
    Quit,
    TerminalCommand,
    TransportClosed,
    TransportClosedWithEvent(Box<ServerEvent>),
    StreamClosed,
    SessionClosed(Box<ServerEvent>),
    DeferredOverflow,
    DeferredOverflowWithEvent(Box<ServerEvent>),
}

#[cfg(test)]
async fn run_event_loop<S, E, F>(
    session: &mut S,
    executor: &E,
    overlay: &OverlayState,
    frame_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    stdin_rx: &mut mpsc::Receiver<String>,
    shutdown: F,
) where
    S: SessionTransport,
    E: CommandRunner,
    F: Future<Output = ()>,
{
    let mut output = StdioOutput::unredacted();
    run_event_loop_with_output(session, executor, overlay, frame_rx, stdin_rx, shutdown, &mut output).await;
}

#[cfg(test)]
async fn run_event_loop_with_output<S, E, F, O>(
    session: &mut S,
    executor: &E,
    overlay: &OverlayState,
    frame_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    stdin_rx: &mut mpsc::Receiver<String>,
    shutdown: F,
    output: &mut O,
) where
    S: SessionTransport,
    E: CommandRunner,
    F: Future<Output = ()>,
    O: RunnerOutput,
{
    let stop_capture = AtomicBool::new(false);
    run_event_loop_with_stop_and_output(
        session,
        executor,
        overlay,
        frame_rx,
        stdin_rx,
        &stop_capture,
        shutdown,
        output,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn run_event_loop_with_stop_and_output<S, E, F, O>(
    session: &mut S,
    executor: &E,
    overlay: &OverlayState,
    frame_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    stdin_rx: &mut mpsc::Receiver<String>,
    stop_capture: &AtomicBool,
    shutdown: F,
    output: &mut O,
) where
    S: SessionTransport,
    E: CommandRunner,
    F: Future<Output = ()>,
    O: RunnerOutput,
{
    tokio::pin!(shutdown);
    let mut transport_closed = session.closed_watcher();
    let mut pending_events = PendingEvents::new();
    let mut pending_diagnostics: VecDeque<ServerEvent> = VecDeque::new();
    let mut pending_stdin: VecDeque<String> = VecDeque::new();
    let mut stdin_open = true;

    let exit = loop {
        if *transport_closed.borrow() {
            break DefaultLoopExit::TransportClosed;
        }
        if let Some(ev) = pending_diagnostics.pop_front() {
            emit_disconnect_diagnostic(output, ev);
            continue;
        }
        if let Some(line) = pending_stdin.pop_front() {
            if handle_stdin_line(session, overlay, line).await {
                break DefaultLoopExit::Quit;
            }
            continue;
        }

        let (event, skip_commands) = if let Some(ev) = pending_events.pop_front() {
            ev
        } else {
            tokio::select! {
                biased;
                _ = &mut shutdown => {
                    info!("Shutting down Skydive session");
                    break DefaultLoopExit::Shutdown;
                }
                _ = wait_for_closed(&mut transport_closed) => {
                    break DefaultLoopExit::TransportClosed;
                }
                maybe_line = stdin_rx.recv(), if stdin_open => {
                    match maybe_line {
                        Some(line) => {
                            if handle_stdin_line(session, overlay, line).await {
                                break DefaultLoopExit::Quit;
                            }
                        }
                        None => {
                            stdin_open = false;
                        }
                    }
                    continue;
                }
                ev = session.next_event() => {
                    let Some(event) = ev else {
                        break DefaultLoopExit::StreamClosed;
                    };
                    if *transport_closed.borrow() {
                        break DefaultLoopExit::TransportClosedWithEvent(Box::new(event));
                    }
                    (event, false)
                }
                Some(frame) = frame_rx.recv() => {
                    if let Err(err) = session.push_video_frame(frame).await {
                        warn!("Failed to push H.264 frame: {err}");
                    }
                    continue;
                }
            }
        };

        match event {
            ServerEvent::ComputerLabelUpdated { title, .. } => {
                if let Some(t) = title {
                    output.status(&t);
                    overlay.set_status_label(Some(t));
                }
            }
            ServerEvent::ComputerCommands { batch_seq, updates } => {
                let mut results = Vec::new();
                let mut extra_results: Vec<(Option<u64>, Vec<CommandExecutionResult>)> = Vec::new();
                let mut exit_reason: Option<DefaultLoopExit> = None;
                let mut skip_send_results = false;
                let mut batch_cancelled = skip_commands || updates.iter().any(|u| u.op == CommandUpdateOp::Cancelled);
                if batch_cancelled {
                    pending_events.mark_all_cancelled();
                    if let Err(err) = executor.release_all().await {
                        warn!("Failed to release held inputs on cancelled command batch: {err}");
                    }
                }

                for u in updates {
                    if *transport_closed.borrow() {
                        exit_reason = Some(DefaultLoopExit::TransportClosed);
                        skip_send_results = true;
                        break;
                    }
                    if u.op == CommandUpdateOp::Ready
                        && let Some(cmd) = u.command
                    {
                        let is_terminal = matches!(cmd.kind, CommandKind::Stop | CommandKind::Hangup);
                        if (batch_cancelled && !is_terminal) || exit_reason.is_some() {
                            results.push(skipped_command(u.id, "input batch cancelled"));
                            continue;
                        }
                        let res = {
                            let exec_fut = executor.execute(&u.id, &cmd);
                            tokio::pin!(exec_fut);

                            loop {
                                tokio::select! {
                                    biased;
                                    _ = &mut shutdown => {
                                        info!("Shutting down Skydive session during command execution");
                                        exit_reason = Some(DefaultLoopExit::Shutdown);
                                        skip_send_results = true;
                                        break None;
                                    }
                                    _ = wait_for_closed(&mut transport_closed) => {
                                        exit_reason = Some(DefaultLoopExit::TransportClosed);
                                        skip_send_results = true;
                                        break None;
                                    }
                                    maybe_line = stdin_rx.recv(), if stdin_open => {
                                        match maybe_line {
                                            Some(line) if line == "/quit" || line == "/exit" => {
                                                info!("Exiting Skydive session on {line} during command execution");
                                                exit_reason = Some(DefaultLoopExit::Quit);
                                                skip_send_results = true;
                                                break None;
                                            }
                                            Some(line) => {
                                                if pending_stdin.len() < MAX_PENDING_STDIN {
                                                    pending_stdin.push_back(line);
                                                } else {
                                                    warn!("Dropping deferred stdin line while command batch is busy");
                                                }
                                            }
                                            None => {
                                                stdin_open = false;
                                            }
                                        }
                                    }
                                    next_ev = session.next_event() => {
                                        match next_ev {
                                            None => {
                                                exit_reason = Some(DefaultLoopExit::StreamClosed);
                                                skip_send_results = true;
                                                break None;
                                            }
                                            Some(ev) if *transport_closed.borrow() => {
                                                exit_reason = Some(DefaultLoopExit::TransportClosedWithEvent(Box::new(ev)));
                                                skip_send_results = true;
                                                break None;
                                            }
                                            Some(ev @ ServerEvent::SessionClosed { .. }) => {
                                                exit_reason = Some(DefaultLoopExit::SessionClosed(Box::new(ev)));
                                                skip_send_results = true;
                                                break None;
                                            }
                                            Some(ev @ ServerEvent::Error { .. }) => {
                                                if pending_diagnostics.len() < MAX_PENDING_DIAGNOSTICS {
                                                    pending_diagnostics.push_back(ev);
                                                } else {
                                                    warn!(
                                                        "Deferred diagnostic queue overflowed during active command; tearing down session"
                                                    );
                                                    exit_reason = Some(DefaultLoopExit::DeferredOverflowWithEvent(Box::new(ev)));
                                                    skip_send_results = true;
                                                    break None;
                                                }
                                            }
                                            Some(ServerEvent::ComputerCommands { batch_seq: term_seq, updates })
                                                if updates.iter().any(|u| {
                                                    u.op == CommandUpdateOp::Ready
                                                        && u.command.as_ref().is_some_and(|c| {
                                                            matches!(c.kind, CommandKind::Stop | CommandKind::Hangup)
                                                        })
                                                }) =>
                                            {
                                                info!("Exiting Skydive session on Stop/Hangup batch during active command");
                                                exit_reason = Some(DefaultLoopExit::TerminalCommand);
                                                batch_cancelled = true;
                                                extra_results.extend(pending_events.drain_cancelled_command_results());
                                                let term_results: Vec<CommandExecutionResult> = updates
                                                    .into_iter()
                                                    .filter_map(|tu| {
                                                        if tu.op != CommandUpdateOp::Ready {
                                                            return None;
                                                        }
                                                        let tcmd = tu.command?;
                                                        if matches!(tcmd.kind, CommandKind::Stop | CommandKind::Hangup) {
                                                            Some(CommandExecutionResult {
                                                                command_id: tu.id,
                                                                ok: true,
                                                                error: None,
                                                                output: None,
                                                                timing: None,
                                                            })
                                                        } else {
                                                            Some(skipped_command(tu.id, "input batch cancelled"))
                                                        }
                                                    })
                                                    .collect();
                                                if !term_results.is_empty() {
                                                    extra_results.push((term_seq, term_results));
                                                }
                                                break Some(skipped_command(u.id.clone(), "input batch cancelled"));
                                            }
                                            Some(ServerEvent::ComputerCommands { batch_seq, updates }) => {
                                                let has_cancel =
                                                    updates.iter().any(|u| u.op == CommandUpdateOp::Cancelled);
                                                if has_cancel {
                                                    info!("Cancelling active and deferred command batches on server Cancelled update");
                                                    batch_cancelled = true;
                                                    pending_events.mark_all_cancelled();
                                                    if has_executable_command(&updates) {
                                                        let ready_updates = updates
                                                            .into_iter()
                                                            .filter(|u| {
                                                                u.op == CommandUpdateOp::Ready && u.command.is_some()
                                                            })
                                                            .collect();
                                                        let filtered = ServerEvent::ComputerCommands {
                                                            batch_seq,
                                                            updates: ready_updates,
                                                        };
                                                        if !pending_events.push_with_skip(filtered, true) {
                                                            warn!(
                                                                "Deferred command queue overflowed during cancellation; tearing down session"
                                                            );
                                                            exit_reason = Some(DefaultLoopExit::DeferredOverflow);
                                                            skip_send_results = true;
                                                            break None;
                                                        }
                                                    }
                                                    break Some(skipped_command(u.id.clone(), "input batch cancelled"));
                                                }
                                                if !has_executable_command(&updates) {
                                                    // Streaming Begin/Delta-only updates carry no
                                                    // executable work; ignore them rather than filling the queue.
                                                    continue;
                                                }
                                                let ready_updates = updates
                                                    .into_iter()
                                                    .filter(|u| u.op == CommandUpdateOp::Ready && u.command.is_some())
                                                    .collect();
                                                let filtered = ServerEvent::ComputerCommands {
                                                    batch_seq,
                                                    updates: ready_updates,
                                                };
                                                if !pending_events.push(filtered) {
                                                    warn!(
                                                        "Deferred command queue overflowed during active command; tearing down session"
                                                    );
                                                    exit_reason = Some(DefaultLoopExit::DeferredOverflow);
                                                    skip_send_results = true;
                                                    break None;
                                                }
                                            }
                                            Some(other_ev) => {
                                                pending_events.push(other_ev);
                                            }
                                        }
                                    }
                                    res = &mut exec_fut => {
                                        break Some(res);
                                    }
                                }
                            }
                        };
                        if batch_cancelled
                            && exit_reason.is_none()
                            && let Err(err) = executor.release_all().await
                        {
                            warn!("Failed to release held inputs after remote cancellation: {err}");
                        }

                        let Some(res) = res else {
                            break;
                        };
                        output.command_result(&u.id, &cmd.kind, res.ok);
                        results.push(res);
                        if is_terminal {
                            info!("Exiting Skydive session on {:?} command", cmd.kind);
                            exit_reason = Some(DefaultLoopExit::TerminalCommand);
                            break;
                        }
                    }
                }
                if !skip_send_results {
                    if !results.is_empty()
                        && let Err(err) = send_command_results_chunked(session, batch_seq, results).await
                    {
                        warn!("Failed to send command results: {err}");
                    }
                    for (extra_seq, extra_res) in extra_results {
                        if !extra_res.is_empty()
                            && let Err(err) = send_command_results_chunked(session, extra_seq, extra_res).await
                        {
                            warn!("Failed to send cancelled batch results: {err}");
                        }
                    }
                }
                if let Some(reason) = exit_reason {
                    break reason;
                }
            }
            ServerEvent::ComputerSafetyFinished { outcome, explanation, .. } => {
                output.safety(outcome, explanation.as_deref());
            }
            ServerEvent::Error { code, message } => {
                output.server_error(code.as_deref(), message.as_deref());
            }
            ev @ ServerEvent::SessionClosed { .. } => {
                break DefaultLoopExit::SessionClosed(Box::new(ev));
            }
            other => {
                info!("Event: {:?}", other);
            }
        }
    };

    if let Err(err) = executor.shutdown().await {
        warn!("Failed to release held inputs during session teardown: {err}");
    }
    // Stop screen capture and close the session BEFORE draining teardown diagnostics so capture
    // halts immediately and `TransceiverPeer::close()` flushes any WebRTC driver-staged diagnostics.
    stop_capture.store(true, Ordering::Relaxed);
    let _ = session.close().await;

    let buffered = pending_diagnostics.into_iter().chain(pending_events.drain_all());
    match exit {
        DefaultLoopExit::TransportClosed => {
            let saw_closed = drain_teardown_diagnostics(session, &transport_closed, buffered, true, output).await;
            if !saw_closed {
                output.transport_closed();
            }
        }
        DefaultLoopExit::TransportClosedWithEvent(ev) => {
            let saw_closed = drain_teardown_diagnostics(
                session,
                &transport_closed,
                buffered.chain(std::iter::once(*ev)),
                true,
                output,
            )
            .await;
            if !saw_closed {
                output.transport_closed();
            }
        }
        DefaultLoopExit::StreamClosed => {
            let saw_closed = drain_teardown_diagnostics(session, &transport_closed, buffered, false, output).await;
            if !saw_closed {
                output.stream_closed();
            }
        }
        DefaultLoopExit::SessionClosed(ev) | DefaultLoopExit::DeferredOverflowWithEvent(ev) => {
            let _ = drain_teardown_diagnostics(
                session,
                &transport_closed,
                buffered.chain(std::iter::once(*ev)),
                true,
                output,
            )
            .await;
        }
        DefaultLoopExit::TerminalCommand
        | DefaultLoopExit::DeferredOverflow
        | DefaultLoopExit::Shutdown
        | DefaultLoopExit::Quit => {
            let _ = drain_teardown_diagnostics(session, &transport_closed, buffered, true, output).await;
        }
    }
}

async fn send_initial_prompt<S, O>(
    session: &mut S,
    prompt: String,
    stop_capture: &AtomicBool,
    output: &mut O,
) -> Result<()>
where
    S: SessionTransport,
    O: RunnerOutput,
{
    println!("> {prompt}");
    if let Err(err) = session.send_text(prompt).await {
        stop_capture.store(true, Ordering::Relaxed);
        let _ = session.close().await;
        let transport_closed = session.closed_watcher();
        let _ = drain_teardown_diagnostics(session, &transport_closed, std::iter::empty(), true, output).await;
        return Err(err);
    }
    Ok(())
}

pub async fn run_session(opts: RunOptions) -> Result<()> {
    let creds = resolve_credentials().await?;
    info!("Authenticated ({creds})");

    let target =
        resolve_session_target(&creds, opts.signaling_url, opts.backend_url.as_deref(), opts.no_discovery, opts.model)
            .await?;

    let detected_backend = (!opts.dry_run).then(|| detect_input_backend(detect_display_server()));
    let primary = if opts.dry_run {
        primary_display().unwrap_or(DisplayInfo {
            id: 0,
            name: "Primary".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: true,
        })
    } else {
        list_displays_detailed()?.primary_for_input_backend(detected_backend.expect("checked non-dry-run"))?
    };
    let overlay = Arc::new(OverlayState::new());
    let executor = DesktopCommandExecutor::new(
        ExecutorConfig { dry_run: opts.dry_run, display: primary.clone(), force_backend: detected_backend },
        Arc::clone(&overlay),
    )?;
    let perfuncted = executor.backend() == InputBackendKind::LinuxPerfuncted;

    info!(
        "Platform monitor={} ({}x{}), input backend={:?}",
        primary.name,
        primary.width,
        primary.height,
        executor.backend()
    );

    let mut peer = PeerConfig::default();
    if let Some(ice_servers) = opts.ice_servers {
        peer.ice_servers = ice_servers;
    }
    let cfg = SessionConfig {
        signaling_url: target.signaling_url,
        peer,
        model: target.model,
        reasoning_effort: opts.reasoning_effort,
        enable_audio: true,
        enable_ink: true,
        enable_inspect: true,
        ..Default::default()
    };

    let mut session = SkydiveSession::connect(&creds, cfg).await.map_err(|err| format_connect_error(&err, &creds))?;
    println!("Connected to Skydive session {}", creds.redact(&session.session_id));

    // Spawn screen capture + H.264 encoder thread (if enabled).
    let (frame_tx, mut frame_rx) = mpsc::channel(4);
    let stop_capture = Arc::new(std::sync::atomic::AtomicBool::new(false));
    if !opts.no_video {
        let stop_flag = Arc::clone(&stop_capture);
        let fps = opts.fps.max(1);
        let max_width = opts.max_width;
        std::thread::spawn(move || {
            match if perfuncted {
                H264ScreenCapturer::open_display(&primary, max_width, fps)
            } else {
                H264ScreenCapturer::open_primary(max_width, fps)
            } {
                Ok(mut capturer) => {
                    let (w, h) = capturer.dimensions();
                    info!("Started H.264 screen capture at {w}x{h} @ {fps} fps");
                    let interval = Duration::from_secs_f64(1.0 / fps as f64);
                    while !stop_flag.load(std::sync::atomic::Ordering::Relaxed) {
                        let tick = std::time::Instant::now();
                        match capturer.capture_and_encode() {
                            Ok(frame) => {
                                let _ = frame_tx.try_send(frame);
                            }
                            Err(err) => {
                                warn!("Screen capture frame failed: {err}");
                            }
                        }
                        if let Some(rem) = interval.checked_sub(tick.elapsed()) {
                            std::thread::sleep(rem);
                        }
                    }
                }
                Err(err) => {
                    warn!("Screen capture unavailable ({err}); continuing without video stream");
                }
            }
        });
    }

    let mut output = StdioOutput::new(&creds);
    if let Some(prompt) = opts.initial_prompt
        && let Err(err) = send_initial_prompt(&mut session, prompt, &stop_capture, &mut output).await
    {
        executor.cancel_owned_input().await;
        stop_capture.store(true, Ordering::Relaxed);
        return Err(err);
    }

    // Read stdin on a detached OS thread outside Tokio's blocking pool so an idle stdin read
    // never blocks runtime shutdown when the session exits via Stop, Hangup, SessionClosed, or Ctrl-C.
    let (stdin_tx, mut stdin_rx) = mpsc::channel::<String>(16);
    let _ = std::thread::Builder::new().name("opendyv-stdin".into()).spawn(move || {
        let stdin = std::io::stdin();
        for line in stdin.lock().lines() {
            let Ok(line) = line else {
                break;
            };
            let trimmed = line.trim().to_string();
            if !trimmed.is_empty() && stdin_tx.blocking_send(trimmed).is_err() {
                break;
            }
        }
    });

    println!("Type a prompt and press Enter (or Ctrl-C to stop):");

    if perfuncted {
        return run_perfuncted_session_with_output(
            &mut session,
            &executor,
            &overlay,
            &mut frame_rx,
            &mut stdin_rx,
            &stop_capture,
            async {
                let _ = tokio::signal::ctrl_c().await;
            },
            &mut output,
        )
        .await;
    }

    run_event_loop_with_stop_and_output(
        &mut session,
        &executor,
        &overlay,
        &mut frame_rx,
        &mut stdin_rx,
        &stop_capture,
        async {
            let _ = tokio::signal::ctrl_c().await;
        },
        &mut output,
    )
    .await;

    executor.cancel_owned_input().await;
    stop_capture.store(true, Ordering::Relaxed);
    Ok(())
}

trait PerfunctedExecutor {
    fn execute(&self, command_id: &str, cmd: &CommandBody) -> impl Future<Output = CommandExecutionResult>;
    fn execute_cancellable<'a>(
        &'a self,
        command_id: &'a str,
        cmd: &'a CommandBody,
        cancellation: Option<&'a watch::Receiver<bool>>,
    ) -> impl Future<Output = CommandExecutionResult> + 'a;
    fn cancel_owned_input(&self) -> impl Future<Output = ()>;
}

impl PerfunctedExecutor for DesktopCommandExecutor {
    async fn execute(&self, command_id: &str, cmd: &CommandBody) -> CommandExecutionResult {
        DesktopCommandExecutor::execute(self, command_id, cmd).await
    }

    async fn execute_cancellable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        cancellation: Option<&watch::Receiver<bool>>,
    ) -> CommandExecutionResult {
        DesktopCommandExecutor::execute_cancellable(self, command_id, cmd, cancellation).await
    }

    async fn cancel_owned_input(&self) {
        DesktopCommandExecutor::cancel_owned_input(self).await
    }
}

async fn cancel_action<E: PerfunctedExecutor>(
    executor: &E,
    cancel: &watch::Sender<bool>,
    action: Pin<&mut impl Future>,
    action_started: bool,
) {
    cancel.send_replace(true);
    if action_started {
        action.await;
    }
    executor.cancel_owned_input().await;
}

struct StdinState<'a> {
    rx: &'a mut mpsc::Receiver<String>,
    open: bool,
    pending: VecDeque<String>,
}

#[derive(Debug)]
enum PerfunctedBatchOutcome {
    Completed(Vec<CommandExecutionResult>),
    Interrupted,
    Quit,
    TransportClosed,
    TransportClosedWithEvent(Box<ServerEvent>),
    StreamClosed,
    SessionClosed { reason: Option<CloseReason>, message: Option<String> },
    DeferredOverflow(Box<ServerEvent>),
    StreamingOverload,
}

enum PerfunctedLoopExit {
    Shutdown,
    Quit,
    TransportClosed,
    TransportClosedWithEvent(Box<ServerEvent>),
    StreamClosed,
    SessionClosed(Box<ServerEvent>),
    SendResultsFailed,
    DeferredOverflow(Box<ServerEvent>),
    StreamingOverload,
}

#[cfg(test)]
async fn run_perfuncted_session<S, E, F>(
    session: &mut S,
    executor: &E,
    overlay: &OverlayState,
    frame_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    stdin_rx: &mut mpsc::Receiver<String>,
    stop_capture: &AtomicBool,
    shutdown: F,
) -> Result<()>
where
    S: SessionTransport,
    E: PerfunctedExecutor,
    F: Future<Output = ()>,
{
    let mut output = StdioOutput::unredacted();
    run_perfuncted_session_with_output(
        session,
        executor,
        overlay,
        frame_rx,
        stdin_rx,
        stop_capture,
        shutdown,
        &mut output,
    )
    .await
}

#[cfg(test)]
async fn run_perfuncted_event_loop_with_output<S, E, F, O>(
    session: &mut S,
    executor: &E,
    overlay: &OverlayState,
    frame_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    stdin_rx: &mut mpsc::Receiver<String>,
    shutdown: F,
    output: &mut O,
) where
    S: SessionTransport,
    E: PerfunctedExecutor,
    F: Future<Output = ()>,
    O: RunnerOutput,
{
    let stop_capture = AtomicBool::new(false);
    let _ = run_perfuncted_session_with_output(
        session,
        executor,
        overlay,
        frame_rx,
        stdin_rx,
        &stop_capture,
        shutdown,
        output,
    )
    .await;
}

#[allow(clippy::too_many_arguments)]
async fn run_perfuncted_session_with_output<S, E, F, O>(
    session: &mut S,
    executor: &E,
    overlay: &OverlayState,
    frame_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    stdin_rx: &mut mpsc::Receiver<String>,
    stop_capture: &AtomicBool,
    shutdown: F,
    output: &mut O,
) -> Result<()>
where
    S: SessionTransport,
    E: PerfunctedExecutor,
    F: Future<Output = ()>,
    O: RunnerOutput,
{
    tokio::pin!(shutdown);
    let mut transport_closed = session.closed_watcher();
    let mut deferred = DeferredEvents::new();
    let mut frame_open = true;
    let mut stdin = StdinState { rx: stdin_rx, open: true, pending: VecDeque::new() };
    let mut result = Ok(());

    enum OuterEvent {
        Shutdown,
        TransportClosed,
        Frame(Option<EncodedVideoFrame>),
        Stdin(Option<String>),
        Session(Option<(ServerEvent, bool)>),
    }

    let exit = 'session: loop {
        if *transport_closed.borrow() {
            break 'session PerfunctedLoopExit::TransportClosed;
        }
        if let Some(line) = stdin.pending.pop_front() {
            if handle_stdin_line(session, overlay, line).await {
                break 'session PerfunctedLoopExit::Quit;
            }
            continue;
        }
        let outer = tokio::select! {
            biased;
            _ = &mut shutdown => OuterEvent::Shutdown,
            _ = wait_for_closed(&mut transport_closed) => OuterEvent::TransportClosed,
            ev = async {
                tokio::select! {
                    maybe_frame = frame_rx.recv(), if frame_open => OuterEvent::Frame(maybe_frame),
                    maybe_line = stdin.rx.recv(), if stdin.open => OuterEvent::Stdin(maybe_line),
                    ev = next_runner_event(&mut deferred, async || session.next_event().await) => {
                        OuterEvent::Session(ev)
                    }
                }
            } => ev,
        };
        match outer {
            OuterEvent::Shutdown => {
                info!("Shutting down Skydive session");
                break 'session PerfunctedLoopExit::Shutdown;
            }
            OuterEvent::TransportClosed => {
                break 'session PerfunctedLoopExit::TransportClosed;
            }
            OuterEvent::Frame(maybe_frame) => match maybe_frame {
                Some(frame) => {
                    if let Err(err) = session.push_video_frame(frame).await {
                        warn!("Failed to push H.264 frame: {err}");
                    }
                }
                None => {
                    frame_open = false;
                }
            },
            OuterEvent::Stdin(maybe_line) => match maybe_line {
                Some(line) => {
                    if handle_stdin_line(session, overlay, line).await {
                        break 'session PerfunctedLoopExit::Quit;
                    }
                }
                None => {
                    stdin.open = false;
                }
            },
            OuterEvent::Session(ev) => {
                let Some((event, skip_commands)) = ev else {
                    break 'session PerfunctedLoopExit::StreamClosed;
                };
                if *transport_closed.borrow() {
                    deferred.push_front((event, true));
                    break 'session PerfunctedLoopExit::TransportClosed;
                }
                match event {
                    ServerEvent::ComputerLabelUpdated { title, .. } => {
                        if let Some(t) = title {
                            output.status(&t);
                            overlay.set_status_label(Some(t));
                        }
                    }
                    ServerEvent::ComputerCommands { batch_seq, updates } => {
                        match run_perfuncted_batch_with_stdin(
                            executor,
                            updates,
                            skip_commands,
                            &mut deferred,
                            &mut transport_closed,
                            &mut stdin,
                            shutdown.as_mut(),
                            async || session.next_event().await,
                            output,
                        )
                        .await
                        {
                            PerfunctedBatchOutcome::Completed(results) => {
                                if !results.is_empty()
                                    && let Err(err) = session.send_command_results(batch_seq, results).await
                                {
                                    warn!("Failed to send command results: {err}");
                                    break 'session PerfunctedLoopExit::SendResultsFailed;
                                }
                            }
                            PerfunctedBatchOutcome::Interrupted => {
                                info!("Shutting down Skydive session");
                                break 'session PerfunctedLoopExit::Shutdown;
                            }
                            PerfunctedBatchOutcome::Quit => {
                                break 'session PerfunctedLoopExit::Quit;
                            }
                            PerfunctedBatchOutcome::TransportClosed => {
                                break 'session PerfunctedLoopExit::TransportClosed;
                            }
                            PerfunctedBatchOutcome::TransportClosedWithEvent(ev) => {
                                break 'session PerfunctedLoopExit::TransportClosedWithEvent(ev);
                            }
                            PerfunctedBatchOutcome::StreamClosed => {
                                break 'session PerfunctedLoopExit::StreamClosed;
                            }
                            PerfunctedBatchOutcome::SessionClosed { reason, message } => {
                                break 'session PerfunctedLoopExit::SessionClosed(Box::new(
                                    ServerEvent::SessionClosed { reason, message },
                                ));
                            }
                            PerfunctedBatchOutcome::DeferredOverflow(ev) => {
                                let err = anyhow!(
                                    "Perfuncted deferred event queue overflowed (limit {MAX_PERFUNCTED_DEFERRED_EVENTS} queued events) while a command was pending"
                                );
                                error!("{err}");
                                result = Err(err);
                                break 'session PerfunctedLoopExit::DeferredOverflow(ev);
                            }
                            PerfunctedBatchOutcome::StreamingOverload => {
                                let err = anyhow!(
                                    "Perfuncted streaming command updates overflowed (limit {MAX_PERFUNCTED_DEFERRED_EVENTS} consecutive updates without command progress) while a command was pending"
                                );
                                error!("{err}");
                                result = Err(err);
                                break 'session PerfunctedLoopExit::StreamingOverload;
                            }
                        }
                    }
                    ServerEvent::ComputerSafetyFinished { outcome, explanation, .. } => {
                        if outcome != SafetyOutcome::Allowed {
                            executor.cancel_owned_input().await;
                        }
                        output.safety(outcome, explanation.as_deref());
                    }
                    ServerEvent::Error { code, message } => {
                        executor.cancel_owned_input().await;
                        output.server_error(code.as_deref(), message.as_deref());
                    }
                    ev @ ServerEvent::SessionClosed { .. } => {
                        break 'session PerfunctedLoopExit::SessionClosed(Box::new(ev));
                    }
                    other => {
                        info!("Event: {:?}", other);
                    }
                }
            }
        }
    };

    executor.cancel_owned_input().await;
    stop_capture.store(true, Ordering::Relaxed);
    // Close the session BEFORE draining teardown diagnostics so `TransceiverPeer::close()`
    // flushes any diagnostics still staged in WebRTC's driver queue before the drain runs.
    let _ = session.close().await;

    let buffered = deferred.into_iter().map(|(ev, _)| ev);
    match exit {
        PerfunctedLoopExit::TransportClosed => {
            let saw_closed = drain_teardown_diagnostics(session, &transport_closed, buffered, true, output).await;
            if !saw_closed {
                output.transport_closed();
            }
        }
        PerfunctedLoopExit::TransportClosedWithEvent(ev) => {
            let saw_closed = drain_teardown_diagnostics(
                session,
                &transport_closed,
                buffered.chain(std::iter::once(*ev)),
                true,
                output,
            )
            .await;
            if !saw_closed {
                output.transport_closed();
            }
        }
        PerfunctedLoopExit::StreamClosed => {
            let saw_closed = drain_teardown_diagnostics(session, &transport_closed, buffered, false, output).await;
            if !saw_closed {
                output.stream_closed();
            }
        }
        PerfunctedLoopExit::SessionClosed(ev) | PerfunctedLoopExit::DeferredOverflow(ev) => {
            let _ = drain_teardown_diagnostics(
                session,
                &transport_closed,
                buffered.chain(std::iter::once(*ev)),
                true,
                output,
            )
            .await;
        }
        PerfunctedLoopExit::SendResultsFailed
        | PerfunctedLoopExit::Shutdown
        | PerfunctedLoopExit::Quit
        | PerfunctedLoopExit::StreamingOverload => {
            let _ = drain_teardown_diagnostics(session, &transport_closed, buffered, true, output).await;
        }
    }

    result
}

type DeferredEvents = VecDeque<(ServerEvent, bool)>;

async fn next_runner_event(
    deferred: &mut DeferredEvents,
    mut next_event: impl AsyncFnMut() -> Option<ServerEvent>,
) -> Option<(ServerEvent, bool)> {
    match deferred.pop_front() {
        Some(event) => Some(event),
        None => next_event().await.map(|event| (event, false)),
    }
}

fn interrupts_input(event: &ServerEvent) -> bool {
    match event {
        ServerEvent::ComputerCommands { updates, .. } => updates.iter().any(|u| {
            u.op == CommandUpdateOp::Cancelled
                || (u.op == CommandUpdateOp::Ready && u.command.as_ref().is_some_and(|cmd| stops_input(&cmd.kind)))
        }),
        ServerEvent::ComputerSafetyFinished { outcome, .. } => *outcome != SafetyOutcome::Allowed,
        ServerEvent::Error { .. } => true,
        _ => false,
    }
}

fn is_streaming_only_command_batch(event: &ServerEvent) -> bool {
    matches!(
        event,
        ServerEvent::ComputerCommands { updates, .. }
            if !updates.iter().any(|u| {
                u.op == CommandUpdateOp::Cancelled
                    || (u.op == CommandUpdateOp::Ready && u.command.is_some())
            })
    )
}

fn stops_input(kind: &CommandKind) -> bool {
    matches!(kind, CommandKind::Stop | CommandKind::Hangup | CommandKind::CancelConfirmation)
}

fn skipped_command(command_id: String, reason: &str) -> CommandExecutionResult {
    CommandExecutionResult { command_id, ok: false, error: Some(reason.into()), output: None, timing: None }
}

#[cfg(test)]
async fn run_perfuncted_batch<E: PerfunctedExecutor>(
    executor: &E,
    updates: Vec<CommandUpdate>,
    skip_commands: bool,
    deferred: &mut DeferredEvents,
    interrupt: Pin<&mut impl Future>,
    next_event: impl AsyncFnMut() -> Option<ServerEvent>,
) -> PerfunctedBatchOutcome {
    let (_closed_tx, mut transport_closed) = watch::channel(false);
    let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
    let mut stdin = StdinState { rx: &mut stdin_rx, open: false, pending: VecDeque::new() };
    let mut output = StdioOutput::unredacted();
    run_perfuncted_batch_with_stdin(
        executor,
        updates,
        skip_commands,
        deferred,
        &mut transport_closed,
        &mut stdin,
        interrupt,
        next_event,
        &mut output,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_perfuncted_batch_with_stdin<E: PerfunctedExecutor, O: RunnerOutput>(
    executor: &E,
    updates: Vec<CommandUpdate>,
    skip_commands: bool,
    deferred: &mut DeferredEvents,
    transport_closed: &mut watch::Receiver<bool>,
    stdin: &mut StdinState<'_>,
    mut interrupt: Pin<&mut impl Future>,
    mut next_event: impl AsyncFnMut() -> Option<ServerEvent>,
    output: &mut O,
) -> PerfunctedBatchOutcome {
    let mut results = Vec::new();
    let mut skip = (skip_commands || updates.iter().any(|u| u.op == CommandUpdateOp::Cancelled))
        .then_some("input batch cancelled");
    if skip.is_some() {
        executor.cancel_owned_input().await;
    }
    for update in updates {
        if *transport_closed.borrow() {
            executor.cancel_owned_input().await;
            return PerfunctedBatchOutcome::TransportClosed;
        }
        let Some(cmd) = update.command.filter(|_| update.op == CommandUpdateOp::Ready) else { continue };
        if let Some(reason) = skip {
            if stops_input(&cmd.kind) {
                // An earlier batch has already stopped. Acknowledge this
                // control command without executing any queued input.
                results.push(executor.execute(&update.id, &cmd).await);
            } else {
                results.push(skipped_command(update.id, reason));
            }
            continue;
        }
        let (cancel, signal) = watch::channel(false);
        let mut action = std::pin::pin!(executor.execute_cancellable(&update.id, &cmd, Some(&signal)));
        let mut action_started = false;
        let mut streaming_streak = 0usize;
        loop {
            // Keep `interrupt`, `transport_closed`, `stdin`, and `next_event()` strictly ahead of
            // `action` both before the first poll and across every suspension point, so buffered
            // cancellations, stops, `/quit`, and disconnects always beat input injection. Reset
            // `streaming_streak` whenever `action` is polled (meaning `next_event()` yielded
            // Pending), and abort with an explicit overload error if an uninterrupted stream of
            // Begin/Delta updates would starve command progress or leave held input unreleased.
            tokio::select! {
                biased;
                _ = &mut interrupt => {
                    cancel_action(executor, &cancel, action, action_started).await;
                    return PerfunctedBatchOutcome::Interrupted;
                }
                _ = wait_for_closed(transport_closed) => {
                    cancel_action(executor, &cancel, action, action_started).await;
                    return PerfunctedBatchOutcome::TransportClosed;
                }
                maybe_line = stdin.rx.recv(), if stdin.open => {
                    match maybe_line {
                        Some(line) if line == "/quit" || line == "/exit" => {
                            info!("Exiting Skydive session on {line} during Perfuncted batch execution");
                            cancel_action(executor, &cancel, action, action_started).await;
                            return PerfunctedBatchOutcome::Quit;
                        }
                        Some(line) => {
                            if stdin.pending.len() < MAX_PENDING_STDIN {
                                stdin.pending.push_back(line);
                            } else {
                                warn!("Dropping deferred stdin line while Perfuncted batch is busy");
                            }
                        }
                        None => {
                            stdin.open = false;
                        }
                    }
                }
                event = next_event() => {
                    let Some(event) = event else {
                        cancel_action(executor, &cancel, action, action_started).await;
                        return PerfunctedBatchOutcome::StreamClosed;
                    };
                    if *transport_closed.borrow() {
                        cancel_action(executor, &cancel, action, action_started).await;
                        return PerfunctedBatchOutcome::TransportClosedWithEvent(Box::new(event));
                    }
                    if let ServerEvent::SessionClosed { reason, message } = event {
                        cancel_action(executor, &cancel, action, action_started).await;
                        return PerfunctedBatchOutcome::SessionClosed { reason, message };
                    }
                    if is_streaming_only_command_batch(&event) {
                        streaming_streak += 1;
                        if streaming_streak > MAX_PERFUNCTED_DEFERRED_EVENTS {
                            cancel_action(executor, &cancel, action, action_started).await;
                            return PerfunctedBatchOutcome::StreamingOverload;
                        }
                        continue;
                    }
                    if deferred.len() >= MAX_PERFUNCTED_DEFERRED_EVENTS {
                        cancel_action(executor, &cancel, action, action_started).await;
                        return PerfunctedBatchOutcome::DeferredOverflow(Box::new(event));
                    }
                    let stop = interrupts_input(&event);
                    deferred.push_back((event, stop));
                    if stop {
                        cancel_action(executor, &cancel, action, action_started).await;
                        skip = Some("input batch cancelled by the server");
                        results.push(skipped_command(update.id.clone(), "input command cancelled by the server"));
                        break;
                    }
                }
                result = std::future::poll_fn(|cx| {
                    action_started = true;
                    streaming_streak = 0;
                    action.as_mut().poll(cx)
                }) => {
                    output.command_result(&update.id, &cmd.kind, result.ok);
                    if !result.ok || stops_input(&cmd.kind) {
                        executor.cancel_owned_input().await;
                        skip = Some("input command skipped after a failure or stop");
                    }
                    results.push(result);
                    break;
                }
            }
        }
        if skip.is_some() {
            for (_, skip) in deferred.iter_mut() {
                *skip = true;
            }
        }
    }
    PerfunctedBatchOutcome::Completed(results)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use opendyv_protocol::{CommandUpdate, parse_dsl_line};
    use tokio::sync::{Notify, oneshot};

    use super::*;

    #[derive(Debug, Clone, PartialEq, Eq)]
    enum RecordedDiagnostic {
        Error(Option<String>, Option<String>),
        Closed(Option<CloseReason>, Option<String>),
        TransportClosed,
        StreamClosed,
    }

    #[derive(Default)]
    struct RecordingOutput {
        diagnostics: Vec<RecordedDiagnostic>,
        timeline: Arc<Mutex<Vec<&'static str>>>,
    }

    impl RecordingOutput {
        fn with_timeline(timeline: Arc<Mutex<Vec<&'static str>>>) -> Self {
            Self { diagnostics: Vec::new(), timeline }
        }
    }

    impl RunnerOutput for RecordingOutput {
        fn status(&mut self, _title: &str) {}

        fn command_result(&mut self, _command_id: &str, _kind: &CommandKind, _ok: bool) {}

        fn safety(&mut self, _outcome: SafetyOutcome, _explanation: Option<&str>) {}

        fn server_error(&mut self, code: Option<&str>, message: Option<&str>) {
            self.timeline.lock().unwrap().push("server_error");
            self.diagnostics.push(RecordedDiagnostic::Error(code.map(Into::into), message.map(Into::into)));
        }

        fn session_closed(&mut self, reason: Option<CloseReason>, message: Option<&str>) {
            self.timeline.lock().unwrap().push("session_closed");
            self.diagnostics.push(RecordedDiagnostic::Closed(reason, message.map(Into::into)));
        }

        fn transport_closed(&mut self) {
            self.timeline.lock().unwrap().push("transport_closed");
            self.diagnostics.push(RecordedDiagnostic::TransportClosed);
        }

        fn stream_closed(&mut self) {
            self.timeline.lock().unwrap().push("stream_closed");
            self.diagnostics.push(RecordedDiagnostic::StreamClosed);
        }
    }

    struct FakeSession {
        events: mpsc::Receiver<ServerEvent>,
        closed_rx: watch::Receiver<bool>,
        sent_results: Mutex<Vec<(Option<u64>, Vec<CommandExecutionResult>)>>,
        frames_at_result: Mutex<Vec<(Option<u64>, usize)>>,
        pushed_frames: AtomicUsize,
        close_calls: AtomicUsize,
        fail_send_text: AtomicBool,
        fail_send_results: AtomicBool,
        send_results_attempts: AtomicUsize,
        close_on_next_event: Mutex<Option<watch::Sender<bool>>>,
    }

    impl FakeSession {
        fn new(events: mpsc::Receiver<ServerEvent>) -> (Self, watch::Sender<bool>) {
            let (closed_tx, closed_rx) = watch::channel(false);
            (
                Self {
                    events,
                    closed_rx,
                    sent_results: Mutex::new(Vec::new()),
                    frames_at_result: Mutex::new(Vec::new()),
                    pushed_frames: AtomicUsize::new(0),
                    close_calls: AtomicUsize::new(0),
                    fail_send_text: AtomicBool::new(false),
                    fail_send_results: AtomicBool::new(false),
                    send_results_attempts: AtomicUsize::new(0),
                    close_on_next_event: Mutex::new(None),
                },
                closed_tx,
            )
        }

        fn drain_buffered_diagnostic(&mut self) -> Option<ServerEvent> {
            while let Ok(ev) = self.events.try_recv() {
                if matches!(ev, ServerEvent::Error { .. } | ServerEvent::SessionClosed { .. }) {
                    return Some(ev);
                }
            }
            None
        }
    }

    impl SessionTransport for FakeSession {
        async fn next_event(&mut self) -> Option<ServerEvent> {
            loop {
                if *self.closed_rx.borrow() {
                    return self.drain_buffered_diagnostic();
                }
                tokio::select! {
                    biased;
                    changed = self.closed_rx.changed() => {
                        match changed {
                            Ok(()) if *self.closed_rx.borrow() => return self.drain_buffered_diagnostic(),
                            Ok(()) => continue,
                            Err(_) => return self.events.recv().await,
                        }
                    }
                    ev = self.events.recv() => {
                        if matches!(ev, Some(ServerEvent::Error { .. }))
                            && let Some(tx) = self.close_on_next_event.lock().unwrap().take()
                        {
                            let _ = tx.send(true);
                        }
                        return ev;
                    }
                }
            }
        }

        fn try_next_disconnect_diagnostic(&mut self) -> Option<ServerEvent> {
            self.drain_buffered_diagnostic()
        }

        fn closed_watcher(&self) -> watch::Receiver<bool> {
            self.closed_rx.clone()
        }

        async fn push_video_frame(&self, _frame: EncodedVideoFrame) -> Result<()> {
            self.pushed_frames.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn send_text(&self, _text: String) -> Result<()> {
            if self.fail_send_text.load(Ordering::SeqCst) {
                anyhow::bail!("simulated send_text failure");
            }
            Ok(())
        }

        async fn send_event(&self, _ev: &ClientEvent) -> Result<()> {
            Ok(())
        }

        async fn send_command_results(
            &self,
            batch_seq: Option<u64>,
            results: Vec<CommandExecutionResult>,
        ) -> Result<()> {
            self.send_results_attempts.fetch_add(1, Ordering::SeqCst);
            if self.fail_send_results.load(Ordering::SeqCst) {
                anyhow::bail!("simulated transport send failure");
            }
            let frames_so_far = self.pushed_frames.load(Ordering::SeqCst);
            self.sent_results.lock().unwrap().push((batch_seq, results));
            self.frames_at_result.lock().unwrap().push((batch_seq, frames_so_far));
            Ok(())
        }

        async fn close(&self) -> Result<()> {
            self.close_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeRunner {
        executed: Mutex<Vec<CommandKind>>,
        release_calls: AtomicUsize,
        cancel_calls: AtomicUsize,
        cancelled_commands: AtomicUsize,
        sleep_started: Arc<Notify>,
        timeline: Arc<Mutex<Vec<&'static str>>>,
    }

    impl CommandRunner for FakeRunner {
        async fn execute(&self, command_id: &str, cmd: &CommandBody) -> CommandExecutionResult {
            PerfunctedExecutor::execute(self, command_id, cmd).await
        }

        async fn release_all(&self) -> Result<(), PlatformError> {
            self.timeline.lock().unwrap().push("release_all");
            self.release_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }

        async fn shutdown(&self) -> Result<(), PlatformError> {
            self.release_all().await
        }
    }

    impl PerfunctedExecutor for FakeRunner {
        async fn execute(&self, command_id: &str, cmd: &CommandBody) -> CommandExecutionResult {
            self.execute_cancellable(command_id, cmd, None).await
        }

        async fn execute_cancellable<'a>(
            &'a self,
            command_id: &'a str,
            cmd: &'a CommandBody,
            cancel: Option<&'a watch::Receiver<bool>>,
        ) -> CommandExecutionResult {
            self.executed.lock().unwrap().push(cmd.kind.clone());
            if cmd.kind == CommandKind::Sleep {
                self.sleep_started.notify_one();
                let sleep = tokio::time::sleep(Duration::from_millis(cmd.ms.unwrap_or(50)));
                if let Some(cancel) = cancel {
                    let mut rx = cancel.clone();
                    tokio::select! {
                        biased;
                        _ = async {
                            if !*rx.borrow() {
                                while rx.changed().await.is_ok() {
                                    if *rx.borrow() {
                                        break;
                                    }
                                }
                            }
                        } => {
                            self.cancelled_commands.fetch_add(1, Ordering::SeqCst);
                            return CommandExecutionResult {
                                command_id: command_id.to_string(),
                                ok: false,
                                error: Some("cancelled".into()),
                                output: None,
                                timing: None,
                            };
                        }
                        _ = sleep => {}
                    }
                } else {
                    sleep.await;
                }
            }
            CommandExecutionResult {
                command_id: command_id.to_string(),
                ok: true,
                error: None,
                output: None,
                timing: None,
            }
        }

        async fn cancel_owned_input(&self) {
            self.timeline.lock().unwrap().push("cancel_owned_input");
            self.cancel_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn ready_update(id: &str, cmd: CommandBody) -> CommandUpdate {
        CommandUpdate {
            id: id.into(),
            op: CommandUpdateOp::Ready,
            input_video_capture_ntp_ms: None,
            command: Some(cmd),
            preview: None,
            append: None,
            field: None,
            command_type: None,
        }
    }

    #[test]
    fn pending_events_enforces_count_and_byte_caps() {
        let mut pending = PendingEvents::new();
        for i in 0..MAX_PENDING_EVENTS {
            assert!(pending.push(ServerEvent::Error { code: Some(format!("e{i}")), message: None }));
        }
        assert!(!pending.push(ServerEvent::Error { code: Some("overflow".into()), message: None }));
        assert!(pending.pop_front().is_some());

        // Oversized single event beyond remaining byte budget is dropped without exceeding cap.
        let huge = ServerEvent::Error { code: Some("big".into()), message: Some("x".repeat(MAX_PENDING_EVENT_BYTES)) };
        assert!(!pending.push(huge));
    }

    #[tokio::test]
    async fn releases_held_inputs_on_ctrl_c_shutdown() {
        let (_ev_tx, ev_rx) = mpsc::channel(4);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        shutdown_tx.send(()).unwrap();
        run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, async {
            let _ = shutdown_rx.await;
        })
        .await;

        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn releases_held_inputs_on_quit_command() {
        let (_ev_tx, ev_rx) = mpsc::channel(4);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (stdin_tx, mut stdin_rx) = mpsc::channel(2);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        stdin_tx.send("/quit".into()).await.unwrap();
        run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()).await;

        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn releases_held_inputs_on_session_closed() {
        let (ev_tx, ev_rx) = mpsc::channel(4);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
            .await
            .unwrap();
        run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()).await;

        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn exits_and_releases_held_inputs_on_stop_and_hangup() {
        for terminal in [CommandKind::Stop, CommandKind::Hangup] {
            let (ev_tx, ev_rx) = mpsc::channel(4);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(7),
                    updates: vec![
                        ready_update("c1", parse_dsl_line("hold shift").unwrap()),
                        ready_update("c2", CommandBody::empty(terminal.clone())),
                        ready_update("c3", parse_dsl_line("click").unwrap()),
                    ],
                })
                .await
                .unwrap();

            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()).await;

            assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Hold, terminal]);
            assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, Some(7));
            assert_eq!(sent[0].1.len(), 2);
        }
    }

    #[tokio::test]
    async fn stops_active_batch_when_quit_arrives_during_sleep() {
        let (ev_tx, ev_rx) = mpsc::channel(4);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (stdin_tx, mut stdin_rx) = mpsc::channel(4);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(11),
                updates: vec![
                    ready_update("c1", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = stdin_tx.send("/quit".into()).await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()),
        )
        .await
        .expect("event loop should exit promptly on /quit during batch sleep");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stops_active_batch_when_session_closed_arrives_during_sleep() {
        let (ev_tx, ev_rx) = mpsc::channel(4);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(12),
                updates: vec![
                    ready_update("c1", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ =
                ev_tx.send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None }).await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()),
        )
        .await
        .expect("event loop should exit promptly on SessionClosed during batch sleep");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn stops_active_batch_on_transport_closed_signal_even_with_buffered_events() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(13),
                updates: vec![
                    ready_update("c1", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = ev_tx.send(ServerEvent::Error { code: Some("noise".into()), message: None }).await;
            let _ = closed_tx.send(true);
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()),
        )
        .await
        .expect("event loop should exit promptly on transport close");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn terminal_stop_batch_exits_even_when_deferred_queue_is_full() {
        let (ev_tx, ev_rx) = mpsc::channel(MAX_PENDING_EVENTS + 8);
        let _keep_ev_tx = ev_tx.clone();
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(14),
                updates: vec![
                    ready_update("c1", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            for i in 0..(MAX_PENDING_EVENTS + 2) {
                let _ = ev_tx
                    .send(ServerEvent::ComputerLabelUpdated {
                        label_id: Some(format!("lbl-{i}")),
                        title: Some(format!("noise-{i}")),
                    })
                    .await;
            }
            let _ = ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(15),
                    updates: vec![ready_update("c3", CommandBody::empty(CommandKind::Stop))],
                })
                .await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()),
        )
        .await
        .expect("terminal Stop batch must exit even when deferred queue is full");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn streaming_only_command_batches_do_not_overflow_or_tear_down_session() {
        let (ev_tx, ev_rx) = mpsc::channel(MAX_PENDING_EVENTS + 16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(20),
                updates: vec![
                    ready_update("c1", parse_dsl_line("sleep 40").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        let producer_tx = ev_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            for i in 0..(MAX_PENDING_EVENTS + 4) {
                let _ = producer_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(21 + i as u64),
                        updates: vec![CommandUpdate {
                            id: format!("delta-{i}"),
                            op: CommandUpdateOp::Delta,
                            input_video_capture_ntp_ms: None,
                            command: None,
                            preview: None,
                            append: Some("x".into()),
                            field: Some("text".into()),
                            command_type: Some("text".into()),
                        }],
                    })
                    .await;
            }
            tokio::time::sleep(Duration::from_millis(80)).await;
            let _ = producer_tx
                .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                .await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()),
        )
        .await
        .expect("session should finish active batch then exit on SessionClosed");

        // Both commands in the original batch ran; streaming Delta batches did not abort the session.
        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep, CommandKind::Click]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
    }

    fn cancelled_update(id: &str) -> CommandUpdate {
        CommandUpdate {
            id: id.into(),
            op: CommandUpdateOp::Cancelled,
            input_video_capture_ntp_ms: None,
            command: None,
            preview: None,
            append: None,
            field: None,
            command_type: None,
        }
    }

    fn seeded_overlay_executor() -> (DesktopCommandExecutor, Arc<OverlayState>) {
        let overlay = Arc::new(OverlayState::new());
        let mut seed = CommandBody::empty(CommandKind::Label);
        seed.drawing_id = Some("seed".into());
        seed.text = Some("seeded".into());
        overlay.apply_command(&seed);
        let executor = DesktopCommandExecutor::new(
            ExecutorConfig {
                dry_run: true,
                display: DisplayInfo {
                    id: 0,
                    name: "Primary".into(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_factor: 1.0,
                    is_primary: true,
                },
                force_backend: None,
            },
            Arc::clone(&overlay),
        )
        .unwrap();
        (executor, overlay)
    }

    fn assert_seeded_overlay_unchanged(overlay: &OverlayState) {
        let snapshot = overlay.snapshot();
        assert_eq!(snapshot.len(), 1, "expected only the seeded overlay drawable, got {snapshot:?}");
        assert!(matches!(
            &snapshot[0],
            opendyv_platform::OverlayDrawable::Label { id, text, .. }
                if id.as_deref() == Some("seed") && text == "seeded"
        ));
    }

    fn sample_box_command(id: &str) -> CommandBody {
        let mut cmd = CommandBody::empty(CommandKind::Box);
        cmd.drawing_id = Some(id.into());
        cmd.origin = Some(opendyv_protocol::CommandPoint { x: 10.0, y: 20.0 });
        cmd.to = Some(opendyv_protocol::CommandPoint { x: 110.0, y: 120.0 });
        cmd
    }

    #[tokio::test]
    async fn perfuncted_batch_ready_cancellation_leaves_seeded_overlay_unchanged() {
        // Ready server cancellation event before first poll leaves seeded overlay unchanged for drawing.
        {
            let (executor, overlay) = seeded_overlay_executor();
            let (ev_tx, mut ev_rx) = mpsc::channel(4);
            ev_tx
                .send(ServerEvent::ComputerCommands { batch_seq: Some(2), updates: vec![cancelled_update("cancel-1")] })
                .await
                .unwrap();

            let mut deferred = VecDeque::new();
            let interrupt = std::pin::pin!(std::future::pending::<()>());
            let PerfunctedBatchOutcome::Completed(results) = run_perfuncted_batch(
                &executor,
                vec![
                    ready_update("draw-1", sample_box_command("drawn")),
                    ready_update("clear-2", CommandBody::empty(CommandKind::ClearAnnotations)),
                ],
                false,
                &mut deferred,
                interrupt,
                async || ev_rx.recv().await,
            )
            .await
            else {
                panic!("server cancellation should return skipped results");
            };

            assert_eq!(results.len(), 2);
            assert_eq!(results[0].command_id, "draw-1");
            assert!(!results[0].ok);
            assert_eq!(results[0].error.as_deref(), Some("input command cancelled by the server"));
            assert_eq!(results[1].command_id, "clear-2");
            assert!(!results[1].ok);
            assert_eq!(results[1].error.as_deref(), Some("input batch cancelled by the server"));
            assert_eq!(deferred.len(), 1);
            assert!(deferred[0].1);
            assert_seeded_overlay_unchanged(&overlay);
        }

        // Ready server cancellation event before first poll leaves seeded overlay unchanged for ClearAnnotations.
        {
            let (executor, overlay) = seeded_overlay_executor();
            let (ev_tx, mut ev_rx) = mpsc::channel(4);
            ev_tx
                .send(ServerEvent::ComputerCommands { batch_seq: Some(3), updates: vec![cancelled_update("cancel-2")] })
                .await
                .unwrap();

            let mut deferred = VecDeque::new();
            let interrupt = std::pin::pin!(std::future::pending::<()>());
            let PerfunctedBatchOutcome::Completed(results) = run_perfuncted_batch(
                &executor,
                vec![ready_update("clear-1", CommandBody::empty(CommandKind::ClearAnnotations))],
                false,
                &mut deferred,
                interrupt,
                async || ev_rx.recv().await,
            )
            .await
            else {
                panic!("server cancellation should return skipped results");
            };

            assert_eq!(results.len(), 1);
            assert_eq!(results[0].command_id, "clear-1");
            assert!(!results[0].ok);
            assert_eq!(results[0].error.as_deref(), Some("input command cancelled by the server"));
            assert_seeded_overlay_unchanged(&overlay);
        }

        // Ready interrupt before first poll leaves seeded overlay unchanged for both drawing and clearing.
        for (id, cmd) in [
            ("draw-int", sample_box_command("drawn-int")),
            ("clear-int", CommandBody::empty(CommandKind::ClearAnnotations)),
        ] {
            let (executor, overlay) = seeded_overlay_executor();
            let mut deferred = VecDeque::new();
            let interrupt = std::pin::pin!(std::future::ready(()));
            let outcome = run_perfuncted_batch(
                &executor,
                vec![ready_update(id, cmd)],
                false,
                &mut deferred,
                interrupt,
                async || std::future::pending::<Option<ServerEvent>>().await,
            )
            .await;

            assert!(matches!(outcome, PerfunctedBatchOutcome::Interrupted));
            assert_seeded_overlay_unchanged(&overlay);
        }

        // Normal execution without cancellation applies drawing and clears the overlay.
        {
            let (executor, overlay) = seeded_overlay_executor();
            let mut deferred = VecDeque::new();

            let PerfunctedBatchOutcome::Completed(draw_results) = run_perfuncted_batch(
                &executor,
                vec![ready_update("draw-ok", sample_box_command("drawn-ok"))],
                false,
                &mut deferred,
                std::pin::pin!(std::future::pending::<()>()),
                async || std::future::pending::<Option<ServerEvent>>().await,
            )
            .await
            else {
                panic!("uncanceled draw batch should succeed");
            };

            assert_eq!(draw_results.len(), 1);
            assert!(draw_results[0].ok);
            let snapshot = overlay.snapshot();
            assert_eq!(snapshot.len(), 2);
            assert!(matches!(
                &snapshot[1],
                opendyv_platform::OverlayDrawable::Rect { id, .. } if id.as_deref() == Some("drawn-ok")
            ));

            let PerfunctedBatchOutcome::Completed(clear_results) = run_perfuncted_batch(
                &executor,
                vec![ready_update("clear-ok", CommandBody::empty(CommandKind::ClearAnnotations))],
                false,
                &mut deferred,
                std::pin::pin!(std::future::pending::<()>()),
                async || std::future::pending::<Option<ServerEvent>>().await,
            )
            .await
            else {
                panic!("uncanceled clear batch should succeed");
            };

            assert_eq!(clear_results.len(), 1);
            assert!(clear_results[0].ok);
            assert!(overlay.snapshot().is_empty());
        }
    }

    struct TrackingPerfunctedExecutor {
        started: AtomicUsize,
        cleanup_completed: AtomicUsize,
        cancel_owned_calls: AtomicUsize,
        wait_for_cancel: bool,
        on_started: Mutex<Option<oneshot::Sender<()>>>,
    }

    impl TrackingPerfunctedExecutor {
        fn new(wait_for_cancel: bool, on_started: Option<oneshot::Sender<()>>) -> Self {
            Self {
                started: AtomicUsize::new(0),
                cleanup_completed: AtomicUsize::new(0),
                cancel_owned_calls: AtomicUsize::new(0),
                wait_for_cancel,
                on_started: Mutex::new(on_started),
            }
        }
    }

    impl PerfunctedExecutor for TrackingPerfunctedExecutor {
        async fn execute(&self, command_id: &str, _cmd: &CommandBody) -> CommandExecutionResult {
            CommandExecutionResult {
                command_id: command_id.to_string(),
                ok: true,
                error: None,
                output: None,
                timing: None,
            }
        }

        async fn execute_cancellable<'a>(
            &'a self,
            command_id: &'a str,
            _cmd: &'a CommandBody,
            cancellation: Option<&'a watch::Receiver<bool>>,
        ) -> CommandExecutionResult {
            self.started.fetch_add(1, Ordering::SeqCst);
            if let Some(tx) = self.on_started.lock().unwrap().take() {
                let _ = tx.send(());
            }
            if self.wait_for_cancel
                && let Some(signal) = cancellation
            {
                let mut rx = signal.clone();
                let _ = rx.wait_for(|&cancelled| cancelled).await;
                self.cleanup_completed.fetch_add(1, Ordering::SeqCst);
                return CommandExecutionResult {
                    command_id: command_id.to_string(),
                    ok: false,
                    error: Some("input command cancelled".into()),
                    output: None,
                    timing: None,
                };
            }
            CommandExecutionResult {
                command_id: command_id.to_string(),
                ok: true,
                error: None,
                output: None,
                timing: None,
            }
        }

        async fn cancel_owned_input(&self) {
            self.cancel_owned_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn default_runner_surfaces_buffered_error_and_close_once_on_transport_closed_while_idle() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();
        let mut output = RecordingOutput::default();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![ready_update("c1", parse_dsl_line("click").unwrap())],
            })
            .await
            .unwrap();
        ev_tx
            .send(ServerEvent::Error { code: Some("rate_limit".into()), message: Some("slow down".into()) })
            .await
            .unwrap();
        ev_tx
            .send(ServerEvent::SessionClosed { reason: Some(CloseReason::Expired), message: Some("expired".into()) })
            .await
            .unwrap();
        // Flip transport_closed BEFORE entering the loop so the transport watcher wins immediately.
        closed_tx.send(true).unwrap();

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                std::future::pending(),
                &mut output,
            ),
        )
        .await
        .expect("default runner should exit promptly on transport close");

        assert!(runner.executed.lock().unwrap().is_empty(), "queued commands must be skipped after transport close");
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            output.diagnostics,
            vec![
                RecordedDiagnostic::Error(Some("rate_limit".into()), Some("slow down".into())),
                RecordedDiagnostic::Closed(Some(CloseReason::Expired), Some("expired".into())),
            ]
        );
    }

    #[tokio::test]
    async fn default_runner_surfaces_buffered_diagnostics_once_during_active_command_disconnect() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let started = Arc::clone(&runner.sleep_started);
        let overlay = OverlayState::new();
        let mut output = RecordingOutput::default();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(30),
                updates: vec![
                    ready_update("c1", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            started.notified().await;
            let _ = ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(31),
                    updates: vec![ready_update("c3", parse_dsl_line("click").unwrap())],
                })
                .await;
            let _ = ev_tx
                .send(ServerEvent::Error { code: Some("backend_err".into()), message: Some("failed".into()) })
                .await;
            let _ = ev_tx
                .send(ServerEvent::SessionClosed {
                    reason: Some(CloseReason::ServerClosed),
                    message: Some("shutting down".into()),
                })
                .await;
            let _ = closed_tx.send(true);
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                std::future::pending(),
                &mut output,
            ),
        )
        .await
        .expect("default runner should cancel active command and exit promptly");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert!(session.sent_results.lock().unwrap().is_empty());
        assert_eq!(
            output.diagnostics,
            vec![
                RecordedDiagnostic::Error(Some("backend_err".into()), Some("failed".into())),
                RecordedDiagnostic::Closed(Some(CloseReason::ServerClosed), Some("shutting down".into())),
            ]
        );
    }

    #[tokio::test]
    async fn default_runner_prints_error_and_transport_closed_when_no_session_closed_buffered() {
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();
        let mut output = RecordingOutput::default();

        ev_tx
            .send(ServerEvent::Error { code: Some("fatal".into()), message: Some("disconnecting".into()) })
            .await
            .unwrap();
        closed_tx.send(true).unwrap();

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                std::future::pending(),
                &mut output,
            ),
        )
        .await
        .expect("default runner should exit promptly");

        assert_eq!(
            output.diagnostics,
            vec![
                RecordedDiagnostic::Error(Some("fatal".into()), Some("disconnecting".into())),
                RecordedDiagnostic::TransportClosed,
            ]
        );
    }

    #[tokio::test]
    async fn perfuncted_runner_surfaces_session_closed_during_active_batch() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let started = Arc::clone(&runner.sleep_started);
        let overlay = OverlayState::new();
        let mut output = RecordingOutput::default();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(40),
                updates: vec![
                    ready_update("c1", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            started.notified().await;
            let _ = ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(41),
                    updates: vec![ready_update("c3", parse_dsl_line("click").unwrap())],
                })
                .await;
            let _ = ev_tx
                .send(ServerEvent::SessionClosed {
                    reason: Some(CloseReason::Expired),
                    message: Some("session expired".into()),
                })
                .await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_perfuncted_event_loop_with_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                std::future::pending(),
                &mut output,
            ),
        )
        .await
        .expect("Perfuncted runner should cancel active batch and exit promptly on SessionClosed");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.cancelled_commands.load(Ordering::SeqCst), 1);
        assert!(runner.cancel_calls.load(Ordering::SeqCst) >= 1);
        assert!(session.sent_results.lock().unwrap().is_empty());
        assert_eq!(
            output.diagnostics,
            vec![RecordedDiagnostic::Closed(Some(CloseReason::Expired), Some("session expired".into()))]
        );
    }

    #[tokio::test]
    async fn perfuncted_runner_surfaces_buffered_error_and_close_once_on_transport_closed_during_batch() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let started = Arc::clone(&runner.sleep_started);
        let overlay = OverlayState::new();
        let mut output = RecordingOutput::default();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(50),
                updates: vec![
                    ready_update("c1", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            started.notified().await;
            let _ = ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(51),
                    updates: vec![ready_update("c3", parse_dsl_line("click").unwrap())],
                })
                .await;
            let _ = ev_tx
                .send(ServerEvent::Error { code: Some("pf_err".into()), message: Some("before drop".into()) })
                .await;
            let _ = ev_tx
                .send(ServerEvent::SessionClosed {
                    reason: Some(CloseReason::ServerClosed),
                    message: Some("closing".into()),
                })
                .await;
            let _ = closed_tx.send(true);
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_perfuncted_event_loop_with_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                std::future::pending(),
                &mut output,
            ),
        )
        .await
        .expect("Perfuncted runner should cancel active batch and drain diagnostics on disconnect");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.cancelled_commands.load(Ordering::SeqCst), 1);
        assert!(runner.cancel_calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            output.diagnostics,
            vec![
                RecordedDiagnostic::Error(Some("pf_err".into()), Some("before drop".into())),
                RecordedDiagnostic::Closed(Some(CloseReason::ServerClosed), Some("closing".into())),
            ]
        );
    }

    #[tokio::test]
    async fn perfuncted_runner_surfaces_deferred_error_when_send_results_fails() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        session.fail_send_results.store(true, Ordering::SeqCst);
        let runner = FakeRunner::default();
        let started = Arc::clone(&runner.sleep_started);
        let overlay = OverlayState::new();
        let mut output = RecordingOutput::default();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(60),
                updates: vec![
                    ready_update("c1", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            started.notified().await;
            // Keep closed_tx false so run_perfuncted_batch reaches send_command_results, which
            // fails while a SessionClosed diagnostic is already queued in the session channel.
            let _ = ev_tx
                .send(ServerEvent::Error {
                    code: Some("deferred_err".into()),
                    message: Some("sent before drop".into()),
                })
                .await;
            let _ = ev_tx
                .send(ServerEvent::SessionClosed {
                    reason: Some(CloseReason::ProtocolError),
                    message: Some("protocol".into()),
                })
                .await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_perfuncted_event_loop_with_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                std::future::pending(),
                &mut output,
            ),
        )
        .await
        .expect("Perfuncted runner should drain deferred error on send_command_results failure");

        assert_eq!(session.send_results_attempts.load(Ordering::SeqCst), 1);
        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.cancelled_commands.load(Ordering::SeqCst), 1);
        assert!(runner.cancel_calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            output.diagnostics,
            vec![
                RecordedDiagnostic::Error(Some("deferred_err".into()), Some("sent before drop".into())),
                RecordedDiagnostic::Closed(Some(CloseReason::ProtocolError), Some("protocol".into())),
            ]
        );
    }

    #[tokio::test]
    async fn default_runner_releases_input_before_printing_raced_disconnect_error() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, closed_tx) = FakeSession::new(ev_rx);
        // Flip closed_tx right as session.next_event() returns the Error during the active command,
        // reproducing the multithreaded race where wait_for_closed returned Pending before next_event().
        *session.close_on_next_event.lock().unwrap() = Some(closed_tx);
        let timeline = Arc::new(Mutex::new(Vec::new()));
        let runner = FakeRunner { timeline: Arc::clone(&timeline), ..FakeRunner::default() };
        let started = Arc::clone(&runner.sleep_started);
        let overlay = OverlayState::new();
        let mut output = RecordingOutput::with_timeline(Arc::clone(&timeline));

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(80),
                updates: vec![
                    ready_update("c1", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            started.notified().await;
            let _ = ev_tx
                .send(ServerEvent::Error { code: Some("raced_err".into()), message: Some("on close".into()) })
                .await;
            let _ = ev_tx
                .send(ServerEvent::SessionClosed {
                    reason: Some(CloseReason::ServerClosed),
                    message: Some("bye".into()),
                })
                .await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                std::future::pending(),
                &mut output,
            ),
        )
        .await
        .expect("default runner should exit promptly when transport closes as next_event returns Error");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(*timeline.lock().unwrap(), vec!["release_all", "server_error", "session_closed"]);
        assert_eq!(
            output.diagnostics,
            vec![
                RecordedDiagnostic::Error(Some("raced_err".into()), Some("on close".into())),
                RecordedDiagnostic::Closed(Some(CloseReason::ServerClosed), Some("bye".into())),
            ]
        );
    }

    #[tokio::test]
    async fn default_runner_drains_queued_diagnostics_on_terminal_command_and_deferred_overflow() {
        // Case 1: Terminal Stop batch with a buffered SessionClosed already in the session queue.
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();
        let mut output = RecordingOutput::default();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(81),
                updates: vec![ready_update("c1", CommandBody::empty(CommandKind::Stop))],
            })
            .await
            .unwrap();
        ev_tx
            .send(ServerEvent::SessionClosed {
                reason: Some(CloseReason::ServerClosed),
                message: Some("stopped".into()),
            })
            .await
            .unwrap();

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                std::future::pending(),
                &mut output,
            ),
        )
        .await
        .expect("default runner should exit on Stop");

        assert_eq!(
            output.diagnostics,
            vec![RecordedDiagnostic::Closed(Some(CloseReason::ServerClosed), Some("stopped".into()))]
        );

        // Case 2: Deferred command queue overflow with a trailing SessionClosed already queued.
        let (ev_tx, ev_rx) = mpsc::channel(MAX_PENDING_EVENTS + 8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let started = Arc::clone(&runner.sleep_started);
        let overlay = OverlayState::new();
        let mut output = RecordingOutput::default();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(82),
                updates: vec![ready_update("c1", parse_dsl_line("sleep 5000").unwrap())],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            started.notified().await;
            for i in 0..=MAX_PENDING_EVENTS {
                let _ = ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(100 + i as u64),
                        updates: vec![ready_update(&format!("q-{i}"), parse_dsl_line("click").unwrap())],
                    })
                    .await;
            }
            let _ = ev_tx
                .send(ServerEvent::SessionClosed {
                    reason: Some(CloseReason::ProtocolError),
                    message: Some("overflow close".into()),
                })
                .await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                std::future::pending(),
                &mut output,
            ),
        )
        .await
        .expect("default runner should exit on deferred command queue overflow");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            output.diagnostics,
            vec![RecordedDiagnostic::Closed(Some(CloseReason::ProtocolError), Some("overflow close".into()))]
        );
    }

    #[test]
    fn stdio_output_redacts_access_token_in_error_and_close_diagnostics() {
        let creds = Credentials {
            access_token: "synthetic-bearer-secret".into(),
            account_id: None,
            source: opendyv_auth::AuthSource::EnvVar,
        };
        let output = StdioOutput::new(&creds);
        let err_line = output.format_error(Some("code_synthetic-bearer-secret"), Some("msg synthetic-bearer-secret"));
        assert!(!err_line.contains("synthetic-bearer-secret"), "{err_line}");
        assert!(err_line.contains("<redacted>"), "{err_line}");

        let close_line = output.format_closed(Some(CloseReason::ProtocolError), Some("echo synthetic-bearer-secret"));
        assert!(!close_line.contains("synthetic-bearer-secret"), "{close_line}");
        assert!(close_line.contains("<redacted>"), "{close_line}");
    }

    #[tokio::test]
    async fn default_runner_defers_active_command_error_until_after_release_even_before_watcher_flips() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, closed_tx) = FakeSession::new(ev_rx);
        let timeline = Arc::new(Mutex::new(Vec::new()));
        let runner = FakeRunner { timeline: Arc::clone(&timeline), ..FakeRunner::default() };
        let started = Arc::clone(&runner.sleep_started);
        let overlay = OverlayState::new();
        let mut output = RecordingOutput::with_timeline(Arc::clone(&timeline));

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(90),
                updates: vec![
                    ready_update("c1", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            started.notified().await;
            // Deliver Error while transport_closed is still false, then flip transport_closed later.
            let _ = ev_tx
                .send(ServerEvent::Error { code: Some("early_err".into()), message: Some("before close".into()) })
                .await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = closed_tx.send(true);
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                std::future::pending(),
                &mut output,
            ),
        )
        .await
        .expect("default runner should exit promptly on transport close");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(*timeline.lock().unwrap(), vec!["release_all", "server_error", "transport_closed"]);
        assert_eq!(
            output.diagnostics,
            vec![
                RecordedDiagnostic::Error(Some("early_err".into()), Some("before close".into())),
                RecordedDiagnostic::TransportClosed,
            ]
        );
    }

    #[tokio::test]
    async fn initial_prompt_send_failure_drains_queued_diagnostics() {
        for mark_closed in [false, true] {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (mut session, closed_tx) = FakeSession::new(ev_rx);
            session.fail_send_text.store(true, Ordering::SeqCst);
            let mut output = RecordingOutput::default();

            ev_tx
                .send(ServerEvent::Error { code: Some("quota".into()), message: Some("no credits".into()) })
                .await
                .unwrap();
            ev_tx
                .send(ServerEvent::SessionClosed { reason: Some(CloseReason::Expired), message: Some("closed".into()) })
                .await
                .unwrap();
            if mark_closed {
                closed_tx.send(true).unwrap();
            }

            let stop_capture = AtomicBool::new(false);
            let err = send_initial_prompt(&mut session, "hello".into(), &stop_capture, &mut output)
                .await
                .expect_err("send_initial_prompt should propagate send failure");
            assert!(stop_capture.load(Ordering::Relaxed), "screen capture must stop on initial prompt failure");
            assert!(err.to_string().contains("simulated send_text failure"), "{err}");
            assert_eq!(
                output.diagnostics,
                vec![
                    RecordedDiagnostic::Error(Some("quota".into()), Some("no credits".into())),
                    RecordedDiagnostic::Closed(Some(CloseReason::Expired), Some("closed".into())),
                ]
            );
        }
    }

    #[tokio::test]
    async fn perfuncted_batch_skips_unstarted_poll_preserves_running_cleanup_and_releases_owned_input() {
        // Ready cancellation event before first poll: never starts command future, still releases owned input.
        {
            let executor = TrackingPerfunctedExecutor::new(false, None);
            let (ev_tx, mut ev_rx) = mpsc::channel(4);
            ev_tx
                .send(ServerEvent::ComputerCommands { batch_seq: Some(10), updates: vec![cancelled_update("c-pre")] })
                .await
                .unwrap();

            let mut deferred = VecDeque::new();
            let PerfunctedBatchOutcome::Completed(results) = run_perfuncted_batch(
                &executor,
                vec![ready_update("u1", sample_box_command("never-started"))],
                false,
                &mut deferred,
                std::pin::pin!(std::future::pending::<()>()),
                async || ev_rx.recv().await,
            )
            .await
            else {
                panic!("server cancellation should return skipped result");
            };

            assert_eq!(results.len(), 1);
            assert!(!results[0].ok);
            assert_eq!(executor.started.load(Ordering::SeqCst), 0);
            assert_eq!(executor.cancel_owned_calls.load(Ordering::SeqCst), 1);
        }

        // Ready interrupt before first poll: never starts command future, still releases owned input.
        {
            let executor = TrackingPerfunctedExecutor::new(false, None);
            let mut deferred = VecDeque::new();
            let outcome = run_perfuncted_batch(
                &executor,
                vec![ready_update("u2", sample_box_command("never-started-int"))],
                false,
                &mut deferred,
                std::pin::pin!(std::future::ready(())),
                async || std::future::pending::<Option<ServerEvent>>().await,
            )
            .await;

            assert!(matches!(outcome, PerfunctedBatchOutcome::Interrupted));
            assert_eq!(executor.started.load(Ordering::SeqCst), 0);
            assert_eq!(executor.cancel_owned_calls.load(Ordering::SeqCst), 1);
        }

        // Already-running command cancelled by server event: awaits cleanup and releases owned input.
        {
            let (started_tx, started_rx) = oneshot::channel();
            let executor = TrackingPerfunctedExecutor::new(true, Some(started_tx));
            let (ev_tx, mut ev_rx) = mpsc::channel(4);
            tokio::spawn(async move {
                started_rx.await.unwrap();
                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(11),
                        updates: vec![cancelled_update("c-mid")],
                    })
                    .await
                    .unwrap();
            });

            let mut deferred = VecDeque::new();
            let PerfunctedBatchOutcome::Completed(results) = run_perfuncted_batch(
                &executor,
                vec![ready_update("u3", parse_dsl_line("sleep 5000").unwrap())],
                false,
                &mut deferred,
                std::pin::pin!(std::future::pending::<()>()),
                async || ev_rx.recv().await,
            )
            .await
            else {
                panic!("server cancellation should return skipped result");
            };

            assert_eq!(results.len(), 1);
            assert!(!results[0].ok);
            assert_eq!(results[0].error.as_deref(), Some("input command cancelled by the server"));
            assert_eq!(executor.started.load(Ordering::SeqCst), 1);
            assert_eq!(executor.cleanup_completed.load(Ordering::SeqCst), 1);
            assert_eq!(executor.cancel_owned_calls.load(Ordering::SeqCst), 1);
        }

        // Already-running command interrupted: awaits cleanup and releases owned input.
        {
            let (started_tx, started_rx) = oneshot::channel();
            let executor = TrackingPerfunctedExecutor::new(true, Some(started_tx));
            let (int_tx, int_rx) = oneshot::channel::<()>();
            tokio::spawn(async move {
                started_rx.await.unwrap();
                let _ = int_tx.send(());
            });

            let mut deferred = VecDeque::new();
            let outcome = run_perfuncted_batch(
                &executor,
                vec![ready_update("u4", parse_dsl_line("sleep 5000").unwrap())],
                false,
                &mut deferred,
                std::pin::pin!(async move {
                    let _ = int_rx.await;
                }),
                async || std::future::pending::<Option<ServerEvent>>().await,
            )
            .await;

            assert!(matches!(outcome, PerfunctedBatchOutcome::Interrupted));
            assert_eq!(executor.started.load(Ordering::SeqCst), 1);
            assert_eq!(executor.cleanup_completed.load(Ordering::SeqCst), 1);
            assert_eq!(executor.cancel_owned_calls.load(Ordering::SeqCst), 1);
        }
    }

    struct FakePerfunctedRunner {
        executed_ids: Mutex<Vec<String>>,
        held_input: AtomicBool,
        cancel_calls: AtomicUsize,
        sleep_started: Mutex<Option<oneshot::Sender<()>>>,
        sleep_gate: Mutex<Option<oneshot::Receiver<()>>>,
        notify_on_id: Mutex<Option<(String, oneshot::Sender<()>)>>,
    }

    impl FakePerfunctedRunner {
        fn new() -> (Self, oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (started_tx, started_rx) = oneshot::channel();
            let (gate_tx, gate_rx) = oneshot::channel();
            (
                Self {
                    executed_ids: Mutex::new(Vec::new()),
                    held_input: AtomicBool::new(false),
                    cancel_calls: AtomicUsize::new(0),
                    sleep_started: Mutex::new(Some(started_tx)),
                    sleep_gate: Mutex::new(Some(gate_rx)),
                    notify_on_id: Mutex::new(None),
                },
                started_rx,
                gate_tx,
            )
        }

        fn watch_command_done(&self, id: &str) -> oneshot::Receiver<()> {
            let (tx, rx) = oneshot::channel();
            *self.notify_on_id.lock().unwrap() = Some((id.to_string(), tx));
            rx
        }
    }

    async fn wait_for_cancel_signal(cancellation: Option<&watch::Receiver<bool>>) {
        let Some(rx) = cancellation else {
            std::future::pending::<()>().await;
            return;
        };
        let mut rx = rx.clone();
        if *rx.borrow() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow() {
                return;
            }
        }
        std::future::pending::<()>().await;
    }

    impl PerfunctedExecutor for FakePerfunctedRunner {
        async fn execute(&self, command_id: &str, cmd: &CommandBody) -> CommandExecutionResult {
            self.execute_cancellable(command_id, cmd, None).await
        }

        async fn execute_cancellable(
            &self,
            command_id: &str,
            cmd: &CommandBody,
            cancellation: Option<&watch::Receiver<bool>>,
        ) -> CommandExecutionResult {
            if cancellation.is_some_and(|rx| *rx.borrow()) {
                self.cancel_owned_input().await;
                return CommandExecutionResult {
                    command_id: command_id.to_string(),
                    ok: false,
                    error: Some("input command cancelled".into()),
                    output: None,
                    timing: None,
                };
            }
            self.executed_ids.lock().unwrap().push(command_id.to_string());
            match cmd.kind {
                CommandKind::Hold => {
                    self.held_input.store(true, Ordering::SeqCst);
                }
                CommandKind::Release | CommandKind::Stop | CommandKind::Hangup | CommandKind::CancelConfirmation => {
                    self.held_input.store(false, Ordering::SeqCst);
                }
                CommandKind::Sleep => {
                    let gate = self.sleep_gate.lock().unwrap().take();
                    if let Some(started) = self.sleep_started.lock().unwrap().take() {
                        let _ = started.send(());
                    }
                    let cancelled = match gate {
                        Some(gate_rx) => tokio::select! {
                            biased;
                            _ = wait_for_cancel_signal(cancellation) => true,
                            _ = gate_rx => false,
                        },
                        None => tokio::select! {
                            biased;
                            _ = wait_for_cancel_signal(cancellation) => true,
                            _ = tokio::time::sleep(Duration::from_millis(cmd.ms.unwrap_or(50))) => false,
                        },
                    };
                    if cancelled {
                        self.cancel_owned_input().await;
                        return CommandExecutionResult {
                            command_id: command_id.to_string(),
                            ok: false,
                            error: Some("input command cancelled".into()),
                            output: None,
                            timing: None,
                        };
                    }
                }
                _ => {}
            }
            let result = CommandExecutionResult {
                command_id: command_id.to_string(),
                ok: true,
                error: None,
                output: None,
                timing: None,
            };
            let maybe_tx = {
                let mut guard = self.notify_on_id.lock().unwrap();
                if guard.as_ref().is_some_and(|(target, _)| target == command_id) {
                    guard.take().map(|(_, tx)| tx)
                } else {
                    None
                }
            };
            if let Some(tx) = maybe_tx {
                let _ = tx.send(());
            }
            result
        }

        async fn cancel_owned_input(&self) {
            self.held_input.store(false, Ordering::SeqCst);
            self.cancel_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn label_event(index: usize) -> ServerEvent {
        ServerEvent::ComputerLabelUpdated {
            label_id: Some(format!("lbl-{index}")),
            title: Some(format!("step-{index}")),
        }
    }

    #[tokio::test]
    async fn perfuncted_allows_256_deferred_label_updates_and_reports_active_batch() {
        let (ev_tx, ev_rx) = mpsc::channel(1);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let stop_capture = AtomicBool::new(false);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let (runner, sleep_started, sleep_gate) = FakePerfunctedRunner::new();
        let batch_done = runner.watch_command_done("c-click");
        let overlay = OverlayState::new();

        let producer = tokio::spawn(async move {
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("c-sleep", parse_dsl_line("sleep 5000").unwrap()),
                        ready_update("c-click", parse_dsl_line("click").unwrap()),
                    ],
                })
                .await
                .unwrap();
            sleep_started.await.unwrap();
            for i in 0..MAX_PERFUNCTED_DEFERRED_EVENTS {
                ev_tx.send(label_event(i)).await.unwrap();
            }
            // Wait until the 256th event has been pulled from the channel into `deferred`.
            let _permit = ev_tx.reserve().await.unwrap();
            tokio::task::yield_now().await;
            drop(_permit);

            let _ = sleep_gate.send(());
            batch_done.await.unwrap();
            ev_tx
                .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                .await
                .unwrap();
        });

        let outcome = tokio::time::timeout(Duration::from_secs(2), async {
            let res = run_perfuncted_session(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                &stop_capture,
                std::future::pending(),
            )
            .await;
            if res.is_err() {
                producer.abort();
            } else {
                producer.await.unwrap();
            }
            res
        })
        .await
        .expect("Perfuncted session should complete cleanly at the 256-event boundary");

        outcome.expect("256 deferred label updates must not fail the session");
        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["c-sleep", "c-click"]);
        let sent = session.sent_results.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, Some(1));
        assert_eq!(
            sent[0].1.iter().map(|r| (r.command_id.as_str(), r.ok)).collect::<Vec<_>>(),
            vec![("c-sleep", true), ("c-click", true)]
        );
        assert_eq!(overlay.status_label().as_deref(), Some("step-255"));
        assert!(stop_capture.load(Ordering::Relaxed));
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn perfuncted_allows_256_deferred_command_batches_in_order() {
        let (ev_tx, ev_rx) = mpsc::channel(1);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let stop_capture = AtomicBool::new(false);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let (runner, sleep_started, sleep_gate) = FakePerfunctedRunner::new();
        let last_deferred_done = runner.watch_command_done(&format!("deferred-{}", MAX_PERFUNCTED_DEFERRED_EVENTS - 1));
        let overlay = OverlayState::new();

        let producer = tokio::spawn(async move {
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("c-sleep", parse_dsl_line("sleep 5000").unwrap()),
                        ready_update("c-after-sleep", parse_dsl_line("click").unwrap()),
                    ],
                })
                .await
                .unwrap();
            sleep_started.await.unwrap();
            for i in 0..MAX_PERFUNCTED_DEFERRED_EVENTS {
                let seq = 2 + i as u64;
                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(seq),
                        updates: vec![ready_update(&format!("deferred-{i}"), parse_dsl_line("click").unwrap())],
                    })
                    .await
                    .unwrap();
            }
            let _permit = ev_tx.reserve().await.unwrap();
            tokio::task::yield_now().await;
            drop(_permit);

            let _ = sleep_gate.send(());
            last_deferred_done.await.unwrap();
            ev_tx
                .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                .await
                .unwrap();
        });

        let outcome = tokio::time::timeout(Duration::from_secs(2), async {
            let res = run_perfuncted_session(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                &stop_capture,
                std::future::pending(),
            )
            .await;
            if res.is_err() {
                producer.abort();
            } else {
                producer.await.unwrap();
            }
            res
        })
        .await
        .expect("Perfuncted session should drain 256 deferred command batches in order");

        outcome.expect("256 deferred command batches must succeed");
        let sent = session.sent_results.lock().unwrap();
        assert_eq!(sent.len(), 1 + MAX_PERFUNCTED_DEFERRED_EVENTS);
        assert_eq!(sent[0].0, Some(1));
        assert_eq!(
            sent[0].1.iter().map(|r| (r.command_id.as_str(), r.ok)).collect::<Vec<_>>(),
            vec![("c-sleep", true), ("c-after-sleep", true)]
        );
        for i in 0..MAX_PERFUNCTED_DEFERRED_EVENTS {
            assert_eq!(sent[i + 1].0, Some(2 + i as u64));
            assert_eq!(sent[i + 1].1.len(), 1);
            assert_eq!(sent[i + 1].1[0].command_id, format!("deferred-{i}"));
            assert!(sent[i + 1].1[0].ok);
        }
        assert!(stop_capture.load(Ordering::Relaxed));
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn perfuncted_257th_label_update_errors_and_releases_held_input() {
        let (ev_tx, ev_rx) = mpsc::channel(1);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let stop_capture = AtomicBool::new(false);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let (runner, sleep_started, _sleep_gate) = FakePerfunctedRunner::new();
        let overlay = OverlayState::new();

        let producer = tokio::spawn(async move {
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(10),
                    updates: vec![
                        ready_update("c-hold", parse_dsl_line("hold shift").unwrap()),
                        ready_update("c-sleep", parse_dsl_line("sleep 5000").unwrap()),
                        ready_update("c-click", parse_dsl_line("click").unwrap()),
                    ],
                })
                .await
                .unwrap();
            sleep_started.await.unwrap();
            for i in 0..=MAX_PERFUNCTED_DEFERRED_EVENTS {
                let _ = ev_tx.send(label_event(i)).await;
            }
        });

        let outcome = tokio::time::timeout(Duration::from_secs(2), async {
            let res = run_perfuncted_session(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                &stop_capture,
                std::future::pending(),
            )
            .await;
            producer.await.unwrap();
            res
        })
        .await
        .expect("Perfuncted session should abort promptly on deferred queue overflow");

        let err = outcome.expect_err("257th deferred event must return an explicit overload error, not Ok(())");
        let msg = err.to_string();
        assert!(msg.contains("overflowed"), "expected overflow error message, got: {msg}");
        assert!(msg.contains("256"), "expected queue limit in error message, got: {msg}");
        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["c-hold", "c-sleep"]);
        assert!(!runner.held_input.load(Ordering::SeqCst), "held input must be released on overload teardown");
        assert!(runner.cancel_calls.load(Ordering::SeqCst) >= 1);
        assert!(session.sent_results.lock().unwrap().is_empty());
        assert!(stop_capture.load(Ordering::Relaxed));
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn perfuncted_batch_keeps_deferred_queue_bounded_at_256_on_overflow() {
        let (ev_tx, mut ev_rx) = mpsc::channel(1);
        let (runner, sleep_started, _sleep_gate) = FakePerfunctedRunner::new();
        let mut deferred = VecDeque::new();

        let producer = tokio::spawn(async move {
            sleep_started.await.unwrap();
            for i in 0..=MAX_PERFUNCTED_DEFERRED_EVENTS {
                let _ = ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(2 + i as u64),
                        updates: vec![ready_update(&format!("queued-{i}"), parse_dsl_line("click").unwrap())],
                    })
                    .await;
            }
        });

        let interrupt = std::pin::pin!(std::future::pending::<()>());
        let outcome = tokio::time::timeout(Duration::from_secs(2), async {
            let res = run_perfuncted_batch(
                &runner,
                vec![
                    ready_update("c-hold", parse_dsl_line("hold shift").unwrap()),
                    ready_update("c-sleep", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c-click", parse_dsl_line("click").unwrap()),
                ],
                false,
                &mut deferred,
                interrupt,
                async || ev_rx.recv().await,
            )
            .await;
            producer.await.unwrap();
            res
        })
        .await
        .expect("run_perfuncted_batch should exit promptly on 257th event");

        assert!(matches!(outcome, PerfunctedBatchOutcome::DeferredOverflow(_)));
        assert_eq!(deferred.len(), MAX_PERFUNCTED_DEFERRED_EVENTS);
        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["c-hold", "c-sleep"]);
        assert!(!runner.held_input.load(Ordering::SeqCst));
        assert!(runner.cancel_calls.load(Ordering::SeqCst) >= 1);
    }

    #[tokio::test]
    async fn perfuncted_handles_disconnect_promptly_at_capacity() {
        #[derive(Clone, Copy)]
        enum DisconnectKind {
            SessionClosed,
            StreamEof,
            Interrupt,
        }

        for kind in [DisconnectKind::SessionClosed, DisconnectKind::StreamEof, DisconnectKind::Interrupt] {
            // 1. Verify distinct `PerfunctedBatchOutcome` variants at 256 capacity.
            {
                let (ev_tx, mut ev_rx) = mpsc::channel(1);
                let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
                let (done_tx, done_rx) = oneshot::channel::<()>();
                let (runner, sleep_started, _sleep_gate) = FakePerfunctedRunner::new();
                let mut deferred = VecDeque::new();

                let producer_shutdown_tx = matches!(kind, DisconnectKind::Interrupt).then_some(shutdown_tx);
                let _keep_shutdown_tx = if producer_shutdown_tx.is_some() { None } else { Some(()) };
                let producer = tokio::spawn(async move {
                    sleep_started.await.unwrap();
                    for i in 0..MAX_PERFUNCTED_DEFERRED_EVENTS {
                        ev_tx.send(label_event(i)).await.unwrap();
                    }
                    let _permit = ev_tx.reserve().await.unwrap();
                    tokio::task::yield_now().await;
                    drop(_permit);

                    match kind {
                        DisconnectKind::SessionClosed => {
                            ev_tx
                                .send(ServerEvent::SessionClosed {
                                    reason: Some(CloseReason::ServerClosed),
                                    message: Some("bye".into()),
                                })
                                .await
                                .unwrap();
                            let _ = done_rx.await;
                        }
                        DisconnectKind::StreamEof => {
                            drop(ev_tx);
                            let _ = done_rx.await;
                        }
                        DisconnectKind::Interrupt => {
                            producer_shutdown_tx.unwrap().send(()).unwrap();
                            let _ = done_rx.await;
                        }
                    }
                });

                let interrupt = std::pin::pin!(async {
                    if matches!(kind, DisconnectKind::Interrupt) {
                        let _ = shutdown_rx.await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                });
                let batch_outcome = tokio::time::timeout(Duration::from_secs(2), async {
                    let res = run_perfuncted_batch(
                        &runner,
                        vec![
                            ready_update("c-hold", parse_dsl_line("hold shift").unwrap()),
                            ready_update("c-sleep", parse_dsl_line("sleep 5000").unwrap()),
                            ready_update("c-click", parse_dsl_line("click").unwrap()),
                        ],
                        false,
                        &mut deferred,
                        interrupt,
                        async || ev_rx.recv().await,
                    )
                    .await;
                    let _ = done_tx.send(());
                    producer.await.unwrap();
                    res
                })
                .await
                .expect("batch disconnect at 256 capacity must complete promptly");
                let _ = _keep_shutdown_tx;

                match kind {
                    DisconnectKind::SessionClosed => assert!(matches!(
                        batch_outcome,
                        PerfunctedBatchOutcome::SessionClosed {
                            reason: Some(CloseReason::ServerClosed),
                            message: Some(ref msg),
                        } if msg == "bye"
                    )),
                    DisconnectKind::StreamEof => {
                        assert!(matches!(batch_outcome, PerfunctedBatchOutcome::StreamClosed))
                    }
                    DisconnectKind::Interrupt => {
                        assert!(matches!(batch_outcome, PerfunctedBatchOutcome::Interrupted))
                    }
                }
                assert_eq!(deferred.len(), MAX_PERFUNCTED_DEFERRED_EVENTS);
                assert!(!runner.held_input.load(Ordering::SeqCst));
            }

            // 2. Verify full `run_perfuncted_session` cleanup and clean Ok(()) exit at 256 capacity.
            let (ev_tx, ev_rx) = mpsc::channel(1);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let stop_capture = AtomicBool::new(false);
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
            let (done_tx, done_rx) = oneshot::channel::<()>();

            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let (runner, sleep_started, _sleep_gate) = FakePerfunctedRunner::new();
            let overlay = OverlayState::new();

            let (producer_shutdown_tx, _keep_shutdown_tx) = if matches!(kind, DisconnectKind::Interrupt) {
                (Some(shutdown_tx), None)
            } else {
                (None, Some(shutdown_tx))
            };

            let producer = tokio::spawn(async move {
                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(30),
                        updates: vec![
                            ready_update("c-hold", parse_dsl_line("hold shift").unwrap()),
                            ready_update("c-sleep", parse_dsl_line("sleep 5000").unwrap()),
                            ready_update("c-click", parse_dsl_line("click").unwrap()),
                        ],
                    })
                    .await
                    .unwrap();
                sleep_started.await.unwrap();
                for i in 0..MAX_PERFUNCTED_DEFERRED_EVENTS {
                    ev_tx.send(label_event(i)).await.unwrap();
                }
                let _permit = ev_tx.reserve().await.unwrap();
                tokio::task::yield_now().await;
                drop(_permit);

                match kind {
                    DisconnectKind::SessionClosed => {
                        ev_tx
                            .send(ServerEvent::SessionClosed {
                                reason: Some(CloseReason::ServerClosed),
                                message: Some("bye".into()),
                            })
                            .await
                            .unwrap();
                        let _ = done_rx.await;
                    }
                    DisconnectKind::StreamEof => {
                        drop(ev_tx);
                        let _ = done_rx.await;
                    }
                    DisconnectKind::Interrupt => {
                        producer_shutdown_tx.unwrap().send(()).unwrap();
                        // Keep channel open until runner exits on shutdown.
                        let _ = done_rx.await;
                    }
                }
            });

            let outcome = tokio::time::timeout(Duration::from_secs(2), async {
                let res = run_perfuncted_session(
                    &mut session,
                    &runner,
                    &overlay,
                    &mut frame_rx,
                    &mut stdin_rx,
                    &stop_capture,
                    async {
                        if shutdown_rx.await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    },
                )
                .await;
                let _ = done_tx.send(());
                producer.await.unwrap();
                res
            })
            .await
            .expect("disconnect at 256 capacity must complete promptly");
            drop(_keep_shutdown_tx);

            outcome.expect("disconnect at 256 capacity must exit cleanly without reporting overflow");
            assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["c-hold", "c-sleep"]);
            assert!(!runner.held_input.load(Ordering::SeqCst));
            assert!(runner.cancel_calls.load(Ordering::SeqCst) >= 1);
            assert!(stop_capture.load(Ordering::Relaxed));
            assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn perfuncted_handles_cancellation_and_stop_promptly_at_capacity() {
        let triggers = [
            ServerEvent::ComputerCommands {
                batch_seq: Some(41),
                updates: vec![CommandUpdate {
                    id: "c-sleep".into(),
                    op: CommandUpdateOp::Cancelled,
                    input_video_capture_ntp_ms: None,
                    command: None,
                    preview: None,
                    append: None,
                    field: None,
                    command_type: None,
                }],
            },
            ServerEvent::ComputerCommands {
                batch_seq: Some(42),
                updates: vec![ready_update("c-stop", CommandBody::empty(CommandKind::Stop))],
            },
        ];

        for trigger in triggers {
            let (ev_tx, ev_rx) = mpsc::channel(1);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let stop_capture = AtomicBool::new(false);

            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let (runner, sleep_started, _sleep_gate) = FakePerfunctedRunner::new();
            let overlay = OverlayState::new();

            let producer = tokio::spawn(async move {
                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(40),
                        updates: vec![
                            ready_update("c-hold", parse_dsl_line("hold shift").unwrap()),
                            ready_update("c-sleep", parse_dsl_line("sleep 5000").unwrap()),
                            ready_update("c-click", parse_dsl_line("click").unwrap()),
                        ],
                    })
                    .await
                    .unwrap();
                sleep_started.await.unwrap();
                for i in 0..MAX_PERFUNCTED_DEFERRED_EVENTS {
                    ev_tx
                        .send(ServerEvent::ComputerCommands {
                            batch_seq: Some(100 + i as u64),
                            updates: vec![ready_update(&format!("queued-{i}"), parse_dsl_line("click").unwrap())],
                        })
                        .await
                        .unwrap();
                }
                let _ = ev_tx.send(trigger).await;
            });

            let outcome = tokio::time::timeout(Duration::from_secs(2), async {
                let res = run_perfuncted_session(
                    &mut session,
                    &runner,
                    &overlay,
                    &mut frame_rx,
                    &mut stdin_rx,
                    &stop_capture,
                    std::future::pending(),
                )
                .await;
                producer.await.unwrap();
                res
            })
            .await
            .expect("cancellation or Stop at capacity must abort promptly");

            assert!(outcome.is_err(), "overflow at capacity must return an error, not Ok(())");
            assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["c-hold", "c-sleep"]);
            assert!(!runner.held_input.load(Ordering::SeqCst));
            assert!(runner.cancel_calls.load(Ordering::SeqCst) >= 1);
            assert!(stop_capture.load(Ordering::Relaxed));
            assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn perfuncted_streaming_delta_before_control_keeps_control_priority() {
        let delta = || ServerEvent::ComputerCommands {
            batch_seq: Some(60),
            updates: vec![CommandUpdate {
                id: "delta-pre".into(),
                op: CommandUpdateOp::Delta,
                input_video_capture_ntp_ms: None,
                command: None,
                preview: None,
                append: Some("x".into()),
                field: Some("text".into()),
                command_type: Some("text".into()),
            }],
        };

        enum ControlCase {
            Cancelled,
            Stop,
            SessionClosed,
            StreamEof,
        }

        for delta_count in [1, MAX_PERFUNCTED_DEFERRED_EVENTS] {
            for case in [ControlCase::Cancelled, ControlCase::Stop, ControlCase::SessionClosed, ControlCase::StreamEof]
            {
                let mut buffered: VecDeque<ServerEvent> = (0..delta_count).map(|_| delta()).collect();
                match case {
                    ControlCase::Cancelled => buffered.push_back(ServerEvent::ComputerCommands {
                        batch_seq: Some(61),
                        updates: vec![CommandUpdate {
                            id: "c-press".into(),
                            op: CommandUpdateOp::Cancelled,
                            input_video_capture_ntp_ms: None,
                            command: None,
                            preview: None,
                            append: None,
                            field: None,
                            command_type: None,
                        }],
                    }),
                    ControlCase::Stop => buffered.push_back(ServerEvent::ComputerCommands {
                        batch_seq: Some(62),
                        updates: vec![ready_update("c-stop", CommandBody::empty(CommandKind::Stop))],
                    }),
                    ControlCase::SessionClosed => buffered.push_back(ServerEvent::SessionClosed {
                        reason: Some(CloseReason::ServerClosed),
                        message: Some("closed".into()),
                    }),
                    ControlCase::StreamEof => {}
                }

                let (runner, _sleep_started, _sleep_gate) = FakePerfunctedRunner::new();
                let mut deferred = VecDeque::new();
                let interrupt = std::pin::pin!(std::future::pending::<()>());
                let outcome = run_perfuncted_batch(
                    &runner,
                    vec![ready_update("c-press", parse_dsl_line("press a").unwrap())],
                    false,
                    &mut deferred,
                    interrupt,
                    async || buffered.pop_front(),
                )
                .await;

                assert!(
                    runner.executed_ids.lock().unwrap().is_empty(),
                    "input must not execute when {delta_count} Delta(s) are immediately followed by a buffered control event"
                );
                match case {
                    ControlCase::Cancelled | ControlCase::Stop => {
                        let PerfunctedBatchOutcome::Completed(results) = outcome else {
                            panic!("expected cancelled batch completion, got {outcome:?}");
                        };
                        assert_eq!(results.len(), 1);
                        assert_eq!(results[0].command_id, "c-press");
                        assert!(!results[0].ok);
                        assert_eq!(deferred.len(), 1);
                        assert!(deferred[0].1);
                    }
                    ControlCase::SessionClosed => {
                        assert!(matches!(
                            outcome,
                            PerfunctedBatchOutcome::SessionClosed {
                                reason: Some(CloseReason::ServerClosed),
                                message: Some(ref msg),
                            } if msg == "closed"
                        ));
                    }
                    ControlCase::StreamEof => {
                        assert!(matches!(outcome, PerfunctedBatchOutcome::StreamClosed));
                    }
                }
            }
        }
    }

    #[tokio::test]
    async fn perfuncted_control_beats_suspended_preparation_after_256_deltas() {
        struct SuspendedPrepRunner {
            prep_started: Mutex<Option<oneshot::Sender<()>>>,
            prep_gate: Mutex<Option<oneshot::Receiver<()>>>,
            dispatched_ids: Mutex<Vec<String>>,
            cancel_calls: AtomicUsize,
        }

        impl PerfunctedExecutor for SuspendedPrepRunner {
            async fn execute(&self, command_id: &str, cmd: &CommandBody) -> CommandExecutionResult {
                self.execute_cancellable(command_id, cmd, None).await
            }

            async fn execute_cancellable(
                &self,
                command_id: &str,
                _cmd: &CommandBody,
                cancellation: Option<&watch::Receiver<bool>>,
            ) -> CommandExecutionResult {
                if let Some(started) = self.prep_started.lock().unwrap().take() {
                    let _ = started.send(());
                }
                let gate = self.prep_gate.lock().unwrap().take();
                if let Some(gate) = gate {
                    let cancelled = tokio::select! {
                        biased;
                        _ = wait_for_cancel_signal(cancellation) => true,
                        _ = gate => false,
                    };
                    if cancelled || cancellation.is_some_and(|rx| *rx.borrow()) {
                        return CommandExecutionResult {
                            command_id: command_id.to_string(),
                            ok: false,
                            error: Some("input command cancelled during preparation".into()),
                            output: None,
                            timing: None,
                        };
                    }
                }
                // Observable input dispatch (analogous to spawning `pf` after cursor validation).
                self.dispatched_ids.lock().unwrap().push(command_id.to_string());
                CommandExecutionResult {
                    command_id: command_id.to_string(),
                    ok: true,
                    error: None,
                    output: None,
                    timing: None,
                }
            }

            async fn cancel_owned_input(&self) {
                self.cancel_calls.fetch_add(1, Ordering::SeqCst);
            }
        }

        let delta = || ServerEvent::ComputerCommands {
            batch_seq: Some(70),
            updates: vec![CommandUpdate {
                id: "delta-mid".into(),
                op: CommandUpdateOp::Delta,
                input_video_capture_ntp_ms: None,
                command: None,
                preview: None,
                append: Some("x".into()),
                field: Some("text".into()),
                command_type: Some("text".into()),
            }],
        };

        enum ControlCase {
            Stop,
            Cancelled,
            SessionClosed,
        }

        for case in [ControlCase::Stop, ControlCase::Cancelled, ControlCase::SessionClosed] {
            let (started_tx, started_rx) = oneshot::channel();
            let (prep_tx, prep_rx) = oneshot::channel();
            let (events_ready_tx, mut events_ready_rx) = watch::channel(false);

            let mut buffered: VecDeque<ServerEvent> = (0..MAX_PERFUNCTED_DEFERRED_EVENTS).map(|_| delta()).collect();
            match case {
                ControlCase::Stop => buffered.push_back(ServerEvent::ComputerCommands {
                    batch_seq: Some(71),
                    updates: vec![ready_update("c-stop", CommandBody::empty(CommandKind::Stop))],
                }),
                ControlCase::Cancelled => buffered.push_back(ServerEvent::ComputerCommands {
                    batch_seq: Some(72),
                    updates: vec![CommandUpdate {
                        id: "c-click".into(),
                        op: CommandUpdateOp::Cancelled,
                        input_video_capture_ntp_ms: None,
                        command: None,
                        preview: None,
                        append: None,
                        field: None,
                        command_type: None,
                    }],
                }),
                ControlCase::SessionClosed => buffered.push_back(ServerEvent::SessionClosed {
                    reason: Some(CloseReason::ServerClosed),
                    message: Some("closed".into()),
                }),
            }

            let runner = SuspendedPrepRunner {
                prep_started: Mutex::new(Some(started_tx)),
                prep_gate: Mutex::new(Some(prep_rx)),
                dispatched_ids: Mutex::new(Vec::new()),
                cancel_calls: AtomicUsize::new(0),
            };

            let trigger = tokio::spawn(async move {
                started_rx.await.unwrap();
                // Preparation completes simultaneously with 256 Deltas + a control event.
                let _ = prep_tx.send(());
                let _ = events_ready_tx.send(true);
            });

            let mut deferred = VecDeque::new();
            let interrupt = std::pin::pin!(std::future::pending::<()>());
            let outcome = tokio::time::timeout(Duration::from_secs(2), async {
                let res = run_perfuncted_batch(
                    &runner,
                    vec![ready_update("c-click", parse_dsl_line("click").unwrap())],
                    false,
                    &mut deferred,
                    interrupt,
                    async || {
                        while !*events_ready_rx.borrow() {
                            if events_ready_rx.changed().await.is_err() {
                                return None;
                            }
                        }
                        buffered.pop_front()
                    },
                )
                .await;
                trigger.await.unwrap();
                res
            })
            .await
            .expect("suspended preparation must resolve promptly on buffered control event");

            assert!(
                runner.dispatched_ids.lock().unwrap().is_empty(),
                "buffered control after 256 Deltas must beat suspended preparation before input dispatch"
            );
            assert!(runner.cancel_calls.load(Ordering::SeqCst) >= 1);
            match case {
                ControlCase::Stop | ControlCase::Cancelled => {
                    let PerfunctedBatchOutcome::Completed(results) = outcome else {
                        panic!("expected cancelled batch completion, got {outcome:?}");
                    };
                    assert_eq!(results.len(), 1);
                    assert!(!results[0].ok);
                    assert_eq!(deferred.len(), 1);
                    assert!(deferred[0].1);
                }
                ControlCase::SessionClosed => {
                    assert!(matches!(
                        outcome,
                        PerfunctedBatchOutcome::SessionClosed {
                            reason: Some(CloseReason::ServerClosed),
                            message: Some(ref msg),
                        } if msg == "closed"
                    ));
                }
            }
        }
    }

    #[tokio::test]
    async fn perfuncted_streaming_flood_fails_with_overload_and_releases_held_input() {
        let delta_event = |seq: u64| ServerEvent::ComputerCommands {
            batch_seq: Some(seq),
            updates: vec![CommandUpdate {
                id: format!("delta-{seq}"),
                op: CommandUpdateOp::Delta,
                input_video_capture_ntp_ms: None,
                command: None,
                preview: None,
                append: Some("x".into()),
                field: Some("text".into()),
                command_type: Some("text".into()),
            }],
        };

        // 1. Always-ready Delta source starting BEFORE the first action poll on a pending
        // `release` while input is held: must fail with StreamingOverload and release held
        // input rather than starving indefinitely.
        {
            let deltas_consumed = AtomicUsize::new(0);
            let (runner, _sleep_started, _sleep_gate) = FakePerfunctedRunner::new();
            runner.held_input.store(true, Ordering::SeqCst);
            let mut deferred = VecDeque::new();
            let interrupt = std::pin::pin!(std::future::pending::<()>());
            let outcome = run_perfuncted_batch(
                &runner,
                vec![ready_update("c-release", parse_dsl_line("release").unwrap())],
                false,
                &mut deferred,
                interrupt,
                async || {
                    let seq = deltas_consumed.fetch_add(1, Ordering::SeqCst);
                    assert!(
                        seq <= MAX_PERFUNCTED_DEFERRED_EVENTS,
                        "unbounded Delta flood starved an unstarted command past {MAX_PERFUNCTED_DEFERRED_EVENTS} events"
                    );
                    Some(delta_event(seq as u64))
                },
            )
            .await;

            assert!(matches!(outcome, PerfunctedBatchOutcome::StreamingOverload));
            assert_eq!(deltas_consumed.load(Ordering::SeqCst), MAX_PERFUNCTED_DEFERRED_EVENTS + 1);
            assert!(runner.executed_ids.lock().unwrap().is_empty());
            assert!(!runner.held_input.load(Ordering::SeqCst), "held input must be released on streaming overload");
            assert!(runner.cancel_calls.load(Ordering::SeqCst) >= 1);
            assert!(deferred.is_empty());
        }

        // 2. Always-ready Delta flood starting AFTER a command is already running and ready:
        // must also abort promptly with StreamingOverload and release held input.
        {
            let deltas_consumed = AtomicUsize::new(0);
            let (runner, sleep_started, sleep_gate) = FakePerfunctedRunner::new();
            let (start_deltas_tx, mut start_deltas_rx) = watch::channel(false);

            let trigger = tokio::spawn(async move {
                sleep_started.await.unwrap();
                let _ = sleep_gate.send(());
                let _ = start_deltas_tx.send(true);
            });

            let mut deferred = VecDeque::new();
            let interrupt = std::pin::pin!(std::future::pending::<()>());
            let outcome = tokio::time::timeout(Duration::from_secs(2), async {
                let res = run_perfuncted_batch(
                    &runner,
                    vec![
                        ready_update("c-hold", parse_dsl_line("hold shift").unwrap()),
                        ready_update("c-sleep", parse_dsl_line("sleep 5000").unwrap()),
                    ],
                    false,
                    &mut deferred,
                    interrupt,
                    async || {
                        while !*start_deltas_rx.borrow() {
                            if start_deltas_rx.changed().await.is_err() {
                                return None;
                            }
                        }
                        let seq = deltas_consumed.fetch_add(1, Ordering::SeqCst);
                        assert!(
                            seq <= MAX_PERFUNCTED_DEFERRED_EVENTS,
                            "unbounded Delta flood starved a ready command past {MAX_PERFUNCTED_DEFERRED_EVENTS} events"
                        );
                        Some(delta_event(seq as u64))
                    },
                )
                .await;
                trigger.await.unwrap();
                res
            })
            .await
            .expect("streaming flood after command start must abort promptly");

            assert!(matches!(outcome, PerfunctedBatchOutcome::StreamingOverload));
            assert_eq!(deltas_consumed.load(Ordering::SeqCst), MAX_PERFUNCTED_DEFERRED_EVENTS + 1);
            assert!(!runner.held_input.load(Ordering::SeqCst));
            assert!(runner.cancel_calls.load(Ordering::SeqCst) >= 1);
        }

        // 3. Intermittent streaming-only Delta batches totaling >256 during a Sleep (with
        // Pending gaps between bursts so the action is polled) continue cleanly without overflow.
        {
            let (ev_tx, ev_rx) = mpsc::channel(1);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let stop_capture = AtomicBool::new(false);

            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let (runner, sleep_started, sleep_gate) = FakePerfunctedRunner::new();
            let batch_done = runner.watch_command_done("c-click");
            let overlay = OverlayState::new();

            let producer = tokio::spawn(async move {
                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(50),
                        updates: vec![
                            ready_update("c-sleep", parse_dsl_line("sleep 5000").unwrap()),
                            ready_update("c-click", parse_dsl_line("click").unwrap()),
                        ],
                    })
                    .await
                    .unwrap();
                sleep_started.await.unwrap();
                for i in 0..(MAX_PERFUNCTED_DEFERRED_EVENTS + 32) {
                    ev_tx.send(delta_event(51 + i as u64)).await.unwrap();
                    let _permit = ev_tx.reserve().await.unwrap();
                    tokio::task::yield_now().await;
                    drop(_permit);
                }
                let _ = sleep_gate.send(());
                batch_done.await.unwrap();
                ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await
                    .unwrap();
            });

            let outcome = tokio::time::timeout(Duration::from_secs(2), async {
                let res = run_perfuncted_session(
                    &mut session,
                    &runner,
                    &overlay,
                    &mut frame_rx,
                    &mut stdin_rx,
                    &stop_capture,
                    std::future::pending(),
                )
                .await;
                if res.is_err() {
                    producer.abort();
                } else {
                    producer.await.unwrap();
                }
                res
            })
            .await
            .expect("intermittent streaming-only Delta batches must complete cleanly");

            outcome.expect("intermittent streaming-only Delta batches must not overflow");
            assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["c-sleep", "c-click"]);
        }
    }

    #[tokio::test]
    async fn perfuncted_delivers_video_frames_during_deferred_batch_replay() {
        let (ev_tx, ev_rx) = mpsc::channel(1);
        let (frame_tx, mut frame_rx) = mpsc::channel(4);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let stop_capture = AtomicBool::new(false);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let (runner, sleep_started, sleep_gate) = FakePerfunctedRunner::new();
        let final_seq = 1 + MAX_PERFUNCTED_DEFERRED_EVENTS as u64;
        let last_deferred_done = runner.watch_command_done(&format!("deferred-{}", MAX_PERFUNCTED_DEFERRED_EVENTS - 1));
        let overlay = OverlayState::new();

        let producer = tokio::spawn(async move {
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![ready_update("c-sleep", parse_dsl_line("sleep 5000").unwrap())],
                })
                .await
                .unwrap();
            sleep_started.await.unwrap();
            for i in 0..MAX_PERFUNCTED_DEFERRED_EVENTS {
                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(2 + i as u64),
                        updates: vec![ready_update(&format!("deferred-{i}"), parse_dsl_line("click").unwrap())],
                    })
                    .await
                    .unwrap();
            }
            let _permit = ev_tx.reserve().await.unwrap();
            tokio::task::yield_now().await;
            drop(_permit);

            for _ in 0..4 {
                frame_tx
                    .send(EncodedVideoFrame {
                        annex_b: Default::default(),
                        width: 640,
                        height: 360,
                        is_keyframe: false,
                        captured_at: std::time::Instant::now(),
                        duration: Duration::from_millis(250),
                    })
                    .await
                    .unwrap();
            }
            assert_eq!(frame_tx.capacity(), 0);

            let _ = sleep_gate.send(());
            last_deferred_done.await.unwrap();
            ev_tx
                .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                .await
                .unwrap();
        });

        let outcome = tokio::time::timeout(Duration::from_secs(2), async {
            let res = run_perfuncted_session(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                &stop_capture,
                std::future::pending(),
            )
            .await;
            if res.is_err() {
                producer.abort();
            } else {
                producer.await.unwrap();
            }
            res
        })
        .await
        .expect("Perfuncted session should complete deferred replay without starving frames");

        outcome.expect("deferred replay with frames must succeed");
        let frames_at_final_deferred = session
            .frames_at_result
            .lock()
            .unwrap()
            .iter()
            .find_map(|(seq, frames)| (*seq == Some(final_seq)).then_some(*frames))
            .expect("final deferred batch results must be recorded");
        assert!(
            frames_at_final_deferred > 0,
            "at least one video frame must be pushed before the final deferred batch finishes replaying"
        );
        assert_eq!(session.pushed_frames.load(Ordering::SeqCst), 4);
    }

    #[tokio::test]
    async fn perfuncted_runner_skips_queued_commands_and_surfaces_diagnostics_when_transport_closed_idle() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();
        let mut output = RecordingOutput::default();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(70),
                updates: vec![ready_update("c1", parse_dsl_line("click").unwrap())],
            })
            .await
            .unwrap();
        ev_tx.send(ServerEvent::Error { code: Some("idle_err".into()), message: Some("reason".into()) }).await.unwrap();
        closed_tx.send(true).unwrap();

        tokio::time::timeout(
            Duration::from_secs(2),
            run_perfuncted_event_loop_with_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                std::future::pending(),
                &mut output,
            ),
        )
        .await
        .expect("Perfuncted runner should exit promptly when transport is closed");

        assert!(runner.executed.lock().unwrap().is_empty());
        assert!(runner.cancel_calls.load(Ordering::SeqCst) >= 1);
        assert_eq!(
            output.diagnostics,
            vec![
                RecordedDiagnostic::Error(Some("idle_err".into()), Some("reason".into())),
                RecordedDiagnostic::TransportClosed,
            ]
        );
    }

    #[tokio::test]
    async fn default_runner_tears_down_and_preserves_all_errors_when_diagnostic_buffer_overflows() {
        let total_errors = MAX_PENDING_DIAGNOSTICS + 5;
        let (ev_tx, ev_rx) = mpsc::channel(total_errors + 8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let started = Arc::clone(&runner.sleep_started);
        let overlay = OverlayState::new();
        let mut output = RecordingOutput::default();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(95),
                updates: vec![
                    ready_update("c1", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            started.notified().await;
            for i in 0..total_errors {
                let _ = ev_tx
                    .send(ServerEvent::Error { code: Some(format!("err-{i}")), message: Some("burst".into()) })
                    .await;
            }
            let _ = ev_tx
                .send(ServerEvent::SessionClosed {
                    reason: Some(CloseReason::ServerClosed),
                    message: Some("end".into()),
                })
                .await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                std::future::pending(),
                &mut output,
            ),
        )
        .await
        .expect("default runner should tear down cleanly on diagnostic burst");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(output.diagnostics.len(), total_errors + 1);
        for (i, diag) in output.diagnostics.iter().enumerate().take(total_errors) {
            assert_eq!(*diag, RecordedDiagnostic::Error(Some(format!("err-{i}")), Some("burst".into())));
        }
        assert_eq!(
            output.diagnostics[total_errors],
            RecordedDiagnostic::Closed(Some(CloseReason::ServerClosed), Some("end".into()))
        );
    }

    #[tokio::test]
    async fn shutdown_racing_disconnect_still_drains_deferred_and_queued_diagnostics_in_both_runners() {
        // Default runner: Ctrl-C wins while a deferred Error and a queued SessionClosed exist.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (mut session, closed_tx) = FakeSession::new(ev_rx);
            let timeline = Arc::new(Mutex::new(Vec::new()));
            let runner = FakeRunner { timeline: Arc::clone(&timeline), ..FakeRunner::default() };
            let started = Arc::clone(&runner.sleep_started);
            let overlay = OverlayState::new();
            let mut output = RecordingOutput::with_timeline(Arc::clone(&timeline));
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(96),
                    updates: vec![ready_update("c1", parse_dsl_line("sleep 5000").unwrap())],
                })
                .await
                .unwrap();

            tokio::spawn(async move {
                started.notified().await;
                let _ =
                    ev_tx.send(ServerEvent::Error { code: Some("race_err".into()), message: Some("m".into()) }).await;
                tokio::time::sleep(Duration::from_millis(10)).await;
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed {
                        reason: Some(CloseReason::Expired),
                        message: Some("gone".into()),
                    })
                    .await;
                let _ = closed_tx.send(true);
                let _ = shutdown_tx.send(());
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_output(
                    &mut session,
                    &runner,
                    &overlay,
                    &mut frame_rx,
                    &mut stdin_rx,
                    async {
                        let _ = shutdown_rx.await;
                    },
                    &mut output,
                ),
            )
            .await
            .expect("default runner should exit promptly");

            assert_eq!(timeline.lock().unwrap()[0], "release_all");
            assert_eq!(
                output.diagnostics,
                vec![
                    RecordedDiagnostic::Error(Some("race_err".into()), Some("m".into())),
                    RecordedDiagnostic::Closed(Some(CloseReason::Expired), Some("gone".into())),
                ]
            );
        }

        // Perfuncted runner: Ctrl-C during an active batch cancels input, skips remaining commands,
        // and surfaces a staged diagnostic arriving shortly after shutdown while transport is open.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let started = Arc::clone(&runner.sleep_started);
            let overlay = OverlayState::new();
            let mut output = RecordingOutput::default();
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(97),
                    updates: vec![
                        ready_update("c1", parse_dsl_line("sleep 5000").unwrap()),
                        ready_update("c2", parse_dsl_line("click").unwrap()),
                    ],
                })
                .await
                .unwrap();

            tokio::spawn(async move {
                started.notified().await;
                let _ = shutdown_tx.send(());
                // Simulate a diagnostic staged in WebRTC's driver arriving 5ms after shutdown.
                tokio::time::sleep(Duration::from_millis(5)).await;
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed {
                        reason: Some(CloseReason::ServerClosed),
                        message: Some("staged close".into()),
                    })
                    .await;
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_perfuncted_event_loop_with_output(
                    &mut session,
                    &runner,
                    &overlay,
                    &mut frame_rx,
                    &mut stdin_rx,
                    async {
                        let _ = shutdown_rx.await;
                    },
                    &mut output,
                ),
            )
            .await
            .expect("Perfuncted runner should exit promptly on active-batch Ctrl-C");

            assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
            assert_eq!(runner.cancelled_commands.load(Ordering::SeqCst), 1);
            assert!(runner.cancel_calls.load(Ordering::SeqCst) >= 1);
            assert_eq!(
                output.diagnostics,
                vec![RecordedDiagnostic::Closed(Some(CloseReason::ServerClosed), Some("staged close".into()))]
            );
        }

        // Perfuncted runner: /quit during an active batch cancels immediately, skips the next
        // command in the batch, and drains queued diagnostics.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(4);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let started = Arc::clone(&runner.sleep_started);
            let overlay = OverlayState::new();
            let mut output = RecordingOutput::default();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(98),
                    updates: vec![
                        ready_update("c1", parse_dsl_line("sleep 5000").unwrap()),
                        ready_update("c2", parse_dsl_line("click").unwrap()),
                    ],
                })
                .await
                .unwrap();

            tokio::spawn(async move {
                started.notified().await;
                let _ = stdin_tx.send("/quit".into()).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
                let _ = ev_tx
                    .send(ServerEvent::Error { code: Some("quit_err".into()), message: Some("on quit".into()) })
                    .await;
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_perfuncted_event_loop_with_output(
                    &mut session,
                    &runner,
                    &overlay,
                    &mut frame_rx,
                    &mut stdin_rx,
                    std::future::pending(),
                    &mut output,
                ),
            )
            .await
            .expect("Perfuncted runner should cancel active batch promptly on /quit");

            assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
            assert_eq!(runner.cancelled_commands.load(Ordering::SeqCst), 1);
            assert!(runner.cancel_calls.load(Ordering::SeqCst) >= 1);
            assert_eq!(
                output.diagnostics,
                vec![RecordedDiagnostic::Error(Some("quit_err".into()), Some("on quit".into()))]
            );
        }
    }

    #[tokio::test]
    async fn open_transport_teardown_drain_respects_total_deadline_under_error_flood() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let transport_closed = session.closed_watcher();
        let mut output = RecordingOutput::default();

        let producer = tokio::spawn(async move {
            let mut n = 0usize;
            while ev_tx.send(ServerEvent::Error { code: Some(format!("flood-{n}")), message: None }).await.is_ok() {
                n += 1;
                tokio::task::yield_now().await;
            }
        });

        let started = std::time::Instant::now();
        tokio::time::timeout(
            Duration::from_secs(1),
            drain_teardown_diagnostics(&mut session, &transport_closed, std::iter::empty(), true, &mut output),
        )
        .await
        .expect("open-transport teardown drain must finish within its deadline under continuous flood");
        assert!(started.elapsed() < Duration::from_millis(500));
        producer.abort();
    }

    #[tokio::test]
    async fn runners_close_session_before_draining_teardown_diagnostics() {
        struct CloseStagingSession {
            events: mpsc::Receiver<ServerEvent>,
            closed_tx: watch::Sender<bool>,
            closed_rx: watch::Receiver<bool>,
            staged_on_close: Mutex<VecDeque<ServerEvent>>,
            released_on_close: Mutex<VecDeque<ServerEvent>>,
            fail_send_text: bool,
            stop_capture: Arc<AtomicBool>,
            timeline: Arc<Mutex<Vec<&'static str>>>,
        }

        impl CloseStagingSession {
            fn new(
                events: mpsc::Receiver<ServerEvent>,
                staged: ServerEvent,
                fail_send_text: bool,
                stop_capture: Arc<AtomicBool>,
                timeline: Arc<Mutex<Vec<&'static str>>>,
            ) -> Self {
                let (closed_tx, closed_rx) = watch::channel(false);
                Self {
                    events,
                    closed_tx,
                    closed_rx,
                    staged_on_close: Mutex::new(VecDeque::from([staged])),
                    released_on_close: Mutex::new(VecDeque::new()),
                    fail_send_text,
                    stop_capture,
                    timeline,
                }
            }
        }

        impl SessionTransport for CloseStagingSession {
            async fn next_event(&mut self) -> Option<ServerEvent> {
                if let Some(ev) = self.released_on_close.lock().unwrap().pop_front() {
                    return Some(ev);
                }
                if *self.closed_rx.borrow() {
                    return None;
                }
                self.events.recv().await
            }

            fn try_next_disconnect_diagnostic(&mut self) -> Option<ServerEvent> {
                self.released_on_close.lock().unwrap().pop_front()
            }

            fn closed_watcher(&self) -> watch::Receiver<bool> {
                self.closed_rx.clone()
            }

            async fn push_video_frame(&self, _frame: EncodedVideoFrame) -> Result<()> {
                Ok(())
            }

            async fn send_text(&self, _text: String) -> Result<()> {
                if self.fail_send_text {
                    anyhow::bail!("simulated send_text failure");
                }
                Ok(())
            }

            async fn send_event(&self, _ev: &ClientEvent) -> Result<()> {
                Ok(())
            }

            async fn send_command_results(
                &self,
                _batch_seq: Option<u64>,
                _results: Vec<CommandExecutionResult>,
            ) -> Result<()> {
                Ok(())
            }

            async fn close(&self) -> Result<()> {
                assert!(
                    self.stop_capture.load(Ordering::Relaxed),
                    "screen capture must already be stopped before session.close()"
                );
                self.timeline.lock().unwrap().push("session_close");
                let mut staged = self.staged_on_close.lock().unwrap();
                let mut released = self.released_on_close.lock().unwrap();
                while let Some(ev) = staged.pop_front() {
                    released.push_back(ev);
                }
                let _ = self.closed_tx.send(true);
                Ok(())
            }
        }

        // Default runner: release_all -> stop_capture -> session.close() -> drain close-staged diagnostic.
        {
            let (_ev_tx, ev_rx) = mpsc::channel(4);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let stop_capture = Arc::new(AtomicBool::new(false));
            let timeline = Arc::new(Mutex::new(Vec::new()));
            let mut session = CloseStagingSession::new(
                ev_rx,
                ServerEvent::SessionClosed {
                    reason: Some(CloseReason::ServerClosed),
                    message: Some("default-staged".into()),
                },
                false,
                Arc::clone(&stop_capture),
                Arc::clone(&timeline),
            );
            let runner = FakeRunner { timeline: Arc::clone(&timeline), ..FakeRunner::default() };
            let overlay = OverlayState::new();
            let mut output = RecordingOutput::with_timeline(Arc::clone(&timeline));

            run_event_loop_with_stop_and_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                &stop_capture,
                std::future::ready(()),
                &mut output,
            )
            .await;

            assert!(stop_capture.load(Ordering::Relaxed));
            assert_eq!(*timeline.lock().unwrap(), vec!["release_all", "session_close", "session_closed"]);
            assert_eq!(
                output.diagnostics,
                vec![RecordedDiagnostic::Closed(Some(CloseReason::ServerClosed), Some("default-staged".into()))]
            );
        }

        // Perfuncted runner: cancel_owned_input -> stop_capture -> session.close() -> drain close-staged diagnostic.
        {
            let (_ev_tx, ev_rx) = mpsc::channel(4);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let stop_capture = Arc::new(AtomicBool::new(false));
            let timeline = Arc::new(Mutex::new(Vec::new()));
            let mut session = CloseStagingSession::new(
                ev_rx,
                ServerEvent::SessionClosed {
                    reason: Some(CloseReason::ServerClosed),
                    message: Some("perfuncted-staged".into()),
                },
                false,
                Arc::clone(&stop_capture),
                Arc::clone(&timeline),
            );
            let runner = FakeRunner { timeline: Arc::clone(&timeline), ..FakeRunner::default() };
            let overlay = OverlayState::new();
            let mut output = RecordingOutput::with_timeline(Arc::clone(&timeline));

            run_perfuncted_session_with_output(
                &mut session,
                &runner,
                &overlay,
                &mut frame_rx,
                &mut stdin_rx,
                &stop_capture,
                std::future::ready(()),
                &mut output,
            )
            .await
            .unwrap();

            assert!(stop_capture.load(Ordering::Relaxed));
            assert_eq!(*timeline.lock().unwrap(), vec!["cancel_owned_input", "session_close", "session_closed"]);
            assert_eq!(
                output.diagnostics,
                vec![RecordedDiagnostic::Closed(Some(CloseReason::ServerClosed), Some("perfuncted-staged".into()))]
            );
        }

        // Initial prompt failure: stop_capture -> session.close() -> drain close-staged diagnostic.
        {
            let (_ev_tx, ev_rx) = mpsc::channel(4);
            let stop_capture = Arc::new(AtomicBool::new(false));
            let timeline = Arc::new(Mutex::new(Vec::new()));
            let mut session = CloseStagingSession::new(
                ev_rx,
                ServerEvent::Error { code: Some("prompt_staged".into()), message: Some("from-close".into()) },
                true,
                Arc::clone(&stop_capture),
                Arc::clone(&timeline),
            );
            let mut output = RecordingOutput::with_timeline(Arc::clone(&timeline));

            let err = send_initial_prompt(&mut session, "hello".into(), &stop_capture, &mut output).await.unwrap_err();
            assert!(stop_capture.load(Ordering::Relaxed));
            assert!(err.to_string().contains("simulated send_text failure"));
            assert_eq!(*timeline.lock().unwrap(), vec!["session_close", "server_error"]);
            assert_eq!(
                output.diagnostics,
                vec![RecordedDiagnostic::Error(Some("prompt_staged".into()), Some("from-close".into()))]
            );
        }
    }

    #[tokio::test]
    async fn teardown_drain_respects_deadline_across_slow_buffered_output() {
        struct SlowOutput {
            emitted: usize,
            delay: Duration,
        }

        impl RunnerOutput for SlowOutput {
            fn status(&mut self, _title: &str) {}
            fn command_result(&mut self, _command_id: &str, _kind: &CommandKind, _ok: bool) {}
            fn safety(&mut self, _outcome: SafetyOutcome, _explanation: Option<&str>) {}
            fn server_error(&mut self, _code: Option<&str>, _message: Option<&str>) {
                std::thread::sleep(self.delay);
                self.emitted += 1;
            }
            fn session_closed(&mut self, _reason: Option<CloseReason>, _message: Option<&str>) {
                self.emitted += 1;
            }
            fn transport_closed(&mut self) {}
            fn stream_closed(&mut self) {}
        }

        let (_ev_tx, ev_rx) = mpsc::channel(4);
        let (mut session, closed_tx) = FakeSession::new(ev_rx);
        closed_tx.send(true).unwrap();
        let transport_closed = session.closed_watcher();
        let buffered: Vec<ServerEvent> =
            (0..20).map(|i| ServerEvent::Error { code: Some(format!("slow-{i}")), message: None }).collect();
        let mut output = SlowOutput { emitted: 0, delay: Duration::from_millis(25) };

        let started = std::time::Instant::now();
        drain_teardown_diagnostics(&mut session, &transport_closed, buffered.into_iter(), true, &mut output).await;
        assert!(
            started.elapsed() < Duration::from_millis(200),
            "slow buffered output exceeded teardown deadline: {:?}",
            started.elapsed()
        );
        assert!(output.emitted > 0 && output.emitted < 20, "expected bounded partial emit, got {}", output.emitted);
    }

    #[tokio::test]
    async fn teardown_drain_respects_deadline_when_transport_closed_flips_mid_drain() {
        struct StallingAfterCloseSession {
            closed_tx: watch::Sender<bool>,
            closed_rx: watch::Receiver<bool>,
            sent_first: bool,
        }

        impl SessionTransport for StallingAfterCloseSession {
            async fn next_event(&mut self) -> Option<ServerEvent> {
                if !self.sent_first {
                    self.sent_first = true;
                    let _ = self.closed_tx.send(true);
                    return Some(ServerEvent::Error { code: Some("first".into()), message: Some("m".into()) });
                }
                // Simulate a transport where `transport_closed` flipped to true but the inbound
                // sender still has not closed yet; teardown must still respect its 75ms budget.
                std::future::pending().await
            }

            fn try_next_disconnect_diagnostic(&mut self) -> Option<ServerEvent> {
                None
            }

            fn closed_watcher(&self) -> watch::Receiver<bool> {
                self.closed_rx.clone()
            }

            async fn push_video_frame(&self, _frame: EncodedVideoFrame) -> Result<()> {
                Ok(())
            }

            async fn send_text(&self, _text: String) -> Result<()> {
                Ok(())
            }

            async fn send_event(&self, _ev: &ClientEvent) -> Result<()> {
                Ok(())
            }

            async fn send_command_results(
                &self,
                _batch_seq: Option<u64>,
                _results: Vec<CommandExecutionResult>,
            ) -> Result<()> {
                Ok(())
            }

            async fn close(&self) -> Result<()> {
                Ok(())
            }
        }

        let (closed_tx, closed_rx) = watch::channel(false);
        let mut session = StallingAfterCloseSession { closed_tx, closed_rx: closed_rx.clone(), sent_first: false };
        let mut output = RecordingOutput::default();

        let started = std::time::Instant::now();
        tokio::time::timeout(
            Duration::from_millis(200),
            drain_teardown_diagnostics(&mut session, &closed_rx, std::iter::empty(), true, &mut output),
        )
        .await
        .expect("teardown drain must remain bounded even if transport_closed flips mid-drain");
        assert!(started.elapsed() < Duration::from_millis(200));
        assert_eq!(output.diagnostics, vec![RecordedDiagnostic::Error(Some("first".into()), Some("m".into()))]);
    }

    #[tokio::test]
    async fn remote_cancelled_command_batch_releases_held_inputs_and_skips_remaining_commands() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(30),
                updates: vec![
                    ready_update("h1", parse_dsl_line("hold ctrl").unwrap()),
                    ready_update("s1", parse_dsl_line("sleep 200").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        let producer_tx = ev_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = producer_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(31),
                    updates: vec![CommandUpdate {
                        id: "c1".into(),
                        op: CommandUpdateOp::Cancelled,
                        input_video_capture_ntp_ms: None,
                        command: None,
                        preview: None,
                        append: None,
                        field: None,
                        command_type: None,
                    }],
                })
                .await;
            let _ = producer_tx
                .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                .await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()),
        )
        .await
        .expect("session should exit on SessionClosed");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Hold, CommandKind::Sleep]);
        assert!(runner.release_calls.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn remote_cancellation_cancels_deferred_batches_and_preserves_mixed_batch_results() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(40),
                updates: vec![
                    ready_update("s1", parse_dsl_line("sleep 200").unwrap()),
                    ready_update("c1", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        let producer_tx = ev_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = producer_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(41),
                    updates: vec![ready_update("deferred-move", parse_dsl_line("move 10,10").unwrap())],
                })
                .await;
            let _ = producer_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(42),
                    updates: vec![
                        CommandUpdate {
                            id: "deferred-move".into(),
                            op: CommandUpdateOp::Cancelled,
                            input_video_capture_ntp_ms: None,
                            command: None,
                            preview: None,
                            append: None,
                            field: None,
                            command_type: None,
                        },
                        ready_update("mixed-ready", parse_dsl_line("press a").unwrap()),
                    ],
                })
                .await;
            let _ = producer_tx
                .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                .await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()),
        )
        .await
        .expect("session should exit on SessionClosed");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);

        type BatchResultSummary = (Option<u64>, Vec<(String, bool)>);
        let sent = session.sent_results.lock().unwrap().clone();
        let summary: Vec<BatchResultSummary> =
            sent.into_iter().map(|(seq, res)| (seq, res.into_iter().map(|r| (r.command_id, r.ok)).collect())).collect();
        assert_eq!(
            summary,
            vec![
                (Some(40), vec![("s1".into(), false), ("c1".into(), false)]),
                (Some(41), vec![("deferred-move".into(), false)]),
                (Some(42), vec![("mixed-ready".into(), false)]),
            ]
        );
    }

    #[tokio::test]
    async fn mixed_cancelled_hangup_and_ready_batch_reports_all_batch_results_before_exiting() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(50),
                updates: vec![
                    ready_update("s1", parse_dsl_line("sleep 200").unwrap()),
                    ready_update("c1", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        let producer_tx = ev_tx.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = producer_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(51),
                    updates: vec![ready_update("def-1", parse_dsl_line("move 10,10").unwrap())],
                })
                .await;
            let _ = producer_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(52),
                    updates: vec![
                        CommandUpdate {
                            id: "def-1".into(),
                            op: CommandUpdateOp::Cancelled,
                            input_video_capture_ntp_ms: None,
                            command: None,
                            preview: None,
                            append: None,
                            field: None,
                            command_type: None,
                        },
                        ready_update("mixed-click", parse_dsl_line("click").unwrap()),
                        ready_update("hup-1", CommandBody::empty(CommandKind::Hangup)),
                    ],
                })
                .await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()),
        )
        .await
        .expect("session should exit promptly on mixed Hangup batch");

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        type BatchResultSummary = (Option<u64>, Vec<(String, bool)>);
        let summary: Vec<BatchResultSummary> = session
            .sent_results
            .lock()
            .unwrap()
            .clone()
            .into_iter()
            .map(|(seq, res)| (seq, res.into_iter().map(|r| (r.command_id, r.ok)).collect()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (Some(50), vec![("s1".into(), false), ("c1".into(), false)]),
                (Some(51), vec![("def-1".into(), false)]),
                (Some(52), vec![("mixed-click".into(), false), ("hup-1".into(), true)]),
            ]
        );
    }

    #[test]
    fn oversized_cancelled_terminal_results_chunk_within_wire_limit() {
        let mut results: Vec<CommandExecutionResult> =
            (0..1050).map(|i| skipped_command(format!("c{i}"), "input batch cancelled")).collect();
        results.push(CommandExecutionResult {
            command_id: "hup-1".into(),
            ok: true,
            error: None,
            output: None,
            timing: None,
        });
        assert!(
            ClientEvent::ComputerCommandResults { batch_seq: Some(99), results: results.clone() }
                .to_wire_bytes()
                .is_err()
        );

        let chunks = chunk_command_results(Some(99), results);
        assert!(chunks.len() >= 2);
        let mut total = 0usize;
        let mut saw_hangup = false;
        for chunk in chunks {
            total += chunk.len();
            if chunk.iter().any(|r| r.command_id == "hup-1" && r.ok) {
                saw_hangup = true;
            }
            assert!(
                ClientEvent::ComputerCommandResults { batch_seq: Some(99), results: chunk }.to_wire_bytes().is_ok()
            );
        }
        assert_eq!(total, 1051);
        assert!(saw_hangup);
    }

    fn test_creds() -> Credentials {
        Credentials {
            access_token: "synthetic-test-token".into(),
            account_id: Some("acct-synthetic".into()),
            source: opendyv_auth::AuthSource::EnvVar,
        }
    }

    #[tokio::test]
    async fn resolve_session_target_uses_tbo_primary_and_respects_overrides() {
        use opendyv_lab::mock::{MockConfig, MockServer, TBO_PRIMARY_PATH};

        let server = MockServer::start(MockConfig::default()).await.unwrap();
        let creds = test_creds();

        // Discovers URL and default model when --signaling-url and --model are unset.
        let discovered =
            resolve_session_target(&creds, None, Some(&server.backend_base_url()), false, None).await.unwrap();
        assert!(discovered.discovered);
        assert_eq!(
            opendyv_transceiver::normalize_signaling_url(discovered.signaling_url.as_deref().unwrap())
                .unwrap()
                .as_str(),
            server.signaling_url()
        );
        assert_eq!(discovered.model.as_deref(), Some("synthetic-model"));
        assert_eq!(server.requests_to(TBO_PRIMARY_PATH).len(), 1);

        // Keeps explicit --model while still using discovered primary URL.
        let with_model =
            resolve_session_target(&creds, None, Some(&server.backend_base_url()), false, Some("explicit-m".into()))
                .await
                .unwrap();
        assert_eq!(with_model.model.as_deref(), Some("explicit-m"));
        assert_eq!(server.requests_to(TBO_PRIMARY_PATH).len(), 2);

        // --no-discovery skips tbo/primary even when --backend-url is set.
        let bypassed =
            resolve_session_target(&creds, None, Some(&server.backend_base_url()), true, None).await.unwrap();
        assert!(!bypassed.discovered);
        assert_eq!(bypassed.signaling_url, None);
        assert_eq!(bypassed.model, None);
        assert_eq!(server.requests_to(TBO_PRIMARY_PATH).len(), 2);

        // Explicit --signaling-url skips tbo/primary even when --backend-url is set.
        let direct =
            resolve_session_target(&creds, Some(server.signaling_url()), Some(&server.backend_base_url()), false, None)
                .await
                .unwrap();
        assert!(!direct.discovered);
        assert_eq!(direct.signaling_url.as_deref(), Some(server.signaling_url().as_str()));
        assert_eq!(server.requests_to(TBO_PRIMARY_PATH).len(), 2);

        server.shutdown().await;
    }

    #[test]
    fn discovery_fails_fast_on_401_403_429_and_redacts_secrets() {
        let creds = test_creds();
        let prod_client = BackendClient::new().unwrap();
        for (status, expected_snippet) in
            [(401, "opendyv auth login"), (403, "OPENDYV_ACCOUNT_ID"), (429, "Wait before retrying")]
        {
            let err = apply_discovery_result(
                Err(AuthError::Http {
                    status,
                    body: creds.redact_body(br#"{"error":{"message":"rejected synthetic-test-token acct-synthetic"}}"#),
                }),
                false,
                &prod_client,
                None,
                &creds,
            )
            .unwrap_err();
            let shown = err.to_string();
            assert!(shown.contains(&status.to_string()), "{shown}");
            assert!(shown.contains(expected_snippet), "{shown}");
            assert!(shown.contains("--no-discovery"), "{shown}");
            assert!(shown.contains("https://chatgpt.com/realtime/sd"), "{shown}");
            assert!(!shown.contains("synthetic-test-token"), "leaked token: {shown}");
            assert!(!shown.contains("acct-synthetic"), "leaked account_id: {shown}");
        }

        // Custom backend rejection must omit custom path segments and must not suggest bare --no-discovery.
        let custom_client =
            BackendClient::with_base_url("http://127.0.0.1:9000/private-tenant-path/backend-api").unwrap();
        let custom_err = apply_discovery_result(
            Err(AuthError::Http { status: 403, body: r#"{"error":{"message":"denied"}}"#.into() }),
            true,
            &custom_client,
            None,
            &creds,
        )
        .unwrap_err()
        .to_string();
        assert!(custom_err.contains("--signaling-url"), "{custom_err}");
        assert!(!custom_err.contains("--no-discovery"), "{custom_err}");
        assert!(!custom_err.contains("private-tenant-path"), "leaked custom path: {custom_err}");
    }

    #[test]
    fn discovery_fallback_and_url_security_boundaries() {
        let creds = test_creds();
        let prod_client = BackendClient::new().unwrap();
        let local_client = BackendClient::with_base_url("http://127.0.0.1:9000/backend-api").unwrap();

        // Default backend falls back to default signaling URL on 500 or missing primary_url.
        let fallback_500 = apply_discovery_result(
            Err(AuthError::Http { status: 500, body: r#"{"error":{"message":"upstream"}}"#.into() }),
            false,
            &prod_client,
            Some("keep-model".into()),
            &creds,
        )
        .unwrap();
        assert_eq!(
            fallback_500,
            ResolvedTarget { signaling_url: None, model: Some("keep-model".into()), discovered: false }
        );

        let fallback_missing_url = apply_discovery_result(
            Ok(EngineDiscovery {
                raw: serde_json::json!({"model": "discovered-default"}),
                primary_url: None,
                default_model: Some("discovered-default".into()),
            }),
            false,
            &prod_client,
            None,
            &creds,
        )
        .unwrap();
        assert_eq!(
            fallback_missing_url,
            ResolvedTarget { signaling_url: None, model: Some("discovered-default".into()), discovered: true }
        );

        // Explicit --backend-url refuses silent fallback to production on 500 or missing URL
        // and never suggests bare --no-discovery or exposes custom backend paths.
        let custom_err_500 = apply_discovery_result(
            Err(AuthError::Http { status: 500, body: "{}".into() }),
            true,
            &local_client,
            None,
            &creds,
        )
        .unwrap_err()
        .to_string();
        assert!(
            custom_err_500.contains("--signaling-url") && !custom_err_500.contains("--no-discovery"),
            "{custom_err_500}"
        );

        let custom_missing = apply_discovery_result(
            Ok(EngineDiscovery { raw: serde_json::json!({}), primary_url: None, default_model: None }),
            true,
            &local_client,
            None,
            &creds,
        )
        .unwrap_err()
        .to_string();
        assert!(
            custom_missing.contains("--signaling-url") && !custom_missing.contains("--no-discovery"),
            "{custom_missing}"
        );

        // Non-loopback backend cannot redirect credentials to plain http:// or an unapproved HTTPS origin.
        let downgrade = apply_discovery_result(
            Ok(EngineDiscovery {
                raw: serde_json::json!({"url": "http://127.0.0.1:9000/realtime/sd"}),
                primary_url: Some("http://127.0.0.1:9000/realtime/sd".into()),
                default_model: None,
            }),
            false,
            &prod_client,
            None,
            &creds,
        )
        .unwrap_err();
        assert!(downgrade.to_string().contains("non-HTTPS"), "{downgrade}");

        let unapproved_https = apply_discovery_result(
            Ok(EngineDiscovery {
                raw: serde_json::json!({"url": "https://evil.example/realtime/sd"}),
                primary_url: Some("https://evil.example/realtime/sd".into()),
                default_model: None,
            }),
            false,
            &prod_client,
            None,
            &creds,
        )
        .unwrap_err();
        assert!(unapproved_https.to_string().contains("not allowed"), "{unapproved_https}");
    }

    #[test]
    fn connect_error_formats_signaling_401_403_429_without_leaking_credentials() {
        let creds = test_creds();
        let err = TransceiverError::SignalingRejected {
            status: 403,
            body: r#"{"error":{"message":"entitlement missing for \u0073ynthetic-test-token acct-synthetic"}}"#.into(),
        };
        let formatted = format_connect_error(&err, &creds).to_string();
        assert!(formatted.contains("403 Forbidden"), "{formatted}");
        assert!(formatted.contains("OPENDYV_ACCOUNT_ID"), "{formatted}");
        assert!(!formatted.contains("synthetic-test-token"), "{formatted}");
        assert!(!formatted.contains("acct-synthetic"), "{formatted}");
    }
}
