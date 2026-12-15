use std::collections::VecDeque;
use std::future::Future;
use std::io::BufRead;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use tokio::sync::{mpsc, watch};
use tracing::{error, info, warn};

use opendyv_auth::resolve_credentials;
use opendyv_platform::{
    DesktopCommandExecutor, DisplayInfo, EncodedVideoFrame, ExecutorConfig, H264ScreenCapturer, InputBackendKind,
    OverlayState, PlatformError, list_displays_detailed, primary_display,
};
use opendyv_protocol::{
    ClientEvent, CommandBody, CommandExecutionResult, CommandKind, CommandUpdate, CommandUpdateOp, ReasoningEffort,
    SafetyOutcome, ServerEvent,
};
use opendyv_transceiver::{PeerConfig, SessionConfig, SkydiveSession};

const MAX_PENDING_EVENTS: usize = 64;
const MAX_PENDING_EVENT_BYTES: usize = 512 * 1024;
const MAX_PENDING_STDIN: usize = 16;

pub struct RunOptions {
    pub initial_prompt: Option<String>,
    pub signaling_url: Option<String>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub fps: u32,
    pub max_width: u32,
    pub dry_run: bool,
    pub no_video: bool,
    pub ice_servers: Option<Vec<String>>,
}

trait SessionTransport {
    fn next_event(&mut self) -> impl Future<Output = Option<ServerEvent>>;
    fn closed_watcher(&self) -> watch::Receiver<bool>;
    fn push_video_frame(&self, frame: EncodedVideoFrame) -> impl Future<Output = Result<()>>;
    fn send_text(&self, text: String) -> impl Future<Output = Result<()>>;
    fn send_event(&self, ev: &ClientEvent) -> impl Future<Output = Result<()>>;
    fn send_command_results(
        &self,
        batch_seq: Option<u64>,
        results: Vec<CommandExecutionResult>,
    ) -> impl Future<Output = Result<()>>;
}

impl SessionTransport for SkydiveSession {
    async fn next_event(&mut self) -> Option<ServerEvent> {
        SkydiveSession::next_event(self).await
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
}

trait CommandRunner {
    fn execute(&self, command_id: &str, cmd: &CommandBody) -> impl Future<Output = CommandExecutionResult>;
    fn release_all(&self) -> impl Future<Output = Result<(), PlatformError>>;
}

impl CommandRunner for DesktopCommandExecutor {
    async fn execute(&self, command_id: &str, cmd: &CommandBody) -> CommandExecutionResult {
        DesktopCommandExecutor::execute(self, command_id, cmd).await
    }

    async fn release_all(&self) -> Result<(), PlatformError> {
        DesktopCommandExecutor::release_all(self).await
    }
}

struct PendingEvents {
    queue: VecDeque<(ServerEvent, usize)>,
    bytes: usize,
}

impl PendingEvents {
    fn new() -> Self {
        Self { queue: VecDeque::new(), bytes: 0 }
    }

    fn push(&mut self, ev: ServerEvent) -> bool {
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
        self.queue.push_back((ev, size));
        true
    }

