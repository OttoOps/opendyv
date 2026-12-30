mod audio_summary;
pub(crate) mod ghost_control;
mod ghost_home;
mod shutdown;

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt;
use std::future::Future;
use std::io::{IsTerminal, Write};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use tokio::sync::{mpsc, oneshot, watch};
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use audio_summary::{CallbackProgress, PlaybackReport, PlaybackResult};
use opendyv_auth::{
    AuthError, BackendClient, BackendHttpDiagnostic, Credentials, EngineDiscovery, resolve_credentials,
    sanitize_diagnostic_text, validate_discovered_signaling_url,
};
use opendyv_platform::{
    AppPolicyMode, AudioCaptureDiagnostics, AudioCaptureStream, AudioPlaybackSink, AudioPlaybackSinkSnapshot,
    BlockDetail, BlockReason, ConfirmationRequest, DesktopAccess, DesktopCommandExecutor, DesktopHook, DesktopOverlay,
    DisplayDiscovery, DisplayInfo, EncodedAudioFrame, EncodedVideoFrame, ExecutorConfig, FOCUS_SETTLE, GhostDesktop,
    GhostPreview, GhostTarget, H264ScreenCapturer, InputApproval, InputBackendKind, InputGate, InputOutcome,
    InputPrivacy, Lens, LensSlot, LensSource, LensTarget, MissingSource, OverlayLink, OverlayState, PictureSize,
    PlatformError, PolicyEdit, PolicyOrigin, PrivacyHealth, PrivacyMaskProvider, PrivacyPolicyHandle,
    PrivacyPolicyState, RegionKind, RuleMode, ScreenGuards, SessionDesktop, Shield, Unavailable, WindowRect,
    WindowSnapshotPublisher, WindowSourceUnavailable, WindowTracker, WindowTrackingCapability, detect_display_server,
    detect_input_backend, list_displays_detailed, staleness_limit,
};
use opendyv_protocol::{
    CONFIRM_CONTINUED_OUTPUT, ClientEvent, CloseReason, CommandAppend, CommandBody, CommandExecutionResult,
    CommandKind, CommandTiming, CommandUpdate, CommandUpdateOp, InkCommand, InkGesture, InkTool, MAX_EVENT_BYTES,
    ReasoningEffort, SafetyOutcome, ServerEvent, StartupTiming, TelemetryRecord, TelemetryReport,
};
use opendyv_transceiver::{
    AudioSendDiagnostics, AudioTransportStats, InboundAudioReceiver, PeerConfig, SessionConfig, SkydiveSession,
    TransceiverError,
};
pub use shutdown::ShutdownReason;
use shutdown::{Interrupts, SessionEnd};

use crate::preferences::{PrivacyError, PrivacyOptions, resolve_lens_choice};
use crate::privacy_args::{LensChoice, SessionLens};

const MAX_PENDING_EVENTS: usize = 64;
const MAX_PENDING_EVENT_BYTES: usize = 512 * 1024;
const MAX_PENDING_STDIN: usize = 16;
const EXIT_REPORT_TIMEOUT: Duration = Duration::from_millis(75);
const MAX_TRACKED_COMMANDS: usize = 256;
const MAX_CANCELLED_COMMANDS: usize = 512;
const MAX_PREVIEW_BYTES: usize = 4096;
const MAX_STDIN_LINE_BYTES: usize = 64 * 1024;
pub(crate) const MAX_LOCAL_CONFIRMATIONS: usize = 8;
/// Poll interval while screen capture is paused on a Windows desktop switch (e.g. UAC).
const DESKTOP_PAUSE_POLL: Duration = Duration::from_millis(50);
/// Offset in milliseconds between NTP epoch (1900-01-01) and Unix epoch (1970-01-01).
const NTP_UNIX_EPOCH_OFFSET_MS: u64 = 2_208_988_800_000;

pub struct GhostOptions {
    pub cow_home: bool,
    pub size: (u32, u32),
    pub launch: Vec<Box<[String]>>,
    pub preview: GhostPreview,
    pub control: Option<ghost_control::GhostControl>,
    /// Drive a ghost the caller started, launched and will stop.
    pub attached: Option<GhostTarget>,
}

impl Clone for GhostOptions {
    fn clone(&self) -> Self {
        Self {
            cow_home: self.cow_home,
            size: self.size,
            launch: self.launch.clone(),
            preview: GhostPreview::default(),
            control: None,
            attached: self.attached.clone(),
        }
    }
}

#[derive(Clone)]
pub struct RunOptions {
    pub record_procedure: bool,
    pub save_as_procedure: Option<std::path::PathBuf>,
    pub ghost: Option<GhostOptions>,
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
    pub desktop_overlay: bool,
    /// The session runs in the launcher, whose preview shows the annotations too.
    pub launcher: bool,
    pub privacy: PrivacyOptions,
    pub no_audio: bool,
    pub audio_summary: bool,
    pub outbound_audio_summary: bool,
    pub send_telemetry_reports: bool,
    pub ice_servers: Option<Vec<String>>,
    /// Only `opendyv mcp` sets it: end a task as `idle` this long after its last activity.
    pub idle_finish: Option<Duration>,
    /// Only `opendyv mcp` sets it: a file whose text is sent as each session's `context`.
    pub context_file: Option<std::path::PathBuf>,
}

#[derive(Debug)]
pub enum SessionEvent {
    Target {
        width: u32,
        height: u32,
        backend: InputBackendKind,
    },
    Picture {
        width: u32,
        height: u32,
    },
    Connected,
    Stopping,
    Action {
        seq: u64,
        kind: CommandKind,
        non_default_click: bool,
        /// What an `ink` command wrote. Never the text of a typing command.
        text: Option<String>,
    },
    Ended {
        ok: bool,
    },
    Status(String),
    Safety {
        outcome: SafetyOutcome,
        explanation: Option<String>,
    },
    CommandResult {
        seq: u64,
        command_id: String,
        kind: CommandKind,
        ok: bool,
        error: Option<String>,
        output: Option<String>,
    },
    TaskFinished {
        seq: u64,
    },
    SessionClosed {
        reason: Option<CloseReason>,
        message: Option<String>,
    },
    ScreenOverlay {
        state: ScreenOverlay,
        line: String,
    },
    Privacy {
        paused: Option<Unavailable>,
        curtain: bool,
    },
    /// A command the privacy gate refused or asked about, for the local audit log. The label is
    /// the rule's own label or a generic default, and the title is set only with
    /// `--audit-window-titles`. Neither goes on the wire.
    PrivacyAudit {
        seq: u64,
        kind: CommandKind,
        action: PrivacyAction,
        label: Option<String>,
        title: Option<String>,
    },
    Log(String),
    Error(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PrivacyAction {
    Refused(String),
    Asked(InputGate),
}

/// Whether the session draws Skydive's annotations in a window over the local screen. Ink results
/// and decoded frames never say; only this does, and only `Active` names a window that draws them.
/// Each reason is one of the fixed strings `DesktopOverlay::start` gives, so none can quote the
/// environment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScreenOverlay {
    Off,
    Ghost,
    Unavailable(&'static str),
    Active(&'static str),
    Lost(&'static str),
}

impl ScreenOverlay {
    /// The one line a session logs for this state. A line for an off-screen state names the only
    /// places the drawings still show: the shared video, and the launcher's `preview`.
    pub fn line(self, video: bool, preview: bool) -> String {
        let why = match self {
            Self::Active(backend) => {
                return format!("Opened a window over the shared display for annotations ({backend})");
            }
            Self::Off => "--no-desktop-overlay".to_owned(),
            Self::Ghost => "ghost desktop".to_owned(),
            Self::Unavailable(reason) => reason.to_owned(),
            Self::Lost(reason) => format!("the window closed: {reason}"),
        };
        let shown = match (video, preview) {
            (true, true) => "the shared video and the launcher preview show them",
            (true, false) => "only the shared video shows them",
            (false, true) => "only the launcher preview shows them",
            (false, false) => "no video or preview shows them",
        };
        format!("Annotations stay off your screen ({why}); {shown}")
    }
}

type Observer = Arc<dyn Fn(SessionEvent) + Send + Sync>;
type OverlayReport = Arc<dyn Fn(ScreenOverlay) + Send + Sync>;
type OverlayLost = Box<dyn FnOnce(&'static str) + Send>;

#[derive(Clone, Copy, Debug)]
pub enum ConfirmSource {
    Skydive,
    Privacy,
}

#[derive(Debug)]
pub struct ConfirmRequest {
    pub source: ConfirmSource,
    pub command_id: String,
    pub prompt: String,
}

pub enum ConfirmResponse {
    Approved,
    Denied { reason: String },
}

pub type ConfirmHandler =
    Arc<dyn Fn(ConfirmRequest) -> Pin<Box<dyn Future<Output = ConfirmResponse> + Send>> + Send + Sync>;

pub struct SessionHooks {
    pub confirm: Option<ConfirmHandler>,
    pub quiet_stdout: bool,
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

    fn safe(&self, text: &str) -> String {
        sanitize_terminal_text(&self.redact(text))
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
    confirm: Option<ConfirmHandler>,
    quiet_stdout: bool,
    dry_run: bool,
    interactive_stdin: bool,
    send_telemetry_reports: bool,
    startup_timing: Option<StartupTiming>,
    redactor: TokenRedactor,
    end: SessionEnd,
    privacy: Option<PrivacyPolicyHandle>,
    desktop: SessionDesktop,
    audit_window_titles: bool,
    omit_privacy_stderr_labels: bool,
    lens: Option<Arc<LensSlot>>,
    #[cfg(test)]
    confirm_observer: Option<mpsc::UnboundedSender<String>>,
    #[cfg(test)]
    desktop_poller_spawn_error: Option<&'static str>,
}

pub(crate) const CURTAIN_RESUME: &str = "Curtain up. Enter /curtain locally after unlocking to resume.";

impl EventLoopConfig {
    fn emit(&self, event: SessionEvent) {
        let Some(observe) = &self.observe else { return };
        let safe = |text: &str| self.redactor.safe(text);
        let diagnostic = |text: &str| truncate_utf8(&sanitize_diagnostic_text(&self.redactor.redact(text)), 1024);
        let event = match event {
            SessionEvent::Status(title) => SessionEvent::Status(diagnostic(&title)),
            SessionEvent::Safety { outcome, explanation } => {
                SessionEvent::Safety { outcome, explanation: explanation.as_deref().map(diagnostic) }
            }
            SessionEvent::Action { seq, kind, non_default_click, text } => {
                // The answer keeps its line breaks and indentation; escape sequences and other control characters go.
                // It is redacted before that, because a broken sequence can swallow the start of a secret, and
                // again after it, because a sequence can split one.
                let written = |text: String| {
                    let text = self.redactor.redact(&text);
                    let mut out = String::with_capacity(text.len());
                    let mut chars = text.chars().peekable();
                    while let Some(ch) = chars.next() {
                        if ch == '\x1b' {
                            if chars.next_if_eq(&'[').is_some() {
                                for next in chars.by_ref() {
                                    if ('@'..='~').contains(&next) {
                                        break;
                                    }
                                }
                            }
                        } else if !ch.is_control() || matches!(ch, '\n' | '\t') {
                            out.push(ch);
                        }
                    }
                    truncate_utf8(&self.redactor.redact(&out), 1024)
                };
                let text = text.map(written).filter(|text| !text.trim().is_empty());
                SessionEvent::Action { seq, kind, non_default_click, text }
            }
            SessionEvent::CommandResult { seq, command_id, kind, ok, error, output } => SessionEvent::CommandResult {
                seq,
                command_id: safe(&command_id),
                kind: match kind {
                    CommandKind::Other(name) => CommandKind::Other(safe(&name)),
                    kind => kind,
                },
                ok,
                error: error.as_deref().map(safe),
                output: output.as_deref().map(safe),
            },
            SessionEvent::SessionClosed { reason, message } => {
                SessionEvent::SessionClosed { reason, message: message.as_deref().map(safe) }
            }
            SessionEvent::PrivacyAudit { seq, kind, action, label, title } => SessionEvent::PrivacyAudit {
                seq,
                kind,
                action,
                label: label.as_deref().map(diagnostic),
                title: title.as_deref().map(diagnostic),
            },
            SessionEvent::Log(line) => SessionEvent::Log(safe(&line)),
            SessionEvent::Error(line) => SessionEvent::Error(safe(&line)),
            SessionEvent::Target { .. }
            | SessionEvent::Picture { .. }
            | SessionEvent::Connected
            | SessionEvent::Stopping
            | SessionEvent::Ended { .. }
            | SessionEvent::TaskFinished { .. }
            | SessionEvent::ScreenOverlay { .. }
            | SessionEvent::Privacy { .. } => event,
        };
        observe(event);
    }

    fn print_line(&self, line: fmt::Arguments<'_>) {
        if !self.quiet_stdout {
            println!("{line}");
        }
    }

    fn privacy_paused(&self, paused: Option<Unavailable>) {
        let curtain = self.privacy.as_ref().is_some_and(|p| p.load().curtain_active());
        match paused {
            Some(reason) => self.print_line(format_args!("[privacy] {reason}. Sending curtain frames.")),
            None if curtain => self.print_line(format_args!("[privacy] Mask sources recovered. {CURTAIN_RESUME}")),
            None => self.print_line(format_args!("[privacy] Mask sources recovered. Sending masked frames again.")),
        }
        self.emit(SessionEvent::Privacy { paused, curtain });
    }

    /// Whether the curtain was lowered after `at`, so a batch received before then was cut off.
    fn curtain_lowered_since(&self, at: Instant) -> bool {
        self.privacy.as_ref().and_then(|policy| policy.load().resumed_at()).is_some_and(|resumed| resumed > at)
    }

    fn desktop_transition_hook(&self) -> Arc<DesktopHook> {
        let observe = self.observe.clone();
        let quiet_stdout = self.quiet_stdout;
        let redactor = self.redactor.clone();
        Arc::new(move |access| {
            let (stdout_line, event_line) = match access {
                DesktopAccess::SwitchedAway => {
                    warn!(
                        "Session desktop switched away (for example, a UAC prompt or lock screen); \
                         pausing screen capture and rejecting remote input until the original desktop returns"
                    );
                    (
                        "[desktop] Active desktop switched away (for example, UAC or lock screen). \
                         Screen capture is paused and remote input is rejected until the desktop returns.",
                        "Session desktop paused; screen capture paused and remote input rejected until the desktop returns",
                    )
                }
                DesktopAccess::Active => {
                    info!("Session desktop returned; resuming screen capture and accepting new commands");
                    (
                        "[desktop] Session desktop returned. Resuming screen capture and accepting new commands.",
                        "Session desktop returned; resuming screen capture and accepting new commands",
                    )
                }
            };
            if !quiet_stdout {
                println!("{stdout_line}");
            }
            if let Some(observe) = &observe {
                observe(SessionEvent::Log(redactor.safe(event_line)));
            }
        })
    }

    /// Records a command the privacy gate refused or asked about, on this machine only.
    fn privacy_audit(&self, seq: u64, kind: &CommandKind, action: PrivacyAction, detail: BlockDetail) {
        let title = detail.title.filter(|_| self.audit_window_titles);
        let shown = title.as_deref().filter(|_| !self.omit_privacy_stderr_labels && !std::io::stderr().is_terminal());
        let stderr_label = (!self.omit_privacy_stderr_labels).then_some(detail.label.as_deref()).flatten();
        let line = privacy_audit_line(kind, &action, stderr_label, shown);
        eprintln!("[privacy] {}", sanitize_terminal_text(&self.redactor.redact(&line)));
        self.emit(SessionEvent::PrivacyAudit { seq, kind: kind.clone(), action, label: detail.label, title });
    }

    /// Runs `/curtain` or `/privacy` on this machine. The line never reaches the service.
    fn privacy_command(&self, text: &str) {
        let Some(policy) = &self.privacy else {
            self.local_note("No privacy policy is bound to this session");
            return;
        };
        if text.trim() == "/privacy" {
            for line in privacy_summary(&policy.load(), self.lens.as_deref()) {
                self.local_note(&line);
            }
            return;
        }
        for event in set_curtain(policy, !policy.load().curtain_active()) {
            match event {
                SessionEvent::Log(line) => self.local_note(&line),
                event => self.emit(event),
            }
        }
    }

    fn local_note(&self, line: &str) {
        self.print_line(format_args!("[privacy] {line}"));
        self.emit(SessionEvent::Log(line.to_owned()));
    }

    fn prompt(&self, text: fmt::Arguments<'_>) {
        if !self.quiet_stdout {
            print!("{text}");
            let _ = std::io::stdout().flush();
        }
    }

    async fn next_event(&self, session: &mut impl SessionTransport) -> Option<ServerEvent> {
        let event = session.next_event().await?;
        match &event {
            ServerEvent::ComputerLabelUpdated { title, .. } => {
                self.emit(SessionEvent::Status(title.clone().unwrap_or_default()));
            }
            ServerEvent::ComputerSafetyFinished { outcome, explanation, .. } => {
                self.emit(SessionEvent::Safety { outcome: *outcome, explanation: explanation.clone() });
            }
            _ => {}
        }
        Some(event)
    }

    fn action(&self, seq: u64, command: &CommandBody) {
        if self.observe.is_some() {
            let kind = match &command.kind {
                CommandKind::Other(_) => CommandKind::Other(String::new()),
                known => known.clone(),
            };
            let non_default_click = kind == CommandKind::Click
                && (command.button.as_deref().is_some_and(|b| !b.trim().eq_ignore_ascii_case("left"))
                    || command.action.as_deref().is_some_and(|a| !a.trim().eq_ignore_ascii_case("single")));
            // Only what the overlay draws as text.
            let drawn = |ink: &&InkCommand| {
                kind == CommandKind::Ink
                    && matches!(ink.tool, InkTool::Text1)
                    && matches!(ink.gesture, InkGesture::Stroke | InkGesture::Down)
            };
            let text = command.ink.as_ref().filter(drawn).and_then(|ink| ink.text.clone());
            self.emit(SessionEvent::Action { seq, kind, non_default_click, text });
        }
    }

    fn command_result(&self, seq: u64, kind: &CommandKind, result: &CommandExecutionResult) {
        if self.observe.is_some() {
            self.emit(SessionEvent::CommandResult {
                seq,
                kind: kind.clone(),
                command_id: result.command_id.clone(),
                ok: result.ok,
                error: result.error.clone(),
                output: result.output.clone(),
            });
        }
    }

    fn cancelled(&self, seq: u64, update: &CommandUpdate) {
        if let Some(cmd) = &update.command {
            self.emit(SessionEvent::CommandResult {
                seq,
                command_id: update.id.clone(),
                kind: cmd.kind.clone(),
                ok: false,
                error: Some("command cancelled".into()),
                output: None,
            });
        }
    }

    fn cancel_remaining(&self, stream: &mut CommandStreamTracker, remaining: &[ReadyUpdate]) {
        for item in remaining {
            self.cancelled(stream.next_command_seq(), &item.update);
        }
    }

    fn command(&self, seq: u64, kind: &CommandKind, result: &CommandExecutionResult) {
        self.command_result(seq, kind, result);
        let detail = match result.output.as_deref() {
            Some("overlay_updated") => " (annotations changed)",
            Some("nothing_erased") => " (nothing erased)",
            Some("annotations_cleared") => " (annotations cleared)",
            Some("non_drawing") => " (non-drawing gesture)",
            Some("unsupported_drawing") => " (unsupported drawing)",
            Some("malformed_drawing") => " (malformed drawing)",
            _ => "",
        };
        let line = format!("[cmd #{seq}] {} -> ok={}{detail}", command_kind_label(kind), result.ok);
        self.print_line(format_args!("{line}"));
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
    fn push_video_frame(&self, frame: EncodedVideoFrame) -> impl Future<Output = Result<()>> + Send + 'static;
    fn push_audio_frame(&self, frame: EncodedAudioFrame) -> impl Future<Output = Result<()>> + Send + 'static;
    fn clear_audio(&self) -> impl Future<Output = Result<()>> + Send + 'static;
    fn audio_send_diagnostics(&self) -> AudioSendDiagnostics;
    fn audio_transport_stats(&self) -> impl Future<Output = Option<AudioTransportStats>> + Send + 'static {
        async { None }
    }
    fn audio_clear_epoch(&self) -> u64;
    fn send_text(&self, text: String) -> impl Future<Output = Result<()>> + Send + 'static;
    fn send_event(&self, ev: &ClientEvent) -> impl Future<Output = Result<()>> + Send + 'static;
    fn send_command_results(
        &self,
        batch_seq: Option<u64>,
        results: Vec<CommandExecutionResult>,
    ) -> impl Future<Output = Result<()>> + Send + 'static;
    fn send_nack(&self, batch_seq: Option<u64>, reason: String) -> impl Future<Output = Result<()>> + Send + 'static;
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

    fn push_video_frame(&self, frame: EncodedVideoFrame) -> impl Future<Output = Result<()>> + Send + 'static {
        let write = SkydiveSession::push_video_frame(self, frame.annex_b, frame.duration);
        async move { write.await.map_err(Into::into) }
    }

    fn push_audio_frame(&self, frame: EncodedAudioFrame) -> impl Future<Output = Result<()>> + Send + 'static {
        let write =
            SkydiveSession::push_audio_frame_with_gap(self, frame.opus, frame.duration, frame.prev_dropped_packets);
        async move { write.await.map_err(Into::into) }
    }

    fn clear_audio(&self) -> impl Future<Output = Result<()>> + Send + 'static {
        let clear = SkydiveSession::clear_audio(self);
        async move { clear.await.map_err(Into::into) }
    }

    fn audio_send_diagnostics(&self) -> AudioSendDiagnostics {
        SkydiveSession::audio_send_diagnostics(self)
    }

    fn audio_transport_stats(&self) -> impl Future<Output = Option<AudioTransportStats>> + Send + 'static {
        SkydiveSession::audio_transport_stats(self)
    }

    fn audio_clear_epoch(&self) -> u64 {
        SkydiveSession::audio_clear_epoch(self)
    }

    fn send_text(&self, text: String) -> impl Future<Output = Result<()>> + Send + 'static {
        let send = SkydiveSession::send_text(self, text);
        async move { send.await.map_err(Into::into) }
    }

    fn send_event(&self, ev: &ClientEvent) -> impl Future<Output = Result<()>> + Send + 'static {
        let send = SkydiveSession::send_event(self, ev);
        async move { send.await.map_err(Into::into) }
    }

    fn send_command_results(
        &self,
        batch_seq: Option<u64>,
        results: Vec<CommandExecutionResult>,
    ) -> impl Future<Output = Result<()>> + Send + 'static {
        let send = SkydiveSession::send_command_results(self, batch_seq, results);
        async move { send.await.map_err(Into::into) }
    }

    fn send_nack(&self, batch_seq: Option<u64>, reason: String) -> impl Future<Output = Result<()>> + Send + 'static {
        let send = SkydiveSession::send_nack(self, batch_seq, reason);
        async move { send.await.map_err(Into::into) }
    }

    async fn close(&self) -> Result<()> {
        SkydiveSession::close(self).await.map_err(Into::into)
    }
}

trait CommandRunner: Sync {
    fn execute_cancellable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        cancellation: Option<&watch::Receiver<bool>>,
    ) -> impl Future<Output = CommandExecutionResult>;
    fn execute_confirmable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        cancellation: Option<&watch::Receiver<bool>>,
        _approvals: &[InputApproval],
    ) -> impl Future<Output = InputOutcome> {
        async move { InputOutcome::Done(self.execute_cancellable(command_id, cmd, cancellation).await) }
    }
    fn cancel_owned_input(&self) -> impl Future<Output = ()>;
    fn release_all(&self) -> impl Future<Output = Result<(), PlatformError>>;
    fn shutdown(&self) -> impl Future<Output = Result<(), PlatformError>> {
        self.release_all()
    }
    fn set_picture_size(&self, _picture: PictureSize) {}
    fn block_detail(&self) -> BlockDetail {
        BlockDetail::default()
    }
    /// Releases held input each time the session's App Lens pauses, for as long as the session
    /// runs. A runner without a lens returns at once.
    fn follow_lens(&self) -> impl Future<Output = ()> {
        async {}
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

    async fn execute_confirmable(
        &self,
        command_id: &str,
        cmd: &CommandBody,
        cancellation: Option<&watch::Receiver<bool>>,
        approvals: &[InputApproval],
    ) -> InputOutcome {
        DesktopCommandExecutor::execute_confirmable(self, command_id, cmd, cancellation, approvals).await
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

    fn block_detail(&self) -> BlockDetail {
        DesktopCommandExecutor::block_detail(self)
    }

    fn set_picture_size(&self, picture: PictureSize) {
        DesktopCommandExecutor::set_picture_size(self, picture);
    }

    async fn follow_lens(&self) {
        DesktopCommandExecutor::follow_lens(self).await;
    }
}

trait ScreenCapturer {
    fn frame(&mut self, cancel: &AtomicBool) -> Result<EncodedVideoFrame, PlatformError>;
    fn desktop(&self) -> Option<SessionDesktop> {
        None
    }
    fn stop(&mut self);
}

struct SessionCapture {
    video: H264ScreenCapturer,
    display: DisplayInfo,
}

impl SessionCapture {
    #[allow(clippy::too_many_arguments)]
    fn open(
        target: ExecutorConfig,
        preview: GhostPreview,
        overlay: (Arc<OverlayState>, Option<OverlayLink>),
        privacy: Arc<PrivacyMaskProvider>,
        lens: Option<(SessionLens, Option<LensSource>, Arc<LensSlot>)>,
        max_width: u32,
        fps: u32,
        cancel: &AtomicBool,
    ) -> Result<Self, PlatformError> {
        let display = target.display;
        let video = match (&target.ghost, &lens) {
            (Some(ghost), _) => ghost.open_capture(max_width, fps, preview)?,
            (None, Some((SessionLens::Portal, _, _))) => H264ScreenCapturer::open_portal_window_cancellable(
                opendyv_platform::CaptureTarget::Display(display.clone()),
                max_width,
                fps,
                Some(cancel),
            )?,
            (None, _) => H264ScreenCapturer::open_display_cancellable(&display, max_width, fps, Some(cancel))?,
        };
        Self::start(video, display, target.ghost.is_some(), overlay, privacy, lens, cancel)
    }

    /// Starts streaming `video`. A desktop lens starts on the whole display, and the first frame
    /// moves it onto its target, or pauses it, before reading any pixel: the capturer follows the
    /// lens ahead of each source read. The lens slot is the executor's own, so the input gate
    /// enforces the lens the video shows.
    fn start(
        video: H264ScreenCapturer,
        display: DisplayInfo,
        ghost: bool,
        overlay: (Arc<OverlayState>, Option<OverlayLink>),
        privacy: Arc<PrivacyMaskProvider>,
        lens: Option<(SessionLens, Option<LensSource>, Arc<LensSlot>)>,
        cancel: &AtomicBool,
    ) -> Result<Self, PlatformError> {
        let mut capture = Self { video, display };
        capture.video.set_privacy(Arc::clone(&privacy));
        let (overlay, desktop) = overlay;
        capture.video.set_annotations(overlay);
        if let Some(link) = desktop {
            capture.video.set_desktop_overlay(link);
        }
        if let Some((lens, source, slot)) = lens {
            match lens {
                SessionLens::Desktop(scope) => {
                    let rect = WindowRect::from(&capture.display);
                    let encoded = capture.video.lens_frame_size(rect)?;
                    slot.show_with_source(scope, rect, encoded, source)
                        .map_err(|err| PlatformError::Capture(format!("cannot start the App Lens: {err}")))?;
                }
                SessionLens::Portal => {
                    slot.set_portal_source(source);
                }
            }
            capture.video.set_lens(slot);
        } else {
            capture.video.set_lens(Arc::clone(privacy.lens()));
        }
        let frame = loop {
            if cancel.load(Ordering::Acquire) {
                return Err(PlatformError::Capture("capture shutdown cancelled startup".into()));
            }
            match capture.frame(cancel) {
                Ok(frame) => break frame,
                Err(PlatformError::DesktopPaused) => {
                    thread::sleep(DESKTOP_PAUSE_POLL);
                }
                Err(err) => return Err(err),
            }
        };
        if ghost && (frame.width, frame.height) != (capture.display.width, capture.display.height) {
            info!(
                "Scaling ghost desktop {}x{} to {}x{} for H.264 video",
                capture.display.width, capture.display.height, frame.width, frame.height
            );
        }
        capture.video.request_keyframe();
        Ok(capture)
    }

    fn check_display(expected: &DisplayInfo, actual: &DisplayInfo) -> Result<(), PlatformError> {
        if !opendyv_platform::same_session_display(expected, actual) {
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

    fn desktop(&self) -> Option<SessionDesktop> {
        Some(self.video.desktop().clone())
    }

    fn stop(&mut self) {
        self.video.stop();
    }
}

type CaptureJoin = Arc<Mutex<Option<JoinHandle<Result<()>>>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureWake {
    Start,
    Stop,
    Resume,
}

fn wait_capture_wake(
    wake_rx: &std::sync::mpsc::Receiver<CaptureWake>,
    flag: &AtomicBool,
    timeout: Duration,
    wake_on_resume: bool,
) -> bool {
    if flag.load(Ordering::Acquire) {
        return true;
    }
    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match wake_rx.recv_timeout(remaining) {
            Ok(CaptureWake::Stop) | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return true,
            Ok(CaptureWake::Resume) if wake_on_resume => return flag.load(Ordering::Acquire),
            Ok(CaptureWake::Start | CaptureWake::Resume) => {
                if flag.load(Ordering::Acquire) || Instant::now() >= deadline {
                    return flag.load(Ordering::Acquire);
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return flag.load(Ordering::Acquire),
        }
    }
}

struct CaptureHandle {
    cancel: Arc<AtomicBool>,
    wake: std::sync::mpsc::Sender<CaptureWake>,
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
        let wake_for_resume = wake.clone();
        let (ready_tx, ready) = oneshot::channel();
        let (lifetime, finished) = watch::channel(());
        let handle = thread::Builder::new()
            .name("opendyv-capture".into())
            .spawn(move || {
                if flag.load(Ordering::Acquire) {
                    return Ok(());
                }
                let mut capture = match open(&flag) {
                    Err(_) if flag.load(Ordering::Acquire) => return Ok(()),
                    opened => opened.context("cannot start screen capture, check permissions or use --no-video")?,
                };
                let desktop = capture.desktop();
                let mut result = Ok(());
                let started = ready_tx.send(()).is_ok()
                    && loop {
                        match wake_rx.recv() {
                            Ok(CaptureWake::Start) => break true,
                            Ok(CaptureWake::Resume) => continue,
                            Ok(CaptureWake::Stop) | Err(_) => break false,
                        }
                    };
                if started {
                    let _resume_hook = desktop.as_ref().map(|desktop| {
                        let hook: Arc<DesktopHook> = Arc::new(move |access| {
                            if access == DesktopAccess::Active {
                                let _ = wake_for_resume.send(CaptureWake::Resume);
                            }
                        });
                        desktop.on_transition(&hook);
                        hook
                    });
                    let mut held: Option<(EncodedVideoFrame, u64)> = None;
                    let mut sent_fail_closed = None;
                    while !flag.load(Ordering::Acquire) {
                        let tick = Instant::now();
                        let desktop_state = desktop.as_ref().map(SessionDesktop::poll);
                        if desktop_state.is_some_and(|state| state.access == DesktopAccess::SwitchedAway) {
                            held = None;
                            if wait_capture_wake(&wake_rx, &flag, interval.min(DESKTOP_PAUSE_POLL), true) {
                                break;
                            }
                            continue;
                        }
                        let current_gen = desktop_state.map_or(0, |state| state.generation);
                        if held.as_ref().is_some_and(|(_, held_gen)| *held_gen != current_gen) {
                            held = None;
                        }
                        let frame = match held.take() {
                            Some((frame, _)) => Ok(frame),
                            None => capture.frame(&flag),
                        };
                        if flag.load(Ordering::Acquire) {
                            break;
                        }
                        match frame {
                            Ok(frame) => {
                                let after_state = desktop.as_ref().map(SessionDesktop::poll);
                                if after_state.is_some_and(|state| {
                                    state.access == DesktopAccess::SwitchedAway || state.generation != current_gen
                                }) {
                                    held = None;
                                    if wait_capture_wake(&wake_rx, &flag, interval.min(DESKTOP_PAUSE_POLL), true) {
                                        break;
                                    }
                                    continue;
                                }
                                let fail_closed = frame.fail_closed;
                                match frame_tx.try_send(frame) {
                                    Ok(()) => sent_fail_closed = fail_closed,
                                    Err(mpsc::error::TrySendError::Full(frame))
                                        if frame.is_keyframe || fail_closed != sent_fail_closed =>
                                    {
                                        held = Some((frame, current_gen));
                                    }
                                    Err(mpsc::error::TrySendError::Full(_)) => {}
                                    Err(mpsc::error::TrySendError::Closed(_)) => break,
                                }
                            }
                            Err(PlatformError::DesktopPaused) => {
                                held = None;
                                if wait_capture_wake(&wake_rx, &flag, interval.min(DESKTOP_PAUSE_POLL), true) {
                                    break;
                                }
                                continue;
                            }
                            Err(err) => {
                                result = Err(anyhow!("screen capture stopped: {err}"));
                                break;
                            }
                        }
                        if wait_capture_wake(&wake_rx, &flag, interval.saturating_sub(tick.elapsed()), false) {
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
        let _ = self.wake.send(CaptureWake::Start);
    }

    fn signal_stop(&self) {
        self.cancel.store(true, Ordering::Release);
        let _ = self.wake.send(CaptureWake::Stop);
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

const MIN_WINDOW_REFRESH: Duration = Duration::from_millis(5);
const GHOST_LAUNCH_LENS_WAIT: Duration = Duration::from_secs(5);
pub(crate) const UNUSABLE_PREFERENCES: &str = "The privacy preferences cannot be used, so the session did not start. `opendyv \
                                    doctor` reports why in `privacy.preferences.error`";
pub(crate) const GHOST_WINDOWS: &str = "ghost desktop window tracking is unavailable";
const UNUSABLE_FLAGS: &str = "The privacy flags cannot be applied, so the session did not start";
const FLAGS_ONLY_RESTRICT: &str = "Privacy flags only add restrictions to the active privacy profile";

pub(crate) struct SessionPrivacy {
    provider: Arc<PrivacyMaskProvider>,
    lens: Option<SessionLens>,
    lens_source: Option<LensSource>,
    window_store: Option<WindowSnapshotPublisher>,
    pending_launcher_policy: Option<(crate::preferences::LauncherSlot, Arc<crate::preferences::LauncherPolicy>)>,
    _windows: Option<WindowRefresh>,
    _curtain: Option<crate::preferences::CurtainBinding>,
}

pub(crate) struct SessionBindMeta {
    pub max_width: u32,
    pub video_enabled: bool,
    pub is_ghost: bool,
    pub ghost_dbus: Option<String>,
    pub cli_lens_locked: bool,
    pub resolve_lens: bool,
    pub defer_lens: bool,
    pub defer_launcher_policy: bool,
    pub refuse_saved_lens: Option<(&'static str, &'static str)>,
}

impl Default for SessionBindMeta {
    fn default() -> Self {
        Self {
            max_width: 1280,
            video_enabled: true,
            is_ghost: false,
            ghost_dbus: None,
            cli_lens_locked: false,
            resolve_lens: true,
            defer_lens: false,
            defer_launcher_policy: false,
            refuse_saved_lens: None,
        }
    }
}

impl SessionPrivacy {
    #[cfg(test)]
    pub(crate) fn validate_options(options: &PrivacyOptions) -> Result<()> {
        Self::effective_policy(options).map(|_| ())
    }

    pub(crate) fn validate_procedure_options(options: &PrivacyOptions) -> Result<()> {
        let policy = Self::effective_policy(options)?;
        refuse_saved_lens_for_non_video(
            policy.load().policy(),
            "a procedure",
            "procedures use full-display coordinates and cannot enforce a lens",
        )
    }

    pub(crate) fn effective_policy(options: &PrivacyOptions) -> Result<PrivacyPolicyHandle> {
        let policy = Self::policy_handle(options)?;
        Self::apply_session_edits(&policy, &options.session_edits)?;
        Self::apply_mcp_edits(&policy, &options.mcp_edits)?;
        Ok(policy)
    }

    pub(crate) fn policy_handle(options: &PrivacyOptions) -> Result<PrivacyPolicyHandle> {
        options.policy_handle().map_err(|error| match error {
            PrivacyError::UnknownProfile => anyhow!("{UNUSABLE_FLAGS}: {error}"),
            PrivacyError::Flag { .. } => anyhow!("{UNUSABLE_FLAGS}: {error}. {FLAGS_ONLY_RESTRICT}"),
            PrivacyError::Preferences(_) | PrivacyError::Profile(_) => anyhow!(UNUSABLE_PREFERENCES),
        })
    }

    fn apply_session_edits(policy: &PrivacyPolicyHandle, edits: &[PolicyEdit]) -> Result<()> {
        for edit in edits {
            policy
                .update(edit.clone(), PolicyOrigin::Session)
                .map_err(|refusal| anyhow!("Cannot apply session privacy rule: {refusal}"))?;
        }
        Ok(())
    }

    fn apply_mcp_edits(policy: &PrivacyPolicyHandle, edits: &[PolicyEdit]) -> Result<()> {
        for edit in edits {
            let edit = crate::preferences::unclaimed(edit, policy.load().policy());
            policy.update(edit, PolicyOrigin::Mcp).map_err(|refusal| match refusal {
                opendyv_platform::PolicyRefusal::RestrictOnly(_) => anyhow!(
                    "MCP privacy restrictions may only add session-scoped restrictions without weakening local rules or CLI locks"
                ),
                opendyv_platform::PolicyRefusal::Locked(_) => {
                    anyhow!("MCP privacy restrictions cannot weaken a CLI-locked privacy setting")
                }
                opendyv_platform::PolicyRefusal::Invalid(_) => anyhow!("Invalid MCP privacy restriction"),
                _ => anyhow!("Cannot apply MCP privacy restriction"),
            })?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn bind(
        options: &PrivacyOptions,
        tracker: Result<Box<dyn WindowTracker>, String>,
        display: &DisplayInfo,
        fps: u32,
    ) -> Result<Self> {
        Self::bind_inner(options, tracker, display, fps, SessionBindMeta::default(), false).await
    }

    pub(crate) async fn bind_for_procedure(
        options: &PrivacyOptions,
        tracker: Result<Box<dyn WindowTracker>, String>,
        display: &DisplayInfo,
        fps: u32,
    ) -> Result<Self> {
        let meta = SessionBindMeta {
            resolve_lens: false,
            refuse_saved_lens: Some((
                "a procedure",
                "procedures use full-display coordinates and cannot enforce a lens",
            )),
            ..SessionBindMeta::default()
        };
        Self::bind_inner(options, tracker, display, fps, meta, true).await
    }

    pub(crate) async fn bind_for_exec(
        options: &PrivacyOptions,
        tracker: Result<Box<dyn WindowTracker>, String>,
        display: &DisplayInfo,
        fps: u32,
    ) -> Result<Self> {
        let meta = SessionBindMeta {
            video_enabled: false,
            resolve_lens: false,
            refuse_saved_lens: Some(("opendyv exec", "exec streams no video and cannot enforce a lens")),
            ..SessionBindMeta::default()
        };
        Self::bind_inner(options, tracker, display, fps, meta, false).await
    }

    pub(crate) async fn bind_with_meta(
        options: &PrivacyOptions,
        tracker: Result<Box<dyn WindowTracker>, String>,
        display: &DisplayInfo,
        fps: u32,
        meta: SessionBindMeta,
    ) -> Result<Self> {
        Self::bind_inner(options, tracker, display, fps, meta, false).await
    }

    async fn bind_inner(
        options: &PrivacyOptions,
        tracker: Result<Box<dyn WindowTracker>, String>,
        display: &DisplayInfo,
        fps: u32,
        meta: SessionBindMeta,
        track_spatial: bool,
    ) -> Result<Self> {
        let publisher = WindowSnapshotPublisher::new();
        let policy = Self::policy_handle(options)?;
        if let Some((command, why)) = meta.refuse_saved_lens {
            refuse_saved_lens_for_non_video(policy.load().policy(), command, why)?;
        }
        if meta.is_ghost {
            if let Some(masks) = &options.launcher_masks {
                masks
                    .apply_regions_only(&policy)
                    .map_err(|refusal| anyhow!("Cannot apply the launcher's mask zones: {refusal}"))?;
            }
        } else {
            match &options.launcher_masks {
                Some(masks) => {
                    masks
                        .apply(&policy)
                        .map_err(|refusal| anyhow!("Cannot apply the launcher's mask zones: {refusal}"))?;
                }
                None => policy.share_guards(&ScreenGuards::on_desktop()),
            }
        }
        Self::apply_session_edits(&policy, &options.session_edits)?;
        Self::apply_mcp_edits(&policy, &options.mcp_edits)?;
        let curtain = options
            .launcher_curtain
            .as_ref()
            .map(|curtain| curtain.bind(&policy))
            .transpose()
            .map_err(|refusal| anyhow!("Cannot raise the privacy curtain: {refusal}"))?;
        let mut provider = PrivacyMaskProvider::new(policy).with_video_enabled(meta.video_enabled);
        if meta.is_ghost {
            provider = provider.with_ghost_isolation(meta.ghost_dbus);
        }
        if tracker.is_ok() {
            provider = provider.with_windows(publisher.clone());
        }
        let provider = Arc::new(provider);
        let refresh_channel = tracker.is_ok().then(|| {
            let (tx, rx) = std::sync::mpsc::channel();
            (Arc::new(crate::preferences::WindowRefreshControl::new(tx)), rx)
        });
        let mut pending_launcher_policy = options.launcher_policy.as_ref().map(|slot| {
            let window_source = tracker
                .as_ref()
                .ok()
                .filter(|tracker| tracker.capability() == opendyv_platform::WindowTrackingCapability::Full)
                .and_then(|tracker| tracker.source());
            (
                Arc::clone(slot),
                Arc::new(crate::preferences::LauncherPolicy {
                    provider: provider.clone(),
                    display: display.clone(),
                    fps,
                    max_width: meta.max_width,
                    video_enabled: meta.video_enabled,
                    cli_lens_locked: meta.cli_lens_locked || options.lens.is_some(),
                    is_ghost: meta.is_ghost,
                    window_source,
                    window_refresh: refresh_channel.as_ref().map(|(control, _)| Arc::clone(control)),
                }),
            )
        });
        if !meta.defer_launcher_policy
            && let Some((slot, launcher_policy)) = pending_launcher_policy.take()
        {
            let _ = slot.set(launcher_policy);
        }
        let check = Arc::clone(&provider);
        if let Err(missing) = tokio::task::spawn_blocking(move || check.check_shields()).await? {
            bail!("{}", refusal(missing, None));
        }
        let effective_lens = resolve_lens_choice(
            options.lens.as_ref(),
            options.session_lens.as_ref(),
            provider.policy().load().policy(),
        );
        let desktop_lens = meta
            .resolve_lens
            .then_some(effective_lens.as_ref())
            .flatten()
            .filter(|resolved| !resolved.choice.is_portal());
        let tracker = match tracker {
            Ok(tracker) => {
                let publisher = publisher.clone();
                Ok(tokio::task::spawn_blocking(move || {
                    publisher.refresh(tracker.as_ref());
                    tracker
                })
                .await?)
            }
            other => other,
        };
        let check = Arc::clone(&provider);
        let bound_display = display.clone();
        if let Err(missing) = tokio::task::spawn_blocking(move || check.check_sources(&bound_display, fps)).await? {
            bail!("{}", refusal(missing, tracker.as_ref().err()));
        }
        let (lens, lens_source) = if meta.resolve_lens {
            match &effective_lens {
                Some(resolved) => {
                    (Some(resolve_lens(&resolved.choice, tracker.as_deref(), &publisher)?), resolved.source)
                }
                None => (None, None),
            }
        } else {
            (None, None)
        };
        let window_store = tracker.is_ok().then(|| publisher.clone());
        let windows = match (tracker, refresh_channel) {
            (Ok(tracker), Some((control, rx))) => Some(WindowRefresh::spawn(
                tracker,
                Arc::clone(&provider),
                display.clone(),
                fps,
                desktop_lens.is_some() || meta.cli_lens_locked || meta.defer_lens || track_spatial,
                control,
                rx,
            )?),
            _ => None,
        };
        Ok(Self {
            provider,
            lens,
            lens_source,
            window_store,
            pending_launcher_policy,
            _windows: windows,
            _curtain: curtain,
        })
    }

    /// Exposes the bound session's live [`LauncherPolicy`] to the GUI/MCP only after startup
    /// capture has installed any initial lens, preventing a live profile switch during startup
    /// from being overwritten by the initial lens.
    pub(crate) fn publish_launcher_policy(&mut self) {
        if let Some((slot, policy)) = self.pending_launcher_policy.take() {
            let _ = slot.set(policy);
        }
    }

    /// Resolves a CLI or saved-profile App Lens or Workspace Lens against the ghost compositor's
    /// live tracker after `--launch` applications have been started, waiting briefly for launched
    /// windows to map.
    pub(crate) async fn resolve_launched_lens(
        &mut self,
        choice: &LensChoice,
        source: Option<LensSource>,
        shutdown: &mut Pin<&mut impl Future<Output = ()>>,
    ) -> Result<bool> {
        let flag = choice.flag();
        let unavailable = |reason: &str| {
            anyhow!(
                "{flag} needs to know where windows are, and {reason}, so the session did not start. On GNOME or \
                 KDE, --app-lens portal shares one window you pick, watch-only"
            )
        };
        let Some(windows) = &self._windows else {
            return Err(unavailable(GHOST_WINDOWS));
        };
        let deadline = Instant::now() + GHOST_LAUNCH_LENS_WAIT;
        loop {
            windows.control.wake();
            if let Some(snapshot) = self.provider.latest_windows() {
                match snapshot.capability() {
                    WindowTrackingCapability::Full => match choice.resolve(&snapshot) {
                        Ok(lens) => {
                            self.lens = Some(lens);
                            self.lens_source = source;
                            return Ok(true);
                        }
                        Err(err) if Instant::now() >= deadline => {
                            return Err(anyhow!("{err}, so the session did not start"));
                        }
                        Err(_) => {}
                    },
                    WindowTrackingCapability::IdentityOnly => {
                        return Err(unavailable("this desktop's window tracker reads no window positions"));
                    }
                    WindowTrackingCapability::Unavailable { reason } => return Err(unavailable(reason)),
                }
            } else if Instant::now() >= deadline {
                return Err(unavailable(GHOST_WINDOWS));
            }
            tokio::select! {
                biased;
                _ = shutdown.as_mut() => return Ok(false),
                _ = tokio::time::sleep(Duration::from_millis(25)) => {}
            }
        }
    }

    /// The lens this session runs with, named in its window tracker's first reading.
    pub(crate) fn lens(&self) -> Option<&SessionLens> {
        self.lens.as_ref()
    }

    /// Where the session's initial lens came from (`flag` or `profile`), if any.
    pub(crate) fn lens_source(&self) -> Option<LensSource> {
        self.lens_source
    }

    pub(crate) async fn refresh_windows(&self) {
        if let Some(rx) = self._windows.as_ref().and_then(|w| w.control.refresh_now()) {
            let _ = rx.await;
        }
    }

    pub(crate) fn latest_windows(&self) -> Option<Arc<opendyv_platform::WindowSnapshot>> {
        self.window_store.as_ref().map(WindowSnapshotPublisher::load)
    }

    /// The bound mask provider, shared with capture, input, and procedure observation checks.
    pub(crate) fn provider(&self) -> &Arc<PrivacyMaskProvider> {
        &self.provider
    }

    pub(crate) fn wake_windows(&self) {
        if let Some(windows) = &self._windows {
            windows.control.wake();
        }
    }

    /// The input gate's view of this policy, which shares the capture's mask provider.
    pub(crate) fn input(&self, fps: u32) -> InputPrivacy {
        InputPrivacy {
            provider: Arc::clone(&self.provider),
            max_snapshot_age: staleness_limit(fps),
            settle: FOCUS_SETTLE,
        }
    }
}

/// Refuses non-video local commands (`exec`, `procedure`) when the selected privacy profile has a
/// saved App Lens, so they never silently ignore the saved lens and inject input outside it.
fn refuse_saved_lens_for_non_video(policy: &opendyv_platform::PrivacyPolicy, command: &str, why: &str) -> Result<()> {
    if let Some(lens) = &policy.lens {
        bail!(
            "cannot run {command} while the active privacy profile has a saved App Lens ({}): {why}. Choose a \
             profile without a lens with --privacy-profile, or clear the profile's lens",
            lens.kind().name()
        );
    }
    Ok(())
}

/// Names the windows `choice` means in the tracker's latest reading, or says why this session
/// cannot run it. A lens never runs unlensed: without a tracker that reads window positions, a
/// window, app or workspace lens refuses to start.
fn resolve_lens(
    choice: &LensChoice,
    tracker: Result<&dyn WindowTracker, &String>,
    publisher: &WindowSnapshotPublisher,
) -> Result<SessionLens> {
    let flag = choice.flag();
    if !choice.is_portal() {
        let unavailable = |reason: &str| {
            anyhow!(
                "{flag} needs to know where windows are, and {reason}, so the session did not start. On GNOME or \
                 KDE, --app-lens portal shares one window you pick, watch-only"
            )
        };
        let tracker = tracker.map_err(|reason| unavailable(reason))?;
        if let WindowTrackingCapability::Unavailable { reason } = tracker.capability() {
            return Err(unavailable(&reason));
        }
        let snapshot = publisher.load();
        match snapshot.capability() {
            WindowTrackingCapability::Full => {}
            WindowTrackingCapability::IdentityOnly => {
                return Err(unavailable("this desktop's window tracker reads no window positions"));
            }
            WindowTrackingCapability::Unavailable { reason } => return Err(unavailable(reason)),
        }
    }
    choice.resolve(&publisher.load()).map_err(|error| anyhow!("{error}, so the session did not start"))
}

fn window_refresh_period(fps: u32) -> Duration {
    (Duration::from_secs(1) / fps.max(1) / 2).max(MIN_WINDOW_REFRESH)
}

fn refusal(missing: MissingSource, no_tracker: Option<&String>) -> String {
    let (missing, fix) = match (missing, no_tracker) {
        (MissingSource::Windows(WindowSourceUnavailable::Missing), Some(reason)) => {
            (MissingSource::Windows(WindowSourceUnavailable::Failed(reason.clone())), "remove those rules and presets")
        }
        (missing @ MissingSource::Windows(_), _) => (missing, "remove those rules and presets"),
        (MissingSource::ConfirmWindows(WindowSourceUnavailable::Missing), Some(reason)) => (
            MissingSource::ConfirmWindows(WindowSourceUnavailable::Failed(reason.clone())),
            "turn those input gates off",
        ),
        (missing @ MissingSource::ConfirmWindows(_), _) => (missing, "turn those input gates off"),
        (missing @ MissingSource::Shield { .. }, _) => (missing, "turn that shield off"),
    };
    format!(
        "The privacy policy cannot be enforced here, so the session did not start: {missing}. To share the screen, \
         {fix} in the active privacy profile and on the command line, or choose the Default profile; region masks \
         and spotlights need no extra source"
    )
}

struct WindowRefresh {
    control: Arc<crate::preferences::WindowRefreshControl>,
    _hand_back_hook: Arc<opendyv_platform::CurtainHook>,
    thread: Option<JoinHandle<()>>,
}

impl WindowRefresh {
    /// Reads the windows every half frame while the policy or an active lens needs them, and at
    /// a lower cadence while the launcher's running-windows list is open. Wakes immediately when
    /// signalled after a live rule, lens, or takeover hand-back change.
    fn spawn(
        tracker: Box<dyn WindowTracker>,
        provider: Arc<PrivacyMaskProvider>,
        display: DisplayInfo,
        fps: u32,
        always: bool,
        control: Arc<crate::preferences::WindowRefreshControl>,
        signals: std::sync::mpsc::Receiver<crate::preferences::WindowRefreshSignal>,
    ) -> Result<Self> {
        let period = window_refresh_period(fps);
        let ui_period = period.max(Duration::from_millis(250));
        let hand_back_control = Arc::clone(&control);
        let hand_back_hook: Arc<opendyv_platform::CurtainHook> = Arc::new(move || {
            hand_back_control.wake();
        });
        provider.on_takeover_ended(&hand_back_hook);
        let thread_control = Arc::clone(&control);
        let thread = thread::Builder::new()
            .name("opendyv-windows".into())
            .spawn(move || {
                let mut last_ui_refresh = Instant::now();
                let mut last_revision = provider.policy().load().revision();
                loop {
                    let now = Instant::now();
                    let active = always || provider.needs_windows(now);
                    let wait = if active { period } else { ui_period };
                    match signals.recv_timeout(wait) {
                        Ok(crate::preferences::WindowRefreshSignal::Stop)
                        | Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                        Ok(crate::preferences::WindowRefreshSignal::Wake) => {
                            last_revision = provider.policy().load().revision();
                            last_ui_refresh = Instant::now();
                            provider.track_windows(tracker.as_ref(), &display, fps);
                        }
                        Ok(crate::preferences::WindowRefreshSignal::Sync(reply)) => {
                            last_revision = provider.policy().load().revision();
                            last_ui_refresh = Instant::now();
                            provider.track_windows(tracker.as_ref(), &display, fps);
                            let _ = reply.send(());
                        }
                        Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                            let now = Instant::now();
                            let revision = provider.policy().load().revision();
                            let changed = revision != last_revision;
                            let watching =
                                thread_control.is_watching() && now.duration_since(last_ui_refresh) >= ui_period;
                            if always || provider.needs_windows(now) || changed || watching {
                                last_revision = revision;
                                last_ui_refresh = now;
                                provider.track_windows(tracker.as_ref(), &display, fps);
                            }
                        }
                    }
                }
            })
            .context("failed to spawn the window tracking worker")?;
        Ok(Self { control, _hand_back_hook: hand_back_hook, thread: Some(thread) })
    }
}

impl Drop for WindowRefresh {
    fn drop(&mut self) {
        self.control.stop();
        if let Some(thread) = self.thread.take() {
            join_thread_on_drop(thread);
        }
    }
}

const DESKTOP_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// Background poller for live OS desktop-switch monitors (Windows sessions and probe-backed
/// tests) so `--no-video` sessions, idle intervals, long sleeps, and pending confirmations still
/// observe complete `Active -> SwitchedAway -> Active` transitions. Wakes and joins immediately on
/// drop without waiting for desktop restoration.
struct DesktopPoller {
    stop: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    thread: Option<JoinHandle<()>>,
}

impl DesktopPoller {
    fn spawn(desktop: SessionDesktop) -> Result<Option<Self>> {
        Self::spawn_with(desktop, |run| thread::Builder::new().name("opendyv-desktop".into()).spawn(run))
    }

    fn spawn_with<S>(desktop: SessionDesktop, spawn_thread: S) -> Result<Option<Self>>
    where
        S: FnOnce(Box<dyn FnOnce() + Send + 'static>) -> std::io::Result<JoinHandle<()>>,
    {
        if !desktop.needs_polling() {
            return Ok(None);
        }
        let stop = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let thread_stop = Arc::clone(&stop);
        let thread = spawn_thread(Box::new(move || {
            let (lock, cv) = &*thread_stop;
            let mut stopped = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
            while !*stopped {
                drop(stopped);
                let _ = desktop.poll();
                let guard = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                if *guard {
                    break;
                }
                let (next, _) =
                    cv.wait_timeout(guard, DESKTOP_POLL_INTERVAL).unwrap_or_else(std::sync::PoisonError::into_inner);
                stopped = next;
            }
        }))
        .context("failed to spawn the session desktop monitor thread")?;
        Ok(Some(Self { stop, thread: Some(thread) }))
    }
}

fn spawn_desktop_poller(config: &EventLoopConfig) -> Result<Option<DesktopPoller>> {
    #[cfg(test)]
    if let Some(reason) = config.desktop_poller_spawn_error {
        return DesktopPoller::spawn_with(config.desktop.clone(), |_| Err(std::io::Error::other(reason)));
    }
    DesktopPoller::spawn(config.desktop.clone())
}

impl Drop for DesktopPoller {
    fn drop(&mut self) {
        let (lock, cv) = &*self.stop;
        *lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
        cv.notify_all();
        if let Some(thread) = self.thread.take() {
            join_thread_on_drop(thread);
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
    fn diagnostics(&self) -> AudioCaptureDiagnostics {
        AudioCaptureDiagnostics::default()
    }
    fn last_error(&self) -> Option<String>;
    fn stop(&mut self);
}

impl AudioCaptureControl for AudioCaptureStream {
    fn diagnostics(&self) -> AudioCaptureDiagnostics {
        AudioCaptureStream::diagnostics(self)
    }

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

    fn diagnostics(&self) -> Option<AudioCaptureDiagnostics> {
        self.stream.as_ref().map(|stream| stream.diagnostics())
    }

    fn last_error(&self) -> Option<String> {
        self.stream.as_ref().and_then(|s| s.last_error())
    }

    async fn stop_and_join(mut self, rx: &mut mpsc::Receiver<EncodedAudioFrame>) -> Option<AudioCaptureDiagnostics> {
        rx.close();
        let mut stream = self.stream.take()?;
        let mut stats = tokio::task::spawn_blocking(move || {
            stream.stop();
            stream.diagnostics()
        })
        .await
        .ok()?;
        stats.channel_drops += rx.len() as u64;
        Some(stats)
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
    fn snapshot(&self) -> AudioPlaybackSinkSnapshot;
    fn stop_with_snapshot(&mut self) -> (AudioPlaybackSinkSnapshot, usize);
    fn buffered_samples(&self) -> usize;
    fn push_opus_for_epoch(
        &self,
        opus_packet: &[u8],
        expected_clear_epoch: u64,
    ) -> std::result::Result<usize, PlatformError>;
    fn clear(&self);
    fn is_running(&self) -> bool;
    fn stop(&mut self);
}

impl AudioPlaybackControl for AudioPlaybackSink {
    fn snapshot(&self) -> AudioPlaybackSinkSnapshot {
        AudioPlaybackSink::snapshot(self)
    }

    fn buffered_samples(&self) -> usize {
        AudioPlaybackSink::buffered_samples(self)
    }

    fn stop_with_snapshot(&mut self) -> (AudioPlaybackSinkSnapshot, usize) {
        AudioPlaybackSink::stop_with_snapshot(self)
    }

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
        summary: Option<PlaybackResult>,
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

            let mut progress = CallbackProgress::default();
            let mut runner_clear_discards = 0;
            let mut sample = summary.as_ref().map(|_| {
                let mut interval = tokio::time::interval(Duration::from_secs(1));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                interval
            });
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
                    _ = async { sample.as_mut().expect("guarded").tick().await }, if sample.is_some() => {
                        progress.sample(&sink, last_applied_clear_epoch, runner_clear_discards);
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
                            runner_clear_discards += 1;
                            continue;
                        }
                        if sink.push_opus_for_epoch(&pkt.opus, pkt.clear_epoch).is_err() && !sink.is_running() {
                            warn!("Audio playback output stopped after device error, continuing without speaker playback");
                            break;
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
            let stopped_at = tokio::time::Instant::now();
            let _ = tokio::task::spawn_blocking(move || {
                if let Some(summary) = summary {
                    let (snapshot, queued) = sink.stop_with_snapshot();
                    let report =
                        progress.record(snapshot, queued, last_applied_clear_epoch, runner_clear_discards, stopped_at);
                    let _ = summary.set(report);
                } else {
                    sink.stop();
                }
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

const AUDIO_SUMMARY_PERIOD: Duration = Duration::from_secs(5);
const AUDIO_STATS_TIMEOUT: Duration = Duration::from_millis(50);

struct OutboundAudioSummary {
    next: tokio::time::Instant,
    stopped_at: Option<tokio::time::Instant>,
    capture_ended: bool,
    previous_frames: u64,
    previous_privacy_discards: u64,
    stall_after: tokio::time::Instant,
}

impl OutboundAudioSummary {
    fn new() -> Self {
        let next = tokio::time::Instant::now() + AUDIO_SUMMARY_PERIOD;
        Self {
            next,
            stopped_at: None,
            capture_ended: false,
            previous_frames: 0,
            previous_privacy_discards: 0,
            stall_after: next,
        }
    }

    fn emit(
        &mut self,
        send: AudioSendDiagnostics,
        capture: Option<AudioCaptureDiagnostics>,
        privacy_frame_discards: u64,
        transport: Option<AudioTransportStats>,
        status: CaptureStatus,
    ) {
        let now = self.stopped_at.unwrap_or_else(tokio::time::Instant::now);
        let stats = capture.unwrap_or_default();
        let frames = stats.frames;
        let total_privacy_discards = stats.privacy_discards.saturating_add(privacy_frame_discards);
        self.next = now + AUDIO_SUMMARY_PERIOD;
        let frames_advanced = frames.captured_frames != self.previous_frames;
        let privacy_advanced = total_privacy_discards != self.previous_privacy_discards;
        if frames_advanced {
            self.previous_frames = frames.captured_frames;
            self.stall_after = self.next;
        }
        if privacy_advanced {
            self.previous_privacy_discards = total_privacy_discards;
            self.stall_after = self.next;
        }
        let state = if !send.enabled {
            "disabled"
        } else if !send.negotiated.send {
            "not-negotiated"
        } else if matches!(status, CaptureStatus::Starting) {
            "starting"
        } else if self.capture_ended || matches!(status, CaptureStatus::Unavailable) || capture.is_none() {
            "unavailable"
        } else if now >= self.stall_after || stats.last_callback_age.is_some_and(|age| age >= AUDIO_SUMMARY_PERIOD) {
            "stalled"
        } else if !frames_advanced && privacy_advanced {
            "privacy-muted"
        } else {
            match frames.last_peak {
                None => "starting",
                Some(0.0) => "silent",
                Some(_) => "active",
            }
        };
        let level = |value: Option<f32>| value.map_or_else(|| "none".into(), |v| v.to_string());
        let (rtp_packets, rtp_bytes, rtp_retransmits, rtcp_rr, rtcp_lost, rtcp_frac_lost, rtcp_nacks) = match transport
        {
            Some(t) => (
                t.packets_sent.to_string(),
                t.bytes_sent.to_string(),
                t.retransmitted_packets_sent.to_string(),
                t.rtcp_rr_reports.to_string(),
                t.rtcp_remote_packets_lost.to_string(),
                format!("{:.3}", t.rtcp_remote_fraction_lost),
                t.nack_count.to_string(),
            ),
            None => (
                "none".into(),
                "none".into(),
                "none".into(),
                "none".into(),
                "none".into(),
                "none".into(),
                "none".into(),
            ),
        };
        let phase = if self.stopped_at.is_some() { "final" } else { "periodic" };
        info!(
            "Outbound audio {phase} capture={state} negotiated_send={} peak={} rms={} callbacks={} \
             input_sample_frames={} captured_frames={} silent_frames={} non_silent_frames={} encoded_packets={} \
             local_writes={} callback_drops={} channel_drops={} privacy_chunk_discards={} \
             privacy_frame_discards={} gap_events={} gap_packets={} encode_failures={} write_failures={} \
             canceled_writes={} disabled_sends={} unaccepted_sends={} rtp_packets={} rtp_bytes={} \
             rtp_retransmits={} rtcp_rr={} rtcp_lost={} rtcp_frac_lost={} rtcp_nacks={} \
             (local writes do not prove remote receipt)",
            send.negotiated.send,
            level(frames.last_peak),
            level(frames.last_rms),
            stats.callbacks,
            stats.input_sample_frames,
            frames.captured_frames,
            frames.silent_frames,
            frames.non_silent_frames,
            frames.encoded_packets,
            send.successful_writes,
            stats.callback_drops,
            stats.channel_drops,
            stats.privacy_discards,
            privacy_frame_discards,
            send.gap_events,
            send.gap_packets,
            frames.encode_failures,
            send.write_failures,
            send.canceled_writes,
            send.disabled_sends,
            send.unaccepted_sends,
            rtp_packets,
            rtp_bytes,
            rtp_retransmits,
            rtcp_rr,
            rtcp_lost,
            rtcp_frac_lost,
            rtcp_nacks
        );
    }
}

enum CaptureStatus {
    Starting,
    Open,
    Unavailable,
}

enum AudioActivity {
    Frame(EncodedAudioFrame),
    Summary,
    Idle,
}

struct SessionAudio {
    summary: Option<OutboundAudioSummary>,
    capture: Option<AudioCaptureHandle>,
    capture_rx: mpsc::Receiver<EncodedAudioFrame>,
    capture_open: bool,
    pending_write: Option<Pin<Box<dyn Future<Output = Result<()>> + Send>>>,
    playback: Option<AudioPlaybackHandle>,
    pending_capture: Option<PendingCaptureTask>,
    pending_playback: Option<PendingPlaybackTask>,
    startup_aborted: Arc<std::sync::atomic::AtomicBool>,
    privacy: Option<PrivacyPolicyHandle>,
    privacy_frame_discards: u64,
}

impl SessionAudio {
    fn disabled() -> Self {
        let (tx, rx) = mpsc::channel(1);
        drop(tx);
        Self {
            summary: None,
            capture: None,
            capture_rx: rx,
            capture_open: false,
            pending_write: None,
            playback: None,
            pending_capture: None,
            pending_playback: None,
            startup_aborted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            privacy: None,
            privacy_frame_discards: 0,
        }
    }

    #[cfg(test)]
    fn from_ready(
        capture: Option<AudioCaptureHandle>,
        capture_rx: mpsc::Receiver<EncodedAudioFrame>,
        playback: Option<AudioPlaybackHandle>,
    ) -> Self {
        Self {
            summary: None,
            capture_open: capture.is_some(),
            pending_write: None,
            capture,
            capture_rx,
            playback,
            pending_capture: None,
            pending_playback: None,
            startup_aborted: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            privacy: None,
            privacy_frame_discards: 0,
        }
    }

    fn notify_clear(&self, epoch: u64) {
        if let Some(playback) = self.playback.as_ref() {
            playback.notify_clear(epoch);
        }
    }

    fn has_activity(&self) -> bool {
        !self.startup_aborted.load(std::sync::atomic::Ordering::Acquire)
            && (self.summary.is_some()
                || self.pending_capture.is_some()
                || self.capture_open
                || self.pending_write.is_some()
                || self.pending_playback.is_some())
    }

    fn emit_summary(&mut self, session: &impl SessionTransport, transport: Option<AudioTransportStats>) {
        let stats = self.capture.as_ref().and_then(AudioCaptureHandle::diagnostics);
        let status = if self.pending_capture.is_some() {
            CaptureStatus::Starting
        } else if self.capture_rx.is_closed() {
            CaptureStatus::Unavailable
        } else {
            CaptureStatus::Open
        };
        if let Some(summary) = &mut self.summary {
            summary.emit(session.audio_send_diagnostics(), stats, self.privacy_frame_discards, transport, status);
        }
    }

    fn handle_activity(&mut self, session: &impl SessionTransport, activity: AudioActivity) {
        match activity {
            AudioActivity::Frame(frame)
                if self.privacy.as_ref().is_some_and(|p| !p.admits_microphone(frame.captured_at)) =>
            {
                self.privacy_frame_discards = self.privacy_frame_discards.saturating_add(1);
                debug!(
                    target: "opendyv_app::audio",
                    event = "outbound_privacy_discard",
                    privacy_frame_discards = self.privacy_frame_discards,
                    "Discarded queued microphone frame blocked by privacy policy"
                );
            }
            AudioActivity::Frame(frame) => self.start_write(session, frame),
            AudioActivity::Summary => self.emit_summary(session, None),
            AudioActivity::Idle => {}
        }
    }

    async fn handle_activity_with_stats(&mut self, session: &impl SessionTransport, activity: AudioActivity) {
        match activity {
            AudioActivity::Summary => {
                let transport =
                    tokio::time::timeout(AUDIO_STATS_TIMEOUT, session.audio_transport_stats()).await.ok().flatten();
                self.emit_summary(session, transport);
            }
            other => self.handle_activity(session, other),
        }
    }

    fn start_write(&mut self, session: &impl SessionTransport, frame: EncodedAudioFrame) {
        debug_assert!(self.pending_write.is_none());
        self.pending_write = Some(Box::pin(session.push_audio_frame(frame)));
    }

    /// Drives pending audio device startup and yields outbound encoded microphone frames as soon
    /// as capture is ready. Cancel-safe for use inside `tokio::select!`.
    async fn next_activity(&mut self) -> AudioActivity {
        loop {
            let poll_pending_cap = self.pending_capture.is_some();
            let writing = self.pending_write.is_some();
            let poll_cap_rx = !poll_pending_cap && self.capture_open && !writing;
            let poll_pending_play = self.pending_playback.is_some();
            if !poll_pending_cap && !poll_cap_rx && !poll_pending_play && !writing && self.summary.is_none() {
                return AudioActivity::Idle;
            }
            tokio::select! {
                biased;
                _ = async { tokio::time::sleep_until(self.summary.as_ref().expect("guarded").next).await }, if self.summary.is_some() => {
                    return AudioActivity::Summary;
                }
                res = async { self.pending_playback.as_mut().expect("guarded").await }, if poll_pending_play => {
                    self.pending_playback = None;
                    match res {
                        Ok(Some(Ok((handle, fmt)))) => {
                            info!(
                                sample_rate = fmt.sample_rate,
                                channels = fmt.channels,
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
                                "Started microphone audio capture"
                            );
                            if let Some(summary) = &mut self.summary {
                                let diag = cap.diagnostics().unwrap_or_default();
                                summary.previous_frames = diag.frames.captured_frames;
                                summary.previous_privacy_discards =
                                    diag.privacy_discards.saturating_add(self.privacy_frame_discards);
                                summary.stall_after = tokio::time::Instant::now() + AUDIO_SUMMARY_PERIOD;
                            }
                            self.capture = Some(cap);
                            self.capture_rx = rx;
                            self.capture_open = true;
                        }
                        Ok(Some(Err(PlatformError::AudioUnavailable(_)))) => {
                            warn!("Microphone audio capture unavailable; continuing without microphone input");
                            self.capture_open = false;
                        }
                        Ok(Some(Err(_))) => {
                            warn!("Microphone audio capture failed to start; continuing without microphone input");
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
                        Some(frame) => return AudioActivity::Frame(frame),
                        None => {
                            self.capture_open = false;
                            if self.capture.as_ref().and_then(AudioCaptureHandle::last_error).is_some() {
                                warn!(
                                    "Microphone audio capture stopped after device error; continuing without microphone input"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    fn signal_stop(&mut self) {
        if let Some(summary) = &mut self.summary
            && summary.stopped_at.is_none()
        {
            summary.stopped_at = Some(tokio::time::Instant::now());
            summary.capture_ended = self.capture.is_some() && self.capture_rx.is_closed();
        }
        self.startup_aborted.store(true, std::sync::atomic::Ordering::Release);
        self.capture_open = false;
        self.capture_rx.close();
        self.pending_write = None;
        if let Some(ref playback) = self.playback {
            playback.signal_stop();
        }
    }

    async fn stop_and_join(mut self) -> Option<AudioCaptureDiagnostics> {
        self.signal_stop();
        let active_capture = self.capture.take();
        let active_playback = self.playback.take();
        let pending_capture = self.pending_capture.take();
        let pending_playback = self.pending_playback.take();

        // Unwind capture and playback concurrently so an active microphone stops immediately
        // even if speaker startup is still pending, and every pending opener is joined and
        // stopped deterministically before teardown completes.
        let active_rx = &mut self.capture_rx;
        let stop_capture = async move {
            if let Some(cap) = active_capture {
                return cap.stop_and_join(active_rx).await;
            }
            if let Some(task) = pending_capture
                && let Ok(Some(Ok((cap, mut rx, _)))) = task.await
            {
                return cap.stop_and_join(&mut rx).await;
            }
            None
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
        tokio::join!(stop_capture, stop_playback).0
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
    summary: Option<PlaybackResult>,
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
                    Err(_) if open_aborted.load(Ordering::Acquire) => None,
                    Err(err) => Some(Err(err)),
                })
                .await;

                match opened {
                    Ok(Some(Ok((mut sink, fmt)))) => {
                        if playback_aborted.load(std::sync::atomic::Ordering::Acquire) {
                            let _ = tokio::task::spawn_blocking(move || sink.stop()).await;
                            return None;
                        }
                        Some(Ok((AudioPlaybackHandle::spawn(sink, inbound_rx, clear_watcher, summary), fmt)))
                    }
                    Ok(Some(Err(err))) => {
                        if let Some(summary) = summary {
                            let _ = summary.set(PlaybackReport::from_start_error(&err));
                        }
                        Some(Err(err))
                    }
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
        summary: None,
        capture: None,
        capture_rx: rx,
        capture_open: false,
        pending_write: None,
        playback: None,
        pending_capture,
        pending_playback,
        startup_aborted,
        privacy: None,
        privacy_frame_discards: 0,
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
    use std::mem::MaybeUninit;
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
                        let line = decode_stdin_line(&pending, &printable_signal_keys(input_fd));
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
                            let line = decode_stdin_line(&pending, &printable_signal_keys(input_fd));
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

    /// Drops control characters and `signal_keys`, such as the `^C` an injected Ctrl+C leaves while
    /// the input executor holds this terminal's signal keys off, so `/quit` still matches after one.
    pub(super) fn decode_stdin_line(bytes: &[u8], signal_keys: &[u8]) -> String {
        let trimmed = bytes.strip_suffix(b"\r").unwrap_or(bytes);
        let text = String::from_utf8_lossy(trimmed);
        let injected = |ch: char| u8::try_from(ch).is_ok_and(|byte| signal_keys.contains(&byte));
        text.chars()
            .filter(|&ch| ch == '\t' || !(ch.is_control() || injected(ch)))
            .collect::<String>()
            .trim()
            .to_string()
    }

    /// The printable characters `fd`'s terminal turns into signals, as `stty intr x` sets them. The
    /// terminal never passes one typed on the keyboard to stdin, so one there was injected.
    fn printable_signal_keys(fd: RawFd) -> Vec<u8> {
        let mut attrs = MaybeUninit::<libc::termios>::uninit();
        // SAFETY: tcgetattr fills the struct when it succeeds, and it is read only then.
        let attrs = unsafe {
            if libc::tcgetattr(fd, attrs.as_mut_ptr()) != 0 {
                return Vec::new();
            }
            attrs.assume_init()
        };
        #[cfg(not(target_vendor = "apple"))]
        let slots = [libc::VINTR, libc::VQUIT, libc::VSUSP];
        #[cfg(target_vendor = "apple")]
        let slots = [libc::VINTR, libc::VQUIT, libc::VSUSP, libc::VDSUSP];
        slots.iter().map(|&slot| attrs.c_cc[slot]).filter(u8::is_ascii_graphic).collect()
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

    #[cfg(test)]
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

pub(crate) fn command_kind_label(kind: &CommandKind) -> &'static str {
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
    match raw.map(|s| s.strip_prefix("computer.").unwrap_or(s)) {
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
    // Zero is a missing capture timestamp, not a sample from the NTP epoch.
    let input_video_capture_ntp_ms = input_video_capture_ntp_ms.filter(|&ms| ms != 0);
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

fn confirm_result_fits_wire_limit(command_id: &str) -> bool {
    fits_wire_limit(&ClientEvent::command_results(vec![CommandExecutionResult {
        command_id: command_id.to_owned(),
        ok: true,
        error: None,
        output: Some(CONFIRM_CONTINUED_OUTPUT.into()),
        timing: None,
    }]))
}

fn fit_single_result(_batch_seq: Option<u64>, mut res: CommandExecutionResult) -> Option<CommandExecutionResult> {
    if fits_wire_limit(&ClientEvent::command_results(vec![res.clone()])) {
        return Some(res);
    }
    if let Some(output) = res.output.as_deref() {
        res.output = Some(truncate_utf8(output, 1024));
    }
    if let Some(err) = res.error.as_deref() {
        res.error = Some(truncate_utf8(err, 1024));
    }
    if fits_wire_limit(&ClientEvent::command_results(vec![res.clone()])) {
        return Some(res);
    }
    // Never strip a required confirm review output down to a status-only result, which the server
    // rejects with `invalid_result`; returning None lets the caller NACK instead.
    if res.ok && res.output.as_deref() == Some(CONFIRM_CONTINUED_OUTPUT) {
        return None;
    }
    // Try status-only acknowledgement (preserving `ok` without optional output/error) before NACKing.
    res.output = None;
    res.error = None;
    fits_wire_limit(&ClientEvent::command_results(vec![res.clone()])).then_some(res)
}

fn partition_command_results(
    batch_seq: Option<u64>,
    results: Vec<CommandExecutionResult>,
) -> Vec<Vec<CommandExecutionResult>> {
    if results.is_empty() {
        return Vec::new();
    }
    if fits_wire_limit(&ClientEvent::command_results(results.clone())) {
        return vec![results];
    }
    // Pack into bounded chunks that each fit within MAX_EVENT_BYTES.
    let mut chunks = Vec::new();
    let mut current: Vec<CommandExecutionResult> = Vec::new();
    for res in results {
        let Some(fitted) = fit_single_result(batch_seq, res) else {
            return Vec::new();
        };
        current.push(fitted);
        if !fits_wire_limit(&ClientEvent::command_results(current.clone())) {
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

enum BatchResults {
    Send(Vec<CommandExecutionResult>),
    Oversized,
}

async fn send_command_results_fitted<S: SessionTransport>(
    session: &S,
    batch_seq: Option<u64>,
    results: BatchResults,
) -> bool {
    let (count, chunks) = match results {
        BatchResults::Send(results) if results.is_empty() => return false,
        BatchResults::Send(results) => (results.len(), partition_command_results(batch_seq, results)),
        BatchResults::Oversized => (1, Vec::new()),
    };
    if chunks.is_empty() {
        warn!(batch_seq = ?batch_seq, "Command results could not fit within 64 KiB wire limit; sending nack");
        if let Err(err) = session.send_nack(batch_seq, "command results exceed wire limit".into()).await {
            warn!("Failed to send computer.input.nack for oversized results: {err}");
        }
        return false;
    }
    let complete = chunks.iter().map(Vec::len).sum::<usize>() == count;
    for chunk in chunks {
        if let Err(err) = session.send_command_results(batch_seq, chunk).await {
            warn!("Failed to send command results: {err}");
            return false;
        }
    }
    complete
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
    command_seq: u64,
    next_stream_seq: u64,
    active: HashMap<String, StreamedCommandState>,
    active_order: VecDeque<String>,
    cancelled: HashSet<String>,
    capacity_exceeded: bool,
}

impl CommandStreamTracker {
    fn next_command_seq(&mut self) -> u64 {
        self.command_seq = self.command_seq.saturating_add(1);
        self.command_seq
    }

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
                let (delta_bytes, delta_points) = match &update.append {
                    Some(CommandAppend::Text(text)) => (text.len(), 0),
                    Some(CommandAppend::Points(points)) => (std::mem::size_of_val(points.as_slice()), points.len()),
                    None => (0, 0),
                };
                entry.preview_bytes = entry.preview_bytes.saturating_add(delta_bytes).min(MAX_PREVIEW_BYTES);
                entry.delta_chunks = entry.delta_chunks.saturating_add(1);
                debug!(
                    stream_seq = entry.stream_seq,
                    op = "delta",
                    field = allowlisted_stream_field(update.field.as_deref()),
                    delta_bytes,
                    delta_points,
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
    received_while_paused: bool,
    desktop_generation: u64,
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

    fn apply_cancellation(&mut self, cancelled_id: &str, report: &mut impl FnMut(&CommandUpdate)) {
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
                report(&item.update);
                false
            }
        });
    }
}

enum IngestedBatch {
    Rejected(String),
    CapacityExceeded,
    StreamingOnly,
    Ready(ReadyBatch),
}

fn ingest_command_batch(
    config: &EventLoopConfig,
    batch_seq_tracker: &mut BatchSeqTracker,
    stream_tracker: &mut CommandStreamTracker,
    pending_events: &mut PendingEvents,
    batch_seq: Option<u64>,
    updates: Vec<CommandUpdate>,
) -> IngestedBatch {
    let received_at = Instant::now();
    let received_ntp_ms = now_ntp_ms();
    let desktop = config.desktop.poll();

    if let Err(reason) = batch_seq_tracker.check_and_advance(batch_seq) {
        warn!(
            batch_seq = ?batch_seq,
            last_batch_seq = ?batch_seq_tracker.last_seq,
            reason = %reason,
            "Rejecting out-of-order or conflicting command batch"
        );
        return IngestedBatch::Rejected(reason);
    }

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
            pending_events
                .apply_cancellation(&cancelled_id, &mut |u| config.cancelled(stream_tracker.next_command_seq(), u));
        }
    }

    if stream_tracker.capacity_exceeded() {
        return IngestedBatch::CapacityExceeded;
    }

    let mut prepared = Vec::new();
    for u in ready_updates {
        if stream_tracker.is_cancelled(&u.id) {
            if u.command.as_ref().is_some_and(|c| c.kind == CommandKind::Confirm) {
                info!("Preserving cancelled Confirm update as a failed confirmation gate");
                prepared.push(ReadyUpdate { update: u, cancelled_confirm: true });
            } else {
                config.cancelled(stream_tracker.next_command_seq(), &u);
                info!("Dropping Ready command cancelled in stream");
            }
        } else {
            prepared.push(ReadyUpdate { update: u, cancelled_confirm: false });
        }
    }

    if prepared.is_empty() {
        IngestedBatch::StreamingOnly
    } else {
        IngestedBatch::Ready(ReadyBatch {
            batch_seq,
            received_at,
            received_ntp_ms,
            received_while_paused: desktop.access == DesktopAccess::SwitchedAway,
            desktop_generation: desktop.generation,
            updates: prepared,
            suppressed: false,
        })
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

    fn apply_cancellation(&mut self, cancelled_id: &str, report: &mut impl FnMut(&CommandUpdate)) {
        for (ev, _) in &mut self.queue {
            if let QueuedEvent::ReadyBatch(batch) = ev {
                batch.apply_cancellation(cancelled_id, report);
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
    Denied { reason: String },
    Unavailable { reason: String },
    Cancelled { safety_blocked: bool },
    DesktopPaused,
    Exit,
}

/// What a confirmation shows: `handler` goes to the confirmation handler, which may pass it to
/// another program, and `terminal` to this machine's terminal, with a source label.
struct ConfirmPrompt<'a> {
    source: ConfirmSource,
    handler: &'a str,
    terminal: &'a str,
    asked: Option<&'a (dyn Fn() + Sync)>,
}

fn bypasses_batch_suppression(kind: &CommandKind) -> bool {
    matches!(kind, CommandKind::Stop | CommandKind::Hangup | CommandKind::CancelConfirmation | CommandKind::Release)
}

enum SessionExit {
    Local,
    Closed,
    Fatal(anyhow::Error),
    Terminal(ReadyBatch),
}

const MAX_DRAIN_EVENTS: usize = MAX_PENDING_EVENTS * 8;
const MAX_PENDING_CONTROL_WRITES: usize = 32;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ControlWriteKind {
    Nack,
    AudioClear,
}

struct PendingControlWrite {
    kind: ControlWriteKind,
    fut: Pin<Box<dyn Future<Output = Result<()>> + Send>>,
}

#[derive(Default)]
struct PendingControlWrites {
    active: Option<PendingControlWrite>,
    queued: VecDeque<PendingControlWrite>,
}

impl PendingControlWrites {
    fn push(&mut self, kind: ControlWriteKind, fut: impl Future<Output = Result<()>> + Send + 'static) {
        let write = PendingControlWrite { kind, fut: Box::pin(fut) };
        if self.active.is_none() {
            self.active = Some(write);
            return;
        }
        if kind == ControlWriteKind::AudioClear
            && self.queued.iter().any(|item| item.kind == ControlWriteKind::AudioClear)
        {
            return;
        }
        if self.queued.len() >= MAX_PENDING_CONTROL_WRITES {
            warn!(kind = ?kind, "Dropping control write while transport send queue is full");
            return;
        }
        self.queued.push_back(write);
    }

    fn is_active(&self) -> bool {
        self.active.is_some()
    }

    async fn next_completion(&mut self) -> (ControlWriteKind, Result<()>) {
        let active = self.active.as_mut().expect("guarded by is_active");
        let result = (&mut active.fut).await;
        let kind = active.kind;
        self.active = self.queued.pop_front();
        (kind, result)
    }

    fn clear(&mut self) {
        self.active = None;
        self.queued.clear();
    }
}

fn finish_control_write(
    session: &impl SessionTransport,
    audio: &SessionAudio,
    kind: ControlWriteKind,
    result: Result<()>,
) {
    match kind {
        ControlWriteKind::Nack => {
            if let Err(err) = result {
                warn!("Failed to send computer.input.nack: {err}");
            }
        }
        ControlWriteKind::AudioClear => {
            if let Err(err) = result {
                warn!("Failed to send audio_clear: {err}");
            }
            audio.notify_clear(session.audio_clear_epoch());
        }
    }
}

enum DriveGuard<'a> {
    None,
    SafetyOnly,
    Command { id: &'a str, approved: Option<&'a [String]> },
}

struct BusySession<'a, S, F> {
    session: &'a mut S,
    config: &'a EventLoopConfig,
    audio: &'a mut SessionAudio,
    batch_seq: &'a mut BatchSeqTracker,
    stream: &'a mut CommandStreamTracker,
    pending: &'a mut PendingEvents,
    control_writes: &'a mut PendingControlWrites,
    closed: &'a mut watch::Receiver<bool>,
    stdin: &'a mut mpsc::Receiver<StdinLine>,
    stdin_open: &'a mut bool,
    deferred: &'a mut VecDeque<StdinLine>,
    shutdown: Pin<&'a mut F>,
    discard_stdin: bool,
    exit: Option<SessionExit>,
    fatal_nack: Option<(Option<u64>, String)>,
    safety_blocked: bool,
}

impl<S: SessionTransport, F: Future<Output = ()>> BusySession<'_, S, F> {
    fn queue_nack(&mut self, batch_seq: Option<u64>, reason: String) {
        let send = self.session.send_nack(batch_seq, reason);
        self.control_writes.push(ControlWriteKind::Nack, send);
    }

    fn queue_audio_clear(&mut self) {
        let send = self.session.clear_audio();
        self.audio.notify_clear(self.session.audio_clear_epoch());
        self.control_writes.push(ControlWriteKind::AudioClear, send);
    }

    fn finish_control_write(&mut self, kind: ControlWriteKind, result: Result<()>) {
        finish_control_write(self.session, self.audio, kind, result);
    }

    fn receive(&mut self, event: Option<ServerEvent>) {
        match event {
            None => self.exit = Some(SessionExit::Closed),
            Some(ev @ (ServerEvent::SessionClosed { .. } | ServerEvent::Error { .. })) => {
                self.exit =
                    Some(emit_disconnect_diagnostic(self.config, ev).map_or(SessionExit::Closed, SessionExit::Fatal));
            }
            Some(ServerEvent::ComputerSafetyFinished { outcome, explanation, .. }) => {
                self.config.print_line(format_args!(
                    "[safety] {:?}: {:?}",
                    outcome,
                    self.config.redactor.redact_opt(explanation.as_deref())
                ));
                self.safety_blocked |= outcome != SafetyOutcome::Allowed;
            }
            Some(ServerEvent::ComputerCommands { batch_seq, updates }) => {
                match ingest_command_batch(self.config, self.batch_seq, self.stream, self.pending, batch_seq, updates) {
                    IngestedBatch::Rejected(reason) => self.queue_nack(batch_seq, reason),
                    IngestedBatch::StreamingOnly => {}
                    IngestedBatch::CapacityExceeded => {
                        self.fatal_nack = Some((batch_seq, "cancellation tracker capacity exceeded".into()));
                        self.exit = Some(SessionExit::Fatal(anyhow!("cancellation tracker capacity exceeded")));
                    }
                    IngestedBatch::Ready(batch) => {
                        if batch.first_terminal_index(self.stream).is_some() {
                            self.exit = Some(SessionExit::Terminal(batch));
                        } else if !self.pending.push_ready_batch(batch) {
                            self.exit = Some(SessionExit::Fatal(anyhow!("deferred command queue overflowed")));
                        }
                    }
                }
            }
            Some(ServerEvent::AudioClear {}) => self.audio.notify_clear(self.session.audio_clear_epoch()),
            Some(other) => {
                self.pending.push_event(other);
            }
        }
        if self.exit.is_some() {
            self.audio.signal_stop();
        }
    }

    fn can_read_stdin(&self) -> bool {
        *self.stdin_open
            && (self.discard_stdin || self.config.observe.is_none() || self.deferred.len() < MAX_PENDING_STDIN)
    }

    fn line(&mut self, line: Option<StdinLine>) {
        match line {
            None => *self.stdin_open = false,
            Some(line) if matches!(line.text.trim(), "/quit" | "/exit") => {
                self.config.end.record(ShutdownReason::ExplicitQuit);
                self.exit = Some(SessionExit::Local);
            }
            Some(line) if line.text.trim() == "/audio-clear" => self.queue_audio_clear(),
            Some(line) if is_privacy_command(&line.text) => {
                self.config.privacy_command(&line.text);
            }
            Some(_) if self.discard_stdin => {}
            Some(line) if self.deferred.len() < MAX_PENDING_STDIN => self.deferred.push_back(line),
            Some(_) => warn!("Dropping deferred stdin line while command batch is busy"),
        }
        if self.exit.is_some() {
            self.audio.signal_stop();
        }
    }

    async fn drain(&mut self, mut video: Option<&mut SessionVideo<'_>>) {
        for _ in 0..MAX_DRAIN_EVENTS {
            if self.exit.is_some() && !matches!(self.exit, Some(SessionExit::Local)) {
                return;
            }
            tokio::select! {
                biased;
                _ = &mut self.shutdown, if self.exit.is_none() => self.exit = Some(SessionExit::Local),
                _ = wait_for_closed(self.closed) => self.exit = Some(SessionExit::Closed),
                (kind, result) = tokio::task::unconstrained(self.control_writes.next_completion()),
                    if self.control_writes.is_active() && self.exit.is_none() =>
                {
                    self.finish_control_write(kind, result);
                }
                event = tokio::task::unconstrained(self.config.next_event(self.session)) => {
                    self.receive(event);
                    if self.exit.is_none() && let Some(video) = video.as_deref_mut() {
                        pump_ready_media(self.session, video, self.audio).await;
                    }
                }
                line = tokio::task::unconstrained(self.stdin.recv()), if self.can_read_stdin() && self.exit.is_none() => {
                    self.line(line);
                    if self.exit.is_none() && let Some(video) = video.as_deref_mut() {
                        pump_ready_media(self.session, video, self.audio).await;
                    }
                }
                _ = std::future::ready(()) => return,
            }
        }
        if self.exit.is_none() {
            self.exit = Some(SessionExit::Fatal(anyhow!("inbound transport event flood exceeded drain budget")));
        }
    }

    fn revoked(&self, approved: &[String]) -> bool {
        approved.iter().any(|id| self.stream.is_cancelled(id))
            || self.pending.has_control_cancelling_confirm(self.stream)
    }

    async fn drive<T>(
        &mut self,
        video: &mut SessionVideo<'_>,
        work: impl Future<Output = T>,
        guard: DriveGuard<'_>,
    ) -> Option<T> {
        tokio::pin!(work);
        while self.exit.is_none() {
            tokio::select! {
                biased;
                _ = &mut self.shutdown => self.exit = Some(SessionExit::Local),
                _ = wait_for_closed(self.closed) => self.exit = Some(SessionExit::Closed),
                result = &mut work => return Some(result),
                (kind, result) = self.control_writes.next_completion(), if self.control_writes.is_active() => {
                    self.finish_control_write(kind, result);
                }
                event = self.config.next_event(self.session) => {
                    self.receive(event);
                    if self.exit.is_none() {
                        pump_ready_media(self.session, video, self.audio).await;
                    }
                }
                line = self.stdin.recv(), if self.can_read_stdin() => {
                    self.line(line);
                    if self.exit.is_none() {
                        pump_ready_media(self.session, video, self.audio).await;
                    }
                }
                media = next_media_item(video, self.audio), if video.open || self.audio.has_activity() => {
                    handle_media_item(self.session, video, self.audio, media).await;
                }
            }
            let interrupted = match guard {
                DriveGuard::None => false,
                DriveGuard::SafetyOnly => self.safety_blocked,
                DriveGuard::Command { id, approved } => {
                    self.safety_blocked || self.stream.is_cancelled(id) || approved.is_some_and(|ids| self.revoked(ids))
                }
            };
            if interrupted {
                return None;
            }
        }
        self.audio.signal_stop();
        None
    }

    async fn drive_send<T>(
        &mut self,
        video: &mut SessionVideo<'_>,
        executor: &impl CommandRunner,
        work: impl Future<Output = T>,
    ) -> Option<T> {
        tokio::pin!(work);
        loop {
            match self.drive(video, &mut work, DriveGuard::SafetyOnly).await {
                Some(result) => return Some(result),
                None if self.exit.is_some() => return None,
                None => {
                    if std::mem::take(&mut self.safety_blocked) {
                        self.pending.suppress_queued_commands();
                        self.release(video, executor).await;
                    }
                }
            }
        }
    }

    async fn cleanup<T>(&mut self, video: &mut SessionVideo<'_>, work: impl Future<Output = T>) -> T {
        tokio::pin!(work);
        let result = match self.drive(video, &mut work, DriveGuard::None).await {
            Some(result) => result,
            None => work.await,
        };
        self.drain(Some(video)).await;
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute(
        &mut self,
        video: &mut SessionVideo<'_>,
        executor: &impl CommandRunner,
        id: &str,
        cmd: &CommandBody,
        approved: Option<&[String]>,
        approvals: &[InputApproval],
    ) -> (Option<InputOutcome>, bool) {
        if cmd.kind == CommandKind::TaskFinish {
            let released = self.release(video, executor).await;
            let interrupted = self.exit.is_some()
                || self.safety_blocked
                || self.stream.is_cancelled(id)
                || approved.is_some_and(|ids| self.revoked(ids));
            let error = if !released {
                Some("failed to release held inputs".into())
            } else if interrupted {
                Some("command cancelled".into())
            } else {
                None
            };
            let result = CommandExecutionResult {
                command_id: id.to_owned(),
                ok: error.is_none(),
                error,
                output: None,
                timing: None,
            };
            return (Some(InputOutcome::Done(result)), interrupted);
        }
        let (cancel, signal) = watch::channel(false);
        let work = executor.execute_confirmable(id, cmd, Some(&signal), approvals);
        tokio::pin!(work);
        if let Some(outcome) = self.drive(video, &mut work, DriveGuard::Command { id, approved }).await {
            self.drain(Some(video)).await;
            let interrupted =
                self.safety_blocked || self.stream.is_cancelled(id) || approved.is_some_and(|ids| self.revoked(ids));
            let result = match outcome {
                InputOutcome::Done(result) => result,
                InputOutcome::Confirm(request) if !interrupted => {
                    return (Some(InputOutcome::Confirm(request)), false);
                }
                InputOutcome::Confirm(_) => cancelled_result(id, self.safety_blocked),
            };
            if !result.ok || interrupted {
                self.cleanup(video, executor.cancel_owned_input()).await;
                self.release(video, executor).await;
            }
            return (Some(InputOutcome::Done(result)), self.stream.is_cancelled(id));
        }

        cancel.send_replace(true);
        let release = self.exit.is_none();
        let settlement = async {
            let cleanup = async {
                if release {
                    executor.cancel_owned_input().await;
                    if let Err(err) = executor.release_all().await {
                        warn!("Failed to release held inputs after command cancellation: {err}");
                    }
                }
            };
            tokio::pin!(cleanup);
            tokio::select! {
                biased;
                result = &mut work => {
                    cleanup.await;
                    Some(result)
                }
                _ = &mut cleanup => tokio::time::timeout(Duration::from_millis(250), &mut work).await.ok(),
            }
        };
        let settled = self.cleanup(video, settlement).await.and_then(|outcome| match outcome {
            InputOutcome::Done(result) => Some(result),
            InputOutcome::Confirm(_) => None,
        });
        let result = match settled {
            Some(result)
                if result.ok
                    || !matches!(
                        result.error.as_deref(),
                        Some(
                            "cancelled"
                                | "command cancelled"
                                | "input execution error: input command cancelled"
                                | "input execution error: pf command cancelled"
                                | "input execution error: pf script cancelled"
                        )
                    ) =>
            {
                Some(result)
            }
            _ if self.exit.is_some() => None,
            _ => Some(cancelled_result(id, self.safety_blocked)),
        };
        (result.map(InputOutcome::Done), true)
    }

    async fn release(&mut self, video: &mut SessionVideo<'_>, executor: &impl CommandRunner) -> bool {
        if let Err(err) = self.cleanup(video, executor.release_all()).await {
            warn!("Failed to release held inputs: {err}");
            return false;
        }
        true
    }
}

fn cancelled_result(id: &str, safety_blocked: bool) -> CommandExecutionResult {
    CommandExecutionResult {
        command_id: id.to_owned(),
        ok: false,
        error: Some(if safety_blocked { "command cancelled by safety outcome" } else { "command cancelled" }.into()),
        output: None,
        timing: None,
    }
}

fn refused_result(id: &str, reason: BlockReason) -> CommandExecutionResult {
    CommandExecutionResult {
        command_id: id.to_owned(),
        ok: false,
        error: Some(PlatformError::Blocked(reason).to_string()),
        output: None,
        timing: None,
    }
}

pub(crate) fn privacy_audit_line(
    kind: &CommandKind,
    action: &PrivacyAction,
    label: Option<&str>,
    title: Option<&str>,
) -> String {
    let mut line = match action {
        PrivacyAction::Refused(code) => format!("refused {}: {code}", command_kind_label(kind)),
        PrivacyAction::Asked(gate) => format!("asking before {}: {}", command_kind_label(kind), gate.name()),
    };
    if let Some(label) = label {
        line.push_str(&format!(" ({label})"));
    }
    if let Some(title) = title {
        line.push_str(&format!(" in \"{title}\""));
    }
    line
}

/// The local audit line for a command `opendyv exec` ran, when the privacy gate refused it. `exec`
/// takes no `--audit-window-titles`, so the line names no window.
pub(crate) fn refusal_line(
    kind: &CommandKind,
    result: &CommandExecutionResult,
    detail: &BlockDetail,
) -> Option<String> {
    let code = result.error.as_deref().and_then(privacy_block_code)?;
    let line = privacy_audit_line(kind, &PrivacyAction::Refused(code.to_owned()), detail.label.as_deref(), None);
    Some(format!("[privacy] {}", sanitize_terminal_text(&line)))
}

/// The code of a result the privacy gate refused, which is all of it the service sees.
pub(crate) fn privacy_block_code(error: &str) -> Option<&str> {
    error.strip_prefix("blocked_by_privacy_policy:")
}

/// Raises or lowers the curtain, for `/curtain` and the launcher's curtain controls alike, and
/// returns what the session reports about it, in order.
pub(crate) fn set_curtain(policy: &PrivacyPolicyHandle, on: bool) -> Vec<SessionEvent> {
    let note = |line: &str| SessionEvent::Log(line.to_owned());
    let muted = policy.load().policy().shields.get(Shield::MuteMicOnCurtain);
    match policy.update(PolicyEdit::SetCurtain(on), PolicyOrigin::Session) {
        Ok(_) if on && muted => {
            vec![note("Curtain up: the video is blank, the microphone is muted and input is refused until /curtain")]
        }
        Ok(_) if on => vec![note("Curtain up: the video is blank and input is refused until /curtain")],
        Ok(_) => {
            let paused = policy.health().fail_closed();
            let curtain = policy.load().curtain_active();
            let line = if paused.is_some() {
                "Curtain down. Video stays blank while a privacy source is unavailable."
            } else {
                "Curtain down: the video shows the screen again"
            };
            vec![SessionEvent::Privacy { paused, curtain }, note(line)]
        }
        Err(refusal) => vec![note(&format!("Cannot change the curtain: {refusal}"))],
    }
}

fn is_privacy_command(text: &str) -> bool {
    matches!(text.trim(), "/curtain" | "/privacy")
}

pub(crate) struct PrivacyCounts {
    pub deny: usize,
    pub allow: usize,
    pub exclude: usize,
    pub spotlight: usize,
}

pub(crate) fn privacy_counts(policy: &opendyv_platform::PrivacyPolicy) -> PrivacyCounts {
    let rules = |mode: RuleMode| policy.app_rules.iter().filter(|rule| rule.enabled && rule.mode == mode).count();
    let regions =
        |kind: RegionKind| policy.regions.iter().filter(|region| region.enabled && region.kind == kind).count();
    PrivacyCounts {
        deny: rules(RuleMode::Deny),
        allow: rules(RuleMode::Allow),
        exclude: regions(RegionKind::Exclude),
        spotlight: regions(RegionKind::Spotlight),
    }
}

/// What `/privacy` prints: the profile, the curtain, and what the policy protects, by kind and
/// count. It names no app rule, title pattern or region, so a shared terminal log reveals none.
fn privacy_summary(state: &PrivacyPolicyState, lens: Option<&LensSlot>) -> Vec<String> {
    let policy = state.policy();
    let names = |names: Vec<&str>| if names.is_empty() { "none".to_owned() } else { names.join(", ") };
    let counts = privacy_counts(policy);
    let mode = match policy.app_policy_mode {
        AppPolicyMode::Denylist => "denylist",
        AppPolicyMode::Allowlist => "allowlist",
    };
    let hotkeys: Vec<String> = policy.input_gates.denied_hotkeys.iter().map(ToString::to_string).collect();
    vec![
        format!(
            "profile {}, curtain {}, {mode}, {} deny and {} allow app rules, {} masked regions, {} spotlights",
            state.active_profile(),
            if state.curtain_active() { "up" } else { "down" },
            counts.deny,
            counts.allow,
            counts.exclude,
            counts.spotlight,
        ),
        format!("presets: {}", names(policy.presets.iter().map(|preset| preset.name()).collect())),
        format!(
            "shields: {}",
            names(Shield::ALL.into_iter().filter(|&shield| policy.shields.get(shield)).map(Shield::name).collect())
        ),
        format!(
            "input gates: {}",
            names(
                InputGate::ALL.into_iter().filter(|&gate| policy.input_gates.get(gate)).map(InputGate::name).collect()
            )
        ),
        format!("denied hotkeys: {}", names(hotkeys.iter().map(String::as_str).collect())),
        format!("locked by command-line flags: {}", state.locks().len()),
    ]
    .into_iter()
    .chain(lens.and_then(LensSlot::load).map(|lens| lens_summary(&lens)))
    .collect()
}

/// The question a confirmation gate asks. The handler's copy names no app, since a handler may
/// pass it to another program; this machine's terminal also shows the target app.
pub(crate) fn local_confirm_prompts(request: &ConfirmationRequest) -> (String, String) {
    let question = match request.gate() {
        InputGate::ConfirmOnAppSwitch => "Allow the next action to switch to another app",
        InputGate::ConfirmOnPasswordField => "Allow the next action to type into a password field",
        InputGate::ConfirmOnTerminalType => "Allow the next action to type into a terminal",
    };
    let terminal = match request.app() {
        Some(app) => format!("{question} ({app})?"),
        None => format!("{question}?"),
    };
    (format!("{question}?"), terminal)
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

pub(crate) fn sanitize_terminal_text(text: &str) -> String {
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

#[cfg(test)]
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
    if is_privacy_command(trimmed) {
        config.privacy_command(trimmed);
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

async fn handle_stdin_line_driving<S: SessionTransport, F: Future<Output = ()>>(
    busy: &mut BusySession<'_, S, F>,
    video: &mut SessionVideo<'_>,
    executor: &impl CommandRunner,
    overlay: &OverlayState,
    line: StdinLine,
) -> bool {
    let trimmed = line.text.trim();
    if trimmed.is_empty() {
        return false;
    }
    if trimmed == "/quit" || trimmed == "/exit" {
        busy.config.end.record(ShutdownReason::ExplicitQuit);
        return true;
    }
    if trimmed == "/clear" {
        overlay.clear();
        busy.config.emit(SessionEvent::Log("Annotations cleared".into()));
        let send = busy.session.send_event(&ClientEvent::AnnotationsClear {});
        if let Some(Err(err)) = busy.drive_send(video, executor, send).await {
            warn!("Failed to send annotations.clear: {err}");
            busy.config.emit(SessionEvent::Error("Could not clear remote annotations".into()));
        }
        return false;
    }
    if is_privacy_command(trimmed) {
        busy.config.privacy_command(trimmed);
        return false;
    }
    if trimmed == "/audio-clear" {
        busy.queue_audio_clear();
        return false;
    }
    let send = busy.session.send_text(trimmed.to_string());
    match busy.drive_send(video, executor, send).await {
        Some(Ok(())) => busy.config.emit(SessionEvent::Log("Prompt sent".into())),
        Some(Err(err)) => {
            error!("Failed to send prompt: {err}");
            busy.config.emit(SessionEvent::Error("Could not send prompt".into()));
        }
        None => {}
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

async fn send_batch_reports_driving<S: SessionTransport, F: Future<Output = ()>>(
    busy: &mut BusySession<'_, S, F>,
    video: &mut SessionVideo<'_>,
    executor: &impl CommandRunner,
    batch_seq: Option<u64>,
    results: BatchResults,
    timing_records: Vec<TelemetryRecord>,
    task_finish_seq: Option<u64>,
) {
    let sent = match results {
        BatchResults::Send(results) if results.is_empty() => false,
        other => {
            let (count, chunks) = match other {
                BatchResults::Send(results) => (results.len(), partition_command_results(batch_seq, results)),
                BatchResults::Oversized => (1, Vec::new()),
            };
            if chunks.is_empty() {
                warn!(batch_seq = ?batch_seq, "Command results could not fit within 64 KiB wire limit; sending nack");
                let send = busy.session.send_nack(batch_seq, "command results exceed wire limit".into());
                match busy.drive_send(video, executor, send).await {
                    Some(Err(err)) => warn!("Failed to send computer.input.nack for oversized results: {err}"),
                    Some(Ok(())) => {}
                    None => return,
                }
                false
            } else {
                let mut complete = chunks.iter().map(Vec::len).sum::<usize>() == count;
                for chunk in chunks {
                    let send = busy.session.send_command_results(batch_seq, chunk);
                    match busy.drive_send(video, executor, send).await {
                        Some(Ok(())) => {}
                        Some(Err(err)) => {
                            warn!("Failed to send command results: {err}");
                            complete = false;
                            break;
                        }
                        None => return,
                    }
                }
                complete
            }
        }
    };
    if let Some(seq) = task_finish_seq {
        busy.config.emit(if sent {
            SessionEvent::TaskFinished { seq }
        } else {
            SessionEvent::Error("Could not send all task results".into())
        });
    }
    if !timing_records.is_empty() {
        for report in partition_telemetry_records(timing_records) {
            let send = busy.session.send_event(&ClientEvent::TelemetryReport(report));
            match busy.drive_send(video, executor, send).await {
                Some(Ok(())) => {}
                Some(Err(err)) => {
                    warn!("Failed to send telemetry.report: {err}");
                    break;
                }
                None => return,
            }
        }
    }
}

async fn send_batch_reports(
    session: &impl SessionTransport,
    batch_seq: Option<u64>,
    results: BatchResults,
    timing_records: Vec<TelemetryRecord>,
    exiting: bool,
    task_finish_seq: Option<u64>,
    config: &EventLoopConfig,
) {
    let send = async {
        let sent = send_command_results_fitted(session, batch_seq, results).await;
        if let Some(seq) = task_finish_seq {
            config.emit(if sent {
                SessionEvent::TaskFinished { seq }
            } else {
                SessionEvent::Error("Could not send all task results".into())
            });
        }
        if !timing_records.is_empty() {
            send_telemetry_report(session, timing_records).await;
        }
    };
    if exiting {
        if tokio::time::timeout(EXIT_REPORT_TIMEOUT, send).await.is_err() {
            warn!("Timed out sending batch reports during shutdown");
        }
    } else {
        send.await;
    }
}

async fn acknowledge_terminal_batch<S, E>(
    session: &S,
    executor: &E,
    stream_tracker: &mut CommandStreamTracker,
    config: &EventLoopConfig,
    mut batch: ReadyBatch,
) where
    S: SessionTransport,
    E: CommandRunner,
{
    let Some(idx) = batch.first_terminal_index(stream_tracker) else {
        return;
    };
    let item = batch.updates.remove(idx);
    let Some(cmd) = item.update.command.as_ref() else {
        return;
    };
    let Some(capture_ntp_ms) =
        stream_tracker.take_ready_capture_ntp_ms(&item.update.id, item.update.input_video_capture_ntp_ms)
    else {
        return;
    };
    let command_seq = stream_tracker.next_command_seq();
    config.action(command_seq, cmd);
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
    config.command(command_seq, &cmd.kind, &res);
    let mut records = Vec::new();
    if config.send_telemetry_reports
        && let Some(record) = command_timing_record(command_seq, &timing)
    {
        records.push(record);
    }
    send_batch_reports(session, batch.batch_seq, BatchResults::Send(vec![res]), records, true, None, config).await;
    config.cancel_remaining(stream_tracker, &batch.updates);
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

struct SessionVideo<'a> {
    frames: &'a mut mpsc::Receiver<EncodedVideoFrame>,
    pending_write: Option<Pin<Box<dyn Future<Output = Result<()>> + Send>>>,
    open: bool,
    prefer_audio: bool,
    sending: Option<Sending>,
    picture: Option<PictureSize>,
    shown: &'a (dyn Fn(PictureSize) + Sync),
    privacy: Option<VideoPrivacy<'a>>,
    desktop: Option<&'a SessionDesktop>,
    desktop_rx: Option<watch::Receiver<u64>>,
    _desktop_hook: Option<Arc<DesktopHook>>,
}

struct Sending {
    picture: PictureSize,
    protect_epoch: u64,
    keyframe_epoch: Option<u64>,
    captured_at: Instant,
    desktop_generation: u64,
    started: bool,
}

struct VideoPrivacy<'a> {
    health: &'a PrivacyHealth,
    paused: Option<Unavailable>,
    report: &'a (dyn Fn(Option<Unavailable>) + Sync),
}

impl VideoPrivacy<'_> {
    fn admits(&mut self, frame: &EncodedVideoFrame) -> bool {
        if frame.fail_closed != self.paused {
            self.paused = frame.fail_closed;
            (self.report)(frame.fail_closed);
        }
        let epoch = self.health.protect_epoch();
        if frame.protect_epoch < epoch {
            debug!(frame_epoch = frame.protect_epoch, epoch, "Dropping a video frame encoded before protection grew");
            return false;
        }
        true
    }
}

impl<'a> SessionVideo<'a> {
    fn new(frames: &'a mut mpsc::Receiver<EncodedVideoFrame>, shown: &'a (dyn Fn(PictureSize) + Sync)) -> Self {
        Self {
            frames,
            pending_write: None,
            open: true,
            prefer_audio: false,
            sending: None,
            picture: None,
            shown,
            privacy: None,
            desktop: None,
            desktop_rx: None,
            _desktop_hook: None,
        }
    }

    fn with_privacy(mut self, health: &'a PrivacyHealth, report: &'a (dyn Fn(Option<Unavailable>) + Sync)) -> Self {
        self.privacy = Some(VideoPrivacy { health, paused: None, report });
        self
    }

    fn with_desktop(mut self, desktop: &'a SessionDesktop) -> Self {
        let (tx, rx) = watch::channel(0u64);
        let hook: Arc<DesktopHook> = Arc::new(move |_| {
            tx.send_modify(|tick| *tick = tick.wrapping_add(1));
        });
        desktop.on_transition(&hook);
        self.desktop = Some(desktop);
        self.desktop_rx = Some(rx);
        self._desktop_hook = Some(hook);
        self
    }

    fn desktop_blocks(&self, captured_at: Instant) -> bool {
        let Some(desktop) = self.desktop else { return false };
        let state = desktop.poll();
        state.access == DesktopAccess::SwitchedAway || state.resumed_at.is_some_and(|resumed| captured_at < resumed)
    }

    fn desktop_blocks_sending(&self, sent: &Sending) -> bool {
        let Some(desktop) = self.desktop else { return false };
        let state = desktop.poll();
        state.access == DesktopAccess::SwitchedAway
            || state.generation != sent.desktop_generation
            || state.resumed_at.is_some_and(|resumed| sent.captured_at < resumed)
    }

    fn admits(&mut self, frame: &EncodedVideoFrame) -> bool {
        if self.desktop_blocks(frame.captured_at) {
            debug!("Dropping video frame captured before or during session desktop pause");
            return false;
        }
        self.privacy.as_mut().is_none_or(|privacy| privacy.admits(frame))
    }

    fn start_write(&mut self, session: &impl SessionTransport, frame: EncodedVideoFrame) {
        debug_assert!(self.pending_write.is_none());
        let desktop_generation = match self.desktop {
            Some(desktop) => {
                let state = desktop.poll();
                if state.access == DesktopAccess::SwitchedAway
                    || state.resumed_at.is_some_and(|resumed| frame.captured_at < resumed)
                {
                    debug!("Dropping video frame captured before or during session desktop pause");
                    return;
                }
                state.generation
            }
            None => 0,
        };
        if !self.privacy.as_mut().is_none_or(|privacy| privacy.admits(&frame)) {
            return;
        }
        if let Some(rx) = &mut self.desktop_rx {
            let _ = rx.borrow_and_update();
        }
        self.sending = Some(Sending {
            picture: PictureSize { width: frame.width, height: frame.height },
            protect_epoch: frame.protect_epoch,
            keyframe_epoch: frame.is_keyframe.then_some(frame.protect_epoch),
            captured_at: frame.captured_at,
            desktop_generation,
            started: false,
        });
        self.pending_write = Some(Box::pin(session.push_video_frame(frame)));
    }

    async fn next_activity(&mut self) -> VideoActivity {
        if let Some(sent) = self.sending.as_ref() {
            let blocked_by_desktop = self.desktop_blocks_sending(sent);
            let blocked_by_privacy = !sent.started
                && self.privacy.as_ref().is_some_and(|privacy| sent.protect_epoch < privacy.health.protect_epoch());
            if blocked_by_desktop || blocked_by_privacy {
                debug!("Dropping a pending video frame because desktop paused or protection grew");
                self.pending_write = None;
                self.sending = None;
            } else if let Some(sent) = &mut self.sending {
                sent.started = true;
            }
        }
        enum WriteOutcome {
            Done(Result<()>),
            DesktopPaused,
        }
        let outcome = if let Some(write) = &mut self.pending_write {
            let sending_gen = self.sending.as_ref().map_or(0, |s| s.desktop_generation);
            let sending_captured = self.sending.as_ref().map(|s| s.captured_at);
            if let (Some(desktop), Some(rx)) = (self.desktop, &mut self.desktop_rx) {
                let wait_desktop = async {
                    loop {
                        let state = desktop.poll();
                        if state.access == DesktopAccess::SwitchedAway
                            || state.generation != sending_gen
                            || sending_captured.zip(state.resumed_at).is_some_and(|(at, resumed)| at < resumed)
                        {
                            return;
                        }
                        if rx.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                };
                tokio::select! {
                    biased;
                    () = wait_desktop => Some(WriteOutcome::DesktopPaused),
                    result = write => Some(WriteOutcome::Done(result)),
                }
            } else {
                Some(WriteOutcome::Done(write.await))
            }
        } else {
            None
        };
        match outcome {
            Some(WriteOutcome::Done(result)) => {
                self.pending_write = None;
                let blocked = self.sending.as_ref().is_some_and(|s| self.desktop_blocks_sending(s));
                if let Some(sent) = self.sending.take().filter(|_| result.is_ok() && !blocked) {
                    if let (Some(epoch), Some(privacy)) = (sent.keyframe_epoch, &self.privacy) {
                        privacy.health.record_keyframe_written(epoch);
                    }
                    if self.picture.replace(sent.picture) != Some(sent.picture) {
                        (self.shown)(sent.picture);
                    }
                }
                return VideoActivity::Written(result);
            }
            Some(WriteOutcome::DesktopPaused) => {
                debug!("Cancelling pending video write because session desktop switched");
                self.pending_write = None;
                self.sending = None;
            }
            None => {}
        }
        loop {
            let Some(frame) = self.frames.recv().await else {
                self.open = false;
                return VideoActivity::Closed;
            };
            if self.admits(&frame) {
                return VideoActivity::Frame(frame);
            }
        }
    }
}

enum VideoActivity {
    Frame(EncodedVideoFrame),
    Written(Result<()>),
    Closed,
}

enum MediaItem {
    Video(VideoActivity),
    Audio(AudioActivity),
}

async fn next_media_item(video: &mut SessionVideo<'_>, audio: &mut SessionAudio) -> MediaItem {
    let item = if video.prefer_audio {
        tokio::select! {
            biased;
            activity = audio.next_activity(), if audio.has_activity() => MediaItem::Audio(activity),
            activity = video.next_activity(), if video.open => MediaItem::Video(activity),
        }
    } else {
        tokio::select! {
            biased;
            activity = video.next_activity(), if video.open => MediaItem::Video(activity),
            activity = audio.next_activity(), if audio.has_activity() => MediaItem::Audio(activity),
        }
    };
    video.prefer_audio = matches!(item, MediaItem::Video(_));
    item
}

async fn handle_media_item(
    session: &impl SessionTransport,
    video: &mut SessionVideo<'_>,
    audio: &mut SessionAudio,
    item: MediaItem,
) {
    match item {
        MediaItem::Video(VideoActivity::Frame(frame)) => video.start_write(session, frame),
        MediaItem::Video(VideoActivity::Written(Err(err))) => {
            if let Some(TransceiverError::VideoSendFailed(reason)) = err.downcast_ref() {
                warn!("Failed to push H.264 frame: {reason}");
            } else {
                warn!("Failed to push H.264 frame");
            }
        }
        MediaItem::Audio(activity) => audio.handle_activity_with_stats(session, activity).await,
        _ => {}
    }
}

/// Non-blockingly advances up to a small bounded number of already-ready audio steps without
/// touching `SessionVideo` (used while startup is awaiting the first video write outcome).
async fn pump_ready_audio(session: &impl SessionTransport, audio: &mut SessionAudio) {
    const MAX_PUMP_STEPS: usize = 8;
    for _ in 0..MAX_PUMP_STEPS {
        if !audio.has_activity() {
            return;
        }
        let activity = tokio::select! {
            biased;
            activity = tokio::task::unconstrained(audio.next_activity()) => Some(activity),
            _ = std::future::ready(()) => None,
        };
        match activity {
            Some(activity) => audio.handle_activity_with_stats(session, activity).await,
            None => return,
        }
    }
}

/// Non-blockingly advances up to a small bounded number of already-ready video/audio steps so
/// bursts of streaming deltas, telemetry frames, or fast command batches do not starve media.
async fn pump_ready_media(session: &impl SessionTransport, video: &mut SessionVideo<'_>, audio: &mut SessionAudio) {
    const MAX_PUMP_STEPS: usize = 8;
    for _ in 0..MAX_PUMP_STEPS {
        if !video.open && !audio.has_activity() {
            return;
        }
        let item = tokio::select! {
            biased;
            media = tokio::task::unconstrained(next_media_item(video, audio)) => Some(media),
            _ = std::future::ready(()) => None,
        };
        match item {
            Some(media) => handle_media_item(session, video, audio, media).await,
            None => return,
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_confirmation<S, F>(
    busy: &mut BusySession<'_, S, F>,
    command_id: &str,
    approved_confirm_ids: &[String],
    prompt: &ConfirmPrompt<'_>,
    remaining_in_batch: &[ReadyUpdate],
    desktop_generation: u64,
    video: &mut SessionVideo<'_>,
) -> ConfirmDecision
where
    S: SessionTransport,
    F: Future<Output = ()>,
{
    let config = busy.config;
    let (desktop_tx, mut desktop_rx) = watch::channel(0u64);
    let _desktop_hook: Arc<DesktopHook> = Arc::new(move |_| {
        desktop_tx.send_modify(|tick| *tick = tick.wrapping_add(1));
    });
    config.desktop.on_transition(&_desktop_hook);
    let response = async {
        let Some(confirm) = &config.confirm else { return std::future::pending().await };
        if let Some(asked) = prompt.asked {
            asked();
        }
        confirm(ConfirmRequest {
            source: prompt.source,
            command_id: config.redactor.safe(command_id),
            prompt: config.redactor.safe(prompt.handler),
        })
        .await
    };
    tokio::pin!(response);
    let mut challenge = None;
    let mut approved = false;
    busy.drain(Some(video)).await;
    loop {
        if busy.exit.is_some() {
            return ConfirmDecision::Exit;
        }
        if busy.safety_blocked || busy.pending.has_safety_denial() {
            return ConfirmDecision::Cancelled { safety_blocked: true };
        }
        if busy.stream.is_cancelled(command_id)
            || busy.revoked(approved_confirm_ids)
            || remaining_batch_cancels_confirm(remaining_in_batch, busy.stream)
            || busy.pending.has_terminal_session_event()
        {
            return ConfirmDecision::Cancelled { safety_blocked: false };
        }
        let desktop_state = config.desktop.poll();
        if desktop_state.access == DesktopAccess::SwitchedAway || desktop_state.generation != desktop_generation {
            return ConfirmDecision::DesktopPaused;
        }
        if approved {
            return ConfirmDecision::Approved;
        }
        if config.dry_run {
            config.emit(SessionEvent::Log("Confirmation simulated (dry run)".into()));
            return ConfirmDecision::Approved;
        }
        if config.confirm.is_none() {
            if !config.interactive_stdin {
                config.emit(SessionEvent::Log("Confirmation denied (no interactive terminal)".into()));
                return ConfirmDecision::Unavailable { reason: "confirmation denied: non-interactive stdin".into() };
            }
            if !*busy.stdin_open {
                return ConfirmDecision::Unavailable { reason: "confirmation denied: stdin closed".into() };
            }
            challenge.get_or_insert_with(|| {
                if let Some(asked) = prompt.asked {
                    asked();
                }
                let code = new_confirm_challenge();
                let label = match prompt.source {
                    ConfirmSource::Skydive => "confirm",
                    ConfirmSource::Privacy => "privacy",
                };
                let text = config.redactor.safe(prompt.terminal);
                config.prompt(format_args!("[{label} #{code}] \"{text}\" -> reply [y {code} / n]: "));
                let prompted_at = Instant::now();
                #[cfg(test)]
                if let Some(observer) = &config.confirm_observer {
                    let _ = observer.send(code.clone());
                }
                (code, prompted_at)
            });
        }
        let answer = tokio::select! {
            biased;
            _ = &mut busy.shutdown => {
                busy.exit = Some(SessionExit::Local);
                continue;
            }
            _ = wait_for_closed(busy.closed) => {
                busy.exit = Some(SessionExit::Closed);
                continue;
            }
            Ok(()) = desktop_rx.changed() => {
                continue;
            }
            (kind, result) = busy.control_writes.next_completion(), if busy.control_writes.is_active() => {
                busy.finish_control_write(kind, result);
                continue;
            }
            maybe_line = busy.stdin.recv(), if *busy.stdin_open => {
                if let (Some((code, prompted_at)), Some(line)) = (&challenge, &maybe_line)
                    && !matches!(line.text.trim(), "/quit" | "/exit" | "/audio-clear")
                    && !is_privacy_command(&line.text)
                {
                    if line.received_at < *prompted_at {
                        continue;
                    }
                    match parse_confirm_answer(&line.text, code) {
                        Some(true) => ConfirmResponse::Approved,
                        Some(false) => ConfirmResponse::Denied { reason: "confirmation denied by user".into() },
                        None => {
                            config.prompt(format_args!("Reply 'y {code}' (approve), 'n' (deny), or '/quit' to exit: "));
                            continue;
                        }
                    }
                } else {
                    busy.line(maybe_line);
                    if busy.exit.is_none() {
                        pump_ready_media(busy.session, video, busy.audio).await;
                    }
                    continue;
                }
            }
            event = config.next_event(busy.session) => {
                busy.receive(event);
                if busy.exit.is_none() {
                    pump_ready_media(busy.session, video, busy.audio).await;
                }
                continue;
            }
            answer = &mut response, if config.confirm.is_some() => answer,
            media = next_media_item(video, busy.audio), if video.open || busy.audio.has_activity() => {
                handle_media_item(busy.session, video, busy.audio, media).await;
                continue;
            }
        };
        match answer {
            ConfirmResponse::Approved => {
                approved = true;
                busy.drain(Some(video)).await;
            }
            ConfirmResponse::Denied { reason } => {
                return ConfirmDecision::Denied { reason: config.redactor.safe(&reason) };
            }
        }
    }
}

fn emit_disconnect_diagnostic(config: &EventLoopConfig, event: ServerEvent) -> Option<anyhow::Error> {
    let redactor = &config.redactor;
    match event {
        ServerEvent::Error { code, message } => {
            let err = format_server_error(code.as_deref(), message.as_deref(), redactor);
            config.emit(SessionEvent::Error(err.to_string()));
            eprintln!(
                "[error {:?}] {:?}",
                redactor.redact_opt(code.as_deref()).map(|s| sanitize_terminal_text(&s)),
                redactor.redact_opt(message.as_deref()).map(|s| sanitize_terminal_text(&s))
            );
            Some(err)
        }
        ServerEvent::SessionClosed { reason, message } => {
            config.print_line(format_args!("[closed {reason:?}] {:?}", message.as_deref().map(|s| redactor.safe(s))));
            config.emit(SessionEvent::SessionClosed { reason, message });
            None
        }
        _ => None,
    }
}

fn drain_teardown_diagnostics<S: SessionTransport>(
    session: &mut S,
    config: &EventLoopConfig,
    pending_events: &mut PendingEvents,
) -> Option<anyhow::Error> {
    let mut fatal_err: Option<anyhow::Error> = None;
    while let Some(item) = pending_events.pop_front() {
        if let QueuedEvent::Other(ev) = item
            && let Some(err) = emit_disconnect_diagnostic(config, ev)
            && fatal_err.is_none()
        {
            fatal_err = Some(err);
        }
    }
    while let Some(ev) = session.try_next_disconnect_diagnostic() {
        if let Some(err) = emit_disconnect_diagnostic(config, ev)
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
    pending_events: &mut PendingEvents,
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
    let summary = audio.summary.take();
    let privacy_frame_discards = audio.privacy_frame_discards;
    let audio_teardown = tokio::spawn(audio.stop_and_join());
    if let Err(err) = executor.shutdown().await {
        warn!("Failed to release held inputs during session teardown: {err}");
        config.emit(SessionEvent::Error("Could not release all held inputs".into()));
    }
    let transport_stats = if summary.is_some() {
        tokio::time::timeout(AUDIO_STATS_TIMEOUT, session.audio_transport_stats()).await.ok().flatten()
    } else {
        None
    };
    if let Err(err) = session.close().await {
        warn!("Failed to close session during teardown: {err}");
        config.emit(SessionEvent::Error("Could not close the session cleanly".into()));
    }
    let capture_error = match capture {
        Some(worker) => worker.stop_and_join().await.err(),
        None => None,
    };
    let stats = audio_teardown.await.ok().flatten();
    if let Some(mut summary) = summary {
        summary.emit(
            session.audio_send_diagnostics(),
            stats,
            privacy_frame_discards,
            transport_stats,
            CaptureStatus::Open,
        );
    }
    if let Some(stdin_handle) = stdin_handle {
        stdin_handle.stop_and_join().await;
    }
    // Drain disconnect diagnostics AFTER `session.close()` so WebRTC driver-staged errors and
    // session.closed events flushed during close are still surfaced and propagated.
    drain_teardown_diagnostics(session, config, pending_events).or(capture_error)
}

async fn emit_startup_timing<S: SessionTransport>(session: &S, config: &EventLoopConfig) {
    if let Some(startup_timing) = &config.startup_timing {
        log_startup_timing(startup_timing);
        if config.send_telemetry_reports
            && let Some(record) = startup_timing_record(startup_timing)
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

#[derive(Default)]
struct StartupInput {
    quit: bool,
    burst: usize,
    closed: bool,
    clear_requested: bool,
}

impl StartupInput {
    async fn next(
        &mut self,
        stdin: &mut mpsc::Receiver<StdinLine>,
        deferred: &mut VecDeque<StdinLine>,
        config: &EventLoopConfig,
    ) -> bool {
        if self.burst == MAX_PENDING_STDIN {
            self.burst = 0;
            tokio::task::yield_now().await;
        }
        if self.closed {
            std::future::pending::<()>().await;
        }
        match stdin.recv().await {
            None => self.closed = true,
            Some(line) if matches!(line.text.trim(), "/quit" | "/exit") => {
                self.quit = true;
                return false;
            }
            Some(line) if line.text.trim() == "/audio-clear" => self.clear_requested = true,
            Some(line) if is_privacy_command(&line.text) => {
                config.privacy_command(&line.text);
            }
            Some(line) if deferred.len() < MAX_PENDING_STDIN => deferred.push_back(line),
            Some(_) => warn!("Dropping deferred stdin line during session startup"),
        }
        self.burst += 1;
        true
    }

    fn update(
        &mut self,
        session: &impl SessionTransport,
        audio: &SessionAudio,
        control_writes: &mut PendingControlWrites,
    ) {
        if std::mem::take(&mut self.clear_requested) {
            let send = session.clear_audio();
            audio.notify_clear(session.audio_clear_epoch());
            control_writes.push(ControlWriteKind::AudioClear, send);
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn drive_startup_step(
    config: &EventLoopConfig,
    session: &impl SessionTransport,
    audio: &mut SessionAudio,
    control_writes: &mut PendingControlWrites,
    stdin_rx: &mut mpsc::Receiver<StdinLine>,
    deferred: &mut VecDeque<StdinLine>,
    input: &mut StartupInput,
    step: impl Future<Output = Result<()>>,
) -> Result<bool> {
    tokio::pin!(step);
    loop {
        tokio::select! {
            biased;
            (kind, result) = control_writes.next_completion(), if control_writes.is_active() => {
                finish_control_write(session, audio, kind, result);
            }
            proceed = input.next(stdin_rx, deferred, config) => {
                if !proceed {
                    return Ok(false);
                }
                input.update(session, audio, control_writes);
            }
            result = &mut step => {
                result?;
                return Ok(true);
            }
            activity = audio.next_activity(), if audio.has_activity() => {
                audio.handle_activity_with_stats(session, activity).await;
            }
        }
    }
}

/// Runs the session with `executor` following its App Lens alongside, so input held when the
/// lens pauses is released for as long as the session lasts.
#[allow(clippy::too_many_arguments)]
async fn run_managed_session_with_audio<S, E, F>(
    session: &mut S,
    executor: &E,
    overlay: &OverlayState,
    initial_prompt: Option<String>,
    capture: Option<CaptureHandle>,
    audio: SessionAudio,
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
    let follow = async {
        executor.follow_lens().await;
        std::future::pending().await
    };
    tokio::select! {
        result = Box::pin(run_session_loop(
            session,
            executor,
            overlay,
            initial_prompt,
            capture,
            audio,
            stdin_handle,
            frame_rx,
            stdin_rx,
            config,
            shutdown,
        )) => result,
        result = follow => result,
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_session_loop<S, E, F>(
    session: &mut S,
    executor: &E,
    overlay: &OverlayState,
    initial_prompt: Option<String>,
    capture: Option<CaptureHandle>,
    mut audio: SessionAudio,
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
    let mut pending_control_writes = PendingControlWrites::default();
    let mut pending_stdin = VecDeque::new();
    let mut stdin_open = true;
    let mut batch_seq_tracker = BatchSeqTracker::default();
    let mut stream_tracker = CommandStreamTracker::default();
    let _desktop_hook = config.desktop_transition_hook();
    config.desktop.on_transition(&_desktop_hook);
    let _desktop_poller = match spawn_desktop_poller(&config) {
        Ok(poller) => poller,
        Err(err) => {
            if let Some(teardown_err) = teardown_session(
                session,
                executor,
                capture,
                audio,
                stdin_rx,
                stdin_handle,
                &config,
                &mut pending_events,
            )
            .await
            {
                warn!("Session teardown after desktop monitor startup failure: {teardown_err}");
            }
            config.emit(SessionEvent::Ended { ok: false });
            return Err(err);
        }
    };
    let shown = |picture: PictureSize| {
        executor.set_picture_size(picture);
        config.emit(SessionEvent::Picture { width: picture.width, height: picture.height });
    };
    let paused = |paused: Option<Unavailable>| config.privacy_paused(paused);
    let mut video = SessionVideo::new(frame_rx, &shown).with_desktop(&config.desktop);
    if let Some(policy) = &config.privacy {
        video = video.with_privacy(policy.health(), &paused);
    }
    let mut busy = BusySession {
        session,
        config: &config,
        audio: &mut audio,
        batch_seq: &mut batch_seq_tracker,
        stream: &mut stream_tracker,
        pending: &mut pending_events,
        control_writes: &mut pending_control_writes,
        closed: &mut transport_closed,
        stdin: stdin_rx,
        stdin_open: &mut stdin_open,
        deferred: &mut pending_stdin,
        shutdown: shutdown.as_mut(),
        discard_stdin: false,
        exit: None,
        fatal_nack: None,
        safety_blocked: false,
    };
    let mut input = StartupInput::default();
    let mut closed_remotely = false;
    let mut started = async {
        if capture.is_some() {
            loop {
                tokio::select! {
                    biased;
                    _ = &mut busy.shutdown => return Ok(false),
                    _ = wait_for_closed(busy.closed) => {
                        closed_remotely = true;
                        return Ok(false);
                    }
                    (kind, result) = busy.control_writes.next_completion(), if busy.control_writes.is_active() => {
                        busy.finish_control_write(kind, result);
                    }
                    proceed = input.next(busy.stdin, busy.deferred, busy.config) => {
                        if !proceed {
                            return Ok(false);
                        }
                        input.update(busy.session, busy.audio, busy.control_writes);
                    }
                    event = config.next_event(busy.session) => {
                        busy.receive(event);
                        if busy.exit.is_some() {
                            return Ok(false);
                        }
                        pump_ready_audio(busy.session, busy.audio).await;
                    }
                    media = next_media_item(&mut video, busy.audio) => {
                        match media {
                            MediaItem::Video(VideoActivity::Written(result)) => {
                                result.map_err(|_| anyhow!("failed to send the first video frame"))?;
                                break;
                            }
                            MediaItem::Video(VideoActivity::Closed) => return Ok(false),
                            other => handle_media_item(busy.session, &mut video, busy.audio, other).await,
                        }
                    }
                }
            }
        }
        let prepare = async {
            emit_startup_timing(busy.session, &config).await;
            Ok(())
        };
        let startup = async {
            if capture.is_none() && initial_prompt.is_none() {
                prepare.await?;
                return Ok(true);
            }
            drive_startup_step(
                busy.config,
                busy.session,
                busy.audio,
                busy.control_writes,
                busy.stdin,
                busy.deferred,
                &mut input,
                prepare,
            )
            .await
        };
        tokio::select! {
            biased;
            _ = &mut busy.shutdown => Ok(false),
            _ = wait_for_closed(busy.closed) => {
                closed_remotely = true;
                Ok(false)
            }
            result = startup => result,
        }
    }
    .await;
    if matches!(started, Ok(true)) && capture.is_some() {
        if initial_prompt.is_some() {
            busy.drain(Some(&mut video)).await;
        }
        if std::mem::take(&mut busy.safety_blocked) {
            busy.pending.suppress_queued_commands();
        }
    }
    if matches!(started, Ok(true))
        && busy.exit.is_none()
        && let Some(prompt) = initial_prompt
    {
        let submit = async {
            if config.observe.is_none() {
                config.print_line(format_args!("> {}", config.redactor.redact(&prompt)));
            }
            busy.session.send_text(prompt).await?;
            config.emit(SessionEvent::Log("Prompt sent".into()));
            Ok(())
        };
        started = tokio::select! {
            biased;
            _ = &mut busy.shutdown => Ok(false),
            _ = wait_for_closed(busy.closed) => {
                closed_remotely = true;
                Ok(false)
            }
            result = drive_startup_step(
                busy.config,
                busy.session,
                busy.audio,
                busy.control_writes,
                busy.stdin,
                busy.deferred,
                &mut input,
                submit,
            ) => result,
        };
    }
    *busy.stdin_open &= !input.closed;
    if input.quit {
        config.end.record(ShutdownReason::ExplicitQuit);
    }
    let connected = matches!(started, Ok(true)) && busy.exit.is_none();
    if connected {
        config.emit(SessionEvent::Connected);
    }
    while connected && busy.exit.is_none() {
        if capture.as_ref().is_some_and(|worker| worker.finished.has_changed().is_err()) {
            break;
        }
        if *busy.closed.borrow() {
            closed_remotely = true;
            config.print_line(format_args!("Session transport closed."));
            break;
        }
        if std::mem::take(&mut busy.safety_blocked) {
            busy.pending.suppress_queued_commands();
            busy.release(&mut video, executor).await;
            if busy.exit.is_some() {
                break;
            }
        }
        if let Some(line) = busy.deferred.pop_front() {
            if handle_stdin_line_driving(&mut busy, &mut video, executor, overlay, line).await {
                busy.exit = Some(SessionExit::Local);
                break;
            }
            if busy.exit.is_none() {
                pump_ready_media(busy.session, &mut video, busy.audio).await;
            }
            continue;
        }

        let queued = if let Some(ev) = busy.pending.pop_front() {
            pump_ready_media(busy.session, &mut video, busy.audio).await;
            ev
        } else {
            tokio::select! {
                biased;
                _ = &mut busy.shutdown => {
                    busy.exit = Some(SessionExit::Local);
                    break;
                }
                _ = wait_for_closed(busy.closed) => {
                    closed_remotely = true;
                    config.print_line(format_args!("Session transport closed."));
                    break;
                }
                (kind, result) = busy.control_writes.next_completion(), if busy.control_writes.is_active() => {
                    busy.finish_control_write(kind, result);
                    continue;
                }
                maybe_line = busy.stdin.recv(), if *busy.stdin_open => {
                    match maybe_line {
                        Some(line) => busy.deferred.push_back(line),
                        None => {
                            *busy.stdin_open = false;
                        }
                    }
                    continue;
                }
                ev = config.next_event(busy.session) => {
                    let Some(event) = ev else {
                        closed_remotely = true;
                        config.print_line(format_args!("Session stream closed."));
                        break;
                    };
                    match event {
                        ServerEvent::ComputerCommands { batch_seq, updates } => {
                            match ingest_command_batch(
                                &config,
                                busy.batch_seq,
                                busy.stream,
                                busy.pending,
                                batch_seq,
                                updates,
                            ) {
                                IngestedBatch::Rejected(reason) => {
                                    busy.queue_nack(batch_seq, reason);
                                    pump_ready_media(busy.session, &mut video, busy.audio).await;
                                    continue;
                                }
                                IngestedBatch::StreamingOnly => {
                                    pump_ready_media(busy.session, &mut video, busy.audio).await;
                                    continue;
                                }
                                IngestedBatch::CapacityExceeded => {
                                    busy.fatal_nack =
                                        Some((batch_seq, "cancellation tracker capacity exceeded".into()));
                                    busy.exit = Some(SessionExit::Fatal(anyhow!("cancellation tracker capacity exceeded")));
                                    break;
                                }
                                IngestedBatch::Ready(batch) => QueuedEvent::ReadyBatch(batch),
                            }
                        }
                        other => QueuedEvent::Other(other),
                    }
                }
                media = next_media_item(&mut video, busy.audio), if video.open || busy.audio.has_activity() => {
                    handle_media_item(busy.session, &mut video, busy.audio, media).await;
                    continue;
                }
            }
        };

        match queued {
            QueuedEvent::ReadyBatch(mut batch) => {
                let batch_seq = batch.batch_seq;
                let received_at = batch.received_at;
                let received_ntp_ms = batch.received_ntp_ms;
                let mut results = Vec::new();
                let mut timing_records = Vec::new();
                let mut confirm_aborted = batch.suppressed;
                let mut has_approved_confirm = false;
                let mut approved_confirm_ids = Vec::new();
                let mut batch_failed = false;
                let mut force_nack = false;
                let mut terminal_executed = false;
                let mut task_finish_seq = None;
                let mut handled = 0;

                for (idx, item) in batch.updates.iter().enumerate() {
                    let u = &item.update;
                    let Some(cmd) = u.command.as_ref() else { continue };
                    busy.discard_stdin = cmd.kind == CommandKind::Confirm
                        && (config.interactive_stdin || config.confirm.is_some())
                        && !config.dry_run;
                    busy.drain(Some(&mut video)).await;
                    if busy.exit.is_some() {
                        break;
                    }
                    if idx > 0 {
                        pump_ready_media(busy.session, &mut video, busy.audio).await;
                    }
                    if busy.safety_blocked || (has_approved_confirm && busy.revoked(&approved_confirm_ids)) {
                        busy.release(&mut video, executor).await;
                        busy.pending.suppress_queued_commands();
                        batch_failed |= std::mem::take(&mut busy.safety_blocked);
                        confirm_aborted |= has_approved_confirm && busy.revoked(&approved_confirm_ids);
                        has_approved_confirm = false;
                        if busy.exit.is_some() {
                            break;
                        }
                    }
                    handled = idx + 1;
                    let cancelled_confirm =
                        item.cancelled_confirm || (cmd.kind == CommandKind::Confirm && busy.stream.is_cancelled(&u.id));
                    let capture_ntp_ms = if cancelled_confirm {
                        u.input_video_capture_ntp_ms
                    } else if let Some(capture) =
                        busy.stream.take_ready_capture_ntp_ms(&u.id, u.input_video_capture_ntp_ms)
                    {
                        capture
                    } else {
                        config.cancelled(busy.stream.next_command_seq(), u);
                        continue;
                    };

                    let command_seq = busy.stream.next_command_seq();
                    if !cancelled_confirm
                        && !bypasses_batch_suppression(&cmd.kind)
                        && (batch_failed || confirm_aborted || task_finish_seq.is_some())
                    {
                        let reason = if task_finish_seq.is_some() {
                            "skipped after task finish"
                        } else if batch_failed {
                            "skipped after earlier command failure"
                        } else {
                            "skipped after failed confirmation"
                        };
                        let skipped = CommandExecutionResult {
                            command_id: u.id.clone(),
                            ok: false,
                            error: Some(reason.into()),
                            output: None,
                            timing: None,
                        };
                        config.command_result(command_seq, &cmd.kind, &skipped);
                        if batch_failed || task_finish_seq.is_some() {
                            results.push(skipped);
                        }
                        continue;
                    }
                    config.action(command_seq, cmd);
                    let start_at = Instant::now();
                    let desktop_state = config.desktop.poll();
                    let desktop_paused = desktop_state.access == DesktopAccess::SwitchedAway
                        || batch.received_while_paused
                        || desktop_state.generation != batch.desktop_generation;
                    let mut res = if !bypasses_batch_suppression(&cmd.kind)
                        && cmd.kind != CommandKind::TaskFinish
                        && desktop_paused
                    {
                        batch_failed = true;
                        CommandExecutionResult {
                            command_id: u.id.clone(),
                            ok: false,
                            error: Some(PlatformError::DesktopPaused.to_string()),
                            output: None,
                            timing: None,
                        }
                    } else if !bypasses_batch_suppression(&cmd.kind)
                        && cmd.kind != CommandKind::TaskFinish
                        && config.curtain_lowered_since(received_at)
                    {
                        batch_failed = true;
                        let refused = refused_result(&u.id, BlockReason::CurtainActive);
                        if let Some(code) = refused.error.as_deref().and_then(privacy_block_code) {
                            let action = PrivacyAction::Refused(code.to_owned());
                            config.privacy_audit(command_seq, &cmd.kind, action, BlockDetail::default());
                        }
                        refused
                    } else if matches!(cmd.kind, CommandKind::Stop | CommandKind::Hangup) {
                        busy.audio.signal_stop();
                        terminal_executed = true;
                        executor.execute_cancellable(&u.id, cmd, None).await
                    } else if cmd.kind == CommandKind::Confirm {
                        let decision = if cancelled_confirm {
                            if !busy.release(&mut video, executor).await && busy.safety_blocked && busy.exit.is_none() {
                                busy.release(&mut video, executor).await;
                            }
                            ConfirmDecision::Cancelled { safety_blocked: busy.safety_blocked }
                        } else if !confirm_result_fits_wire_limit(&u.id) {
                            force_nack = true;
                            ConfirmDecision::Unavailable {
                                reason: "confirmation denied: command id exceeds wire limit".into(),
                            }
                        } else if !config.dry_run && !busy.release(&mut video, executor).await {
                            batch_failed = true;
                            ConfirmDecision::Denied {
                                reason: "confirmation denied: failed to release held inputs".into(),
                            }
                        } else {
                            let text = confirm_prompt_text(cmd);
                            let prompt = ConfirmPrompt {
                                source: ConfirmSource::Skydive,
                                handler: text,
                                terminal: text,
                                asked: None,
                            };
                            wait_for_confirmation(
                                &mut busy,
                                &u.id,
                                &approved_confirm_ids,
                                &prompt,
                                &batch.updates[idx + 1..],
                                batch.desktop_generation,
                                &mut video,
                            )
                            .await
                        };

                        let (error, output) = match decision {
                            ConfirmDecision::Approved => {
                                has_approved_confirm = true;
                                if !u.id.is_empty() {
                                    approved_confirm_ids.push(u.id.clone());
                                }
                                (None, CONFIRM_CONTINUED_OUTPUT)
                            }
                            ConfirmDecision::Denied { reason } | ConfirmDecision::Unavailable { reason } => {
                                busy.cleanup(&mut video, executor.cancel_owned_input()).await;
                                busy.release(&mut video, executor).await;
                                (Some(reason), "denied")
                            }
                            ConfirmDecision::Cancelled { safety_blocked } => {
                                if !cancelled_confirm {
                                    busy.cleanup(&mut video, executor.cancel_owned_input()).await;
                                    busy.release(&mut video, executor).await;
                                }
                                let reason = if safety_blocked || busy.safety_blocked {
                                    "confirmation cancelled by safety outcome"
                                } else {
                                    "confirmation cancelled"
                                };
                                (Some(reason.into()), "confirmation_cancelled")
                            }
                            ConfirmDecision::DesktopPaused => {
                                batch_failed = true;
                                (Some(PlatformError::DesktopPaused.to_string()), "desktop_paused")
                            }
                            ConfirmDecision::Exit => {
                                config.cancelled(command_seq, u);
                                break;
                            }
                        };
                        if error.is_some() {
                            confirm_aborted = true;
                            has_approved_confirm = false;
                            busy.pending.suppress_queued_commands();
                            batch_failed |= std::mem::take(&mut busy.safety_blocked);
                            if busy.exit.is_some() {
                                config.cancelled(command_seq, u);
                                break;
                            }
                        }
                        CommandExecutionResult {
                            command_id: u.id.clone(),
                            ok: error.is_none(),
                            error,
                            output: Some(output.into()),
                            timing: None,
                        }
                    } else {
                        let approved = has_approved_confirm.then_some(approved_confirm_ids.as_slice());
                        let mut approvals = Vec::new();
                        let mut asked = None;
                        let (result, interrupted) = loop {
                            if !bypasses_batch_suppression(&cmd.kind) && cmd.kind != CommandKind::TaskFinish {
                                let desktop_state = config.desktop.poll();
                                if desktop_state.access == DesktopAccess::SwitchedAway
                                    || batch.received_while_paused
                                    || desktop_state.generation != batch.desktop_generation
                                {
                                    break (
                                        Some(CommandExecutionResult {
                                            command_id: u.id.clone(),
                                            ok: false,
                                            error: Some(PlatformError::DesktopPaused.to_string()),
                                            output: None,
                                            timing: None,
                                        }),
                                        false,
                                    );
                                }
                            }
                            let (outcome, interrupted) =
                                busy.execute(&mut video, executor, &u.id, cmd, approved, &approvals).await;
                            let request = match outcome {
                                Some(InputOutcome::Confirm(request)) => request,
                                Some(InputOutcome::Done(result)) => break (Some(result), interrupted),
                                None => break (None, interrupted),
                            };
                            let title = request.title().map(str::to_owned);
                            asked = Some(BlockDetail {
                                label: Some(request.gate().name().to_owned()),
                                title: title.clone(),
                            });
                            if approvals.len() == MAX_LOCAL_CONFIRMATIONS
                                || (!config.dry_run && !busy.release(&mut video, executor).await)
                            {
                                break (Some(refused_result(&u.id, BlockReason::ConfirmationUnavailable)), false);
                            }
                            let asks = (config.interactive_stdin || config.confirm.is_some()) && !config.dry_run;
                            let gate = request.gate();
                            let audit = || {
                                let detail = BlockDetail { label: None, title: title.clone() };
                                config.privacy_audit(command_seq, &cmd.kind, PrivacyAction::Asked(gate), detail);
                            };
                            let (handler, terminal) = local_confirm_prompts(&request);
                            let prompt = ConfirmPrompt {
                                source: ConfirmSource::Privacy,
                                handler: &handler,
                                terminal: &terminal,
                                asked: Some(&audit),
                            };
                            let discard = std::mem::replace(&mut busy.discard_stdin, asks);
                            let decision = wait_for_confirmation(
                                &mut busy,
                                &u.id,
                                &approved_confirm_ids,
                                &prompt,
                                &batch.updates[idx + 1..],
                                batch.desktop_generation,
                                &mut video,
                            )
                            .await;
                            busy.discard_stdin = discard;
                            match decision {
                                ConfirmDecision::Approved => approvals.push(request.approve()),
                                ConfirmDecision::Denied { .. } => {
                                    break (Some(refused_result(&u.id, BlockReason::ConfirmationDenied)), false);
                                }
                                ConfirmDecision::Unavailable { .. } => {
                                    break (Some(refused_result(&u.id, BlockReason::ConfirmationUnavailable)), false);
                                }
                                ConfirmDecision::Cancelled { safety_blocked } => {
                                    break (Some(cancelled_result(&u.id, safety_blocked || busy.safety_blocked)), true);
                                }
                                ConfirmDecision::DesktopPaused => {
                                    break (
                                        Some(CommandExecutionResult {
                                            command_id: u.id.clone(),
                                            ok: false,
                                            error: Some(PlatformError::DesktopPaused.to_string()),
                                            output: None,
                                            timing: None,
                                        }),
                                        false,
                                    );
                                }
                                ConfirmDecision::Exit => break (None, true),
                            }
                        };
                        let Some(result) = result else {
                            config.cancelled(command_seq, u);
                            break;
                        };
                        if let Some(code) = result.error.as_deref().and_then(privacy_block_code) {
                            let seen = Some(executor.block_detail()).filter(|seen| *seen != BlockDetail::default());
                            let detail = seen.or(asked).unwrap_or_default();
                            config.privacy_audit(
                                command_seq,
                                &cmd.kind,
                                PrivacyAction::Refused(code.to_owned()),
                                detail,
                            );
                        }
                        batch_failed |= interrupted || !result.ok;
                        let safety_blocked = std::mem::take(&mut busy.safety_blocked);
                        if safety_blocked || (has_approved_confirm && busy.revoked(&approved_confirm_ids)) {
                            busy.pending.suppress_queued_commands();
                            confirm_aborted = true;
                            has_approved_confirm = false;
                            batch_failed |= safety_blocked;
                        }
                        result
                    };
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
                    config.command(command_seq, &cmd.kind, &res);
                    if cmd.kind == CommandKind::TaskFinish && res.ok {
                        task_finish_seq = Some(command_seq);
                    }
                    results.push(res);
                    if busy.exit.is_some() || terminal_executed {
                        break;
                    }
                }

                busy.discard_stdin = false;
                if matches!(busy.exit, Some(SessionExit::Local)) {
                    busy.drain(None).await;
                }
                if matches!(busy.exit, Some(SessionExit::Local)) && batch.first_terminal_index(busy.stream).is_some() {
                    batch.updates.drain(..handled);
                    busy.exit = Some(SessionExit::Terminal(batch));
                } else {
                    config.cancel_remaining(busy.stream, &batch.updates[handled..]);
                }
                let batch_results = if force_nack { BatchResults::Oversized } else { BatchResults::Send(results) };
                let should_exit = busy.exit.is_some() || terminal_executed;
                if should_exit {
                    video.pending_write = None;
                    if !terminal_executed {
                        timing_records.clear();
                    }
                    send_batch_reports(
                        busy.session,
                        batch_seq,
                        batch_results,
                        timing_records,
                        true,
                        task_finish_seq,
                        &config,
                    )
                    .await;
                } else {
                    send_batch_reports_driving(
                        &mut busy,
                        &mut video,
                        executor,
                        batch_seq,
                        batch_results,
                        timing_records,
                        task_finish_seq,
                    )
                    .await;
                    if busy.exit.is_none() {
                        pump_ready_media(busy.session, &mut video, busy.audio).await;
                    }
                }
                if terminal_executed {
                    closed_remotely = true;
                    break;
                }
            }
            QueuedEvent::Other(ServerEvent::ComputerLabelUpdated { title, .. }) => {
                if let Some(t) = title {
                    let safe = sanitize_terminal_text(&config.redactor.redact(&t));
                    config.print_line(format_args!("[status] {safe}"));
                    overlay.set_status_label(Some(safe));
                }
                pump_ready_media(busy.session, &mut video, busy.audio).await;
            }
            QueuedEvent::Other(ServerEvent::ComputerSafetyFinished { outcome, explanation, .. }) => {
                config.print_line(format_args!(
                    "[safety] {:?}: {:?}",
                    outcome,
                    config.redactor.redact_opt(explanation.as_deref())
                ));
                if outcome != SafetyOutcome::Allowed {
                    busy.release(&mut video, executor).await;
                    busy.safety_blocked = false;
                    busy.pending.suppress_queued_commands();
                }
                if busy.exit.is_none() {
                    pump_ready_media(busy.session, &mut video, busy.audio).await;
                }
            }
            QueuedEvent::Other(
                ev @ (ServerEvent::Error { .. } | ServerEvent::SessionClosed { .. } | ServerEvent::AudioClear {}),
            ) => {
                busy.receive(Some(ev));
                if busy.exit.is_none() {
                    pump_ready_media(busy.session, &mut video, busy.audio).await;
                }
            }
            QueuedEvent::Other(other) => {
                debug!(event = server_event_kind(&other), "Received unhandled server event");
                pump_ready_media(busy.session, &mut video, busy.audio).await;
            }
        }
    }

    if matches!(busy.exit, Some(SessionExit::Local)) {
        busy.drain(None).await;
    }
    busy.control_writes.clear();
    if let Some((batch_seq, reason)) = busy.fatal_nack.take()
        && !*busy.closed.borrow()
    {
        let _ = tokio::time::timeout(EXIT_REPORT_TIMEOUT, busy.session.send_nack(batch_seq, reason)).await;
    }
    drop(video);
    drop(_desktop_poller);
    closed_remotely |= matches!(busy.exit, Some(SessionExit::Closed | SessionExit::Terminal(_)));
    let cancelled = matches!(busy.exit, Some(SessionExit::Local));
    let exit_result = match busy.exit {
        Some(SessionExit::Terminal(batch)) => {
            acknowledge_terminal_batch(session, executor, &mut stream_tracker, &config, batch).await;
            Ok(())
        }
        Some(SessionExit::Fatal(err)) => Err(err),
        _ => started.map(|_| ()),
    };
    for (event, _) in &pending_events.queue {
        if let QueuedEvent::ReadyBatch(batch) = event {
            config.cancel_remaining(&mut stream_tracker, &batch.updates);
        }
    }
    let teardown_err =
        teardown_session(session, executor, capture, audio, stdin_rx, stdin_handle, &config, &mut pending_events).await;
    let result = exit_result.and(teardown_err.map_or(Ok(()), Err));
    if closed_remotely && result.is_ok() {
        config.end.record(ShutdownReason::RemoteClose);
    }
    config.emit(SessionEvent::Ended { ok: connected && result.is_ok() && !cancelled });
    result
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

/// The display a launched session captures, with the input backend a live session forces.
pub(crate) fn launch_display(dry_run: bool, no_video: bool) -> Result<(Option<InputBackendKind>, DisplayInfo)> {
    let force_backend = (!dry_run).then(|| detect_input_backend(detect_display_server()));
    Ok((force_backend, session_display(force_backend, no_video, list_displays_detailed())?))
}

fn session_display(
    backend: Option<InputBackendKind>,
    no_video: bool,
    discovery: Result<DisplayDiscovery, PlatformError>,
) -> Result<DisplayInfo> {
    if let Some(backend) = backend {
        return Ok(discovery?.primary_for_input_backend(backend)?);
    }
    let primary = discovery.and_then(|layout| layout.primary_display());
    if no_video {
        return Ok(primary.unwrap_or(DisplayInfo {
            id: 0,
            name: "Primary".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: true,
        }));
    }
    primary.context("video requires a real display, use --no-video for a headless dry run")
}

pub async fn run_session(opts: RunOptions) -> Result<()> {
    let interrupts = Interrupts::watch();
    run_with_hooks(opts, resolve_credentials(), None, async move {
        match tokio::signal::ctrl_c().await {
            Ok(()) => ShutdownReason::LocalInterrupt(interrupts.source()),
            Err(_) => ShutdownReason::Failure,
        }
    })
    .await
}

pub async fn run_with_hooks(
    opts: RunOptions,
    credentials: impl Future<Output = Result<Credentials, AuthError>>,
    hooks: Option<SessionHooks>,
    shutdown: impl Future<Output = ShutdownReason>,
) -> Result<()> {
    let end = SessionEnd::default();
    // Box both startup and run_session_loop so MCP commands fit on the Windows main thread stack.
    let result = Box::pin(start_session(opts, credentials, hooks, end.watch(shutdown), &end)).await;
    end.finish(&result);
    result
}

async fn start_session(
    opts: RunOptions,
    credentials: impl Future<Output = Result<Credentials, AuthError>>,
    hooks: Option<SessionHooks>,
    shutdown: impl Future<Output = ()>,
    end: &SessionEnd,
) -> Result<()> {
    tokio::pin!(shutdown);
    let creds = tokio::select! {
        biased;
        _ = &mut shutdown => return Ok(()),
        result = credentials => result.map_err(|err| {
            if hooks.is_some() {
                anyhow!("Could not load session credentials. Check `opendyv auth status`.")
            } else {
                anyhow!("{}", sanitize_diagnostic_text(&err.to_string()))
            }
        })?,
    };
    run_authenticated(opts, &creds, hooks, shutdown, end)
        .await
        .map_err(|err| anyhow!("{}", sanitize_terminal_text(&creds.redact(&format!("{err:#}")))))
}

async fn run_authenticated(
    mut opts: RunOptions,
    creds: &Credentials,
    hooks: Option<SessionHooks>,
    mut shutdown: Pin<&mut impl Future<Output = ()>>,
    end: &SessionEnd,
) -> Result<()> {
    info!(auth_source = ?creds.source, has_account_id = creds.account_id.is_some(), "Authenticated ({creds})");

    let context = match opts.context_file.take() {
        Some(path) => tokio::select! {
            biased;
            _ = &mut shutdown => return Ok(()),
            text = read_context_file(path) => Some(text?),
        },
        None => None,
    };

    let target = tokio::select! {
        biased;
        _ = &mut shutdown => return Ok(()),
        result = resolve_session_target(creds, opts.signaling_url.take(), opts.backend_url.as_deref(), opts.no_discovery, opts.model.take()) => result?,
    };

    let destination = opts.save_as_procedure.take();
    let mut recording = None;
    if let Some(ghost) = opts.ghost.take() {
        ensure!(
            !ghost.cow_home || (hooks.is_none() && ghost.attached.is_none()),
            "--ghost-cow-home requires opendyv run"
        );
        if ghost.attached.is_some() {
            ensure!(ghost.launch.is_empty(), "an attached ghost desktop launches its own applications");
            let ghost = Some((None, ghost));
            run_on_desktop(opts, creds, target, context, hooks, shutdown, ghost, &mut recording, end).await?;
        } else {
            let cow_home = ghost.cow_home;
            let mut desktop = SessionGhost::start(ghost.size, opts.dry_run, cow_home).await?;
            let ghost = Some((Some(&mut desktop), ghost));
            let result =
                run_on_desktop(opts, creds, target, context, hooks, shutdown.as_mut(), ghost, &mut recording, end)
                    .await;
            if cow_home && result.is_ok() && end.recorded() == Some(ShutdownReason::RemoteClose) {
                ghost_home::review(desktop, creds, shutdown).await?;
            } else {
                finish_ghost(result, desktop.stop().await)?;
            }
        }
    } else {
        run_on_desktop(opts, creds, target, context, hooks, shutdown, None, &mut recording, end).await?;
    }
    if let Some(trace) = recording {
        let draft = trace.draft()?;
        let path = match destination {
            Some(path) => path,
            None => {
                let name = read_reply("Save as procedure (new path, Enter to skip): ").await?;
                if name.is_empty() {
                    return Ok(());
                }
                name.into()
            }
        };
        draft.save(&path)?;
        println!("Procedure draft saved. Example session UUID {}", trace.session_id());
    }
    Ok(())
}

fn report_screen_overlay(state: ScreenOverlay, video: bool, preview: bool, observe: Option<&Observer>) {
    let line = state.line(video, preview);
    match state {
        ScreenOverlay::Unavailable(_) | ScreenOverlay::Lost(_) => warn!("{line}"),
        ScreenOverlay::Off | ScreenOverlay::Ghost | ScreenOverlay::Active(_) => info!("{line}"),
    }
    if let Some(observe) = observe {
        observe(SessionEvent::ScreenOverlay { state, line });
    }
}

/// Opens the desktop overlay window when this session draws on the user's own screen, and reports
/// its state once. An open window that closes on its own reports once more, never before `Active`.
/// The window holds `report` weakly, so a window thread stuck past the session keeps no observer
/// alive, and a loss reaches the log only while the caller still holds `report`.
pub(crate) fn injects_nothing(dry_run: bool, lens: Option<&LensChoice>) -> bool {
    dry_run || lens.is_some_and(LensChoice::is_portal)
}

fn desktop_overlay_wanted(wanted: bool, lens: Option<&SessionLens>) -> bool {
    wanted && !matches!(lens, Some(SessionLens::Portal))
}

fn screen_overlay<W>(
    on_desktop: bool,
    wanted: bool,
    report: &OverlayReport,
    start: impl FnOnce(OverlayLost) -> Result<(W, &'static str), &'static str>,
) -> Option<W> {
    if !on_desktop {
        report(ScreenOverlay::Ghost);
        return None;
    }
    if !wanted {
        report(ScreenOverlay::Off);
        return None;
    }
    let active = Arc::new(Mutex::new(false));
    let mut reported = active.lock().unwrap_or_else(|e| e.into_inner());
    let lost = {
        let (active, report) = (Arc::clone(&active), Arc::downgrade(report));
        Box::new(move |reason| {
            if *active.lock().unwrap_or_else(|e| e.into_inner())
                && let Some(report) = report.upgrade()
            {
                report(ScreenOverlay::Lost(reason));
            }
        })
    };
    match start(lost) {
        Ok((window, backend)) => {
            report(ScreenOverlay::Active(backend));
            *reported = true;
            Some(window)
        }
        Err(reason) => {
            report(ScreenOverlay::Unavailable(reason));
            None
        }
    }
}

pub(crate) struct SessionGhost(Option<GhostDesktop>);

impl SessionGhost {
    async fn run_if_active<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> Result<T> {
        let (reply, response) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            if !reply.is_closed() {
                let _ = reply.send(work());
            }
        });
        response.await.context("ghost worker stopped")
    }

    pub(crate) async fn start((width, height): (u32, u32), dry_run: bool, cow_home: bool) -> Result<Self> {
        let start = if cow_home { GhostDesktop::start_cow_home } else { GhostDesktop::start };
        let ghost =
            Self::run_if_active(move || start(width, height, dry_run).map(|desktop| Self(Some(desktop)))).await??;
        Ok(ghost)
    }

    async fn review_home(mut self) -> Result<opendyv_platform::GhostHomeReview> {
        let desktop = self.0.take().expect("ghost ready");
        Self::run_if_active(move || desktop.review_home()).await?.context("Failed to review ghost home changes")
    }

    pub(crate) fn target(&self) -> &GhostTarget {
        self.0.as_ref().expect("ghost ready").target()
    }

    pub(crate) async fn launch(&mut self, argv: Box<[String]>) -> Result<()> {
        let mut desktop = self.0.take().expect("ghost ready");
        let (ghost, result) = Self::run_if_active(move || {
            let result = desktop.launch(&argv);
            (Self(Some(desktop)), result)
        })
        .await?;
        *self = ghost;
        Ok(result?)
    }

    pub(crate) async fn stop(mut self) -> Result<(), PlatformError> {
        let Some(desktop) = self.0.take() else { return Ok(()) };
        tokio::task::spawn_blocking(move || desktop.stop())
            .await
            .map_err(|err| PlatformError::Ghost(err.to_string()))?
    }
}

impl Drop for SessionGhost {
    fn drop(&mut self) {
        if let Some(desktop) = self.0.take()
            && let Ok(runtime) = tokio::runtime::Handle::try_current()
        {
            runtime.spawn_blocking(move || drop(desktop));
        }
    }
}

fn finish_ghost(session: Result<()>, cleanup: Result<(), PlatformError>) -> Result<()> {
    match (session, cleanup) {
        (result, Ok(())) => result,
        (Ok(()), Err(err)) => bail!("Failed to stop ghost desktop: {err}"),
        (Err(session), Err(err)) => bail!("{session}. Failed to stop ghost desktop: {err}"),
    }
}

/// Reads `--context-file` on a thread of its own, so a read that stalls holds up neither the
/// caller nor the runtime's shutdown. Only a regular file is read: opening a FIFO with no writer
/// would never return.
async fn read_context_file(path: std::path::PathBuf) -> Result<String> {
    let (done, read) = tokio::sync::oneshot::channel();
    let name = path.display().to_string();
    std::thread::Builder::new().name("opendyv-context-file".into()).spawn(move || {
        let text = match std::fs::metadata(&path) {
            Ok(file) if !file.is_file() => Err(std::io::Error::other("not a regular file")),
            Ok(_) => std::fs::read_to_string(&path),
            Err(err) => Err(err),
        };
        let _ = done.send(text);
    })?;
    read.await?.with_context(|| format!("cannot read --context-file {name}"))
}

#[allow(clippy::too_many_arguments)]
async fn run_on_desktop(
    opts: RunOptions,
    creds: &Credentials,
    target: ResolvedTarget,
    context: Option<String>,
    hooks: Option<SessionHooks>,
    mut shutdown: Pin<&mut impl Future<Output = ()>>,
    ghost: Option<(Option<&mut SessionGhost>, GhostOptions)>,
    recording: &mut Option<crate::procedure::SessionTrace>,
    end: &SessionEnd,
) -> Result<()> {
    let on_desktop = ghost.is_none();
    let mut bind_privacy = opts.privacy.clone();
    if bind_privacy.preferences.is_none() {
        let prefs = bind_privacy.load_preferences().map_err(|_| anyhow!(UNUSABLE_PREFERENCES))?;
        bind_privacy.preferences = Some(prefs);
    }
    let startup_policy = SessionPrivacy::policy_handle(&bind_privacy)?;
    let effective_lens = resolve_lens_choice(
        bind_privacy.lens.as_ref(),
        bind_privacy.session_lens.as_ref(),
        startup_policy.load().policy(),
    );
    drop(startup_policy);
    if let Some(resolved) = &effective_lens {
        check_lens_session(&resolved.choice, opts.no_video, on_desktop)?;
    }
    let (mut config, preview, launcher, control) = match ghost {
        Some((desktop, ghost)) => {
            let target = match &desktop {
                Some(desktop) => desktop.target().clone(),
                None => ghost.attached.context("missing attached ghost desktop")?,
            };
            let control = ghost.control.filter(|_| opts.launcher && !opts.no_video && !opts.dry_run);
            (
                target.executor_config(opts.dry_run),
                ghost.preview,
                desktop.map(|desktop| (desktop, ghost.launch)),
                control.map(|control| (control, target)),
            )
        }
        None => {
            let dry_run = injects_nothing(opts.dry_run, effective_lens.as_ref().map(|resolved| &resolved.choice));
            let (force_backend, display) = launch_display(dry_run, opts.no_video)?;
            let config = ExecutorConfig { dry_run, display, ghost: None, force_backend, privacy: None };
            (config, GhostPreview::default(), None, None)
        }
    };
    let fps = opts.fps.max(1);
    let tracker =
        if on_desktop {
            opts.privacy.tracker()
        } else {
            #[cfg(target_os = "linux")]
            {
                config.ghost.as_ref().ok_or_else(|| GHOST_WINDOWS.to_owned()).and_then(|target| {
                    target.window_tracker().map(|tracker| Box::new(tracker) as Box<dyn WindowTracker>)
                })
            }
            #[cfg(not(target_os = "linux"))]
            {
                Err(GHOST_WINDOWS.into())
            }
        };
    #[cfg(target_os = "linux")]
    let ghost_dbus = config.ghost.as_ref().and_then(GhostTarget::dbus_address);
    #[cfg(not(target_os = "linux"))]
    let ghost_dbus = None;
    let deferred_lens = if !on_desktop && launcher.as_ref().is_some_and(|(_, launch)| !launch.is_empty()) {
        effective_lens.clone()
    } else {
        None
    };
    let meta = SessionBindMeta {
        max_width: opts.max_width,
        video_enabled: !opts.no_video,
        is_ghost: !on_desktop,
        ghost_dbus,
        cli_lens_locked: opts.privacy.lens.is_some(),
        resolve_lens: deferred_lens.is_none(),
        defer_lens: deferred_lens.is_some(),
        defer_launcher_policy: true,
        refuse_saved_lens: None,
    };
    let mut privacy = tokio::select! {
        biased;
        _ = &mut shutdown => return Ok(()),
        privacy = SessionPrivacy::bind_with_meta(&bind_privacy, tracker, &config.display, fps, meta) => privacy?,
    };
    config.privacy = Some(privacy.input(fps));
    if let Some((desktop, launch)) = launcher {
        for (i, argv) in launch.into_iter().enumerate() {
            tokio::select! {
                biased;
                _ = &mut shutdown => return Ok(()),
                _ = tokio::task::yield_now() => {}
            }
            desktop.launch(argv).await.map_err(|err| anyhow!("--launch #{} failed: {err}", i + 1))?;
        }
    }
    if let Some(resolved) = &deferred_lens
        && !privacy.resolve_launched_lens(&resolved.choice, resolved.source, &mut shutdown).await?
    {
        return Ok(());
    }
    let primary = &config.display;
    let overlay = hooks.as_ref().map(|hooks| hooks.overlay.clone()).unwrap_or_default();
    let executor = DesktopCommandExecutor::new(config.clone(), Arc::clone(&overlay))?;
    let lens = match privacy.lens() {
        Some(lens) => Some((
            lens.clone(),
            privacy.lens_source(),
            executor.lens().context("an App Lens needs the session's privacy gate")?,
        )),
        None => None,
    };
    let lens_slot = lens.as_ref().map(|(_, _, slot)| Arc::clone(slot)).or_else(|| executor.lens());
    let report: OverlayReport = {
        let observe = hooks.as_ref().map(|hooks| Arc::clone(&hooks.observe));
        let (video, preview) = (!opts.no_video, opts.launcher);
        Arc::new(move |state| report_screen_overlay(state, video, preview, observe.as_ref()))
    };
    let wanted = desktop_overlay_wanted(opts.desktop_overlay, privacy.lens());
    let desktop_overlay = screen_overlay(on_desktop, wanted, &report, |lost| {
        let window = DesktopOverlay::start(primary, Arc::clone(&overlay), lost)?;
        let backend = window.backend();
        Ok((window, backend))
    });
    privacy.provider.set_desktop_overlay(desktop_overlay.as_ref().map(DesktopOverlay::link));
    let _update_notice = (desktop_overlay.is_some() && !opts.launcher)
        .then(|| crate::update::UpdateNotice::follow(Arc::clone(&overlay)));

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
        context,
        reasoning_effort: opts.reasoning_effort,
        enable_audio: !opts.no_audio,
        enable_ink: true,
        enable_inspect: true,
        ..Default::default()
    };

    let (frame_tx, mut frame_rx) = mpsc::channel(2);
    let annotations = (Arc::clone(&overlay), desktop_overlay.as_ref().map(DesktopOverlay::link));
    let provider = Arc::clone(&privacy.provider);
    let startup = connect_with_capture(
        opts.no_video,
        Duration::from_secs_f64(1.0 / f64::from(fps)),
        frame_tx,
        move |cancel| SessionCapture::open(config, preview, annotations, provider, lens, opts.max_width, fps, cancel),
        async |shutdown| {
            SkydiveSession::connect_cancellable(creds, cfg, shutdown)
                .await
                .map_err(|err| format_connect_error(&err, creds))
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
    privacy.publish_launcher_policy();
    let mut loop_config = EventLoopConfig {
        dry_run: opts.dry_run,
        send_telemetry_reports: opts.send_telemetry_reports,
        startup_timing: Some(session.startup_timing.clone()),
        redactor: TokenRedactor(Some(creds.clone())),
        quiet_stdout: hooks.as_ref().is_some_and(|hooks| hooks.quiet_stdout),
        end: end.clone(),
        privacy: Some(privacy.provider.policy().clone()),
        desktop: privacy.provider.desktop().clone(),
        audit_window_titles: opts.privacy.audit_window_titles,
        omit_privacy_stderr_labels: opts.privacy.omit_stderr_labels,
        lens: lens_slot,
        ..Default::default()
    };
    loop_config
        .print_line(format_args!("Connected to Skydive session {}", loop_config.redactor.safe(&session.session_id)));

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

    let summary = opts.audio_summary.then(PlaybackResult::default);
    let clear_epoch_atomic = session.audio_clear_epoch_atomic();
    let capture_config =
        opendyv_platform::AudioCaptureConfig { privacy: loop_config.privacy.clone(), ..Default::default() };
    let mut audio = start_session_audio_with(
        !opts.no_audio && negotiated_audio.send,
        !opts.no_audio && negotiated_audio.recv,
        session.take_audio_receiver(),
        session.audio_clear_watcher(),
        summary.clone(),
        move |cancel| {
            AudioCaptureStream::start_cancellable(capture_config, cancel).map(|(stream, rx)| {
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

    audio.summary = opts.outbound_audio_summary.then(OutboundAudioSummary::new);
    audio.privacy = loop_config.privacy.clone();

    let (mut stdin_rx, stdin_handle) = if let Some(hooks) = hooks {
        loop_config.observe = Some(hooks.observe);
        loop_config.confirm = hooks.confirm;
        (hooks.input, None)
    } else {
        let (stdin_tx, stdin_rx) = mpsc::channel(MAX_PENDING_STDIN);
        let stdin_handle = match StdinHandle::spawn_stdio(stdin_tx) {
            Ok(handle) => Some(handle),
            Err(err) => {
                warn!("Failed to spawn stdin reader ({err}); continuing without stdin");
                None
            }
        };
        loop_config.print_line(format_args!("Type a prompt and press Enter (or Ctrl-C to stop):"));
        loop_config.interactive_stdin = std::io::stdin().is_terminal();
        if opts.record_procedure {
            let mut hooks = SessionHooks {
                overlay: overlay.clone(),
                confirm: None,
                input: stdin_rx,
                quiet_stdout: false,
                observe: Arc::new(|_| {}),
            };
            *recording = Some(crate::procedure::SessionTrace::attach(&mut hooks));
            loop_config.observe = Some(hooks.observe);
            (hooks.input, stdin_handle)
        } else {
            (stdin_rx, stdin_handle)
        }
    };

    if let Some(lens) = privacy.lens() {
        loop_config.local_note(&lens_notice(lens, privacy.lens_source()));
    }
    let observe = loop_config.observe.clone();
    let mut input_failed = false;
    let shutdown = async {
        if let Some((control, target)) = control {
            tokio::select! {
                biased;
                () = shutdown => {},
                result = control.serve(&executor, target, opts.dry_run, &privacy.provider, fps) => {
                    input_failed = result.is_err();
                }
            }
        } else {
            shutdown.await;
        }
    };
    let result = run_managed_session_with_audio(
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
    .await;
    ensure!(!input_failed, "Ghost input failed. The session stopped.");
    if let Some(summary) = summary {
        let report = summary.get().copied().unwrap_or_default();
        let line = report.line(opts.no_audio, session.inbound_audio_snapshot());
        let _ = writeln!(std::io::stderr(), "{line}");
        if let Some(observe) = observe {
            observe(SessionEvent::Log(sanitize_terminal_text(&creds.redact(&line))));
        }
    }
    result
}

/// Refuses a lens this session cannot run: one without video, which would show the model nothing
/// it could crop, or `--app-lens portal` on a ghost desktop (the desktop portal captures host
/// Wayland windows, never the ghost compositor).
pub(crate) fn check_lens_session(choice: &LensChoice, no_video: bool, on_desktop: bool) -> Result<()> {
    let flag = choice.flag();
    ensure!(
        !(choice.is_portal() && choice.children),
        "{flag}: --lens-children needs a window, app or workspace lens, since the portal streams only the window you pick"
    );
    ensure!(!no_video, "{flag} shares only what the video shows, so it needs video; turn video on or drop {flag}");
    if !on_desktop {
        ensure!(
            !choice.is_portal(),
            "--app-lens portal is for Wayland desktop sessions, not ghost desktops; pass an app, window id, or --workspace-lens"
        );
        #[cfg(not(target_os = "linux"))]
        {
            bail!("{flag} cannot follow a window on a ghost desktop: ghost desktops require Linux");
        }
        #[cfg(target_os = "linux")]
        {
            return Ok(());
        }
    }
    ensure!(
        !choice.is_portal() || detect_display_server() == opendyv_platform::DisplayServer::Wayland,
        "--app-lens portal needs a Wayland session with the desktop portal; on X11 or sway pass an app or window id"
    );
    Ok(())
}

const PORTAL_WATCH_ONLY_DETAIL: &str = "the portal window is watch-only. The model sees it, but every input except \
                                        release is refused with lens_unanchored, since the portal never says where the \
                                        window is. To let the model act in one app, use --app-lens with an app or \
                                        window id on X11 or sway, or run it on a --ghost desktop";

fn lens_notice(lens: &SessionLens, source: Option<LensSource>) -> String {
    let prefix = match source {
        Some(source) => format!("App Lens (from {}): ", source.name()),
        None => "App Lens: ".to_owned(),
    };
    let detail = match lens {
        SessionLens::Portal => PORTAL_WATCH_ONLY_DETAIL,
        SessionLens::Desktop(scope) => match scope.target {
            LensTarget::Window(_) => "sharing one window. Input outside it is refused",
            LensTarget::App(_) => "sharing one app's windows. Input outside them is refused",
            LensTarget::Workspace(_) => "sharing one workspace. Input outside it is refused",
            LensTarget::PortalWindow => PORTAL_WATCH_ONLY_DETAIL,
        },
    };
    format!("{prefix}{detail}")
}

/// One `/privacy` line on the session's lens. It names no app, window or workspace.
fn lens_summary(lens: &Lens) -> String {
    let target = match lens.target() {
        LensTarget::Window(_) => "one window",
        LensTarget::App(_) => "one app",
        LensTarget::Workspace(_) => "one workspace",
        LensTarget::PortalWindow => "a portal window",
    };
    let children = if lens.scope().children { " with its child windows" } else { "" };
    let source = match lens.source() {
        Some(LensSource::Flag) => ", from flag",
        Some(LensSource::Profile) => ", from profile",
        None => "",
    };
    let size = lens.encoded().map(|size| format!("{}x{}", size.width, size.height));
    let state = match (lens.pause_reason(), size) {
        (Some(reason), _) => format!("paused {}", reason.caption()),
        (None, Some(size)) if lens.is_unanchored() => format!("watch-only at {size}"),
        (None, Some(size)) => format!("shown at {size}"),
        (None, None) => "paused".into(),
    };
    format!("app lens: {target}{children}{source}, {state}")
}

async fn read_reply(prompt: &str) -> Result<String> {
    if !std::io::stdin().is_terminal() || !std::io::stdout().is_terminal() {
        bail!("interactive terminal required")
    }
    write!(std::io::stdout(), "{prompt}")?;
    std::io::stdout().flush()?;
    let (tx, mut rx) = mpsc::channel(1);
    let handle = StdinHandle::spawn_stdio(tx)?;
    let answer = tokio::select! {
        biased;
        _ = tokio::signal::ctrl_c() => None,
        line = rx.recv() => line,
    };
    drop(rx);
    handle.stop_and_join().await;
    Ok(answer.context("cancelled")?.text)
}

pub(crate) async fn confirm_procedure() -> bool {
    let code = new_confirm_challenge();
    let prompt = format!("Allow live control for all listed actions? Enter y {code} to approve: ");
    read_reply(&prompt).await.is_ok_and(|line| parse_confirm_answer(&line, &code) == Some(true))
}

#[cfg(test)]
pub(crate) mod tests {
    pub(crate) mod consent;
    mod desktop_pause;
    #[cfg(target_os = "linux")]
    mod ghost;
    mod inbound_audio;
    mod lens;
    mod privacy;
    mod recording;
    mod screen_overlay;

    use std::io;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    use opendyv_auth::{AuthSource, Credentials};
    use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
    use opendyv_protocol::{CloseReason, CommandUpdate, parse_dsl_line};
    use tokio::sync::oneshot;
    use tracing_subscriber::fmt::MakeWriter;

    use super::*;

    type SentResults = Vec<(Option<u64>, Vec<CommandExecutionResult>)>;
    type SentNacks = Vec<(Option<u64>, String)>;

    struct FakeSession {
        events: mpsc::Receiver<ServerEvent>,
        closed_rx: watch::Receiver<bool>,
        audio_clear_tx: watch::Sender<u64>,
        sent_results: Arc<Mutex<SentResults>>,
        sent_nacks: Arc<Mutex<SentNacks>>,
        sent_events: Arc<Mutex<Vec<ClientEvent>>>,
        sent_texts: Arc<Mutex<Vec<String>>>,
        sent_audio: Arc<Mutex<Vec<EncodedAudioFrame>>>,
        disconnect_diagnostics: Mutex<VecDeque<ServerEvent>>,
        result_gate: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
        nack_gate: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
        results_count_tx: watch::Sender<usize>,
        nacks_count_tx: watch::Sender<usize>,
        events_count_tx: watch::Sender<usize>,
        audio_count_tx: watch::Sender<usize>,
        audio_send_entered_tx: Mutex<Option<oneshot::Sender<()>>>,
        audio_send_release_rx: Mutex<Option<oneshot::Receiver<()>>>,
        event_send_release_rx: Arc<Mutex<Option<oneshot::Receiver<()>>>>,
        writes: Arc<Mutex<Vec<&'static str>>>,
        audio_result_order: Arc<Mutex<Vec<&'static str>>>,
        fail_first_frame: bool,
        video_gate: Mutex<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>,
        sent_video: watch::Sender<Vec<u8>>,
        sent_video_frames: Arc<Mutex<Vec<EncodedVideoFrame>>>,
        finished_video: watch::Sender<usize>,
        fail_send_text: Arc<AtomicBool>,
        close_calls: AtomicUsize,
    }

    impl FakeSession {
        fn new(events: mpsc::Receiver<ServerEvent>) -> (Self, watch::Sender<bool>) {
            let (closed_tx, closed_rx) = watch::channel(false);
            let (audio_clear_tx, _) = watch::channel(0);
            let (results_count_tx, _) = watch::channel(0);
            let (nacks_count_tx, _) = watch::channel(0);
            let (events_count_tx, _) = watch::channel(0);
            let (audio_count_tx, _) = watch::channel(0);
            (
                Self {
                    events,
                    closed_rx,
                    audio_clear_tx,
                    sent_results: Arc::default(),
                    sent_nacks: Arc::default(),
                    sent_events: Arc::default(),
                    sent_texts: Arc::default(),
                    sent_audio: Arc::default(),
                    disconnect_diagnostics: Mutex::new(VecDeque::new()),
                    result_gate: Arc::default(),
                    nack_gate: Arc::default(),
                    results_count_tx,
                    nacks_count_tx,
                    events_count_tx,
                    audio_count_tx,
                    audio_send_entered_tx: Mutex::new(None),
                    audio_send_release_rx: Mutex::new(None),
                    event_send_release_rx: Arc::default(),
                    writes: Arc::default(),
                    audio_result_order: Arc::default(),
                    fail_first_frame: false,
                    video_gate: Mutex::default(),
                    sent_video: watch::Sender::new(Vec::new()),
                    sent_video_frames: Arc::default(),
                    finished_video: watch::Sender::new(0),
                    fail_send_text: Arc::new(AtomicBool::new(false)),
                    close_calls: AtomicUsize::new(0),
                },
                closed_tx,
            )
        }

        fn record_event(&self, ev: ClientEvent) -> impl Future<Output = Result<()>> + use<> {
            let sent = self.sent_events.clone();
            let count = self.events_count_tx.clone();
            let gate = self.event_send_release_rx.clone();
            async move {
                let _ = ev.to_wire_bytes()?;
                let len = {
                    let mut guard = sent.lock().unwrap();
                    guard.push(ev);
                    guard.len()
                };
                count.send_replace(len);
                let release = gate.lock().unwrap().take();
                if let Some(release) = release {
                    let _ = release.await;
                }
                Ok(())
            }
        }

        fn stall_video(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
            let (entered, started) = oneshot::channel();
            let (release, gate) = oneshot::channel();
            *self.video_gate.lock().unwrap() = Some((entered, gate));
            (started, release)
        }

        fn results_watcher(&self) -> watch::Receiver<usize> {
            self.results_count_tx.subscribe()
        }

        fn nacks_watcher(&self) -> watch::Receiver<usize> {
            self.nacks_count_tx.subscribe()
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
            while let Ok(ev) = self.events.try_recv() {
                if matches!(ev, ServerEvent::Error { .. } | ServerEvent::SessionClosed { .. }) {
                    return Some(ev);
                }
            }
            self.disconnect_diagnostics.lock().unwrap().pop_front()
        }

        fn closed_watcher(&self) -> watch::Receiver<bool> {
            self.closed_rx.clone()
        }

        fn push_video_frame(&self, frame: EncodedVideoFrame) -> impl Future<Output = Result<()>> + Send + 'static {
            self.writes.lock().unwrap().push("video");
            let gate = self.video_gate.lock().unwrap().take();
            let fail = self.fail_first_frame;
            let sent = self.sent_video.clone();
            let frames = Arc::clone(&self.sent_video_frames);
            let finished = self.finished_video.clone();
            async move {
                if let Some((entered, release)) = gate {
                    let _ = entered.send(());
                    let _ = release.await;
                }
                finished.send_modify(|count| *count += 1);
                if fail {
                    bail!("simulated video failure");
                }
                let last = *frame.annex_b.last().unwrap();
                frames.lock().unwrap().push(frame);
                sent.send_modify(|ids| ids.push(last));
                Ok(())
            }
        }

        fn push_audio_frame(&self, frame: EncodedAudioFrame) -> impl Future<Output = Result<()>> + Send + 'static {
            let entered = self.audio_send_entered_tx.lock().unwrap().take();
            let gate = self.audio_send_release_rx.lock().unwrap().take();
            let sent = Arc::clone(&self.sent_audio);
            let count = self.audio_count_tx.clone();
            let order = Arc::clone(&self.audio_result_order);
            async move {
                if let Some(tx) = entered {
                    let _ = tx.send(());
                }
                if let Some(rx) = gate {
                    let _ = rx.await;
                }
                order.lock().unwrap().push("audio");
                let mut guard = sent.lock().unwrap();
                guard.push(frame);
                count.send_replace(guard.len());
                Ok(())
            }
        }

        fn clear_audio(&self) -> impl Future<Output = Result<()>> + Send + 'static {
            let epoch = self.audio_clear_tx.clone();
            let sent = self.sent_events.clone();
            let count = self.events_count_tx.clone();
            let gate = self.event_send_release_rx.clone();
            async move {
                let ev = ClientEvent::AudioClear {};
                let _ = ev.to_wire_bytes()?;
                let len = {
                    let mut guard = sent.lock().unwrap();
                    guard.push(ev);
                    guard.len()
                };
                count.send_replace(len);
                epoch.send_modify(|v| *v = v.saturating_add(1));
                let release = gate.lock().unwrap().take();
                if let Some(release) = release {
                    let _ = release.await;
                }
                Ok(())
            }
        }

        fn audio_send_diagnostics(&self) -> AudioSendDiagnostics {
            AudioSendDiagnostics::default()
        }

        fn audio_clear_epoch(&self) -> u64 {
            *self.audio_clear_tx.borrow()
        }

        fn send_text(&self, text: String) -> impl Future<Output = Result<()>> + Send + 'static {
            let writes = Arc::clone(&self.writes);
            let fail = Arc::clone(&self.fail_send_text);
            let sent_texts = Arc::clone(&self.sent_texts);
            async move {
                writes.lock().unwrap().push("prompt");
                if fail.load(Ordering::SeqCst) {
                    anyhow::bail!("simulated send_text failure");
                }
                sent_texts.lock().unwrap().push(text);
                Ok(())
            }
        }

        fn send_event(&self, ev: &ClientEvent) -> impl Future<Output = Result<()>> + Send + 'static {
            self.record_event(ev.clone())
        }

        fn send_command_results(
            &self,
            batch_seq: Option<u64>,
            results: Vec<CommandExecutionResult>,
        ) -> impl Future<Output = Result<()>> + Send + 'static {
            let sent_results = Arc::clone(&self.sent_results);
            let results_count_tx = self.results_count_tx.clone();
            let result_gate = Arc::clone(&self.result_gate);
            let order = Arc::clone(&self.audio_result_order);
            async move {
                let _ = ClientEvent::command_results(results.clone()).to_wire_bytes()?;
                order.lock().unwrap().push("result");
                let len = {
                    let mut guard = sent_results.lock().unwrap();
                    guard.push((batch_seq, results));
                    guard.len()
                };
                results_count_tx.send_replace(len);
                let gate = result_gate.lock().unwrap().take();
                if let Some(release) = gate {
                    let _ = release.await;
                }
                Ok(())
            }
        }

        fn send_nack(
            &self,
            batch_seq: Option<u64>,
            reason: String,
        ) -> impl Future<Output = Result<()>> + Send + 'static {
            let sent_nacks = Arc::clone(&self.sent_nacks);
            let nacks_count_tx = self.nacks_count_tx.clone();
            let nack_gate = Arc::clone(&self.nack_gate);
            async move {
                let len = {
                    let mut guard = sent_nacks.lock().unwrap();
                    guard.push((batch_seq, reason));
                    guard.len()
                };
                nacks_count_tx.send_replace(len);
                let gate = nack_gate.lock().unwrap().take();
                if let Some(release) = gate {
                    let _ = release.await;
                }
                Ok(())
            }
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
        fail_first_release: bool,
        release_calls: AtomicUsize,
        cancel_owned_calls: AtomicUsize,
        cancel_signals_observed: AtomicUsize,
        picture: Mutex<Option<PictureSize>>,
        executed_pictures: Mutex<Vec<Option<PictureSize>>>,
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
            self.executed_pictures.lock().unwrap().push(*self.picture.lock().unwrap());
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
            if self.release_calls.fetch_add(1, Ordering::SeqCst) == 0 && self.fail_first_release {
                return Err(PlatformError::Input("simulated release failure".into()));
            }
            Ok(())
        }

        fn set_picture_size(&self, picture: PictureSize) {
            *self.picture.lock().unwrap() = Some(picture);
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

    #[test]
    fn stream_tracker_counts_decoded_points_and_utf8_text_and_caps_the_preview() {
        let ServerEvent::ComputerCommands { updates, .. } = ServerEvent::parse_wire(
            r#"{"type":"computer.commands","updates":[
            {"op":"begin","command_id":"c","preview":"ab"},
            {"op":"delta","command_id":"c","field":"points","append":["10,20",[30,40]]},
            {"op":"delta","command_id":"c","field":"text","append":"é"},
            {"op":"ready","command_id":"c","command":{"type":"computer.ink","tool":"pen","points":["10,20","30,40"]}}
        ]}"#
            .as_bytes(),
        )
        .unwrap() else {
            panic!("expected commands")
        };
        let mut tracker = CommandStreamTracker::default();
        for update in &updates {
            tracker.apply_non_ready(update);
        }
        let state = &tracker.active["c"];
        assert_eq!(state.delta_chunks, 2);
        assert_eq!(state.preview_bytes, 4 + 2 * std::mem::size_of::<opendyv_protocol::CommandPoint>());
        for _ in 0..MAX_PREVIEW_BYTES {
            tracker.apply_non_ready(&updates[1]);
        }
        assert_eq!(tracker.active["c"].preview_bytes, MAX_PREVIEW_BYTES);
        assert_eq!(tracker.active["c"].delta_chunks, 2 + MAX_PREVIEW_BYTES);
        tracker.take_ready_capture_ntp_ms("c", None);
        assert!(tracker.active.is_empty());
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

    pub(crate) fn capture_logs() -> (impl Drop, impl Fn() -> String) {
        let (guard, buffer) = LogCaptureGuard::start();
        (guard, move || buffer.contents())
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

    fn gray_keyframe() -> EncodedVideoFrame {
        EncodedVideoFrame {
            annex_b: vec![
                0x00, 0x00, 0x00, 0x01, 0x67, 0x42, 0xc0, 0x0b, 0x8c, 0x68, 0x42, 0x48, 0x07, 0x84, 0x42, 0x35, 0x00,
                0x00, 0x00, 0x01, 0x68, 0xce, 0x3c, 0x80, 0x00, 0x00, 0x00, 0x01, 0x65, 0xb8, 0x00, 0x04, 0x09, 0xe4,
                0xe4, 0xe4, 0xe4, 0xeb, 0xae, 0xba, 0xeb, 0xae, 0xba, 0xea, 0x4a, 0xeb, 0xaf,
            ]
            .into(),
            width: 64,
            height: 64,
            is_keyframe: true,
            captured_at: Instant::now(),
            duration: Duration::from_millis(250),
            protect_epoch: 0,
            fail_closed: None,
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
            Ok(gray_keyframe())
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
    fn no_video_live_input_still_requires_an_authoritative_display() {
        let backend = Some(InputBackendKind::Enigo);
        assert!(session_display(backend, true, Err(PlatformError::NoDisplay)).is_err());
        let layout = DisplayDiscovery::with_authority(
            vec![DisplayInfo {
                id: 1,
                name: "test".into(),
                x: 0,
                y: 0,
                width: 640,
                height: 480,
                scale_factor: 1.0,
                is_primary: true,
            }],
            opendyv_platform::DisplayCoordinateSpace::Physical,
            false,
        );
        assert!(session_display(backend, true, Ok(layout)).is_err());
    }

    #[tokio::test]
    async fn dry_run_only_needs_a_real_display_for_video_and_never_rechecks_input() {
        assert!(session_display(None, false, Err(PlatformError::NoDisplay)).is_err());
        let fallback = session_display(None, true, Err(PlatformError::NoDisplay)).unwrap();
        assert_eq!((fallback.width, fallback.height), (1920, 1080));
        let layout = DisplayDiscovery::with_authority(
            vec![fallback.clone()],
            opendyv_platform::DisplayCoordinateSpace::Logical,
            false,
        );
        for no_video in [false, true] {
            let display = session_display(None, no_video, Ok(layout.clone())).unwrap();
            let exec = DesktopCommandExecutor::new(
                ExecutorConfig { dry_run: true, display, ghost: None, force_backend: None, privacy: None },
                Arc::default(),
            )
            .unwrap();
            let result = exec.execute("dry", &parse_dsl_line("click 100,100").unwrap()).await;
            assert_eq!(result.output.as_deref(), Some("dry-run"));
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
            DisplayInfo { name: "replacement".into(), ..expected.clone() },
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
                ghost: None,
                force_backend: None,
                privacy: None,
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
    async fn context_file_is_read_only_from_a_regular_file() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("standing.txt");
        std::fs::write(&file, "Use Ctrl+Alt+T.\n").unwrap();
        assert_eq!(read_context_file(file).await.unwrap(), "Use Ctrl+Alt+T.\n");

        let refused = format!("{:#}", read_context_file(dir.path().into()).await.unwrap_err());
        assert!(refused.starts_with("cannot read --context-file "), "{refused}");
        assert!(refused.ends_with("not a regular file"), "{refused}");

        let missing = format!("{:#}", read_context_file(dir.path().join("none.txt")).await.unwrap_err());
        assert!(missing.starts_with("cannot read --context-file "), "{missing}");
    }

    #[tokio::test]
    async fn records_why_each_session_ended() {
        use shutdown::InterruptSource;

        let interrupt = ShutdownReason::LocalInterrupt(InterruptSource::Terminal);
        for (case, expected) in [
            ("interrupt", interrupt),
            ("quit", ShutdownReason::ExplicitQuit),
            ("startup quit", ShutdownReason::ExplicitQuit),
            ("session closed", ShutdownReason::RemoteClose),
            ("transport closed", ShutdownReason::RemoteClose),
            ("transport closed with an error", ShutdownReason::Failure),
            ("stream ended", ShutdownReason::RemoteClose),
            ("stop", ShutdownReason::RemoteClose),
            ("hangup", ShutdownReason::RemoteClose),
            ("server error", ShutdownReason::Failure),
        ] {
            let (ev_tx, ev_rx) = mpsc::channel(4);
            let (_frame_tx, mut frame_rx) = mpsc::channel(1);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(2);
            let (stop_tx, stop_rx) = oneshot::channel::<()>();
            let (mut session, closed_tx) = FakeSession::new(ev_rx);
            let runner = FakeRunner::default();
            let overlay = OverlayState::new();
            let config = EventLoopConfig::default();
            let end = config.end.clone();
            let _stop = match case {
                "interrupt" => stop_tx.send(()).ok(),
                "quit" | "startup quit" => stdin_tx.send(StdinLine::now("/quit")).await.ok(),
                "session closed" => {
                    let closed = ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None };
                    ev_tx.send(closed).await.ok()
                }
                "transport closed" => closed_tx.send(true).ok(),
                "transport closed with an error" => {
                    let error = ServerEvent::Error { code: Some("lab".into()), message: None };
                    session.disconnect_diagnostics.lock().unwrap().push_back(error);
                    closed_tx.send(true).ok()
                }
                "stream ended" => {
                    drop(ev_tx);
                    Some(())
                }
                "stop" | "hangup" => {
                    let kind = if case == "stop" { CommandKind::Stop } else { CommandKind::Hangup };
                    ev_tx.send(commands(1, vec![ready_update(case, CommandBody::empty(kind))])).await.ok()
                }
                _ => ev_tx.send(ServerEvent::Error { code: Some("lab".into()), message: None }).await.ok(),
            };
            let stop = end.watch(async move {
                let _ = stop_rx.await;
                interrupt
            });
            let prompt = (case == "startup quit").then(|| "hello".to_owned());
            let (frames, input) = (&mut frame_rx, &mut stdin_rx);
            let result =
                run_managed_session(&mut session, &runner, &overlay, prompt, None, None, frames, input, config, stop)
                    .await;
            assert_eq!(end.finish(&result), expected, "{case}");
            assert_eq!(result.is_err(), expected == ShutdownReason::Failure, "{case}");
        }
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

        let (config, mut events) = observed_config();
        run_event_loop_with_config(
            &mut session,
            &runner,
            &overlay,
            None,
            None,
            &mut frame_rx,
            &mut stdin_rx,
            config,
            std::future::pending(),
        )
        .await
        .unwrap();
        let cancelled: Vec<_> = std::iter::from_fn(|| events.try_recv().ok())
            .filter_map(|event| match event {
                SessionEvent::CommandResult { command_id, ok: false, error: Some(reason), .. }
                    if reason == "command cancelled" =>
                {
                    Some(command_id)
                }
                _ => None,
            })
            .collect();
        assert_eq!(cancelled, ["c2", "c3"]);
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
            assert_eq!(sent[0].1[0].output.as_deref(), Some(CONFIRM_CONTINUED_OUTPUT));
            let wire: serde_json::Value =
                serde_json::from_slice(&ClientEvent::command_results(sent[0].1.clone()).to_wire_bytes().unwrap())
                    .unwrap();
            assert_eq!(
                wire["results"][0],
                serde_json::json!({
                    "command_id": sent[0].1[0].command_id,
                    "status": "succeeded",
                    "output": {"review": "continued"}
                })
            );
            assert_eq!(wire["results"][1], serde_json::json!({"command_id": "c2", "status": "succeeded"}));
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
            assert_eq!(sent[0].1[0].output.as_deref(), Some(CONFIRM_CONTINUED_OUTPUT));
            let wire: serde_json::Value =
                serde_json::from_slice(&ClientEvent::command_results(sent[0].1.clone()).to_wire_bytes().unwrap())
                    .unwrap();
            assert_eq!(
                wire["results"][0],
                serde_json::json!({
                    "command_id": "cf-dry",
                    "status": "succeeded",
                    "output": {"review": "continued"}
                })
            );
        }
    }

    #[test]
    fn fit_single_result_does_not_strip_required_confirm_output() {
        let oversized_id = "c".repeat(MAX_EVENT_BYTES);
        let confirm = CommandExecutionResult {
            command_id: oversized_id.clone(),
            ok: true,
            error: None,
            output: Some(CONFIRM_CONTINUED_OUTPUT.into()),
            timing: None,
        };
        assert!(fit_single_result(None, confirm).is_none());

        let borderline_id = "c".repeat(MAX_EVENT_BYTES - 150);
        let confirm_borderline = CommandExecutionResult {
            command_id: borderline_id.clone(),
            ok: true,
            error: None,
            output: Some(CONFIRM_CONTINUED_OUTPUT.into()),
            timing: None,
        };
        let status_only =
            CommandExecutionResult { command_id: borderline_id, ok: true, error: None, output: None, timing: None };
        assert!(fits_wire_limit(&ClientEvent::command_results(vec![status_only])));
        assert!(!fits_wire_limit(&ClientEvent::command_results(vec![confirm_borderline.clone()])));
        assert!(fit_single_result(None, confirm_borderline.clone()).is_none());
        let ok_click =
            CommandExecutionResult { command_id: "act".into(), ok: true, error: None, output: None, timing: None };
        assert!(partition_command_results(Some(1), vec![confirm_borderline, ok_click]).is_empty());
    }

    #[tokio::test]
    async fn unreportable_confirm_blocks_guarded_command_and_never_sends_partial_batch() {
        // 65,370 bytes fits the shorter `confirmation_denied` result (65,532 bytes) but exceeds
        // MAX_EVENT_BYTES for the approved `{"review":"continued"}` result (65,538 bytes);
        // 65,380 bytes exceeds MAX_EVENT_BYTES for both.
        let denial_fits_id = "c".repeat(65_370);
        let denial_only = CommandExecutionResult {
            command_id: denial_fits_id.clone(),
            ok: false,
            error: Some("confirmation denied: command id exceeds wire limit".into()),
            output: Some("denied".into()),
            timing: None,
        };
        assert!(fits_wire_limit(&ClientEvent::command_results(vec![denial_only])));
        assert!(!confirm_result_fits_wire_limit(&denial_fits_id));

        for id_len in [65_370, 65_380] {
            let oversized_id = "c".repeat(id_len);
            for (dry_run, prefix_move) in [(false, false), (true, false), (false, true)] {
                let (ev_tx, ev_rx) = mpsc::channel(4);
                let (_frame_tx, mut frame_rx) = mpsc::channel(1);
                let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
                let (mut session, _closed_tx) = FakeSession::new(ev_rx);
                let runner = FakeRunner::default();
                let overlay = OverlayState::new();
                let mut updates = Vec::new();
                if prefix_move {
                    updates.push(ready_update("m1", parse_dsl_line("move 10,20").unwrap()));
                }
                updates.push(ready_update(&oversized_id, CommandBody::empty(CommandKind::Confirm)));
                updates.push(ready_update("act", CommandBody::empty(CommandKind::Click)));
                ev_tx.send(ServerEvent::ComputerCommands { batch_seq: Some(1), updates }).await.unwrap();
                close_after_results(ev_tx, session.nacks_watcher(), 1);

                let config = EventLoopConfig {
                    dry_run,
                    confirm: Some(Arc::new(|_| panic!("unreportable confirm must not prompt"))),
                    ..Default::default()
                };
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
                        config,
                        std::future::pending(),
                    ),
                )
                .await
                .expect("unreportable confirm must not hang")
                .unwrap();

                let executed = runner.executed_ids.lock().unwrap().clone();
                assert_eq!(executed, if prefix_move { vec!["m1"] } else { Vec::<&str>::new() }, "id_len={id_len}");
                assert!(
                    session.sent_results.lock().unwrap().is_empty(),
                    "id_len={id_len}: must not send a partial or denial batch"
                );
                let nacks = session.sent_nacks.lock().unwrap();
                assert_eq!(nacks.len(), 1, "id_len={id_len}");
                assert_eq!(nacks[0].1, "command results exceed wire limit", "id_len={id_len}");
            }
        }
    }

    #[tokio::test]
    async fn shutdown_during_unreportable_confirm_cleanup_nacks_instead_of_sending_partial_batch() {
        struct ShutdownOnCleanupRunner {
            executed_ids: Mutex<Vec<String>>,
            shutdown: Mutex<Option<oneshot::Sender<()>>>,
        }

        impl CommandRunner for ShutdownOnCleanupRunner {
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

            async fn cancel_owned_input(&self) {
                if let Some(tx) = self.shutdown.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                tokio::task::yield_now().await;
            }

            async fn release_all(&self) -> Result<(), PlatformError> {
                Ok(())
            }
        }

        let confirm_id = "c".repeat(65_370);
        let inbound_wire = format!(
            r#"{{"type":"computer.commands","batch_seq":1,"updates":[{{"op":"ready","id":"p1","command":{{"type":"click"}}}},{{"op":"ready","id":"{confirm_id}","command":{{"type":"confirm"}}}}]}}"#
        );
        assert!(inbound_wire.len() <= MAX_EVENT_BYTES);
        let batch = ServerEvent::parse_wire(inbound_wire.as_bytes()).unwrap();

        let (ev_tx, ev_rx) = mpsc::channel(4);
        let (_frame_tx, mut frame_rx) = mpsc::channel(1);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let runner =
            ShutdownOnCleanupRunner { executed_ids: Mutex::new(Vec::new()), shutdown: Mutex::new(Some(shutdown_tx)) };
        let overlay = OverlayState::new();
        ev_tx.send(batch).await.unwrap();

        let config = EventLoopConfig {
            confirm: Some(Arc::new(|_| panic!("unreportable confirm must not prompt"))),
            ..Default::default()
        };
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
                config,
                async {
                    let _ = shutdown_rx.await;
                },
            ),
        )
        .await
        .expect("shutdown during unreportable confirm cleanup must not hang")
        .unwrap();

        assert_eq!(*runner.executed_ids.lock().unwrap(), vec!["p1"]);
        assert!(session.sent_results.lock().unwrap().is_empty(), "must not send a partial batch on shutdown");
        let nacks = session.sent_nacks.lock().unwrap();
        assert_eq!(nacks.len(), 1);
        assert_eq!(nacks[0], (Some(1), "command results exceed wire limit".into()));
    }

    #[test]
    fn missing_video_clock_does_not_report_time_since_the_ntp_epoch() {
        let now = Instant::now();
        for (capture, expected) in [(None, None), (Some(0), None), (Some(975), Some(25))] {
            let timing = build_command_timing("cmd", capture, 1000, now, now, 0);
            assert_eq!(timing.input_video_capture_ntp_ms, capture.filter(|&ms| ms != 0));
            assert_eq!(timing.capture_to_ready_ms, expected);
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
                        append: Some(private_text.into()),
                        ..stream_update(CommandUpdateOp::Delta, &format!("{private_cmd_id}-{secret_token}"))
                    },
                    CommandUpdate {
                        field: Some("points".into()),
                        append: Some(CommandAppend::Points(vec![opendyv_protocol::CommandPoint {
                            x: 12345.6789,
                            y: 98765.4321,
                        }])),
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
            ..Default::default()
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
        assert!(logs.contains("delta_points=1"), "{logs}");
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
            "12345.6789",
            "98765.4321",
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
            "12345.6789",
            "98765.4321",
        ] {
            assert!(!serialized.contains(canary), "canary {canary} leaked in telemetry: {serialized}");
        }
    }

    #[test]
    fn status_only_fallback_preserves_acknowledgement_near_wire_limit() {
        // Construct a single result whose command_id + valid wire output exceeds 65,536 bytes,
        // while status-only (output=None, error=None) fits cleanly within MAX_EVENT_BYTES.
        let huge_id = "x".repeat(65_350);
        let res = CommandExecutionResult {
            command_id: huge_id.clone(),
            ok: true,
            error: None,
            output: Some(format!(r#"{{"canvases":[{{"canvas_id":"{}","status":"open"}}]}}"#, "y".repeat(200))),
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
        assert!(ClientEvent::command_results(chunks[0].clone()).to_wire_bytes().is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn unix_stdin_lines_drop_control_characters_left_by_an_injected_ctrl_c() {
        assert_eq!(unix_stdin::decode_stdin_line(b"\x03/quit\r", &[]), "/quit");
        assert_eq!(unix_stdin::decode_stdin_line(b"y \x1a\x1cab12", &[]), "y ab12");
        assert_eq!(unix_stdin::decode_stdin_line("a\tcaf\u{e9}".as_bytes(), &[]), "a\tcaf\u{e9}");
        assert_eq!(unix_stdin::decode_stdin_line(b"x/quit", b"x"), "/quit", "after `stty intr x`");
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

    fn numbered_frame(id: u8) -> EncodedVideoFrame {
        EncodedVideoFrame {
            annex_b: vec![0, 0, 0, 1, 0x65, id].into(),
            width: 64,
            height: 64,
            is_keyframe: true,
            captured_at: Instant::now(),
            duration: Duration::from_millis(33),
            protect_epoch: 0,
            fail_closed: None,
        }
    }

    #[tokio::test]
    async fn stalled_video_write_yields_to_controls_at_startup_in_session_and_during_confirmation() {
        for stage in ["startup", "session", "confirmation"] {
            for trigger in ["shutdown", "/quit", "disconnect", "closed", "stop", "hangup", "safety", "cancel"] {
                let confirming = stage == "confirmation";
                let cancelling = matches!(trigger, "safety" | "cancel");
                if cancelling && !confirming {
                    continue;
                }
                let (events, rx) = mpsc::channel(4);
                let (mut session, closed) = FakeSession::new(rx);
                let (entered, release) = session.stall_video();
                let mut results = session.results_watcher();
                let (result_release, result_gate) = oneshot::channel();
                let stall_result = confirming && trigger == "stop";
                if stall_result {
                    *session.result_gate.lock().unwrap() = Some(result_gate);
                }
                let stall_clear = stage == "startup" && trigger == "hangup";
                let (clear_release, clear_gate) = oneshot::channel();
                let mut clearing = session.events_watcher();
                if stall_clear {
                    *session.event_send_release_rx.lock().unwrap() = Some(clear_gate);
                }
                let runner = FakeRunner::default();
                let (stdin, mut lines) = mpsc::channel(2);
                let (prompts, mut challenges) = mpsc::unbounded_channel();
                let config = EventLoopConfig {
                    send_telemetry_reports: stall_result,
                    interactive_stdin: true,
                    confirm_observer: Some(prompts),
                    ..Default::default()
                };
                let (frames, mut frame_rx) = mpsc::channel(1);
                let (capture, finished) = if stage == "startup" {
                    let (capture, finished) = spawn_slow_capture_probe(frames.clone()).await;
                    (Some(capture), Some(finished))
                } else {
                    (None, None)
                };
                let controls = async {
                    let mut answer = None;
                    if confirming {
                        events
                            .send(ServerEvent::ComputerCommands {
                                batch_seq: Some(1),
                                updates: vec![
                                    ready_update("done", parse_dsl_line("inspect").unwrap()),
                                    ready_update("confirm", parse_dsl_line("confirm Proceed?").unwrap()),
                                    ready_update("guarded", parse_dsl_line("click").unwrap()),
                                ],
                            })
                            .await
                            .unwrap();
                        answer = Some(StdinLine::now(format!("y {}", challenges.recv().await.unwrap())));
                    }
                    if stage != "startup" {
                        frames.send(numbered_frame(1)).await.unwrap();
                    }
                    entered.await.unwrap();
                    frames.try_send(numbered_frame(2)).unwrap();
                    if stall_clear {
                        stdin.send(StdinLine::now("/audio-clear")).await.unwrap();
                        clearing.changed().await.unwrap();
                    }
                    match trigger {
                        "shutdown" => return,
                        "/quit" => stdin.send(StdinLine::now("/quit")).await.unwrap(),
                        "disconnect" => closed.send(true).unwrap(),
                        "closed" => events
                            .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                            .await
                            .unwrap(),
                        "stop" | "hangup" => events
                            .send(ServerEvent::ComputerCommands {
                                batch_seq: Some(2),
                                updates: vec![ready_update(trigger, parse_dsl_line(trigger).unwrap())],
                            })
                            .await
                            .unwrap(),
                        "safety" => events
                            .send(ServerEvent::ComputerSafetyFinished {
                                check_id: None,
                                outcome: SafetyOutcome::Blocked,
                                explanation: None,
                            })
                            .await
                            .unwrap(),
                        "cancel" => events
                            .send(ServerEvent::ComputerCommands {
                                batch_seq: Some(2),
                                updates: vec![stream_update(CommandUpdateOp::Cancelled, "confirm")],
                            })
                            .await
                            .unwrap(),
                        _ => unreachable!(),
                    }
                    if let Some(answer) = answer {
                        stdin.send(answer).await.unwrap();
                    }
                    if cancelling {
                        results.changed().await.unwrap();
                        stdin.send(StdinLine::now("/quit")).await.unwrap();
                    }
                    std::future::pending::<()>().await;
                };
                tokio::time::timeout(
                    Duration::from_secs(2),
                    run_managed_session(
                        &mut session,
                        &runner,
                        &OverlayState::new(),
                        (stage == "startup").then(|| "initial".into()),
                        capture,
                        None,
                        &mut frame_rx,
                        &mut lines,
                        config,
                        controls,
                    ),
                )
                .await
                .unwrap_or_else(|_| panic!("stalled in {stage} on {trigger}"))
                .unwrap();
                assert!(release.is_closed());
                if stall_result {
                    assert!(result_release.is_closed());
                    assert_eq!(session.sent_events.lock().unwrap().len(), 1);
                }
                if stall_clear {
                    assert!(clear_release.is_closed());
                }
                assert_eq!(frame_rx.len(), 1);
                assert_eq!(*session.writes.lock().unwrap(), ["video"]);
                assert_eq!(session.close_calls.load(Ordering::Acquire), 1);
                assert!(runner.release_calls.load(Ordering::Acquire) > 0);
                assert!(finished.is_none_or(|flag| flag.load(Ordering::Acquire)));
                let sent = session.sent_results.lock().unwrap();
                let mut expected = Vec::new();
                if confirming {
                    expected.push((Some(1), "done", true));
                }
                if cancelling {
                    expected.push((Some(1), "confirm", false));
                    assert!(sent[0].1[1].error.as_deref().unwrap().contains("cancelled"));
                }
                if trigger == "safety" {
                    expected.push((Some(1), "guarded", false));
                }
                if matches!(trigger, "stop" | "hangup") {
                    expected.push((Some(2), trigger, true));
                }
                let actual: Vec<_> = sent
                    .iter()
                    .flat_map(|(seq, batch)| batch.iter().map(|r| (*seq, r.command_id.as_str(), r.ok)))
                    .collect();
                assert_eq!(actual, expected, "{stage} {trigger}");
                assert!(!runner.executed.lock().unwrap().contains(&CommandKind::Click));
            }
        }
    }

    #[tokio::test]
    async fn pointer_commands_run_against_the_last_picture_sent() {
        let (events, rx) = mpsc::channel(1);
        let (mut session, _closed) = FakeSession::new(rx);
        let mut results = session.results_watcher();
        let mut sent = session.sent_video.subscribe();
        let (frames, mut frame_rx) = mpsc::channel(1);
        let (_stdin, mut lines) = mpsc::channel(1);
        let runner = FakeRunner::default();
        let controls = async {
            events
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![ready_update("before", parse_dsl_line("move 165,77").unwrap())],
                })
                .await
                .unwrap();
            results.changed().await.unwrap();
            frames.send(EncodedVideoFrame { width: 1280, height: 720, ..numbered_frame(1) }).await.unwrap();
            sent.wait_for(|ids| ids.len() == 1).await.unwrap();
            events
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(2),
                    updates: vec![ready_update("after", parse_dsl_line("move 165,77").unwrap())],
                })
                .await
                .unwrap();
            results.changed().await.unwrap();
        };
        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_config(
                &mut session,
                &runner,
                &OverlayState::new(),
                None,
                None,
                &mut frame_rx,
                &mut lines,
                EventLoopConfig::default(),
                controls,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(*runner.executed_ids.lock().unwrap(), ["before", "after"]);
        assert_eq!(*runner.executed_pictures.lock().unwrap(), [None, Some(PictureSize { width: 1280, height: 720 })]);
    }

    #[tokio::test]
    async fn a_picture_takes_effect_once_its_frame_is_sent() {
        for fail in [false, true] {
            let (events, rx) = mpsc::channel(1);
            let (mut session, _closed) = FakeSession::new(rx);
            session.fail_first_frame = fail;
            let (entered, release) = session.stall_video();
            let mut results = session.results_watcher();
            let mut finished = session.finished_video.subscribe();
            let (frames, mut frame_rx) = mpsc::channel(1);
            let (_stdin, mut lines) = mpsc::channel(1);
            let (config, mut observed) = observed_config();
            let runner = FakeRunner::default();
            let command = |seq, id| ServerEvent::ComputerCommands {
                batch_seq: Some(seq),
                updates: vec![ready_update(id, parse_dsl_line("move 165,77").unwrap())],
            };
            let controls = async {
                frames.send(EncodedVideoFrame { width: 1280, height: 720, ..numbered_frame(1) }).await.unwrap();
                entered.await.unwrap();
                events.send(command(1, "stalled")).await.unwrap();
                results.changed().await.unwrap();
                release.send(()).unwrap();
                finished.wait_for(|count| *count == 1).await.unwrap();
                events.send(command(2, "after")).await.unwrap();
                results.changed().await.unwrap();
            };
            tokio::time::timeout(
                Duration::from_secs(2),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
                    &OverlayState::new(),
                    None,
                    None,
                    &mut frame_rx,
                    &mut lines,
                    config,
                    controls,
                ),
            )
            .await
            .unwrap()
            .unwrap();
            let sent = (!fail).then_some(PictureSize { width: 1280, height: 720 });
            assert_eq!(*runner.executed_pictures.lock().unwrap(), [None, sent], "fail={fail}");
            let pictures = std::iter::from_fn(|| observed.try_recv().ok())
                .filter(|event| matches!(event, SessionEvent::Picture { .. }))
                .count();
            assert_eq!(pictures, usize::from(!fail), "fail={fail}");
        }
    }

    #[tokio::test]
    async fn observer_hears_each_new_picture_size_once() {
        let (_events, rx) = mpsc::channel(1);
        let (mut session, _closed) = FakeSession::new(rx);
        let mut sent = session.sent_video.subscribe();
        let (frames, mut frame_rx) = mpsc::channel(1);
        let (_stdin, mut lines) = mpsc::channel(1);
        let (config, mut observed) = observed_config();
        let runner = FakeRunner::default();
        let controls = async {
            for (id, (width, height)) in [(1u8, (1280, 720)), (2, (1280, 720)), (3, (640, 360))] {
                frames.send(EncodedVideoFrame { width, height, ..numbered_frame(id) }).await.unwrap();
                sent.wait_for(|ids| ids.len() == usize::from(id)).await.unwrap();
            }
        };
        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_config(
                &mut session,
                &runner,
                &OverlayState::new(),
                None,
                None,
                &mut frame_rx,
                &mut lines,
                config,
                controls,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        let pictures: Vec<_> = std::iter::from_fn(|| observed.try_recv().ok())
            .filter_map(|event| match event {
                SessionEvent::Picture { width, height } => Some((width, height)),
                _ => None,
            })
            .collect();
        assert_eq!(pictures, [(1280, 720), (640, 360)]);
        assert_eq!(*runner.picture.lock().unwrap(), Some(PictureSize { width: 640, height: 360 }));
    }

    #[tokio::test]
    async fn video_write_survives_confirmation_and_command_without_reading_ahead() {
        let (events, rx) = mpsc::channel(1);
        let (mut session, _closed) = FakeSession::new(rx);
        let (entered, release) = session.stall_video();
        let mut results = session.results_watcher();
        let mut sent = session.sent_video.subscribe();
        let (frames, mut frame_rx) = mpsc::channel(1);
        let (stdin, mut lines) = mpsc::channel(1);
        let (prompts, mut challenges) = mpsc::unbounded_channel();
        let config = EventLoopConfig { interactive_stdin: true, confirm_observer: Some(prompts), ..Default::default() };
        let runner = FakeRunner::default();
        let controls = async {
            frames.send(numbered_frame(1)).await.unwrap();
            entered.await.unwrap();
            frames.send(numbered_frame(2)).await.unwrap();
            events
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![
                        ready_update("confirm", parse_dsl_line("confirm Proceed?").unwrap()),
                        ready_update("guarded", parse_dsl_line("inspect").unwrap()),
                    ],
                })
                .await
                .unwrap();
            let challenge = challenges.recv().await.unwrap();
            stdin.send(StdinLine::now(format!("y {challenge}"))).await.unwrap();
            results.changed().await.unwrap();
            assert_eq!(frames.capacity(), 0);
            assert!(sent.borrow().is_empty());
            release.send(()).unwrap();
            frames.send(numbered_frame(3)).await.unwrap();
            sent.wait_for(|ids| ids.len() == 3).await.unwrap();
        };
        tokio::time::timeout(
            Duration::from_secs(2),
            run_event_loop_with_config(
                &mut session,
                &runner,
                &OverlayState::new(),
                None,
                None,
                &mut frame_rx,
                &mut lines,
                config,
                controls,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(*sent.borrow(), [1, 2, 3]);
        assert_eq!(*session.writes.lock().unwrap(), ["video"; 3]);
        assert_eq!(*runner.executed.lock().unwrap(), [CommandKind::Inspect]);
        assert_eq!(session.close_calls.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn video_startup_services_frames_and_stop_under_continuous_stdin() {
        let (events, rx) = mpsc::channel(1);
        let (mut session, _closed) = FakeSession::new(rx);
        let (entered, release) = session.stall_video();
        let (frames, mut frame_rx) = mpsc::channel(1);
        let (capture, finished) = spawn_slow_capture_probe(frames).await;
        let (stdin, mut lines) = mpsc::channel(1024);
        while stdin.try_send(StdinLine::now("deferred")).is_ok() {}
        let flood = tokio::spawn(async move { while stdin.send(StdinLine::now("refill")).await.is_ok() {} });
        let controls = async {
            entered.await.unwrap();
            events
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![ready_update("stop", CommandBody::empty(CommandKind::Stop))],
                })
                .await
                .unwrap();
            std::future::pending::<()>().await;
        };
        let runner = FakeRunner::default();
        tokio::time::timeout(
            Duration::from_secs(2),
            run_managed_session(
                &mut session,
                &runner,
                &OverlayState::new(),
                Some("initial".into()),
                Some(capture),
                None,
                &mut frame_rx,
                &mut lines,
                EventLoopConfig::default(),
                controls,
            ),
        )
        .await
        .expect("stdin starved the first video write or Stop")
        .unwrap();
        flood.await.unwrap();
        assert!(release.is_closed());
        assert!(finished.load(Ordering::Acquire));
        assert_eq!(*runner.executed.lock().unwrap(), [CommandKind::Stop]);
        assert!(session.sent_texts.lock().unwrap().is_empty());
        assert_eq!(session.close_calls.load(Ordering::Acquire), 1);
    }

    #[tokio::test]
    async fn video_startup_keeps_audio_and_clear_live_with_a_full_prompt_queue() {
        for (stall_write, stall_clear) in [(false, false), (true, false), (true, true)] {
            let (_events, rx) = mpsc::channel(1);
            let (mut session, _closed) = FakeSession::new(rx);
            let _stall = stall_write.then(|| session.stall_video());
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
                    mic_tx.send(EncodedAudioFrame::new(opus)).await.unwrap();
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
            let (ended, mut endings) = mpsc::unbounded_channel();
            let config = EventLoopConfig {
                observe: Some(Arc::new(move |event| {
                    if let SessionEvent::Ended { ok } = event {
                        ended.send(ok).unwrap();
                    }
                })),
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
            assert!(!endings.try_recv().unwrap());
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
            assert_eq!(session.writes.lock().unwrap().len(), usize::from(fail_write));
            assert!(finished.load(Ordering::Acquire));
            assert_eq!(mic_stops.load(Ordering::Acquire), 1);
            assert_eq!(session.close_calls.load(Ordering::Acquire), 1);
        }
    }

    #[tokio::test]
    async fn managed_session_tears_down_and_joins_capture_on_initial_prompt_error() {
        let (_ev_tx, ev_rx) = mpsc::channel(4);
        let (frame_tx, mut frame_rx) = mpsc::channel(2);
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
            let (frame_tx, mut frame_rx) = mpsc::channel(2);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(1);
            let (capture, capture_exited) = spawn_slow_capture_probe(frame_tx.clone()).await;
            let controls = async {
                for count in 1..=2 {
                    let seen = peer.wait_until(WAIT, |o| o.video.iter().any(|v| v.frames >= count)).await.unwrap();
                    assert_eq!(seen.video[0].error_count, 0);
                    assert_eq!(seen.video[0].dimensions, Some((64, 64)));
                    if count == 1 {
                        frame_tx.send(gray_keyframe()).await.unwrap();
                    }
                }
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
                std::future::pending::<()>().await;
            };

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
                    controls,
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
                    ClientEvent::ComputerCommandResults { results, .. } => Some(results),
                    _ => None,
                })
                .expect("expected computer.command.results");
            assert_eq!(results.len(), 2);
            assert_eq!(results[1].command_id, "c2");
            assert!(results[1].ok);

            peer.shutdown().await;
            server.shutdown().await;
        }

        // 2. Server error ALONE (peer stays open!), SessionClosed, remote disconnect, and cancel.
        for mode in ["server_error_only", "session_closed", "disconnect", "cancel"] {
            let peer = MockPeer::new();
            let (server, peer, mut session) = connect_mock_lab(peer).await;
            let overlay = Arc::new(OverlayState::new());
            let executor = dry_run_executor(Arc::clone(&overlay));
            let (frame_tx, mut frame_rx) = mpsc::channel(2);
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

    #[derive(Default)]
    struct ControlledRunner {
        inner: FakeRunner,
        started: tokio::sync::Notify,
        cancelled: tokio::sync::Notify,
        finish: tokio::sync::Notify,
        finished: tokio::sync::Notify,
        releasing: tokio::sync::Notify,
        release: tokio::sync::Notify,
        released: tokio::sync::Notify,
        block_release: usize,
    }

    impl CommandRunner for ControlledRunner {
        async fn execute_cancellable(
            &self,
            id: &str,
            cmd: &CommandBody,
            cancellation: Option<&watch::Receiver<bool>>,
        ) -> CommandExecutionResult {
            let result = self.inner.execute_cancellable(id, cmd, cancellation).await;
            if id == "work" {
                self.started.notify_one();
                cancellation.unwrap().clone().wait_for(|&cancelled| cancelled).await.unwrap();
                self.cancelled.notify_one();
                self.finish.notified().await;
                self.finished.notify_one();
            }
            result
        }

        async fn cancel_owned_input(&self) {
            self.inner.cancel_owned_input().await;
        }

        async fn release_all(&self) -> Result<(), PlatformError> {
            self.inner.release_all().await?;
            if self.inner.release_calls.load(Ordering::SeqCst) == self.block_release {
                self.releasing.notify_one();
                self.release.notified().await;
                self.released.notify_one();
            }
            Ok(())
        }
    }

    fn commands(seq: u64, updates: Vec<CommandUpdate>) -> ServerEvent {
        ServerEvent::ComputerCommands { batch_seq: Some(seq), updates }
    }

    const HOOK_TEXT: &str = "synthetic-test-token\nacct-synthetic\x1b[31m";
    const SAFE_TEXT: &str = "<redacted>\\n<redacted>\\u{1b}[31m";

    pub(crate) async fn run_mock_commands(
        hooks: SessionHooks,
        shutdown: impl Future<Output = ShutdownReason>,
        batch: Vec<CommandBody>,
    ) -> Result<Vec<CommandKind>> {
        run_mock_stream(hooks, shutdown, batch, mpsc::channel(4)).await
    }

    pub(crate) async fn run_mock_privacy_session(
        opts: RunOptions,
        mut hooks: SessionHooks,
        shutdown: impl Future<Output = ShutdownReason>,
        tracker: Result<Box<dyn WindowTracker>, String>,
        batch: Vec<CommandBody>,
        dry_run_loop: bool,
        send_telemetry_reports: bool,
    ) -> Result<(Vec<CommandExecutionResult>, Vec<ClientEvent>, Vec<String>)> {
        let display = DisplayInfo {
            id: 0,
            name: "Synthetic-Display".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: true,
        };
        let bound = SessionPrivacy::bind(&opts.privacy, tracker, &display, 4).await?;
        let mut privacy = bound.input(4);
        privacy.settle = Duration::ZERO;
        let exec = DesktopCommandExecutor::new(
            ExecutorConfig { dry_run: true, display, ghost: None, force_backend: None, privacy: Some(privacy) },
            Arc::clone(&hooks.overlay),
        )?;
        let (tx, rx) = mpsc::channel(8);
        let (mut session, _closed) = FakeSession::new(rx);
        let updates = batch.into_iter().enumerate().map(|(i, cmd)| ready_update(&format!("c{i}"), cmd)).collect();
        tx.try_send(commands(1, updates)).unwrap();
        close_after_results(tx, session.results_watcher(), 1);
        let config = EventLoopConfig {
            dry_run: dry_run_loop,
            send_telemetry_reports,
            observe: Some(hooks.observe),
            confirm: hooks.confirm,
            quiet_stdout: hooks.quiet_stdout,
            redactor: TokenRedactor(Some(test_creds())),
            privacy: Some(bound.provider().policy().clone()),
            audit_window_titles: opts.privacy.audit_window_titles,
            omit_privacy_stderr_labels: opts.privacy.omit_stderr_labels,
            lens: exec.lens(),
            ..Default::default()
        };
        if let Some(prompt) = opts.initial_prompt {
            session.send_text(prompt).await?;
        }
        run_event_loop_with_config(
            &mut session,
            &exec,
            &hooks.overlay,
            None,
            None,
            &mut mpsc::channel(1).1,
            &mut hooks.input,
            config,
            SessionEnd::default().watch(shutdown),
        )
        .await?;
        let results =
            session.sent_results.lock().unwrap().iter().flat_map(|(_, batch)| batch.iter().cloned()).collect();
        let events = session.sent_events.lock().unwrap().clone();
        let texts = session.sent_texts.lock().unwrap().clone();
        Ok((results, events, texts))
    }

    pub(crate) async fn run_mock_stream(
        hooks: SessionHooks,
        shutdown: impl Future<Output = ShutdownReason>,
        batch: Vec<CommandBody>,
        channel: (mpsc::Sender<ServerEvent>, mpsc::Receiver<ServerEvent>),
    ) -> Result<Vec<CommandKind>> {
        let (executed, _) = run_mock_stream_with_results(hooks, shutdown, batch, channel).await?;
        Ok(executed)
    }

    pub(crate) async fn run_mock_stream_with_results(
        mut hooks: SessionHooks,
        shutdown: impl Future<Output = ShutdownReason>,
        batch: Vec<CommandBody>,
        (tx, rx): (mpsc::Sender<ServerEvent>, mpsc::Receiver<ServerEvent>),
    ) -> Result<(Vec<CommandKind>, Vec<CommandExecutionResult>)> {
        let (mut session, _closed) = FakeSession::new(rx);
        let runner = FakeRunner::default();
        let config = EventLoopConfig {
            observe: Some(hooks.observe),
            confirm: hooks.confirm,
            quiet_stdout: hooks.quiet_stdout,
            redactor: TokenRedactor(Some(test_creds())),
            ..Default::default()
        };
        let updates = batch.into_iter().enumerate().map(|(i, cmd)| ready_update(&i.to_string(), cmd)).collect();
        tx.try_send(commands(1, updates)).unwrap();
        close_after_results(tx, session.results_watcher(), 1);
        run_event_loop_with_config(
            &mut session,
            &runner,
            &hooks.overlay,
            None,
            None,
            &mut mpsc::channel(1).1,
            &mut hooks.input,
            config,
            SessionEnd::default().watch(shutdown),
        )
        .await?;
        assert_eq!(session.close_calls.load(Ordering::SeqCst), 1);
        assert!(runner.release_calls.load(Ordering::SeqCst) > 0);
        if runner.executed.lock().unwrap().contains(&CommandKind::Sleep) {
            assert_eq!(runner.cancel_signals_observed.load(Ordering::SeqCst), 1);
        }
        let results =
            session.sent_results.lock().unwrap().iter().flat_map(|(_, batch)| batch.iter().cloned()).collect();
        Ok((runner.executed.into_inner().unwrap(), results))
    }

    fn observed_config() -> (EventLoopConfig, mpsc::UnboundedReceiver<SessionEvent>) {
        let (tx, rx) = mpsc::unbounded_channel();
        let config = EventLoopConfig {
            observe: Some(Arc::new(move |event| tx.send(event).unwrap())),
            redactor: TokenRedactor(Some(test_creds())),
            quiet_stdout: true,
            ..Default::default()
        };
        (config, rx)
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn hook_quiet_stdout_and_structured_events_with_mock_peer() {
        use clap::Parser;

        const CHILD: &str = "OPENDYV_TEST_QUIET_HOOKS";
        const WAIT: Duration = Duration::from_secs(10);
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "runner::tests::hook_quiet_stdout_and_structured_events_with_mock_peer",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()
                .unwrap();
            assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
            let stdout = String::from_utf8(output.stdout).unwrap();
            assert!(stdout.contains("<begin><end>"), "{stdout}");
            return;
        }

        let peer = MockPeer::new();
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
        let crate::Commands::Run(args) = crate::Cli::try_parse_from([
            "opendyv",
            "run",
            "inspect",
            "--dry-run",
            "--no-video",
            "--no-audio",
            "--no-ice-servers",
            "--signaling-url",
            &server.signaling_url(),
        ])
        .unwrap()
        .command
        else {
            unreachable!()
        };
        let opts = RunOptions::from(args);
        let auth_opts = opts.clone();
        let hooks = |observe| SessionHooks {
            observe,
            input: mpsc::channel(1).1,
            overlay: Arc::default(),
            quiet_stdout: true,
            confirm: Some(Arc::new(|_| panic!("dry run prompted"))),
        };
        peer.push_reply(vec![
            PeerAction::Event(ServerEvent::ComputerLabelUpdated { label_id: None, title: Some(HOOK_TEXT.into()) }),
            PeerAction::Event(ServerEvent::ComputerSafetyFinished {
                check_id: None,
                outcome: SafetyOutcome::Allowed,
                explanation: Some(HOOK_TEXT.into()),
            }),
            PeerAction::commands(
                1,
                vec![
                    ready_update("ask", CommandBody::empty(CommandKind::Confirm)),
                    ready_update(HOOK_TEXT, CommandBody::empty(CommandKind::TaskFinish)),
                ],
            ),
        ]);
        let (config, mut events) = observed_config();
        let drive = async {
            let ClientEvent::ComputerCommandResults { results, .. } = peer.wait_for_received(2, WAIT).await.unwrap()
            else {
                panic!("missing results")
            };
            assert_eq!(results.len(), 2);
            assert!(results.iter().all(|r| r.ok));
            assert_eq!(results[0].command_id, "ask");
            assert_eq!(results[0].output.as_deref(), Some(CONFIRM_CONTINUED_OUTPUT));
            assert_eq!(results[1].command_id, HOOK_TEXT);
            assert_eq!(results[1].output, None);
            let obs = peer.observation();
            let wire: serde_json::Value = serde_json::from_slice(&obs.command_result_messages[0]).unwrap();
            assert_eq!(
                wire["results"],
                serde_json::json!([
                    {"command_id": "ask", "status": "succeeded", "output": {"review": "continued"}},
                    {"command_id": HOOK_TEXT, "status": "succeeded"}
                ])
            );
            peer.act(vec![PeerAction::session_closed(CloseReason::ServerClosed, HOOK_TEXT)]).await.unwrap();
        };
        std::io::stdout().write_all(b"<begin>").unwrap();
        let run = run_with_hooks(
            opts.clone(),
            async { Ok(test_creds()) },
            Some(hooks(config.observe.unwrap())),
            std::future::pending(),
        );
        let (result, ()) = tokio::time::timeout(WAIT, async { tokio::join!(run, drive) }).await.unwrap();
        result.unwrap();
        let mut seen = vec![];
        while let Ok(event) = events.try_recv() {
            match event {
                SessionEvent::Status(title) if title == "<redacted> <redacted>" => seen.push("status"),
                SessionEvent::Safety { outcome: SafetyOutcome::Allowed, explanation: Some(s) }
                    if s == "<redacted> <redacted>" =>
                {
                    seen.push("safety")
                }
                SessionEvent::CommandResult { kind: CommandKind::TaskFinish, seq: 2, command_id, ok: true, .. }
                    if command_id == SAFE_TEXT =>
                {
                    seen.push("result")
                }
                SessionEvent::TaskFinished { seq: 2 } => seen.push("finished"),
                SessionEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: Some(s) }
                    if s == SAFE_TEXT =>
                {
                    seen.push("closed")
                }
                _ => {}
            }
        }
        assert_eq!(seen, ["status", "safety", "result", "finished", "closed"]);
        peer.push_reply(vec![PeerAction::error(HOOK_TEXT, HOOK_TEXT)]);
        let (config, mut events) = observed_config();
        let err = tokio::time::timeout(
            WAIT,
            run_with_hooks(
                opts,
                async { Ok(test_creds()) },
                Some(hooks(config.observe.unwrap())),
                std::future::pending(),
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert_eq!(format!("{err:#}"), format!("Skydive server error ({SAFE_TEXT}): {SAFE_TEXT}"));
        assert!(
            std::iter::from_fn(|| events.try_recv().ok())
                .any(|event| matches!(event, SessionEvent::Error(s) if s == err.to_string()))
        );
        let err = run_with_hooks(
            auth_opts,
            async { Err(AuthError::AppServer(HOOK_TEXT.into())) },
            Some(hooks(Arc::new(|_| panic!("authentication failed")))),
            std::future::pending(),
        )
        .await
        .unwrap_err();
        assert_eq!(format!("{err:#}"), "Could not load session credentials. Check `opendyv auth status`.");
        std::io::stdout().write_all(b"<end>").unwrap();
        peer.shutdown().await;
        server.shutdown().await;
    }

    #[test]
    fn hook_forwards_only_redacted_ink_text() {
        let (config, mut events) = observed_config();
        let written = "if synthetic-test-token:\n    run(acct-synthetic)\x1b\n\t\x1b[31mfinish()\x1b[0m  # done";
        let expected = "if <redacted>:\n    run(<redacted>)\n\tfinish()  # done";
        let ink = |tool: &str, gesture: &str, text: &str| serde_json::json!({"type":"computer.ink","tool":tool,"gesture":gesture,"points":["1,2"],"text":text});
        for (command, expected) in [
            (serde_json::json!({"type":"computer.ink","tool":"text1","text":written}), Some(expected)),
            (ink("text1", "stroke", written), Some(expected)),
            (ink("text1", "down", written), Some(expected)),
            (serde_json::json!({"type":"text","tool":"text1","text":written}), None),
            (ink("text1", "lift", written), None),
            (ink("pen", "stroke", written), None),
            (ink("text1", "stroke", " \n"), None),
            (ink("text1", "stroke", "\x07"), None),
            (ink("text1", "stroke", "\x1b[31m \x1b[0m"), None),
        ] {
            config.action(1, &serde_json::from_value(command.clone()).unwrap());
            let SessionEvent::Action { text, .. } = events.try_recv().unwrap() else { panic!() };
            assert_eq!(text.as_deref(), expected, "{command}");
        }
    }

    #[test]
    fn hook_redacts_an_ink_secret_split_by_an_escape_sequence() {
        let (config, mut events) = observed_config();
        for padding in [0, 1020] {
            let written = format!("{}synthetic-\x1b[31mtest-token acct-\x07synthetic", "x".repeat(padding));
            let command = serde_json::json!({"type":"computer.ink","tool":"text1","text":written});
            config.action(1, &serde_json::from_value(command).unwrap());
            let SessionEvent::Action { text: Some(text), .. } = events.try_recv().unwrap() else { panic!() };
            assert!(text.len() <= 1024 && text.starts_with(&"x".repeat(padding.min(1000))), "{text}");
            for part in ["synth", "token", "acct", "[31m"] {
                assert!(!text.contains(part), "{padding}: {part} left in {text}");
            }
            if padding == 0 {
                assert_eq!(text, "<redacted> <redacted>");
            }
        }
        for written in ["\x1b[synthetic-test-token", "\x1b[acct-synthetic"] {
            let command = serde_json::json!({"type":"computer.ink","tool":"text1","text":written});
            config.action(1, &serde_json::from_value(command).unwrap());
            let SessionEvent::Action { text: Some(text), .. } = events.try_recv().unwrap() else { panic!() };
            assert!(!text.contains("ynthetic"), "{text}");
        }
    }

    #[test]
    fn hook_redacts_command_fields_and_teardown_diagnostics() {
        let (config, mut events) = observed_config();
        config.command_result(
            7,
            &CommandKind::Other(HOOK_TEXT.into()),
            &CommandExecutionResult {
                command_id: HOOK_TEXT.into(),
                ok: false,
                output: Some(HOOK_TEXT.into()),
                error: Some(HOOK_TEXT.into()),
                timing: None,
            },
        );
        assert!(matches!(events.try_recv().unwrap(), SessionEvent::CommandResult {
            seq: 7, command_id, kind: CommandKind::Other(name), ok: false, error: Some(error), output: Some(output)
        } if [&command_id, &name, &error, &output].into_iter().all(|s| s == SAFE_TEXT)));
        config.emit(SessionEvent::Log(HOOK_TEXT.into()));
        assert!(matches!(events.try_recv().unwrap(), SessionEvent::Log(line) if line == SAFE_TEXT));

        let (_tx, rx) = mpsc::channel(1);
        let (mut session, _closed) = FakeSession::new(rx);
        let mut pending = PendingEvents::new();
        pending.push_event(ServerEvent::SessionClosed { reason: None, message: Some(HOOK_TEXT.into()) });
        session.disconnect_diagnostics.lock().unwrap().extend([
            ServerEvent::Error { code: Some(HOOK_TEXT.into()), message: Some(HOOK_TEXT.into()) },
            ServerEvent::SessionClosed { reason: Some(CloseReason::Expired), message: Some(HOOK_TEXT.into()) },
        ]);
        let err = drain_teardown_diagnostics(&mut session, &config, &mut pending).unwrap();
        assert_eq!(err.to_string(), format!("Skydive server error ({SAFE_TEXT}): {SAFE_TEXT}"));
        assert!(
            matches!(events.try_recv().unwrap(), SessionEvent::SessionClosed { reason: None, message: Some(s) } if s == SAFE_TEXT)
        );
        assert!(matches!(events.try_recv().unwrap(), SessionEvent::Error(s) if s == err.to_string()));
        assert!(
            matches!(events.try_recv().unwrap(), SessionEvent::SessionClosed { reason: Some(CloseReason::Expired), message: Some(s) } if s == SAFE_TEXT)
        );
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn hook_task_finished_waits_for_result_send_before_shutdown() {
        let (tx, rx) = mpsc::channel(2);
        let (mut session, _closed) = FakeSession::new(rx);
        let (release, gate) = oneshot::channel();
        *session.result_gate.lock().unwrap() = Some(gate);
        let mut sent = session.results_watcher();
        let (config, mut events) = observed_config();
        let runner = FakeRunner::default();
        tx.try_send(commands(
            1,
            vec![
                ready_update("done", CommandBody::empty(CommandKind::TaskFinish)),
                ready_update("late", CommandBody::empty(CommandKind::Click)),
            ],
        ))
        .unwrap();
        let (stop, stopped) = oneshot::channel();
        let drive = async {
            sent.wait_for(|&n| n == 1).await.unwrap();
            let mut results = vec![];
            while let Ok(event) = events.try_recv() {
                match event {
                    SessionEvent::TaskFinished { .. } => panic!("send still pending"),
                    SessionEvent::CommandResult { seq, ok, .. } => results.push((seq, ok)),
                    _ => {}
                }
            }
            assert_eq!(results, [(1, true), (2, false)]);
            release.send(()).unwrap();
            assert!(matches!(events.recv().await, Some(SessionEvent::TaskFinished { seq: 1 })));
            stop.send(()).unwrap();
        };
        let overlay = OverlayState::new();
        let (_, mut frames) = mpsc::channel(1);
        let (_, mut stdin) = mpsc::channel(1);
        let run = run_event_loop_with_config(
            &mut session,
            &runner,
            &overlay,
            None,
            None,
            &mut frames,
            &mut stdin,
            config,
            async { stopped.await.unwrap() },
        );
        let (result, ()) =
            tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(run, drive) }).await.unwrap();
        result.unwrap();
        assert!(runner.executed.lock().unwrap().is_empty());
        assert!(matches!(events.try_recv().unwrap(), SessionEvent::Stopping));
        assert!(matches!(events.try_recv().unwrap(), SessionEvent::Ended { ok: false }));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn hook_does_not_report_finish_when_results_do_not_fit() {
        let (_tx, rx) = mpsc::channel(1);
        let (session, _closed) = FakeSession::new(rx);
        let (config, mut events) = observed_config();
        let result = CommandExecutionResult {
            command_id: "x".repeat(MAX_EVENT_BYTES),
            ok: true,
            error: None,
            output: None,
            timing: None,
        };
        send_batch_reports(&session, Some(1), BatchResults::Send(vec![result]), vec![], false, Some(1), &config).await;
        assert!(session.sent_results.lock().unwrap().is_empty());
        assert!(matches!(events.try_recv(), Ok(SessionEvent::Error(_))));
        assert!(events.try_recv().is_err());
    }

    #[tokio::test]
    async fn hook_confirmation_uses_sanitized_requests_and_suppresses_denied_work() {
        for approve in [true, false] {
            let (tx, rx) = mpsc::channel(4);
            let (mut session, _closed) = FakeSession::new(rx);
            let (mut config, mut events) = observed_config();
            let mut cmd = CommandBody::empty(CommandKind::Confirm);
            cmd.title = Some(HOOK_TEXT.into());
            tx.try_send(commands(
                1,
                vec![ready_update(HOOK_TEXT, cmd), ready_update("guarded", CommandBody::empty(CommandKind::Click))],
            ))
            .unwrap();
            tx.try_send(commands(2, vec![ready_update("queued", CommandBody::empty(CommandKind::Press))])).unwrap();
            close_after_results(tx, session.results_watcher(), if approve { 2 } else { 1 });
            let runner = Arc::new(FakeRunner::default());
            let pre_prompt = runner.clone();
            config.confirm = Some(Arc::new(move |request| {
                assert_eq!(pre_prompt.release_calls.load(Ordering::SeqCst), 1);
                assert_eq!(request.command_id, SAFE_TEXT);
                assert_eq!(request.prompt, SAFE_TEXT);
                Box::pin(async move {
                    if approve {
                        ConfirmResponse::Approved
                    } else {
                        ConfirmResponse::Denied { reason: HOOK_TEXT.into() }
                    }
                })
            }));
            tokio::time::timeout(
                Duration::from_secs(3),
                run_event_loop_with_config(
                    &mut session,
                    runner.as_ref(),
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
            let mut results = vec![];
            while let Ok(event) = events.try_recv() {
                if let SessionEvent::CommandResult { seq, ok, command_id, error, output, .. } = event {
                    if seq == 1 {
                        assert_eq!(command_id, SAFE_TEXT);
                        assert_eq!(output.as_deref(), Some(if approve { CONFIRM_CONTINUED_OUTPUT } else { "denied" }));
                        assert_eq!(error.as_deref(), (!approve).then_some(SAFE_TEXT));
                    }
                    results.push((seq, ok));
                }
            }
            assert_eq!(results, [(1, approve), (2, approve), (3, approve)]);
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent[0].1[0].command_id, HOOK_TEXT);
            assert_eq!(sent[0].1[0].ok, approve);
            let wire: serde_json::Value =
                serde_json::from_slice(&ClientEvent::command_results(sent[0].1.clone()).to_wire_bytes().unwrap())
                    .unwrap();
            if approve {
                assert_eq!(
                    wire["results"][0],
                    serde_json::json!({
                        "command_id": HOOK_TEXT,
                        "status": "succeeded",
                        "output": {"review": "continued"}
                    })
                );
                assert_eq!(wire["results"][1], serde_json::json!({"command_id": "guarded", "status": "succeeded"}));
                assert_eq!(*runner.executed_ids.lock().unwrap(), ["guarded", "queued"]);
            } else {
                assert_eq!(
                    wire["results"],
                    serde_json::json!([{"command_id": HOOK_TEXT, "status": "failed", "code": "confirmation_denied"}])
                );
                assert_eq!(sent[0].1.len(), 1);
                assert_eq!(sent[0].1[0].error.as_deref(), Some(SAFE_TEXT));
                assert!(runner.executed.lock().unwrap().is_empty());
                assert!(runner.cancel_owned_calls.load(Ordering::SeqCst) > 0);
            }
        }
    }

    pub(crate) fn revocation(trigger: &str) -> ServerEvent {
        match trigger {
            "safety" => ServerEvent::ComputerSafetyFinished {
                check_id: None,
                outcome: SafetyOutcome::Blocked,
                explanation: None,
            },
            "stream" | "earlier" => commands(2, vec![stream_update(CommandUpdateOp::Cancelled, trigger)]),
            "cancel" => commands(2, vec![ready_update("cancel", CommandBody::empty(CommandKind::CancelConfirmation))]),
            "stop" => commands(2, vec![ready_update("stop", CommandBody::empty(CommandKind::Stop))]),
            "hangup" => commands(2, vec![ready_update("hangup", CommandBody::empty(CommandKind::Hangup))]),
            "error" => ServerEvent::Error { code: Some("fatal".into()), message: None },
            "close" => ServerEvent::SessionClosed { reason: None, message: None },
            _ => unreachable!(),
        }
    }

    #[tokio::test]
    async fn hook_confirmation_drops_pending_response_on_interruption() {
        for trigger in [
            "shutdown",
            "transport",
            "quit",
            "error",
            "close",
            "stop",
            "hangup",
            "cancel",
            "stream",
            "earlier",
            "safety",
        ] {
            let (tx, rx) = mpsc::channel(4);
            let (mut session, closed) = FakeSession::new(rx);
            let (mut config, mut events) = observed_config();
            let runner = FakeRunner::default();
            let (input, mut stdin) = mpsc::channel(2);
            let (video, mut frames) = mpsc::channel(1);
            let mut pushed = session.sent_video.subscribe();
            let mut cleared = session.audio_clear_watcher();
            let (requests, mut prompts) = mpsc::unbounded_channel();
            config.confirm = Some(Arc::new(move |request| {
                let requests = requests.clone();
                Box::pin(async move {
                    if request.command_id == "earlier" {
                        return ConfirmResponse::Approved;
                    }
                    let (answer, pending) = oneshot::channel();
                    requests.send(answer).unwrap();
                    pending.await.unwrap()
                })
            }));
            tx.try_send(commands(
                0,
                vec![
                    ready_update("earlier", CommandBody::empty(CommandKind::Confirm)),
                    ready_update("stream", CommandBody::empty(CommandKind::Confirm)),
                    ready_update("guarded", CommandBody::empty(CommandKind::Click)),
                ],
            ))
            .unwrap();
            tx.try_send(commands(1, vec![ready_update("queued", CommandBody::empty(CommandKind::Press))])).unwrap();
            let (stop, stopped) = oneshot::channel();
            let drive = async {
                let mut answer = prompts.recv().await.unwrap();
                video.send(numbered_frame(42)).await.unwrap();
                input.send(StdinLine::now("/audio-clear")).await.unwrap();
                cleared.wait_for(|n| *n == 1).await.unwrap();
                pushed.wait_for(|ids| ids == &[42]).await.unwrap();
                match trigger {
                    "shutdown" => stop.send(()).unwrap(),
                    "transport" => {
                        closed.send_replace(true);
                    }
                    "quit" => input.send(StdinLine::now("/quit")).await.unwrap(),
                    other => tx.send(revocation(other)).await.unwrap(),
                }
                answer.closed().await;
                if matches!(trigger, "stream" | "earlier" | "cancel" | "safety") {
                    let _ = tx.send(revocation("close")).await;
                }
            };
            let overlay = OverlayState::new();
            let run = run_event_loop_with_config(
                &mut session,
                &runner,
                &overlay,
                None,
                None,
                &mut frames,
                &mut stdin,
                config,
                async {
                    let _ = stopped.await;
                },
            );
            let (result, ()) = tokio::time::timeout(Duration::from_secs(3), async { tokio::join!(run, drive) })
                .await
                .unwrap_or_else(|_| panic!("hung on {trigger}"));
            assert_eq!(result.is_err(), trigger == "error");
            assert!(!runner.executed_ids.lock().unwrap().iter().any(|id| id == "guarded"));
            let mut cancelled = Vec::new();
            let mut explicit_close = false;
            while let Ok(event) = events.try_recv() {
                match event {
                    SessionEvent::CommandResult { seq, command_id, ok, .. }
                        if matches!(command_id.as_str(), "stream" | "guarded" | "queued") =>
                    {
                        assert!(!ok, "{trigger}");
                        cancelled.push((seq, command_id));
                    }
                    SessionEvent::SessionClosed { .. } => explicit_close = true,
                    _ => {}
                }
            }
            assert_eq!(
                cancelled.iter().map(|(_, id)| id.as_str()).collect::<Vec<_>>(),
                ["stream", "guarded", "queued"],
                "{trigger}"
            );
            assert!(cancelled.windows(2).all(|pair| pair[0].0 < pair[1].0));
            assert!(
                session
                    .sent_results
                    .lock()
                    .unwrap()
                    .iter()
                    .flat_map(|(_, results)| results)
                    .all(|r| r.command_id != "queued" && (r.command_id != "guarded" || trigger == "safety"))
            );
            if matches!(trigger, "transport" | "close") {
                assert_eq!(explicit_close, trigger == "close");
            }
        }
    }

    #[tokio::test]
    async fn hook_approval_drains_late_revocations_and_skips_queued_terminal_prompts() {
        for trigger in ["stream", "safety", "cancel", "close", "stop", "error"] {
            let (tx, rx) = mpsc::channel(4);
            let (mut session, _closed) = FakeSession::new(rx);
            let runner = FakeRunner::default();
            let (mut config, mut events) = observed_config();
            tx.try_send(commands(
                1,
                vec![
                    ready_update("stream", CommandBody::empty(CommandKind::Confirm)),
                    ready_update("guarded", CommandBody::empty(CommandKind::Click)),
                ],
            ))
            .unwrap();
            if matches!(trigger, "close" | "stop" | "error") {
                tx.try_send(revocation(trigger)).unwrap();
                config.confirm = Some(Arc::new(|_| panic!("terminal already queued")));
            } else {
                let late = tx.clone();
                config.confirm = Some(Arc::new(move |_| {
                    let late = late.clone();
                    Box::pin(async move {
                        late.try_send(revocation(trigger)).unwrap();
                        ConfirmResponse::Approved
                    })
                }));
                close_after_results(tx.clone(), session.results_watcher(), 1);
            }
            let result = tokio::time::timeout(
                Duration::from_secs(3),
                run_event_loop_with_config(
                    &mut session,
                    &runner,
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
            .unwrap();
            assert_eq!(result.is_err(), trigger == "error");
            assert!(!runner.executed_ids.lock().unwrap().iter().any(|id| id == "guarded"));
            while let Ok(event) = events.try_recv() {
                assert!(!matches!(event, SessionEvent::CommandResult { kind: CommandKind::Confirm, ok: true, .. }));
            }
            if matches!(trigger, "stream" | "cancel" | "safety") {
                assert_eq!(
                    session.sent_results.lock().unwrap()[0].1[0].output.as_deref(),
                    Some("confirmation_cancelled")
                );
            }
        }
    }

    #[tokio::test]
    async fn completed_command_survives_cancellation_in_both_release_orders() {
        for release_first in [true, false] {
            let (events, rx) = mpsc::channel(8);
            let (mut session, _closed) = FakeSession::new(rx);
            let runner = ControlledRunner { block_release: 1, ..Default::default() };
            let (_frames, mut frames) = mpsc::channel(1);
            let (_stdin, mut stdin) = mpsc::channel(1);
            let mut sent = session.results_watcher();
            events
                .try_send(commands(
                    1,
                    vec![
                        ready_update("work", CommandBody::empty(CommandKind::Inspect)),
                        ready_update("guarded", CommandBody::empty(CommandKind::Click)),
                    ],
                ))
                .unwrap();
            let driver = async {
                runner.started.notified().await;
                events.send(commands(2, vec![stream_update(CommandUpdateOp::Cancelled, "work")])).await.unwrap();
                runner.releasing.notified().await;
                if release_first {
                    runner.release.notify_one();
                    runner.released.notified().await;
                    assert_eq!(*sent.borrow(), 0);
                    runner.finish.notify_one();
                } else {
                    runner.finish.notify_one();
                    runner.finished.notified().await;
                    assert_eq!(*sent.borrow(), 0);
                    runner.release.notify_one();
                }
                sent.wait_for(|&n| n == 1).await.unwrap();
                events.send(ServerEvent::SessionClosed { reason: None, message: None }).await.unwrap();
            };
            let overlay = OverlayState::new();
            let run = run_event_loop(&mut session, &runner, &overlay, &mut frames, &mut stdin, std::future::pending());
            tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(run, driver) }).await.unwrap().0.unwrap();
            assert_eq!(*runner.inner.executed_ids.lock().unwrap(), ["work"]);
            let results = session.sent_results.lock().unwrap();
            assert_eq!(results.len(), 1);
            let [completed, skipped] = results[0].1.as_slice() else { panic!("{results:?}") };
            assert_eq!(completed.command_id, "work");
            assert!(completed.ok);
            assert_eq!(completed.output.as_deref(), Some("display=1280x720 os=linux"));
            assert_eq!(skipped.command_id, "guarded");
            assert!(!skipped.ok);
        }
    }

    #[tokio::test]
    async fn terminal_batch_and_local_quit_preserve_settled_result_once() {
        for terminal in [CommandKind::Stop, CommandKind::Hangup] {
            let (events, rx) = mpsc::channel(8);
            let (mut session, _closed) = FakeSession::new(rx);
            let runner = ControlledRunner::default();
            let (_frames, mut frames) = mpsc::channel(1);
            let (stdin, mut lines) = mpsc::channel(1);
            events.try_send(commands(1, vec![ready_update("work", CommandBody::empty(CommandKind::Inspect))])).unwrap();
            let driver = async {
                runner.started.notified().await;
                events
                    .try_send(commands(
                        2,
                        vec![
                            ready_update("before", CommandBody::empty(CommandKind::Click)),
                            ready_update("end", CommandBody::empty(terminal)),
                            ready_update("after", CommandBody::empty(CommandKind::Press)),
                        ],
                    ))
                    .unwrap();
                stdin.try_send(StdinLine::now("/quit")).unwrap();
                events.try_send(ServerEvent::Error { code: Some("first".into()), message: None }).unwrap();
                events.try_send(ServerEvent::Error { code: Some("second".into()), message: None }).unwrap();
                runner.cancelled.notified().await;
                runner.finish.notify_one();
            };
            let overlay = OverlayState::new();
            let (config, mut observed) = observed_config();
            let run = run_event_loop_with_config(
                &mut session,
                &runner,
                &overlay,
                None,
                None,
                &mut frames,
                &mut lines,
                config,
                std::future::pending(),
            );
            let err = tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(run, driver) })
                .await
                .unwrap()
                .0
                .unwrap_err();
            assert!(err.to_string().contains("first"), "{err}");
            assert_eq!(*runner.inner.executed_ids.lock().unwrap(), ["work", "end"]);
            let results: Vec<_> = std::iter::from_fn(|| observed.try_recv().ok())
                .filter_map(|event| match event {
                    SessionEvent::CommandResult { command_id, ok, .. } => Some((command_id, ok)),
                    _ => None,
                })
                .collect();
            assert_eq!(
                results,
                [("work".into(), true), ("end".into(), true), ("before".into(), false), ("after".into(), false)]
            );
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 2);
            for (i, id) in ["work", "end"].iter().enumerate() {
                assert_eq!(sent[i].0, Some(i as u64 + 1));
                assert_eq!(sent[i].1.len(), 1);
                assert_eq!(sent[i].1[0].command_id, *id);
                assert!(sent[i].1[0].ok);
            }
        }
    }

    #[tokio::test]
    async fn confirmation_cleanup_observes_terminal_and_local_exit_before_another_prompt() {
        for mode in ["quit", "shutdown", "closed", "session_closed", "fatal", "terminal", "safety"] {
            let (events, rx) = mpsc::channel(8);
            let (mut session, closed) = FakeSession::new(rx);
            let runner = ControlledRunner { block_release: 2, ..Default::default() };
            let (_frames, mut frames) = mpsc::channel(1);
            let (stdin, mut lines) = mpsc::channel(1);
            let (prompts, mut prompted) = mpsc::unbounded_channel();
            let (shutdown, stop) = oneshot::channel();
            let mut sent = session.results_watcher();
            events
                .try_send(commands(1, vec![ready_update("confirm", CommandBody::empty(CommandKind::Confirm))]))
                .unwrap();
            let driver = async {
                prompted.recv().await.unwrap();
                events.send(commands(2, vec![stream_update(CommandUpdateOp::Cancelled, "confirm")])).await.unwrap();
                runner.releasing.notified().await;
                events
                    .try_send(commands(3, vec![ready_update("next", CommandBody::empty(CommandKind::Confirm))]))
                    .unwrap();
                match mode {
                    "quit" => stdin.try_send(StdinLine::now("/quit")).unwrap(),
                    "shutdown" => shutdown.send(()).unwrap(),
                    "closed" => closed.send(true).unwrap(),
                    "session_closed" => {
                        events.try_send(ServerEvent::SessionClosed { reason: None, message: None }).unwrap()
                    }
                    "fatal" => {
                        for code in ["original", "later"] {
                            events.try_send(ServerEvent::Error { code: Some(code.into()), message: None }).unwrap();
                        }
                    }
                    "terminal" => {
                        events
                            .try_send(commands(4, vec![ready_update("end", CommandBody::empty(CommandKind::Hangup))]))
                            .unwrap();
                        stdin.try_send(StdinLine::now("/quit")).unwrap();
                    }
                    "safety" => events
                        .try_send(ServerEvent::ComputerSafetyFinished {
                            outcome: SafetyOutcome::Unavailable,
                            check_id: None,
                            explanation: None,
                        })
                        .unwrap(),
                    _ => unreachable!(),
                }
                runner.release.notify_one();
                if mode == "safety" {
                    sent.wait_for(|&n| n > 0).await.unwrap();
                    events.send(ServerEvent::SessionClosed { reason: None, message: None }).await.unwrap();
                }
            };
            let overlay = OverlayState::new();
            let run = run_event_loop_with_config(
                &mut session,
                &runner,
                &overlay,
                None,
                None,
                &mut frames,
                &mut lines,
                EventLoopConfig { interactive_stdin: true, confirm_observer: Some(prompts), ..Default::default() },
                async {
                    if stop.await.is_err() {
                        std::future::pending::<()>().await;
                    }
                },
            );
            let result =
                tokio::time::timeout(Duration::from_secs(2), async { tokio::join!(run, driver) }).await.unwrap().0;
            if mode == "fatal" {
                assert!(result.unwrap_err().to_string().contains("original"));
            } else {
                result.unwrap();
            }
            assert!(prompted.try_recv().is_err(), "{mode}");
            let sent = session.sent_results.lock().unwrap();
            match mode {
                "terminal" => {
                    assert_eq!(sent.len(), 1);
                    assert_eq!(sent[0].1.len(), 1);
                    assert_eq!(sent[0].1[0].command_id, "end");
                }
                "safety" => {
                    assert_eq!(sent.len(), 1);
                    assert_eq!(sent[0].1[0].error.as_deref(), Some("confirmation cancelled by safety outcome"));
                }
                _ => assert!(sent.is_empty(), "{mode}: {sent:?}"),
            }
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
            let mut video = SessionVideo::new(&mut frame_rx, &|_| {});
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

            let prompt =
                ConfirmPrompt { source: ConfirmSource::Skydive, handler: "Second?", terminal: "Second?", asked: None };
            let decision = wait_for_confirmation(
                &mut BusySession {
                    session: &mut session,
                    config: &EventLoopConfig { dry_run: true, ..Default::default() },
                    audio: &mut SessionAudio::disabled(),
                    batch_seq: &mut batch_seq_tracker,
                    stream: &mut stream_tracker,
                    pending: &mut pending_events,
                    control_writes: &mut PendingControlWrites::default(),
                    closed: &mut transport_closed,
                    stdin: &mut stdin_rx,
                    stdin_open: &mut stdin_open,
                    deferred: &mut VecDeque::new(),
                    shutdown,
                    discard_stdin: false,
                    exit: None,
                    fatal_nack: None,
                    safety_blocked: false,
                },
                "cf2",
                &[String::from("cf1")],
                &prompt,
                &[],
                0,
                &mut video,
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
                CommandUpdate { append: Some("10".into()), ..stream_update(CommandUpdateOp::Delta, "c1") },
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
                .wait_until(WAIT, |o| o.received.iter().any(|e| matches!(e, ClientEvent::ComputerInputNack { .. })))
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
                    o.received.iter().any(|e| {
                        matches!(
                            e,
                            ClientEvent::ComputerCommandResults { results, .. }
                                if results.iter().any(|r| r.command_id == "cc1")
                        )
                    })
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
                o.received.iter().any(|e| {
                    matches!(
                        e,
                        ClientEvent::ComputerCommandResults { results, .. }
                            if results.iter().any(|r| r.command_id == "cc1")
                    )
                })
            })
            .await
            .unwrap();

        assert!(
            seen.received.iter().any(|e| matches!(e, ClientEvent::ComputerInputNack { .. })),
            "expected nack for duplicate batch_seq 1: {:?}",
            seen.received
        );
        let batch2 = seen
            .received
            .iter()
            .find_map(|e| match e {
                ClientEvent::ComputerCommandResults { results, .. }
                    if results.iter().any(|r| r.command_id == "cf1") =>
                {
                    Some(results)
                }
                _ => None,
            })
            .expect("expected results for batch 2");
        assert_eq!(batch2.len(), 1);
        assert_eq!(batch2[0].command_id, "cf1");
        assert!(!batch2[0].ok);
        assert!(batch2[0].error.is_some());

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
        fn snapshot(&self) -> AudioPlaybackSinkSnapshot {
            use opendyv_platform::AudioPlaybackSinkState;
            let state = if self.is_running() {
                AudioPlaybackSinkState::Running
            } else if self.last_error.lock().unwrap().is_some() {
                AudioPlaybackSinkState::Failed
            } else {
                AudioPlaybackSinkState::Stopped
            };
            AudioPlaybackSinkSnapshot { state, playback: self.buffer.snapshot() }
        }

        fn buffered_samples(&self) -> usize {
            self.buffer.buffered_samples()
        }

        fn stop_with_snapshot(&mut self) -> (AudioPlaybackSinkSnapshot, usize) {
            let stats = (self.snapshot(), self.buffered_samples());
            self.stop();
            stats
        }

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
                None,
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
                None,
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

    struct MeasuredCapture(AudioCaptureDiagnostics);

    impl AudioCaptureControl for MeasuredCapture {
        fn diagnostics(&self) -> AudioCaptureDiagnostics {
            self.0
        }
        fn last_error(&self) -> Option<String> {
            None
        }
        fn stop(&mut self) {}
    }

    #[tokio::test]
    async fn outbound_audio_summary_matches_mock_peer_decoding_and_failed_write() {
        use opendyv_platform::{AudioCapturePipeline, OPUS_FRAME_SAMPLES_PER_CHANNEL, OPUS_SAMPLE_RATE};

        let wait = Duration::from_secs(10);
        for amplitude in [0.0_f32, 0.5] {
            let (server, peer, mut session) = connect_mock_lab(MockPeer::new()).await;
            let (_guard, logs) = LogCaptureGuard::start();
            let samples: Vec<_> = (0..8 * OPUS_FRAME_SAMPLES_PER_CHANNEL)
                .map(|i| amplitude * (std::f32::consts::TAU * 500.0 * i as f32 / OPUS_SAMPLE_RATE as f32).sin())
                .collect();
            let mut pipeline = AudioCapturePipeline::new(OPUS_SAMPLE_RATE, 1).unwrap();
            let (tx, rx) = mpsc::channel(10);
            tx.try_send(EncodedAudioFrame::new(Default::default())).unwrap();
            for frame in pipeline.push_interleaved_f32(&samples).unwrap() {
                tx.try_send(frame).unwrap();
            }
            let mic = MeasuredCapture(AudioCaptureDiagnostics {
                frames: pipeline.diagnostics(),
                callbacks: 1,
                input_sample_frames: samples.len() as u64,
                ..Default::default()
            });
            let mut audio = start_session_audio_with(
                true,
                false,
                None,
                session.audio_clear_watcher(),
                None,
                move |_| {
                    Ok((
                        mic,
                        rx,
                        opendyv_platform::AudioStreamFormat {
                            sample_rate: OPUS_SAMPLE_RATE,
                            channels: 1,
                            device_name: Some("private-device".into()),
                        },
                    ))
                },
                |_| -> std::result::Result<(FakeAudioPlayback, _), _> { unreachable!() },
            );
            audio.summary = Some(OutboundAudioSummary::new());
            let (_video, mut video_rx) = mpsc::channel(1);
            let (_input, mut input_rx) = mpsc::channel(1);
            run_managed_session_with_audio(
                &mut session,
                &FakeRunner::default(),
                &OverlayState::new(),
                Some("private-prompt".into()),
                None,
                audio,
                None,
                &mut video_rx,
                &mut input_rx,
                EventLoopConfig::default(),
                async {
                    peer.wait_until(wait, |o| o.audio.first().is_some_and(|a| a.frames >= 8)).await.unwrap();
                },
            )
            .await
            .unwrap();
            let observed = peer.observation();
            let decoded = &observed.audio[0];
            assert_eq!((decoded.frames, decoded.error_count), (8, 0));
            let text = logs.contents();
            let reports: Vec<_> = text.lines().filter(|line| line.contains("Outbound audio final")).collect();
            assert_eq!(reports.len(), 1, "{text}");
            let line = reports[0];
            let state = if amplitude == 0.0 { "silent" } else { "active" };
            assert!(line.contains(&format!("capture={state} negotiated_send=true")), "{line}");
            assert!(line.contains("captured_frames=8 ") && line.contains("encoded_packets=8 "), "{line}");
            assert!(line.contains(&format!("local_writes={} ", decoded.frames)), "{line}");
            assert!(line.contains("write_failures=1 "), "{line}");
            assert!(line.contains("local writes do not prove remote receipt"));
            for (field, expected, decoded_level) in [
                ("peak=", amplitude, decoded.last_peak_amplitude.unwrap()),
                ("rms=", amplitude / 2.0_f32.sqrt(), decoded.last_rms.unwrap()),
            ] {
                let value: f32 =
                    line.split_whitespace().find_map(|part| part.strip_prefix(field)).unwrap().parse().unwrap();
                assert!((value - expected).abs() < 0.0001, "{line}");
                assert!((value - decoded_level).abs() < if amplitude == 0.0 { 0.001 } else { 0.06 });
            }
            assert!(!text.contains("private-device"));
            assert!(!line.contains("private-prompt") && !line.contains("synthetic") && line.len() < 1024);
            assert!(observed.received.iter().all(|ev| matches!(ev, ClientEvent::InputTextAppend { .. })));
            peer.shutdown().await;
            server.shutdown().await;
        }
    }

    #[tokio::test]
    async fn outbound_audio_summary_wakes_on_idle_capture_without_bursting_or_losing_stall_at_stop() {
        let (server, peer, mut session) = connect_mock_lab(MockPeer::new()).await;
        let (_guard, logs) = LogCaptureGuard::start();
        let (_tx, rx) = mpsc::channel(1);
        let mic = MeasuredCapture(AudioCaptureDiagnostics::default());
        let mut audio = SessionAudio::disabled();
        let opener = tokio::spawn(async move {
            let format = opendyv_platform::AudioStreamFormat { sample_rate: 48_000, channels: 1, device_name: None };
            Some(Ok((AudioCaptureHandle::new(mic), rx, format)))
        });
        while !opener.is_finished() {
            tokio::task::yield_now().await;
        }
        audio.pending_capture = Some(opener);
        audio.summary =
            Some(OutboundAudioSummary { stall_after: tokio::time::Instant::now(), ..OutboundAudioSummary::new() });
        tokio::select! {
            biased;
            _ = audio.next_activity() => panic!("no input or summary due during installation"),
            _ = std::future::ready(()) => {}
        }
        assert!(audio.capture_open);
        audio.summary.as_mut().unwrap().next = tokio::time::Instant::now();
        let activity = tokio::time::timeout(Duration::from_secs(1), audio.next_activity()).await.unwrap();
        audio.handle_activity(&session, activity);
        assert!(logs.contents().contains("Outbound audio periodic capture=starting"));
        let summary = audio.summary.as_mut().unwrap();
        summary.next -= AUDIO_SUMMARY_PERIOD * 10;
        summary.stall_after = summary.next;
        let activity = tokio::time::timeout(Duration::from_secs(1), audio.next_activity()).await.unwrap();
        audio.handle_activity(&session, activity);
        assert!(tokio::time::timeout(Duration::from_millis(20), audio.next_activity()).await.is_err());
        let (_video, mut video_rx) = mpsc::channel(1);
        let (_input, mut input_rx) = mpsc::channel(1);
        run_managed_session_with_audio(
            &mut session,
            &FakeRunner::default(),
            &OverlayState::new(),
            None,
            None,
            audio,
            None,
            &mut video_rx,
            &mut input_rx,
            EventLoopConfig::default(),
            std::future::ready(()),
        )
        .await
        .unwrap();
        let text = logs.contents();
        assert_eq!(text.matches("Outbound audio ").count(), 3, "{text}");
        assert!(text.contains("Outbound audio periodic capture=stalled"), "{text}");
        assert!(text.contains("Outbound audio final capture=stalled"), "{text}");
        assert_eq!(text.matches("peak=none rms=none").count(), 3);
        peer.shutdown().await;
        server.shutdown().await;
    }

    #[tokio::test]
    async fn audio_teardown_counts_buffered_packets_and_cancels_the_pending_write() {
        let (server, peer, mut session) = connect_mock_lab(MockPeer::new()).await;
        let (_guard, logs) = LogCaptureGuard::start();
        let (tx, rx) = mpsc::channel(2);
        let mut pipeline = opendyv_platform::AudioCapturePipeline::new(48_000, 1).unwrap();
        for frame in pipeline.push_interleaved_f32(&[0.0; 1920]).unwrap() {
            tx.try_send(frame).unwrap();
        }
        let capture = MeasuredCapture(AudioCaptureDiagnostics { frames: pipeline.diagnostics(), ..Default::default() });
        let mut audio = SessionAudio::from_ready(Some(AudioCaptureHandle::new(capture)), rx, None);
        let AudioActivity::Frame(first) = audio.next_activity().await else { panic!("expected a frame") };
        audio.start_write(&session, first);
        audio.summary = Some(OutboundAudioSummary::new());
        audio.signal_stop();
        let (_input, mut input_rx) = mpsc::channel(1);
        let err = teardown_session(
            &mut session,
            &FakeRunner::default(),
            None,
            audio,
            &mut input_rx,
            None,
            &EventLoopConfig::default(),
            &mut PendingEvents::new(),
        )
        .await;
        assert!(err.is_none(), "{err:?}");
        let text = logs.contents();
        let line = text.lines().find(|line| line.contains("Outbound audio final")).unwrap();
        assert!(line.contains("encoded_packets=2 local_writes=0 "), "{line}");
        assert!(line.contains("channel_drops=1 ") && line.contains("canceled_writes=1 "), "{line}");
        assert_eq!(session.audio_send_diagnostics().canceled_writes, 1);
        peer.shutdown().await;
        assert!(peer.observation().audio.is_empty());
        server.shutdown().await;
    }

    #[tokio::test]
    async fn start_session_audio_degrades_gracefully_on_audio_unavailable() {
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
        let initial = session.audio_send_diagnostics();
        assert!(initial.enabled && initial.negotiated.send);
        assert_eq!(initial.successful_writes, 0);
        let inbound_audio = session.take_audio_receiver();
        assert!(inbound_audio.is_some());
        let clear_rx = session.audio_clear_watcher();

        let (_log_guard, log_buf) = LogCaptureGuard::start();
        let mut audio = start_session_audio_with(
            true,
            true,
            inbound_audio,
            clear_rx,
            None,
            |_cancel| -> std::result::Result<
                (FakeAudioCapture, mpsc::Receiver<EncodedAudioFrame>, opendyv_platform::AudioStreamFormat),
                PlatformError,
            > { Err(PlatformError::AudioUnavailable("no headless input device".into())) },
            |_cancel| -> std::result::Result<(FakeAudioPlayback, opendyv_platform::AudioStreamFormat), PlatformError> {
                Err(PlatformError::AudioUnavailable("no headless output device".into()))
            },
        );
        // Drive startup tasks to completion without blocking a session loop.
        assert!(matches!(audio.next_activity().await, AudioActivity::Idle));
        let logs = log_buf.contents();

        assert!(audio.capture.is_none());
        assert!(audio.playback.is_none());
        assert!(!audio.has_activity());
        assert!(logs.contains("Microphone audio capture unavailable"), "{logs}");
        assert!(logs.contains("Audio playback output unavailable"), "{logs}");
        audio.stop_and_join().await;
        session.close().await.unwrap();
        assert_eq!(session.audio_send_diagnostics(), initial);
        peer.shutdown().await;
        assert!(peer.observation().audio.is_empty());
        server.shutdown().await;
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
            None,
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
        audio_cap_tx.send(EncodedAudioFrame::new(opus_frame)).await.unwrap();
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
            Some(AudioPlaybackHandle::spawn(playback_sink, inbound_audio, session.audio_clear_watcher(), None)),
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
            assert_eq!(results[0].1[0].output.as_deref(), Some(CONFIRM_CONTINUED_OUTPUT));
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
            Some(AudioPlaybackHandle::spawn(playback_sink, inbound_audio, clear_rx, None)),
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
            audio_cap_tx.send(EncodedAudioFrame::new(packet.clone())).await.unwrap();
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
                None,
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
                Some(AudioPlaybackHandle::spawn(playback_sink, inbound_audio, session.audio_clear_watcher(), None)),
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
            Some(AudioPlaybackHandle::spawn(playback_sink, inbound_audio, session.audio_clear_watcher(), None)),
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
            audio_cap_tx.send(EncodedAudioFrame::new(opus_for_bg)).await.unwrap();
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
            Some(AudioPlaybackHandle::spawn(playback_sink, inbound_audio, clear_rx, None)),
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
            None,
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
            audio_cap_tx.send(EncodedAudioFrame::new(packet.clone())).await.unwrap();
        }

        // Keep `frame_rx` continuously saturated with ready video frames so a biased video-first
        // select would starve audio startup installation and frame forwarding.
        let (frame_tx, mut frame_rx) = mpsc::channel(2);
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
                    protect_epoch: 0,
                    fail_closed: None,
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
            None,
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
        assert!(audio_cap_tx.send(EncodedAudioFrame::new(opus_frame)).await.is_err());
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
            audio_cap_tx.send(EncodedAudioFrame::new(opus_frame.clone())).await.unwrap();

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

    #[tokio::test]
    async fn video_frames_flow_while_command_is_in_flight() {
        struct BlockingRunner {
            entered: Mutex<Option<oneshot::Sender<()>>>,
            release: Mutex<Option<oneshot::Receiver<()>>>,
        }
        impl CommandRunner for BlockingRunner {
            async fn execute_cancellable(
                &self,
                command_id: &str,
                _cmd: &CommandBody,
                _cancellation: Option<&watch::Receiver<bool>>,
            ) -> CommandExecutionResult {
                let entered = self.entered.lock().unwrap().take();
                if let Some(tx) = entered {
                    let _ = tx.send(());
                }
                let release = self.release.lock().unwrap().take();
                if let Some(rx) = release {
                    let _ = rx.await;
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

        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (mut session, _closed) = FakeSession::new(ev_rx);
        let mut sent_video = session.sent_video.subscribe();
        let (frames_tx, mut frame_rx) = mpsc::channel(2);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let runner = BlockingRunner { entered: Mutex::new(Some(entered_tx)), release: Mutex::new(Some(release_rx)) };

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![ready_update("busy-cmd", parse_dsl_line("sleep 1000").unwrap())],
            })
            .await
            .unwrap();

        let driver = tokio::spawn(async move {
            run_event_loop_with_config(
                &mut session,
                &runner,
                &OverlayState::new(),
                None,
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

        tokio::time::timeout(Duration::from_secs(2), entered_rx).await.unwrap().unwrap();
        frames_tx.send(numbered_frame(1)).await.unwrap();
        frames_tx.send(numbered_frame(2)).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), sent_video.wait_for(|ids| ids.as_slice() == [1, 2]))
            .await
            .expect("video frames must be sent while a command is still executing")
            .unwrap();

        let _ = release_tx.send(());
        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), driver).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn streaming_deltas_and_annotation_batches_do_not_starve_media() {
        let opus_frame = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.4, 1).unwrap().pop().unwrap();
        let (ev_tx, ev_rx) = mpsc::channel(64);
        let (mut session, _closed) = FakeSession::new(ev_rx);
        let mut sent_video = session.sent_video.subscribe();
        let mut audio_rx = session.audio_watcher();

        let (audio_cap_tx, audio_cap_rx) = mpsc::channel(8);
        let audio = SessionAudio::from_ready(
            Some(AudioCaptureHandle::new(FakeAudioCapture {
                stop_calls: Arc::new(AtomicUsize::new(0)),
                last_error: None,
            })),
            audio_cap_rx,
            None,
        );
        let (frames_tx, mut frame_rx) = mpsc::channel(2);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        // Pre-fill a burst of StreamingOnly deltas + a multi-command batch ahead of media frames.
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![stream_update(CommandUpdateOp::Begin, "stream-1")],
            })
            .await
            .unwrap();
        for seq in 2..=12 {
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(seq),
                    updates: vec![CommandUpdate {
                        append: Some("x".into()),
                        ..stream_update(CommandUpdateOp::Delta, "stream-1")
                    }],
                })
                .await
                .unwrap();
        }
        let batch_updates: Vec<_> = (0..6)
            .map(|i| ready_update(&format!("clear-{i}"), CommandBody::empty(CommandKind::ClearAnnotations)))
            .collect();
        ev_tx.send(ServerEvent::ComputerCommands { batch_seq: Some(13), updates: batch_updates }).await.unwrap();

        frames_tx.send(numbered_frame(7)).await.unwrap();
        audio_cap_tx.send(EncodedAudioFrame::new(opus_frame)).await.unwrap();

        let runner = FakeRunner::default();
        let overlay = OverlayState::new();
        let driver = tokio::spawn(async move {
            run_managed_session_with_audio(
                &mut session,
                &runner,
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

        tokio::time::timeout(Duration::from_secs(2), sent_video.wait_for(|ids| ids.contains(&7)))
            .await
            .expect("video frame starved behind streaming deltas/batch")
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), audio_rx.wait_for(|&count| count >= 1))
            .await
            .expect("audio frame starved behind streaming deltas/batch")
            .unwrap();

        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), driver).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn busy_command_does_not_starve_media_under_inbound_event_burst() {
        struct BlockingRunner {
            entered: Mutex<Option<oneshot::Sender<()>>>,
            release: Mutex<Option<oneshot::Receiver<()>>>,
        }
        impl CommandRunner for BlockingRunner {
            async fn execute_cancellable(
                &self,
                command_id: &str,
                _cmd: &CommandBody,
                _cancellation: Option<&watch::Receiver<bool>>,
            ) -> CommandExecutionResult {
                let entered = self.entered.lock().unwrap().take();
                if let Some(tx) = entered {
                    let _ = tx.send(());
                }
                let release = self.release.lock().unwrap().take();
                if let Some(rx) = release {
                    let _ = rx.await;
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
        let (ev_tx, ev_rx) = mpsc::channel(128);
        let (mut session, _closed) = FakeSession::new(ev_rx);
        let mut sent_video = session.sent_video.subscribe();
        let mut audio_rx = session.audio_watcher();

        let (audio_cap_tx, audio_cap_rx) = mpsc::channel(8);
        let audio = SessionAudio::from_ready(
            Some(AudioCaptureHandle::new(FakeAudioCapture {
                stop_calls: Arc::new(AtomicUsize::new(0)),
                last_error: None,
            })),
            audio_cap_rx,
            None,
        );
        let (frames_tx, mut frame_rx) = mpsc::channel(2);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let (entered_tx, entered_rx) = oneshot::channel();
        let (release_tx, release_rx) = oneshot::channel();
        let runner = BlockingRunner { entered: Mutex::new(Some(entered_tx)), release: Mutex::new(Some(release_rx)) };

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![ready_update("busy-cmd", parse_dsl_line("sleep 1000").unwrap())],
            })
            .await
            .unwrap();

        let driver = tokio::spawn(async move {
            run_managed_session_with_audio(
                &mut session,
                &runner,
                &OverlayState::new(),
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

        tokio::time::timeout(Duration::from_secs(2), entered_rx).await.unwrap().unwrap();

        // Keep inbound events continuously ready while the command is blocked, so a biased select
        // without pumping media after `receive` would starve both video and audio.
        let flood_stop = Arc::new(AtomicBool::new(false));
        let flood_stop_bg = Arc::clone(&flood_stop);
        let flood = tokio::spawn(async move {
            let mut seq = 2u64;
            let _ = ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(seq),
                    updates: vec![stream_update(CommandUpdateOp::Begin, "busy-stream")],
                })
                .await;
            while !flood_stop_bg.load(Ordering::Acquire) {
                seq += 1;
                if ev_tx
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(seq),
                        updates: vec![CommandUpdate {
                            append: Some("x".into()),
                            ..stream_update(CommandUpdateOp::Delta, "busy-stream")
                        }],
                    })
                    .await
                    .is_err()
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        });

        frames_tx.send(numbered_frame(9)).await.unwrap();
        audio_cap_tx.send(EncodedAudioFrame::new(opus_frame)).await.unwrap();

        tokio::time::timeout(Duration::from_secs(2), sent_video.wait_for(|ids| ids.contains(&9)))
            .await
            .expect("video frame starved during busy command under inbound event burst")
            .unwrap();
        tokio::time::timeout(Duration::from_secs(2), audio_rx.wait_for(|&count| count >= 1))
            .await
            .expect("audio frame starved during busy command under inbound event burst")
            .unwrap();

        flood_stop.store(true, Ordering::Release);
        let _ = flood.await;
        let _ = release_tx.send(());
        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), driver).await.unwrap().unwrap().unwrap();
    }

    #[tokio::test]
    async fn batch_report_backpressure_does_not_drop_microphone_audio_or_block_shutdown() {
        let opus_frame = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.4, 1).unwrap().pop().unwrap();
        let (ev_tx, ev_rx) = mpsc::channel(8);
        let (mut session, _closed) = FakeSession::new(ev_rx);
        let (result_release_tx, result_gate) = oneshot::channel();
        *session.result_gate.lock().unwrap() = Some(result_gate);
        let mut results_rx = session.results_watcher();
        let mut audio_rx = session.audio_watcher();

        let (audio_cap_tx, audio_cap_rx) = mpsc::channel(4);
        let audio = SessionAudio::from_ready(
            Some(AudioCaptureHandle::new(FakeAudioCapture {
                stop_calls: Arc::new(AtomicUsize::new(0)),
                last_error: None,
            })),
            audio_cap_rx,
            None,
        );
        let (_frames_tx, mut frame_rx) = mpsc::channel(2);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![ready_update("ann-1", CommandBody::empty(CommandKind::ClearAnnotations))],
            })
            .await
            .unwrap();

        let runner = FakeRunner::default();
        let overlay = OverlayState::new();
        let driver = tokio::spawn(async move {
            run_managed_session_with_audio(
                &mut session,
                &runner,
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

        // Wait until `send_batch_reports` is actively blocked on `result_gate`.
        tokio::time::timeout(Duration::from_secs(2), results_rx.wait_for(|&n| n >= 1)).await.unwrap().unwrap();

        // Feed more frames than the channel capacity (4) while `send_batch_reports` is stalled.
        let mut channel_drops = 0usize;
        for _ in 0..8 {
            if audio_cap_tx.try_send(EncodedAudioFrame::new(opus_frame.clone())).is_err() {
                channel_drops += 1;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let sent_during_backpressure = matches!(
            tokio::time::timeout(Duration::from_millis(500), audio_rx.wait_for(|&count| count >= 8)).await,
            Ok(Ok(_))
        );
        assert_eq!(channel_drops, 0, "stalled send_batch_reports overflowed capture_rx ({channel_drops} drops)");
        assert!(
            sent_during_backpressure,
            "microphone audio stalled during send_batch_reports (sent={})",
            *audio_rx.borrow()
        );

        // Verify local shutdown interrupts a stalled non-exiting `send_batch_reports` without releasing the gate.
        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), driver)
            .await
            .expect("shutdown hung while send_batch_reports was stalled")
            .unwrap()
            .unwrap();
        assert!(result_release_tx.is_closed());
    }

    #[tokio::test]
    async fn single_command_batch_burst_does_not_starve_microphone_audio() {
        let opus_frame = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.4, 1).unwrap().pop().unwrap();
        let (ev_tx, ev_rx) = mpsc::channel(64);
        let (mut session, _closed) = FakeSession::new(ev_rx);
        let writes = Arc::clone(&session.audio_result_order);
        let mut results_rx = session.results_watcher();
        let mut audio_rx = session.audio_watcher();

        let (audio_cap_tx, audio_cap_rx) = mpsc::channel(8);
        let audio = SessionAudio::from_ready(
            Some(AudioCaptureHandle::new(FakeAudioCapture {
                stop_calls: Arc::new(AtomicUsize::new(0)),
                last_error: None,
            })),
            audio_cap_rx,
            None,
        );
        let (_frames_tx, mut frame_rx) = mpsc::channel(2);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        // Pre-fill 24 single-command ReadyBatches and 4 ready audio frames so `biased; select!`
        // always sees `next_event` ready; without pumping media per batch, all 24 results would
        // be written before the first audio frame.
        for seq in 1..=24 {
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(seq),
                    updates: vec![ready_update(
                        &format!("cmd-{seq}"),
                        CommandBody::empty(CommandKind::ClearAnnotations),
                    )],
                })
                .await
                .unwrap();
        }
        for _ in 0..4 {
            audio_cap_tx.send(EncodedAudioFrame::new(opus_frame.clone())).await.unwrap();
        }

        let runner = FakeRunner::default();
        let overlay = OverlayState::new();
        let driver = tokio::spawn(async move {
            run_managed_session_with_audio(
                &mut session,
                &runner,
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

        tokio::time::timeout(Duration::from_secs(2), results_rx.wait_for(|&count| count >= 24)).await.unwrap().unwrap();
        tokio::time::timeout(Duration::from_secs(2), audio_rx.wait_for(|&count| count >= 4)).await.unwrap().unwrap();
        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), driver).await.unwrap().unwrap().unwrap();

        let log = writes.lock().unwrap();
        let first_audio = log.iter().position(|&kind| kind == "audio").expect("audio must be written");
        let last_result = log.iter().rposition(|&kind| kind == "result").expect("results must be written");
        assert!(
            first_audio < last_result,
            "single-command batch burst starved audio until after all 24 batches: {log:?}"
        );
    }

    #[tokio::test]
    async fn stdin_send_backpressure_does_not_starve_microphone_audio() {
        let opus_frame = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.4, 1).unwrap().pop().unwrap();
        let (_ev_tx, ev_rx) = mpsc::channel(8);
        let (mut session, _closed) = FakeSession::new(ev_rx);
        let (event_release_tx, event_gate) = oneshot::channel();
        *session.event_send_release_rx.lock().unwrap() = Some(event_gate);
        let mut events_rx = session.events_watcher();
        let mut audio_rx = session.audio_watcher();

        let (audio_cap_tx, audio_cap_rx) = mpsc::channel(8);
        let audio = SessionAudio::from_ready(
            Some(AudioCaptureHandle::new(FakeAudioCapture {
                stop_calls: Arc::new(AtomicUsize::new(0)),
                last_error: None,
            })),
            audio_cap_rx,
            None,
        );
        let (_frames_tx, mut frame_rx) = mpsc::channel(2);
        let (stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let runner = FakeRunner::default();
        let overlay = OverlayState::new();
        let driver = tokio::spawn(async move {
            run_managed_session_with_audio(
                &mut session,
                &runner,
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

        stdin_tx.send(StdinLine::now("/clear")).await.unwrap();
        tokio::time::timeout(Duration::from_secs(2), events_rx.wait_for(|&n| n >= 1)).await.unwrap().unwrap();

        for _ in 0..4 {
            audio_cap_tx.send(EncodedAudioFrame::new(opus_frame.clone())).await.unwrap();
        }
        let res = matches!(
            tokio::time::timeout(Duration::from_millis(500), audio_rx.wait_for(|&count| count >= 4)).await,
            Ok(Ok(_))
        );
        drop(event_release_tx);
        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), driver)
            .await
            .expect("driver shutdown timed out")
            .unwrap()
            .unwrap();
        assert!(res, "stdin DataChannel backpressure starved microphone audio (sent={}/4)", *audio_rx.borrow());
    }

    #[tokio::test]
    async fn control_event_burst_does_not_starve_microphone_audio() {
        let opus_frame = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.4, 1).unwrap().pop().unwrap();
        let (ev_tx, ev_rx) = mpsc::channel(64);
        let (mut session, _closed) = FakeSession::new(ev_rx);
        let mut audio_rx = session.audio_watcher();

        let (audio_cap_tx, audio_cap_rx) = mpsc::channel(8);
        let audio = SessionAudio::from_ready(
            Some(AudioCaptureHandle::new(FakeAudioCapture {
                stop_calls: Arc::new(AtomicUsize::new(0)),
                last_error: None,
            })),
            audio_cap_rx,
            None,
        );
        let (_frames_tx, mut frame_rx) = mpsc::channel(2);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let flood_stop = Arc::new(AtomicBool::new(false));
        let flood_stop_bg = Arc::clone(&flood_stop);
        let flood = tokio::spawn(async move {
            while !flood_stop_bg.load(Ordering::Acquire) {
                if ev_tx.send(ServerEvent::ComputerLabelUpdated { label_id: None, title: None }).await.is_err() {
                    break;
                }
                tokio::task::yield_now().await;
            }
        });

        let runner = FakeRunner::default();
        let overlay = OverlayState::new();
        let driver = tokio::spawn(async move {
            run_managed_session_with_audio(
                &mut session,
                &runner,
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

        tokio::time::sleep(Duration::from_millis(10)).await;
        for _ in 0..4 {
            audio_cap_tx.send(EncodedAudioFrame::new(opus_frame.clone())).await.unwrap();
        }
        let res = matches!(
            tokio::time::timeout(Duration::from_millis(500), audio_rx.wait_for(|&count| count >= 4)).await,
            Ok(Ok(_))
        );
        flood_stop.store(true, Ordering::Release);
        let _ = flood.await;
        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), driver)
            .await
            .expect("driver shutdown timed out")
            .unwrap()
            .unwrap();
        assert!(res, "control event burst starved microphone audio (sent={}/4)", *audio_rx.borrow());
    }

    #[tokio::test]
    async fn outbound_audio_summary_distinguishes_privacy_mute_gaps_and_webrtc_rtp_stats() {
        use opendyv_platform::{
            AudioCapturePipeline, OPUS_FRAME_INTERLEAVED_SAMPLES, OPUS_FRAME_SAMPLES_PER_CHANNEL, OPUS_SAMPLE_RATE,
            PolicyEdit, PolicyOrigin, PrivacyPolicyHandle, Shield,
        };

        let (server, peer, mut session) = connect_mock_lab(MockPeer::new()).await;
        let (_guard, logs) = LogCaptureGuard::start();
        let policy = PrivacyPolicyHandle::default();
        policy.update(PolicyEdit::SetShield(Shield::MuteMicOnCurtain, true), PolicyOrigin::Session).unwrap();

        let mut pipeline = AudioCapturePipeline::new(OPUS_SAMPLE_RATE, 1).unwrap();
        let tone: Vec<f32> = (0..OPUS_FRAME_SAMPLES_PER_CHANNEL * 4)
            .map(|i| 0.5 * (std::f32::consts::TAU * 440.0 * i as f32 / OPUS_SAMPLE_RATE as f32).sin())
            .collect();
        let mut encoded = pipeline.push_interleaved_f32(&tone).unwrap();
        assert_eq!(encoded.len(), 4);
        encoded[1].prev_dropped_packets = 2;

        let (tx, rx) = mpsc::channel(8);
        // Frame 0 & Frame 1 (with gap=2): admitted before curtain.
        tx.try_send(encoded[0].clone()).unwrap();
        tx.try_send(encoded[1].clone()).unwrap();

        let mic = MeasuredCapture(AudioCaptureDiagnostics {
            callbacks: 6,
            last_callback_age: Some(Duration::from_millis(10)),
            input_sample_frames: (OPUS_FRAME_INTERLEAVED_SAMPLES * 3) as u64,
            privacy_discards: 2,
            frames: pipeline.diagnostics(),
            ..Default::default()
        });
        let mut audio = SessionAudio::from_ready(Some(AudioCaptureHandle::new(mic)), rx, None);
        audio.privacy = Some(policy.clone());
        audio.summary = Some(OutboundAudioSummary::new());

        let (_video, mut video_rx) = mpsc::channel(1);
        let (_input, mut input_rx) = mpsc::channel(1);
        let blocked_frame = encoded[2].clone();
        let resumed_frame = encoded[3].clone();
        let peer_bg = peer.clone();
        run_managed_session_with_audio(
            &mut session,
            &FakeRunner::default(),
            &OverlayState::new(),
            None,
            None,
            audio,
            None,
            &mut video_rx,
            &mut input_rx,
            EventLoopConfig::default(),
            async move {
                // Wait for the two pre-curtain frames to reach MockPeer.
                peer_bg
                    .wait_until(Duration::from_secs(10), |o| o.audio.first().is_some_and(|a| a.frames >= 2))
                    .await
                    .unwrap();
                // Raise curtain and enqueue a blocked frame, then lower curtain and enqueue a fresh frame.
                policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
                let mut blocked = blocked_frame;
                blocked.captured_at = Instant::now();
                tx.send(blocked).await.unwrap();
                // Yield briefly so the blocked frame is consumed while curtain is up (or stays pre-resume).
                tokio::time::sleep(Duration::from_millis(15)).await;
                policy.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();
                let mut resumed = resumed_frame;
                resumed.captured_at = Instant::now() + Duration::from_millis(1);
                tx.send(resumed).await.unwrap();
                peer_bg
                    .wait_until(Duration::from_secs(10), |o| o.audio.first().is_some_and(|a| a.frames >= 3))
                    .await
                    .unwrap();
            },
        )
        .await
        .unwrap();

        let observed = peer.observation();
        let decoded = &observed.audio[0];
        assert_eq!((decoded.frames, decoded.error_count), (3, 0));
        let text = logs.contents();
        let line = text.lines().find(|l| l.contains("Outbound audio final")).expect("expected final audio summary");
        assert!(line.contains("local_writes=3 "), "{line}");
        assert!(line.contains("privacy_chunk_discards=2 "), "{line}");
        assert!(line.contains("privacy_frame_discards=1 "), "{line}");
        assert!(line.contains("gap_events=1 gap_packets=2 "), "{line}");
        assert!(line.contains("rtp_packets=3 "), "{line}");
        assert!(!line.contains("rtp_bytes=0 ") && !line.contains("rtp_bytes=none "), "{line}");
        assert!(line.contains("rtp_retransmits=0 "), "{line}");
        assert!(
            line.contains("rtcp_rr=")
                && line.contains("rtcp_lost=")
                && line.contains("rtcp_frac_lost=")
                && line.contains("rtcp_nacks="),
            "{line}"
        );
        assert!(line.contains("local writes do not prove remote receipt"), "{line}");
        assert!(line.len() < 1024, "summary line too long ({}): {line}", line.len());

        // Also verify periodic summary reports `capture=privacy-muted` instead of `capture=stalled`
        // when callbacks keep arriving and privacy discards advance without new encoded frames.
        let mut muted_summary = OutboundAudioSummary::new();
        muted_summary.previous_frames = 4;
        muted_summary.stall_after = tokio::time::Instant::now() - Duration::from_secs(1);
        let (_guard2, logs2) = LogCaptureGuard::start();
        muted_summary.emit(
            AudioSendDiagnostics {
                enabled: true,
                negotiated: opendyv_transceiver::NegotiatedAudio { send: true, recv: true },
                ..Default::default()
            },
            Some(AudioCaptureDiagnostics {
                callbacks: 100,
                last_callback_age: Some(Duration::from_millis(20)),
                privacy_discards: 25,
                frames: opendyv_platform::AudioFrameDiagnostics { captured_frames: 4, ..Default::default() },
                ..Default::default()
            }),
            0,
            None,
            CaptureStatus::Open,
        );
        let muted_line = logs2.contents();
        assert!(
            muted_line.contains("Outbound audio periodic capture=privacy-muted "),
            "expected privacy-muted state, got: {muted_line}"
        );
        assert!(muted_line.contains("privacy_chunk_discards=25 "), "{muted_line}");
        assert!(muted_line.contains("rtp_retransmits=none "), "{muted_line}");
        assert!(muted_line.contains("rtcp_frac_lost=none "), "{muted_line}");

        peer.shutdown().await;
        server.shutdown().await;
    }

    #[tokio::test]
    async fn blocked_nack_and_audio_clear_do_not_wedge_controls_or_starve_audio() {
        let opus_frame = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.25, 1).unwrap().pop().unwrap();

        // 1. Blocked NACK during an active command must not wedge microphone audio or safety/Stop controls.
        {
            let (ev_tx, ev_rx) = mpsc::channel(32);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let (_nack_release_tx, nack_gate_rx) = oneshot::channel();
            *session.nack_gate.lock().unwrap() = Some(nack_gate_rx);
            let mut nacks_rx = session.nacks_watcher();
            let mut audio_rx = session.audio_watcher();
            let mut results_rx = session.results_watcher();

            let (audio_cap_tx, audio_cap_rx) = mpsc::channel(8);
            let audio = SessionAudio::from_ready(
                Some(AudioCaptureHandle::new(FakeAudioCapture {
                    stop_calls: Arc::new(AtomicUsize::new(0)),
                    last_error: None,
                })),
                audio_cap_rx,
                None,
            );
            let (_frame_tx, mut frame_rx) = mpsc::channel(4);
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(8);
            let executor = FakeRunner::default();
            let overlay = OverlayState::new();

            // Start a long Sleep command so BusySession::drive handles inbound events.
            ev_tx
                .send(ServerEvent::ComputerCommands {
                    batch_seq: Some(1),
                    updates: vec![ready_update("sleep-1", parse_dsl_line("sleep 5000").unwrap())],
                })
                .await
                .unwrap();

            let opus_bg = opus_frame.clone();
            let ev_bg = ev_tx.clone();
            let driver = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(20)).await;
                // Trigger a rejected out-of-order batch whose NACK stalls on DataChannel backpressure.
                ev_bg
                    .send(ServerEvent::ComputerCommands {
                        batch_seq: Some(1),
                        updates: vec![ready_update("dup-1", parse_dsl_line("click").unwrap())],
                    })
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(2), nacks_rx.wait_for(|&n| n >= 1))
                    .await
                    .expect("rejected batch should start NACK write")
                    .unwrap();

                // While the NACK is still blocked, microphone frames must keep flowing.
                for _ in 0..4 {
                    audio_cap_tx.send(EncodedAudioFrame::new(opus_bg.clone())).await.unwrap();
                }
                tokio::time::timeout(Duration::from_secs(2), audio_rx.wait_for(|&n| n >= 4))
                    .await
                    .expect("blocked NACK must not starve microphone audio")
                    .unwrap();

                // While the NACK is still blocked, a safety denial must cancel the active command immediately.
                ev_bg
                    .send(ServerEvent::ComputerSafetyFinished {
                        check_id: Some("safety-1".into()),
                        outcome: SafetyOutcome::Blocked,
                        explanation: Some("blocked while nack stalled".into()),
                    })
                    .await
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(2), results_rx.wait_for(|&n| n >= 1))
                    .await
                    .expect("blocked NACK must not wedge safety denial")
                    .unwrap();

                // SessionClosed must still end the session immediately while NACK remains blocked.
                ev_bg
                    .send(ServerEvent::SessionClosed { reason: Some(CloseReason::ServerClosed), message: None })
                    .await
                    .unwrap();
            });

            tokio::time::timeout(
                Duration::from_secs(5),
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
                ),
            )
            .await
            .expect("session wedged on blocked NACK")
            .unwrap();
            driver.await.unwrap();
            let sent = session.sent_results.lock().unwrap();
            assert_eq!(sent.len(), 1);
            assert!(
                sent[0].1[0].error.as_deref().is_some_and(|e| e.contains("safety")),
                "expected safety cancellation, got {:?}",
                sent[0].1
            );
        }

        // 2. Blocked `/audio-clear` during interactive confirmation must not wedge audio or `/quit`.
        {
            let (ev_tx, ev_rx) = mpsc::channel(32);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let (_clear_release_tx, clear_gate_rx) = oneshot::channel();
            *session.event_send_release_rx.lock().unwrap() = Some(clear_gate_rx);
            let mut events_rx = session.events_watcher();
            let mut audio_rx = session.audio_watcher();

            let (audio_cap_tx, audio_cap_rx) = mpsc::channel(8);
            let audio = SessionAudio::from_ready(
                Some(AudioCaptureHandle::new(FakeAudioCapture {
                    stop_calls: Arc::new(AtomicUsize::new(0)),
                    last_error: None,
                })),
                audio_cap_rx,
                None,
            );
            let (_frame_tx, mut frame_rx) = mpsc::channel(4);
            let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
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
                    updates: vec![ready_update("confirm-1", parse_dsl_line("confirm Proceed?").unwrap())],
                })
                .await
                .unwrap();

            let opus_bg = opus_frame.clone();
            let driver = tokio::spawn(async move {
                let _challenge = tokio::time::timeout(Duration::from_secs(2), confirm_obs_rx.recv())
                    .await
                    .expect("timed out waiting for confirm prompt")
                    .expect("confirm observer closed");

                stdin_tx.send(StdinLine::now("/audio-clear")).await.unwrap();
                tokio::time::timeout(Duration::from_secs(2), events_rx.wait_for(|&n| n >= 1))
                    .await
                    .expect("expected /audio-clear write to start")
                    .unwrap();

                // While `/audio-clear` is blocked on DataChannel backpressure, audio must keep flowing.
                for _ in 0..4 {
                    audio_cap_tx.send(EncodedAudioFrame::new(opus_bg.clone())).await.unwrap();
                }
                tokio::time::timeout(Duration::from_secs(2), audio_rx.wait_for(|&n| n >= 4))
                    .await
                    .expect("blocked /audio-clear must not starve microphone audio")
                    .unwrap();

                // `/quit` must still be processed immediately without waiting for `/audio-clear`.
                stdin_tx.send(StdinLine::now("/quit")).await.unwrap();
            });

            tokio::time::timeout(
                Duration::from_secs(5),
                run_managed_session_with_audio(
                    &mut session,
                    &FakeRunner::default(),
                    &OverlayState::new(),
                    None,
                    None,
                    audio,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    config,
                    std::future::pending(),
                ),
            )
            .await
            .expect("session wedged on blocked /audio-clear")
            .unwrap();
            driver.await.unwrap();
            assert_eq!(session.audio_clear_epoch(), 1);
        }

        // 3. Blocked `/audio-clear` during startup must not block reaching Connected, prompt send,
        //    microphone audio, or `/quit`.
        {
            let (_ev_tx, ev_rx) = mpsc::channel(8);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let (_clear_release_tx, clear_gate_rx) = oneshot::channel();
            *session.event_send_release_rx.lock().unwrap() = Some(clear_gate_rx);
            let mut events_rx = session.events_watcher();
            let mut audio_rx = session.audio_watcher();

            let (frames_tx, mut frame_rx) = mpsc::channel(4);
            let (capture, finished) = spawn_slow_capture_probe(frames_tx.clone()).await;
            let first_frame = frame_rx.recv().await.unwrap();

            let (audio_cap_tx, audio_cap_rx) = mpsc::channel(8);
            let audio = SessionAudio::from_ready(
                Some(AudioCaptureHandle::new(FakeAudioCapture {
                    stop_calls: Arc::new(AtomicUsize::new(0)),
                    last_error: None,
                })),
                audio_cap_rx,
                None,
            );
            let (stdin_tx, mut stdin_rx) = mpsc::channel(8);
            let (connected_tx, connected_rx) = oneshot::channel();
            let connected_slot = Arc::new(Mutex::new(Some(connected_tx)));
            let connected_obs = Arc::clone(&connected_slot);
            let config = EventLoopConfig {
                observe: Some(Arc::new(move |ev| {
                    if matches!(ev, SessionEvent::Connected)
                        && let Some(tx) = connected_obs.lock().unwrap().take()
                    {
                        let _ = tx.send(());
                    }
                })),
                ..EventLoopConfig::default()
            };

            let opus_bg = opus_frame.clone();
            let driver = tokio::spawn(async move {
                // Issue `/audio-clear` during startup before the first video frame arrives.
                stdin_tx.send(StdinLine::now("/audio-clear")).await.unwrap();
                tokio::time::timeout(Duration::from_secs(2), events_rx.wait_for(|&n| n >= 1))
                    .await
                    .expect("startup /audio-clear write should begin")
                    .unwrap();

                // Deliver the first video frame while `/audio-clear` remains blocked; startup must
                // still finish, send the initial prompt, and emit SessionEvent::Connected.
                frames_tx.send(first_frame).await.unwrap();
                tokio::time::timeout(Duration::from_secs(2), connected_rx)
                    .await
                    .expect("blocked startup /audio-clear must not prevent Connected")
                    .unwrap();

                // While `/audio-clear` is still blocked, microphone audio keeps flowing.
                for _ in 0..4 {
                    audio_cap_tx.send(EncodedAudioFrame::new(opus_bg.clone())).await.unwrap();
                }
                tokio::time::timeout(Duration::from_secs(2), audio_rx.wait_for(|&n| n >= 4))
                    .await
                    .expect("blocked startup /audio-clear must not starve microphone audio")
                    .unwrap();

                // `/quit` exits cleanly while `/audio-clear` stays blocked.
                stdin_tx.send(StdinLine::now("/quit")).await.unwrap();
            });

            tokio::time::timeout(
                Duration::from_secs(5),
                run_managed_session_with_audio(
                    &mut session,
                    &FakeRunner::default(),
                    &OverlayState::new(),
                    Some("hello".into()),
                    Some(capture),
                    audio,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    config,
                    std::future::pending(),
                ),
            )
            .await
            .expect("session wedged on blocked startup /audio-clear")
            .unwrap();
            driver.await.unwrap();
            assert_eq!(*session.sent_texts.lock().unwrap(), vec!["hello"]);
            assert_eq!(session.audio_clear_epoch(), 1);
            assert!(finished.load(Ordering::Acquire));
        }
    }

    #[tokio::test]
    async fn startup_server_event_preserves_first_video_write_success_and_failure() {
        let opus_frame = opendyv_lab::mock::encode_synthetic_opus_tone(440.0, 0.25, 1).unwrap().pop().unwrap();

        // 1. A server event arriving alongside the only video frame during startup must not
        //    consume VideoActivity::Written before the startup loop observes it.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            let mut audio_rx = session.audio_watcher();
            let (frames_tx, mut frame_rx) = mpsc::channel(4);
            let (capture, finished) = spawn_slow_capture_probe(frames_tx.clone()).await;
            let first_frame = frame_rx.recv().await.unwrap();

            let (audio_cap_tx, audio_cap_rx) = mpsc::channel(4);
            audio_cap_tx.send(EncodedAudioFrame::new(opus_frame.clone())).await.unwrap();
            let audio = SessionAudio::from_ready(
                Some(AudioCaptureHandle::new(FakeAudioCapture {
                    stop_calls: Arc::new(AtomicUsize::new(0)),
                    last_error: None,
                })),
                audio_cap_rx,
                None,
            );
            let (stdin_tx, mut stdin_rx) = mpsc::channel(4);
            let (connected_tx, connected_rx) = oneshot::channel();
            let connected_slot = Arc::new(Mutex::new(Some(connected_tx)));
            let connected_obs = Arc::clone(&connected_slot);
            let config = EventLoopConfig {
                observe: Some(Arc::new(move |ev| {
                    if matches!(ev, SessionEvent::Connected)
                        && let Some(tx) = connected_obs.lock().unwrap().take()
                    {
                        let _ = tx.send(());
                    }
                })),
                ..EventLoopConfig::default()
            };

            // Queue both a startup server event and the single first video frame before starting.
            ev_tx.send(ServerEvent::ComputerLabelUpdated { label_id: None, title: Some("init".into()) }).await.unwrap();
            frames_tx.send(first_frame).await.unwrap();

            let driver = tokio::spawn(async move {
                tokio::time::timeout(Duration::from_secs(2), connected_rx)
                    .await
                    .expect("startup event must not swallow the first video frame completion")
                    .unwrap();
                tokio::time::timeout(Duration::from_secs(2), audio_rx.wait_for(|&n| n >= 1))
                    .await
                    .expect("startup audio pump must still deliver queued audio")
                    .unwrap();
                stdin_tx.send(StdinLine::now("/quit")).await.unwrap();
            });

            tokio::time::timeout(
                Duration::from_secs(5),
                run_managed_session_with_audio(
                    &mut session,
                    &FakeRunner::default(),
                    &OverlayState::new(),
                    Some("hello".into()),
                    Some(capture),
                    audio,
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    config,
                    std::future::pending(),
                ),
            )
            .await
            .expect("session stalled waiting for a second video frame")
            .unwrap();
            driver.await.unwrap();
            assert_eq!(*session.sent_texts.lock().unwrap(), vec!["hello"]);
            assert!(finished.load(Ordering::Acquire));
        }

        // 2. When the first video write fails while a startup server event is queued, startup must
        //    still fail and suppress the initial prompt.
        {
            let (ev_tx, ev_rx) = mpsc::channel(8);
            let (mut session, _closed_tx) = FakeSession::new(ev_rx);
            session.fail_first_frame = true;
            let (frames_tx, mut frame_rx) = mpsc::channel(4);
            let (capture, finished) = spawn_slow_capture_probe(frames_tx.clone()).await;
            let first_frame = frame_rx.recv().await.unwrap();
            let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);

            ev_tx.send(ServerEvent::ComputerLabelUpdated { label_id: None, title: Some("init".into()) }).await.unwrap();
            frames_tx.send(first_frame).await.unwrap();

            let err = tokio::time::timeout(
                Duration::from_secs(5),
                run_managed_session(
                    &mut session,
                    &FakeRunner::default(),
                    &OverlayState::new(),
                    Some("must-not-send".into()),
                    Some(capture),
                    None,
                    &mut frame_rx,
                    &mut stdin_rx,
                    EventLoopConfig::default(),
                    std::future::pending(),
                ),
            )
            .await
            .expect("failed first video write must abort startup promptly")
            .unwrap_err();
            assert!(err.to_string().contains("failed to send the first video frame"), "{err:#}");
            assert!(session.sent_texts.lock().unwrap().is_empty(), "initial prompt must not send after video failure");
            assert!(finished.load(Ordering::Acquire));
        }
    }

    #[tokio::test]
    async fn safety_denial_during_stalled_send_releases_held_inputs_immediately() {
        let (ev_tx, ev_rx) = mpsc::channel(16);
        let (mut session, _closed_tx) = FakeSession::new(ev_rx);
        let (result_release_tx, result_gate_rx) = oneshot::channel();
        *session.result_gate.lock().unwrap() = Some(result_gate_rx);
        let mut results_rx = session.results_watcher();

        let (_frame_tx, mut frame_rx) = mpsc::channel(4);
        let (_stdin_tx, mut stdin_rx) = mpsc::channel(4);
        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();

        let runner = Arc::new(FakeRunner::default());
        let runner_ref = Arc::clone(&runner);
        struct SharedFakeRunner(Arc<FakeRunner>);
        impl CommandRunner for SharedFakeRunner {
            async fn execute_cancellable(
                &self,
                id: &str,
                cmd: &CommandBody,
                cancel: Option<&watch::Receiver<bool>>,
            ) -> CommandExecutionResult {
                self.0.execute_cancellable(id, cmd, cancel).await
            }
            async fn execute_confirmable(
                &self,
                id: &str,
                cmd: &CommandBody,
                cancel: Option<&watch::Receiver<bool>>,
                approvals: &[InputApproval],
            ) -> InputOutcome {
                self.0.execute_confirmable(id, cmd, cancel, approvals).await
            }
            async fn cancel_owned_input(&self) {
                self.0.cancel_owned_input().await;
            }
            async fn release_all(&self) -> std::result::Result<(), PlatformError> {
                self.0.release_all().await
            }
            async fn shutdown(&self) -> std::result::Result<(), PlatformError> {
                self.0.shutdown().await
            }
        }

        // Batch 1 holds a modifier key; its result send stalls on `result_gate`.
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(1),
                updates: vec![ready_update("hold-1", parse_dsl_line("hold shift").unwrap())],
            })
            .await
            .unwrap();

        let overlay = OverlayState::new();
        let driver = tokio::spawn(async move {
            let shared = SharedFakeRunner(runner_ref);
            run_managed_session(
                &mut session,
                &shared,
                &overlay,
                None,
                None,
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

        // Wait until `send_batch_reports_driving` is actively blocked on `result_gate`.
        tokio::time::timeout(Duration::from_secs(2), results_rx.wait_for(|&n| n >= 1)).await.unwrap().unwrap();
        assert_eq!(runner.release_calls.load(Ordering::SeqCst), 0);

        // Queue a follow-up batch and a safety denial while the result send is still stalled.
        ev_tx
            .send(ServerEvent::ComputerCommands {
                batch_seq: Some(2),
                updates: vec![ready_update("click-2", parse_dsl_line("click").unwrap())],
            })
            .await
            .unwrap();
        ev_tx
            .send(ServerEvent::ComputerSafetyFinished {
                check_id: Some("safety-send".into()),
                outcome: SafetyOutcome::Blocked,
                explanation: Some("blocked during result send".into()),
            })
            .await
            .unwrap();

        // Held inputs must be released immediately while `result_gate` is still held.
        let released = tokio::time::timeout(Duration::from_secs(2), async {
            while runner.release_calls.load(Ordering::SeqCst) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(released.is_ok(), "safety denial during stalled send did not release held inputs promptly");

        // Now release the send gate and verify the queued batch was suppressed.
        let _ = result_release_tx.send(());
        tokio::time::sleep(Duration::from_millis(30)).await;
        let _ = shutdown_tx.send(());
        tokio::time::timeout(Duration::from_secs(2), driver).await.unwrap().unwrap().unwrap();

        let executed = runner.executed.lock().unwrap();
        assert_eq!(&*executed, &[CommandKind::Hold], "queued click must be suppressed after safety denial");
    }
}
