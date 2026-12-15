use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::io::{IsTerminal, Write};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use opendyv_auth::{
    AuthError, BackendClient, BackendHttpDiagnostic, Credentials, EngineDiscovery, resolve_credentials,
    sanitize_diagnostic_text, validate_discovered_signaling_url,
};
use opendyv_platform::{
    AudioCaptureStream, AudioPlaybackSink, DesktopCommandExecutor, DisplayInfo, EncodedAudioFrame, EncodedVideoFrame,
    ExecutorConfig, H264ScreenCapturer, InputBackendKind, OverlayState, PlatformError, detect_display_server,
    detect_input_backend, list_displays_detailed, primary_display,
};
use opendyv_protocol::{
    ClientEvent, CommandBody, CommandExecutionResult, CommandKind, CommandTiming, CommandUpdate, CommandUpdateOp,
    MAX_EVENT_BYTES, ReasoningEffort, SafetyOutcome, ServerEvent, StartupTiming, TelemetryRecord, TelemetryReport,
};
use opendyv_transceiver::{InboundAudioReceiver, PeerConfig, SessionConfig, SkydiveSession, TransceiverError};

const MAX_PENDING_EVENTS: usize = 64;
const MAX_PENDING_EVENT_BYTES: usize = 512 * 1024;
const MAX_PENDING_STDIN: usize = 16;
const MAX_TRACKED_COMMANDS: usize = 256;
const MAX_CANCELLED_COMMANDS: usize = 512;
const MAX_PREVIEW_BYTES: usize = 4096;
const MAX_STDIN_LINE_BYTES: usize = 64 * 1024;
/// Offset in milliseconds between NTP epoch (1900-01-01) and Unix epoch (1970-01-01).
const NTP_UNIX_EPOCH_OFFSET_MS: u64 = 2_208_988_800_000;

#[derive(Clone)]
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
    pub no_audio: bool,
    pub send_telemetry_reports: bool,
    pub ice_servers: Option<Vec<String>>,
}

pub enum SessionEvent {
    Target { width: u32, height: u32, backend: InputBackendKind },
    Connected,
    Stopping,
    Status(String),
    Safety(String),
    Log(String),
    Error(String),
}

type Observer = Arc<dyn Fn(SessionEvent) + Send + Sync>;

pub struct SessionHooks {
    pub overlay: Arc<OverlayState>,
    pub input: mpsc::Receiver<StdinLine>,
    pub observe: Observer,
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
    if let Some(url) = &signaling_url {
        opendyv_transceiver::normalize_signaling_url(url).map_err(|err| format_connect_error(&err, creds))?;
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

#[derive(Clone, Default)]
struct TokenRedactor(Option<Credentials>);

impl TokenRedactor {
    #[cfg(test)]
    fn new(token: Option<String>) -> Self {
        Self(token.map(|access_token| Credentials {
            access_token,
            account_id: None,
            source: opendyv_auth::AuthSource::EnvVar,
        }))
    }

    fn redact(&self, text: &str) -> String {
        match &self.0 {
            Some(creds) => creds.redact(text),
            None => text.to_string(),
        }
    }

    fn redact_opt(&self, text: Option<&str>) -> Option<String> {
        text.map(|s| self.redact(s))
    }
}

impl fmt::Debug for TokenRedactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("TokenRedactor(<redacted>)")
    }
}

#[derive(Default)]
struct EventLoopConfig {
    observe: Option<Observer>,
    dry_run: bool,
    interactive_stdin: bool,
    send_telemetry_reports: bool,
    startup_timing: Option<StartupTiming>,
    redactor: TokenRedactor,
    #[cfg(test)]
    confirm_observer: Option<mpsc::UnboundedSender<String>>,
}

impl EventLoopConfig {
    fn emit(&self, event: SessionEvent) {
        if let Some(observe) = &self.observe {
            observe(event);
        }
    }

    async fn next_event(&self, session: &mut impl SessionTransport) -> Option<ServerEvent> {
        let event = session.next_event().await?;
        if let Some(observe) = &self.observe {
            let safe = |text: &str| truncate_utf8(&sanitize_diagnostic_text(&self.redactor.redact(text)), 1024);
            match &event {
                ServerEvent::ComputerLabelUpdated { title, .. } => {
                    observe(SessionEvent::Status(safe(title.as_deref().unwrap_or_default())));
                }
                ServerEvent::ComputerSafetyFinished { outcome, explanation, .. } => {
                    let detail = explanation.as_deref().map(safe).unwrap_or_default();
                    observe(SessionEvent::Safety(format!("{outcome:?} {detail}")));
                }
                ServerEvent::SessionClosed { reason, .. } => observe(SessionEvent::Log(format!("Closed {reason:?}"))),
                _ => {}
            }
        }
        Some(event)
    }

    fn command(&self, seq: u64, kind: &CommandKind, ok: bool) {
        let line = format!("[cmd #{seq}] {} -> ok={ok}", command_kind_label(kind));
        println!("{line}");
        self.emit(SessionEvent::Log(line));
    }
}

#[derive(Debug, Clone)]
pub struct StdinLine {
    text: String,
    received_at: Instant,
}

impl StdinLine {
    pub fn now(text: impl Into<String>) -> Self {
        Self { text: text.into(), received_at: Instant::now() }
    }
}

trait SessionTransport {
    fn next_event(&mut self) -> impl Future<Output = Option<ServerEvent>>;
    fn try_next_disconnect_diagnostic(&mut self) -> Option<ServerEvent> {
        None
    }
    fn closed_watcher(&self) -> watch::Receiver<bool>;
    fn push_video_frame(&self, frame: EncodedVideoFrame) -> impl Future<Output = Result<()>>;
    fn push_audio_frame(&self, frame: EncodedAudioFrame) -> impl Future<Output = Result<()>> + Send + 'static;
    fn clear_audio(&self) -> impl Future<Output = Result<()>>;
    fn audio_clear_epoch(&self) -> u64;
    fn send_text(&self, text: String) -> impl Future<Output = Result<()>>;
    fn send_event(&self, ev: &ClientEvent) -> impl Future<Output = Result<()>>;
    fn send_command_results(
        &self,
        batch_seq: Option<u64>,
        results: Vec<CommandExecutionResult>,
    ) -> impl Future<Output = Result<()>>;
    fn send_nack(&self, batch_seq: Option<u64>, reason: String) -> impl Future<Output = Result<()>>;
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

    fn push_audio_frame(&self, frame: EncodedAudioFrame) -> impl Future<Output = Result<()>> + Send + 'static {
        let write = SkydiveSession::push_audio_frame(self, frame.opus, frame.duration);
        async move { write.await.map_err(Into::into) }
    }

    async fn clear_audio(&self) -> Result<()> {
        SkydiveSession::clear_audio(self).await.map_err(Into::into)
    }

    fn audio_clear_epoch(&self) -> u64 {
        SkydiveSession::audio_clear_epoch(self)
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

    async fn send_nack(&self, batch_seq: Option<u64>, reason: String) -> Result<()> {
        SkydiveSession::send_nack(self, batch_seq, reason).await.map_err(Into::into)
    }

    async fn close(&self) -> Result<()> {
        SkydiveSession::close(self).await.map_err(Into::into)
    }
}

trait CommandRunner {
    fn execute_cancellable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        cancellation: Option<&watch::Receiver<bool>>,
    ) -> impl Future<Output = CommandExecutionResult>;
    fn cancel_owned_input(&self) -> impl Future<Output = ()>;
    fn release_all(&self) -> impl Future<Output = Result<(), PlatformError>>;
    fn shutdown(&self) -> impl Future<Output = Result<(), PlatformError>> {
        self.release_all()
    }
}

impl CommandRunner for DesktopCommandExecutor {
    async fn execute_cancellable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        cancellation: Option<&watch::Receiver<bool>>,
    ) -> CommandExecutionResult {
        DesktopCommandExecutor::execute_cancellable(self, command_id, cmd, cancellation).await
    }

    async fn cancel_owned_input(&self) {
        DesktopCommandExecutor::cancel_owned_input(self).await;
    }

    async fn release_all(&self) -> Result<(), PlatformError> {
        DesktopCommandExecutor::release_all(self).await
    }

    async fn shutdown(&self) -> Result<(), PlatformError> {
        DesktopCommandExecutor::shutdown(self).await
    }
}

trait ScreenCapturer {
    fn frame(&mut self, cancel: &AtomicBool) -> Result<EncodedVideoFrame, PlatformError>;
    fn stop(&mut self);
}

struct SessionCapture {
    video: H264ScreenCapturer,
    display: DisplayInfo,
}

impl SessionCapture {
    fn open(display: DisplayInfo, max_width: u32, fps: u32, cancel: &AtomicBool) -> Result<Self, PlatformError> {
        let video = H264ScreenCapturer::open_display_cancellable(&display, max_width, fps, Some(cancel))?;
        let mut capture = Self { video, display };
        capture.frame(cancel)?;
        capture.video.request_keyframe();
        Ok(capture)
    }

    fn check_display(expected: &DisplayInfo, actual: &DisplayInfo) -> Result<(), PlatformError> {
        if expected.id != actual.id
            || expected.x != actual.x
            || expected.y != actual.y
            || expected.width != actual.width
            || expected.height != actual.height
            || expected.scale_factor != actual.scale_factor
        {
            return Err(PlatformError::Capture("display layout changed, restart the session".into()));
        }
        Ok(())
    }
}

impl ScreenCapturer for SessionCapture {
    fn frame(&mut self, cancel: &AtomicBool) -> Result<EncodedVideoFrame, PlatformError> {
        let frame = self.video.capture_and_encode_cancellable(Some(cancel))?;
        Self::check_display(&self.display, self.video.display())?;
        Ok(frame)
    }

    fn stop(&mut self) {
        self.video.stop();
    }
}

type CaptureJoin = Arc<Mutex<Option<JoinHandle<Result<()>>>>>;

struct CaptureHandle {
    cancel: Arc<AtomicBool>,
    wake: std::sync::mpsc::Sender<()>,
    finished: watch::Receiver<()>,
    join: CaptureJoin,
}

impl CaptureHandle {
    fn spawn<C: ScreenCapturer>(
        interval: Duration,
        frame_tx: mpsc::Sender<EncodedVideoFrame>,
        open: impl FnOnce(&AtomicBool) -> Result<C, PlatformError> + Send + 'static,
    ) -> Result<(Self, oneshot::Receiver<()>)> {
        let cancel = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&cancel);
        let (wake, wake_rx) = std::sync::mpsc::channel();
        let (ready_tx, ready) = oneshot::channel();
        let (lifetime, finished) = watch::channel(());
        let handle = thread::Builder::new()
            .name("opendyv-capture".into())
            .spawn(move || {
                if flag.load(Ordering::Acquire) {
                    return Ok(());
                }
                let mut capture =
                    open(&flag).context("cannot start screen capture, check permissions or use --no-video")?;
                let mut result = Ok(());
                if ready_tx.send(()).is_ok() && wake_rx.recv().is_ok() {
                    while !flag.load(Ordering::Acquire) {
                        let tick = Instant::now();
                        let frame = capture.frame(&flag);
                        if flag.load(Ordering::Acquire) {
                            break;
                        }
                        match frame {
                            Ok(frame) => match frame_tx.try_send(frame) {
                                Ok(()) | Err(mpsc::error::TrySendError::Full(_)) => {}
                                Err(mpsc::error::TrySendError::Closed(_)) => break,
                            },
                            Err(err) => {
                                result = Err(anyhow!("screen capture stopped: {err}"));
                                break;
                            }
                        }
                        if wake_rx.recv_timeout(interval.saturating_sub(tick.elapsed())).is_ok() {
                            break;
                        }
                    }
                }
                drop(lifetime);
                capture.stop();
                result
            })
            .context("failed to spawn screen capture worker, retry with --no-video")?;
        Ok((Self { cancel, wake, finished, join: Arc::new(Mutex::new(Some(handle))) }, ready))
    }

    fn start(&self) {
        let _ = self.wake.send(());
    }

    fn signal_stop(&self) {
        self.cancel.store(true, Ordering::Release);
        let _ = self.wake.send(());
    }

    fn join(thread: &CaptureJoin) -> Result<()> {
        let mut slot = thread.lock().unwrap_or_else(|e| e.into_inner());
        match slot.take() {
            Some(handle) => handle.join().map_err(|_| anyhow!("screen capture worker panicked"))?,
            None => Ok(()),
        }
    }

    async fn stop_and_join(self) -> Result<()> {
        self.signal_stop();
        let thread = Arc::clone(&self.join);
        tokio::task::spawn_blocking(move || Self::join(&thread)).await?
    }
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        self.signal_stop();
        let join = || {
            let _ = Self::join(&self.join);
        };
        if tokio::runtime::Handle::try_current()
            .is_ok_and(|rt| rt.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        {
            tokio::task::block_in_place(join);
        } else {
            join();
        }
    }
}

async fn connect_with_capture<S, C: ScreenCapturer, F: Future<Output = ()>>(
    no_video: bool,
    interval: Duration,
    frame_tx: mpsc::Sender<EncodedVideoFrame>,
    open: impl FnOnce(&AtomicBool) -> Result<C, PlatformError> + Send + 'static,
    connect: impl AsyncFnOnce(Pin<&mut F>) -> Result<Option<S>>,
    shutdown: F,
) -> Result<Option<(S, Option<CaptureHandle>)>> {
    tokio::pin!(shutdown);
    let capture = if no_video {
        drop(frame_tx);
        None
    } else {
        let (worker, ready) = CaptureHandle::spawn(interval, frame_tx, open)?;
        tokio::select! {
            biased;
            _ = &mut shutdown => {
                let _ = worker.stop_and_join().await;
                return Ok(None);
            }
            result = ready => if result.is_err() {
                worker.stop_and_join().await?;
                bail!("screen capture exited before startup");
            },
        }
        Some(worker)
    };
    let result = connect(shutdown.as_mut()).await;
    if let Ok(Some(session)) = result {
        if let Some(worker) = &capture {
            worker.start();
        }
        return Ok(Some((session, capture)));
    }
    if let Some(worker) = capture {
        worker.stop_and_join().await?;
    }
    result.map(|_| None)
}

fn join_thread_on_drop(handle: JoinHandle<()>) {
    match tokio::runtime::Handle::try_current() {
        Ok(rt) if rt.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| {
                let _ = handle.join();
            });
        }
        Ok(_) => {
            // Never block a current-thread Tokio runtime's sole thread during Drop.
            // The worker thread has been signaled to wake and exit promptly.
            drop(handle);
        }
        Err(_) => {
            let _ = handle.join();
        }
    }
}

trait AudioCaptureControl: Send + Sync + 'static {
    fn last_error(&self) -> Option<String>;
    fn stop(&mut self);
}

impl AudioCaptureControl for AudioCaptureStream {
    fn last_error(&self) -> Option<String> {
        AudioCaptureStream::last_error(self)
    }

    fn stop(&mut self) {
        AudioCaptureStream::stop(self);
    }
}

struct AudioCaptureHandle {
    stream: Option<Box<dyn AudioCaptureControl>>,
}

impl AudioCaptureHandle {
    fn new<S: AudioCaptureControl>(stream: S) -> Self {
        Self { stream: Some(Box::new(stream)) }
    }

    fn last_error(&self) -> Option<String> {
        self.stream.as_ref().and_then(|s| s.last_error())
    }

    async fn stop_and_join(mut self) {
        if let Some(mut stream) = self.stream.take() {
            let _ = tokio::task::spawn_blocking(move || {
                stream.stop();
            })
            .await;
        }
    }
}

impl Drop for AudioCaptureHandle {
    fn drop(&mut self) {
        if let Some(mut stream) = self.stream.take() {
            match tokio::runtime::Handle::try_current() {
                Ok(rt) if rt.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                    tokio::task::block_in_place(|| stream.stop());
                }
                _ => stream.stop(),
            }
        }
    }
}

trait AudioPlaybackControl: Send + 'static {
    fn push_opus_for_epoch(
        &self,
        opus_packet: &[u8],
        expected_clear_epoch: u64,
    ) -> std::result::Result<usize, PlatformError>;
    fn clear(&self);
    fn is_running(&self) -> bool;
    fn last_error(&self) -> Option<String>;
    fn stop(&mut self);
}

impl AudioPlaybackControl for AudioPlaybackSink {
    fn push_opus_for_epoch(
        &self,
        opus_packet: &[u8],
        expected_clear_epoch: u64,
    ) -> std::result::Result<usize, PlatformError> {
        AudioPlaybackSink::push_opus_for_epoch(self, opus_packet, expected_clear_epoch)
    }

    fn clear(&self) {
        self.notify_external_clear();
    }

    fn is_running(&self) -> bool {
        AudioPlaybackSink::is_running(self)
    }

    fn last_error(&self) -> Option<String> {
        AudioPlaybackSink::last_error(self)
    }

    fn stop(&mut self) {
        AudioPlaybackSink::stop(self);
    }
}

struct AudioPlaybackHandle {
    stop_tx: watch::Sender<bool>,
    local_clear_tx: watch::Sender<u64>,
    task: Option<tokio::task::JoinHandle<()>>,
}

impl AudioPlaybackHandle {
    fn spawn<P: AudioPlaybackControl>(
        mut sink: P,
        mut inbound_audio: InboundAudioReceiver,
        mut session_clear_rx: watch::Receiver<u64>,
    ) -> Self {
        let (stop_tx, mut stop_rx) = watch::channel(false);
        let initial_epoch = (*session_clear_rx.borrow_and_update()).max(inbound_audio.min_clear_epoch());
        let (local_clear_tx, mut local_clear_rx) = watch::channel(initial_epoch);

        let task = tokio::spawn(async move {
            let mut last_applied_clear_epoch = inbound_audio.min_clear_epoch();
            if initial_epoch > last_applied_clear_epoch {
                sink.clear();
                inbound_audio.advance_min_clear_epoch(initial_epoch);
                last_applied_clear_epoch = initial_epoch;
            }

            let mut session_clear_open = true;
            let mut local_clear_open = true;

            loop {
                if *stop_rx.borrow() {
                    break;
                }
                let pending_epoch = (*session_clear_rx.borrow_and_update()).max(*local_clear_rx.borrow_and_update());
                if pending_epoch > last_applied_clear_epoch {
                    sink.clear();
                    inbound_audio.advance_min_clear_epoch(pending_epoch);
                    last_applied_clear_epoch = pending_epoch;
                }

                tokio::select! {
                    biased;
                    _ = stop_rx.wait_for(|&stopped| stopped) => {
                        break;
                    }
                    changed = session_clear_rx.changed(), if session_clear_open => {
                        match changed {
                            Ok(()) => {
                                let epoch = *session_clear_rx.borrow_and_update();
                                if epoch > last_applied_clear_epoch {
                                    sink.clear();
                                    inbound_audio.advance_min_clear_epoch(epoch);
                                    last_applied_clear_epoch = epoch;
                                }
                            }
                            Err(_) => {
                                session_clear_open = false;
                            }
                        }
                    }
                    changed = local_clear_rx.changed(), if local_clear_open => {
                        match changed {
                            Ok(()) => {
                                let epoch = *local_clear_rx.borrow_and_update();
                                if epoch > last_applied_clear_epoch {
                                    sink.clear();
                                    inbound_audio.advance_min_clear_epoch(epoch);
                                    last_applied_clear_epoch = epoch;
                                }
                            }
                            Err(_) => {
                                local_clear_open = false;
                            }
                        }
                    }
                    maybe_pkt = inbound_audio.recv() => {
                        let Some(pkt) = maybe_pkt else {
                            break;
                        };
                        let latest_epoch =
                            (*session_clear_rx.borrow_and_update()).max(*local_clear_rx.borrow_and_update());
                        if latest_epoch > last_applied_clear_epoch {
                            sink.clear();
                            inbound_audio.advance_min_clear_epoch(latest_epoch);
                            last_applied_clear_epoch = latest_epoch;
                        }
                        if pkt.clear_epoch < last_applied_clear_epoch {
                            continue;
                        }
                        if let Err(err) = sink.push_opus_for_epoch(&pkt.opus, pkt.clear_epoch) {
                            if !sink.is_running() {
                                let detail = sink.last_error().unwrap_or_else(|| err.to_string());
                                warn!(
                                    "Audio playback output stopped after device error ({detail}); continuing without speaker playback"
                                );
                                break;
                            }
                            debug!("Dropped undecodable inbound Opus audio packet: {err}");
                        }
                        let post_epoch =
                            (*session_clear_rx.borrow_and_update()).max(*local_clear_rx.borrow_and_update());
                        if post_epoch > last_applied_clear_epoch {
                            sink.clear();
                            inbound_audio.advance_min_clear_epoch(post_epoch);
                            last_applied_clear_epoch = post_epoch;
                        }
                    }
                }
            }

            // Drop the inbound receiver before stopping the native output stream so the WebRTC
            // track task switches to drain-only immediately while playback unwinds.
            drop(inbound_audio);
            let _ = tokio::task::spawn_blocking(move || {
                sink.stop();
            })
            .await;
        });

        Self { stop_tx, local_clear_tx, task: Some(task) }
    }

    fn notify_clear(&self, epoch: u64) {
        self.local_clear_tx.send_if_modified(|current| {
            if epoch > *current {
                *current = epoch;
                true
            } else {
                false
            }
        });
    }

    fn signal_stop(&self) {
        self.stop_tx.send_replace(true);
    }

    async fn stop_and_join(mut self) {
        self.signal_stop();
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for AudioPlaybackHandle {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

type PendingCaptureOutput = Option<
    std::result::Result<
        (AudioCaptureHandle, mpsc::Receiver<EncodedAudioFrame>, opendyv_platform::AudioStreamFormat),
        PlatformError,
    >,
>;
type PendingCaptureTask = tokio::task::JoinHandle<PendingCaptureOutput>;
type PendingPlaybackOutput =
    Option<std::result::Result<(AudioPlaybackHandle, opendyv_platform::AudioStreamFormat), PlatformError>>;
type PendingPlaybackTask = tokio::task::JoinHandle<PendingPlaybackOutput>;

struct SessionAudio {
    capture: Option<AudioCaptureHandle>,
    capture_rx: mpsc::Receiver<EncodedAudioFrame>,
    capture_open: bool,
    pending_write: Option<Pin<Box<dyn Future<Output = Result<()>> + Send>>>,
    playback: Option<AudioPlaybackHandle>,
    pending_capture: Option<PendingCaptureTask>,
    pending_playback: Option<PendingPlaybackTask>,
    startup_aborted: Arc<std::sync::atomic::AtomicBool>,
}

impl SessionAudio {
    fn disabled() -> Self {
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        Self {
            capture: None,
            capture_rx: rx,
            capture_open: false,
            pending_write: None,
            playback: None,
            pending_capture: None,
            pending_playback: None,
            startup_aborted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    #[cfg(test)]
    fn from_ready(
        capture: Option<AudioCaptureHandle>,
        capture_rx: mpsc::Receiver<EncodedAudioFrame>,
        playback: Option<AudioPlaybackHandle>,
    ) -> Self {
        Self {
            capture_open: capture.is_some(),
            pending_write: None,
            capture,
            capture_rx,
            playback,
            pending_capture: None,
            pending_playback: None,
            startup_aborted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
        }
    }

    fn playback(&self) -> Option<&AudioPlaybackHandle> {
        self.playback.as_ref()
    }

    fn notify_clear(&self, epoch: u64) {
        if let Some(playback) = self.playback.as_ref() {
            playback.notify_clear(epoch);
        }
    }

    fn has_activity(&self) -> bool {
        !self.startup_aborted.load(std::sync::atomic::Ordering::Acquire)
            && (self.pending_capture.is_some()
                || self.capture_open
                || self.pending_write.is_some()
                || self.pending_playback.is_some())
    }

    fn start_write(&mut self, session: &impl SessionTransport, frame: EncodedAudioFrame) {
        debug_assert!(self.pending_write.is_none());
        self.pending_write = Some(Box::pin(session.push_audio_frame(frame)));
    }

    /// Drives pending audio device startup and yields outbound encoded microphone frames as soon
    /// as capture is ready. Cancel-safe for use inside `tokio::select!`.
    async fn next_activity(&mut self) -> Option<EncodedAudioFrame> {
        loop {
            let poll_pending_cap = self.pending_capture.is_some();
            let writing = self.pending_write.is_some();
            let poll_cap_rx = !poll_pending_cap && self.capture_open && !writing;
            let poll_pending_play = self.pending_playback.is_some();
            if !poll_pending_cap && !poll_cap_rx && !poll_pending_play && !writing {
                return None;
            }
            tokio::select! {
                biased;
                res = async { self.pending_playback.as_mut().expect("guarded").await }, if poll_pending_play => {
                    self.pending_playback = None;
                    match res {
                        Ok(Some(Ok((handle, fmt)))) => {
                            info!(
                                sample_rate = fmt.sample_rate,
                                channels = fmt.channels,
                                device = ?fmt.device_name,
                                "Started audio playback output"
                            );
                            self.playback = Some(handle);
                        }
                        Ok(Some(Err(PlatformError::AudioUnavailable(reason)))) => {
                            warn!("Audio playback output unavailable ({reason}); continuing without speaker playback");
                        }
                        Ok(Some(Err(err))) => {
                            warn!("Audio playback output failed to start ({err}); continuing without speaker playback");
                        }
                        Ok(None) | Err(_) => {
                            warn!("Audio playback output startup interrupted; continuing without speaker playback");
                        }
                    }
                }
                res = async { self.pending_capture.as_mut().expect("guarded").await }, if poll_pending_cap => {
                    self.pending_capture = None;
                    match res {
                        Ok(Some(Ok((cap, rx, fmt)))) => {
                            info!(
                                sample_rate = fmt.sample_rate,
                                channels = fmt.channels,
                                device = ?fmt.device_name,
                                "Started microphone audio capture"
                            );
                            self.capture = Some(cap);
                            self.capture_rx = rx;
                            self.capture_open = true;
                        }
                        Ok(Some(Err(PlatformError::AudioUnavailable(reason)))) => {
                            warn!("Microphone audio capture unavailable ({reason}); continuing without microphone input");
                            self.capture_open = false;
                        }
                        Ok(Some(Err(err))) => {
                            warn!("Microphone audio capture failed to start ({err}); continuing without microphone input");
                            self.capture_open = false;
                        }
                        Ok(None) | Err(_) => {
                            warn!("Microphone audio capture startup interrupted; continuing without microphone input");
                            self.capture_open = false;
                        }
                    }
                }
                result = async { self.pending_write.as_mut().expect("guarded").await }, if writing => {
                    self.pending_write = None;
                    if let Err(err) = result {
                        warn!("Failed to push Opus audio frame: {err}");
                    }
                }
                maybe_frame = self.capture_rx.recv(), if poll_cap_rx => {
                    match maybe_frame {
                        Some(frame) => return Some(frame),
                        None => {
                            self.capture_open = false;
                            if let Some(err) = self.capture.as_ref().and_then(AudioCaptureHandle::last_error) {
                                warn!(
                                    "Microphone audio capture stopped after device error ({err}); continuing without microphone input"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    fn signal_stop(&mut self) {
        self.startup_aborted.store(true, std::sync::atomic::Ordering::Release);
        self.capture_open = false;
        self.capture_rx.close();
        self.pending_write = None;
        if let Some(ref playback) = self.playback {
            playback.signal_stop();
        }
    }

    async fn stop_and_join(mut self) {
        self.signal_stop();
        let active_capture = self.capture.take();
        let active_playback = self.playback.take();
        let pending_capture = self.pending_capture.take();
        let pending_playback = self.pending_playback.take();

        // Unwind capture and playback concurrently so an active microphone stops immediately
        // even if speaker startup is still pending, and every pending opener is joined and
        // stopped deterministically before teardown completes.
        let stop_capture = async move {
            if let Some(cap) = active_capture {
                cap.stop_and_join().await;
            }
            if let Some(task) = pending_capture
                && let Ok(Some(Ok((cap, mut rx, _)))) = task.await
            {
                rx.close();
                cap.stop_and_join().await;
            }
        };
        let stop_playback = async move {
            if let Some(play) = active_playback {
                play.stop_and_join().await;
            }
            if let Some(task) = pending_playback
                && let Ok(Some(Ok((play, _)))) = task.await
            {
                play.stop_and_join().await;
            }
        };
        tokio::join!(stop_capture, stop_playback);
    }
}

impl Drop for SessionAudio {
    fn drop(&mut self) {
        self.signal_stop();
    }
}

fn start_session_audio_with<C, P, Fc, Fp>(
    enable_capture: bool,
    enable_playback: bool,
    inbound_audio: Option<InboundAudioReceiver>,
    clear_watcher: watch::Receiver<u64>,
    open_capture: Fc,
    open_playback: Fp,
) -> SessionAudio
where
    C: AudioCaptureControl,
    P: AudioPlaybackControl,
    Fc: FnOnce(
            Arc<std::sync::atomic::AtomicBool>,
        ) -> std::result::Result<
            (C, mpsc::Receiver<EncodedAudioFrame>, opendyv_platform::AudioStreamFormat),
            PlatformError,
        > + Send
        + 'static,
    Fp: FnOnce(
            Arc<std::sync::atomic::AtomicBool>,
        ) -> std::result::Result<(P, opendyv_platform::AudioStreamFormat), PlatformError>
        + Send
        + 'static,
{
    if !enable_capture && !enable_playback {
        drop(inbound_audio);
        return SessionAudio::disabled();
    }

    let startup_aborted = Arc::new(std::sync::atomic::AtomicBool::new(false));

    let pending_capture = if enable_capture {
        let capture_aborted = Arc::clone(&startup_aborted);
        Some(tokio::task::spawn_blocking(move || match open_capture(Arc::clone(&capture_aborted)) {
            Ok((mut stream, rx, fmt)) => {
                if capture_aborted.load(std::sync::atomic::Ordering::Acquire) {
                    stream.stop();
                    return None;
                }
                Some(Ok((AudioCaptureHandle::new(stream), rx, fmt)))
            }
            Err(err) => Some(Err(err)),
        }))
    } else {
        None
    };

    let pending_playback = if enable_playback {
        inbound_audio.map(|inbound_rx| {
            let playback_aborted = Arc::clone(&startup_aborted);
            tokio::spawn(async move {
                let open_aborted = Arc::clone(&playback_aborted);
                let opened = tokio::task::spawn_blocking(move || match open_playback(Arc::clone(&open_aborted)) {
                    Ok((mut sink, fmt)) => {
                        if open_aborted.load(std::sync::atomic::Ordering::Acquire) {
                            sink.stop();
                            return None;
                        }
                        Some(Ok((sink, fmt)))
                    }
                    Err(err) => Some(Err(err)),
                })
                .await;

                match opened {
                    Ok(Some(Ok((mut sink, fmt)))) => {
                        if playback_aborted.load(std::sync::atomic::Ordering::Acquire) {
                            let _ = tokio::task::spawn_blocking(move || sink.stop()).await;
                            return None;
                        }
                        Some(Ok((AudioPlaybackHandle::spawn(sink, inbound_rx, clear_watcher), fmt)))
                    }
                    Ok(Some(Err(err))) => Some(Err(err)),
                    Ok(None) | Err(_) => None,
                }
            })
        })
    } else {
        drop(inbound_audio);
        None
    };

    let (tx, rx) = mpsc::channel(1);
    drop(tx);
    SessionAudio {
        capture: None,
        capture_rx: rx,
        capture_open: false,
        pending_write: None,
        playback: None,
        pending_capture,
        pending_playback,
        startup_aborted,
    }
}

#[cfg(unix)]
struct StdinHandle {
    wake_tx: Option<std::os::fd::OwnedFd>,
    join: Option<JoinHandle<()>>,
}

#[cfg(windows)]
struct StdinHandle {
    stop: Arc<std::sync::atomic::AtomicBool>,
    wake_event: Arc<windows_stdin::WakeEvent>,
    join: Option<JoinHandle<()>>,
}

#[cfg(not(any(unix, windows)))]
struct StdinHandle {
    join: Option<JoinHandle<()>>,
}

#[cfg(unix)]
mod unix_stdin {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::thread;
    use std::time::Instant;

    use anyhow::Result;
    use tokio::sync::mpsc;

    use super::{MAX_STDIN_LINE_BYTES, StdinHandle, StdinLine};

    pub(super) fn create_wake_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
        let mut fds = [0 as libc::c_int; 2];
        // SAFETY: `fds` is a valid 2-element array for `pipe`.
        if unsafe { libc::pipe(fds.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `pipe` returned two valid open file descriptors owned by us.
        let read_fd = unsafe { OwnedFd::from_raw_fd(fds[0]) };
        let write_fd = unsafe { OwnedFd::from_raw_fd(fds[1]) };
        for fd in [read_fd.as_raw_fd(), write_fd.as_raw_fd()] {
            // SAFETY: setting FD_CLOEXEC and O_NONBLOCK on our own pipe fds.
            unsafe {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFD, flags | libc::FD_CLOEXEC);
                }
                let status = libc::fcntl(fd, libc::F_GETFL);
                if status >= 0 {
                    let _ = libc::fcntl(fd, libc::F_SETFL, status | libc::O_NONBLOCK);
                }
            }
        }
        Ok((read_fd, write_fd))
    }

    pub(super) fn spawn_fd_reader(
        input_fd: RawFd,
        owned_input: Option<OwnedFd>,
        stdin_tx: mpsc::Sender<StdinLine>,
    ) -> Result<StdinHandle> {
        let (wake_rx, wake_tx) = create_wake_pipe()?;
        let handle = thread::Builder::new().name("opendyv-stdin".into()).spawn(move || {
            let _keep_input = owned_input;
            let wake_fd = wake_rx.as_raw_fd();
            let mut pending: Vec<u8> = Vec::new();
            let mut discard_oversized = false;
            let mut buf = [0u8; 4096];

            loop {
                let mut pfds = [
                    libc::pollfd { fd: input_fd, events: libc::POLLIN, revents: 0 },
                    libc::pollfd { fd: wake_fd, events: libc::POLLIN, revents: 0 },
                ];
                // SAFETY: `pfds` is a valid array of 2 `pollfd` structs with open fds.
                let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
                if rc < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted {
                        continue;
                    }
                    break;
                }
                if pfds[1].revents != 0 {
                    break;
                }
                if (pfds[0].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR | libc::POLLNVAL)) == 0 {
                    continue;
                }
                // SAFETY: `buf` is a valid writable buffer of `buf.len()` bytes.
                let n = unsafe { libc::read(input_fd, buf.as_mut_ptr().cast(), buf.len()) };
                let read_at = Instant::now();
                if n < 0 {
                    let err = io::Error::last_os_error();
                    if err.kind() == io::ErrorKind::Interrupted || err.kind() == io::ErrorKind::WouldBlock {
                        continue;
                    }
                    break;
                }
                if n == 0 {
                    if !discard_oversized && !pending.is_empty() {
                        let line = decode_stdin_line(&pending);
                        let _ = stdin_tx.blocking_send(StdinLine { text: line, received_at: read_at });
                    }
                    break;
                }
                for &byte in &buf[..n as usize] {
                    if byte == b'\n' {
                        if discard_oversized {
                            discard_oversized = false;
                            pending.clear();
                        } else {
                            let line = decode_stdin_line(&pending);
                            pending.clear();
                            if stdin_tx.blocking_send(StdinLine { text: line, received_at: read_at }).is_err() {
                                return;
                            }
                        }
                    } else if !discard_oversized {
                        if pending.len() < MAX_STDIN_LINE_BYTES {
                            pending.push(byte);
                        } else {
                            discard_oversized = true;
                            pending.clear();
                        }
                    }
                }
            }
        })?;
        Ok(StdinHandle { wake_tx: Some(wake_tx), join: Some(handle) })
    }

    fn decode_stdin_line(bytes: &[u8]) -> String {
        let trimmed = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        String::from_utf8_lossy(trimmed).trim().to_string()
    }
}

#[cfg(any(windows, test))]
fn decode_utf16_chunk(pending_high_surrogate: &mut Option<u16>, units: &[u16]) -> String {
    let mut out = String::with_capacity(units.len());
    let mut i = 0;
    if let Some(high) = pending_high_surrogate.take() {
        if let Some(&first) = units.first()
            && (0xDC00..=0xDFFF).contains(&first)
        {
            let cp = 0x10000 + (u32::from(high - 0xD800) << 10) + u32::from(first - 0xDC00);
            out.push(char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER));
            i = 1;
        } else {
            out.push(char::REPLACEMENT_CHARACTER);
        }
    }
    while i < units.len() {
        let u = units[i];
        if (0xD800..=0xDBFF).contains(&u) {
            if i + 1 < units.len() {
                let next = units[i + 1];
                if (0xDC00..=0xDFFF).contains(&next) {
                    let cp = 0x10000 + (u32::from(u - 0xD800) << 10) + u32::from(next - 0xDC00);
                    out.push(char::from_u32(cp).unwrap_or(char::REPLACEMENT_CHARACTER));
                    i += 2;
                } else {
                    out.push(char::REPLACEMENT_CHARACTER);
                    i += 1;
                }
            } else {
                *pending_high_surrogate = Some(u);
                i += 1;
            }
        } else if (0xDC00..=0xDFFF).contains(&u) {
            out.push(char::REPLACEMENT_CHARACTER);
            i += 1;
        } else {
            out.push(char::from_u32(u32::from(u)).unwrap_or(char::REPLACEMENT_CHARACTER));
            i += 1;
        }
    }
    out
}

#[cfg(windows)]
mod windows_stdin {
    use std::ffi::c_void;
    use std::io;
    use std::os::windows::io::AsRawHandle;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant};

    use anyhow::Result;
    use tokio::sync::mpsc;

    use super::{MAX_STDIN_LINE_BYTES, StdinHandle, StdinLine, decode_utf16_chunk};

    const STD_INPUT_HANDLE: u32 = (-10i32) as u32;
    const FILE_TYPE_CHAR: u32 = 0x0002;
    const FILE_TYPE_PIPE: u32 = 0x0003;
    const WAIT_OBJECT_0: u32 = 0x0000_0000;
    const INFINITE: u32 = 0xFFFF_FFFF;

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn CancelSynchronousIo(h_thread: *mut c_void) -> i32;
        fn CloseHandle(h_object: *mut c_void) -> i32;
        fn CreateEventW(
            lp_event_attributes: *const c_void,
            b_manual_reset: i32,
            b_initial_state: i32,
            lp_name: *const u16,
        ) -> *mut c_void;
        fn SetEvent(h_event: *mut c_void) -> i32;
        fn GetStdHandle(n_std_handle: u32) -> *mut c_void;
        fn GetFileType(h_file: *mut c_void) -> u32;
        fn GetConsoleMode(h_console_handle: *mut c_void, lp_mode: *mut u32) -> i32;
        fn ReadConsoleW(
            h_console_input: *mut c_void,
            lp_buffer: *mut u16,
            n_number_of_chars_to_read: u32,
            lp_number_of_chars_read: *mut u32,
            p_input_control: *const c_void,
        ) -> i32;
        fn PeekNamedPipe(
            h_named_pipe: *mut c_void,
            lp_buffer: *mut c_void,
            n_buffer_size: u32,
            lp_bytes_read: *mut u32,
            lp_total_bytes_avail: *mut u32,
            lp_bytes_left_this_message: *mut u32,
        ) -> i32;
        fn ReadFile(
            h_file: *mut c_void,
            lp_buffer: *mut c_void,
            n_number_of_bytes_to_read: u32,
            lp_number_of_bytes_read: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        #[cfg(test)]
        fn WriteFile(
            h_file: *mut c_void,
            lp_buffer: *const c_void,
            n_number_of_bytes_to_write: u32,
            lp_number_of_bytes_written: *mut u32,
            lp_overlapped: *mut c_void,
        ) -> i32;
        #[cfg(test)]
        fn CreatePipe(
            h_read_pipe: *mut *mut c_void,
            h_write_pipe: *mut *mut c_void,
            lp_pipe_attributes: *const c_void,
            n_size: u32,
        ) -> i32;
        fn WaitForSingleObject(h_handle: *mut c_void, dw_milliseconds: u32) -> u32;
        fn WaitForMultipleObjects(
            n_count: u32,
            lp_handles: *const *mut c_void,
            b_wait_all: i32,
            dw_milliseconds: u32,
        ) -> u32;
    }

    pub(super) struct WakeEvent(*mut c_void);

    // SAFETY: Win32 Event HANDLEs are thread-safe kernel objects.
    unsafe impl Send for WakeEvent {}
    unsafe impl Sync for WakeEvent {}

    impl WakeEvent {
        fn new() -> io::Result<Self> {
            // SAFETY: creating an unnamed manual-reset Win32 Event.
            let raw = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            if raw.is_null() { Err(io::Error::last_os_error()) } else { Ok(Self(raw)) }
        }

        pub(super) fn signal(&self) {
            // SAFETY: `self.0` is a valid Event HANDLE owned by `self`.
            unsafe {
                let _ = SetEvent(self.0);
            }
        }

        fn raw(&self) -> *mut c_void {
            self.0
        }
    }

    impl Drop for WakeEvent {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: `self.0` is owned exclusively by this `WakeEvent`.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    pub(super) struct OwnedWinHandle(*mut c_void);

    // SAFETY: Win32 HANDLEs can be transferred across threads.
    unsafe impl Send for OwnedWinHandle {}

    impl OwnedWinHandle {
        pub(super) fn raw(&self) -> *mut c_void {
            self.0
        }
    }

    impl Drop for OwnedWinHandle {
        fn drop(&mut self) {
            if !self.0.is_null() && self.0 as isize != -1 {
                // SAFETY: `self.0` is exclusively owned by this wrapper.
                unsafe {
                    let _ = CloseHandle(self.0);
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn create_pipe() -> io::Result<(OwnedWinHandle, OwnedWinHandle)> {
        let mut read_h: *mut c_void = std::ptr::null_mut();
        let mut write_h: *mut c_void = std::ptr::null_mut();
        // SAFETY: creating an anonymous pipe with default security attributes.
        if unsafe { CreatePipe(&mut read_h, &mut write_h, std::ptr::null(), 0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((OwnedWinHandle(read_h), OwnedWinHandle(write_h)))
    }

    pub(super) fn spawn_stdio(stdin_tx: mpsc::Sender<StdinLine>) -> Result<StdinHandle> {
        // SAFETY: querying the process standard input handle.
        let stdin_raw = unsafe { GetStdHandle(STD_INPUT_HANDLE) };
        spawn_handle_reader(stdin_raw, None, stdin_tx)
    }

    pub(super) fn spawn_handle_reader(
        stdin_raw: *mut c_void,
        owned_handle: Option<OwnedWinHandle>,
        stdin_tx: mpsc::Sender<StdinLine>,
    ) -> Result<StdinHandle> {
        let stdin_addr = stdin_raw as usize;
        let stop = Arc::new(AtomicBool::new(false));
        let wake_event = Arc::new(WakeEvent::new()?);
        let stop_thread = Arc::clone(&stop);
        let wake_thread = Arc::clone(&wake_event);

        let handle = thread::Builder::new().name("opendyv-stdin".into()).spawn(move || {
            let _keep_handle = owned_handle;
            let stdin_raw = stdin_addr as *mut c_void;
            if stdin_raw.is_null() || stdin_raw as isize == -1 {
                return;
            }
            // SAFETY: querying file type of valid stdin handle.
            let file_type = unsafe { GetFileType(stdin_raw) };
            let mut console_mode: u32 = 0;
            // SAFETY: probing whether `stdin_raw` is a real console handle.
            let is_console =
                file_type == FILE_TYPE_CHAR && unsafe { GetConsoleMode(stdin_raw, &mut console_mode) } != 0;
            let mut pending: Vec<u8> = Vec::new();
            let mut discard_oversized = false;
            let mut pending_surrogate: Option<u16> = None;
            let mut buf = [0u8; 4096];
            let mut wbuf = [0u16; 2048];

            while !stop_thread.load(Ordering::Acquire) {
                match file_type {
                    FILE_TYPE_PIPE => {
                        let mut avail: u32 = 0;
                        // SAFETY: non-blocking peek on a valid pipe handle.
                        if unsafe {
                            PeekNamedPipe(
                                stdin_raw,
                                std::ptr::null_mut(),
                                0,
                                std::ptr::null_mut(),
                                &mut avail,
                                std::ptr::null_mut(),
                            )
                        } == 0
                        {
                            if !stop_thread.load(Ordering::Acquire) {
                                flush_pending_on_eof(Instant::now(), &mut pending, &mut discard_oversized, &stdin_tx);
                            }
                            break;
                        }
                        if avail == 0 {
                            // SAFETY: waiting on our wake event with a short poll slice for idle pipes.
                            let rc = unsafe { WaitForSingleObject(wake_thread.raw(), 20) };
                            if rc == WAIT_OBJECT_0 || stop_thread.load(Ordering::Acquire) {
                                break;
                            }
                            continue;
                        }
                        let to_read = (avail as usize).min(buf.len()) as u32;
                        let mut read_bytes: u32 = 0;
                        // SAFETY: `avail > 0` bytes are already ready in the pipe buffer.
                        if unsafe {
                            ReadFile(stdin_raw, buf.as_mut_ptr().cast(), to_read, &mut read_bytes, std::ptr::null_mut())
                        } == 0
                        {
                            if !stop_thread.load(Ordering::Acquire) {
                                flush_pending_on_eof(Instant::now(), &mut pending, &mut discard_oversized, &stdin_tx);
                            }
                            break;
                        }
                        let read_at = Instant::now();
                        if read_bytes == 0 {
                            flush_pending_on_eof(read_at, &mut pending, &mut discard_oversized, &stdin_tx);
                            break;
                        }
                        if !push_bytes(
                            &buf[..read_bytes as usize],
                            read_at,
                            &mut pending,
                            &mut discard_oversized,
                            &stdin_tx,
                        ) {
                            break;
                        }
                    }
                    FILE_TYPE_CHAR if is_console => {
                        let handles = [stdin_raw, wake_thread.raw()];
                        // SAFETY: waiting on stdin console handle and our manual-reset wake event.
                        let rc = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
                        if rc != WAIT_OBJECT_0 || stop_thread.load(Ordering::Acquire) {
                            break;
                        }
                        let mut chars_read: u32 = 0;
                        // SAFETY: `wbuf` is valid for `wbuf.len()` UTF-16 code units; `CancelSynchronousIo`
                        // interrupts if mid-line.
                        if unsafe {
                            ReadConsoleW(
                                stdin_raw,
                                wbuf.as_mut_ptr(),
                                wbuf.len() as u32,
                                &mut chars_read,
                                std::ptr::null(),
                            )
                        } == 0
                        {
                            if !stop_thread.load(Ordering::Acquire) {
                                if pending_surrogate.take().is_some() && !discard_oversized {
                                    let mut rep = [0u8; 4];
                                    let _ = push_bytes(
                                        char::REPLACEMENT_CHARACTER.encode_utf8(&mut rep).as_bytes(),
                                        Instant::now(),
                                        &mut pending,
                                        &mut discard_oversized,
                                        &stdin_tx,
                                    );
                                }
                                flush_pending_on_eof(Instant::now(), &mut pending, &mut discard_oversized, &stdin_tx);
                            }
                            break;
                        }
                        let read_at = Instant::now();
                        if chars_read == 0 {
                            if pending_surrogate.take().is_some() && !discard_oversized {
                                let mut rep = [0u8; 4];
                                let _ = push_bytes(
                                    char::REPLACEMENT_CHARACTER.encode_utf8(&mut rep).as_bytes(),
                                    read_at,
                                    &mut pending,
                                    &mut discard_oversized,
                                    &stdin_tx,
                                );
                            }
                            flush_pending_on_eof(read_at, &mut pending, &mut discard_oversized, &stdin_tx);
                            break;
                        }
                        let utf8 = decode_utf16_chunk(&mut pending_surrogate, &wbuf[..chars_read as usize]);
                        // A non-empty read containing only a leading high surrogate yields 0 UTF-8
                        // bytes; keep reading for the trailing low surrogate instead of treating it as EOF.
                        if !utf8.is_empty()
                            && !push_bytes(utf8.as_bytes(), read_at, &mut pending, &mut discard_oversized, &stdin_tx)
                        {
                            break;
                        }
                    }
                    _ => {
                        let mut read_bytes: u32 = 0;
                        // SAFETY: reading from redirected file / non-pipe stdin handle.
                        if unsafe {
                            ReadFile(
                                stdin_raw,
                                buf.as_mut_ptr().cast(),
                                buf.len() as u32,
                                &mut read_bytes,
                                std::ptr::null_mut(),
                            )
                        } == 0
                        {
                            if !stop_thread.load(Ordering::Acquire) {
                                flush_pending_on_eof(Instant::now(), &mut pending, &mut discard_oversized, &stdin_tx);
                            }
                            break;
                        }
                        let read_at = Instant::now();
                        if read_bytes == 0 {
                            flush_pending_on_eof(read_at, &mut pending, &mut discard_oversized, &stdin_tx);
                            break;
                        }
                        if !push_bytes(
                            &buf[..read_bytes as usize],
                            read_at,
                            &mut pending,
                            &mut discard_oversized,
                            &stdin_tx,
                        ) {
                            break;
                        }
                    }
                }
            }
        })?;
        Ok(StdinHandle { stop, wake_event, join: Some(handle) })
    }

    fn flush_pending_on_eof(
        read_at: Instant,
        pending: &mut Vec<u8>,
        discard_oversized: &mut bool,
        stdin_tx: &mpsc::Sender<StdinLine>,
    ) {
        if !*discard_oversized && !pending.is_empty() {
            let line = decode_line(pending);
            pending.clear();
            let _ = stdin_tx.blocking_send(StdinLine { text: line, received_at: read_at });
        }
    }

    fn push_bytes(
        slice: &[u8],
        read_at: Instant,
        pending: &mut Vec<u8>,
        discard_oversized: &mut bool,
        stdin_tx: &mpsc::Sender<StdinLine>,
    ) -> bool {
        for &byte in slice {
            if byte == b'\n' {
                if *discard_oversized {
                    *discard_oversized = false;
                    pending.clear();
                } else {
                    let line = decode_line(pending);
                    pending.clear();
                    if stdin_tx.blocking_send(StdinLine { text: line, received_at: read_at }).is_err() {
                        return false;
                    }
                }
            } else if !*discard_oversized {
                if pending.len() < MAX_STDIN_LINE_BYTES {
                    pending.push(byte);
                } else {
                    *discard_oversized = true;
                    pending.clear();
                }
            }
        }
        true
    }

    #[cfg(test)]
    pub(super) fn write_all_handle(handle: &OwnedWinHandle, bytes: &[u8]) -> io::Result<()> {
        let mut offset = 0;
        while offset < bytes.len() {
            let mut written: u32 = 0;
            let chunk = &bytes[offset..];
            // SAFETY: writing to our own valid pipe write handle.
            if unsafe {
                WriteFile(handle.raw(), chunk.as_ptr().cast(), chunk.len() as u32, &mut written, std::ptr::null_mut())
            } == 0
            {
                return Err(io::Error::last_os_error());
            }
            offset += written as usize;
        }
        Ok(())
    }

    pub(super) fn cancel_and_join(stop: &AtomicBool, wake_event: &WakeEvent, handle: JoinHandle<()>) {
        stop.store(true, Ordering::Release);
        wake_event.signal();
        let raw = handle.as_raw_handle();
        // Keep issuing `CancelSynchronousIo` while the thread has not finished (e.g. mid-line
        // console `ReadFile`), so scheduling delays before entering `ReadFile` cannot wedge `join()`.
        while !handle.is_finished() {
            // SAFETY: `raw` is a live OS thread handle owned by `handle`.
            unsafe {
                let _ = CancelSynchronousIo(raw);
            }
            thread::sleep(Duration::from_millis(5));
        }
        let _ = handle.join();
    }

    fn decode_line(bytes: &[u8]) -> String {
        let trimmed = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        String::from_utf8_lossy(trimmed).trim().to_string()
    }
}

impl StdinHandle {
    #[cfg(unix)]
    fn spawn_stdio(stdin_tx: mpsc::Sender<StdinLine>) -> Result<Self> {
        use std::os::fd::AsRawFd;
        unix_stdin::spawn_fd_reader(std::io::stdin().as_raw_fd(), None, stdin_tx)
    }

    #[cfg(windows)]
    fn spawn_stdio(stdin_tx: mpsc::Sender<StdinLine>) -> Result<Self> {
        windows_stdin::spawn_stdio(stdin_tx)
    }

    #[cfg(not(any(unix, windows)))]
    fn spawn_stdio(stdin_tx: mpsc::Sender<StdinLine>) -> Result<Self> {
        use std::io::BufRead;
        let handle = thread::Builder::new().name("opendyv-stdin".into()).spawn(move || {
            let stdin = std::io::stdin();
            for line in stdin.lock().lines() {
                let Ok(line) = line else {
                    break;
                };
                if stdin_tx.blocking_send(StdinLine::now(line.trim())).is_err() {
                    break;
                }
            }
        })?;
        Ok(Self { join: Some(handle) })
    }

    #[cfg(unix)]
    fn signal_stop(&mut self) {
        use std::os::fd::AsRawFd;
        if let Some(wake_tx) = self.wake_tx.take() {
            let byte = [1u8; 1];
            // SAFETY: writing one byte to our own non-blocking wake pipe.
            let _ = unsafe { libc::write(wake_tx.as_raw_fd(), byte.as_ptr().cast(), 1) };
            drop(wake_tx);
        }
    }

    #[cfg(windows)]
    fn signal_stop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        self.wake_event.signal();
    }

    #[cfg(not(any(unix, windows)))]
    fn signal_stop(&mut self) {}

    async fn stop_and_join(mut self) {
        self.signal_stop();
        #[cfg(unix)]
        if let Some(handle) = self.join.take() {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = handle.join();
            })
            .await;
        }
        #[cfg(windows)]
        if let Some(handle) = self.join.take() {
            let stop = Arc::clone(&self.stop);
            let wake_event = Arc::clone(&self.wake_event);
            let _ = tokio::task::spawn_blocking(move || {
                windows_stdin::cancel_and_join(&stop, &wake_event, handle);
            })
            .await;
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = self.join.take();
        }
    }
}

impl Drop for StdinHandle {
    fn drop(&mut self) {
        self.signal_stop();
        #[cfg(unix)]
        if let Some(handle) = self.join.take() {
            join_thread_on_drop(handle);
        }
        #[cfg(windows)]
        if let Some(handle) = self.join.take() {
            let stop = Arc::clone(&self.stop);
            let wake_event = Arc::clone(&self.wake_event);
            match tokio::runtime::Handle::try_current() {
                Ok(rt) if rt.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
                    tokio::task::block_in_place(|| windows_stdin::cancel_and_join(&stop, &wake_event, handle));
                }
                Ok(_) => drop(handle),
                Err(_) => windows_stdin::cancel_and_join(&stop, &wake_event, handle),
            }
        }
    }
}

fn now_ntp_ms() -> u64 {
    let unix_ms = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis() as u64;
    unix_ms.saturating_add(NTP_UNIX_EPOCH_OFFSET_MS)
}

fn command_kind_label(kind: &CommandKind) -> &'static str {
    match kind {
        CommandKind::Move => "move",
        CommandKind::Click => "click",
        CommandKind::Drag => "drag",
        CommandKind::Scroll => "scroll",
        CommandKind::Press => "press",
        CommandKind::Hold => "hold",
        CommandKind::Hotkey => "hotkey",
        CommandKind::Text => "text",
        CommandKind::Sleep => "sleep",
        CommandKind::Wait => "wait",
        CommandKind::Stop => "stop",
        CommandKind::Hangup => "hangup",
        CommandKind::Release => "release",
        CommandKind::Inspect => "inspect",
        CommandKind::Box => "box",
        CommandKind::Fill => "fill",
        CommandKind::Rect => "rect",
        CommandKind::Line => "line",
        CommandKind::Platter => "platter",
        CommandKind::Circle => "circle",
        CommandKind::Arc => "arc",
        CommandKind::Polyline => "polyline",
        CommandKind::Label => "label",
        CommandKind::Canvas => "canvas",
        CommandKind::Ink => "ink",
        CommandKind::Angle => "angle",
        CommandKind::Confirm => "confirm",
        CommandKind::CancelConfirmation => "confirm.cancel",
        CommandKind::CanvasList => "canvas.list",
        CommandKind::ClearAnnotations => "annotations.clear",
        CommandKind::TaskActivate => "task.activate",
        CommandKind::TaskDismiss => "task.dismiss",
        CommandKind::TaskFinish => "task.finish",
        CommandKind::Other(_) => "other",
    }
}

fn allowlisted_command_type(raw: Option<&str>) -> &'static str {
    match raw {
        None => "none",
        Some("move") => "move",
        Some("click") => "click",
        Some("drag") => "drag",
        Some("scroll") => "scroll",
        Some("press") => "press",
        Some("hold") => "hold",
        Some("hotkey") => "hotkey",
        Some("text") => "text",
        Some("sleep") => "sleep",
        Some("wait") => "wait",
        Some("stop") => "stop",
        Some("hangup") => "hangup",
        Some("release") => "release",
        Some("inspect") => "inspect",
        Some("confirm") => "confirm",
        Some("confirm.cancel") => "confirm.cancel",
        Some("box") => "box",
        Some("fill") => "fill",
        Some("rect") => "rect",
        Some("line") => "line",
        Some("platter") => "platter",
        Some("circle") => "circle",
        Some("arc") => "arc",
        Some("polyline") => "polyline",
        Some("label") => "label",
        Some("canvas") => "canvas",
        Some("canvas.list") => "canvas.list",
        Some("ink") => "ink",
        Some("angle") => "angle",
        Some("annotations.clear") => "annotations.clear",
        Some("task.activate") => "task.activate",
        Some("task.dismiss") => "task.dismiss",
        Some("task.finish") => "task.finish",
        Some(_) => "other",
    }
}

fn allowlisted_stream_field(raw: Option<&str>) -> &'static str {
    match raw {
        None => "none",
        Some("text") => "text",
        Some("title") => "title",
        Some("key") => "key",
        Some("name") => "name",
        Some("button") => "button",
        Some("action") => "action",
        Some("x") => "x",
        Some("y") => "y",
        Some("dx") => "dx",
        Some("dy") => "dy",
        Some("ms") => "ms",
        Some("points") => "points",
        Some(_) => "other",
    }
}

fn build_command_timing(
    command_id: &str,
    input_video_capture_ntp_ms: Option<u64>,
    ready_ntp_ms: u64,
    ready_at: Instant,
    start_at: Instant,
    execution_ms: u64,
) -> CommandTiming {
    CommandTiming {
        command_id: command_id.to_string(),
        input_video_capture_ntp_ms,
        capture_to_ready_ms: input_video_capture_ntp_ms.map(|capture| ready_ntp_ms.saturating_sub(capture)),
        ready_to_start_ms: start_at.saturating_duration_since(ready_at).as_millis() as u64,
        execution_ms,
    }
}

fn log_startup_timing(timing: &StartupTiming) {
    info!(
        target: "opendyv_app::telemetry",
        event = "startup_timing",
        offer_to_data_channel_open_ms = timing.offer_to_data_channel_open_ms,
        data_channel_open_to_session_created_ms = timing.data_channel_open_to_session_created_ms,
        "Recorded session startup timing"
    );
}

fn log_command_timing(command_seq: u64, kind: &CommandKind, ok: bool, timing: &CommandTiming) {
    info!(
        target: "opendyv_app::telemetry",
        event = "command_timing",
        command_seq,
        command_kind = command_kind_label(kind),
        ok,
        input_video_capture_ntp_ms = timing.input_video_capture_ntp_ms,
        capture_to_ready_ms = timing.capture_to_ready_ms,
        ready_to_start_ms = timing.ready_to_start_ms,
        execution_ms = timing.execution_ms,
        "Recorded command timing"
    );
}

fn truncate_utf8(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    const SUFFIX: &str = "...[truncated]";
    if max_bytes <= SUFFIX.len() {
        return String::new();
    }
    let mut end = max_bytes - SUFFIX.len();
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + SUFFIX.len());
    out.push_str(&s[..end]);
    out.push_str(SUFFIX);
    out
}

fn fits_wire_limit(event: &ClientEvent) -> bool {
    event.to_wire_bytes().is_ok()
}

fn fit_single_result(batch_seq: Option<u64>, mut res: CommandExecutionResult) -> Option<CommandExecutionResult> {
    if fits_wire_limit(&ClientEvent::ComputerCommandResults { batch_seq, results: vec![res.clone()] }) {
        return Some(res);
    }
    res.timing = None;
    if fits_wire_limit(&ClientEvent::ComputerCommandResults { batch_seq, results: vec![res.clone()] }) {
        return Some(res);
    }
    if let Some(output) = res.output.as_deref() {
        res.output = Some(truncate_utf8(output, 1024));
    }
    if let Some(err) = res.error.as_deref() {
        res.error = Some(truncate_utf8(err, 1024));
    }
    if fits_wire_limit(&ClientEvent::ComputerCommandResults { batch_seq, results: vec![res.clone()] }) {
        return Some(res);
    }
    // Try status-only acknowledgement (preserving `ok` without optional output/error) before NACKing.
    res.output = None;
    res.error = None;
    fits_wire_limit(&ClientEvent::ComputerCommandResults { batch_seq, results: vec![res.clone()] }).then_some(res)
}

fn partition_command_results(
    batch_seq: Option<u64>,
    mut results: Vec<CommandExecutionResult>,
) -> Vec<Vec<CommandExecutionResult>> {
    if results.is_empty() {
        return Vec::new();
    }
    if fits_wire_limit(&ClientEvent::ComputerCommandResults { batch_seq, results: results.clone() }) {
        return vec![results];
    }
    // Strip optional per-command timings first so the whole batch can stay in one wire frame.
    for res in &mut results {
        res.timing = None;
    }
    if fits_wire_limit(&ClientEvent::ComputerCommandResults { batch_seq, results: results.clone() }) {
        return vec![results];
    }
    // Otherwise pack into bounded chunks that each fit within MAX_EVENT_BYTES.
    let mut chunks = Vec::new();
    let mut current: Vec<CommandExecutionResult> = Vec::new();
    for res in results {
        let Some(fitted) = fit_single_result(batch_seq, res) else {
            continue;
        };
        current.push(fitted);
        if !fits_wire_limit(&ClientEvent::ComputerCommandResults { batch_seq, results: current.clone() }) {
            let last = current.pop().expect("just pushed");
            if !current.is_empty() {
                chunks.push(std::mem::take(&mut current));
            }
            current.push(last);
        }
    }
    if !current.is_empty() {
        chunks.push(current);
    }
    chunks
}

async fn send_command_results_fitted<S: SessionTransport>(
    session: &S,
    batch_seq: Option<u64>,
    results: Vec<CommandExecutionResult>,
) {
    if results.is_empty() {
        return;
    }
    let chunks = partition_command_results(batch_seq, results);
    if chunks.is_empty() {
        warn!(batch_seq = ?batch_seq, "Command results could not fit within 64 KiB wire limit; sending nack");
        if let Err(err) = session.send_nack(batch_seq, "command results exceed wire limit".into()).await {
            warn!("Failed to send computer.input.nack for oversized results: {err}");
        }
        return;
    }
    for chunk in chunks {
        if let Err(err) = session.send_command_results(batch_seq, chunk).await {
            warn!("Failed to send command results: {err}");
            break;
        }
    }
}

fn partition_telemetry_records(records: Vec<TelemetryRecord>) -> Vec<TelemetryReport> {
    let mut reports = Vec::new();
    let mut current: Vec<TelemetryRecord> = Vec::new();
    for record in records {
        let single = ClientEvent::TelemetryReport(TelemetryReport {
            event_id: Uuid::new_v4().to_string(),
            records: vec![record.clone()],
        });
        if single.to_wire_bytes().is_err() {
            warn!(record_kind = %record.kind, "Skipping oversized telemetry record exceeding {MAX_EVENT_BYTES} bytes");
            continue;
        }
        current.push(record);
        let candidate = ClientEvent::TelemetryReport(TelemetryReport {
            event_id: Uuid::new_v4().to_string(),
            records: current.clone(),
        });
        if candidate.to_wire_bytes().is_err() {
            let last = current.pop().expect("just pushed");
            if !current.is_empty() {
                reports.push(TelemetryReport {
                    event_id: Uuid::new_v4().to_string(),
                    records: std::mem::take(&mut current),
                });
            }
            current.push(last);
        }
    }
    if !current.is_empty() {
        reports.push(TelemetryReport { event_id: Uuid::new_v4().to_string(), records: current });
    }
    reports
}

async fn send_telemetry_report<S: SessionTransport>(session: &S, records: Vec<TelemetryRecord>) {
    for report in partition_telemetry_records(records) {
        if let Err(err) = session.send_event(&ClientEvent::TelemetryReport(report)).await {
            warn!("Failed to send telemetry.report: {err}");
            break;
        }
    }
}

fn startup_timing_record(timing: &StartupTiming) -> Option<TelemetryRecord> {
    serde_json::to_value(timing).ok().map(|data| TelemetryRecord {
        kind: "startup_timing".into(),
        observed_at_ntp_ms: now_ntp_ms(),
        data,
    })
}

fn command_timing_record(command_seq: u64, timing: &CommandTiming) -> Option<TelemetryRecord> {
    // Use local correlation ID so server-controlled command IDs never leak into telemetry reports.
    let sanitized = CommandTiming { command_id: format!("cmd-{command_seq}"), ..timing.clone() };
    serde_json::to_value(&sanitized).ok().map(|data| TelemetryRecord {
        kind: "command_timing".into(),
        observed_at_ntp_ms: now_ntp_ms(),
        data,
    })
}

fn server_event_kind(ev: &ServerEvent) -> &'static str {
    match ev {
        ServerEvent::SessionCreated { .. } => "session.created",
        ServerEvent::InputAccepted { .. } => "input.accepted",
        ServerEvent::ComputerCommands { .. } => "computer.commands",
        ServerEvent::ComputerLabelUpdated { .. } => "computer.label.updated",
        ServerEvent::ComputerSafetyStarted { .. } => "computer.safety.started",
        ServerEvent::ComputerSafetyFinished { .. } => "computer.safety.finished",
        ServerEvent::ComputerInspectStarted { .. } => "computer.inspect.started",
        ServerEvent::ToolCall { .. } => "tool.call",
        ServerEvent::TelemetryFrame(_) => "telemetry.frame",
        ServerEvent::MemoryUpdate { .. } => "memory.update",
        ServerEvent::MemoryUpdateChunk { .. } => "memory.update.chunk",
        ServerEvent::MemoryHistoryRequest(_) => "memory.history.request",
        ServerEvent::MemoryAttachmentRequest(_) => "memory.attachment.request",
        ServerEvent::MemoryAttachmentChunk(_) => "memory.attachment.chunk",
        ServerEvent::MemoryAttachmentUnavailable(_) => "memory.attachment.unavailable",
        ServerEvent::AudioClear {} => "audio_clear",
        ServerEvent::Error { .. } => "error",
        ServerEvent::SessionClosed { .. } => "session.closed",
        ServerEvent::Unknown => "unknown",
    }
}

#[derive(Default)]
struct BatchSeqTracker {
    last_seq: Option<u64>,
}

impl BatchSeqTracker {
    fn check_and_advance(&mut self, batch_seq: Option<u64>) -> std::result::Result<(), String> {
        match (self.last_seq, batch_seq) {
            (Some(last), Some(seq)) if seq == last => Err(format!("duplicate batch_seq {seq} (last={last})")),
            (Some(last), Some(seq)) if seq < last => Err(format!("stale batch_seq {seq} (last={last})")),
            (Some(last), None) => Err(format!("missing batch_seq after sequenced batch {last}")),
            (_, Some(seq)) => {
                self.last_seq = Some(seq);
                Ok(())
            }
            (None, None) => Ok(()),
        }
    }
}

#[derive(Debug, Clone)]
struct StreamedCommandState {
    stream_seq: u64,
    input_video_capture_ntp_ms: Option<u64>,
    preview_bytes: usize,
    delta_chunks: usize,
}

#[derive(Default)]
struct CommandStreamTracker {
    next_stream_seq: u64,
    active: HashMap<String, StreamedCommandState>,
    active_order: VecDeque<String>,
    cancelled: HashSet<String>,
    capacity_exceeded: bool,
}

impl CommandStreamTracker {
    fn is_cancelled(&self, id: &str) -> bool {
        !id.is_empty() && self.cancelled.contains(id)
    }

    fn capacity_exceeded(&self) -> bool {
        self.capacity_exceeded
    }

    fn next_seq(&mut self) -> u64 {
        self.next_stream_seq = self.next_stream_seq.saturating_add(1);
        self.next_stream_seq
    }

    /// Records a cancellation without evicting older cancellations. If the bounded
    /// capacity is exceeded, fails closed by setting `capacity_exceeded = true`.
    fn record_cancelled(&mut self, id: &str) -> bool {
        if id.is_empty() {
            warn!("Received Cancelled command update with empty id");
            return true;
        }
        if self.active.remove(id).is_some() {
            self.active_order.retain(|existing| existing != id);
        }
        if self.cancelled.contains(id) {
            return true;
        }
        if self.cancelled.len() >= MAX_CANCELLED_COMMANDS {
            self.capacity_exceeded = true;
            warn!(
                max_cancelled = MAX_CANCELLED_COMMANDS,
                "Cancelled command tracker capacity exceeded; failing closed"
            );
            return false;
        }
        self.cancelled.insert(id.to_string());
        true
    }

    fn ensure_active_entry(&mut self, id: &str) -> &mut StreamedCommandState {
        if !self.active.contains_key(id) {
            let stream_seq = self.next_seq();
            self.active_order.push_back(id.to_string());
            self.active.insert(
                id.to_string(),
                StreamedCommandState {
                    stream_seq,
                    input_video_capture_ntp_ms: None,
                    preview_bytes: 0,
                    delta_chunks: 0,
                },
            );
            while self.active.len() > MAX_TRACKED_COMMANDS {
                if let Some(evicted) = self.active_order.pop_front() {
                    self.active.remove(&evicted);
                } else {
                    break;
                }
            }
        }
        self.active.get_mut(id).expect("entry inserted above")
    }

    fn apply_non_ready(&mut self, update: &CommandUpdate) -> Option<String> {
        match update.op {
            CommandUpdateOp::Begin => {
                if update.id.is_empty() {
                    warn!("Received Begin command update with empty id");
                    return None;
                }
                if self.is_cancelled(&update.id) {
                    debug!(op = "begin", "Ignoring Begin for already-cancelled command");
                    return None;
                }
                let entry = self.ensure_active_entry(&update.id);
                if update.input_video_capture_ntp_ms.is_some() {
                    entry.input_video_capture_ntp_ms = update.input_video_capture_ntp_ms;
                }
                if let Some(preview) = &update.preview {
                    entry.preview_bytes = preview.len().min(MAX_PREVIEW_BYTES);
                }
                debug!(
                    stream_seq = entry.stream_seq,
                    op = "begin",
                    command_type = allowlisted_command_type(update.command_type.as_deref()),
                    has_capture_ntp_ms = entry.input_video_capture_ntp_ms.is_some(),
                    preview_bytes = entry.preview_bytes,
                    "Tracked streamed command begin"
                );
                None
            }
            CommandUpdateOp::Delta => {
                if update.id.is_empty() {
                    warn!("Received Delta command update with empty id");
                    return None;
                }
                if self.is_cancelled(&update.id) {
                    debug!(op = "delta", "Ignoring Delta for already-cancelled command");
                    return None;
                }
                let entry = self.ensure_active_entry(&update.id);
                if update.input_video_capture_ntp_ms.is_some() {
                    entry.input_video_capture_ntp_ms = update.input_video_capture_ntp_ms;
                }
                let delta_bytes = update.append.as_ref().map_or(0, String::len);
                entry.preview_bytes = entry.preview_bytes.saturating_add(delta_bytes).min(MAX_PREVIEW_BYTES);
                entry.delta_chunks = entry.delta_chunks.saturating_add(1);
                debug!(
                    stream_seq = entry.stream_seq,
                    op = "delta",
                    field = allowlisted_stream_field(update.field.as_deref()),
                    delta_bytes,
                    delta_chunks = entry.delta_chunks,
                    "Tracked streamed command delta"
                );
                None
            }
            CommandUpdateOp::Cancelled => {
                let seq = self.active.get(&update.id).map(|e| e.stream_seq).unwrap_or_else(|| self.next_seq());
                self.record_cancelled(&update.id);
                info!(stream_seq = seq, op = "cancelled", "Marked streamed command cancelled");
                (!update.id.is_empty()).then(|| update.id.clone())
            }
            CommandUpdateOp::Ready => None,
        }
    }

    fn take_ready_capture_ntp_ms(&mut self, id: &str, update_capture_ntp_ms: Option<u64>) -> Option<Option<u64>> {
        if self.is_cancelled(id) {
            return None;
        }
        let tracked = if id.is_empty() {
            None
        } else {
            let entry = self.active.remove(id);
            if entry.is_some() {
                self.active_order.retain(|existing| existing != id);
            }
            entry
        };
        Some(update_capture_ntp_ms.or_else(|| tracked.and_then(|s| s.input_video_capture_ntp_ms)))
    }
}

struct ReadyUpdate {
    update: CommandUpdate,
    /// True if this was a `Confirm` whose cancellation arrived before execution;
    /// preserved so it still acts as a failed confirmation gate suppressing later input.
    cancelled_confirm: bool,
}

struct ReadyBatch {
    batch_seq: Option<u64>,
    received_at: Instant,
    received_ntp_ms: u64,
    updates: Vec<ReadyUpdate>,
    /// True if a prior confirmation failure or safety denial invalidated non-control commands
    /// that were already queued in this deferred batch.
    suppressed: bool,
}

impl ReadyBatch {
    fn estimated_bytes(&self) -> usize {
        self.updates.iter().map(|u| serde_json::to_vec(&u.update).map(|v| v.len()).unwrap_or(0)).sum()
    }

    fn first_terminal_index(&self, tracker: &CommandStreamTracker) -> Option<usize> {
        self.updates.iter().position(|u| {
            !u.cancelled_confirm
                && !tracker.is_cancelled(&u.update.id)
                && u.update.command.as_ref().is_some_and(|c| matches!(c.kind, CommandKind::Stop | CommandKind::Hangup))
        })
    }

    fn has_cancel_confirmation(&self, tracker: &CommandStreamTracker) -> bool {
        self.updates.iter().any(|u| {
            !u.cancelled_confirm
                && !tracker.is_cancelled(&u.update.id)
                && u.update.command.as_ref().is_some_and(|c| c.kind == CommandKind::CancelConfirmation)
        })
    }

    fn apply_cancellation(&mut self, cancelled_id: &str) {
        if cancelled_id.is_empty() {
            return;
        }
        self.updates.retain_mut(|item| {
            if item.update.id != cancelled_id {
                return true;
            }
            if item.update.command.as_ref().is_some_and(|c| c.kind == CommandKind::Confirm) {
                item.cancelled_confirm = true;
                true
            } else {
                false
            }
        });
    }
}

enum IngestedBatch {
    Rejected,
    CapacityExceeded,
    StreamingOnly { cancelled_ids: Vec<String> },
    Ready { batch: ReadyBatch, cancelled_ids: Vec<String> },
}

async fn ingest_command_batch<S: SessionTransport>(
    session: &S,
    batch_seq_tracker: &mut BatchSeqTracker,
    stream_tracker: &mut CommandStreamTracker,
    pending_events: &mut PendingEvents,
    batch_seq: Option<u64>,
    updates: Vec<CommandUpdate>,
) -> IngestedBatch {
    let received_at = Instant::now();
    let received_ntp_ms = now_ntp_ms();

    if let Err(reason) = batch_seq_tracker.check_and_advance(batch_seq) {
        warn!(
            batch_seq = ?batch_seq,
            last_batch_seq = ?batch_seq_tracker.last_seq,
            reason = %reason,
            "Rejecting out-of-order or conflicting command batch"
        );
        if let Err(err) = session.send_nack(batch_seq, reason).await {
            warn!("Failed to send computer.input.nack: {err}");
        }
        return IngestedBatch::Rejected;
    }

    let mut cancelled_ids = Vec::new();
    let mut ready_updates = Vec::new();

    // Apply Begin/Delta/Cancelled first so Cancelled in the same batch takes effect
    // even if listed after a Ready update for the same command id.
    for u in updates {
        if u.op == CommandUpdateOp::Ready {
            if u.command.is_none() {
                warn!("Ignoring Ready command update without command body");
                continue;
            }
            ready_updates.push(u);
        } else if let Some(cancelled_id) = stream_tracker.apply_non_ready(&u) {
            pending_events.apply_cancellation(&cancelled_id);
            cancelled_ids.push(cancelled_id);
        }
    }

    if stream_tracker.capacity_exceeded() {
        let _ = session.send_nack(batch_seq, "cancellation tracker capacity exceeded".into()).await;
        return IngestedBatch::CapacityExceeded;
    }

    let mut prepared = Vec::new();
    for u in ready_updates {
        if stream_tracker.is_cancelled(&u.id) {
            if u.command.as_ref().is_some_and(|c| c.kind == CommandKind::Confirm) {
                info!("Preserving cancelled Confirm update as a failed confirmation gate");
                prepared.push(ReadyUpdate { update: u, cancelled_confirm: true });
            } else {
                info!("Dropping Ready command cancelled in stream");
            }
        } else {
            prepared.push(ReadyUpdate { update: u, cancelled_confirm: false });
        }
    }

    if prepared.is_empty() {
        IngestedBatch::StreamingOnly { cancelled_ids }
    } else {
        IngestedBatch::Ready {
            batch: ReadyBatch { batch_seq, received_at, received_ntp_ms, updates: prepared, suppressed: false },
            cancelled_ids,
        }
    }
}

enum QueuedEvent {
    ReadyBatch(ReadyBatch),
    Other(ServerEvent),
}

struct PendingEvents {
    queue: VecDeque<(QueuedEvent, usize)>,
    bytes: usize,
}

impl PendingEvents {
    fn new() -> Self {
        Self { queue: VecDeque::new(), bytes: 0 }
    }

    fn push_event(&mut self, ev: ServerEvent) -> bool {
        let size = serde_json::to_vec(&ev).map(|v| v.len()).unwrap_or(0);
        self.push_sized(QueuedEvent::Other(ev), size)
    }

    fn push_ready_batch(&mut self, batch: ReadyBatch) -> bool {
        let size = batch.estimated_bytes();
        self.push_sized(QueuedEvent::ReadyBatch(batch), size)
    }

    fn push_sized(&mut self, item: QueuedEvent, size: usize) -> bool {
        if self.queue.len() >= MAX_PENDING_EVENTS || self.bytes.saturating_add(size) > MAX_PENDING_EVENT_BYTES {
            warn!(
                "Dropping deferred non-terminal event while busy (queued={}, bytes={})",
                self.queue.len(),
                self.bytes
            );
            return false;
        }
        self.bytes = self.bytes.saturating_add(size);
        self.queue.push_back((item, size));
        true
    }

    fn pop_front(&mut self) -> Option<QueuedEvent> {
        let (ev, size) = self.queue.pop_front()?;
        self.bytes = self.bytes.saturating_sub(size);
        Some(ev)
    }

    fn apply_cancellation(&mut self, cancelled_id: &str) {
        for (ev, _) in &mut self.queue {
            if let QueuedEvent::ReadyBatch(batch) = ev {
                batch.apply_cancellation(cancelled_id);
            }
        }
    }

    fn suppress_queued_commands(&mut self) {
        for (ev, _) in &mut self.queue {
            if let QueuedEvent::ReadyBatch(batch) = ev {
                batch.suppressed = true;
            }
        }
    }

    fn has_terminal_session_event(&self) -> bool {
        self.queue.iter().any(|(ev, _)| {
            matches!(ev, QueuedEvent::Other(ServerEvent::SessionClosed { .. } | ServerEvent::Error { .. }))
        })
    }

    fn has_safety_denial(&self) -> bool {
        self.queue.iter().any(|(ev, _)| {
            matches!(
                ev,
                QueuedEvent::Other(ServerEvent::ComputerSafetyFinished { outcome, .. })
                    if *outcome != SafetyOutcome::Allowed
            )
        })
    }

    fn has_control_cancelling_confirm(&self, tracker: &CommandStreamTracker) -> bool {
        self.queue.iter().any(|(ev, _)| match ev {
            QueuedEvent::ReadyBatch(batch) => {
                batch.has_cancel_confirmation(tracker) || batch.first_terminal_index(tracker).is_some()
            }
            QueuedEvent::Other(ServerEvent::ComputerSafetyFinished { outcome, .. }) => {
                *outcome != SafetyOutcome::Allowed
            }
            QueuedEvent::Other(_) => false,
        })
    }
}

enum ConfirmDecision {
    Approved,
    Denied { reason: &'static str },
    Cancelled { safety_blocked: bool },
    ExitSession { terminal_batch: Option<ReadyBatch>, fatal_error: Option<anyhow::Error> },
}

fn bypasses_batch_suppression(kind: &CommandKind) -> bool {
    matches!(kind, CommandKind::Stop | CommandKind::Hangup | CommandKind::CancelConfirmation | CommandKind::Release)
}

enum DrainOutcome {
    Continue { safety_blocked: bool },
    Exit { terminal_batch: Option<ReadyBatch>, fatal_error: Option<anyhow::Error> },
}

const MAX_DRAIN_EVENTS: usize = MAX_PENDING_EVENTS * 8;

/// Non-blockingly drains any inbound transport events that are already ready in `session`'s
/// queue so safety outcomes, cancellations, terminal closures, and simultaneously ready
/// continuation batches are observed before dispatching the next command or finalizing a
/// confirmation decision. Fails closed if the receive queue does not drain within budget.
async fn drain_ready_transport_events<S: SessionTransport>(
    session: &mut S,
    config: &EventLoopConfig,
    audio: &mut SessionAudio,
    batch_seq_tracker: &mut BatchSeqTracker,
    stream_tracker: &mut CommandStreamTracker,
    pending_events: &mut PendingEvents,
) -> DrainOutcome {
    let mut safety_blocked = false;
    let mut drained_empty = false;
    for _ in 0..MAX_DRAIN_EVENTS {
        let maybe_ev = tokio::select! {
            biased;
            ev = config.next_event(session) => Some(ev),
            _ = std::future::ready(()) => None,
        };
        let Some(ev) = maybe_ev else {
            drained_empty = true;
            break;
        };
        match ev {
            None => {
                println!("Session stream closed.");
                audio.signal_stop();
                return DrainOutcome::Exit { terminal_batch: None, fatal_error: None };
            }
            Some(ServerEvent::SessionClosed { reason, message }) => {
                println!("[closed {:?}] {:?}", reason, config.redactor.redact_opt(message.as_deref()));
                audio.signal_stop();
                return DrainOutcome::Exit { terminal_batch: None, fatal_error: None };
            }
            Some(ServerEvent::Error { code, message }) => {
                let err = format_server_error(code.as_deref(), message.as_deref(), &config.redactor);
                eprintln!(
                    "[error {:?}] {:?}",
                    config.redactor.redact_opt(code.as_deref()),
                    config.redactor.redact_opt(message.as_deref())
                );
                warn!(event = "server_error", "Received fatal server error; tearing down session");
                audio.signal_stop();
                return DrainOutcome::Exit { terminal_batch: None, fatal_error: Some(err) };
            }
            Some(ServerEvent::ComputerSafetyFinished { outcome, explanation, .. }) => {
                println!("[safety] {:?}: {:?}", outcome, config.redactor.redact_opt(explanation.as_deref()));
                if outcome != SafetyOutcome::Allowed {
                    safety_blocked = true;
                }
            }
            Some(ServerEvent::ComputerCommands { batch_seq, updates }) => {
                match ingest_command_batch(
                    session,
                    batch_seq_tracker,
                    stream_tracker,
                    pending_events,
                    batch_seq,
                    updates,
                )
                .await
                {
                    IngestedBatch::Rejected | IngestedBatch::StreamingOnly { .. } => {}
                    IngestedBatch::CapacityExceeded => {
                        audio.signal_stop();
                        return DrainOutcome::Exit {
                            terminal_batch: None,
                            fatal_error: Some(anyhow!("cancellation tracker capacity exceeded")),
                        };
                    }
                    IngestedBatch::Ready { batch, .. } => {
                        if batch.first_terminal_index(stream_tracker).is_some() {
                            audio.signal_stop();
                            return DrainOutcome::Exit { terminal_batch: Some(batch), fatal_error: None };
                        }
                        if !pending_events.push_ready_batch(batch) {
                            warn!("Deferred command queue overflowed while draining transport; tearing down session");
                            audio.signal_stop();
                            return DrainOutcome::Exit {
                                terminal_batch: None,
                                fatal_error: Some(anyhow!("deferred command queue overflowed")),
                            };
                        }
                    }
                }
            }
            Some(ServerEvent::AudioClear {}) => {
                audio.notify_clear(session.audio_clear_epoch());
                debug!("Cleared audio playback buffer on server audio_clear");
            }
            Some(other) => {
                pending_events.push_event(other);
            }
        }
    }
    if !drained_empty {
        warn!(
            limit = MAX_DRAIN_EVENTS,
            "Inbound transport drain budget exhausted under sustained traffic; tearing down session"
        );
        audio.signal_stop();
        return DrainOutcome::Exit {
            terminal_batch: None,
            fatal_error: Some(anyhow!("inbound transport event flood exceeded drain budget")),
        };
    }
    DrainOutcome::Continue { safety_blocked }
}

fn new_confirm_challenge() -> String {
    Uuid::new_v4().simple().to_string()[..6].to_string()
}

fn parse_confirm_answer(line: &str, challenge: &str) -> Option<bool> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Some(false);
    }
    let mut parts = trimmed.split_whitespace();
    let word = parts.next()?.to_ascii_lowercase();
    let arg = parts.next();
    if parts.next().is_some() {
        return None;
    }
    match word.as_str() {
        "n" | "no" => match arg {
            None => Some(false),
            Some(code) if code.eq_ignore_ascii_case(challenge) => Some(false),
            Some(_) => None,
        },
        "y" | "yes" => match arg {
            Some(code) if code.eq_ignore_ascii_case(challenge) => Some(true),
            _ => None,
        },
        _ => None,
    }
}

fn sanitize_terminal_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        if ch.is_control() {
            for escaped in ch.escape_default() {
                out.push(escaped);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn confirm_prompt_text(cmd: &CommandBody) -> &str {
    cmd.title
        .as_deref()
        .or(cmd.text.as_deref())
        .or(cmd.action.as_deref())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Confirm requested action")
}

fn format_server_error(code: Option<&str>, message: Option<&str>, redactor: &TokenRedactor) -> anyhow::Error {
    let safe_code = redactor.redact_opt(code).map(|s| sanitize_terminal_text(&s)).unwrap_or_else(|| "unknown".into());
    let safe_msg =
        redactor.redact_opt(message).map(|s| sanitize_terminal_text(&s)).unwrap_or_else(|| "no details".into());
    anyhow!("Skydive server error ({safe_code}): {safe_msg}")
}

async fn handle_stdin_line<S: SessionTransport>(
    session: &S,
    overlay: &OverlayState,
    audio_playback: Option<&AudioPlaybackHandle>,
    line: StdinLine,
    config: &EventLoopConfig,
) -> bool {
    let trimmed = line.text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == "/quit" || trimmed == "/exit" {
        return true;
    }
    if trimmed == "/clear" {
        overlay.clear();
        config.emit(SessionEvent::Log("Annotations cleared".into()));
        if let Err(err) = session.send_event(&ClientEvent::AnnotationsClear {}).await {
            warn!("Failed to send annotations.clear: {err}");
            config.emit(SessionEvent::Error("Could not clear remote annotations".into()));
        }
        return false;
    }
    if trimmed == "/audio-clear" {
        if let Err(err) = session.clear_audio().await {
            warn!("Failed to send audio_clear: {err}");
        }
        if let Some(playback) = audio_playback {
            playback.notify_clear(session.audio_clear_epoch());
        }
        return false;
    }
    if let Err(err) = session.send_text(trimmed.to_string()).await {
        error!("Failed to send prompt: {err}");
        config.emit(SessionEvent::Error("Could not send prompt".into()));
    } else {
        config.emit(SessionEvent::Log("Prompt sent".into()));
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

async fn acknowledge_terminal_batch<S, E>(
    session: &S,
    executor: &E,
    stream_tracker: &mut CommandStreamTracker,
    next_command_seq: &mut u64,
    config: &EventLoopConfig,
    batch: ReadyBatch,
) where
    S: SessionTransport,
    E: CommandRunner,
{
    let Some(idx) = batch.first_terminal_index(stream_tracker) else {
        return;
    };
    let item = &batch.updates[idx];
    let Some(cmd) = item.update.command.as_ref() else {
        return;
    };
    let Some(capture_ntp_ms) =
        stream_tracker.take_ready_capture_ntp_ms(&item.update.id, item.update.input_video_capture_ntp_ms)
    else {
        return;
    };
    *next_command_seq = next_command_seq.saturating_add(1);
    let command_seq = *next_command_seq;
    let start_at = Instant::now();
    let mut res = executor.execute_cancellable(&item.update.id, cmd, None).await;
    let execution_ms = res.timing.as_ref().map_or_else(|| start_at.elapsed().as_millis() as u64, |t| t.execution_ms);
    let timing = build_command_timing(
        &item.update.id,
        capture_ntp_ms,
        batch.received_ntp_ms,
        batch.received_at,
        start_at,
        execution_ms,
    );
    log_command_timing(command_seq, &cmd.kind, res.ok, &timing);
    res.timing = Some(timing.clone());
    config.command(command_seq, &cmd.kind, res.ok);
    send_command_results_fitted(session, batch.batch_seq, vec![res]).await;
    if config.send_telemetry_reports
        && let Some(record) = command_timing_record(command_seq, &timing)
    {
        send_telemetry_report(session, vec![record]).await;
    }
}

fn remaining_batch_cancels_confirm(remaining: &[ReadyUpdate], tracker: &CommandStreamTracker) -> bool {
    remaining.iter().any(|item| {
        !item.cancelled_confirm
            && !tracker.is_cancelled(&item.update.id)
            && item.update.command.as_ref().is_some_and(|c| {
                matches!(c.kind, CommandKind::CancelConfirmation | CommandKind::Stop | CommandKind::Hangup)
            })
    })
}

fn confirm_cancelled_in_tracker(
    command_id: &str,
    approved_confirm_ids: &[String],
    stream_tracker: &CommandStreamTracker,
) -> bool {
    stream_tracker.is_cancelled(command_id) || approved_confirm_ids.iter().any(|cid| stream_tracker.is_cancelled(cid))
}

enum MediaItem {
    Video(Option<EncodedVideoFrame>),
    Audio(Option<EncodedAudioFrame>),
}

/// Polls outbound video and microphone audio fairly (round-robin alternation) so a continuously
/// ready screen-capture stream cannot starve audio startup installation or microphone frames,
/// while letting the outer `biased;` `select!` keep shutdown, disconnect, stdin, and server
/// events prioritized above media. Cancel-safe for use inside `tokio::select!`.
async fn next_media_item(
    frame_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    video_open: bool,
    audio: &mut SessionAudio,
    prefer_audio: &mut bool,
) -> MediaItem {
    let audio_active = audio.has_activity();
    match (video_open, audio_active) {
        (true, true) => {
            if *prefer_audio {
                tokio::select! {
                    biased;
                    maybe_audio = audio.next_activity() => {
                        *prefer_audio = false;
                        MediaItem::Audio(maybe_audio)
                    }
                    maybe_frame = frame_rx.recv() => {
                        *prefer_audio = true;
                        MediaItem::Video(maybe_frame)
                    }
                }
            } else {
                tokio::select! {
                    biased;
                    maybe_frame = frame_rx.recv() => {
                        *prefer_audio = true;
                        MediaItem::Video(maybe_frame)
                    }
                    maybe_audio = audio.next_activity() => {
                        *prefer_audio = false;
                        MediaItem::Audio(maybe_audio)
                    }
                }
            }
        }
        (true, false) => MediaItem::Video(frame_rx.recv().await),
        (false, true) => MediaItem::Audio(audio.next_activity().await),
        (false, false) => std::future::pending().await,
    }
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_confirmation<S, F>(
    session: &mut S,
    command_id: &str,
    approved_confirm_ids: &[String],
    cmd: &CommandBody,
    remaining_in_batch: &[ReadyUpdate],
    next_confirm_seq: &mut u64,
    config: &EventLoopConfig,
    audio: &mut SessionAudio,
    transport_closed: &mut watch::Receiver<bool>,
    batch_seq_tracker: &mut BatchSeqTracker,
    stream_tracker: &mut CommandStreamTracker,
    pending_events: &mut PendingEvents,
    frame_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    video_open: &mut bool,
    stdin_rx: &mut mpsc::Receiver<StdinLine>,
    stdin_open: &mut bool,
    mut shutdown: Pin<&mut F>,
) -> ConfirmDecision
where
    S: SessionTransport,
    F: Future<Output = ()>,
{
    // Drain any transport events that arrived during pre-prompt input release or right
    // before entering --dry-run approval so safety denials, terminal controls, and stream
    // cancellations (for this confirm or an earlier approved confirm) take effect first.
    match drain_ready_transport_events(session, config, audio, batch_seq_tracker, stream_tracker, pending_events).await
    {
        DrainOutcome::Exit { terminal_batch, fatal_error } => {
            return ConfirmDecision::ExitSession { terminal_batch, fatal_error };
        }
        DrainOutcome::Continue { safety_blocked: true } => {
            info!("Cancelling confirmation prompt because a non-allowed safety outcome arrived");
            return ConfirmDecision::Cancelled { safety_blocked: true };
        }
        DrainOutcome::Continue { safety_blocked: false } => {}
    }

    // If a safety denial, stream cancellation/revocation, or control command cancelling
    // this confirmation is already in memory (later in the same batch or in PendingEvents),
    // honor it without blocking or committing a --dry-run approval.
    if pending_events.has_safety_denial() {
        info!("Cancelling confirmation prompt because a non-allowed safety outcome is already queued");
        return ConfirmDecision::Cancelled { safety_blocked: true };
    }
    if confirm_cancelled_in_tracker(command_id, approved_confirm_ids, stream_tracker)
        || remaining_batch_cancels_confirm(remaining_in_batch, stream_tracker)
        || pending_events.has_control_cancelling_confirm(stream_tracker)
    {
        info!("Cancelling confirmation prompt because a cancellation or stop control is already active");
        return ConfirmDecision::Cancelled { safety_blocked: false };
    }

    if config.dry_run {
        config.emit(SessionEvent::Log("Confirmation simulated (dry run)".into()));
        info!("[dry-run] skipping interactive confirmation");
        return ConfirmDecision::Approved;
    }
    if !config.interactive_stdin {
        config.emit(SessionEvent::Log("Confirmation denied (no interactive terminal)".into()));
        warn!("Denying confirmation request in non-interactive mode");
        return ConfirmDecision::Denied { reason: "confirmation denied: non-interactive stdin" };
    }
    if !*stdin_open {
        warn!("Denying confirmation request: stdin closed");
        return ConfirmDecision::Denied { reason: "confirmation denied: stdin closed" };
    }
    if pending_events.has_terminal_session_event() {
        info!("Skipping interactive confirmation prompt because a terminal session event is already queued");
        return ConfirmDecision::Cancelled { safety_blocked: false };
    }

    // Drain any buffered stdin lines typed before this prompt is shown so pre-existing
    // input can never approve a confirmation the user has not seen yet.
    loop {
        match stdin_rx.try_recv() {
            Ok(line) => {
                let trimmed = line.text.trim();
                if trimmed == "/quit" || trimmed == "/exit" {
                    info!("Exiting Skydive session on queued {trimmed} before confirmation prompt");
                    return ConfirmDecision::ExitSession { terminal_batch: None, fatal_error: None };
                }
                if trimmed == "/audio-clear" {
                    if let Err(err) = session.clear_audio().await {
                        warn!("Failed to send audio_clear before confirmation prompt: {err}");
                    }
                    audio.notify_clear(session.audio_clear_epoch());
                    continue;
                }
                debug!("Discarded buffered stdin line collected before confirmation prompt");
            }
            Err(mpsc::error::TryRecvError::Empty) => break,
            Err(mpsc::error::TryRecvError::Disconnected) => {
                *stdin_open = false;
                warn!("Denying confirmation request: stdin closed");
                return ConfirmDecision::Denied { reason: "confirmation denied: stdin closed" };
            }
        }
    }

    *next_confirm_seq = next_confirm_seq.saturating_add(1);
    let confirm_seq = *next_confirm_seq;
    let challenge = new_confirm_challenge();
    let prompt = sanitize_terminal_text(&config.redactor.redact(confirm_prompt_text(cmd)));
    print!("[confirm #{challenge}] \"{prompt}\" -> reply [y {challenge} / n]: ");
    let _ = std::io::stdout().flush();
    let prompted_at = Instant::now();
    #[cfg(test)]
    if let Some(observer) = &config.confirm_observer {
        let _ = observer.send(challenge.clone());
    }

    let mut prefer_audio = false;
    loop {
        if !*stdin_open {
            warn!(confirm_seq, "Denying confirmation request: stdin closed");
            return ConfirmDecision::Denied { reason: "confirmation denied: stdin closed" };
        }
        tokio::select! {
            biased;
            _ = &mut shutdown => {
                info!("Shutting down Skydive session during confirmation prompt");
                return ConfirmDecision::ExitSession { terminal_batch: None, fatal_error: None };
            }
            _ = wait_for_closed(transport_closed) => {
                println!("Session transport closed.");
                return ConfirmDecision::ExitSession { terminal_batch: None, fatal_error: None };
            }
            maybe_line = stdin_rx.recv(), if *stdin_open => {
                match maybe_line {
                    Some(line) => {
                        let trimmed = line.text.trim();
                        if trimmed == "/quit" || trimmed == "/exit" {
                            info!("Exiting Skydive session on {trimmed} during confirmation prompt");
                            return ConfirmDecision::ExitSession { terminal_batch: None, fatal_error: None };
                        }
                        if trimmed == "/audio-clear" {
                            if let Err(err) = session.clear_audio().await {
                                warn!("Failed to send audio_clear during confirmation prompt: {err}");
                            }
                            audio.notify_clear(session.audio_clear_epoch());
                            continue;
                        }
                        if line.received_at < prompted_at {
                            debug!(confirm_seq, "Ignored stale stdin line captured before confirmation prompt");
                            continue;
                        }
                        match parse_confirm_answer(trimmed, &challenge) {
                            Some(true) => {
                                // Drain any already-ready transport events before committing approval
                                // so a simultaneously ready server cancellation, safety block, Stop,
                                // or SessionClosed always wins over stdin approval.
                                match drain_ready_transport_events(
                                    session,
                                    config,
                                    audio,
                                    batch_seq_tracker,
                                    stream_tracker,
                                    pending_events,
                                )
                                .await
                                {
                                    DrainOutcome::Exit { terminal_batch, fatal_error } => {
                                        return ConfirmDecision::ExitSession { terminal_batch, fatal_error };
                                    }
                                    DrainOutcome::Continue { safety_blocked: true } => {
                                        info!(confirm_seq, "Safety outcome cancelled confirmation before approval");
                                        return ConfirmDecision::Cancelled { safety_blocked: true };
                                    }
                                    DrainOutcome::Continue { safety_blocked: false } => {
                                        if pending_events.has_safety_denial() {
                                            info!(
                                                confirm_seq,
                                                "Queued safety denial cancelled confirmation before approval"
                                            );
                                            return ConfirmDecision::Cancelled { safety_blocked: true };
                                        }
                                        if pending_events.has_terminal_session_event() {
                                            return ConfirmDecision::ExitSession {
                                                terminal_batch: None,
                                                fatal_error: None,
                                            };
                                        }
                                        if confirm_cancelled_in_tracker(
                                            command_id,
                                            approved_confirm_ids,
                                            stream_tracker,
                                        ) || pending_events.has_control_cancelling_confirm(stream_tracker)
                                        {
                                            info!(confirm_seq, "Server cancellation arrived before approval committed");
                                            return ConfirmDecision::Cancelled { safety_blocked: false };
                                        }
                                        return ConfirmDecision::Approved;
                                    }
                                }
                            }
                            Some(false) => {
                                return ConfirmDecision::Denied { reason: "confirmation denied by user" };
                            }
                            None => {
                                print!("Reply 'y {challenge}' (approve), 'n' (deny), or '/quit' to exit: ");
                                let _ = std::io::stdout().flush();
                            }
                        }
                    }
                    None => {
                        *stdin_open = false;
                        warn!(confirm_seq, "Denying confirmation request: stdin closed");
                        return ConfirmDecision::Denied { reason: "confirmation denied: stdin closed" };
                    }
                }
            }
            next_ev = config.next_event(session) => {
                match next_ev {
                    None => {
                        println!("Session stream closed.");
                        return ConfirmDecision::ExitSession { terminal_batch: None, fatal_error: None };
                    }
                    Some(ServerEvent::SessionClosed { reason, message }) => {
                        println!("[closed {:?}] {:?}", reason, config.redactor.redact_opt(message.as_deref()));
                        return ConfirmDecision::ExitSession { terminal_batch: None, fatal_error: None };
                    }
                    Some(ServerEvent::Error { code, message }) => {
                        let err = format_server_error(code.as_deref(), message.as_deref(), &config.redactor);
                        eprintln!("[error {:?}] {:?}", config.redactor.redact_opt(code.as_deref()), config.redactor.redact_opt(message.as_deref()));
                        warn!(event = "server_error", "Received fatal server error during confirmation; tearing down session");
                        return ConfirmDecision::ExitSession { terminal_batch: None, fatal_error: Some(err) };
                    }
                    Some(ServerEvent::ComputerSafetyFinished { outcome, explanation, .. }) => {
                        println!("[safety] {:?}: {:?}", outcome, config.redactor.redact_opt(explanation.as_deref()));
                        if outcome != SafetyOutcome::Allowed {
                            warn!(confirm_seq, outcome = ?outcome, "Cancelling confirmation due to non-allowed safety outcome");
                            return ConfirmDecision::Cancelled { safety_blocked: true };
                        }
                    }
                    Some(ServerEvent::ComputerCommands { batch_seq, updates }) => {
                        match ingest_command_batch(
                            session,
                            batch_seq_tracker,
                            stream_tracker,
                            pending_events,
                            batch_seq,
                            updates,
                        )
                        .await
                        {
                            IngestedBatch::Rejected => {}
                            IngestedBatch::CapacityExceeded => {
                                return ConfirmDecision::ExitSession {
                                    terminal_batch: None,
                                    fatal_error: Some(anyhow!("cancellation tracker capacity exceeded")),
                                };
                            }
                            IngestedBatch::StreamingOnly { .. } => {
                                if confirm_cancelled_in_tracker(command_id, approved_confirm_ids, stream_tracker) {
                                    info!(confirm_seq, "Pending confirmation cancelled by stream update");
                                    return ConfirmDecision::Cancelled { safety_blocked: false };
                                }
                            }
                            IngestedBatch::Ready { batch, .. } => {
                                if batch.first_terminal_index(stream_tracker).is_some() {
                                    audio.signal_stop();
                                    info!("Exiting Skydive session on Stop/Hangup during confirmation prompt");
                                    return ConfirmDecision::ExitSession {
                                        terminal_batch: Some(batch),
                                        fatal_error: None,
                                    };
                                }
                                let cancels_confirm = batch.has_cancel_confirmation(stream_tracker)
                                    || confirm_cancelled_in_tracker(command_id, approved_confirm_ids, stream_tracker);
                                if !pending_events.push_ready_batch(batch) {
                                    warn!("Deferred command queue overflowed during confirmation; tearing down session");
                                    return ConfirmDecision::ExitSession {
                                        terminal_batch: None,
                                        fatal_error: Some(anyhow!("deferred command queue overflowed")),
                                    };
                                }
                                if cancels_confirm {
                                    info!(confirm_seq, "Pending confirmation cancelled by server");
                                    return ConfirmDecision::Cancelled { safety_blocked: false };
                                }
                            }
                        }
                    }
                    Some(ServerEvent::AudioClear {}) => {
                        audio.notify_clear(session.audio_clear_epoch());
                        debug!("Cleared audio playback buffer on server audio_clear during confirmation");
                    }
                    Some(other_ev) => {
                        pending_events.push_event(other_ev);
                    }
                }
            }
            media = next_media_item(frame_rx, *video_open, audio, &mut prefer_audio), if *video_open || audio.has_activity() => {
                match media {
                    MediaItem::Video(Some(frame)) => {
                        if let Err(err) = session.push_video_frame(frame).await {
                            warn!("Failed to push H.264 frame: {err}");
                        }
                    }
                    MediaItem::Video(None) => {
                        *video_open = false;
                    }
                    MediaItem::Audio(Some(frame)) => audio.start_write(session, frame),
                    MediaItem::Audio(None) => {}
                }
            }
        }
    }
}

const TEARDOWN_DRAIN_MAX_WAIT: Duration = Duration::from_millis(75);

fn emit_disconnect_diagnostic(redactor: &TokenRedactor, event: ServerEvent) -> Option<anyhow::Error> {
    match event {
        ServerEvent::Error { code, message } => {
            let err = format_server_error(code.as_deref(), message.as_deref(), redactor);
            eprintln!(
                "[error {:?}] {:?}",
                redactor.redact_opt(code.as_deref()).map(|s| sanitize_terminal_text(&s)),
                redactor.redact_opt(message.as_deref()).map(|s| sanitize_terminal_text(&s))
            );
            Some(err)
        }
        ServerEvent::SessionClosed { reason, message } => {
            println!(
                "[closed {:?}] {:?}",
                reason,
                redactor.redact_opt(message.as_deref()).map(|s| sanitize_terminal_text(&s))
            );
            None
        }
        _ => None,
    }
}

fn drain_teardown_diagnostics<S: SessionTransport>(
    session: &mut S,
    redactor: &TokenRedactor,
    pending_events: Option<&mut PendingEvents>,
) -> Option<anyhow::Error> {
    let deadline = Instant::now() + TEARDOWN_DRAIN_MAX_WAIT;
    let mut fatal_err: Option<anyhow::Error> = None;
    if let Some(pending) = pending_events {
        while Instant::now() < deadline {
            let Some(item) = pending.pop_front() else {
                break;
            };
            if let QueuedEvent::Other(ev) = item
                && let Some(err) = emit_disconnect_diagnostic(redactor, ev)
                && fatal_err.is_none()
            {
                fatal_err = Some(err);
            }
        }
    }
    while Instant::now() < deadline {
        let Some(ev) = session.try_next_disconnect_diagnostic() else {
            break;
        };
        if let Some(err) = emit_disconnect_diagnostic(redactor, ev)
            && fatal_err.is_none()
        {
            fatal_err = Some(err);
        }
    }
    fatal_err
}

#[allow(clippy::too_many_arguments)]
async fn teardown_session<S, E>(
    session: &mut S,
    executor: &E,
    capture: Option<CaptureHandle>,
    mut audio: SessionAudio,
    stdin_rx: &mut mpsc::Receiver<StdinLine>,
    stdin_handle: Option<StdinHandle>,
    config: &EventLoopConfig,
    pending_events: Option<&mut PendingEvents>,
) -> Option<anyhow::Error>
where
    S: SessionTransport,
    E: CommandRunner,
{
    stdin_rx.close();
    config.emit(SessionEvent::Stopping);
    // Signal background threads and audio tasks immediately so capture portal prompts, active
    // audio streams, pending audio opens, and idle stdin begin unwinding in parallel with input
    // release and peer close.
    if let Some(ref capture) = capture {
        capture.signal_stop();
    }
    audio.signal_stop();
    // Unwind active and ready-but-uninstalled audio streams immediately in parallel with input
    // release, peer close, and screen capture teardown so a ready microphone never stays open
    // while `executor.shutdown()` or `session.close()` is pending.
    let audio_teardown = tokio::spawn(async move {
        audio.stop_and_join().await;
    });
    if let Err(err) = executor.shutdown().await {
        warn!("Failed to release held inputs during session teardown: {err}");
        config.emit(SessionEvent::Error("Could not release all held inputs".into()));
    }
    if let Err(err) = session.close().await {
        warn!("Failed to close session during teardown: {err}");
        config.emit(SessionEvent::Error("Could not close the session cleanly".into()));
    }
    let capture_error = match capture {
        Some(worker) => worker.stop_and_join().await.err(),
        None => None,
    };
    let _ = audio_teardown.await;
    if let Some(stdin_handle) = stdin_handle {
        stdin_handle.stop_and_join().await;
    }
    // Drain disconnect diagnostics AFTER `session.close()` so WebRTC driver-staged errors and
    // session.closed events flushed during close are still surfaced and propagated.
    drain_teardown_diagnostics(session, &config.redactor, pending_events).or(capture_error)
}

async fn emit_startup_timing<S: SessionTransport>(session: &S, config: &mut EventLoopConfig) {
    if let Some(startup_timing) = config.startup_timing.take() {
        log_startup_timing(&startup_timing);
        if config.send_telemetry_reports
            && let Some(record) = startup_timing_record(&startup_timing)
        {
            send_telemetry_report(session, vec![record]).await;
        }
    }
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn run_event_loop_with_config<S, E, F>(
    session: &mut S,
    executor: &E,
    overlay: &OverlayState,
    capture: Option<CaptureHandle>,
    stdin_handle: Option<StdinHandle>,
    frame_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    stdin_rx: &mut mpsc::Receiver<StdinLine>,
    config: EventLoopConfig,
    shutdown: F,
) -> Result<()>
where
    S: SessionTransport,
    E: CommandRunner,
    F: Future<Output = ()>,
{
    run_managed_session_with_audio(
        session,
        executor,
        overlay,
        None,
        capture,
        SessionAudio::disabled(),
        stdin_handle,
        frame_rx,
        stdin_rx,
        config,
        shutdown,
    )
    .await
}

async fn drive_startup_step(
    session: &impl SessionTransport,
    audio: &mut SessionAudio,
    stdin_rx: &mut mpsc::Receiver<StdinLine>,
    pending_stdin: &mut VecDeque<StdinLine>,
    step: impl Future<Output = Result<bool>>,
) -> Result<bool> {
    let clear = session.clear_audio();
    tokio::pin!(step, clear);
    let mut pending_clears = 0usize;
    let mut step_done = false;
    let mut stdin_open = true;
    while !step_done || pending_clears > 0 {
        tokio::select! {
            biased;
            result = &mut clear, if pending_clears > 0 => {
                if let Err(err) = result {
                    warn!("Failed to send audio_clear during startup: {err}");
                }
                audio.notify_clear(session.audio_clear_epoch());
                pending_clears -= 1;
                clear.set(session.clear_audio());
            }
            line = stdin_rx.recv(), if stdin_open => match line {
                None => stdin_open = false,
                Some(line) if matches!(line.text.trim(), "/quit" | "/exit") => return Ok(false),
                Some(line) if line.text.trim() == "/audio-clear" => pending_clears += 1,
                Some(line) if pending_stdin.len() < MAX_PENDING_STDIN => pending_stdin.push_back(line),
                Some(_) => warn!("Dropping deferred stdin line during session startup"),
            },
            result = &mut step, if !step_done => {
                if !result? {
                    return Ok(false);
                }
                step_done = true;
            }
            frame = audio.next_activity(), if audio.has_activity() => {
                if let Some(frame) = frame {
                    audio.start_write(session, frame);
                }
            }
        }
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
async fn run_managed_session_with_audio<S, E, F>(
    session: &mut S,
    executor: &E,
    overlay: &OverlayState,
    initial_prompt: Option<String>,
    capture: Option<CaptureHandle>,
    mut audio: SessionAudio,
    stdin_handle: Option<StdinHandle>,
    frame_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    stdin_rx: &mut mpsc::Receiver<StdinLine>,
    mut config: EventLoopConfig,
    shutdown: F,
) -> Result<()>
where
    S: SessionTransport,
    E: CommandRunner,
    F: Future<Output = ()>,
{
    let finished = capture.as_ref().map(|worker| worker.finished.clone());
    let shutdown = async move {
        if let Some(mut state) = finished {
            tokio::select! {
                _ = shutdown => {},
                _ = state.changed() => {},
            }
        } else {
            shutdown.await;
        }
    };
    tokio::pin!(shutdown);
    let mut transport_closed = session.closed_watcher();
    let mut pending_events = PendingEvents::new();
    let mut pending_stdin: VecDeque<StdinLine> = VecDeque::new();
    let mut batch_seq_tracker = BatchSeqTracker::default();
    let mut stream_tracker = CommandStreamTracker::default();
    let mut next_confirm_seq: u64 = 0;
    let mut next_command_seq: u64 = 0;
    let mut stdin_open = true;
    let mut video_open = true;
    let mut prefer_audio = false;
    let started = {
        let startup = async {
            if capture.is_none() && initial_prompt.is_none() {
                emit_startup_timing(session, &mut config).await;
                return Ok(true);
            }
            let prepare = async {
                if capture.is_some() {
                    let Some(frame) = frame_rx.recv().await else { return Ok(false) };
                    session
                        .push_video_frame(frame)
                        .await
                        .map_err(|_| anyhow!("failed to send the first video frame"))?;
                }
                emit_startup_timing(session, &mut config).await;
                Ok(true)
            };
            if !drive_startup_step(session, &mut audio, stdin_rx, &mut pending_stdin, prepare).await? {
                return Ok(false);
            }
            if let Some(prompt) = initial_prompt {
                if capture.is_some() {
                    match drain_ready_transport_events(
                        session,
                        &config,
                        &mut audio,
                        &mut batch_seq_tracker,
                        &mut stream_tracker,
                        &mut pending_events,
                    )
                    .await
                    {
                        DrainOutcome::Continue { safety_blocked } => {
                            if safety_blocked {
                                pending_events.suppress_queued_commands();
                            }
                        }
                        DrainOutcome::Exit { terminal_batch, fatal_error } => {
                            if let Some(batch) = terminal_batch {
                                acknowledge_terminal_batch(
                                    session,
                                    executor,
                                    &mut stream_tracker,
                                    &mut next_command_seq,
                                    &config,
                                    batch,
                                )
                                .await;
                            }
                            return fatal_error.map_or(Ok(false), Err);
                        }
                    }
                }
                let submit = async {
                    if config.observe.is_none() {
                        println!("> {}", config.redactor.redact(&prompt));
                    }
                    session.send_text(prompt).await?;
                    config.emit(SessionEvent::Log("Prompt sent".into()));
                    Ok(true)
                };
                return drive_startup_step(session, &mut audio, stdin_rx, &mut pending_stdin, submit).await;
            }
            Ok(true)
        };
        tokio::select! {
            biased;
            _ = &mut shutdown => Ok(false),
            _ = wait_for_closed(&mut transport_closed) => Ok(false),
            result = startup => result,
        }
    };

    if !matches!(started, Ok(true)) {
        let error = teardown_session(
            session,
            executor,
            capture,
            audio,
            stdin_rx,
            stdin_handle,
            &config,
            Some(&mut pending_events),
        )
        .await;
        return started.and(error.map_or(Ok(()), Err));
    }

    config.emit(SessionEvent::Connected);
    let mut exit_result: Result<()> = Ok(());
    loop {
        if capture.as_ref().is_some_and(|worker| worker.finished.has_changed().is_err()) {
            break;
        }
        if *transport_closed.borrow() {
            println!("Session transport closed.");
            break;
        }
        if let Some(line) = pending_stdin.pop_front() {
            if tokio::select! {
                biased;
                _ = &mut shutdown => true,
                quit = handle_stdin_line(session, overlay, audio.playback(), line, &config) => quit,
            } {
                break;
            }
            continue;
        }

        let queued = if let Some(ev) = pending_events.pop_front() {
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
                        Some(line) => pending_stdin.push_back(line),
                        None => {
                            stdin_open = false;
                        }
                    }
                    continue;
                }
                ev = config.next_event(session) => {
                    let Some(event) = ev else {
                        println!("Session stream closed.");
                        break;
                    };
                    match event {
                        ServerEvent::ComputerCommands { batch_seq, updates } => {
                            match ingest_command_batch(
                                session,
                                &mut batch_seq_tracker,
                                &mut stream_tracker,
                                &mut pending_events,
                                batch_seq,
                                updates,
                            )
                            .await
                            {
                                IngestedBatch::Rejected | IngestedBatch::StreamingOnly { .. } => continue,
                                IngestedBatch::CapacityExceeded => {
                                    exit_result = Err(anyhow!("cancellation tracker capacity exceeded"));
                                    break;
                                }
                                IngestedBatch::Ready { batch, .. } => QueuedEvent::ReadyBatch(batch),
                            }
                        }
                        other => QueuedEvent::Other(other),
                    }
                }
                media = next_media_item(frame_rx, video_open, &mut audio, &mut prefer_audio), if video_open || audio.has_activity() => {
                    match media {
                        MediaItem::Video(Some(frame)) => {
                            if let Err(err) = session.push_video_frame(frame).await {
                                warn!("Failed to push H.264 frame: {err}");
                            }
                        }
                        MediaItem::Video(None) => {
                            video_open = false;
                        }
                        MediaItem::Audio(Some(frame)) => audio.start_write(session, frame),
                        MediaItem::Audio(None) => {}
                    }
                    continue;
                }
            }
        };

        match queued {
            QueuedEvent::ReadyBatch(batch) => {
                let batch_seq = batch.batch_seq;
                let received_at = batch.received_at;
                let received_ntp_ms = batch.received_ntp_ms;
                let mut results = Vec::new();
                let mut timing_records = Vec::new();
                let mut should_exit = false;
                let mut skip_send_results = false;
                let mut pending_terminal_batch: Option<ReadyBatch> = None;
                let mut confirm_aborted = batch.suppressed;
                let mut has_approved_confirm = false;
                let mut approved_confirm_ids: Vec<String> = Vec::new();
                let mut batch_failed = false;

                let updates = batch.updates;
                for (idx, item) in updates.iter().enumerate() {
                    tokio::select! {
                        biased;
                        _ = &mut shutdown => {
                            should_exit = true;
                            skip_send_results = true;
                            break;
                        }
                        _ = std::future::ready(()) => {}
                    }
                    if *transport_closed.borrow() {
                        println!("Session transport closed.");
                        should_exit = true;
                        skip_send_results = true;
                        break;
                    }
                    match drain_ready_transport_events(
                        session,
                        &config,
                        &mut audio,
                        &mut batch_seq_tracker,
                        &mut stream_tracker,
                        &mut pending_events,
                    )
                    .await
                    {
                        DrainOutcome::Continue { safety_blocked: false } => {}
                        DrainOutcome::Continue { safety_blocked: true } => {
                            if let Err(err) = executor.release_all().await {
                                warn!("Failed to release held inputs on ready safety outcome: {err}");
                            }
                            batch_failed = true;
                            pending_events.suppress_queued_commands();
                        }
                        DrainOutcome::Exit { terminal_batch, fatal_error } => {
                            should_exit = true;
                            if let Some(err) = fatal_error {
                                exit_result = Err(err);
                            }
                            if terminal_batch.is_none() {
                                skip_send_results = true;
                            }
                            pending_terminal_batch = terminal_batch;
                            break;
                        }
                    }

                    if has_approved_confirm
                        && (approved_confirm_ids.iter().any(|cid| stream_tracker.is_cancelled(cid))
                            || pending_events.has_control_cancelling_confirm(&stream_tracker))
                    {
                        confirm_aborted = true;
                        pending_events.suppress_queued_commands();
                        if let Err(err) = executor.release_all().await {
                            warn!("Failed to release held inputs after confirmation revocation: {err}");
                        }
                    }

                    let u = &item.update;
                    let Some(cmd) = u.command.as_ref() else {
                        continue;
                    };
                    let remaining = &updates[(idx + 1)..];
                    let is_terminal = matches!(cmd.kind, CommandKind::Stop | CommandKind::Hangup);

                    if item.cancelled_confirm
                        || (cmd.kind == CommandKind::Confirm && stream_tracker.is_cancelled(&u.id))
                    {
                        confirm_aborted = true;
                        let initial_release_failed = match executor.release_all().await {
                            Ok(()) => false,
                            Err(err) => {
                                warn!("Failed to release held inputs on cancelled confirmation: {err}");
                                true
                            }
                        };
                        let mut retry_release_on_safety = false;
                        match drain_ready_transport_events(
                            session,
                            &config,
                            &mut audio,
                            &mut batch_seq_tracker,
                            &mut stream_tracker,
                            &mut pending_events,
                        )
                        .await
                        {
                            DrainOutcome::Continue { safety_blocked } => {
                                if safety_blocked {
                                    batch_failed = true;
                                    retry_release_on_safety = initial_release_failed;
                                }
                            }
                            DrainOutcome::Exit { terminal_batch, fatal_error } => {
                                should_exit = true;
                                if let Some(err) = fatal_error {
                                    exit_result = Err(err);
                                }
                                if terminal_batch.is_none() {
                                    skip_send_results = true;
                                }
                                pending_terminal_batch = terminal_batch;
                            }
                        }
                        if retry_release_on_safety {
                            if let Err(err) = executor.release_all().await {
                                warn!("Failed to release held inputs on safety outcome: {err}");
                            }
                            match drain_ready_transport_events(
                                session,
                                &config,
                                &mut audio,
                                &mut batch_seq_tracker,
                                &mut stream_tracker,
                                &mut pending_events,
                            )
                            .await
                            {
                                DrainOutcome::Continue { safety_blocked } => {
                                    if safety_blocked {
                                        batch_failed = true;
                                    }
                                }
                                DrainOutcome::Exit { terminal_batch, fatal_error } => {
                                    should_exit = true;
                                    if let Some(err) = fatal_error {
                                        exit_result = Err(err);
                                    }
                                    if terminal_batch.is_none() {
                                        skip_send_results = true;
                                    }
                                    pending_terminal_batch = terminal_batch;
                                }
                            }
                        }
                        pending_events.suppress_queued_commands();
                        if pending_terminal_batch.is_some() {
                            break;
                        }
                        next_command_seq = next_command_seq.saturating_add(1);
                        let command_seq = next_command_seq;
                        let start_at = Instant::now();
                        let timing = build_command_timing(
                            &u.id,
                            u.input_video_capture_ntp_ms,
                            received_ntp_ms,
                            received_at,
                            start_at,
                            0,
                        );
                        log_command_timing(command_seq, &cmd.kind, false, &timing);
                        if config.send_telemetry_reports
                            && let Some(record) = command_timing_record(command_seq, &timing)
                        {
                            timing_records.push(record);
                        }
                        results.push(CommandExecutionResult {
                            command_id: u.id.clone(),
                            ok: false,
                            error: Some("confirmation cancelled".into()),
                            output: Some("confirmation_cancelled".into()),
                            timing: Some(timing),
                        });
                        config.command(command_seq, &cmd.kind, false);
                        if should_exit {
                            break;
                        }
                        continue;
                    }

                    let Some(capture_ntp_ms) =
                        stream_tracker.take_ready_capture_ntp_ms(&u.id, u.input_video_capture_ntp_ms)
                    else {
                        info!("Skipping cancelled command in batch");
                        continue;
                    };

                    if batch_failed && !bypasses_batch_suppression(&cmd.kind) {
                        info!(
                            command_kind = command_kind_label(&cmd.kind),
                            "Skipping command after earlier failure in batch"
                        );
                        results.push(CommandExecutionResult {
                            command_id: u.id.clone(),
                            ok: false,
                            error: Some("skipped after earlier command failure".into()),
                            output: None,
                            timing: None,
                        });
                        continue;
                    }

                    if confirm_aborted && !bypasses_batch_suppression(&cmd.kind) {
                        info!(
                            command_kind = command_kind_label(&cmd.kind),
                            "Skipping command after denied or cancelled confirmation"
                        );
                        continue;
                    }

                    next_command_seq = next_command_seq.saturating_add(1);
                    let command_seq = next_command_seq;
                    let start_at = Instant::now();
                    let mut cancelled_active = false;
                    let mut owned_input_cancelled = false;
                    if is_terminal {
                        // Halt microphone capture and playback immediately upon accepting a
                        // terminal Stop/Hangup before awaiting input cleanup or acknowledgement.
                        audio.signal_stop();
                    }
                    let res = if cmd.kind == CommandKind::Confirm {
                        // Release any held keys/buttons before prompting so held modifiers cannot
                        // interfere with entering the confirmation challenge or alter guarded input.
                        // If release fails, fail closed and deny the confirmation instead of prompting.
                        let pre_release_err = if !config.dry_run { executor.release_all().await.err() } else { None };
                        if let Some(err) = pre_release_err {
                            warn!("Denying confirmation because held inputs could not be released: {err}");
                            confirm_aborted = true;
                            batch_failed = true;
                            match drain_ready_transport_events(
                                session,
                                &config,
                                &mut audio,
                                &mut batch_seq_tracker,
                                &mut stream_tracker,
                                &mut pending_events,
                            )
                            .await
                            {
                                DrainOutcome::Continue { .. } => {}
                                DrainOutcome::Exit { terminal_batch, fatal_error } => {
                                    should_exit = true;
                                    if let Some(err) = fatal_error {
                                        exit_result = Err(err);
                                    }
                                    if terminal_batch.is_none() {
                                        skip_send_results = true;
                                    }
                                    pending_terminal_batch = terminal_batch;
                                }
                            }
                            pending_events.suppress_queued_commands();
                            Some(CommandExecutionResult {
                                command_id: u.id.clone(),
                                ok: false,
                                error: Some("confirmation denied: failed to release held inputs".into()),
                                output: Some("denied".into()),
                                timing: None,
                            })
                        } else {
                            match wait_for_confirmation(
                                session,
                                &u.id,
                                &approved_confirm_ids,
                                cmd,
                                remaining,
                                &mut next_confirm_seq,
                                &config,
                                &mut audio,
                                &mut transport_closed,
                                &mut batch_seq_tracker,
                                &mut stream_tracker,
                                &mut pending_events,
                                frame_rx,
                                &mut video_open,
                                stdin_rx,
                                &mut stdin_open,
                                shutdown.as_mut(),
                            )
                            .await
                            {
                                ConfirmDecision::Approved => {
                                    has_approved_confirm = true;
                                    if !u.id.is_empty() {
                                        approved_confirm_ids.push(u.id.clone());
                                    }
                                    Some(CommandExecutionResult {
                                        command_id: u.id.clone(),
                                        ok: true,
                                        error: None,
                                        output: Some(if config.dry_run { "dry-run" } else { "confirmed" }.into()),
                                        timing: None,
                                    })
                                }
                                ConfirmDecision::Denied { reason } => {
                                    confirm_aborted = true;
                                    if let Err(err) = executor.release_all().await {
                                        warn!("Failed to release held inputs on denied confirmation: {err}");
                                    }
                                    match drain_ready_transport_events(
                                        session,
                                        &config,
                                        &mut audio,
                                        &mut batch_seq_tracker,
                                        &mut stream_tracker,
                                        &mut pending_events,
                                    )
                                    .await
                                    {
                                        DrainOutcome::Continue { safety_blocked } => {
                                            if safety_blocked {
                                                if let Err(err) = executor.release_all().await {
                                                    warn!("Failed to release held inputs on safety outcome: {err}");
                                                }
                                                batch_failed = true;
                                            }
                                        }
                                        DrainOutcome::Exit { terminal_batch, fatal_error } => {
                                            should_exit = true;
                                            if let Some(err) = fatal_error {
                                                exit_result = Err(err);
                                            }
                                            if terminal_batch.is_none() {
                                                skip_send_results = true;
                                            }
                                            pending_terminal_batch = terminal_batch;
                                        }
                                    }
                                    pending_events.suppress_queued_commands();
                                    Some(CommandExecutionResult {
                                        command_id: u.id.clone(),
                                        ok: false,
                                        error: Some(reason.into()),
                                        output: Some("denied".into()),
                                        timing: None,
                                    })
                                }
                                ConfirmDecision::Cancelled { mut safety_blocked } => {
                                    confirm_aborted = true;
                                    executor.cancel_owned_input().await;
                                    owned_input_cancelled = true;
                                    if let Err(err) = executor.release_all().await {
                                        warn!("Failed to release held inputs on cancelled confirmation: {err}");
                                    }
                                    match drain_ready_transport_events(
                                        session,
                                        &config,
                                        &mut audio,
                                        &mut batch_seq_tracker,
                                        &mut stream_tracker,
                                        &mut pending_events,
                                    )
                                    .await
                                    {
                                        DrainOutcome::Continue { safety_blocked: drained_safety } => {
                                            safety_blocked |= drained_safety;
                                        }
                                        DrainOutcome::Exit { terminal_batch, fatal_error } => {
                                            should_exit = true;
                                            if let Some(err) = fatal_error {
                                                exit_result = Err(err);
                                            }
                                            if terminal_batch.is_none() {
                                                skip_send_results = true;
                                            }
                                            pending_terminal_batch = terminal_batch;
                                        }
                                    }
                                    if safety_blocked {
                                        batch_failed = true;
                                    }
                                    pending_events.suppress_queued_commands();
                                    if pending_terminal_batch.is_some() {
                                        None
                                    } else {
                                        Some(CommandExecutionResult {
                                            command_id: u.id.clone(),
                                            ok: false,
                                            error: Some(
                                                if safety_blocked {
                                                    "confirmation cancelled by safety outcome"
                                                } else {
                                                    "confirmation cancelled"
                                                }
                                                .into(),
                                            ),
                                            output: Some("confirmation_cancelled".into()),
                                            timing: None,
                                        })
                                    }
                                }
                                ConfirmDecision::ExitSession { terminal_batch, fatal_error } => {
                                    should_exit = true;
                                    if let Some(err) = fatal_error {
                                        exit_result = Err(err);
                                    }
                                    if terminal_batch.is_none() {
                                        skip_send_results = true;
                                    }
                                    pending_terminal_batch = terminal_batch;
                                    None
                                }
                            }
                        }
                    } else {
                        let mut safety_aborted = false;
                        let mut settle_future = false;
                        let exec_res = {
                            let (cancel_tx, cancel_rx) = watch::channel(false);
                            let exec_fut = executor.execute_cancellable(&u.id, cmd, Some(&cancel_rx));
                            tokio::pin!(exec_fut);

                            let res = loop {
                                tokio::select! {
                                    biased;
                                    _ = &mut shutdown => {
                                        info!("Shutting down Skydive session during command execution");
                                        cancel_tx.send_replace(true);
                                        settle_future = true;
                                        should_exit = true;
                                        skip_send_results = true;
                                        break None;
                                    }
                                    _ = wait_for_closed(&mut transport_closed) => {
                                        println!("Session transport closed.");
                                        cancel_tx.send_replace(true);
                                        settle_future = true;
                                        should_exit = true;
                                        skip_send_results = true;
                                        break None;
                                    }
                                    res = &mut exec_fut => {
                                        break Some(res);
                                    }
                                    maybe_line = stdin_rx.recv(), if stdin_open && (config.observe.is_none() || pending_stdin.len() < MAX_PENDING_STDIN) => {
                                        match maybe_line {
                                            Some(line) if line.text.trim() == "/quit" || line.text.trim() == "/exit" => {
                                                info!("Exiting Skydive session on {} during command execution", line.text.trim());
                                                cancel_tx.send_replace(true);
                                                settle_future = true;
                                                should_exit = true;
                                                skip_send_results = true;
                                                break None;
                                            }
                                            Some(line) if line.text.trim() == "/audio-clear" => {
                                                if let Err(err) = session.clear_audio().await {
                                                    warn!("Failed to send audio_clear during command execution: {err}");
                                                }
                                                audio.notify_clear(session.audio_clear_epoch());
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
                                    next_ev = config.next_event(session) => {
                                        match next_ev {
                                            None => {
                                                println!("Session stream closed.");
                                                cancel_tx.send_replace(true);
                                                settle_future = true;
                                                should_exit = true;
                                                skip_send_results = true;
                                                break None;
                                            }
                                            Some(ServerEvent::SessionClosed { reason, message }) => {
                                                println!(
                                                    "[closed {:?}] {:?}",
                                                    reason,
                                                    config.redactor.redact_opt(message.as_deref())
                                                );
                                                cancel_tx.send_replace(true);
                                                settle_future = true;
                                                should_exit = true;
                                                skip_send_results = true;
                                                break None;
                                            }
                                            Some(ServerEvent::Error { code, message }) => {
                                                let err = format_server_error(
                                                    code.as_deref(),
                                                    message.as_deref(),
                                                    &config.redactor,
                                                );
                                                eprintln!(
                                                    "[error {:?}] {:?}",
                                                    config.redactor.redact_opt(code.as_deref()),
                                                    config.redactor.redact_opt(message.as_deref())
                                                );
                                                warn!(
                                                    event = "server_error",
                                                    "Received fatal server error during command execution; tearing down session"
                                                );
                                                cancel_tx.send_replace(true);
                                                settle_future = true;
                                                exit_result = Err(err);
                                                should_exit = true;
                                                skip_send_results = true;
                                                break None;
                                            }
                                            Some(ServerEvent::ComputerSafetyFinished { outcome, explanation, .. }) => {
                                                println!(
                                                    "[safety] {:?}: {:?}",
                                                    outcome,
                                                    config.redactor.redact_opt(explanation.as_deref())
                                                );
                                                if outcome != SafetyOutcome::Allowed {
                                                    warn!(
                                                        command_seq,
                                                        outcome = ?outcome,
                                                        "Cancelling active command and suppressing queued batch on non-allowed safety outcome"
                                                    );
                                                    cancel_tx.send_replace(true);
                                                    settle_future = true;
                                                    cancelled_active = true;
                                                    safety_aborted = true;
                                                    break None;
                                                }
                                            }
                                            Some(ServerEvent::ComputerCommands { batch_seq: in_seq, updates: in_updates }) => {
                                                match ingest_command_batch(
                                                    session,
                                                    &mut batch_seq_tracker,
                                                    &mut stream_tracker,
                                                    &mut pending_events,
                                                    in_seq,
                                                    in_updates,
                                                )
                                                .await
                                                {
                                                    IngestedBatch::Rejected => {}
                                                    IngestedBatch::CapacityExceeded => {
                                                        cancel_tx.send_replace(true);
                                                        settle_future = true;
                                                        exit_result = Err(anyhow!("cancellation tracker capacity exceeded"));
                                                        should_exit = true;
                                                        skip_send_results = true;
                                                        break None;
                                                    }
                                                    IngestedBatch::StreamingOnly { cancelled_ids } => {
                                                        let cmd_cancelled = !u.id.is_empty()
                                                            && cancelled_ids.iter().any(|id| id == &u.id);
                                                        let confirm_revoked = approved_confirm_ids
                                                            .iter()
                                                            .any(|cid| cancelled_ids.iter().any(|id| id == cid));
                                                        if cmd_cancelled || confirm_revoked {
                                                            info!(command_seq, confirm_revoked, "Cancelling active command per server update");
                                                            if confirm_revoked {
                                                                confirm_aborted = true;
                                                                pending_events.suppress_queued_commands();
                                                            }
                                                            cancel_tx.send_replace(true);
                                                            settle_future = true;
                                                            cancelled_active = true;
                                                            break None;
                                                        }
                                                    }
                                                    IngestedBatch::Ready { batch: in_batch, cancelled_ids } => {
                                                        if in_batch.first_terminal_index(&stream_tracker).is_some() {
                                                            audio.signal_stop();
                                                            info!("Exiting Skydive session on Stop/Hangup batch during active command");
                                                            cancel_tx.send_replace(true);
                                                            settle_future = true;
                                                            should_exit = true;
                                                            // Preserve already-completed results in the current batch
                                                            // before acknowledging the terminal Stop/Hangup batch.
                                                            pending_terminal_batch = Some(in_batch);
                                                            break None;
                                                        }
                                                        let confirm_revoked = (has_approved_confirm
                                                            && in_batch.has_cancel_confirmation(&stream_tracker))
                                                            || approved_confirm_ids
                                                                .iter()
                                                                .any(|cid| cancelled_ids.iter().any(|id| id == cid));
                                                        if !pending_events.push_ready_batch(in_batch) {
                                                            warn!(
                                                                "Deferred command queue overflowed during active command; tearing down session"
                                                            );
                                                            cancel_tx.send_replace(true);
                                                            settle_future = true;
                                                            exit_result = Err(anyhow!("deferred command queue overflowed"));
                                                            should_exit = true;
                                                            skip_send_results = true;
                                                            break None;
                                                        }
                                                        let cmd_cancelled = !u.id.is_empty()
                                                            && cancelled_ids.iter().any(|id| id == &u.id);
                                                        if cmd_cancelled || confirm_revoked {
                                                            info!(command_seq, confirm_revoked, "Cancelling active command per server update");
                                                            if confirm_revoked {
                                                                confirm_aborted = true;
                                                                pending_events.suppress_queued_commands();
                                                            }
                                                            cancel_tx.send_replace(true);
                                                            settle_future = true;
                                                            cancelled_active = true;
                                                            break None;
                                                        }
                                                    }
                                                }
                                            }
                                            Some(ServerEvent::AudioClear {}) => {
                                                audio.notify_clear(session.audio_clear_epoch());
                                                debug!("Cleared audio playback buffer on server audio_clear during command execution");
                                            }
                                            Some(other_ev) => {
                                                pending_events.push_event(other_ev);
                                            }
                                        }
                                    }
                                    maybe_audio = audio.next_activity(), if audio.has_activity() => {
                                        if let Some(frame) = maybe_audio {
                                            audio.start_write(session, frame);
                                        }
                                    }
                                }
                            };

                            if should_exit {
                                audio.signal_stop();
                            }
                            if settle_future {
                                // Wait briefly for cooperative worker/Perfuncted cancellation and child
                                // reaping before dropping the pinned future and releasing held inputs.
                                let _ = tokio::time::timeout(Duration::from_millis(250), &mut exec_fut).await;
                            }
                            res
                        };

                        if cancelled_active {
                            if let Err(err) = executor.release_all().await {
                                warn!("Failed to release held inputs after command cancellation: {err}");
                            }
                            if safety_aborted {
                                batch_failed = true;
                                match drain_ready_transport_events(
                                    session,
                                    &config,
                                    &mut audio,
                                    &mut batch_seq_tracker,
                                    &mut stream_tracker,
                                    &mut pending_events,
                                )
                                .await
                                {
                                    DrainOutcome::Continue { .. } => {}
                                    DrainOutcome::Exit { terminal_batch, fatal_error } => {
                                        should_exit = true;
                                        if let Some(err) = fatal_error {
                                            exit_result = Err(err);
                                        }
                                        if terminal_batch.is_none() {
                                            skip_send_results = true;
                                        }
                                        pending_terminal_batch = terminal_batch;
                                    }
                                }
                                pending_events.suppress_queued_commands();
                            }
                            Some(CommandExecutionResult {
                                command_id: u.id.clone(),
                                ok: false,
                                error: Some(
                                    if safety_aborted {
                                        "command cancelled by safety outcome"
                                    } else {
                                        "command cancelled"
                                    }
                                    .into(),
                                ),
                                output: None,
                                timing: None,
                            })
                        } else {
                            exec_res
                        }
                    };

                    let Some(mut res) = res else {
                        break;
                    };
                    if !res.ok {
                        if !owned_input_cancelled {
                            executor.cancel_owned_input().await;
                        }
                        if cmd.kind != CommandKind::Confirm {
                            batch_failed = true;
                            if !cancelled_active && let Err(err) = executor.release_all().await {
                                warn!("Failed to release held inputs after command failure: {err}");
                            }
                        }
                    }
                    let execution_ms =
                        res.timing.as_ref().map_or_else(|| start_at.elapsed().as_millis() as u64, |t| t.execution_ms);
                    let timing = build_command_timing(
                        &u.id,
                        capture_ntp_ms,
                        received_ntp_ms,
                        received_at,
                        start_at,
                        execution_ms,
                    );
                    log_command_timing(command_seq, &cmd.kind, res.ok, &timing);
                    if config.send_telemetry_reports
                        && let Some(record) = command_timing_record(command_seq, &timing)
                    {
                        timing_records.push(record);
                    }
                    res.timing = Some(timing);
                    config.command(command_seq, &cmd.kind, res.ok);
                    results.push(res);
                    if should_exit {
                        break;
                    }
                    if is_terminal {
                        info!(
                            command_kind = command_kind_label(&cmd.kind),
                            "Exiting Skydive session on terminal command"
                        );
                        should_exit = true;
                        break;
                    }
                }

                if !results.is_empty() && !skip_send_results {
                    send_command_results_fitted(session, batch_seq, results).await;
                }
                if config.send_telemetry_reports && !timing_records.is_empty() && !skip_send_results {
                    send_telemetry_report(session, timing_records).await;
                }
                if let Some(terminal_batch) = pending_terminal_batch {
                    acknowledge_terminal_batch(
                        session,
                        executor,
                        &mut stream_tracker,
                        &mut next_command_seq,
                        &config,
                        terminal_batch,
                    )
                    .await;
                }
                if should_exit {
                    break;
                }
            }
            QueuedEvent::Other(ServerEvent::ComputerLabelUpdated { title, .. }) => {
                if let Some(t) = title {
                    let safe = sanitize_terminal_text(&config.redactor.redact(&t));
                    println!("[status] {safe}");
                    overlay.set_status_label(Some(safe));
                }
            }
            QueuedEvent::Other(ServerEvent::ComputerSafetyFinished { outcome, explanation, .. }) => {
                println!("[safety] {:?}: {:?}", outcome, config.redactor.redact_opt(explanation.as_deref()));
                if outcome != SafetyOutcome::Allowed {
                    if let Err(err) = executor.release_all().await {
                        warn!("Failed to release held inputs on non-allowed safety outcome: {err}");
                    }
                    match drain_ready_transport_events(
                        session,
                        &config,
                        &mut audio,
                        &mut batch_seq_tracker,
                        &mut stream_tracker,
                        &mut pending_events,
                    )
                    .await
                    {
                        DrainOutcome::Continue { .. } => {}
                        DrainOutcome::Exit { terminal_batch, fatal_error } => {
                            if let Some(err) = fatal_error {
                                exit_result = Err(err);
                            }
                            if let Some(terminal_batch) = terminal_batch {
                                acknowledge_terminal_batch(
                                    session,
                                    executor,
                                    &mut stream_tracker,
                                    &mut next_command_seq,
                                    &config,
                                    terminal_batch,
                                )
                                .await;
                            }
                            break;
                        }
                    }
                    pending_events.suppress_queued_commands();
                }
            }
            QueuedEvent::Other(ServerEvent::Error { code, message }) => {
                let err = format_server_error(code.as_deref(), message.as_deref(), &config.redactor);
                eprintln!(
                    "[error {:?}] {:?}",
                    config.redactor.redact_opt(code.as_deref()),
                    config.redactor.redact_opt(message.as_deref())
                );
                warn!(event = "server_error", "Received fatal server error; tearing down session");
                exit_result = Err(err);
                break;
            }
            QueuedEvent::Other(ServerEvent::AudioClear {}) => {
                audio.notify_clear(session.audio_clear_epoch());
                debug!("Cleared audio playback buffer on server audio_clear");
            }
            QueuedEvent::Other(ServerEvent::SessionClosed { reason, message }) => {
                println!("[closed {:?}] {:?}", reason, config.redactor.redact_opt(message.as_deref()));
                break;
            }
            QueuedEvent::Other(other) => {
                debug!(event = server_event_kind(&other), "Received unhandled server event");
            }
        }
    }

    let teardown_err =
        teardown_session(session, executor, capture, audio, stdin_rx, stdin_handle, &config, Some(&mut pending_events))
            .await;
    if exit_result.is_ok()
        && let Some(err) = teardown_err
    {
        exit_result = Err(err);
    }
    exit_result
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
async fn run_managed_session<S, E, F>(
    session: &mut S,
    executor: &E,
    overlay: &OverlayState,
    initial_prompt: Option<String>,
    capture: Option<CaptureHandle>,
    stdin_handle: Option<StdinHandle>,
    frame_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
    stdin_rx: &mut mpsc::Receiver<StdinLine>,
    config: EventLoopConfig,
    shutdown: F,
) -> Result<()>
where
    S: SessionTransport,
    E: CommandRunner,
    F: Future<Output = ()>,
{
    run_managed_session_with_audio(
        session,
        executor,
        overlay,
        initial_prompt,
        capture,
        SessionAudio::disabled(),
        stdin_handle,
        frame_rx,
        stdin_rx,
        config,
        shutdown,
    )
    .await
}

pub async fn run_session(opts: RunOptions) -> Result<()> {
    run_with_hooks(opts, resolve_credentials(), None, async {
        let _ = tokio::signal::ctrl_c().await;
    })
    .await
}

pub async fn run_with_hooks(
    opts: RunOptions,
    credentials: impl Future<Output = Result<Credentials, AuthError>>,
    hooks: Option<SessionHooks>,
    shutdown: impl Future<Output = ()>,
) -> Result<()> {
    tokio::pin!(shutdown);
    let creds = tokio::select! {
        biased;
        _ = &mut shutdown => return Ok(()),
        result = credentials => result?,
    };
    info!(auth_source = ?creds.source, has_account_id = creds.account_id.is_some(), "Authenticated ({creds})");

    let target = tokio::select! {
        biased;
        _ = &mut shutdown => return Ok(()),
        result = resolve_session_target(&creds, opts.signaling_url, opts.backend_url.as_deref(), opts.no_discovery, opts.model) => result?,
    };

    let detected_backend = (!opts.dry_run).then(|| detect_input_backend(detect_display_server()));
    let primary = if opts.dry_run && opts.no_video {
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
    } else if let Some(backend) = detected_backend {
        list_displays_detailed()?.primary_for_input_backend(backend)?
    } else {
        primary_display().context("video requires a real display, use --no-video for a headless dry run")?
    };
    let overlay = hooks.as_ref().map(|hooks| hooks.overlay.clone()).unwrap_or_default();
    let executor = DesktopCommandExecutor::new(
        ExecutorConfig { dry_run: opts.dry_run, display: primary.clone(), force_backend: detected_backend },
        Arc::clone(&overlay),
    )?;

    info!(
        display_width = primary.width,
        display_height = primary.height,
        input_backend = ?executor.backend(),
        dry_run = opts.dry_run,
        "Initialized platform executor"
    );

    if let Some(hooks) = &hooks {
        (hooks.observe)(SessionEvent::Target {
            width: primary.width,
            height: primary.height,
            backend: executor.backend(),
        });
    }

    let mut peer = PeerConfig::default();
    if let Some(ice_servers) = opts.ice_servers {
        peer.ice_servers = ice_servers;
    }
    let cfg = SessionConfig {
        signaling_url: target.signaling_url,
        peer,
        model: target.model,
        reasoning_effort: opts.reasoning_effort,
        enable_audio: !opts.no_audio,
        enable_ink: true,
        enable_inspect: true,
        ..Default::default()
    };

    let (frame_tx, mut frame_rx) = mpsc::channel(4);
    let fps = opts.fps.max(1);
    let startup = connect_with_capture(
        opts.no_video,
        Duration::from_secs_f64(1.0 / f64::from(fps)),
        frame_tx,
        move |cancel| SessionCapture::open(primary, opts.max_width, fps, cancel),
        async |shutdown| {
            SkydiveSession::connect_cancellable(&creds, cfg, shutdown)
                .await
                .map_err(|err| format_connect_error(&err, &creds))
        },
        shutdown.as_mut(),
    )
    .await;
    let (mut session, capture) = match startup {
        Ok(Some(connected)) => connected,
        other => {
            if let Err(err) = executor.shutdown().await {
                warn!("Failed to shut down input after interrupted startup: {err}");
            }
            return other.map(|_| ());
        }
    };
    let startup_timing = session.startup_timing.clone();
    println!("Connected to Skydive session {}", creds.redact(&session.session_id));
    let redactor = TokenRedactor(Some(creds));

    let negotiated_audio = session.negotiated_audio();
    if opts.no_audio {
        info!("Audio disabled (--no-audio); skipping audio devices and WebRTC audio track");
    } else if !negotiated_audio.send && !negotiated_audio.recv {
        info!("Remote SDP answer rejected audio; skipping audio capture and playback devices");
    } else {
        if !negotiated_audio.send {
            info!("Remote SDP answer does not accept outbound audio; skipping microphone capture");
        }
        if !negotiated_audio.recv {
            info!("Remote SDP answer does not offer inbound audio; skipping speaker playback");
        }
    }

    let clear_epoch_atomic = session.audio_clear_epoch_atomic();
    let audio = start_session_audio_with(
        !opts.no_audio && negotiated_audio.send,
        !opts.no_audio && negotiated_audio.recv,
        session.take_audio_receiver(),
        session.audio_clear_watcher(),
        move |cancel| {
            AudioCaptureStream::start_default_cancellable(cancel).map(|(stream, rx)| {
                let format = stream.format().clone();
                (stream, rx, format)
            })
        },
        move |cancel| {
            AudioPlaybackSink::start_cancellable(
                opendyv_platform::AudioPlaybackConfig {
                    external_clear_epoch: Some(clear_epoch_atomic),
                    ..opendyv_platform::AudioPlaybackConfig::default()
                },
                cancel,
            )
            .map(|sink| {
                let format = sink.format().clone();
                (sink, format)
            })
        },
    );

    let (mut stdin_rx, stdin_handle, interactive_stdin, observe) = if let Some(hooks) = hooks {
        (hooks.input, None, false, Some(hooks.observe))
    } else {
        let (stdin_tx, stdin_rx) = mpsc::channel(MAX_PENDING_STDIN);
        let stdin_handle = match StdinHandle::spawn_stdio(stdin_tx) {
            Ok(handle) => Some(handle),
            Err(err) => {
                warn!("Failed to spawn stdin reader ({err}); continuing without stdin");
                None
            }
        };
        println!("Type a prompt and press Enter (or Ctrl-C to stop):");
        (stdin_rx, stdin_handle, std::io::stdin().is_terminal(), None)
    };

    let loop_config = EventLoopConfig {
        observe,
        dry_run: opts.dry_run,
        interactive_stdin,
        send_telemetry_reports: opts.send_telemetry_reports,
        startup_timing: Some(startup_timing),
        redactor,
        #[cfg(test)]
        confirm_observer: None,
    };

    run_managed_session_with_audio(
        &mut session,
        &executor,
        &overlay,
        opts.initial_prompt,
        capture,
        audio,
        stdin_handle,
        &mut frame_rx,
        &mut stdin_rx,
        loop_config,
        shutdown,
    )
    .await
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use opendyv_auth::{AuthSource, Credentials};
    use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
    use opendyv_protocol::{CloseReason, CommandUpdate, parse_dsl_line};
    use tokio::sync::oneshot;
    use tracing_subscriber::fmt::MakeWriter;

    use super::*;

    struct FakeSession {
        events: mpsc::Receiver<ServerEvent>,
        closed_rx: watch::Receiver<bool>,
        audio_clear_tx: watch::Sender<u64>,
        sent_results: Mutex<Vec<(Option<u64>, Vec<CommandExecutionResult>)>>,
        sent_nacks: Mutex<Vec<(Option<u64>, String)>>,
        sent_events: Mutex<Vec<ClientEvent>>,
        sent_texts: Mutex<Vec<String>>,
        sent_audio: Arc<Mutex<Vec<EncodedAudioFrame>>>,
        disconnect_diagnostics: Mutex<VecDeque<ServerEvent>>,
        results_count_tx: watch::Sender<usize>,
        events_count_tx: watch::Sender<usize>,
        audio_count_tx: watch::Sender<usize>,
        audio_send_entered_tx: Mutex<Option<oneshot::Sender<()>>>,
        audio_send_release_rx: Mutex<Option<oneshot::Receiver<()>>>,
        event_send_release_rx: Mutex<Option<oneshot::Receiver<()>>>,
        writes: Mutex<Vec<&'static str>>,
        fail_first_frame: bool,
        stall_first_frame: bool,
        fail_send_text: AtomicBool,
        close_calls: AtomicUsize,
    }

    impl FakeSession {
        fn new(events: mpsc::Receiver<ServerEvent>) -> (Self, watch::Sender<bool>) {
            let (closed_tx, closed_rx) = watch::channel(false);
            let (audio_clear_tx, _) = watch::channel(0);
            let (results_count_tx, _) = watch::channel(0);
            let (events_count_tx, _) = watch::channel(0);
            let (audio_count_tx, _) = watch::channel(0);
            (
                Self {
                    events,
                    closed_rx,
                    audio_clear_tx,
                    sent_results: Mutex::new(Vec::new()),
                    sent_nacks: Mutex::new(Vec::new()),
                    sent_events: Mutex::new(Vec::new()),
                    sent_texts: Mutex::new(Vec::new()),
                    sent_audio: Arc::default(),
                    disconnect_diagnostics: Mutex::new(VecDeque::new()),
                    results_count_tx,
                    events_count_tx,
                    audio_count_tx,
                    audio_send_entered_tx: Mutex::new(None),
                    audio_send_release_rx: Mutex::new(None),
                    event_send_release_rx: Mutex::new(None),
                    writes: Mutex::new(Vec::new()),
                    fail_first_frame: false,
                    stall_first_frame: false,
                    fail_send_text: AtomicBool::new(false),
                    close_calls: AtomicUsize::new(0),
                },
                closed_tx,
            )
        }

        fn results_watcher(&self) -> watch::Receiver<usize> {
            self.results_count_tx.subscribe()
        }

        fn events_watcher(&self) -> watch::Receiver<usize> {
            self.events_count_tx.subscribe()
        }

        fn audio_watcher(&self) -> watch::Receiver<usize> {
            self.audio_count_tx.subscribe()
        }

        fn audio_clear_watcher(&self) -> watch::Receiver<u64> {
            self.audio_clear_tx.subscribe()
        }
    }

    fn close_after_results(ev_tx: mpsc::Sender<ServerEvent>, mut rx: watch::Receiver<usize>, count: usize) {
        tokio::spawn(async move {
            let _ = rx.wait_for(|&n| n >= count).await;
            let _ =
                ev_tx.send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None }).await;
        });
    }

    fn close_after_events(ev_tx: mpsc::Sender<ServerEvent>, mut rx: watch::Receiver<usize>, count: usize) {
        tokio::spawn(async move {
            let _ = rx.wait_for(|&n| n >= count).await;
            let _ =
                ev_tx.send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None }).await;
        });
    }

    impl SessionTransport for FakeSession {
        async fn next_event(&mut self) -> Option<ServerEvent> {
            let ev = self.events.recv().await;
            if matches!(ev, Some(ServerEvent::AudioClear {})) {
                self.audio_clear_tx.send_modify(|epoch| *epoch = epoch.saturating_add(1));
            }
            ev
        }

        fn try_next_disconnect_diagnostic(&mut self) -> Option<ServerEvent> {
            self.disconnect_diagnostics.lock().unwrap().pop_front()
        }

        fn closed_watcher(&self) -> watch::Receiver<bool> {
            self.closed_rx.clone()
        }

        async fn push_video_frame(&self, _frame: EncodedVideoFrame) -> Result<()> {
            self.writes.lock().unwrap().push("video");
            if self.stall_first_frame {
                return std::future::pending().await;
            }
            if self.fail_first_frame {
                bail!("simulated video failure");
            }
            Ok(())
        }

        fn push_audio_frame(&self, frame: EncodedAudioFrame) -> impl Future<Output = Result<()>> + Send + 'static {
            let entered = self.audio_send_entered_tx.lock().unwrap().take();
            let gate = self.audio_send_release_rx.lock().unwrap().take();
            let sent = Arc::clone(&self.sent_audio);
            let count = self.audio_count_tx.clone();
            async move {
                if let Some(tx) = entered {
                    let _ = tx.send(());
                }
                if let Some(rx) = gate {
                    let _ = rx.await;
                }
                let mut guard = sent.lock().unwrap();
                guard.push(frame);
                count.send_replace(guard.len());
                Ok(())
            }
        }

        async fn clear_audio(&self) -> Result<()> {
            self.audio_clear_tx.send_modify(|epoch| *epoch = epoch.saturating_add(1));
            self.send_event(&ClientEvent::AudioClear {}).await
        }

        fn audio_clear_epoch(&self) -> u64 {
            *self.audio_clear_tx.borrow()
        }

        async fn send_text(&self, text: String) -> Result<()> {
            self.writes.lock().unwrap().push("prompt");
            if self.fail_send_text.load(Ordering::SeqCst) {
                anyhow::bail!("simulated send_text failure");
            }
            self.sent_texts.lock().unwrap().push(text);
            Ok(())
        }

        async fn send_event(&self, ev: &ClientEvent) -> Result<()> {
            let _ = ev.to_wire_bytes()?;
            let len = {
                let mut guard = self.sent_events.lock().unwrap();
                guard.push(ev.clone());
                guard.len()
            };
            self.events_count_tx.send_replace(len);
            let gate = self.event_send_release_rx.lock().unwrap().take();
            if let Some(release) = gate {
                let _ = release.await;
            }
            Ok(())
        }

        async fn send_command_results(
            &self,
            batch_seq: Option<u64>,
            results: Vec<CommandExecutionResult>,
        ) -> Result<()> {
            let _ = ClientEvent::ComputerCommandResults { batch_seq, results: results.clone() }.to_wire_bytes()?;
            let len = {
                let mut guard = self.sent_results.lock().unwrap();
                guard.push((batch_seq, results));
                guard.len()
            };
            self.results_count_tx.send_replace(len);
            Ok(())
        }

        async fn send_nack(&self, batch_seq: Option<u64>, reason: String) -> Result<()> {
            self.sent_nacks.lock().unwrap().push((batch_seq, reason));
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
        executed_ids: Mutex<Vec<String>>,
        release_calls: AtomicUsize,
        cancel_owned_calls: AtomicUsize,
        cancel_signals_observed: AtomicUsize,
    }

    impl CommandRunner for FakeRunner {
        async fn execute_cancellable(
            &self,
            command_id: &str,
            cmd: &CommandBody,
            cancellation: Option<&watch::Receiver<bool>>,
        ) -> CommandExecutionResult {
            self.executed.lock().unwrap().push(cmd.kind.clone());
            self.executed_ids.lock().unwrap().push(command_id.to_string());
            if cmd.kind == CommandKind::Sleep {
                let sleep = tokio::time::sleep(Duration::from_millis(cmd.ms.unwrap_or(50)));
                if let Some(cancel) = cancellation {
                    let mut rx = cancel.clone();
                    tokio::select! {
                        biased;
                        _ = rx.wait_for(|v| *v) => {
                            self.cancel_signals_observed.fetch_add(1, Ordering::SeqCst);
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
                output: (cmd.kind == CommandKind::Inspect).then(|| "display=1280x720 os=linux".into()),
                timing: None,
            }
        }

        async fn cancel_owned_input(&self) {
            self.cancel_owned_calls.fetch_add(1, Ordering::SeqCst);
        }

        async fn release_all(&self) -> Result<(), PlatformError> {
            self.release_calls.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    async fn run_event_loop<S, E, F>(
        session: &mut S,
        executor: &E,
        overlay: &OverlayState,
        frame_rx: &mut mpsc::Receiver<EncodedVideoFrame>,
        stdin_rx: &mut mpsc::Receiver<StdinLine>,
        shutdown: F,
    ) -> Result<()>
    where
        S: SessionTransport,
        E: CommandRunner,
        F: Future<Output = ()>,
    {
        run_event_loop_with_config(
            session,
            executor,
            overlay,
            None,
            None,
            frame_rx,
            stdin_rx,
            EventLoopConfig::default(),
            shutdown,
        )
        .await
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

    fn ready_update_with_ntp(id: &str, cmd: CommandBody, capture_ntp_ms: Option<u64>) -> CommandUpdate {
        CommandUpdate { input_video_capture_ntp_ms: capture_ntp_ms, ..ready_update(id, cmd) }
    }

    fn stream_update(op: CommandUpdateOp, id: &str) -> CommandUpdate {
        CommandUpdate {
            id: id.into(),
            op,
            input_video_capture_ntp_ms: None,
            command: None,
            preview: None,
            append: None,
            field: None,
            command_type: None,
        }
    }

    #[derive(Clone, Default)]
    struct LogBuffer(Arc<Mutex<Vec<u8>>>);

    impl LogBuffer {
        fn contents(&self) -> String {
            String::from_utf8_lossy(&self.0.lock().unwrap()).into_owned()
        }
    }

    thread_local! {
        static TEST_LOG_BUFFER: std::cell::RefCell<Option<LogBuffer>> = const { std::cell::RefCell::new(None) };
    }

    struct ThreadLocalLogWriter(Option<Arc<Mutex<Vec<u8>>>>);

    impl io::Write for ThreadLocalLogWriter {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            if let Some(target) = &self.0 {
                target.lock().unwrap().extend_from_slice(buf);
            }
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[derive(Clone, Copy)]
    struct ThreadLocalMakeWriter;

    impl<'a> MakeWriter<'a> for ThreadLocalMakeWriter {
        type Writer = ThreadLocalLogWriter;

        fn make_writer(&'a self) -> Self::Writer {
            let target = TEST_LOG_BUFFER.with(|slot| slot.borrow().as_ref().map(|b| Arc::clone(&b.0)));
            ThreadLocalLogWriter(target)
        }
    }

    struct LogCaptureGuard;

    impl LogCaptureGuard {
        fn start() -> (Self, LogBuffer) {
            static INIT: std::sync::Once = std::sync::Once::new();
            INIT.call_once(|| {
                let subscriber = tracing_subscriber::fmt()
                    .with_max_level(tracing::Level::DEBUG)
                    .with_ansi(false)
                    .with_writer(ThreadLocalMakeWriter)
                    .finish();
                let _ = tracing::subscriber::set_global_default(subscriber);
                tracing::callsite::rebuild_interest_cache();
            });
            let buf = LogBuffer::default();
            TEST_LOG_BUFFER.with(|slot| {
                *slot.borrow_mut() = Some(buf.clone());
            });
            (Self, buf)
        }
    }

    impl Drop for LogCaptureGuard {
        fn drop(&mut self) {
            TEST_LOG_BUFFER.with(|slot| {
                *slot.borrow_mut() = None;
            });
        }
    }

    struct ProbeCapture {
        finished: Arc<AtomicBool>,
        stopped: bool,
        fail: bool,
    }

    impl ProbeCapture {
        fn new(finished: Arc<AtomicBool>) -> Self {
            Self { finished, stopped: false, fail: false }
        }
    }

    impl ScreenCapturer for ProbeCapture {
        fn frame(&mut self, _: &AtomicBool) -> Result<EncodedVideoFrame, PlatformError> {
            if self.fail {
                return Err(PlatformError::Capture("portal closed".into()));
            }
            Ok(EncodedVideoFrame {
                annex_b: vec![0, 0, 0, 1, 0x67].into(),
                width: 64,
                height: 64,
                is_keyframe: true,
                captured_at: Instant::now(),
                duration: Duration::from_millis(250),
            })
        }

        fn stop(&mut self) {
            self.stopped = true;
        }
    }

    impl Drop for ProbeCapture {
        fn drop(&mut self) {
            self.finished.store(self.stopped, Ordering::Release);
        }
    }

    async fn spawn_slow_capture_probe(frame_tx: mpsc::Sender<EncodedVideoFrame>) -> (CaptureHandle, Arc<AtomicBool>) {
        let finished = Arc::new(AtomicBool::new(false));
        let probe = ProbeCapture::new(Arc::clone(&finished));
        let (handle, ready) = CaptureHandle::spawn(Duration::from_secs(30), frame_tx, move |_| Ok(probe)).unwrap();
        ready.await.unwrap();
        handle.start();
        (handle, finished)
    }

    #[tokio::test]
    async fn startup_requires_capture_before_connect_unless_no_video() {
        for no_video in [true, false] {
            let (frames, _rx) = mpsc::channel(1);
            let connected = AtomicBool::new(false);
            let result = connect_with_capture(
                no_video,
                Duration::from_secs(1),
                frames,
                move |_| {
                    assert!(!no_video);
                    Err::<ProbeCapture, _>(PlatformError::Capture("consent denied".into()))
                },
                async |_| {
                    connected.store(true, Ordering::Release);
                    Ok(Some(()))
                },
                std::future::pending(),
            )
            .await;
            assert_eq!(connected.load(Ordering::Acquire), no_video);
            if no_video {
                assert!(matches!(result, Ok(Some(((), None)))));
            } else {
                let error = format!("{:#}", result.err().unwrap());
                assert!(error.contains("consent denied") && error.contains("--no-video"), "{error}");
            }
        }
    }

    #[tokio::test]
    async fn capture_stays_idle_and_joins_on_connection_failure_or_shutdown() {
        for fail in [true, false] {
            let (frames, mut rx) = mpsc::channel(1);
            let (stop, stopped) = oneshot::channel();
            let finished = Arc::new(AtomicBool::new(false));
            let probe = ProbeCapture::new(Arc::clone(&finished));
            let result = connect_with_capture(
                false,
                Duration::from_secs(1),
                frames,
                move |_| Ok(probe),
                async |cancel| {
                    assert!(rx.is_empty());
                    if fail {
                        bail!("connect failed");
                    }
                    stop.send(()).unwrap();
                    cancel.await;
                    Ok(None::<()>)
                },
                async { stopped.await.unwrap() },
            )
            .await;
            assert!(finished.load(Ordering::Acquire));
            assert!(rx.recv().await.is_none());
            if fail {
                assert_eq!(result.err().unwrap().to_string(), "connect failed");
            } else {
                assert!(matches!(result, Ok(None)));
            }
        }
    }

    #[tokio::test]
    async fn dropping_session_during_connect_joins_capture_on_current_thread_runtime() {
        let (frames, _rx) = mpsc::channel(1);
        let finished = Arc::new(AtomicBool::new(false));
        let probe = ProbeCapture::new(Arc::clone(&finished));
        let (started, connected) = oneshot::channel();
        let mut startup = Box::pin(connect_with_capture(
            false,
            Duration::from_secs(1),
            frames,
            move |_| Ok(probe),
            async |_| {
                started.send(()).unwrap();
                std::future::pending::<Result<Option<()>>>().await
            },
            std::future::pending(),
        ));
        tokio::select! {
            _ = &mut startup => panic!("unexpected startup completion"),
            result = connected => result.unwrap(),
        }
        drop(startup);
        assert!(finished.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn cancelling_the_join_still_waits_for_capture_to_stop() {
        let (frame_tx, mut frames) = mpsc::channel(1);
        let (capture, finished) = spawn_slow_capture_probe(frame_tx).await;
        frames.recv().await.unwrap();
        let mut join = Box::pin(capture.stop_and_join());
        tokio::select! {
            biased;
            result = &mut join => result.unwrap(),
            _ = std::future::ready(()) => {},
        }
        drop(join);
        assert!(finished.load(Ordering::Acquire));
    }

    #[tokio::test]
    async fn local_quit_and_capture_failure_wake_the_runner_and_join_before_return() {
        for (mode, queued) in
            [("/quit", 0), ("/exit", 0), ("/quit", MAX_PENDING_STDIN), ("/exit", MAX_PENDING_STDIN + 1), ("failure", 0)]
        {
            let (frames, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(queued + 1);
            let (_events_tx, events) = mpsc::channel(1);
            let (mut session, _closed) = FakeSession::new(events);
            let finished = Arc::new(AtomicBool::new(false));
            let mut probe = ProbeCapture::new(Arc::clone(&finished));
            probe.fail = mode == "failure";
            let (_, capture) = connect_with_capture(
                false,
                Duration::from_secs(1),
                frames,
                move |_| Ok(probe),
                async |_| Ok(Some(())),
                std::future::pending(),
            )
            .await
            .unwrap()
            .unwrap();
            if mode != "failure" {
                frame_rx.recv().await.unwrap();
                for _ in 0..queued {
                    stdin_tx.send(StdinLine::now("deferred")).await.unwrap();
                }
                stdin_tx.send(StdinLine::now(mode)).await.unwrap();
            }
            let runner = FakeRunner::default();
            let start = Instant::now();
            let result = tokio::time::timeout(
                Duration::from_secs(2),
                run_managed_session(
                    &mut session,
                    &runner,
                    &OverlayState::new(),
                    Some("prompt".to_string()),
                    capture,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig::default(),
                    std::future::pending(),
                ),
            )
            .await
            .unwrap();
            assert!(finished.load(Ordering::Acquire), "{mode}");
            assert_eq!(runner.release_calls.load(Ordering::Acquire), 1);
            assert_eq!(session.close_calls.load(Ordering::Acquire), 1);
            if mode == "failure" {
                assert!(result.unwrap_err().to_string().contains("portal closed"));
                assert!(session.sent_texts.lock().unwrap().is_empty());
            } else {
                result.unwrap();
                assert!(session.writes.lock().unwrap().is_empty(), "{mode} after {queued} lines");
                assert!(start.elapsed() < Duration::from_millis(200), "{mode} took {:?}", start.elapsed());
            }
        }
    }

    #[test]
    fn session_capture_rejects_geometry_drift() {
        let expected = DisplayInfo {
            id: 2,
            name: "test".into(),
            x: -1280,
            y: 0,
            width: 1280,
            height: 720,
            scale_factor: 1.0,
            is_primary: true,
        };
        SessionCapture::check_display(&expected, &expected).unwrap();
        for changed in [
            DisplayInfo { id: 3, ..expected.clone() },
            DisplayInfo { x: 0, ..expected.clone() },
            DisplayInfo { scale_factor: 2.0, ..expected.clone() },
        ] {
            assert!(SessionCapture::check_display(&expected, &changed).is_err());
        }
    }

    fn synthetic_creds() -> Credentials {
        Credentials {
            access_token: "synthetic-secret-token-value".into(),
            account_id: Some("acct-synthetic".into()),
            source: AuthSource::EnvVar,
        }
    }

    fn dry_run_executor(overlay: Arc<OverlayState>) -> DesktopCommandExecutor {
        DesktopCommandExecutor::new(
            ExecutorConfig {
                dry_run: true,
                display: DisplayInfo {
                    id: 0,
                    name: "Synthetic".into(),
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                    scale_factor: 1.0,
                    is_primary: true,
                },
                force_backend: None,
            },
            overlay,
        )
        .unwrap()
    }

    async fn connect_mock_lab(peer: MockPeer) -> (MockServer, MockPeer, SkydiveSession) {
        let config = MockConfig { answerer: Arc::new(peer.clone()), ..MockConfig::default() };
        let server = MockServer::start(config).await.unwrap();
        let session_cfg = SessionConfig {
            signaling_url: Some(server.signaling_url()),
            peer: PeerConfig { ice_servers: vec![], loopback_only: true, ..PeerConfig::default() },
            session_created_timeout: Duration::from_secs(10),
            ..SessionConfig::default()
        };
        let session = SkydiveSession::connect(&synthetic_creds(), session_cfg).await.unwrap();
        (server, peer, session)
    }

    #[tokio::test]
    async fn cancelling_before_session_created_closes_the_handshake_peer() {
        let peer = MockPeer::with_open_script(vec![]);
        let config = MockConfig { answerer: Arc::new(peer.clone()), ..MockConfig::default() };
        let server = MockServer::start(config).await.unwrap();
        let cfg = SessionConfig {
            signaling_url: Some(server.signaling_url()),
            peer: PeerConfig { ice_servers: vec![], loopback_only: true, ..PeerConfig::default() },
            ..SessionConfig::default()
        };
        let result = SkydiveSession::connect_cancellable(&synthetic_creds(), cfg, async {
            peer.wait_until(Duration::from_secs(10), |o| o.channel_opened).await.unwrap();
        })
        .await
        .unwrap();
        assert!(result.is_none());
        peer.wait_until(Duration::from_secs(5), |o| o.channel_closed).await.unwrap();
        peer.shutdown().await;
        server.shutdown().await;
    }

    #[test]
    fn pending_events_enforces_count_and_byte_caps() {
        let mut pending = PendingEvents::new();
        for i in 0..MAX_PENDING_EVENTS {
            assert!(pending.push_event(ServerEvent::InputAccepted {
                client_event_id: Some(format!("e{i}")),
                submission_id: None,
            }));
        }
        assert!(
            !pending.push_event(ServerEvent::InputAccepted {
                client_event_id: Some("overflow".into()),
                submission_id: None,
            })
        );
        assert!(pending.pop_front().is_some());

        let huge = ServerEvent::InputAccepted {
            client_event_id: Some("x".repeat(MAX_PENDING_EVENT_BYTES)),
            submission_id: None,
        };
        assert!(!pending.push_event(huge));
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
        .await
        .unwrap();

        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn releases_held_inputs_on_quit_command() {
        for cmd in ["/quit", "/exit"] {
            let (_ev_tx, ev_rx) = mpsc::channel(4);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(2);

            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            stdin_tx.send(StdinLine::now(cmd)).await.unwrap();
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending())
                .await
                .unwrap();

            assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1, "{cmd}");
            assert_eq!(session.close_calls.load(Ordering::SeqCst), 1, "{cmd}");
        }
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
        run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending())
            .await
            .unwrap();

        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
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

            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending())
                .await
                .unwrap();

            assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Hold, terminal]);
            assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
            assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, Some(7));
            assert_eq!(sent[0].1.len(), 2);
            assert!(sent[0].1.iter().all(|r| r.timing.is_some()));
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
            let _ = stdin_tx.send(StdinLine::now("/quit")).await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()),
        )
        .await
        .expect("event loop should exit promptly on /quit during batch sleep")
        .unwrap();

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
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
        .expect("event loop should exit promptly on SessionClosed during batch sleep")
        .unwrap();

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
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
            let _ = ev_tx
                .send(ServerEvent::InputAccepted { client_event_id: Some("noise".into()), submission_id: None })
                .await;
            let _ = closed_tx.send(true);
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()),
        )
        .await
        .expect("event loop should exit promptly on transport close")
        .unwrap();

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn terminal_stop_batch_exits_and_preserves_prior_completed_results() {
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
                    ready_update("c0", parse_dsl_line("move 1,2").unwrap()),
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
                    .send(ServerEvent::InputAccepted {
                        client_event_id: Some(format!("noise-{i}")),
                        submission_id: None,
                    })
                    .await;
            }
            let _ = ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(15),
                    updates: vec![
                        ready_update("c3", CommandBody::empty(CommandKind::Stop)),
                        ready_update("c4", parse_dsl_line("click").unwrap()),
                    ],
                })
                .await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()),
        )
        .await
        .expect("terminal Stop batch must exit even when deferred queue is full")
        .unwrap();

        // c0 completed, c1 interrupted, c2 and c4 never ran, c3 (Stop) acknowledged.
        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["c0", "c1", "c3"]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
        let sent = session.sent_results.lock().unwrap();
        assert_eq!(sent.len(), 2, "{sent:?}");
        assert_eq!(sent[0].0, Some(14));
        assert_eq!(sent[0].1.len(), 1);
        assert_eq!(sent[0].1[0].command_id, "c0");
        assert_eq!(sent[1].0, Some(15));
        assert_eq!(sent[1].1.len(), 1);
        assert_eq!(sent[1].1[0].command_id, "c3");
        assert!(sent[1].1[0].ok);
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
        .expect("session should finish active batch then exit on SessionClosed")
        .unwrap();

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep, CommandKind::Click]);
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn tracks_stream_lifecycle_and_skips_cancelled_commands() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        let capture_ntp = now_ntp_ms().saturating_sub(75);
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![
                    CommandUpdate {
                        input_video_capture_ntp_ms: Some(capture_ntp),
                        command_type: Some("move".into()),
                        preview: Some("move 10,20".into()),
                        ..stream_update(CommandUpdateOp::Begin, "c1")
                    },
                    CommandUpdate {
                        append: Some("0".into()),
                        field: Some("x".into()),
                        ..stream_update(CommandUpdateOp::Delta, "c1")
                    },
                    stream_update(CommandUpdateOp::Begin, "c2"),
                    stream_update(CommandUpdateOp::Cancelled, "c2"),
                ],
            })
            .await
            .unwrap();
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(2),
                updates: vec![
                    ready_update("c1", parse_dsl_line("move 10,20").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                    ready_update("c3", parse_dsl_line("press enter").unwrap()),
                    stream_update(CommandUpdateOp::Cancelled, "c3"),
                ],
            })
            .await
            .unwrap();
        close_after_results(ev_tx, session.results_watcher(), 1);

        run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending())
            .await
            .unwrap();

        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["c1"]);
        let sent = session.sent_results.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, Some(2));
        assert_eq!(sent[0].1.len(), 1);
        let timing = sent[0].1[0].timing.as_ref().expect("timing should be populated");
        assert_eq!(timing.input_video_capture_ntp_ms, Some(capture_ntp));
        assert!(timing.capture_to_ready_ms.is_some_and(|ms| ms >= 50));
    }

    #[tokio::test]
    async fn cancelled_confirm_in_same_or_prior_batch_suppresses_guarded_input() {
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        // Same-batch Cancelled for Confirm must still suppress subsequent Click!
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![
                    ready_update("cf1", parse_dsl_line("confirm Delete?").unwrap()),
                    ready_update("click1", parse_dsl_line("click").unwrap()),
                    stream_update(CommandUpdateOp::Cancelled, "cf1"),
                ],
            })
            .await
            .unwrap();
        // Prior-batch Cancelled for Confirm must also suppress subsequent Click!
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(2),
                updates: vec![stream_update(CommandUpdateOp::Cancelled, "cf2")],
            })
            .await
            .unwrap();
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(3),
                updates: vec![
                    ready_update("cf2", parse_dsl_line("confirm Delete again?").unwrap()),
                    ready_update("click2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();
        close_after_results(ev_tx, session.results_watcher(), 2);

        run_event_loop_with_config(
            &mut session,
            &runner,
            &overlay,
            None,
            None,
            &mut frame_rx,
            &mut stdin_rx,
            EventLoopConfig { interactive_stdin: true, ..Default::default() },
            std::future::pending(),
        )
        .await
        .unwrap();

        assert!(runner.executed.lock().unwrap().is_empty(), "guarded clicks must never run");
        let sent = session.sent_results.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert!(!sent[0].1[0].ok);
        assert_eq!(sent[0].1[0].output.as_deref(), Some("confirmation_cancelled"));
        assert!(!sent[1].1[0].ok);
        assert_eq!(sent[1].1[0].output.as_deref(), Some("confirmation_cancelled"));
    }

    #[tokio::test]
    async fn nacks_stale_duplicate_and_conflicting_batch_seq_without_executing() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);

        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(5),
                updates: vec![ready_update("c5", parse_dsl_line("move 1,2").unwrap())],
            })
            .await
            .unwrap();
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(5),
                updates: vec![ready_update("c5-dup", parse_dsl_line("click").unwrap())],
            })
            .await
            .unwrap();
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(3),
                updates: vec![ready_update("c3-stale", CommandBody::empty(CommandKind::Stop))],
            })
            .await
            .unwrap();
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: None,
                updates: vec![ready_update("c-none", parse_dsl_line("click").unwrap())],
            })
            .await
            .unwrap();
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(6),
                updates: vec![ready_update("c6", parse_dsl_line("press enter").unwrap())],
            })
            .await
            .unwrap();
        close_after_results(ev_tx, session.results_watcher(), 2);

        run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending())
            .await
            .unwrap();

        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["c5", "c6"]);
        let nacks = session.sent_nacks.lock().unwrap();
        assert_eq!(nacks.len(), 3, "{nacks:?}");
        assert_eq!(nacks[0].0, Some(5));
        assert!(nacks[0].1.contains("duplicate"));
        assert_eq!(nacks[1].0, Some(3));
        assert!(nacks[1].1.contains("stale"));
        assert_eq!(nacks[2].0, None);
        assert!(nacks[2].1.contains("missing"));
    }

    #[tokio::test]
    async fn confirm_binds_reply_to_prompt_challenge_and_rejects_pre_prompt_or_mismatched_input() {
        // 1. Pre-buffered input, bare "yes", and wrong challenge must NOT approve confirm #1;
        //    only fresh "y <challenge>" sent after the prompt approves it.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
            let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            stdin_tx.send(StdinLine { text: "y 1".into(), received_at: Instant::now() }).await.unwrap();
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf1", parse_dsl_line("confirm Run action?").unwrap()),
                        ready_update("c2", parse_dsl_line("click").unwrap()),
                    ],
                })
                .await
                .unwrap();

            tokio::spawn(async move {
                let challenge = challenge_rx.recv().await.unwrap();
                let _ = stdin_tx.send(StdinLine::now("yes")).await;
                let _ = stdin_tx.send(StdinLine::now("y 000000")).await;
                let _ = stdin_tx.send(StdinLine::now(format!("y {challenge}"))).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await;
            });

            run_event_loop_with_config(
                &mut session,
                &runner,
                &overlay,
                None,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig { interactive_stdin: true, confirm_observer: Some(challenge_tx), ..Default::default() },
                std::future::pending(),
            )
            .await
            .unwrap();

            assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["c2"]);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert!(sent[0].1[0].ok);
            assert_eq!(sent[0].1[0].output.as_deref(), Some("confirmed"));
        }

        // 2. Late approval for retired confirm #1 must NOT approve confirm #2!
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
            let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf1", parse_dsl_line("confirm First?").unwrap()),
                        ready_update("c1", parse_dsl_line("move 1,1").unwrap()),
                    ],
                })
                .await
                .unwrap();

            tokio::spawn(async move {
                let first = challenge_rx.recv().await.unwrap();
                let _ = stdin_tx.send(StdinLine::now(format!("y {first}"))).await;
                tokio::time::sleep(Duration::from_millis(15)).await;
                let _ = ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(2),
                        updates: vec![
                            ready_update("cf2", parse_dsl_line("confirm Second?").unwrap()),
                            ready_update("c2", parse_dsl_line("click").unwrap()),
                        ],
                    })
                    .await;
                let second = challenge_rx.recv().await.unwrap();
                assert_ne!(first, second);
                let _ = stdin_tx.send(StdinLine::now(format!("y {first}"))).await;
                let _ = stdin_tx.send(StdinLine::now("n")).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await;
            });

            run_event_loop_with_config(
                &mut session,
                &runner,
                &overlay,
                None,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig { interactive_stdin: true, confirm_observer: Some(challenge_tx), ..Default::default() },
                std::future::pending(),
            )
            .await
            .unwrap();

            assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["c1"]);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 2);
            assert!(sent[0].1[0].ok);
            assert!(!sent[1].1[0].ok);
            assert_eq!(sent[1].1[0].output.as_deref(), Some("denied"));
        }
    }

    #[tokio::test]
    async fn denied_or_cancelled_confirm_suppresses_deferred_continuation_batch() {
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![ready_update("cf1", parse_dsl_line("confirm Proceed?").unwrap())],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            // Continuation batch arrives while confirmation is still pending.
            let _ = ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(2),
                    updates: vec![ready_update("deferred-click", parse_dsl_line("click").unwrap())],
                })
                .await;
            tokio::time::sleep(Duration::from_millis(15)).await;
            // Server cancels the confirmation; deferred batch 2 must NOT execute its click!
            let _ = ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(3),
                    updates: vec![ready_update("cc1", CommandBody::empty(CommandKind::CancelConfirmation))],
                })
                .await;
            tokio::time::sleep(Duration::from_millis(15)).await;
            let _ =
                ev_tx.send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None }).await;
        });

        run_event_loop_with_config(
            &mut session,
            &runner,
            &overlay,
            None,
            None,
            &mut frame_rx,
            &mut stdin_rx,
            EventLoopConfig { interactive_stdin: true, ..Default::default() },
            std::future::pending(),
        )
        .await
        .unwrap();

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::CancelConfirmation]);
    }

    #[tokio::test]
    async fn non_allowed_safety_outcome_interrupts_active_command_and_suppresses_queued_input() {
        let (ev_tx, ev_rx) = mpsc::channel(MAX_PENDING_EVENTS + 8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![
                    ready_update("s1", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("click-in-batch", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            // Fill pending queue first, including a deferred input batch.
            let _ = ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(2),
                    updates: vec![ready_update("click-deferred", parse_dsl_line("click").unwrap())],
                })
                .await;
            for i in 0..MAX_PENDING_EVENTS {
                let _ = ev_tx
                    .send(ServerEvent::InputAccepted {
                        client_event_id: Some(format!("fill-{i}")),
                        submission_id: None,
                    })
                    .await;
            }
            // Safety Blocked must still interrupt immediately even when queue is full!
            let _ = ev_tx
                .send(ServerEvent::ComputerSafetyFinished {
                    check_id: Some("chk-1".into()),
                    outcome: SafetyOutcome::Blocked,
                    explanation: Some("blocked".into()),
                })
                .await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ =
                ev_tx.send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None }).await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()),
        )
        .await
        .expect("SafetyOutcome::Blocked must interrupt sleep promptly")
        .unwrap();

        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["s1"]);
        assert_eq!(runner.cancel_signals_observed.load(Ordering::SeqCst), 1);
        assert!(runner.release_calls.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn failed_command_aborts_following_input_in_batch_while_preserving_stop() {
        struct FailingMoveRunner {
            executed_ids: Mutex<Vec<String>>,
        }
        impl CommandRunner for FailingMoveRunner {
            async fn execute_cancellable(
                &self,
                command_id: &str,
                cmd: &CommandBody,
                _cancellation: Option<&watch::Receiver<bool>>,
            ) -> CommandExecutionResult {
                self.executed_ids.lock().unwrap().push(command_id.to_string());
                CommandExecutionResult {
                    command_id: command_id.to_string(),
                    ok: cmd.kind != CommandKind::Move,
                    error: (cmd.kind == CommandKind::Move).then(|| "out of bounds".into()),
                    output: None,
                    timing: None,
                }
            }
            async fn cancel_owned_input(&self) {}
            async fn release_all(&self) -> Result<(), PlatformError> {
                Ok(())
            }
        }

        let (ev_tx, ev_rx) = mpsc::channel(4);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FailingMoveRunner { executed_ids: Mutex::new(Vec::new()) };
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![
                    ready_update("m1", parse_dsl_line("move 9999,9999").unwrap()),
                    ready_update("c1", parse_dsl_line("click").unwrap()),
                    ready_update("s1", CommandBody::empty(CommandKind::Stop)),
                ],
            })
            .await
            .unwrap();

        run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending())
            .await
            .unwrap();

        // c1 must NOT run after m1 failed; s1 (Stop) still executes and exits cleanly.
        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["m1", "s1"]);
        let sent = session.sent_results.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1.len(), 3);
        assert!(!sent[0].1[0].ok);
        assert!(!sent[0].1[1].ok);
        assert!(sent[0].1[2].ok);
    }

    #[tokio::test]
    async fn confirm_does_not_hang_when_control_is_already_in_same_batch_or_deferred() {
        // 1. Same batch: [Confirm, CancelConfirmation] -> must not wait for stdin!
        {
            let (ev_tx, ev_rx) = mpsc::channel(4);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf1", parse_dsl_line("confirm Proceed?").unwrap()),
                        ready_update("click1", parse_dsl_line("click").unwrap()),
                        ready_update("cc1", CommandBody::empty(CommandKind::CancelConfirmation)),
                    ],
                })
                .await
                .unwrap();
            close_after_results(ev_tx, session.results_watcher(), 1);

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig { interactive_stdin: true, ..Default::default() },
                    std::future::pending(),
                ),
            )
            .await
            .expect("Confirm followed by CancelConfirmation in same batch must not hang")
            .unwrap();

            assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::CancelConfirmation]);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent[0].1.len(), 2);
            assert!(!sent[0].1[0].ok);
            assert!(sent[0].1[1].ok);
        }

        // 2. Deferred queue: during sleep, both Confirm (batch 2) and CancelConfirmation (batch 3)
        //    arrive -> Confirm must see batch 3 already in PendingEvents and not hang!
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![ready_update("s1", parse_dsl_line("sleep 30").unwrap())],
                })
                .await
                .unwrap();
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(2),
                    updates: vec![
                        ready_update("cf2", parse_dsl_line("confirm Deferred?").unwrap()),
                        ready_update("click2", parse_dsl_line("click").unwrap()),
                    ],
                })
                .await
                .unwrap();
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(3),
                    updates: vec![ready_update("cc2", CommandBody::empty(CommandKind::CancelConfirmation))],
                })
                .await
                .unwrap();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(60)).await;
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await;
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig { interactive_stdin: true, ..Default::default() },
                    std::future::pending(),
                ),
            )
            .await
            .expect("Confirm with deferred CancelConfirmation must not hang")
            .unwrap();

            assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Sleep, CommandKind::CancelConfirmation]);
        }
    }

    #[tokio::test]
    async fn confirm_cancelled_by_server_cancel_confirmation() {
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![
                    ready_update("cf1", parse_dsl_line("confirm Proceed?").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        let mut results_rx = session.results_watcher();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ = ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(2),
                    updates: vec![ready_update("cc1", CommandBody::empty(CommandKind::CancelConfirmation))],
                })
                .await;
            let _ = results_rx.wait_for(|&n| n >= 2).await;
            let _ =
                ev_tx.send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None }).await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_config(
                &mut session,
                &runner,
                &overlay,
                None,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig { interactive_stdin: true, ..Default::default() },
                std::future::pending(),
            ),
        )
        .await
        .expect("CancelConfirmation should wake pending Confirm promptly")
        .unwrap();

        assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::CancelConfirmation]);
        let sent = session.sent_results.lock().unwrap();
        assert_eq!(sent.len(), 2);
        assert_eq!(sent[0].0, Some(1));
        assert!(!sent[0].1[0].ok);
        assert_eq!(sent[0].1[0].output.as_deref(), Some("confirmation_cancelled"));
        assert_eq!(sent[1].0, Some(2));
        assert!(sent[1].1[0].ok);
    }

    #[tokio::test]
    async fn confirm_respects_dry_run_and_non_interactive_stdin_and_eof() {
        // Non-interactive stdin denies without hanging and never auto-approves.
        {
            let (ev_tx, ev_rx) = mpsc::channel(4);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf-ni", parse_dsl_line("confirm Dangerous action?").unwrap()),
                        ready_update("c2", parse_dsl_line("click").unwrap()),
                    ],
                })
                .await
                .unwrap();
            close_after_results(ev_tx, session.results_watcher(), 1);

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig { dry_run: false, interactive_stdin: false, ..Default::default() },
                    std::future::pending(),
                ),
            )
            .await
            .expect("non-interactive Confirm must not hang")
            .unwrap();

            assert!(runner.executed.lock().unwrap().is_empty());
            let sent = session.sent_results.lock().unwrap();
            assert!(!sent[0].1[0].ok);
            assert!(sent[0].1[0].error.as_deref().unwrap().contains("non-interactive"));
        }

        // EOF during interactive confirmation denies without hanging.
        {
            let (ev_tx, ev_rx) = mpsc::channel(4);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(1);
            drop(stdin_tx);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![ready_update("cf-eof", parse_dsl_line("confirm Proceed?").unwrap())],
                })
                .await
                .unwrap();
            close_after_results(ev_tx, session.results_watcher(), 1);

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig { dry_run: false, interactive_stdin: true, ..Default::default() },
                    std::future::pending(),
                ),
            )
            .await
            .expect("EOF on stdin during Confirm must not hang")
            .unwrap();

            let sent = session.sent_results.lock().unwrap();
            assert!(!sent[0].1[0].ok);
            assert!(sent[0].1[0].error.as_deref().unwrap().contains("stdin closed"));
        }

        // --dry-run completes without prompting or blocking on stdin.
        {
            let (ev_tx, ev_rx) = mpsc::channel(4);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![ready_update("cf-dry", parse_dsl_line("confirm Preview?").unwrap())],
                })
                .await
                .unwrap();
            close_after_results(ev_tx, session.results_watcher(), 1);

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig { dry_run: true, interactive_stdin: false, ..Default::default() },
                    std::future::pending(),
                ),
            )
            .await
            .expect("dry-run Confirm must not hang")
            .unwrap();

            let sent = session.sent_results.lock().unwrap();
            assert!(sent[0].1[0].ok);
            assert_eq!(sent[0].1[0].output.as_deref(), Some("dry-run"));
        }
    }

    #[tokio::test]
    async fn emits_structured_timing_logs_and_telemetry_without_leaking_secrets_or_metadata() {
        let (_log_guard, log_buf) = LogCaptureGuard::start();

        let secret_token = "synthetic-oauth-secret-999";
        let private_prompt = "PRIVATE_USER_PROMPT_DO_NOT_LOG";
        let private_text = "PRIVATE_TYPED_PASSWORD_123";
        let private_preview = "PRIVATE_STREAM_PREVIEW_456";
        let private_cmd_id = "PRIVATE_CMD_ID_CANARY_789";
        let private_cmd_type = "PRIVATE_CMD_TYPE_CANARY";
        let private_field = "PRIVATE_FIELD_CANARY";
        let private_other_kind = "PRIVATE_OTHER_KIND_CANARY";

        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let overlay = Arc::new(OverlayState::new());
        // Exercise the real DesktopCommandExecutor so platform debug/info logs are verified too.
        let executor = dry_run_executor(Arc::clone(&overlay));

        let capture_ntp = now_ntp_ms().saturating_sub(40);
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![
                    CommandUpdate {
                        preview: Some(private_preview.into()),
                        command_type: Some(private_cmd_type.into()),
                        ..stream_update(CommandUpdateOp::Begin, &format!("{private_cmd_id}-{secret_token}"))
                    },
                    CommandUpdate {
                        field: Some(private_field.into()),
                        append: Some("x".into()),
                        ..stream_update(CommandUpdateOp::Delta, &format!("{private_cmd_id}-{secret_token}"))
                    },
                    ready_update_with_ntp(
                        &format!("{private_cmd_id}-{secret_token}"),
                        parse_dsl_line(&format!("type {private_text}")).unwrap(),
                        Some(capture_ntp),
                    ),
                    ready_update("other-kind-id", CommandBody::empty(CommandKind::Other(private_other_kind.into()))),
                ],
            })
            .await
            .unwrap();
        close_after_events(ev_tx, session.events_watcher(), 2);

        let config = EventLoopConfig {
            dry_run: true,
            interactive_stdin: false,
            send_telemetry_reports: true,
            startup_timing: Some(StartupTiming {
                offer_to_data_channel_open_ms: 42,
                data_channel_open_to_session_created_ms: 17,
            }),
            redactor: TokenRedactor::new(Some(secret_token.into())),
            confirm_observer: None,
            observe: None,
        };

        run_managed_session(
            &mut session,
            &executor,
            &overlay,
            Some(private_prompt.into()),
            None,
            None,
            &mut frame_rx,
            &mut stdin_rx,
            config,
            std::future::pending(),
        )
        .await
        .unwrap();

        let logs = log_buf.contents();
        assert!(logs.contains("startup_timing"), "missing startup_timing log: {logs}");
        assert!(logs.contains("offer_to_data_channel_open_ms=42"), "{logs}");
        assert!(logs.contains("data_channel_open_to_session_created_ms=17"), "{logs}");
        assert!(logs.contains("command_timing"), "missing command_timing log: {logs}");
        assert!(logs.contains("command_seq=1"), "{logs}");
        assert!(logs.contains("command_kind=\"other\""), "{logs}");
        assert!(logs.contains("ready_to_start_ms="), "{logs}");
        assert!(logs.contains("execution_ms="), "{logs}");
        for canary in [
            secret_token,
            private_prompt,
            private_text,
            private_preview,
            private_cmd_id,
            private_cmd_type,
            private_field,
            private_other_kind,
        ] {
            assert!(!logs.contains(canary), "canary {canary} leaked in logs: {logs}");
        }

        let sent_events = session.sent_events.lock().unwrap();
        let reports: Vec<&TelemetryReport> = sent_events
            .iter()
            .filter_map(|e| match e {
                ClientEvent::TelemetryReport(r) => Some(r),
                _ => None,
            })
            .collect();
        assert_eq!(reports.len(), 2, "expected startup and command telemetry reports: {reports:?}");
        assert_eq!(reports[0].records[0].kind, "startup_timing");
        assert_eq!(reports[1].records[0].kind, "command_timing");
        let serialized = serde_json::to_string(&reports).unwrap();
        for canary in [
            secret_token,
            private_prompt,
            private_text,
            private_preview,
            private_cmd_id,
            private_cmd_type,
            private_field,
            private_other_kind,
        ] {
            assert!(!serialized.contains(canary), "canary {canary} leaked in telemetry: {serialized}");
        }
    }

    #[test]
    fn status_only_fallback_preserves_acknowledgement_near_wire_limit() {
        // Construct a single Inspect result whose command_id + output exceeds 65,536 bytes,
        // while status-only (output=None, error=None) fits cleanly within MAX_EVENT_BYTES.
        let huge_id = "x".repeat(65_430);
        let res = CommandExecutionResult {
            command_id: huge_id.clone(),
            ok: true,
            error: None,
            output: Some("display=1920x1080 os=linux".into()),
            timing: Some(CommandTiming {
                command_id: huge_id,
                input_video_capture_ntp_ms: None,
                capture_to_ready_ms: None,
                ready_to_start_ms: 1,
                execution_ms: 2,
            }),
        };
        let chunks = partition_command_results(Some(1), vec![res]);
        assert_eq!(chunks.len(), 1, "status-only result must fit in one chunk instead of NACKing");
        assert_eq!(chunks[0].len(), 1);
        assert!(chunks[0][0].ok);
        assert!(chunks[0][0].output.is_none());
        assert!(chunks[0][0].error.is_none());
        assert!(
            ClientEvent::ComputerCommandResults { batch_seq: Some(1), results: chunks[0].clone() }
                .to_wire_bytes()
                .is_ok()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_stdin_reader_timestamps_at_read_under_channel_backpressure() {
        use std::os::fd::AsRawFd;

        let (read_fd, write_fd) = unix_stdin::create_wake_pipe().unwrap();
        let (stdin_tx, mut stdin_rx) = mpsc::channel(2);
        let stdin_handle = unix_stdin::spawn_fd_reader(read_fd.as_raw_fd(), Some(read_fd), stdin_tx).unwrap();

        // Write 4 lines in a single burst so lines 3 and 4 stall on the 2-slot channel.
        let burst = b"line1\nline2\nline3\nline4\n";
        // SAFETY: writing to our own valid pipe fd.
        assert_eq!(
            unsafe { libc::write(write_fd.as_raw_fd(), burst.as_ptr().cast(), burst.len()) },
            burst.len() as isize
        );

        // Wait until lines 1 and 2 have filled the channel and the reader is stalled on line 3.
        tokio::time::sleep(Duration::from_millis(30)).await;
        let prompt_time = Instant::now();
        // Drain lines 1..4 and verify ALL 4 carry read_at <= prompt_time (captured at read, not send!).
        for expected in ["line1", "line2", "line3", "line4"] {
            let line = tokio::time::timeout(Duration::from_secs(2), stdin_rx.recv()).await.unwrap().unwrap();
            assert_eq!(line.text, expected);
            assert!(line.received_at <= prompt_time, "stalled line {expected} must retain its original read timestamp");
        }

        stdin_rx.close();
        drop(write_fd);
        tokio::time::timeout(Duration::from_secs(2), stdin_handle.stop_and_join()).await.unwrap();
    }

    #[tokio::test]
    async fn real_executor_execute_cancellable_stops_sleep_promptly_on_cancel_signal() {
        let overlay = Arc::new(OverlayState::new());
        let executor = dry_run_executor(overlay);
        let (cancel_tx, cancel_rx) = watch::channel(false);
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel_tx.send_replace(true);
        });
        let res = tokio::time::timeout(
            Duration::from_secs(2),
            executor.execute_cancellable("sl1", &parse_dsl_line("sleep 5000").unwrap(), Some(&cancel_rx)),
        )
        .await
        .expect("execute_cancellable must cancel Sleep promptly on non-perfuncted backends");
        assert!(!res.ok);
    }

    #[tokio::test]
    async fn large_command_batch_fits_within_wire_limit_for_results_and_telemetry() {
        let (ev_tx, ev_rx) = mpsc::channel(4);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        // 300 inspect commands would exceed 64 KiB if all CommandTimings were sent in one frame.
        let updates: Vec<CommandUpdate> = (0..300)
            .map(|i| ready_update(&format!("inspect-{i:04}"), CommandBody::empty(CommandKind::Inspect)))
            .collect();
        ev_tx.send(ServerEvent::ComputerCommands { batch_seq: Some(1), updates }).await.unwrap();
        // Close after command results and telemetry reports are sent (telemetry reports are
        // emitted right after command results in the same batch iteration).
        let mut events_rx = session.events_watcher();
        tokio::spawn(async move {
            let _ = events_rx.wait_for(|&n| n >= 1).await;
            // Allow any additional chunked telemetry reports for the same batch to flush.
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ =
                ev_tx.send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None }).await;
        });

        run_event_loop_with_config(
            &mut session,
            &runner,
            &overlay,
            None,
            None,
            &mut frame_rx,
            &mut stdin_rx,
            EventLoopConfig { send_telemetry_reports: true, ..Default::default() },
            std::future::pending(),
        )
        .await
        .unwrap();

        let sent = session.sent_results.lock().unwrap();
        let total_results: usize = sent.iter().map(|(_, r)| r.len()).sum();
        assert_eq!(total_results, 300, "all 300 results must be delivered within wire limit");

        let telemetry_records: usize = session
            .sent_events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                ClientEvent::TelemetryReport(r) => Some(r.records.len()),
                _ => None,
            })
            .sum();
        assert_eq!(telemetry_records, 300, "all 300 telemetry records must be delivered across chunked reports");
    }

    #[tokio::test]
    async fn cancellation_tracker_fails_closed_when_capacity_exceeded_and_purges_deferred() {
        // 1. Deferred Ready command is removed immediately when Cancelled arrives.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![ready_update("s1", parse_dsl_line("sleep 30").unwrap())],
                })
                .await
                .unwrap();
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(2),
                    updates: vec![ready_update("deferred-click", parse_dsl_line("click").unwrap())],
                })
                .await
                .unwrap();
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(3),
                    updates: vec![stream_update(CommandUpdateOp::Cancelled, "deferred-click")],
                })
                .await
                .unwrap();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(60)).await;
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await;
            });

            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending())
                .await
                .unwrap();
            assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["s1"]);
        }

        // 2. Exceeding MAX_CANCELLED_COMMANDS fails closed rather than evicting old cancellations.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            let updates: Vec<CommandUpdate> = (0..=MAX_CANCELLED_COMMANDS)
                .map(|i| stream_update(CommandUpdateOp::Cancelled, &format!("c-{i}")))
                .collect();
            ev_tx.send(ServerEvent::ComputerCommands { batch_seq: Some(1), updates }).await.unwrap();
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(2),
                    updates: vec![ready_update("c-0", parse_dsl_line("click").unwrap())],
                })
                .await
                .unwrap();

            let err =
                run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending())
                    .await
                    .unwrap_err();
            assert!(err.to_string().contains("cancellation tracker capacity exceeded"));
            assert!(runner.executed.lock().unwrap().is_empty(), "evicted cancelled command must never execute");
            assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
            assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
        }
    }

    #[tokio::test]
    async fn video_startup_keeps_audio_and_clear_live_with_a_full_prompt_queue() {
        for (stall_write, stall_clear) in [(false, false), (true, false), (true, true)] {
            let (_events, rx) = mpsc::channel(1);
            let (mut session, _closed) = FakeSession::new(rx);
            session.stall_first_frame = stall_write;
            let (_release, gate) = oneshot::channel();
            if stall_clear {
                *session.event_send_release_rx.lock().unwrap() = Some(gate);
            }
            let mut sent = session.audio_watcher();
            let mut cleared = session.audio_clear_watcher();
            let (frames, mut frame_rx) = mpsc::channel(1);
            let (capture, finished) = spawn_slow_capture_probe(frames.clone()).await;
            let first = frame_rx.recv().await.unwrap();
            if stall_write {
                frames.send(first).await.unwrap();
            }
            let (stdin, mut lines) = mpsc::channel(MAX_PENDING_STDIN + 1);
            for _ in 0..MAX_PENDING_STDIN {
                stdin.send(StdinLine::now("deferred")).await.unwrap();
            }
            stdin.send(StdinLine::now("/audio-clear")).await.unwrap();
            let mic_stops = Arc::new(AtomicUsize::new(0));
            let mic = FakeAudioCapture { stop_calls: Arc::clone(&mic_stops), last_error: None };
            let (mic_tx, mic_rx) = mpsc::channel(1);
            let audio = SessionAudio::from_ready(Some(AudioCaptureHandle::new(mic)), mic_rx, None);
            let packets = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.3, 65).unwrap();
            let shutdown = async {
                for opus in packets {
                    mic_tx
                        .send(EncodedAudioFrame { opus, duration: opendyv_platform::OPUS_FRAME_DURATION })
                        .await
                        .unwrap();
                }
                sent.wait_for(|&count| count == 65).await.unwrap();
                cleared.wait_for(|&epoch| epoch == 1).await.unwrap();
                if stall_clear {
                    stdin.send(StdinLine::now("/quit")).await.unwrap();
                    std::future::pending::<()>().await;
                }
            };
            tokio::time::timeout(
                Duration::from_secs(2),
                run_managed_session_with_audio(
                    &mut session,
                    &FakeRunner::default(),
                    &OverlayState::new(),
                    Some("initial".into()),
                    Some(capture),
                    audio,
                    None,
                    &mut frame_rx,
                    &mut lines,
                    EventLoopConfig::default(),
                    shutdown,
                ),
            )
            .await
            .expect("microphone and /audio-clear must progress before video")
            .unwrap();
            assert!(session.sent_texts.lock().unwrap().is_empty());
            assert_eq!(session.sent_audio.lock().unwrap().len(), 65);
            assert_eq!(session.writes.lock().unwrap().len(), usize::from(stall_write));
            assert!(matches!(&session.sent_events.lock().unwrap()[..], [ClientEvent::AudioClear {}]));
            assert_eq!(mic_stops.load(Ordering::Acquire), 1);
            assert!(finished.load(Ordering::Acquire));
        }
    }

    #[tokio::test]
    async fn quit_during_startup_telemetry_prevents_the_initial_prompt() {
        for quit in ["/quit", "/exit"] {
            let (_events, rx) = mpsc::channel(1);
            let (mut session, _closed) = FakeSession::new(rx);
            let mut sending = session.events_watcher();
            let (release, gate) = oneshot::channel();
            *session.event_send_release_rx.lock().unwrap() = Some(gate);
            let (frames, mut frame_rx) = mpsc::channel(1);
            let (capture, finished) = spawn_slow_capture_probe(frames).await;
            let (stdin, mut lines) = mpsc::channel(1);
            let config = EventLoopConfig {
                send_telemetry_reports: true,
                startup_timing: Some(StartupTiming {
                    offer_to_data_channel_open_ms: 42,
                    data_channel_open_to_session_created_ms: 17,
                }),
                ..Default::default()
            };
            let shutdown = async {
                sending.wait_for(|&count| count == 1).await.unwrap();
                stdin.send(StdinLine::now(quit)).await.unwrap();
                release.send(()).unwrap();
                std::future::pending::<()>().await;
            };
            tokio::time::timeout(
                Duration::from_secs(2),
                run_managed_session(
                    &mut session,
                    &FakeRunner::default(),
                    &OverlayState::new(),
                    Some("initial".into()),
                    Some(capture),
                    None,
                    &mut frame_rx,
                    &mut lines,
                    config,
                    shutdown,
                ),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(*session.writes.lock().unwrap(), ["video"]);
            assert_eq!(session.close_calls.load(Ordering::Acquire), 1);
            assert!(finished.load(Ordering::Acquire));
        }
    }

    #[tokio::test]
    async fn failed_video_write_or_queued_close_suppresses_initial_and_queued_prompts() {
        for fail_write in [true, false] {
            let (events, rx) = mpsc::channel(1);
            let (mut session, _closed) = FakeSession::new(rx);
            session.fail_first_frame = fail_write;
            if !fail_write {
                events
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await
                    .unwrap();
            }
            let (frame_tx, mut frames) = mpsc::channel(1);
            let (capture, finished) = spawn_slow_capture_probe(frame_tx).await;
            let (stdin, mut lines) = mpsc::channel(1);
            stdin.send(StdinLine::now("second")).await.unwrap();
            let mic_stops = Arc::new(AtomicUsize::new(0));
            let mic = FakeAudioCapture { stop_calls: Arc::clone(&mic_stops), last_error: None };
            let (_mic_tx, mic_rx) = mpsc::channel(1);
            let audio = SessionAudio::from_ready(Some(AudioCaptureHandle::new(mic)), mic_rx, None);
            let result = run_managed_session_with_audio(
                &mut session,
                &FakeRunner::default(),
                &OverlayState::new(),
                Some("first".into()),
                Some(capture),
                audio,
                None,
                &mut frames,
                &mut lines,
                EventLoopConfig::default(),
                std::future::pending(),
            )
            .await;
            if fail_write {
                assert!(result.unwrap_err().to_string().contains("first video frame"));
            } else {
                result.unwrap();
            }
            assert_eq!(*session.writes.lock().unwrap(), ["video"]);
            assert!(finished.load(Ordering::Acquire));
            assert_eq!(mic_stops.load(Ordering::Acquire), 1);
            assert_eq!(session.close_calls.load(Ordering::Acquire), 1);
        }
    }

    #[tokio::test]
    async fn managed_session_tears_down_and_joins_capture_on_initial_prompt_error() {
        let (_ev_tx, ev_rx) = mpsc::channel(4);
        let (frame_tx, mut frame_rx) = mpsc::channel(4);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        session.fail_send_text.store(true, Ordering::SeqCst);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();
        let (capture, capture_exited) = spawn_slow_capture_probe(frame_tx).await;

        let err = tokio::time::timeout(
            Duration::from_secs(2),
            run_managed_session(
                &mut session,
                &runner,
                &overlay,
                Some("hello".into()),
                Some(capture),
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig::default(),
                std::future::pending(),
            ),
        )
        .await
        .expect("teardown on initial_prompt error must wake capture promptly instead of sleeping 30s")
        .unwrap_err();

        assert!(err.to_string().contains("simulated send_text failure"));
        assert_eq!(*session.writes.lock().unwrap(), ["video", "prompt"]);
        assert!(capture_exited.load(Ordering::SeqCst), "capture thread must be joined before return");
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unix_stdin_handle_wakes_and_joins_cleanly_while_idle_pipe_stays_open() {
        use std::os::fd::AsRawFd;

        let (read_fd, _keep_write_open) = unix_stdin::create_wake_pipe().unwrap();
        let (stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let stdin_handle = unix_stdin::spawn_fd_reader(read_fd.as_raw_fd(), Some(read_fd), stdin_tx).unwrap();

        // Give the thread a moment to enter `poll(2)` on the idle pipe.
        tokio::time::sleep(Duration::from_millis(20)).await;
        stdin_rx.close();
        tokio::time::timeout(Duration::from_secs(2), stdin_handle.stop_and_join())
            .await
            .expect("StdinHandle::stop_and_join must wake and join idle reader promptly");
    }

    #[tokio::test]
    async fn mock_peer_exits_and_tears_down_cleanly_on_stop_hangup_session_closed_error_disconnect_and_cancel() {
        const WAIT: Duration = Duration::from_secs(10);

        // 1. Stop and Hangup: sends command results, joins slow capture thread, closes peer.
        for terminal in [CommandKind::Stop, CommandKind::Hangup] {
            let peer = MockPeer::new();
            let (server, peer, mut session) = connect_mock_lab(peer).await;
            let overlay = Arc::new(OverlayState::new());
            let executor = dry_run_executor(Arc::clone(&overlay));
            let (frame_tx, mut frame_rx) = mpsc::channel(4);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (capture, capture_exited) = spawn_slow_capture_probe(frame_tx).await;

            peer.act(vec![PeerAction::commands(
                1,
                vec![
                    ready_update("c1", parse_dsl_line("move 10,20").unwrap()),
                    ready_update("c2", CommandBody::empty(terminal.clone())),
                    ready_update("c3", parse_dsl_line("click").unwrap()),
                ],
            )])
            .await
            .unwrap();

            let cfg = EventLoopConfig {
                dry_run: true,
                send_telemetry_reports: true,
                startup_timing: Some(session.startup_timing.clone()),
                ..Default::default()
            };
            tokio::time::timeout(
                WAIT,
                run_managed_session(
                    &mut session,
                    &executor,
                    &overlay,
                    None,
                    Some(capture),
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    cfg,
                    std::future::pending(),
                ),
            )
            .await
            .expect("runner should exit cleanly on Stop/Hangup")
            .unwrap();

            assert!(capture_exited.load(Ordering::SeqCst), "capture thread must be joined on {terminal:?}");
            assert!(*session.closed_watcher().borrow(), "session must be marked closed on {terminal:?}");
            let seen = peer
                .wait_until(WAIT, |o| {
                    o.received.iter().any(|ev| matches!(ev, ClientEvent::ComputerCommandResults { .. }))
                        && o.channel_closed
                })
                .await
                .unwrap();
            let results = seen
                .received
                .iter()
                .find_map(|ev| match ev {
                    ClientEvent::ComputerCommandResults { batch_seq, results } => Some((*batch_seq, results)),
                    _ => None,
                })
                .expect("expected computer.command.results");
            assert_eq!(results.0, Some(1));
            assert_eq!(results.1.len(), 2);
            assert_eq!(results.1[1].command_id, "c2");
            assert!(results.1[1].ok);

            peer.shutdown().await;
            server.shutdown().await;
        }

        // 2. Server error ALONE (peer stays open!), SessionClosed, remote disconnect, and cancel.
        for mode in ["server_error_only", "session_closed", "disconnect", "cancel"] {
            let peer = MockPeer::new();
            let (server, peer, mut session) = connect_mock_lab(peer).await;
            let overlay = Arc::new(OverlayState::new());
            let executor = dry_run_executor(Arc::clone(&overlay));
            let (frame_tx, mut frame_rx) = mpsc::channel(4);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (capture, capture_exited) = spawn_slow_capture_probe(frame_tx).await;
            let (cancel_tx, cancel_rx) = oneshot::channel::<()>();

            match mode {
                "server_error_only" => {
                    peer.act(vec![PeerAction::error("fatal", "synthetic server error")]).await.unwrap();
                }
                "session_closed" => {
                    peer.act(vec![PeerAction::session_closed(CloseReason::ServerClosed, "done")]).await.unwrap();
                }
                "disconnect" => {
                    peer.act(vec![PeerAction::Disconnect]).await.unwrap();
                }
                "cancel" => {
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(50)).await;
                        let _ = cancel_tx.send(());
                    });
                }
                _ => unreachable!(),
            }

            let res = tokio::time::timeout(
                WAIT,
                run_managed_session(
                    &mut session,
                    &executor,
                    &overlay,
                    None,
                    Some(capture),
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig { dry_run: true, ..Default::default() },
                    async {
                        let _ = cancel_rx.await;
                    },
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("runner did not exit cleanly for mode={mode}"));

            if mode == "server_error_only" {
                assert!(res.is_err(), "server error must surface as Err after teardown");
            } else {
                res.unwrap();
            }

            assert!(capture_exited.load(Ordering::SeqCst), "capture thread must be joined for mode={mode}");
            assert!(*session.closed_watcher().borrow(), "session must be marked closed for mode={mode}");
            let _ = peer.wait_until(WAIT, |o| o.channel_closed).await.unwrap();
            peer.shutdown().await;
            server.shutdown().await;
        }
    }

    #[tokio::test]
    async fn confirm_exits_promptly_on_quit_ctrl_c_disconnect_error_stop_and_stream_cancel() {
        // 1. Stale batch during Confirm is nacked without cancelling Confirm; stream Cancelled cancels Confirm.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(5),
                    updates: vec![ready_update("cf-stream", parse_dsl_line("confirm Proceed?").unwrap())],
                })
                .await
                .unwrap();

            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(15)).await;
                let _ = ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(4),
                        updates: vec![ready_update("stale-stop", CommandBody::empty(CommandKind::Stop))],
                    })
                    .await;
                tokio::time::sleep(Duration::from_millis(15)).await;
                let _ = ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(6),
                        updates: vec![stream_update(CommandUpdateOp::Cancelled, "cf-stream")],
                    })
                    .await;
                tokio::time::sleep(Duration::from_millis(15)).await;
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await;
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig { interactive_stdin: true, ..Default::default() },
                    std::future::pending(),
                ),
            )
            .await
            .expect("Confirm should wake on stream Cancelled")
            .unwrap();

            assert_eq!(session.sent_nacks.lock().unwrap().len(), 1);
            assert_eq!(session.sent_nacks.lock().unwrap()[0].0, Some(4));
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, Some(5));
            assert!(!sent[0].1[0].ok);
            assert_eq!(sent[0].1[0].output.as_deref(), Some("confirmation_cancelled"));
        }

        // 2. Stop during Confirm interrupts, acknowledges Stop, and exits cleanly.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![ready_update("cf-stop", parse_dsl_line("confirm Proceed?").unwrap())],
                })
                .await
                .unwrap();

            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(15)).await;
                let _ = ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(2),
                        updates: vec![ready_update("stop-1", CommandBody::empty(CommandKind::Stop))],
                    })
                    .await;
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig { interactive_stdin: true, ..Default::default() },
                    std::future::pending(),
                ),
            )
            .await
            .expect("Stop during Confirm should exit promptly")
            .unwrap();

            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, Some(2));
            assert_eq!(sent[0].1[0].command_id, "stop-1");
            assert!(sent[0].1[0].ok);
            assert!(runner.release_calls.load(Ordering::SeqCst) >= 2);
            assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
        }

        // 3. Ctrl-C, /quit, transport_closed, and ServerEvent::Error all interrupt pending Confirm cleanly.
        for mode in ["ctrl_c", "quit", "disconnect", "error"] {
            let (ev_tx, ev_rx) = mpsc::channel(4);
            let _keep_ev_tx = ev_tx.clone();
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(4);
            let _keep_stdin_tx = stdin_tx.clone();
            let (mut session, closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![ready_update("cf-int", parse_dsl_line("confirm Proceed?").unwrap())],
                })
                .await
                .unwrap();

            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(15)).await;
                match mode {
                    "ctrl_c" => {
                        let _ = shutdown_tx.send(());
                    }
                    "quit" => {
                        let _ = stdin_tx.send(StdinLine::now("/quit")).await;
                    }
                    "disconnect" => {
                        let _ = closed_tx.send(true);
                    }
                    "error" => {
                        let _ = ev_tx
                            .send(ServerEvent::Error { code: Some("fatal".into()), message: Some("boom".into()) })
                            .await;
                    }
                    _ => unreachable!(),
                }
            });

            let res = tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig { interactive_stdin: true, ..Default::default() },
                    async {
                        if shutdown_rx.await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    },
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("Confirm did not exit promptly on {mode}"));

            if mode == "error" {
                assert!(res.is_err());
            } else {
                res.unwrap();
            }
            assert!(runner.release_calls.load(Ordering::SeqCst) >= 2, "{mode}");
            assert_eq!(session.close_calls.load(Ordering::SeqCst), 1, "{mode}");
        }
    }

    #[tokio::test]
    async fn active_command_cancellation_signals_worker_and_releases_inputs() {
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(10),
                updates: vec![
                    ready_update("c-sleep", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c-next", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            let _ = ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(9),
                    updates: vec![ready_update("c-stale", CommandBody::empty(CommandKind::Stop))],
                })
                .await;
            tokio::time::sleep(Duration::from_millis(15)).await;
            let _ = ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(11),
                    updates: vec![
                        stream_update(CommandUpdateOp::Cancelled, "c-sleep"),
                        stream_update(CommandUpdateOp::Cancelled, "c-next"),
                    ],
                })
                .await;
            tokio::time::sleep(Duration::from_millis(15)).await;
            let _ =
                ev_tx.send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None }).await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending()),
        )
        .await
        .expect("cancelled active sleep should exit promptly")
        .unwrap();

        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["c-sleep"]);
        assert_eq!(runner.cancel_signals_observed.load(Ordering::SeqCst), 1);
        // release_all called once on active-command cancellation AND once on session teardown.
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 2);
        assert_eq!(session.sent_nacks.lock().unwrap().len(), 1);
        assert_eq!(session.sent_nacks.lock().unwrap()[0].0, Some(9));
        let sent = session.sent_results.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, Some(10));
        assert_eq!(sent[0].1.len(), 1);
        assert_eq!(sent[0].1[0].command_id, "c-sleep");
        assert!(!sent[0].1[0].ok);
    }

    #[test]
    fn command_stream_tracker_bounds_active_and_fails_closed_on_cancel_cap() {
        let mut tracker = CommandStreamTracker::default();
        for i in 0..(MAX_TRACKED_COMMANDS * 3) {
            let id = format!("cmd-{i}");
            tracker.apply_non_ready(&stream_update(CommandUpdateOp::Begin, &id));
            assert!(tracker.take_ready_capture_ntp_ms(&id, None).is_some());
        }
        assert!(tracker.active.is_empty());
        assert!(tracker.active_order.is_empty());

        for i in 0..MAX_CANCELLED_COMMANDS {
            let id = format!("cancel-{i}");
            tracker.apply_non_ready(&stream_update(CommandUpdateOp::Cancelled, &id));
            assert!(!tracker.capacity_exceeded());
        }
        tracker.apply_non_ready(&stream_update(CommandUpdateOp::Cancelled, "cancel-overflow"));
        assert!(tracker.capacity_exceeded());
        // Original cancellation is never evicted.
        assert!(tracker.is_cancelled("cancel-0"));
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_stdin_handle_wakes_and_joins_cleanly_while_idle_pipe_stays_open() {
        let (read_h, _keep_write_open) = windows_stdin::create_pipe().unwrap();
        let (stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let stdin_handle = windows_stdin::spawn_handle_reader(read_h.raw(), Some(read_h), stdin_tx).unwrap();

        tokio::time::sleep(Duration::from_millis(20)).await;
        stdin_rx.close();
        tokio::time::timeout(Duration::from_secs(2), stdin_handle.stop_and_join())
            .await
            .expect("Windows StdinHandle::stop_and_join must wake and join idle pipe promptly");
    }

    #[tokio::test]
    async fn simultaneous_stdin_denial_and_transport_continuation_suppresses_continuation() {
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![ready_update("cf1", parse_dsl_line("confirm Proceed?").unwrap())],
            })
            .await
            .unwrap();

        let mut results_rx = session.results_watcher();
        tokio::spawn(async move {
            let _challenge = challenge_rx.recv().await.unwrap();
            // Queue BOTH the continuation batch in the transport channel AND the stdin denial
            // before yielding so both arms of `wait_for_confirmation`'s biased select are ready
            // on the same poll.
            ev_tx
                .try_send(ServerEvent::ComputerCommands {
                    batch_seq: Some(2),
                    updates: vec![ready_update("guarded-click", parse_dsl_line("click").unwrap())],
                })
                .unwrap();
            stdin_tx.try_send(StdinLine::now("n")).unwrap();
            let _ = results_rx.wait_for(|&n| n >= 1).await;
            // Let the outer loop process the suppressed continuation batch before closing.
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ =
                ev_tx.send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None }).await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_config(
                &mut session,
                &runner,
                &overlay,
                None,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig { interactive_stdin: true, confirm_observer: Some(challenge_tx), ..Default::default() },
                std::future::pending(),
            ),
        )
        .await
        .expect("simultaneous denial and continuation should finish promptly")
        .unwrap();

        assert!(
            runner.executed_ids.lock().unwrap().is_empty(),
            "continuation buffered in transport queue at denial must never execute: {:?}",
            runner.executed_ids.lock().unwrap()
        );
        let sent = session.sent_results.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].0, Some(1));
        assert!(!sent[0].1[0].ok);
        assert_eq!(sent[0].1[0].output.as_deref(), Some("denied"));
    }

    #[tokio::test]
    async fn ready_safety_denial_at_command_boundary_blocks_next_command_before_dispatch() {
        struct BoundaryInjectRunner {
            ev_tx: mpsc::Sender<ServerEvent>,
            executed_ids: Mutex<Vec<String>>,
            release_calls: AtomicUsize,
        }
        impl CommandRunner for BoundaryInjectRunner {
            async fn execute_cancellable(
                &self,
                command_id: &str,
                _cmd: &CommandBody,
                _cancellation: Option<&watch::Receiver<bool>>,
            ) -> CommandExecutionResult {
                self.executed_ids.lock().unwrap().push(command_id.to_string());
                if command_id == "m1" {
                    // Inject a non-allowed safety outcome directly into the transport channel
                    // before returning so it is already ready at the boundary before c2.
                    self.ev_tx
                        .try_send(ServerEvent::ComputerSafetyFinished {
                            check_id: Some("chk-boundary".into()),
                            outcome: SafetyOutcome::Blocked,
                            explanation: Some("blocked at boundary".into()),
                        })
                        .unwrap();
                }
                CommandExecutionResult {
                    command_id: command_id.to_string(),
                    ok: true,
                    error: None,
                    output: None,
                    timing: None,
                }
            }
            async fn cancel_owned_input(&self) {}
            async fn release_all(&self) -> Result<(), PlatformError> {
                self.release_calls.fetch_add(1, Ordering::SeqCst);
                Ok(())
            }
        }

        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = BoundaryInjectRunner {
            ev_tx: ev_tx.clone(),
            executed_ids: Mutex::new(Vec::new()),
            release_calls: AtomicUsize::new(0),
        };
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![
                    ready_update("m1", parse_dsl_line("move 10,20").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            let _ =
                ev_tx.send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None }).await;
        });

        run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending())
            .await
            .unwrap();

        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["m1"]);
        assert!(runner.release_calls.load(Ordering::SeqCst) >= 2);
        let sent = session.sent_results.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1.len(), 2);
        assert!(sent[0].1[0].ok);
        assert!(!sent[0].1[1].ok);
    }

    #[tokio::test]
    async fn failed_command_preserves_release_while_suppressing_ordinary_input() {
        struct HoldFailReleaseRunner {
            executed_ids: Mutex<Vec<String>>,
            held_active: AtomicBool,
            release_calls: AtomicUsize,
        }
        impl CommandRunner for HoldFailReleaseRunner {
            async fn execute_cancellable(
                &self,
                command_id: &str,
                cmd: &CommandBody,
                _cancellation: Option<&watch::Receiver<bool>>,
            ) -> CommandExecutionResult {
                self.executed_ids.lock().unwrap().push(command_id.to_string());
                match cmd.kind {
                    CommandKind::Hold => {
                        self.held_active.store(true, Ordering::SeqCst);
                    }
                    CommandKind::Release => {
                        self.held_active.store(false, Ordering::SeqCst);
                    }
                    _ => {}
                }
                CommandExecutionResult {
                    command_id: command_id.to_string(),
                    ok: cmd.kind != CommandKind::Move,
                    error: (cmd.kind == CommandKind::Move).then(|| "move failed".into()),
                    output: None,
                    timing: None,
                }
            }
            async fn cancel_owned_input(&self) {}
            async fn release_all(&self) -> Result<(), PlatformError> {
                self.release_calls.fetch_add(1, Ordering::SeqCst);
                self.held_active.store(false, Ordering::SeqCst);
                Ok(())
            }
        }

        let (ev_tx, ev_rx) = mpsc::channel(4);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = HoldFailReleaseRunner {
            executed_ids: Mutex::new(Vec::new()),
            held_active: AtomicBool::new(false),
            release_calls: AtomicUsize::new(0),
        };
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![
                    ready_update("h1", parse_dsl_line("hold shift").unwrap()),
                    ready_update("m1", parse_dsl_line("move 9999,9999").unwrap()),
                    ready_update("c1", parse_dsl_line("click").unwrap()),
                    ready_update("r1", CommandBody::empty(CommandKind::Release)),
                ],
            })
            .await
            .unwrap();
        close_after_results(ev_tx, session.results_watcher(), 1);

        run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending())
            .await
            .unwrap();

        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["h1", "m1", "r1"]);
        assert!(!runner.held_active.load(Ordering::SeqCst));
        assert!(runner.release_calls.load(Ordering::SeqCst) >= 2);
        let sent = session.sent_results.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1.len(), 4);
        assert!(sent[0].1[0].ok);
        assert!(!sent[0].1[1].ok);
        assert!(!sent[0].1[2].ok);
        assert!(sent[0].1[3].ok);
    }

    #[tokio::test]
    async fn safety_denial_during_confirm_releases_held_inputs_immediately() {
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![
                    ready_update("h1", parse_dsl_line("hold shift").unwrap()),
                    ready_update("cf1", parse_dsl_line("confirm Proceed?").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        tokio::spawn(async move {
            let _challenge = challenge_rx.recv().await.unwrap();
            let _ = ev_tx
                .send(ServerEvent::ComputerSafetyFinished {
                    check_id: Some("chk-confirm".into()),
                    outcome: SafetyOutcome::Blocked,
                    explanation: Some("blocked during confirm".into()),
                })
                .await;
            tokio::time::sleep(Duration::from_millis(20)).await;
            let _ =
                ev_tx.send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None }).await;
        });

        run_event_loop_with_config(
            &mut session,
            &runner,
            &overlay,
            None,
            None,
            &mut frame_rx,
            &mut stdin_rx,
            EventLoopConfig { interactive_stdin: true, confirm_observer: Some(challenge_tx), ..Default::default() },
            std::future::pending(),
        )
        .await
        .unwrap();

        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["h1"]);
        // Called before opening Confirm, on safety denial during Confirm, AND on session teardown.
        assert!(runner.release_calls.load(Ordering::SeqCst) >= 2);
        let sent = session.sent_results.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].1.len(), 3);
        assert!(sent[0].1[0].ok);
        assert!(!sent[0].1[1].ok);
        assert_eq!(sent[0].1[1].output.as_deref(), Some("confirmation_cancelled"));
        assert!(!sent[0].1[2].ok);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_stdin_flushes_unterminated_final_line_on_pipe_eof() {
        let (read_h, write_h) = windows_stdin::create_pipe().unwrap();
        let (stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let stdin_handle = windows_stdin::spawn_handle_reader(read_h.raw(), Some(read_h), stdin_tx).unwrap();

        windows_stdin::write_all_handle(&write_h, b"/quit").unwrap();
        drop(write_h);

        let line = tokio::time::timeout(Duration::from_secs(2), stdin_rx.recv())
            .await
            .expect("Windows pipe EOF must flush unterminated final line promptly")
            .expect("expected flushed /quit line");
        assert_eq!(line.text, "/quit");

        tokio::time::timeout(Duration::from_secs(2), stdin_handle.stop_and_join())
            .await
            .expect("Windows StdinHandle::stop_and_join must finish cleanly after EOF");
    }

    #[test]
    fn decode_utf16_chunk_preserves_non_ascii_and_split_surrogate_pairs() {
        let sample = "café 日本語 🚀\r\n";
        let units: Vec<u16> = sample.encode_utf16().collect();
        // Split right between the high and low surrogate of U+1F680 (🚀).
        let high_idx = units.iter().position(|&u| (0xD800..=0xDBFF).contains(&u)).unwrap();
        let mut pending = None;
        let first = decode_utf16_chunk(&mut pending, &units[..=high_idx]);
        assert!(pending.is_some(), "trailing high surrogate must be carried to next chunk");
        let second = decode_utf16_chunk(&mut pending, &units[(high_idx + 1)..]);
        assert!(pending.is_none());
        assert_eq!(format!("{first}{second}"), sample);

        // A high-surrogate-only read yields 0 UTF-8 bytes while pending_surrogate is set and
        // must NOT be treated as EOF; the following low surrogate completes the character.
        let mut pending2 = None;
        let high_only = decode_utf16_chunk(&mut pending2, &[0xD83D]);
        assert!(high_only.is_empty());
        assert_eq!(pending2, Some(0xD83D));
        let tail = decode_utf16_chunk(&mut pending2, &[0xDE80, b'\n' as u16]);
        assert!(pending2.is_none());
        assert_eq!(tail, "🚀\n");
    }

    #[tokio::test]
    async fn revoking_earlier_or_in_flight_approved_confirm_blocks_and_cancels_guarded_work() {
        // 1. Two approvals in one batch: revoking cf1 (the first approval) after cf2 is approved
        //    must still block the guarded Click!
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
            let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf1", parse_dsl_line("confirm First?").unwrap()),
                        ready_update("cf2", parse_dsl_line("confirm Second?").unwrap()),
                        ready_update("guarded-click", parse_dsl_line("click").unwrap()),
                    ],
                })
                .await
                .unwrap();

            let mut results_rx = session.results_watcher();
            tokio::spawn(async move {
                let c1 = challenge_rx.recv().await.unwrap();
                stdin_tx.send(StdinLine::now(format!("y {c1}"))).await.unwrap();
                let c2 = challenge_rx.recv().await.unwrap();
                stdin_tx.send(StdinLine::now(format!("y {c2}"))).await.unwrap();
                // Immediately revoke cf1 right as cf2 is approved.
                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(2),
                        updates: vec![stream_update(CommandUpdateOp::Cancelled, "cf1")],
                    })
                    .await
                    .unwrap();
                let _ = results_rx.wait_for(|&n| n >= 1).await;
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await;
            });

            run_event_loop_with_config(
                &mut session,
                &runner,
                &overlay,
                None,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig { interactive_stdin: true, confirm_observer: Some(challenge_tx), ..Default::default() },
                std::future::pending(),
            )
            .await
            .unwrap();

            assert!(
                !runner.executed.lock().unwrap().contains(&CommandKind::Click),
                "revoking cf1 must suppress guarded Click even after cf2 was approved"
            );
        }

        // 2. Revoking an approved Confirm while its guarded Sleep is in flight cancels the active
        //    command promptly and releases held inputs.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(4);
            let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf1", parse_dsl_line("confirm Run slow action?").unwrap()),
                        ready_update("guarded-sleep", parse_dsl_line("sleep 5000").unwrap()),
                    ],
                })
                .await
                .unwrap();

            let mut results_rx = session.results_watcher();
            tokio::spawn(async move {
                let c1 = challenge_rx.recv().await.unwrap();
                stdin_tx.send(StdinLine::now(format!("y {c1}"))).await.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(2),
                        updates: vec![stream_update(CommandUpdateOp::Cancelled, "cf1")],
                    })
                    .await
                    .unwrap();
                let _ = results_rx.wait_for(|&n| n >= 1).await;
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await;
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig {
                        interactive_stdin: true,
                        confirm_observer: Some(challenge_tx),
                        ..Default::default()
                    },
                    std::future::pending(),
                ),
            )
            .await
            .expect("revoking approved Confirm must cancel in-flight Sleep promptly")
            .unwrap();

            assert_eq!(runner.cancel_signals_observed.load(Ordering::SeqCst), 1);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent[0].1.len(), 2);
            assert!(sent[0].1[0].ok);
            assert!(!sent[0].1[1].ok);
        }
    }

    #[tokio::test]
    async fn revoking_earlier_approved_confirm_while_trailing_confirm_waits_cancels_and_suppresses_deferred() {
        // 1. Batch ending in a second Confirm [cf1, cf2] with a deferred continuation batch queued:
        //    stream Cancelled for cf1 (StreamingOnly) while cf2 waits must cancel cf2 promptly
        //    without stdin, release held inputs, and suppress the deferred Click.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
            let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf1", parse_dsl_line("confirm First?").unwrap()),
                        ready_update("cf2", parse_dsl_line("confirm Second?").unwrap()),
                    ],
                })
                .await
                .unwrap();

            let mut results_rx = session.results_watcher();
            tokio::spawn(async move {
                let c1 = challenge_rx.recv().await.unwrap();
                stdin_tx.send(StdinLine::now(format!("y {c1}"))).await.unwrap();
                let _c2 = challenge_rx.recv().await.unwrap();
                // Queue a deferred continuation batch, then revoke cf1 while cf2 waits.
                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(2),
                        updates: vec![
                            ready_update("deferred-click", parse_dsl_line("click").unwrap()),
                            ready_update("deferred-release", CommandBody::empty(CommandKind::Release)),
                        ],
                    })
                    .await
                    .unwrap();
                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(3),
                        updates: vec![stream_update(CommandUpdateOp::Cancelled, "cf1")],
                    })
                    .await
                    .unwrap();
                let _ = results_rx.wait_for(|&n| n >= 2).await;
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await;
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig {
                        interactive_stdin: true,
                        confirm_observer: Some(challenge_tx),
                        ..Default::default()
                    },
                    std::future::pending(),
                ),
            )
            .await
            .expect("revoking cf1 must cancel waiting cf2 promptly without stdin")
            .unwrap();

            assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Release]);
            assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["deferred-release"]);
            assert!(runner.release_calls.load(Ordering::SeqCst) >= 4);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[0].0, Some(1));
            assert_eq!(sent[0].1.len(), 2);
            assert!(sent[0].1[0].ok);
            assert!(!sent[0].1[1].ok);
            assert_eq!(sent[0].1[1].output.as_deref(), Some("confirmation_cancelled"));
            assert_eq!(sent[0].1[1].error.as_deref(), Some("confirmation cancelled"));
            assert_eq!(sent[1].0, Some(2));
            assert_eq!(sent[1].1.len(), 1);
            assert_eq!(sent[1].1[0].command_id, "deferred-release");
        }

        // 2. Same [cf1, cf2] batch, but Cancelled for cf1 arrives inside a Ready batch carrying a
        //    new Click + Release while cf2 waits: cf2 must cancel and the incoming Click must be
        //    suppressed once queued.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
            let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf1", parse_dsl_line("confirm First?").unwrap()),
                        ready_update("cf2", parse_dsl_line("confirm Second?").unwrap()),
                    ],
                })
                .await
                .unwrap();

            let mut results_rx = session.results_watcher();
            tokio::spawn(async move {
                let c1 = challenge_rx.recv().await.unwrap();
                stdin_tx.send(StdinLine::now(format!("y {c1}"))).await.unwrap();
                let _c2 = challenge_rx.recv().await.unwrap();
                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(2),
                        updates: vec![
                            stream_update(CommandUpdateOp::Cancelled, "cf1"),
                            ready_update("inline-click", parse_dsl_line("click").unwrap()),
                            ready_update("inline-release", CommandBody::empty(CommandKind::Release)),
                        ],
                    })
                    .await
                    .unwrap();
                let _ = results_rx.wait_for(|&n| n >= 2).await;
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await;
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig {
                        interactive_stdin: true,
                        confirm_observer: Some(challenge_tx),
                        ..Default::default()
                    },
                    std::future::pending(),
                ),
            )
            .await
            .expect("Ready batch revoking cf1 must cancel waiting cf2 promptly")
            .unwrap();

            assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Release]);
            assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["inline-release"]);
            assert!(runner.release_calls.load(Ordering::SeqCst) >= 4);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 2);
            assert!(sent[0].1[0].ok);
            assert!(!sent[0].1[1].ok);
            assert_eq!(sent[0].1[1].output.as_deref(), Some("confirmation_cancelled"));
        }

        // 3. Simultaneous stdin approval for trailing cf2 and stream Cancelled for earlier cf1
        //    must still reject cf2 approval in pre-commit drain and suppress queued deferred work.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
            let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf1", parse_dsl_line("confirm First?").unwrap()),
                        ready_update("cf2", parse_dsl_line("confirm Second?").unwrap()),
                    ],
                })
                .await
                .unwrap();

            let mut results_rx = session.results_watcher();
            tokio::spawn(async move {
                let c1 = challenge_rx.recv().await.unwrap();
                stdin_tx.send(StdinLine::now(format!("y {c1}"))).await.unwrap();
                let c2 = challenge_rx.recv().await.unwrap();
                ev_tx
                    .try_send(ServerEvent::ComputerCommands {
                        batch_seq: Some(2),
                        updates: vec![
                            ready_update("deferred-click", parse_dsl_line("click").unwrap()),
                            ready_update("deferred-release", CommandBody::empty(CommandKind::Release)),
                        ],
                    })
                    .unwrap();
                ev_tx
                    .try_send(ServerEvent::ComputerCommands {
                        batch_seq: Some(3),
                        updates: vec![stream_update(CommandUpdateOp::Cancelled, "cf1")],
                    })
                    .unwrap();
                stdin_tx.try_send(StdinLine::now(format!("y {c2}"))).unwrap();
                let _ = results_rx.wait_for(|&n| n >= 2).await;
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await;
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig {
                        interactive_stdin: true,
                        confirm_observer: Some(challenge_tx),
                        ..Default::default()
                    },
                    std::future::pending(),
                ),
            )
            .await
            .expect("simultaneous approval and earlier cf1 revocation must finish promptly")
            .unwrap();

            assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Release]);
            assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["deferred-release"]);
            assert!(runner.release_calls.load(Ordering::SeqCst) >= 4);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 2);
            assert!(sent[0].1[0].ok);
            assert!(!sent[0].1[1].ok);
            assert_eq!(sent[0].1[1].output.as_deref(), Some("confirmation_cancelled"));
        }

        // 4. Revocation of cf1 arriving during pre-prompt release_all for cf2 must cancel cf2
        //    without prompting, release held inputs, and suppress deferred work.
        {
            struct InjectOnSecondReleaseRunner {
                ev_tx: mpsc::Sender<ServerEvent>,
                executed: Mutex<Vec<CommandKind>>,
                release_calls: AtomicUsize,
            }
            impl CommandRunner for InjectOnSecondReleaseRunner {
                async fn execute_cancellable(
                    &self,
                    command_id: &str,
                    cmd: &CommandBody,
                    _cancellation: Option<&watch::Receiver<bool>>,
                ) -> CommandExecutionResult {
                    self.executed.lock().unwrap().push(cmd.kind.clone());
                    CommandExecutionResult {
                        command_id: command_id.to_string(),
                        ok: true,
                        error: None,
                        output: None,
                        timing: None,
                    }
                }
                async fn cancel_owned_input(&self) {}
                async fn release_all(&self) -> Result<(), PlatformError> {
                    let call = self.release_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if call == 2 {
                        let _ = self
                            .ev_tx
                            .send(ServerEvent::ComputerCommands {
                                batch_seq: Some(2),
                                updates: vec![
                                    ready_update("deferred-click", parse_dsl_line("click").unwrap()),
                                    ready_update("deferred-release", CommandBody::empty(CommandKind::Release)),
                                ],
                            })
                            .await;
                        let _ = self
                            .ev_tx
                            .send(ServerEvent::ComputerCommands {
                                batch_seq: Some(3),
                                updates: vec![stream_update(CommandUpdateOp::Cancelled, "cf1")],
                            })
                            .await;
                    }
                    Ok(())
                }
            }

            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
            let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = InjectOnSecondReleaseRunner {
                ev_tx: ev_tx.clone(),
                executed: Mutex::new(Vec::new()),
                release_calls: AtomicUsize::new(0),
            };
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf1", parse_dsl_line("confirm First?").unwrap()),
                        ready_update("cf2", parse_dsl_line("confirm Second?").unwrap()),
                    ],
                })
                .await
                .unwrap();

            let mut results_rx = session.results_watcher();
            let driver = tokio::spawn(async move {
                let c1 = challenge_rx.recv().await.unwrap();
                stdin_tx.send(StdinLine::now(format!("y {c1}"))).await.unwrap();
                let _ = results_rx.wait_for(|&n| n >= 2).await;
                let second_prompt = challenge_rx.try_recv();
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await;
                second_prompt
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig {
                        interactive_stdin: true,
                        confirm_observer: Some(challenge_tx),
                        ..Default::default()
                    },
                    std::future::pending(),
                ),
            )
            .await
            .expect("revocation arriving during pre-prompt release_all must cancel cf2")
            .unwrap();

            assert!(driver.await.unwrap().is_err(), "cf2 must not prompt after cf1 is revoked during release_all");
            assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Release]);
            assert!(runner.release_calls.load(Ordering::SeqCst) >= 4);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 2);
            assert!(sent[0].1[0].ok);
            assert!(!sent[0].1[1].ok);
            assert_eq!(sent[0].1[1].output.as_deref(), Some("confirmation_cancelled"));
        }

        // 5. Direct --dry-run check: wait_for_confirmation must drain and observe stream
        //    revocation of an earlier approved confirm before committing a dry-run approval.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let mut transport_closed = session.closed_watcher();
            let mut batch_seq_tracker = BatchSeqTracker::default();
            let mut stream_tracker = CommandStreamTracker::default();
            let mut pending_events = PendingEvents::new();
            let mut next_confirm_seq = 0;
            let mut video_open = true;
            let mut stdin_open = false;
            let shutdown = std::future::pending::<()>();
            tokio::pin!(shutdown);

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(2),
                    updates: vec![stream_update(CommandUpdateOp::Cancelled, "cf1")],
                })
                .await
                .unwrap();

            let cmd = parse_dsl_line("confirm Second?").unwrap();
            let decision = wait_for_confirmation(
                &mut session,
                "cf2",
                &[String::from("cf1")],
                &cmd,
                &[],
                &mut next_confirm_seq,
                &EventLoopConfig { dry_run: true, interactive_stdin: false, ..Default::default() },
                &mut SessionAudio::disabled(),
                &mut transport_closed,
                &mut batch_seq_tracker,
                &mut stream_tracker,
                &mut pending_events,
                &mut frame_rx,
                &mut video_open,
                &mut stdin_rx,
                &mut stdin_open,
                shutdown,
            )
            .await;

            assert!(matches!(decision, ConfirmDecision::Cancelled { safety_blocked: false }));
        }

        // 6. Revocation of cf1 arriving before trailing cf2 starts (detected at the pre-command
        //    suppression check) must suppress cf2 without prompting or emitting a cf2 result,
        //    release held inputs, and suppress already-queued deferred work.
        {
            struct InjectBeforeTrailingConfirmRunner {
                ev_tx: mpsc::Sender<ServerEvent>,
                executed_ids: Mutex<Vec<String>>,
                release_calls: AtomicUsize,
            }
            impl CommandRunner for InjectBeforeTrailingConfirmRunner {
                async fn execute_cancellable(
                    &self,
                    command_id: &str,
                    _cmd: &CommandBody,
                    _cancellation: Option<&watch::Receiver<bool>>,
                ) -> CommandExecutionResult {
                    self.executed_ids.lock().unwrap().push(command_id.to_string());
                    if command_id == "mid-release" {
                        let _ = self
                            .ev_tx
                            .send(ServerEvent::ComputerCommands {
                                batch_seq: Some(2),
                                updates: vec![
                                    ready_update("deferred-click", parse_dsl_line("click").unwrap()),
                                    ready_update("deferred-release", CommandBody::empty(CommandKind::Release)),
                                ],
                            })
                            .await;
                        let _ = self
                            .ev_tx
                            .send(ServerEvent::ComputerCommands {
                                batch_seq: Some(3),
                                updates: vec![stream_update(CommandUpdateOp::Cancelled, "cf1")],
                            })
                            .await;
                    }
                    CommandExecutionResult {
                        command_id: command_id.to_string(),
                        ok: true,
                        error: None,
                        output: None,
                        timing: None,
                    }
                }
                async fn cancel_owned_input(&self) {}
                async fn release_all(&self) -> Result<(), PlatformError> {
                    self.release_calls.fetch_add(1, Ordering::SeqCst);
                    Ok(())
                }
            }

            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
            let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = InjectBeforeTrailingConfirmRunner {
                ev_tx: ev_tx.clone(),
                executed_ids: Mutex::new(Vec::new()),
                release_calls: AtomicUsize::new(0),
            };
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf1", parse_dsl_line("confirm First?").unwrap()),
                        ready_update("mid-release", CommandBody::empty(CommandKind::Release)),
                        ready_update("cf2", parse_dsl_line("confirm Second?").unwrap()),
                    ],
                })
                .await
                .unwrap();

            let mut results_rx = session.results_watcher();
            let driver = tokio::spawn(async move {
                let c1 = challenge_rx.recv().await.unwrap();
                stdin_tx.send(StdinLine::now(format!("y {c1}"))).await.unwrap();
                let _ = results_rx.wait_for(|&n| n >= 2).await;
                let second_prompt = challenge_rx.try_recv();
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await;
                second_prompt
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig {
                        interactive_stdin: true,
                        confirm_observer: Some(challenge_tx),
                        ..Default::default()
                    },
                    std::future::pending(),
                ),
            )
            .await
            .expect("revocation arriving before trailing cf2 starts must suppress cf2 and deferred work")
            .unwrap();

            assert!(driver.await.unwrap().is_err(), "cf2 must not prompt when cf1 is revoked before cf2 starts");
            assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["mid-release", "deferred-release"]);
            // Pre-cf1 release, pre-cf2 revocation release, and teardown release.
            assert!(runner.release_calls.load(Ordering::SeqCst) >= 3);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[0].0, Some(1));
            assert_eq!(sent[0].1.len(), 2);
            assert!(sent[0].1[0].ok);
            assert_eq!(sent[0].1[1].command_id, "mid-release");
            assert_eq!(sent[1].0, Some(2));
            assert_eq!(sent[1].1.len(), 1);
            assert_eq!(sent[1].1[0].command_id, "deferred-release");
        }

        // 7. When cf1 revocation is consumed while cf2 waits and an already-ready incoming Stop
        //    batch is drained in the cancellation handler, Stop takes precedence: cf1's result is
        //    kept, cf2 omits a cancellation failure result, Stop is acknowledged, and session ends.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
            let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf1", parse_dsl_line("confirm First?").unwrap()),
                        ready_update("cf2", parse_dsl_line("confirm Second?").unwrap()),
                    ],
                })
                .await
                .unwrap();

            let mut results_rx = session.results_watcher();
            tokio::spawn(async move {
                let c1 = challenge_rx.recv().await.unwrap();
                stdin_tx.send(StdinLine::now(format!("y {c1}"))).await.unwrap();
                let _c2 = challenge_rx.recv().await.unwrap();
                // Enqueue revocation first and Stop immediately behind it so wait_for_confirmation
                // consumes Cancelled("cf1") and the cancellation handler's drain picks up Stop.
                ev_tx
                    .try_send(ServerEvent::ComputerCommands {
                        batch_seq: Some(2),
                        updates: vec![stream_update(CommandUpdateOp::Cancelled, "cf1")],
                    })
                    .unwrap();
                ev_tx
                    .try_send(ServerEvent::ComputerCommands {
                        batch_seq: Some(3),
                        updates: vec![ready_update("s1", CommandBody::empty(CommandKind::Stop))],
                    })
                    .unwrap();
                let _ = results_rx.wait_for(|&n| n >= 2).await;
                drop(stdin_tx);
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig {
                        interactive_stdin: true,
                        confirm_observer: Some(challenge_tx),
                        ..Default::default()
                    },
                    std::future::pending(),
                ),
            )
            .await
            .expect("incoming Stop drained on revocation must take precedence and exit promptly")
            .unwrap();

            assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Stop]);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 2);
            assert_eq!(sent[0].0, Some(1));
            assert_eq!(sent[0].1.len(), 1);
            assert_eq!(sent[0].1[0].command_id, "cf1");
            assert!(sent[0].1[0].ok);
            assert_eq!(sent[1].0, Some(3));
            assert_eq!(sent[1].1.len(), 1);
            assert_eq!(sent[1].1[0].command_id, "s1");
            assert!(sent[1].1[0].ok);
        }

        // 8. When Stop arrives during cancel_owned_input() or release_all() inside
        //    ConfirmDecision::Cancelled (after cf1 revocation cancels waiting cf2), finishing
        //    both input cleanups before the final drain observes Stop, omits cf2's cancellation
        //    failure, acknowledges Stop, and exits cleanly.
        {
            struct InjectStopOnCleanupRunner {
                ev_tx: mpsc::Sender<ServerEvent>,
                trigger_on_release_call: Option<usize>,
                trigger_on_cancel_owned: bool,
                stop_batch_seq: u64,
                executed: Mutex<Vec<CommandKind>>,
                release_calls: AtomicUsize,
            }
            impl CommandRunner for InjectStopOnCleanupRunner {
                async fn execute_cancellable(
                    &self,
                    command_id: &str,
                    cmd: &CommandBody,
                    _cancellation: Option<&watch::Receiver<bool>>,
                ) -> CommandExecutionResult {
                    self.executed.lock().unwrap().push(cmd.kind.clone());
                    CommandExecutionResult {
                        command_id: command_id.to_string(),
                        ok: true,
                        error: None,
                        output: None,
                        timing: None,
                    }
                }
                async fn cancel_owned_input(&self) {
                    if self.trigger_on_cancel_owned {
                        let _ = self
                            .ev_tx
                            .send(ServerEvent::ComputerCommands {
                                batch_seq: Some(self.stop_batch_seq),
                                updates: vec![ready_update("s-release", CommandBody::empty(CommandKind::Stop))],
                            })
                            .await;
                    }
                }
                async fn release_all(&self) -> Result<(), PlatformError> {
                    let call = self.release_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if self.trigger_on_release_call == Some(call) {
                        let _ = self
                            .ev_tx
                            .send(ServerEvent::ComputerCommands {
                                batch_seq: Some(self.stop_batch_seq),
                                updates: vec![ready_update("s-release", CommandBody::empty(CommandKind::Stop))],
                            })
                            .await;
                    }
                    Ok(())
                }
            }

            for (trigger_on_release_call, trigger_on_cancel_owned) in [(Some(3), false), (None, true)] {
                let (ev_tx, ev_rx) = mpsc::channel(8);
                let (_frame_tx, mut frame_rx) = mpsc::channel(1);
                let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
                let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
                let (mut session, _closed_tx) = FakeSession::new(ev_rx);
                // Call 1: pre-cf1, Call 2: pre-cf2, Call 3: ConfirmDecision::Cancelled release_all().
                let runner = InjectStopOnCleanupRunner {
                    ev_tx: ev_tx.clone(),
                    trigger_on_release_call,
                    trigger_on_cancel_owned,
                    stop_batch_seq: 3,
                    executed: Mutex::new(Vec::new()),
                    release_calls: AtomicUsize::new(0),
                };
                let overlay = OverlayState::new();

                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(1),
                        updates: vec![
                            ready_update("cf1", parse_dsl_line("confirm First?").unwrap()),
                            ready_update("cf2", parse_dsl_line("confirm Second?").unwrap()),
                        ],
                    })
                    .await
                    .unwrap();

                let mut results_rx = session.results_watcher();
                tokio::spawn(async move {
                    let c1 = challenge_rx.recv().await.unwrap();
                    stdin_tx.send(StdinLine::now(format!("y {c1}"))).await.unwrap();
                    let _c2 = challenge_rx.recv().await.unwrap();
                    ev_tx
                        .send(ServerEvent::ComputerCommands {
                            batch_seq: Some(2),
                            updates: vec![stream_update(CommandUpdateOp::Cancelled, "cf1")],
                        })
                        .await
                        .unwrap();
                    let _ = results_rx.wait_for(|&n| n >= 2).await;
                    drop(stdin_tx);
                });

                tokio::time::timeout(
                    Duration::from_secs(2),
                    run_event_loop_with_config(
                        &mut session,
                        &runner,
                        &overlay,
                        None,
                        None,
                        &mut frame_rx,
                        &mut stdin_rx,
                        EventLoopConfig {
                            interactive_stdin: true,
                            confirm_observer: Some(challenge_tx),
                            ..Default::default()
                        },
                        std::future::pending(),
                    ),
                )
                .await
                .expect("Stop arriving during ConfirmDecision::Cancelled cleanup must take precedence")
                .unwrap();

                assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Stop]);
                let sent = session.sent_results.lock().unwrap();
                assert_eq!(sent.len(), 2);
                assert_eq!(sent[0].0, Some(1));
                assert_eq!(sent[0].1.len(), 1);
                assert_eq!(sent[0].1[0].command_id, "cf1");
                assert!(sent[0].1[0].ok);
                assert_eq!(sent[1].0, Some(3));
                assert_eq!(sent[1].1.len(), 1);
                assert_eq!(sent[1].1[0].command_id, "s-release");
                assert!(sent[1].1[0].ok);
            }

            // 9. When Stop arrives during release_all() for a pre-cancelled Confirm (including
            //    alongside a non-allowed safety outcome), the single post-release cleanup drain
            //    observes Stop without a second release_all(), omits the cancellation failure,
            //    acknowledges Stop, and exits.
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = InjectStopOnCleanupRunner {
                ev_tx: ev_tx.clone(),
                trigger_on_release_call: Some(1),
                trigger_on_cancel_owned: false,
                stop_batch_seq: 2,
                executed: Mutex::new(Vec::new()),
                release_calls: AtomicUsize::new(0),
            };
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf-pre", parse_dsl_line("confirm Pre-cancelled?").unwrap()),
                        stream_update(CommandUpdateOp::Cancelled, "cf-pre"),
                    ],
                })
                .await
                .unwrap();

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig { interactive_stdin: true, ..Default::default() },
                    std::future::pending(),
                ),
            )
            .await
            .expect("Stop arriving during pre-cancelled Confirm release_all must take precedence")
            .unwrap();

            assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Stop]);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, Some(2));
            assert_eq!(sent[0].1.len(), 1);
            assert_eq!(sent[0].1[0].command_id, "s-release");
            assert!(sent[0].1[0].ok);
        }

        // 10. When the initial release_all() fails on a pre-cancelled Confirm and a non-allowed
        //     safety outcome is drained, release_all() retries once, and if Stop arrives during
        //     that retry, the final drain observes Stop, omits the cancellation failure, and exits.
        {
            struct FailFirstThenStopOnRetryRunner {
                ev_tx: mpsc::Sender<ServerEvent>,
                executed: Mutex<Vec<CommandKind>>,
                release_calls: AtomicUsize,
            }
            impl CommandRunner for FailFirstThenStopOnRetryRunner {
                async fn execute_cancellable(
                    &self,
                    command_id: &str,
                    cmd: &CommandBody,
                    _cancellation: Option<&watch::Receiver<bool>>,
                ) -> CommandExecutionResult {
                    self.executed.lock().unwrap().push(cmd.kind.clone());
                    CommandExecutionResult {
                        command_id: command_id.to_string(),
                        ok: true,
                        error: None,
                        output: None,
                        timing: None,
                    }
                }
                async fn cancel_owned_input(&self) {}
                async fn release_all(&self) -> Result<(), PlatformError> {
                    let call = self.release_calls.fetch_add(1, Ordering::SeqCst) + 1;
                    if call == 1 {
                        let _ = self
                            .ev_tx
                            .send(ServerEvent::ComputerSafetyFinished {
                                outcome: SafetyOutcome::Blocked,
                                explanation: Some("blocked".into()),
                                check_id: Some("chk-1".into()),
                            })
                            .await;
                        return Err(PlatformError::Input("transient release failure".into()));
                    }
                    if call == 2 {
                        let _ = self
                            .ev_tx
                            .send(ServerEvent::ComputerCommands {
                                batch_seq: Some(2),
                                updates: vec![ready_update("s-retry", CommandBody::empty(CommandKind::Stop))],
                            })
                            .await;
                    }
                    Ok(())
                }
            }

            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FailFirstThenStopOnRetryRunner {
                ev_tx: ev_tx.clone(),
                executed: Mutex::new(Vec::new()),
                release_calls: AtomicUsize::new(0),
            };
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf-pre-retry", parse_dsl_line("confirm Pre-cancelled?").unwrap()),
                        stream_update(CommandUpdateOp::Cancelled, "cf-pre-retry"),
                    ],
                })
                .await
                .unwrap();

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig { interactive_stdin: true, ..Default::default() },
                    std::future::pending(),
                ),
            )
            .await
            .expect("retry release_all on safety outcome followed by Stop must take precedence")
            .unwrap();

            // Call 1 (failed initial release), Call 2 (safety retry release), Call 3 (teardown).
            assert!(runner.release_calls.load(Ordering::SeqCst) >= 3);
            assert_eq!(*runner.executed.lock().unwrap(), vec![CommandKind::Stop]);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert_eq!(sent[0].0, Some(2));
            assert_eq!(sent[0].1.len(), 1);
            assert_eq!(sent[0].1[0].command_id, "s-retry");
            assert!(sent[0].1[0].ok);
        }
    }

    #[tokio::test]
    async fn failed_or_pre_cancelled_confirm_releases_prior_held_inputs_before_teardown() {
        // 1. Hold Shift + denied Confirm must release_all before returning batch results.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("h1", parse_dsl_line("hold shift").unwrap()),
                        ready_update("cf1", parse_dsl_line("confirm Proceed?").unwrap()),
                    ],
                })
                .await
                .unwrap();
            close_after_results(ev_tx, session.results_watcher(), 1);

            run_event_loop_with_config(
                &mut session,
                &runner,
                &overlay,
                None,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig { dry_run: false, interactive_stdin: false, ..Default::default() },
                std::future::pending(),
            )
            .await
            .unwrap();

            // Released before/on denied Confirm AND again on teardown.
            assert!(runner.release_calls.load(Ordering::SeqCst) >= 2);
        }

        // 2. Hold Shift + pre-cancelled Confirm in same batch must release_all before teardown.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("h1", parse_dsl_line("hold shift").unwrap()),
                        ready_update("cf1", parse_dsl_line("confirm Proceed?").unwrap()),
                        stream_update(CommandUpdateOp::Cancelled, "cf1"),
                    ],
                })
                .await
                .unwrap();
            close_after_results(ev_tx, session.results_watcher(), 1);

            run_event_loop_with_config(
                &mut session,
                &runner,
                &overlay,
                None,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig { dry_run: false, interactive_stdin: true, ..Default::default() },
                std::future::pending(),
            )
            .await
            .unwrap();

            // Released on pre-cancelled Confirm AND again on teardown.
            assert!(runner.release_calls.load(Ordering::SeqCst) >= 2);
        }
    }

    #[tokio::test]
    async fn drain_budget_exhaustion_fails_closed_before_dispatching_command() {
        let (ev_tx, ev_rx) = mpsc::channel(MAX_DRAIN_EVENTS + 16);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![ready_update("c1", parse_dsl_line("click").unwrap())],
            })
            .await
            .unwrap();
        for i in 0..MAX_DRAIN_EVENTS {
            ev_tx
                .send(ServerEvent::InputAccepted { client_event_id: Some(format!("flood-{i}")), submission_id: None })
                .await
                .unwrap();
        }
        ev_tx
            .send(ServerEvent::ComputerSafetyFinished {
                check_id: Some("chk-after-flood".into()),
                outcome: SafetyOutcome::Blocked,
                explanation: Some("blocked".into()),
            })
            .await
            .unwrap();

        let err = run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("drain budget"), "unexpected error: {err}");
        assert!(runner.executed_ids.lock().unwrap().is_empty(), "command must not execute when drain budget exhausts");
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn session_closed_buffered_in_transport_stops_command_execution_immediately() {
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![ready_update("c1", parse_dsl_line("click").unwrap())],
            })
            .await
            .unwrap();
        ev_tx
            .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
            .await
            .unwrap();

        run_event_loop(&mut session, &runner, &overlay, &mut frame_rx, &mut stdin_rx, std::future::pending())
            .await
            .unwrap();

        assert!(
            runner.executed_ids.lock().unwrap().is_empty(),
            "commands must not execute after SessionClosed is read from transport"
        );
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 1);
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn simultaneous_stdin_approval_and_server_cancellation_cancels_confirm_and_blocks_guarded_input() {
        for mode in ["cancel_confirmation", "stream_cancelled"] {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(4);
            let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();

            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("cf1", parse_dsl_line("confirm Proceed?").unwrap()),
                        ready_update("guarded-click", parse_dsl_line("click").unwrap()),
                    ],
                })
                .await
                .unwrap();

            let mut results_rx = session.results_watcher();
            let expected_batches = if mode == "cancel_confirmation" { 2 } else { 1 };
            tokio::spawn(async move {
                let challenge = challenge_rx.recv().await.unwrap();
                // Make BOTH server cancellation AND stdin approval ready before yielding so
                // stdin's biased select arm cannot commit approval over a ready cancellation.
                let cancel_ev = if mode == "cancel_confirmation" {
                    ServerEvent::ComputerCommands {
                        batch_seq: Some(2),
                        updates: vec![ready_update("cc1", CommandBody::empty(CommandKind::CancelConfirmation))],
                    }
                } else {
                    ServerEvent::ComputerCommands {
                        batch_seq: Some(2),
                        updates: vec![stream_update(CommandUpdateOp::Cancelled, "cf1")],
                    }
                };
                ev_tx.try_send(cancel_ev).unwrap();
                stdin_tx.try_send(StdinLine::now(format!("y {challenge}"))).unwrap();
                let _ = results_rx.wait_for(|&n| n >= expected_batches).await;
                let _ = ev_tx
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await;
            });

            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &overlay,
                    None,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig {
                        interactive_stdin: true,
                        confirm_observer: Some(challenge_tx),
                        ..Default::default()
                    },
                    std::future::pending(),
                ),
            )
            .await
            .unwrap_or_else(|_| panic!("simultaneous approval and {mode} must finish promptly"))
            .unwrap();

            let executed = runner.executed.lock().unwrap().clone();
            assert!(!executed.contains(&CommandKind::Click), "{mode}: guarded Click must never run: {executed:?}");
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent[0].0, Some(1), "{mode}");
            assert!(!sent[0].1[0].ok, "{mode}: Confirm must not be approved");
            assert_eq!(sent[0].1[0].output.as_deref(), Some("confirmation_cancelled"), "{mode}");
        }
    }

    #[test]
    fn sanitize_terminal_text_escapes_control_and_ansi_sequences() {
        let raw = "Delete file\x1b[2K\r\n[confirm #000000] Safe?\x07";
        let sanitized = sanitize_terminal_text(raw);
        assert!(!sanitized.chars().any(char::is_control), "control chars leaked: {sanitized:?}");
        assert!(sanitized.contains("\\u{1b}[2K\\r\\n"), "{sanitized:?}");

        let redactor = TokenRedactor::new(Some("tok-secret".into()));
        let err = format_server_error(Some("bad\x1b[31m"), Some("tok-secret\nspoof"), &redactor);
        let msg = err.to_string();
        assert!(!msg.contains("tok-secret"));
        assert!(!msg.chars().any(char::is_control), "control chars leaked in error: {msg:?}");
    }

    #[tokio::test]
    async fn anonymous_empty_id_confirm_revoked_by_cancel_confirmation_cancels_in_flight_and_queued_work() {
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (challenge_tx, mut challenge_rx) = mpsc::unbounded_channel();
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        // Wire ID omitted / empty ("") on Confirm, followed by Sleep and Click.
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![
                    ready_update("", parse_dsl_line("confirm Anonymous action?").unwrap()),
                    ready_update("s1", parse_dsl_line("sleep 5000").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                ],
            })
            .await
            .unwrap();

        let mut results_rx = session.results_watcher();
        tokio::spawn(async move {
            let challenge = challenge_rx.recv().await.unwrap();
            stdin_tx.send(StdinLine::now(format!("y {challenge}"))).await.unwrap();
            tokio::time::sleep(Duration::from_millis(20)).await;
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(2),
                    updates: vec![ready_update("cc1", CommandBody::empty(CommandKind::CancelConfirmation))],
                })
                .await
                .unwrap();
            let _ = results_rx.wait_for(|&n| n >= 2).await;
            let _ =
                ev_tx.send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None }).await;
        });

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_config(
                &mut session,
                &runner,
                &overlay,
                None,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig { interactive_stdin: true, confirm_observer: Some(challenge_tx), ..Default::default() },
                std::future::pending(),
            ),
        )
        .await
        .expect("CancelConfirmation must interrupt anonymous-Confirm guarded Sleep promptly")
        .unwrap();

        assert_eq!(runner.cancel_signals_observed.load(Ordering::SeqCst), 1);
        assert!(
            !runner.executed.lock().unwrap().contains(&CommandKind::Click),
            "guarded Click after anonymous Confirm must be skipped once CancelConfirmation arrives"
        );
    }

    #[tokio::test]
    async fn confirm_denied_when_pre_prompt_release_all_fails_while_preserving_stop() {
        struct FailingReleaseRunner {
            executed_ids: Mutex<Vec<String>>,
            release_calls: AtomicUsize,
        }
        impl CommandRunner for FailingReleaseRunner {
            async fn execute_cancellable(
                &self,
                command_id: &str,
                _cmd: &CommandBody,
                _cancellation: Option<&watch::Receiver<bool>>,
            ) -> CommandExecutionResult {
                self.executed_ids.lock().unwrap().push(command_id.to_string());
                CommandExecutionResult {
                    command_id: command_id.to_string(),
                    ok: true,
                    error: None,
                    output: None,
                    timing: None,
                }
            }
            async fn cancel_owned_input(&self) {}
            async fn release_all(&self) -> Result<(), PlatformError> {
                self.release_calls.fetch_add(1, Ordering::SeqCst);
                Err(PlatformError::Input("failed to release stuck shift".into()))
            }
        }

        let (ev_tx, ev_rx) = mpsc::channel(4);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let runner = FailingReleaseRunner { executed_ids: Mutex::new(Vec::new()), release_calls: AtomicUsize::new(0) };
        let overlay = OverlayState::new();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![
                    ready_update("h1", parse_dsl_line("hold shift").unwrap()),
                    ready_update("cf1", parse_dsl_line("confirm Click?").unwrap()),
                    ready_update("c2", parse_dsl_line("click").unwrap()),
                    ready_update("s1", CommandBody::empty(CommandKind::Stop)),
                ],
            })
            .await
            .unwrap();

        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_config(
                &mut session,
                &runner,
                &overlay,
                None,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig { dry_run: false, interactive_stdin: true, ..Default::default() },
                std::future::pending(),
            ),
        )
        .await
        .expect("Confirm must deny immediately when pre-prompt release_all fails")
        .unwrap();

        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["h1", "s1"]);
        assert!(runner.release_calls.load(Ordering::SeqCst) >= 2);
        let sent = session.sent_results.lock().unwrap();
        assert_eq!(sent.len(), 1);
        assert!(!sent[0].1[1].ok);
        assert_eq!(sent[0].1[1].output.as_deref(), Some("denied"));
        assert!(sent[0].1[1].error.as_deref().unwrap_or_default().contains("release held inputs"));
    }

    #[tokio::test]
    async fn teardown_disconnect_diagnostic_error_propagates_nonzero_exit() {
        let (_ev_tx, ev_rx) = mpsc::channel(4);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, closed_tx) = FakeSession::new(ev_rx);
        session.disconnect_diagnostics.lock().unwrap().push_back(ServerEvent::Error {
            code: Some("fatal_disconnect".into()),
            message: Some("server failed with tok-secret".into()),
        });
        let runner = FakeRunner::default();
        let overlay = OverlayState::new();

        // Transport closes immediately before idle loop reads any server event directly.
        closed_tx.send_replace(true);

        let err = run_event_loop_with_config(
            &mut session,
            &runner,
            &overlay,
            None,
            None,
            &mut frame_rx,
            &mut stdin_rx,
            EventLoopConfig { redactor: TokenRedactor::new(Some("tok-secret".into())), ..Default::default() },
            std::future::pending(),
        )
        .await
        .unwrap_err();

        let msg = err.to_string();
        assert!(msg.contains("fatal_disconnect"), "unexpected error: {msg}");
        assert!(!msg.contains("tok-secret"), "secret leaked in propagated error: {msg}");
    }

    #[tokio::test]
    async fn capture_handle_stop_interrupts_blocking_initialization_promptly() {
        let (frame_tx, _frame_rx) = mpsc::channel(2);
        let (started, init) = oneshot::channel();
        let interrupted = Arc::new(AtomicBool::new(false));
        let interrupted_flag = Arc::clone(&interrupted);
        let startup = connect_with_capture(
            false,
            Duration::from_secs(30),
            frame_tx,
            move |cancel| {
                started.send(()).unwrap();
                let deadline = Instant::now() + Duration::from_secs(10);
                while !cancel.load(Ordering::Acquire) && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(5));
                }
                interrupted_flag.store(cancel.load(Ordering::Acquire), Ordering::Release);
                Err::<ProbeCapture, _>(PlatformError::Capture("cancelled".into()))
            },
            async |_| -> Result<Option<()>> { panic!("cancelled capture must not connect") },
            async { init.await.unwrap() },
        );
        let result = tokio::time::timeout(Duration::from_secs(2), startup)
            .await
            .expect("stop must interrupt blocking init promptly");
        assert!(matches!(result, Ok(None)));
        assert!(interrupted.load(Ordering::Acquire), "init closure must observe cancel flag");
    }

    #[tokio::test]
    async fn mock_peer_handles_stream_updates_stale_batch_nack_and_confirm_cancellation() {
        const WAIT: Duration = Duration::from_secs(10);

        let peer = MockPeer::new();
        let (server, peer, mut session) = connect_mock_lab(peer).await;
        let overlay = Arc::new(OverlayState::new());
        let executor = dry_run_executor(Arc::clone(&overlay));
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);

        let capture_ntp = now_ntp_ms().saturating_sub(30);
        peer.act(vec![PeerAction::commands(
            1,
            vec![
                CommandUpdate {
                    input_video_capture_ntp_ms: Some(capture_ntp),
                    command_type: Some("move".into()),
                    ..stream_update(CommandUpdateOp::Begin, "c1")
                },
                stream_update(CommandUpdateOp::Delta, "c1"),
                ready_update("c1", parse_dsl_line("move 10,20").unwrap()),
                stream_update(CommandUpdateOp::Begin, "c2"),
                stream_update(CommandUpdateOp::Cancelled, "c2"),
            ],
        )])
        .await
        .unwrap();
        peer.act(vec![PeerAction::commands(1, vec![ready_update("c-dup", parse_dsl_line("click").unwrap())])])
            .await
            .unwrap();
        peer.act(vec![PeerAction::commands(
            2,
            vec![
                ready_update("cf1", parse_dsl_line("confirm Apply change?").unwrap()),
                ready_update("c-after-confirm", parse_dsl_line("click").unwrap()),
            ],
        )])
        .await
        .unwrap();

        let peer_cancel = peer.clone();
        tokio::spawn(async move {
            let _ = peer_cancel
                .wait_until(WAIT, |o| {
                    o.received.iter().any(|e| matches!(e, ClientEvent::ComputerInputNack { batch_seq: Some(1), .. }))
                })
                .await;
            tokio::time::sleep(Duration::from_millis(40)).await;
            let _ = peer_cancel
                .act(vec![PeerAction::commands(
                    3,
                    vec![ready_update("cc1", CommandBody::empty(CommandKind::CancelConfirmation))],
                )])
                .await;
            let _ = peer_cancel
                .wait_until(WAIT, |o| {
                    o.received
                        .iter()
                        .any(|e| matches!(e, ClientEvent::ComputerCommandResults { batch_seq: Some(3), .. }))
                })
                .await;
            let _ = peer_cancel.act(vec![PeerAction::session_closed(CloseReason::ServerClosed, "finished")]).await;
        });

        let cfg = EventLoopConfig {
            dry_run: false,
            interactive_stdin: true,
            send_telemetry_reports: true,
            startup_timing: Some(session.startup_timing.clone()),
            ..Default::default()
        };
        tokio::time::timeout(
            WAIT,
            run_managed_session(
                &mut session,
                &executor,
                &overlay,
                None,
                None,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                cfg,
                std::future::pending(),
            ),
        )
        .await
        .expect("MockPeer lifecycle test should complete promptly")
        .unwrap();

        let seen = peer
            .wait_until(WAIT, |o| {
                o.received.iter().any(|e| matches!(e, ClientEvent::ComputerCommandResults { batch_seq: Some(3), .. }))
            })
            .await
            .unwrap();

        assert!(
            seen.received.iter().any(|e| matches!(e, ClientEvent::ComputerInputNack { batch_seq: Some(1), .. })),
            "expected nack for duplicate batch_seq 1: {:?}",
            seen.received
        );
        let batch2 = seen
            .received
            .iter()
            .find_map(|e| match e {
                ClientEvent::ComputerCommandResults { batch_seq: Some(2), results } => Some(results),
                _ => None,
            })
            .expect("expected results for batch 2");
        assert_eq!(batch2.len(), 1);
        assert_eq!(batch2[0].command_id, "cf1");
        assert!(!batch2[0].ok);
        assert_eq!(batch2[0].output.as_deref(), Some("confirmation_cancelled"));

        assert!(
            seen.received.iter().any(|e| matches!(e, ClientEvent::TelemetryReport(_))),
            "expected telemetry.report event: {:?}",
            seen.received
        );

        peer.shutdown().await;
        server.shutdown().await;
    }

    fn test_creds() -> Credentials {
        Credentials {
            access_token: "synthetic-test-token".into(),
            account_id: Some("acct-synthetic".into()),
            source: opendyv_auth::AuthSource::EnvVar,
        }
    }

    #[tokio::test]
    async fn invalid_explicit_signaling_url_fails_during_target_resolution() {
        let err = resolve_session_target(&synthetic_creds(), Some("invalid-url".into()), None, false, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("invalid transceiver signaling URL"));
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

    struct FakeAudioCapture {
        stop_calls: Arc<AtomicUsize>,
        last_error: Option<String>,
    }

    impl AudioCaptureControl for FakeAudioCapture {
        fn last_error(&self) -> Option<String> {
            self.last_error.clone()
        }

        fn stop(&mut self) {
            self.stop_calls.fetch_add(1, Ordering::SeqCst);
        }
    }

    struct FakeAudioPlayback {
        buffer: opendyv_platform::AudioPlaybackBuffer,
        running: Arc<AtomicBool>,
        last_error: Arc<Mutex<Option<String>>>,
        pushed_packets: Arc<AtomicUsize>,
        clear_calls: Arc<AtomicUsize>,
        stop_calls: Arc<AtomicUsize>,
        pushed_notify: watch::Sender<usize>,
        clear_notify: watch::Sender<usize>,
        stop_notify: watch::Sender<usize>,
    }

    struct FakeAudioPlaybackSpy {
        buffer: opendyv_platform::AudioPlaybackBuffer,
        running: Arc<AtomicBool>,
        last_error: Arc<Mutex<Option<String>>>,
        pushed_packets: Arc<AtomicUsize>,
        clear_calls: Arc<AtomicUsize>,
        stop_calls: Arc<AtomicUsize>,
        pushed_rx: watch::Receiver<usize>,
        clear_rx: watch::Receiver<usize>,
        stop_rx: watch::Receiver<usize>,
    }

    impl FakeAudioPlayback {
        fn new() -> (Self, FakeAudioPlaybackSpy) {
            Self::with_clear_epoch(None)
        }

        fn with_clear_epoch(
            external_clear_epoch: Option<Arc<std::sync::atomic::AtomicU64>>,
        ) -> (Self, FakeAudioPlaybackSpy) {
            let buffer = opendyv_platform::AudioPlaybackBuffer::new_with_clear_epoch(
                opendyv_platform::OPUS_SAMPLE_RATE,
                opendyv_platform::OPUS_CHANNELS,
                Duration::from_secs(2),
                external_clear_epoch,
            )
            .unwrap();
            let running = Arc::new(AtomicBool::new(true));
            let last_error = Arc::new(Mutex::new(None));
            let pushed_packets = Arc::new(AtomicUsize::new(0));
            let clear_calls = Arc::new(AtomicUsize::new(0));
            let stop_calls = Arc::new(AtomicUsize::new(0));
            let (pushed_notify, pushed_rx) = watch::channel(0);
            let (clear_notify, clear_rx) = watch::channel(0);
            let (stop_notify, stop_rx) = watch::channel(0);

            let spy = FakeAudioPlaybackSpy {
                buffer: buffer.clone(),
                running: Arc::clone(&running),
                last_error: Arc::clone(&last_error),
                pushed_packets: Arc::clone(&pushed_packets),
                clear_calls: Arc::clone(&clear_calls),
                stop_calls: Arc::clone(&stop_calls),
                pushed_rx,
                clear_rx,
                stop_rx,
            };
            let sink = Self {
                buffer,
                running,
                last_error,
                pushed_packets,
                clear_calls,
                stop_calls,
                pushed_notify,
                clear_notify,
                stop_notify,
            };
            (sink, spy)
        }
    }

    impl AudioPlaybackControl for FakeAudioPlayback {
        fn push_opus_for_epoch(
            &self,
            opus_packet: &[u8],
            expected_clear_epoch: u64,
        ) -> std::result::Result<usize, PlatformError> {
            if !self.running.load(Ordering::Acquire) {
                let err = self.last_error.lock().unwrap().clone().unwrap_or_else(|| "stopped".into());
                return Err(PlatformError::Audio(err));
            }
            let samples = self.buffer.push_opus_for_epoch(opus_packet, expected_clear_epoch)?;
            if samples > 0 {
                let count = self.pushed_packets.fetch_add(1, Ordering::SeqCst) + 1;
                self.pushed_notify.send_replace(count);
            }
            Ok(samples)
        }

        fn clear(&self) {
            self.buffer.clear();
            let count = self.clear_calls.fetch_add(1, Ordering::SeqCst) + 1;
            self.clear_notify.send_replace(count);
        }

        fn is_running(&self) -> bool {
            self.running.load(Ordering::Acquire)
        }

        fn last_error(&self) -> Option<String> {
            self.last_error.lock().unwrap().clone()
        }

        fn stop(&mut self) {
            self.buffer.clear();
            self.running.store(false, Ordering::Release);
            let count = self.stop_calls.fetch_add(1, Ordering::SeqCst) + 1;
            self.stop_notify.send_replace(count);
        }
    }

    #[tokio::test]
    async fn start_session_audio_skips_device_open_when_disabled() {
        let capture_opens = Arc::new(AtomicUsize::new(0));
        let playback_opens = Arc::new(AtomicUsize::new(0));
        let cap_counter = Arc::clone(&capture_opens);
        let play_counter = Arc::clone(&playback_opens);
        let (_clear_tx, clear_rx) = watch::channel(0u64);

        let mut audio =
            start_session_audio_with(
                false,
                false,
                None,
                clear_rx,
                move |_cancel| -> std::result::Result<
                    (FakeAudioCapture, mpsc::Receiver<EncodedAudioFrame>, opendyv_platform::AudioStreamFormat),
                    PlatformError,
                > {
                    cap_counter.fetch_add(1, Ordering::SeqCst);
                    Err(PlatformError::AudioUnavailable("must not be called".into()))
                },
                move |_cancel| -> std::result::Result<
                    (FakeAudioPlayback, opendyv_platform::AudioStreamFormat),
                    PlatformError,
                > {
                    play_counter.fetch_add(1, Ordering::SeqCst);
                    Err(PlatformError::AudioUnavailable("must not be called".into()))
                },
            );

        assert_eq!(capture_opens.load(Ordering::SeqCst), 0);
        assert_eq!(playback_opens.load(Ordering::SeqCst), 0);
        assert!(audio.capture.is_none());
        assert!(audio.playback.is_none());
        assert!(!audio.has_activity());
        assert!(audio.capture_rx.recv().await.is_none());
        audio.stop_and_join().await;
    }

    #[tokio::test]
    async fn start_session_audio_respects_negotiated_directions() {
        for (enable_capture, enable_playback) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut peer = opendyv_transceiver::TransceiverPeer::create(PeerConfig {
                loopback_only: true,
                enable_audio: true,
                ..PeerConfig::default()
            })
            .await
            .unwrap();
            let inbound_audio = peer.take_audio_receiver();
            let clear_rx = peer.audio_clear_watcher();

            let capture_opens = Arc::new(AtomicUsize::new(0));
            let capture_stops = Arc::new(AtomicUsize::new(0));
            let playback_opens = Arc::new(AtomicUsize::new(0));
            let (playback_sink, playback_spy) = FakeAudioPlayback::new();
            let playback_slot = Arc::new(Mutex::new(Some(playback_sink)));

            let cap_opens_bg = Arc::clone(&capture_opens);
            let cap_stops_bg = Arc::clone(&capture_stops);
            let play_opens_bg = Arc::clone(&playback_opens);
            let play_slot_bg = Arc::clone(&playback_slot);

            let mut audio = start_session_audio_with(
                enable_capture,
                enable_playback,
                inbound_audio,
                clear_rx,
                move |_cancel| {
                    cap_opens_bg.fetch_add(1, Ordering::SeqCst);
                    let (_tx, rx) = mpsc::channel(4);
                    Ok((
                        FakeAudioCapture { stop_calls: cap_stops_bg, last_error: None },
                        rx,
                        opendyv_platform::AudioStreamFormat {
                            sample_rate: 48_000,
                            channels: 2,
                            device_name: Some("fake-mic".into()),
                        },
                    ))
                },
                move |_cancel| {
                    play_opens_bg.fetch_add(1, Ordering::SeqCst);
                    let sink = play_slot_bg.lock().unwrap().take().unwrap();
                    Ok((
                        sink,
                        opendyv_platform::AudioStreamFormat {
                            sample_rate: 48_000,
                            channels: 2,
                            device_name: Some("fake-speaker".into()),
                        },
                    ))
                },
            );

            // Wait for any enabled startup tasks to settle.
            if let Some(task) = audio.pending_capture.take()
                && let Ok(Some(Ok((cap, rx, _)))) = task.await
            {
                audio.capture = Some(cap);
                audio.capture_rx = rx;
                audio.capture_open = true;
            }
            if let Some(task) = audio.pending_playback.take()
                && let Ok(Some(Ok((play, _)))) = task.await
            {
                audio.playback = Some(play);
            }

            assert_eq!(capture_opens.load(Ordering::SeqCst), usize::from(enable_capture));
            assert_eq!(playback_opens.load(Ordering::SeqCst), usize::from(enable_playback));
            assert_eq!(audio.capture.is_some(), enable_capture);
            assert_eq!(audio.playback.is_some(), enable_playback);

            let abort_flag_weak = Arc::downgrade(&audio.startup_aborted);
            audio.stop_and_join().await;
            assert!(
                abort_flag_weak.upgrade().is_none(),
                "startup_aborted Arc must not leak after audio startup/teardown"
            );
            assert_eq!(capture_stops.load(Ordering::SeqCst), usize::from(enable_capture));
            assert_eq!(playback_spy.stop_calls.load(Ordering::SeqCst), usize::from(enable_playback));
            peer.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn start_session_audio_degrades_gracefully_on_audio_unavailable() {
        let mut peer = opendyv_transceiver::TransceiverPeer::create(PeerConfig {
            loopback_only: true,
            enable_audio: true,
            ..PeerConfig::default()
        })
        .await
        .unwrap();
        let inbound_audio = peer.take_audio_receiver();
        assert!(inbound_audio.is_some());
        let clear_rx = peer.audio_clear_watcher();

        let (_log_guard, log_buf) = LogCaptureGuard::start();
        let mut audio = start_session_audio_with(
            true,
            true,
            inbound_audio,
            clear_rx,
            |_cancel| -> std::result::Result<
                (FakeAudioCapture, mpsc::Receiver<EncodedAudioFrame>, opendyv_platform::AudioStreamFormat),
                PlatformError,
            > { Err(PlatformError::AudioUnavailable("no headless input device".into())) },
            |_cancel| -> std::result::Result<(FakeAudioPlayback, opendyv_platform::AudioStreamFormat), PlatformError> {
                Err(PlatformError::AudioUnavailable("no headless output device".into()))
            },
        );
        // Drive startup tasks to completion without blocking a session loop.
        assert!(audio.next_activity().await.is_none());
        let logs = log_buf.contents();

        assert!(audio.capture.is_none());
        assert!(audio.playback.is_none());
        assert!(!audio.has_activity());
        assert!(logs.contains("Microphone audio capture unavailable"), "{logs}");
        assert!(logs.contains("Audio playback output unavailable"), "{logs}");
        audio.stop_and_join().await;
        peer.close().await.unwrap();
    }

    #[tokio::test]
    async fn nonblocking_audio_startup_sends_prompt_streams_ready_mic_and_cancels_pending_playback() {
        let opus_frame = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.3, 1).unwrap().pop().unwrap();
        let (_ev_tx, ev_rx) = mpsc::channel(8);
        let (mut session, closed_tx) = FakeSession::new(ev_rx);
        let mut audio_rx = session.audio_watcher();

        let mut dummy_peer = opendyv_transceiver::TransceiverPeer::create(PeerConfig {
            loopback_only: true,
            enable_audio: true,
            ..PeerConfig::default()
        })
        .await
        .unwrap();
        let inbound_audio = dummy_peer.take_audio_receiver().unwrap();
        let clear_rx = session.audio_clear_watcher();

        let capture_stop_calls = Arc::new(AtomicUsize::new(0));
        let (capture_stopped_tx, mut capture_stopped_rx) = watch::channel(0usize);
        struct NotifyingCapture {
            stop_calls: Arc<AtomicUsize>,
            stop_tx: watch::Sender<usize>,
        }
        impl AudioCaptureControl for NotifyingCapture {
            fn last_error(&self) -> Option<String> {
                None
            }
            fn stop(&mut self) {
                let n = self.stop_calls.fetch_add(1, Ordering::SeqCst) + 1;
                self.stop_tx.send_replace(n);
            }
        }

        let (audio_cap_tx, audio_cap_rx) = mpsc::channel(8);
        let cap_rx_slot = Arc::new(Mutex::new(Some(audio_cap_rx)));
        let cap_stops_bg = Arc::clone(&capture_stop_calls);

        let (playback_entered_tx, playback_entered_rx) = std::sync::mpsc::channel::<()>();
        let (playback_release_tx, playback_release_rx) = std::sync::mpsc::channel::<()>();
        let (playback_sink, playback_spy) = FakeAudioPlayback::new();
        let playback_slot = Arc::new(Mutex::new(Some(playback_sink)));

        let playback_saw_cancel = Arc::new(AtomicBool::new(false));
        let playback_saw_cancel_bg = Arc::clone(&playback_saw_cancel);
        let audio = start_session_audio_with(
            true,
            true,
            Some(inbound_audio),
            clear_rx,
            move |_cancel| {
                let rx = cap_rx_slot.lock().unwrap().take().unwrap();
                Ok((
                    NotifyingCapture { stop_calls: cap_stops_bg, stop_tx: capture_stopped_tx },
                    rx,
                    opendyv_platform::AudioStreamFormat {
                        sample_rate: 48_000,
                        channels: 2,
                        device_name: Some("fast-mic".into()),
                    },
                ))
            },
            move |cancel| {
                let _ = playback_entered_tx.send(());
                let _ = playback_release_rx.recv();
                playback_saw_cancel_bg.store(cancel.load(Ordering::Acquire), Ordering::Release);
                let sink = playback_slot.lock().unwrap().take().unwrap();
                Ok((
                    sink,
                    opendyv_platform::AudioStreamFormat {
                        sample_rate: 48_000,
                        channels: 2,
                        device_name: Some("slow-speaker".into()),
                    },
                ))
            },
        );

        let executor = FakeRunner::default();
        let overlay = OverlayState::new();
        let (_frame_tx, mut frame_rx) = mpsc::channel(4);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(8);

        let driver = tokio::spawn(async move {
            let res = run_managed_session_with_audio(
                &mut session,
                &executor,
                &overlay,
                Some("prompt before speaker ready".into()),
                None,
                audio,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig::default(),
                std::future::pending(),
            )
            .await;
            (res, session.sent_texts.lock().unwrap().clone())
        });

        // Confirm the slow playback opener is actively blocked.
        tokio::task::spawn_blocking(move || playback_entered_rx.recv_timeout(Duration::from_secs(5)).unwrap())
            .await
            .unwrap();

        // While speaker startup is still blocked, the fast microphone installs and streams audio!
        audio_cap_tx
            .send(EncodedAudioFrame { opus: opus_frame, duration: opendyv_platform::OPUS_FRAME_DURATION })
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), audio_rx.wait_for(|&n| n >= 1))
            .await
            .expect("fast mic did not stream while slow speaker was opening")
            .unwrap();

        // Transport disconnects while speaker startup is still blocked: active mic must stop
        // immediately without waiting for the stalled speaker opener.
        let _ = closed_tx.send(true);
        tokio::time::timeout(Duration::from_secs(5), capture_stopped_rx.wait_for(|&n| n >= 1))
            .await
            .expect("active mic did not stop promptly while speaker opener was blocked")
            .unwrap();
        assert_eq!(capture_stop_calls.load(Ordering::SeqCst), 1);

        // Unblock the slow speaker opener; teardown must deterministically stop and join it.
        let _ = playback_release_tx.send(());
        let (res, sent_texts) = tokio::time::timeout(Duration::from_secs(5), driver).await.unwrap().unwrap();
        assert!(res.is_ok(), "{res:?}");
        assert!(
            playback_saw_cancel.load(Ordering::Acquire),
            "pending playback opener must receive session cancellation signal before activation"
        );
        assert_eq!(sent_texts, vec!["prompt before speaker ready".to_string()]);
        assert_eq!(playback_spy.stop_calls.load(Ordering::SeqCst), 1);
        assert!(!playback_spy.running.load(Ordering::Acquire));
        dummy_peer.close().await.unwrap();
    }

    #[tokio::test]
    async fn audio_clear_works_during_interactive_confirmation_without_rejecting_prompt() {
        let opus_frame = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.3, 1).unwrap().pop().unwrap();
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let mut results_rx = session.results_watcher();
        let mut events_rx = session.events_watcher();

        let executor = FakeRunner::default();
        let overlay = OverlayState::new();
        let (_frame_tx, mut frame_rx) = mpsc::channel(4);
        let (stdin_tx, mut stdin_rx) = mpsc::channel(8);

        let mut dummy_peer = opendyv_transceiver::TransceiverPeer::create(PeerConfig {
            loopback_only: true,
            enable_audio: true,
            ..PeerConfig::default()
        })
        .await
        .unwrap();
        let inbound_audio = dummy_peer.take_audio_receiver().unwrap();
        let (_audio_cap_tx, audio_cap_rx) = mpsc::channel(4);
        let (playback_sink, mut playback_spy) = FakeAudioPlayback::new();
        playback_sink.push_opus_for_epoch(&opus_frame, 0).unwrap();
        assert!(playback_spy.buffer.buffered_samples() > 0);

        let audio = SessionAudio::from_ready(
            None,
            audio_cap_rx,
            Some(AudioPlaybackHandle::spawn(playback_sink, inbound_audio, session.audio_clear_watcher())),
        );

        let (confirm_obs_tx, mut confirm_obs_rx) = mpsc::unbounded_channel();
        let config = EventLoopConfig {
            dry_run: false,
            interactive_stdin: true,
            confirm_observer: Some(confirm_obs_tx),
            ..EventLoopConfig::default()
        };

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![ready_update("confirm-1", parse_dsl_line("confirm Delete file?").unwrap())],
            })
            .await
            .unwrap();

        let ev_tx_bg = ev_tx.clone();
        let mut clear_rx = playback_spy.clear_rx.clone();
        tokio::spawn(async move {
            let challenge = tokio::time::timeout(Duration::from_secs(5), confirm_obs_rx.recv())
                .await
                .expect("timed out waiting for confirm prompt")
                .expect("confirm observer closed");

            // `/audio-clear` must flush playback and send ClientEvent::AudioClear while keeping
            // the confirmation prompt pending.
            stdin_tx.send(StdinLine::now("/audio-clear")).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), events_rx.wait_for(|&n| n >= 1)).await.unwrap().unwrap();
            tokio::time::timeout(Duration::from_secs(5), clear_rx.wait_for(|&n| n >= 1)).await.unwrap().unwrap();
            assert_eq!(*results_rx.borrow(), 0, "confirmation must remain pending after /audio-clear");

            // Now approve with the original challenge code.
            stdin_tx.send(StdinLine::now(format!("y {challenge}"))).await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), results_rx.wait_for(|&n| n >= 1)).await.unwrap().unwrap();
            let _ = ev_tx_bg
                .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                .await;
        });

        let res = run_managed_session_with_audio(
            &mut session,
            &executor,
            &overlay,
            None,
            None,
            audio,
            None,
            &mut frame_rx,
            &mut stdin_rx,
            config,
            std::future::pending(),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");
        assert!(session.sent_events.lock().unwrap().iter().any(|e| matches!(e, ClientEvent::AudioClear {})));
        assert_eq!(playback_spy.buffer.buffered_samples(), 0);
        assert!(*playback_spy.clear_rx.borrow_and_update() >= 1);
        {
            let results = session.sent_results.lock().unwrap();
            assert_eq!(results.len(), 1);
            assert!(results[0].1[0].ok, "confirmation should succeed after /audio-clear");
            assert_eq!(results[0].1[0].output.as_deref(), Some("confirmed"));
        }
        dummy_peer.close().await.unwrap();
    }

    #[tokio::test]
    async fn session_audio_round_trip_audio_clear_and_teardown_against_mock_peer() {
        let client_opus = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.5, 4).unwrap();
        let server_opus = opendyv_lab::mock::encode_synthetic_opus_tone(660.0, 0.4, 6).unwrap();

        let peer = MockPeer::new();
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
        let cfg = SessionConfig {
            signaling_url: Some(server.signaling_url()),
            enable_audio: true,
            peer: PeerConfig { ice_servers: vec![], loopback_only: true, ..PeerConfig::default() },
            session_created_timeout: Duration::from_secs(10),
            ..SessionConfig::default()
        };
        let mut session = SkydiveSession::connect(&test_creds(), cfg).await.unwrap();
        let inbound_audio = session.take_audio_receiver().expect("session should expose audio receiver");
        let clear_rx = session.audio_clear_watcher();

        let capture_stop_calls = Arc::new(AtomicUsize::new(0));
        let (audio_cap_tx, audio_cap_rx) = mpsc::channel(16);
        let (playback_sink, mut playback_spy) =
            FakeAudioPlayback::with_clear_epoch(Some(session.audio_clear_epoch_atomic()));
        let audio = SessionAudio::from_ready(
            Some(AudioCaptureHandle::new(FakeAudioCapture {
                stop_calls: Arc::clone(&capture_stop_calls),
                last_error: None,
            })),
            audio_cap_rx,
            Some(AudioPlaybackHandle::spawn(playback_sink, inbound_audio, clear_rx)),
        );

        let executor = FakeRunner::default();
        let overlay = OverlayState::new();
        let (_frame_tx, mut frame_rx) = mpsc::channel(4);
        let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let driver = tokio::spawn(async move {
            run_managed_session_with_audio(
                &mut session,
                &executor,
                &overlay,
                None,
                None,
                audio,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig::default(),
                async move {
                    let _ = shutdown_rx.await;
                },
            )
            .await
        });

        peer.wait_until(Duration::from_secs(10), |o| o.channel_opened).await.unwrap();

        // 1. Outbound microphone Opus frames flow through runner -> SkydiveSession -> MockPeer.
        for (idx, packet) in client_opus.iter().enumerate() {
            audio_cap_tx
                .send(EncodedAudioFrame { opus: packet.clone(), duration: opendyv_platform::OPUS_FRAME_DURATION })
                .await
                .unwrap();
            peer.wait_until(Duration::from_secs(10), |o| {
                o.audio.first().is_some_and(|a| a.frames + a.error_count > idx)
            })
            .await
            .unwrap();
        }
        let obs = peer.observation();
        assert_eq!(obs.audio.len(), 1);
        assert_eq!(obs.audio[0].frames, client_opus.len());
        assert!(obs.audio[0].errors.is_empty(), "{:?}", obs.audio[0].errors);

        // 2. Inbound remote Opus frames flow through MockPeer -> SkydiveSession -> AudioPlaybackHandle.
        peer.send_audio_frame(server_opus[0].clone(), opendyv_platform::OPUS_FRAME_DURATION).await.unwrap();
        peer.send_audio_frame(server_opus[1].clone(), opendyv_platform::OPUS_FRAME_DURATION).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), playback_spy.pushed_rx.wait_for(|&n| n >= 2))
            .await
            .expect("timed out waiting for inbound Opus decode")
            .unwrap();
        assert!(playback_spy.buffer.buffered_samples() > 0);

        // 3. Inbound ServerEvent::AudioClear flushes playback immediately and still allows post-clear audio.
        let clears_before_server = playback_spy.clear_calls.load(Ordering::SeqCst);
        peer.act(vec![PeerAction::audio_clear()]).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), playback_spy.clear_rx.wait_for(|&n| n > clears_before_server))
            .await
            .expect("timed out waiting for server audio_clear flush")
            .unwrap();
        assert_eq!(playback_spy.buffer.buffered_samples(), 0);

        tokio::time::sleep(Duration::from_millis(25)).await;
        let pushed_before_post_server = playback_spy.pushed_packets.load(Ordering::SeqCst);
        peer.send_audio_frame(server_opus[2].clone(), opendyv_platform::OPUS_FRAME_DURATION).await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(10),
            playback_spy.pushed_rx.wait_for(|&n| n > pushed_before_post_server),
        )
        .await
        .expect("post-server-clear audio did not decode")
        .unwrap();
        assert!(playback_spy.buffer.buffered_samples() > 0);

        // 4. Local `/audio-clear` flushes playback immediately and sends ClientEvent::AudioClear to MockPeer.
        let clears_before_local = playback_spy.clear_calls.load(Ordering::SeqCst);
        stdin_tx.send(StdinLine::now("/audio-clear")).await.unwrap();
        peer.wait_until(Duration::from_secs(10), |o| {
            o.received.iter().any(|e| matches!(e, ClientEvent::AudioClear {}))
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(10), playback_spy.clear_rx.wait_for(|&n| n > clears_before_local))
            .await
            .expect("timed out waiting for local /audio-clear flush")
            .unwrap();
        assert_eq!(playback_spy.buffer.buffered_samples(), 0);

        tokio::time::sleep(Duration::from_millis(25)).await;
        let pushed_before_post_local = playback_spy.pushed_packets.load(Ordering::SeqCst);
        peer.send_audio_frame(server_opus[3].clone(), opendyv_platform::OPUS_FRAME_DURATION).await.unwrap();
        tokio::time::timeout(
            Duration::from_secs(10),
            playback_spy.pushed_rx.wait_for(|&n| n > pushed_before_post_local),
        )
        .await
        .expect("post-local-clear audio did not decode")
        .unwrap();
        assert!(playback_spy.buffer.buffered_samples() > 0);

        // 5. Shutdown deterministically stops and joins both capture and playback streams.
        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(10), driver).await.unwrap().unwrap().unwrap();
        assert_eq!(capture_stop_calls.load(Ordering::SeqCst), 1);
        assert_eq!(playback_spy.stop_calls.load(Ordering::SeqCst), 1);
        assert!(!playback_spy.running.load(Ordering::Acquire));
        assert_eq!(playback_spy.buffer.buffered_samples(), 0);

        peer.shutdown().await;
        server.shutdown().await;
    }

    #[tokio::test]
    async fn external_stop_after_hold_releases_input_and_joins_all_media_before_return() {
        let (server, peer, mut session) = connect_mock_lab(MockPeer::new()).await;
        let executor = FakeRunner::default();
        let (frames, mut frame_rx) = mpsc::channel(1);
        let (capture, finished) = spawn_slow_capture_probe(frames).await;
        let (lines, mut input) = mpsc::channel(1);
        let (stop, mut stopped) = watch::channel(false);
        let config = EventLoopConfig {
            observe: Some(Arc::new(move |event| {
                if matches!(event, SessionEvent::Log(line) if line.contains("hold -> ok=true")) {
                    lines.try_send(StdinLine::now("queued")).unwrap();
                    stop.send_replace(true);
                }
            })),
            ..Default::default()
        };
        let mic_stops = Arc::new(AtomicUsize::new(0));
        let (_mic_tx, mic_rx) = mpsc::channel(1);
        let mic = FakeAudioCapture { stop_calls: mic_stops.clone(), last_error: None };
        let (sink, playback) = FakeAudioPlayback::new();
        let audio = SessionAudio::from_ready(
            Some(AudioCaptureHandle::new(mic)),
            mic_rx,
            Some(AudioPlaybackHandle::spawn(
                sink,
                session.take_audio_receiver().unwrap(),
                session.audio_clear_watcher(),
            )),
        );
        peer.act(vec![PeerAction::commands(
            1,
            vec![
                ready_update("hold", parse_dsl_line("hold shift").unwrap()),
                ready_update("later", parse_dsl_line("click").unwrap()),
            ],
        )])
        .await
        .unwrap();
        tokio::time::timeout(
            Duration::from_secs(5),
            run_managed_session_with_audio(
                &mut session,
                &executor,
                &OverlayState::new(),
                None,
                Some(capture),
                audio,
                None,
                &mut frame_rx,
                &mut input,
                config,
                async {
                    stopped.changed().await.unwrap();
                },
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(*executor.executed.lock().unwrap(), [CommandKind::Hold]);
        assert_eq!(executor.release_calls.load(Ordering::SeqCst), 1);
        assert!(finished.load(Ordering::Acquire));
        assert_eq!(mic_stops.load(Ordering::SeqCst), 1);
        assert_eq!(playback.stop_calls.load(Ordering::SeqCst), 1);
        assert!(!playback.running.load(Ordering::Acquire));
        let seen = peer.wait_until(Duration::from_secs(5), |seen| seen.channel_closed).await.unwrap();
        assert!(!seen.received.iter().any(|event| matches!(event, ClientEvent::InputTextAppend { .. })));
        peer.shutdown().await;
        server.shutdown().await;
    }

    #[tokio::test]
    async fn audio_streams_stop_deterministically_on_all_exit_paths() {
        enum ExitPath {
            InitialPromptFailure,
            ServerError,
            TransportDisconnect,
            QuitStdin,
            CtrlC,
        }

        for path in [
            ExitPath::InitialPromptFailure,
            ExitPath::ServerError,
            ExitPath::TransportDisconnect,
            ExitPath::QuitStdin,
            ExitPath::CtrlC,
        ] {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (mut session, closed_tx) = FakeSession::new(ev_rx);
            let executor = FakeRunner::default();
            let overlay = OverlayState::new();
            let (_frame_tx, mut frame_rx) = mpsc::channel(4);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

            let mut dummy_peer = opendyv_transceiver::TransceiverPeer::create(PeerConfig {
                loopback_only: true,
                enable_audio: true,
                ..PeerConfig::default()
            })
            .await
            .unwrap();
            let inbound_audio = dummy_peer.take_audio_receiver().unwrap();
            let capture_stop_calls = Arc::new(AtomicUsize::new(0));
            let (_audio_cap_tx, audio_cap_rx) = mpsc::channel(4);
            let (playback_sink, playback_spy) = FakeAudioPlayback::new();
            let audio = SessionAudio::from_ready(
                Some(AudioCaptureHandle::new(FakeAudioCapture {
                    stop_calls: Arc::clone(&capture_stop_calls),
                    last_error: None,
                })),
                audio_cap_rx,
                Some(AudioPlaybackHandle::spawn(playback_sink, inbound_audio, session.audio_clear_watcher())),
            );

            let initial_prompt = match path {
                ExitPath::InitialPromptFailure => {
                    session.fail_send_text.store(true, Ordering::SeqCst);
                    Some("trigger failure".into())
                }
                _ => None,
            };
            match path {
                ExitPath::InitialPromptFailure => {}
                ExitPath::ServerError => {
                    ev_tx
                        .send(ServerEvent::Error { code: Some("fatal".into()), message: Some("boom".into()) })
                        .await
                        .unwrap();
                }
                ExitPath::TransportDisconnect => {
                    let _ = closed_tx.send(true);
                }
                ExitPath::QuitStdin => {
                    stdin_tx.send(StdinLine::now("/quit")).await.unwrap();
                }
                ExitPath::CtrlC => {
                    let _ = shutdown_tx.send(());
                }
            }

            let res = run_managed_session_with_audio(
                &mut session,
                &executor,
                &overlay,
                initial_prompt,
                None,
                audio,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig::default(),
                async move {
                    let _ = shutdown_rx.await;
                },
            )
            .await;

            match path {
                ExitPath::InitialPromptFailure | ExitPath::ServerError => assert!(res.is_err()),
                ExitPath::TransportDisconnect | ExitPath::QuitStdin | ExitPath::CtrlC => {
                    assert!(res.is_ok(), "{res:?}")
                }
            }
            assert_eq!(capture_stop_calls.load(Ordering::SeqCst), 1);
            assert_eq!(playback_spy.stop_calls.load(Ordering::SeqCst), 1);
            assert!(!playback_spy.running.load(Ordering::Acquire));
            dummy_peer.close().await.unwrap();
        }
    }

    #[tokio::test]
    async fn audio_streams_and_audio_clear_work_during_active_command() {
        let opus_frame = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.3, 1).unwrap().pop().unwrap();
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let mut results_rx = session.results_watcher();
        let mut events_rx = session.events_watcher();
        let mut audio_rx = session.audio_watcher();

        let executor = FakeRunner::default();
        let overlay = OverlayState::new();
        let (_frame_tx, mut frame_rx) = mpsc::channel(4);
        let (stdin_tx, mut stdin_rx) = mpsc::channel(8);

        let mut dummy_peer = opendyv_transceiver::TransceiverPeer::create(PeerConfig {
            loopback_only: true,
            enable_audio: true,
            ..PeerConfig::default()
        })
        .await
        .unwrap();
        let inbound_audio = dummy_peer.take_audio_receiver().unwrap();
        let capture_stop_calls = Arc::new(AtomicUsize::new(0));
        let (audio_cap_tx, audio_cap_rx) = mpsc::channel(8);
        let (playback_sink, mut playback_spy) = FakeAudioPlayback::new();
        // Pre-seed decoded audio into the playback buffer before the active command starts.
        playback_sink.push_opus_for_epoch(&opus_frame, 0).unwrap();
        assert!(playback_spy.buffer.buffered_samples() > 0);

        let audio = SessionAudio::from_ready(
            Some(AudioCaptureHandle::new(FakeAudioCapture {
                stop_calls: Arc::clone(&capture_stop_calls),
                last_error: None,
            })),
            audio_cap_rx,
            Some(AudioPlaybackHandle::spawn(playback_sink, inbound_audio, session.audio_clear_watcher())),
        );

        // Start a 300 ms Sleep command so we can exercise audio streaming and `/audio-clear` mid-command.
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![ready_update("sleep-1", parse_dsl_line("sleep 300").unwrap())],
            })
            .await
            .unwrap();

        let ev_tx_bg = ev_tx.clone();
        let opus_for_bg = opus_frame.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(30)).await;
            audio_cap_tx
                .send(EncodedAudioFrame { opus: opus_for_bg, duration: opendyv_platform::OPUS_FRAME_DURATION })
                .await
                .unwrap();
            stdin_tx.send(StdinLine::now("/audio-clear")).await.unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(5), results_rx.wait_for(|&n| n >= 1)).await;
            let _ = ev_tx_bg
                .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                .await;
        });

        let res = run_managed_session_with_audio(
            &mut session,
            &executor,
            &overlay,
            None,
            None,
            audio,
            None,
            &mut frame_rx,
            &mut stdin_rx,
            EventLoopConfig::default(),
            std::future::pending(),
        )
        .await;
        assert!(res.is_ok(), "{res:?}");

        // Outbound audio flowed during the Sleep command.
        assert_eq!(*audio_rx.borrow_and_update(), 1);
        // `/audio-clear` flushed playback and sent ClientEvent::AudioClear without cancelling Sleep.
        assert!(*events_rx.borrow_and_update() >= 1);
        assert!(session.sent_events.lock().unwrap().iter().any(|e| matches!(e, ClientEvent::AudioClear {})));
        assert!(*playback_spy.clear_rx.borrow_and_update() >= 1);
        assert_eq!(playback_spy.buffer.buffered_samples(), 0);
        {
            let results = session.sent_results.lock().unwrap();
            assert_eq!(results.len(), 1);
            assert!(results[0].1[0].ok, "Sleep command must complete ok after /audio-clear");
        }
        assert_eq!(capture_stop_calls.load(Ordering::SeqCst), 1);
        assert_eq!(playback_spy.stop_calls.load(Ordering::SeqCst), 1);

        dummy_peer.close().await.unwrap();
    }

    #[tokio::test]
    async fn runtime_playback_device_error_stops_sink_without_failing_session() {
        let server_opus = opendyv_lab::mock::encode_synthetic_opus_tone(500.0, 0.3, 1).unwrap().pop().unwrap();
        let peer = MockPeer::new();
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
        let cfg = SessionConfig {
            signaling_url: Some(server.signaling_url()),
            enable_audio: true,
            peer: PeerConfig { ice_servers: vec![], loopback_only: true, ..PeerConfig::default() },
            session_created_timeout: Duration::from_secs(10),
            ..SessionConfig::default()
        };
        let mut session = SkydiveSession::connect(&test_creds(), cfg).await.unwrap();
        let inbound_audio = session.take_audio_receiver().unwrap();
        let clear_rx = session.audio_clear_watcher();

        let (playback_sink, mut playback_spy) = FakeAudioPlayback::new();
        // Simulate a runtime device disconnect before the inbound packet arrives.
        *playback_spy.last_error.lock().unwrap() = Some("simulated unplugged output".into());
        playback_spy.running.store(false, Ordering::Release);

        let (_audio_cap_tx, audio_cap_rx) = mpsc::channel(4);
        let audio = SessionAudio::from_ready(
            None,
            audio_cap_rx,
            Some(AudioPlaybackHandle::spawn(playback_sink, inbound_audio, clear_rx)),
        );

        let executor = FakeRunner::default();
        let overlay = OverlayState::new();
        let (_frame_tx, mut frame_rx) = mpsc::channel(4);
        let (stdin_tx, mut stdin_rx) = mpsc::channel(8);

        let driver = tokio::spawn(async move {
            run_managed_session_with_audio(
                &mut session,
                &executor,
                &overlay,
                None,
                None,
                audio,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig::default(),
                std::future::pending(),
            )
            .await
        });

        peer.wait_until(Duration::from_secs(10), |o| o.channel_opened).await.unwrap();
        peer.send_audio_frame(server_opus, opendyv_platform::OPUS_FRAME_DURATION).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), playback_spy.stop_rx.wait_for(|&n| n >= 1))
            .await
            .expect("playback task did not stop cleanly on device error")
            .unwrap();

        // Session itself must still be healthy and handle prompts + `/quit`.
        stdin_tx.send(StdinLine::now("still alive after audio error")).await.unwrap();
        let received = peer.wait_for_received(1, Duration::from_secs(10)).await.unwrap();
        assert!(
            matches!(received, ClientEvent::InputTextAppend { text, .. } if text == "still alive after audio error")
        );

        stdin_tx.send(StdinLine::now("/quit")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(10), driver).await.unwrap().unwrap().unwrap();
        peer.shutdown().await;
        server.shutdown().await;
    }

    #[tokio::test]
    async fn microphone_installs_and_streams_fairly_under_continuously_ready_video() {
        let client_opus = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.4, 5).unwrap();
        let (_ev_tx, ev_rx) = mpsc::channel(8);
        let (mut session, closed_tx) = FakeSession::new(ev_rx);
        let mut audio_rx = session.audio_watcher();
        let clear_rx = session.audio_clear_watcher();

        let (audio_cap_tx, audio_cap_rx) = mpsc::channel(16);
        let cap_rx_slot = Arc::new(Mutex::new(Some(audio_cap_rx)));
        let capture_stop_calls = Arc::new(AtomicUsize::new(0));
        let cap_stops_bg = Arc::clone(&capture_stop_calls);

        let audio = start_session_audio_with(
            true,
            false,
            None,
            clear_rx,
            move |_cancel| {
                let rx = cap_rx_slot.lock().unwrap().take().unwrap();
                Ok((
                    FakeAudioCapture { stop_calls: cap_stops_bg, last_error: None },
                    rx,
                    opendyv_platform::AudioStreamFormat {
                        sample_rate: 48_000,
                        channels: 2,
                        device_name: Some("fair-mic".into()),
                    },
                ))
            },
            |_cancel| -> std::result::Result<(FakeAudioPlayback, opendyv_platform::AudioStreamFormat), PlatformError> {
                unreachable!("playback disabled")
            },
        );

        for packet in &client_opus {
            audio_cap_tx
                .send(EncodedAudioFrame { opus: packet.clone(), duration: opendyv_platform::OPUS_FRAME_DURATION })
                .await
                .unwrap();
        }

        // Keep `frame_rx` continuously saturated with ready video frames so a biased video-first
        // select would starve audio startup installation and frame forwarding.
        let (frame_tx, mut frame_rx) = mpsc::channel(4);
        let video_stop = Arc::new(AtomicBool::new(false));
        let video_stop_bg = Arc::clone(&video_stop);
        let video_flood = tokio::spawn(async move {
            while !video_stop_bg.load(Ordering::Acquire) {
                let frame = EncodedVideoFrame {
                    annex_b: vec![0, 0, 0, 1, 0x65].into(),
                    duration: Duration::from_millis(33),
                    width: 64,
                    height: 64,
                    is_keyframe: true,
                    captured_at: Instant::now(),
                };
                if frame_tx.send(frame).await.is_err() {
                    break;
                }
            }
        });

        let executor = FakeRunner::default();
        let overlay = OverlayState::new();
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(8);

        let driver = tokio::spawn(async move {
            run_managed_session_with_audio(
                &mut session,
                &executor,
                &overlay,
                None,
                None,
                audio,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig::default(),
                std::future::pending(),
            )
            .await
        });

        tokio::time::timeout(Duration::from_secs(5), audio_rx.wait_for(|&n| n >= client_opus.len()))
            .await
            .expect("microphone audio starved under continuously ready video stream")
            .unwrap();

        video_stop.store(true, Ordering::Release);
        let _ = closed_tx.send(true);
        tokio::time::timeout(Duration::from_secs(5), driver).await.unwrap().unwrap().unwrap();
        let _ = video_flood.await;
        assert_eq!(capture_stop_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ready_uninstalled_capture_stops_immediately_while_input_teardown_is_held_pending() {
        struct SlowShutdownRunner {
            entered_tx: Mutex<Option<oneshot::Sender<()>>>,
            release_rx: Mutex<Option<oneshot::Receiver<()>>>,
        }
        impl CommandRunner for SlowShutdownRunner {
            async fn execute_cancellable(
                &self,
                command_id: &str,
                _cmd: &CommandBody,
                _cancellation: Option<&watch::Receiver<bool>>,
            ) -> CommandExecutionResult {
                CommandExecutionResult {
                    command_id: command_id.to_string(),
                    ok: true,
                    error: None,
                    output: None,
                    timing: None,
                }
            }
            async fn cancel_owned_input(&self) {}
            async fn release_all(&self) -> Result<(), PlatformError> {
                Ok(())
            }
            async fn shutdown(&self) -> Result<(), PlatformError> {
                if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                let rx = self.release_rx.lock().unwrap().take();
                if let Some(rx) = rx {
                    let _ = rx.await;
                }
                Ok(())
            }
        }

        struct NotifyingCapture {
            stop_calls: Arc<AtomicUsize>,
            stop_tx: watch::Sender<usize>,
        }
        impl AudioCaptureControl for NotifyingCapture {
            fn last_error(&self) -> Option<String> {
                None
            }
            fn stop(&mut self) {
                let n = self.stop_calls.fetch_add(1, Ordering::SeqCst) + 1;
                self.stop_tx.send_replace(n);
            }
        }

        let (_ev_tx, ev_rx) = mpsc::channel(8);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let clear_rx = session.audio_clear_watcher();

        let (audio_cap_tx, audio_cap_rx) = mpsc::channel(8);
        let cap_rx_slot = Arc::new(Mutex::new(Some(audio_cap_rx)));
        let capture_stop_calls = Arc::new(AtomicUsize::new(0));
        let (capture_stopped_tx, mut capture_stopped_rx) = watch::channel(0usize);
        let cap_stops_bg = Arc::clone(&capture_stop_calls);
        let (opened_tx, opened_rx) = oneshot::channel::<()>();

        let audio = start_session_audio_with(
            true,
            false,
            None,
            clear_rx,
            move |_cancel| {
                let rx = cap_rx_slot.lock().unwrap().take().unwrap();
                let _ = opened_tx.send(());
                Ok((
                    NotifyingCapture { stop_calls: cap_stops_bg, stop_tx: capture_stopped_tx },
                    rx,
                    opendyv_platform::AudioStreamFormat {
                        sample_rate: 48_000,
                        channels: 2,
                        device_name: Some("ready-uninstalled-mic".into()),
                    },
                ))
            },
            |_cancel| -> std::result::Result<(FakeAudioPlayback, opendyv_platform::AudioStreamFormat), PlatformError> {
                unreachable!("playback disabled")
            },
        );

        // Wait until the capture opener has finished and parked its live handle+receiver inside
        // `pending_capture` BEFORE the event loop starts, then queue `/quit` so `/quit` wins the
        // biased select before `next_activity()` can install the capture handle.
        tokio::time::timeout(Duration::from_secs(5), opened_rx).await.unwrap().unwrap();
        while !audio.pending_capture.as_ref().is_some_and(tokio::task::JoinHandle::is_finished) {
            tokio::task::yield_now().await;
        }

        let (shutdown_entered_tx, shutdown_entered_rx) = oneshot::channel();
        let (shutdown_release_tx, shutdown_release_rx) = oneshot::channel();
        let executor = SlowShutdownRunner {
            entered_tx: Mutex::new(Some(shutdown_entered_tx)),
            release_rx: Mutex::new(Some(shutdown_release_rx)),
        };
        let overlay = OverlayState::new();
        let (_frame_tx, mut frame_rx) = mpsc::channel(4);
        let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
        stdin_tx.send(StdinLine::now("/quit")).await.unwrap();

        let driver = tokio::spawn(async move {
            run_managed_session_with_audio(
                &mut session,
                &executor,
                &overlay,
                None,
                None,
                audio,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig::default(),
                std::future::pending(),
            )
            .await
        });

        // Hold `executor.shutdown()` pending and verify the ready-but-uninstalled microphone
        // closes its real receiver and stops immediately without waiting for input teardown.
        tokio::time::timeout(Duration::from_secs(5), shutdown_entered_rx).await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(5), capture_stopped_rx.wait_for(|&n| n >= 1))
            .await
            .expect("ready-but-uninstalled mic did not stop while executor.shutdown() was held pending")
            .unwrap();
        assert!(audio_cap_tx.is_closed(), "real capture receiver must close immediately during teardown");
        assert_eq!(capture_stop_calls.load(Ordering::SeqCst), 1);

        let _ = shutdown_release_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), driver).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn terminal_stop_halts_audio_forwarding_while_input_cleanup_is_held_pending() {
        check_stop_during_cleanup(false).await;
    }

    #[tokio::test]
    async fn drained_stop_halts_audio_before_terminal_acknowledgement() {
        check_stop_during_cleanup(true).await;
    }

    async fn check_stop_during_cleanup(drain: bool) {
        struct PendingStopRunner {
            entered_tx: Mutex<Option<oneshot::Sender<()>>>,
            release_rx: Mutex<Option<oneshot::Receiver<()>>>,
        }
        impl CommandRunner for PendingStopRunner {
            async fn execute_cancellable(
                &self,
                command_id: &str,
                cmd: &CommandBody,
                _cancellation: Option<&watch::Receiver<bool>>,
            ) -> CommandExecutionResult {
                if matches!(cmd.kind, CommandKind::Stop | CommandKind::Hangup) {
                    if let Some(tx) = self.entered_tx.lock().unwrap().take() {
                        let _ = tx.send(());
                    }
                    let rx = self.release_rx.lock().unwrap().take();
                    if let Some(rx) = rx {
                        let _ = rx.await;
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
            async fn cancel_owned_input(&self) {}
            async fn release_all(&self) -> Result<(), PlatformError> {
                Ok(())
            }
        }

        let opus_frame = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.4, 1).unwrap().pop().unwrap();
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let audio_rx = session.audio_watcher();

        let (audio_cap_tx, audio_cap_rx) = mpsc::channel(8);
        let capture_stop_calls = Arc::new(AtomicUsize::new(0));
        let audio = SessionAudio::from_ready(
            Some(AudioCaptureHandle::new(FakeAudioCapture {
                stop_calls: Arc::clone(&capture_stop_calls),
                last_error: None,
            })),
            audio_cap_rx,
            None,
        );

        let (stop_entered_tx, stop_entered_rx) = oneshot::channel();
        let (stop_release_tx, stop_release_rx) = oneshot::channel();
        let executor = PendingStopRunner {
            entered_tx: Mutex::new(Some(stop_entered_tx)),
            release_rx: Mutex::new(Some(stop_release_rx)),
        };
        let overlay = OverlayState::new();
        let (_frame_tx, mut frame_rx) = mpsc::channel(4);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(8);

        if drain {
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![ready_update("before-stop", parse_dsl_line("inspect").unwrap())],
                })
                .await
                .unwrap();
        }
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(if drain { 2 } else { 1 }),
                updates: vec![ready_update("stop-1", parse_dsl_line("stop").unwrap())],
            })
            .await
            .unwrap();

        let driver = tokio::spawn(async move {
            run_managed_session_with_audio(
                &mut session,
                &executor,
                &overlay,
                None,
                None,
                audio,
                None,
                &mut frame_rx,
                &mut stdin_rx,
                EventLoopConfig::default(),
                std::future::pending(),
            )
            .await
        });

        // Wait until terminal `Stop` is actively blocked inside input cleanup.
        tokio::time::timeout(Duration::from_secs(5), stop_entered_rx).await.unwrap().unwrap();
        assert!(audio_cap_tx.is_closed(), "Stop must close capture_rx immediately before input cleanup finishes");
        assert!(
            audio_cap_tx
                .send(EncodedAudioFrame { opus: opus_frame, duration: opendyv_platform::OPUS_FRAME_DURATION })
                .await
                .is_err()
        );
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert_eq!(*audio_rx.borrow(), 0, "no microphone audio frames may be sent after terminal Stop is accepted");

        let _ = stop_release_tx.send(());
        tokio::time::timeout(Duration::from_secs(5), driver).await.unwrap().unwrap().unwrap();
        assert_eq!(capture_stop_calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn local_and_server_controls_interrupt_stalled_audio_writes() {
        enum Trigger {
            CtrlC,
            QuitStdin,
            Disconnect,
            Stop,
            Safety,
        }

        let opus_frame = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.4, 1).unwrap().pop().unwrap();
        for trigger in [Trigger::CtrlC, Trigger::QuitStdin, Trigger::Disconnect, Trigger::Stop, Trigger::Safety] {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (mut session, closed_tx) = FakeSession::new(ev_rx);
            let (send_entered_tx, send_entered_rx) = oneshot::channel();
            let (send_release_tx, send_release_rx) = oneshot::channel();
            *session.audio_send_entered_tx.lock().unwrap() = Some(send_entered_tx);
            *session.audio_send_release_rx.lock().unwrap() = Some(send_release_rx);

            let (audio_cap_tx, audio_cap_rx) = mpsc::channel(8);
            let capture_stop_calls = Arc::new(AtomicUsize::new(0));
            let audio = SessionAudio::from_ready(
                Some(AudioCaptureHandle::new(FakeAudioCapture {
                    stop_calls: Arc::clone(&capture_stop_calls),
                    last_error: None,
                })),
                audio_cap_rx,
                None,
            );
            audio_cap_tx
                .send(EncodedAudioFrame { opus: opus_frame.clone(), duration: opendyv_platform::OPUS_FRAME_DURATION })
                .await
                .unwrap();

            if matches!(trigger, Trigger::Safety) {
                ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(1),
                        updates: vec![ready_update("sleep", parse_dsl_line("sleep 5000").unwrap())],
                    })
                    .await
                    .unwrap();
            }
            let executor = Arc::new(FakeRunner::default());
            let observer = Arc::clone(&executor);
            let mut results = session.results_watcher();
            let overlay = OverlayState::new();
            let (_frame_tx, mut frame_rx) = mpsc::channel(4);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
            let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

            let driver = tokio::spawn(async move {
                run_managed_session_with_audio(
                    &mut session,
                    executor.as_ref(),
                    &overlay,
                    None,
                    None,
                    audio,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig::default(),
                    async move {
                        let _ = shutdown_rx.await;
                    },
                )
                .await
            });

            // Wait until `push_audio_frame` is actively stalled on the unreleased gate.
            tokio::time::timeout(Duration::from_secs(5), send_entered_rx).await.unwrap().unwrap();

            match trigger {
                Trigger::CtrlC => {
                    let _ = shutdown_tx.send(());
                }
                Trigger::QuitStdin => {
                    stdin_tx.send(StdinLine::now("/quit")).await.unwrap();
                }
                Trigger::Disconnect => {
                    let _ = closed_tx.send(true);
                }
                Trigger::Stop => {
                    ev_tx
                        .send(ServerEvent::ComputerCommands {
                            batch_seq: Some(1),
                            updates: vec![ready_update("stop", parse_dsl_line("stop").unwrap())],
                        })
                        .await
                        .unwrap();
                }
                Trigger::Safety => {
                    ev_tx
                        .send(ServerEvent::ComputerSafetyFinished {
                            check_id: None,
                            outcome: SafetyOutcome::Blocked,
                            explanation: None,
                        })
                        .await
                        .unwrap();
                    tokio::time::timeout(Duration::from_secs(2), results.changed()).await.unwrap().unwrap();
                    assert_eq!(observer.cancel_signals_observed.load(Ordering::SeqCst), 1);
                    stdin_tx.send(StdinLine::now("/quit")).await.unwrap();
                }
            }

            tokio::time::timeout(Duration::from_secs(2), driver)
                .await
                .expect("session hung while audio write was stalled")
                .unwrap()
                .unwrap();
            if matches!(trigger, Trigger::Stop) {
                assert_eq!(*observer.executed.lock().unwrap(), [CommandKind::Stop]);
            }
            assert!(send_release_tx.is_closed());
            assert_eq!(capture_stop_calls.load(Ordering::SeqCst), 1);
        }
    }
}