    fn pop_front(&mut self) -> Option<ServerEvent> {
        let (ev, size) = self.queue.pop_front()?;
        self.bytes = self.bytes.saturating_sub(size);
        Some(ev)
    }
}

fn has_executable_command(updates: &[opendyv_protocol::CommandUpdate]) -> bool {
    updates.iter().any(|u| u.op == CommandUpdateOp::Ready && u.command.is_some())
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
    tokio::pin!(shutdown);
    let mut transport_closed = session.closed_watcher();
    let mut pending_events = PendingEvents::new();
    let mut pending_stdin: VecDeque<String> = VecDeque::new();
    let mut stdin_open = true;

    loop {
        if *transport_closed.borrow() {
            println!("Session transport closed.");
            break;
        }
        if let Some(line) = pending_stdin.pop_front() {
            if handle_stdin_line(session, overlay, line).await {
                break;
            }
            continue;
        }

        let event = if let Some(ev) = pending_events.pop_front() {
            ev
        } else {
            tokio::select! {
                biased;
                _ = &mut shutdown => {
                    info!("Shutting down Skydive session");
                    break;
                }
                _ = wait_for_closed(&mut transport_closed) => {
                    println!("Session transport closed.");
                    break;
                }
                maybe_line = stdin_rx.recv(), if stdin_open => {
                    match maybe_line {
                        Some(line) => {
                            if handle_stdin_line(session, overlay, line).await {
                                break;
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
                        println!("Session stream closed.");
                        break;
                    };
                    event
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
                    println!("[status] {t}");
                    overlay.set_status_label(Some(t));
                }
            }
            ServerEvent::ComputerCommands { batch_seq, updates } => {
                let mut results = Vec::new();
                let mut should_exit = false;
                let mut skip_send_results = false;

                for u in updates {
                    if u.op == CommandUpdateOp::Ready
                        && let Some(cmd) = u.command
                    {
                        let is_terminal = matches!(cmd.kind, CommandKind::Stop | CommandKind::Hangup);
                        let exec_fut = executor.execute(&u.id, &cmd);
                        tokio::pin!(exec_fut);

                        let res = loop {
                            tokio::select! {
                                biased;
                                _ = &mut shutdown => {
                                    info!("Shutting down Skydive session during command execution");
                                    should_exit = true;
                                    skip_send_results = true;
                                    break None;
                                }
                                _ = wait_for_closed(&mut transport_closed) => {
                                    println!("Session transport closed.");
                                    should_exit = true;
                                    skip_send_results = true;
                                    break None;
                                }
                                maybe_line = stdin_rx.recv(), if stdin_open => {
                                    match maybe_line {
                                        Some(line) if line == "/quit" || line == "/exit" => {
                                            info!("Exiting Skydive session on {line} during command execution");
                                            should_exit = true;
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
                                            println!("Session stream closed.");
                                            should_exit = true;
                                            skip_send_results = true;
                                            break None;
                                        }
                                        Some(ServerEvent::SessionClosed { reason, message }) => {
                                            println!("[closed {:?}] {:?}", reason, message);
                                            should_exit = true;
                                            skip_send_results = true;
                                            break None;
                                        }
                                        Some(ServerEvent::ComputerCommands { updates, .. })
                                            if updates.iter().any(|u| {
                                                u.op == CommandUpdateOp::Ready
                                                    && u.command.as_ref().is_some_and(|c| {
                                                        matches!(c.kind, CommandKind::Stop | CommandKind::Hangup)
                                                    })
                                            }) =>
                                        {
                                            info!("Exiting Skydive session on Stop/Hangup batch during active command");
                                            should_exit = true;
                                            skip_send_results = true;
                                            break None;
                                        }
                                        Some(ServerEvent::ComputerCommands { batch_seq, updates }) => {
                                            if !has_executable_command(&updates) {
                                                // Streaming Begin/Delta/Cancelled-only updates carry no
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
                                                should_exit = true;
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
                        };

                        let Some(res) = res else {
                            break;
                        };
                        println!("[cmd {}] {:?} -> ok={}", u.id, cmd.kind, res.ok);
                        results.push(res);
                        if is_terminal {
                            info!("Exiting Skydive session on {:?} command", cmd.kind);
                            should_exit = true;
                            break;
                        }
                    }
                }
                if !results.is_empty()
                    && !skip_send_results
                    && let Err(err) = session.send_command_results(batch_seq, results).await
                {
                    warn!("Failed to send command results: {err}");
                }
                if should_exit {
                    break;
                }
            }
            ServerEvent::ComputerSafetyFinished { outcome, explanation, .. } => {
                println!("[safety] {:?}: {:?}", outcome, explanation);
            }
            ServerEvent::Error { code, message } => {
                eprintln!("[error {:?}] {:?}", code, message);
            }
            ServerEvent::SessionClosed { reason, message } => {
                println!("[closed {:?}] {:?}", reason, message);
                break;
            }
            other => {
                info!("Event: {:?}", other);
            }
        }
    }

    if let Err(err) = executor.release_all().await {
        warn!("Failed to release held inputs during session teardown: {err}");
    }
}

pub async fn run_session(opts: RunOptions) -> Result<()> {
    let creds = resolve_credentials().await?;
    info!("Authenticated via {:?} (account_id={:?})", creds.source, creds.account_id);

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
        list_displays_detailed()?.primary_for_input()?
    };
    let overlay = Arc::new(OverlayState::new());
    let executor = DesktopCommandExecutor::new(
        ExecutorConfig { dry_run: opts.dry_run, display: primary.clone(), force_backend: None },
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
        signaling_url: opts.signaling_url,
        peer,
        model: opts.model,
        reasoning_effort: opts.reasoning_effort,
        enable_audio: true,
        enable_ink: true,
        enable_inspect: true,
        ..Default::default()
    };

    let mut session = SkydiveSession::connect(&creds, cfg).await?;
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

    if let Some(prompt) = opts.initial_prompt {
        println!("> {prompt}");
        session.send_text(prompt).await?;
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
        let mut interrupt = std::pin::pin!(tokio::signal::ctrl_c());
        let mut deferred = VecDeque::new();
        'session: loop {
            tokio::select! {
                _ = &mut interrupt => {
                    info!("Shutting down Skydive session");
                    break;
                }
                Some(frame) = frame_rx.recv() => {
                    if let Err(err) = session.push_video_frame(frame.annex_b, frame.duration).await {
                        warn!("Failed to push H.264 frame: {err}");
                    }
                }
                Some(line) = stdin_rx.recv() => {
                    if handle_stdin_line(&session, &overlay, line).await {
                        break;
                    }
                }
                ev = next_runner_event(&mut deferred, async || session.next_event().await) => {
                    let Some((event, skip_commands)) = ev else {
                        println!("Session stream closed.");
                        break;
                    };
                    match event {
                        ServerEvent::ComputerLabelUpdated { title, .. } => {
                            if let Some(t) = title {
                                println!("[status] {t}");
                                overlay.set_status_label(Some(t));
                            }
                        }
                        ServerEvent::ComputerCommands { batch_seq, updates } => {
                            let Some(results) = run_perfuncted_batch(
                                &executor,
                                updates,
                                skip_commands,
                                &mut deferred,
                                interrupt.as_mut(),
                                async || session.next_event().await,
                            )
                            .await
                            else {
                                break 'session;
                            };
                            if !results.is_empty()
                                && let Err(err) = session.send_command_results(batch_seq, results).await
                            {
                                executor.cancel_owned_input().await;
                                warn!("Failed to send command results: {err}");
                                break 'session;
                            }
                        }
                        ServerEvent::ComputerSafetyFinished { outcome, explanation, .. } => {
                            if outcome != SafetyOutcome::Allowed {
                                executor.cancel_owned_input().await;
                            }
                            println!("[safety] {:?}: {:?}", outcome, explanation);
                        }
                        ServerEvent::Error { code, message } => {
                            executor.cancel_owned_input().await;
                            eprintln!("[error {:?}] {:?}", code, message);
                        }
                        ServerEvent::SessionClosed { reason, message } => {
                            println!("[closed {:?}] {:?}", reason, message);
                            break;
                        }
                        other => {
                            info!("Event: {:?}", other);
                        }
                    }
                }
            }
        }
    } else {
        run_event_loop(&mut session, &executor, &overlay, &mut frame_rx, &mut stdin_rx, async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await;
    }

    executor.cancel_owned_input().await;
    stop_capture.store(true, std::sync::atomic::Ordering::Relaxed);
    let _ = session.close().await;
    Ok(())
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

fn stops_input(kind: &CommandKind) -> bool {
    matches!(kind, CommandKind::Stop | CommandKind::Hangup | CommandKind::CancelConfirmation)
}

fn skipped_command(command_id: String, reason: &str) -> CommandExecutionResult {
    CommandExecutionResult { command_id, ok: false, error: Some(reason.into()), output: None, timing: None }
}

async fn run_perfuncted_batch(
    executor: &DesktopCommandExecutor,
    updates: Vec<CommandUpdate>,
    skip_commands: bool,
    deferred: &mut DeferredEvents,
    mut interrupt: Pin<&mut impl Future>,
    mut next_event: impl AsyncFnMut() -> Option<ServerEvent>,
) -> Option<Vec<CommandExecutionResult>> {
    let mut results = Vec::new();
    let mut skip = (skip_commands || updates.iter().any(|u| u.op == CommandUpdateOp::Cancelled))
        .then_some("input batch cancelled");
    if skip.is_some() {
        executor.cancel_owned_input().await;
    }
    for update in updates {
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
        loop {
            tokio::select! {
                biased;
                _ = &mut interrupt => {
                    cancel.send_replace(true);
                    action.await;
                    return None;
                }
                event = next_event() => {
                    let Some(event) = event else {
                        cancel.send_replace(true);
                        action.await;
                        return None;
                    };
                    if matches!(event, ServerEvent::SessionClosed { .. }) || deferred.len() >= 256 {
                        cancel.send_replace(true);
                        action.await;
                        return None;
                    }
                    let stop = interrupts_input(&event);
                    deferred.push_back((event, stop));
                    if stop {
                        cancel.send_replace(true);
                        action.await;
                        executor.cancel_owned_input().await;
                        skip = Some("input batch cancelled by the server");
                        results.push(skipped_command(update.id.clone(), "input command cancelled by the server"));
                        break;
                    }
                }
                result = &mut action => {
                    println!("[cmd {}] {:?} -> ok={}", update.id, cmd.kind, result.ok);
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
    Some(results)
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use opendyv_protocol::{CloseReason, CommandUpdate, parse_dsl_line};
    use tokio::sync::oneshot;

    use super::*;

    struct FakeSession {
        events: mpsc::Receiver<ServerEvent>,
        closed_rx: watch::Receiver<bool>,
        sent_results: Mutex<Vec<(Option<u64>, Vec<CommandExecutionResult>)>>,
    }

    impl FakeSession {
        fn new(events: mpsc::Receiver<ServerEvent>) -> (Self, watch::Sender<bool>) {
            let (closed_tx, closed_rx) = watch::channel(false);
            (Self { events, closed_rx, sent_results: Mutex::new(Vec::new()) }, closed_tx)
        }
    }

    impl SessionTransport for FakeSession {
        async fn next_event(&mut self) -> Option<ServerEvent> {
            self.events.recv().await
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
            batch_seq: Option<u64>,
            results: Vec<CommandExecutionResult>,
        ) -> Result<()> {
            self.sent_results.lock().unwrap().push((batch_seq, results));
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeRunner {
        executed: Mutex<Vec<CommandKind>>,
        release_calls: AtomicUsize,
    }

    impl CommandRunner for FakeRunner {
        async fn execute(&self, command_id: &str, cmd: &CommandBody) -> CommandExecutionResult {
            self.executed.lock().unwrap().push(cmd.kind.clone());
            if cmd.kind == CommandKind::Sleep {
                tokio::time::sleep(Duration::from_millis(cmd.ms.unwrap_or(50))).await;
            }
            CommandExecutionResult {
                command_id: command_id.to_string(),
                ok: true,
                error: None,
                output: None,
                timing: None,
            }
        }

        async fn release_all(&self) -> Result<(), PlatformError> {
            self.release_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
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
                let _ = ev_tx.send(ServerEvent::Error { code: Some(format!("noise-{i}")), message: None }).await;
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
}
