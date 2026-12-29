#[cfg(target_os = "linux")]
mod fork;
mod gui;
mod mcp;
mod preferences;
mod privacy_args;
mod privacy_cli;
pub mod procedure;
mod runner;
mod update;

use std::fmt::Write as _;
use std::io::Write as _;
use std::process::ExitCode;
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use tracing_subscriber::EnvFilter;

use opendyv_auth::{
    AuthError, AuthSource, BackendClient, BackendErrorKind, Credentials, EngineDiscovery, TokenFreshness, UsageSummary,
    format_backend_error, resolve_credentials, resolve_from_auth_file, sanitize_diagnostic_text, start_codex_login,
    validate_discovered_signaling_url,
};
use opendyv_platform::{
    AnnotationCapability, DesktopCommandExecutor, ExecutorConfig, GhostReadiness, LinuxCapabilities, OverlayState,
    PlatformDiagnostics, ReadinessCheck, ReadinessStatus, WindowSource, WindowTrackingCapability, collect_diagnostics,
    detect_display_server, detect_input_backend, list_displays_detailed, primary_display, probe_ghost_readiness,
};
use opendyv_protocol::{ReasoningEffort, parse_dsl_line};

use crate::preferences::{CliPrivacy, LensDiagnostic, PreferencesStatus, PrivacyDiagnostics, PrivacyOptions};
use crate::runner::{GhostOptions, RunOptions, SessionPrivacy, run_session};

const EXEC_FPS: u32 = 4;

#[derive(Debug, Parser)]
#[command(
    name = "opendyv",
    version,
    about = "Cross-platform native Rust client for OpenAI Skydive (Linux Wayland/X11, Windows, macOS)"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    #[command(visible_alias = "upgrade", about = "Check for or install an opendyv release")]
    Update(update::Args),
    /// Inspect OS, display server (Wayland/X11/Windows/macOS), monitors, audio, input backend, and auth
    Doctor {
        #[arg(long)]
        json: bool,
        #[arg(long, value_name = "NAME", value_parser = privacy_args::ParseProfile, help_heading = "Privacy",
              help = "Inspect a saved or built-in privacy profile instead of the active profile")]
        privacy_profile: Option<opendyv_platform::PrivacyProfile>,
        #[command(flatten)]
        lens: privacy_args::DoctorLensArgs,
    },
    /// Inspect or initialize ChatGPT/Codex authentication
    Auth {
        #[command(subcommand)]
        action: Option<AuthAction>,
    },
    /// Probe OpenAI Skydive backend endpoints (`tbo/primary` and `wham/usage`)
    Probe {
        /// Override the backend base URL (defaults to https://chatgpt.com/backend-api); plain http:// only for loopback
        #[arg(long, env = "OPENDYV_BACKEND_URL", value_name = "URL")]
        backend_url: Option<String>,
    },
    /// Connect to Skydive over WebRTC and run a live interactive desktop session
    Run(SessionArgs),
    #[command(subcommand, about = "Review, teach, run or verify a local procedure")]
    Procedure(procedure::cli::Command),
    /// Open the floating launcher. A prompt starts a session immediately.
    Gui(GuiArgs),
    #[command(about = "Serve Skydive tasks and diagnostics over MCP stdio (live input unless --dry-run)")]
    Mcp(McpArgs),
    #[command(
        about = "Fork a saved workspace into confined ghost branches, compare them, and keep one (Linux)",
        after_long_help = FORK_HELP
    )]
    Fork(ForkArgs),
    /// Parse and execute one Skydive DSL command locally (for testing input/overlay backends)
    Exec {
        command: String,
        #[arg(long)]
        dry_run: bool,
        #[command(flatten)]
        privacy: privacy_args::PrivacyArgs,
    },
    #[command(subcommand, about = "Inspect and manage saved privacy rules and profiles")]
    Privacy(privacy_cli::Command),
}

#[derive(Debug, clap::Args)]
struct SessionArgs {
    #[arg(
        long,
        requires = "ghost",
        help = "Review ghost home changes before applying them on Linux. Without a terminal, discard them"
    )]
    ghost_cow_home: bool,
    #[arg(long, help = "Record a redacted draft and offer Save as procedure after success")]
    record_procedure: bool,
    #[arg(
        long,
        requires = "record_procedure",
        value_name = "FILE",
        help = "Save a successful recording to a new file (GUI pre-fills the destination)"
    )]
    save_as_procedure: Option<std::path::PathBuf>,
    /// Optional prompt sent after session creation and the first video write (unless video is off)
    prompt: Option<String>,
    /// Disable microphone capture, remote audio playback, and WebRTC audio track negotiation (use --dry-run --no-video without a display)
    #[arg(long)]
    no_audio: bool,
    #[arg(
        long,
        help_heading = "Privacy",
        help = "Name the window in local privacy audit lines when stderr is a file or a pipe"
    )]
    audit_window_titles: bool,
    #[command(flatten)]
    privacy: privacy_args::PrivacyArgs,
    #[command(flatten)]
    lens: privacy_args::LensArgs,
    #[command(flatten)]
    session: SessionFlags,
}

#[derive(Debug, clap::Args)]
#[command(mut_arg("ghost_cow_home", |arg| arg.hide(true)))]
struct GuiArgs {
    #[arg(
        long,
        value_name = "CHORD",
        default_value = "ctrl+shift+p",
        value_parser = gui::parse_curtain_hotkey,
        help_heading = "Privacy",
        help = "Key chord, such as ctrl+shift+p, that raises or lowers the privacy curtain while the launcher has focus, or `none`"
    )]
    curtain_hotkey: gui::CurtainHotkey,
    #[command(flatten)]
    args: SessionArgs,
}

const FORK_HELP: &str = r#"Each branch edits a private copy of one checkpoint in its own confined ghost desktop. Audio stays off.
`{workspace}` in --launch becomes the branch's copy, and apps can write only there.

Commands are JSON, one per line on stdin. Events are JSON lines on stdout.
  {"cmd":"branch","name":"compact","instruction":"Make it compact"}  add a branch (optional "signaling_url")
  {"cmd":"cancel","branch":"compact"}                              cancel a queued or running branch
  {"cmd":"continue","branch":"compact","instruction":"..."}        continue a completed branch
  {"cmd":"approve","branch":"compact","review":"<review>"}         approve the review a completed event names
  {"cmd":"keep","branch":"compact","review":"<review>","destination":"DIR"}
                                                                   export one approved branch to a new DIR and exit
  {"cmd":"discard"}  discard every branch and exit
  {"cmd":"stop"}     stop every branch and exit (also on end of input or Ctrl-C)
  {"cmd":"status"}   repeat every branch event
Branches are named or addressed by the id their events carry. Events: checkpoint, branch, rejected, kept, closed."#;

#[derive(Debug, clap::Args)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code, reason = "fork refuses to run off Linux"))]
#[command(
    mut_arg("ghost", |arg| arg.hide(true)),
    mut_arg("no_desktop_overlay", |arg| arg.hide(true)),
    mut_arg("ghost_size", |arg| arg.requires(clap::builder::Resettable::Reset)),
    mut_arg("launch", |arg| arg.requires(clap::builder::Resettable::Reset))
)]
struct ForkArgs {
    #[arg(long, value_name = "DIR", help = "Saved workspace to checkpoint; it is never written")]
    workspace: std::path::PathBuf,
    #[arg(
        long,
        value_name = "DIR",
        help = "Private directory for branch copies [default: $XDG_STATE_HOME/opendyv/fork]"
    )]
    storage: Option<std::path::PathBuf>,
    #[arg(long, value_name = "N", default_value_t = 2, value_parser = clap::value_parser!(u16).range(1..=16),
          help = "Run at most N branches at once and queue the rest")]
    max_concurrent: u16,
    #[arg(long = "branch", value_name = "NAME=INSTRUCTION", value_parser = parse_branch,
          help = "Start a branch before reading commands (repeatable)")]
    branches: Vec<(String, String)>,
    #[command(flatten)]
    session: SessionFlags,
}

fn parse_branch(raw: &str) -> Result<(String, String), &'static str> {
    let (name, instruction) = raw.split_once('=').ok_or("expected NAME=INSTRUCTION")?;
    if name.trim().is_empty() || instruction.trim().is_empty() || name.contains(['\n', '\0']) {
        return Err("expected a single-line name and an instruction");
    }
    Ok((name.trim().to_owned(), instruction.trim().to_owned()))
}

#[cfg(target_os = "linux")]
impl ForkArgs {
    fn options(self) -> fork::cli::Options {
        let (size, launch) = (self.session.ghost_size, self.session.launch.clone());
        fork::cli::Options {
            workspace: self.workspace,
            storage: self.storage,
            max_concurrent: self.max_concurrent.into(),
            dry_run: self.session.dry_run,
            session: self.session.options(None, true),
            size,
            launch,
            branches: self.branches,
        }
    }
}

#[derive(Debug, clap::Args)]
struct McpArgs {
    #[arg(long, conflicts_with = "no_audio", help = "Enable microphone capture and audio playback")]
    audio: bool,
    #[arg(long, help = "Disable audio (the default)")]
    no_audio: bool,
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u32).range(1..),
          help = "End a task as idle after this many quiet seconds; check the result (off by default)")]
    idle_finish: Option<u32>,
    #[arg(long, value_name = "FILE", help = "Send this file's text to Skydive as standing context for every task")]
    context_file: Option<std::path::PathBuf>,
    #[arg(long, help = "Enable the local control MCP tool, returning a privacy-filtered desktop PNG to the caller")]
    allow_control: bool,
    #[command(flatten)]
    privacy: privacy_args::PrivacyArgs,
    #[command(flatten)]
    lens: privacy_args::LensArgs,
    #[command(flatten)]
    session: SessionFlags,
}

#[derive(Debug, clap::Args)]
struct SessionFlags {
    /// Override Skydive signaling URL (defaults to https://chatgpt.com/realtime/sd); skips tbo/primary discovery
    #[arg(long, env = "OPENDYV_SIGNALING_URL")]
    signaling_url: Option<String>,
    /// Override the backend base URL for tbo/primary discovery (defaults to https://chatgpt.com/backend-api); plain http:// only for loopback
    #[arg(long, env = "OPENDYV_BACKEND_URL", value_name = "URL")]
    backend_url: Option<String>,
    /// Skip tbo/primary backend discovery and connect directly to the signaling URL
    #[arg(long)]
    no_discovery: bool,
    /// Optional model override (overrides default model from tbo/primary discovery)
    #[arg(long)]
    model: Option<String>,
    /// Reasoning effort (none, xlow, low, medium, high, xhigh, 2xhigh, 3xhigh, max)
    #[arg(long, value_enum, default_value_t = ReasoningEffortArg::Medium)]
    reasoning: ReasoningEffortArg,
    /// Target capture FPS
    #[arg(long, default_value_t = 4)]
    fps: u32,
    /// Max encoded screen width in pixels
    #[arg(long, default_value_t = 1280)]
    max_width: u32,
    /// Do not execute real mouse/keyboard actions; log commands only
    #[arg(long)]
    dry_run: bool,
    #[arg(long, help = "Run on a private Linux desktop with access to your home directory")]
    ghost: bool,
    #[arg(long, requires = "ghost", value_name = "WxH", value_parser = parse_ghost_size,
          default_value = "1280x800",
          help = "Set the ghost desktop size in pixels. H.264 scales down 1280x800. Use 1280x720 for 1:1 video at default settings")]
    ghost_size: (u32, u32),
    #[arg(long, requires = "ghost", value_name = "COMMAND", value_parser = parse_launch,
          help = "Launch a supported browser or editor directly in the ghost (repeatable, quoting without shell expansion)")]
    launch: Vec<Box<[String]>>,
    /// Disable screen capture/video stream without changing audio
    #[arg(long)]
    no_video: bool,
    #[arg(long, help = "Keep annotations off the local screen; any video and the launcher preview still show them")]
    no_desktop_overlay: bool,
    #[arg(long, help = "Show one local inbound audio summary when the session ends")]
    audio_summary: bool,
    #[arg(long, help = "Log local outbound audio counters every five seconds and at session end")]
    outbound_audio_summary: bool,
    /// Emit batched startup/command timing telemetry.report events over the DataChannel
    #[arg(long)]
    telemetry_report: bool,
    /// STUN server URL (stun:host:port), repeatable; replaces the default stun:stun.l.google.com:19302
    #[arg(long = "ice-server", value_name = "URL", value_parser = parse_stun_url)]
    ice_servers: Vec<String>,
    /// Use no ICE servers: host candidates only, loopback included, for offline local use
    #[arg(long, conflicts_with = "ice_servers")]
    no_ice_servers: bool,
}

fn parse_ghost_size(raw: &str) -> Result<(u32, u32), &'static str> {
    let dimension = |s: &str| {
        if s.bytes().all(|b| b.is_ascii_digit()) {
            s.parse::<u32>().ok().filter(|n| (16..=8192).contains(n))
        } else {
            None
        }
    };
    raw.split_once(['x', 'X'])
        .and_then(|(w, h)| Some((dimension(w)?, dimension(h)?)))
        .filter(|(w, h)| w * h <= 16_777_216)
        .ok_or("expected WxH with sides of 16 to 8192 pixels and at most 16777216 pixels total")
}

fn parse_launch(raw: &str) -> Result<Box<[String]>, &'static str> {
    if raw.contains(['\n', '\0']) {
        return Err("expected a single-line command");
    }
    let argv = shlex::split(raw).ok_or("unclosed quote or incomplete escape in command")?;
    if argv.first().is_none_or(|name| name.trim().is_empty()) {
        return Err("expected an executable name");
    }
    Ok(argv.into_boxed_slice())
}

impl From<SessionArgs> for RunOptions {
    fn from(args: SessionArgs) -> Self {
        let mut options = args.session.options(args.prompt, args.no_audio);
        if let Some(ghost) = &mut options.ghost {
            ghost.cow_home = args.ghost_cow_home;
        }
        options.record_procedure = args.record_procedure;
        options.save_as_procedure = args.save_as_procedure;
        options.privacy.cli = args.privacy.cli_privacy();
        options.privacy.audit_window_titles = args.audit_window_titles;
        options.privacy.lens = args.lens.choice();
        options
    }
}

impl From<GuiArgs> for RunOptions {
    fn from(gui: GuiArgs) -> Self {
        gui.args.into()
    }
}

impl From<McpArgs> for RunOptions {
    fn from(args: McpArgs) -> Self {
        let mut options = args.session.options(None, !args.audio);
        options.idle_finish = args.idle_finish.map(|secs| std::time::Duration::from_secs(secs.into()));
        options.context_file = args.context_file;
        options.privacy.cli = args.privacy.cli_privacy();
        options.privacy.lens = args.lens.choice();
        options
    }
}

impl From<McpArgs> for mcp::McpOptions {
    fn from(args: McpArgs) -> Self {
        let allow_control = args.allow_control;
        Self::new(args.into(), allow_control)
    }
}

impl SessionFlags {
    fn options(self, initial_prompt: Option<String>, no_audio: bool) -> RunOptions {
        RunOptions {
            record_procedure: false,
            save_as_procedure: None,
            ghost: self.ghost.then(|| GhostOptions {
                cow_home: false,
                size: self.ghost_size,
                launch: self.launch,
                preview: Default::default(),
                control: None,
                attached: None,
            }),
            initial_prompt,
            signaling_url: self.signaling_url,
            backend_url: self.backend_url,
            no_discovery: self.no_discovery,
            model: self.model,
            reasoning_effort: Some(self.reasoning.into()),
            fps: self.fps,
            max_width: self.max_width,
            dry_run: self.dry_run,
            no_video: self.no_video,
            desktop_overlay: !self.no_desktop_overlay,
            launcher: false,
            privacy: Default::default(),
            no_audio,
            audio_summary: self.audio_summary,
            outbound_audio_summary: self.outbound_audio_summary,
            send_telemetry_reports: self.telemetry_report,
            ice_servers: ice_server_override(self.ice_servers, self.no_ice_servers),
            idle_finish: None,
            context_file: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ReasoningEffortArg {
    #[value(name = "none")]
    None,
    #[value(name = "xlow")]
    Xlow,
    #[value(name = "low")]
    Low,
    #[value(name = "medium")]
    Medium,
    #[value(name = "high")]
    High,
    #[value(name = "xhigh")]
    Xhigh,
    #[value(name = "2xhigh")]
    TwoXHigh,
    #[value(name = "3xhigh")]
    ThreeXHigh,
    #[value(name = "max")]
    Max,
}

impl From<ReasoningEffortArg> for ReasoningEffort {
    fn from(value: ReasoningEffortArg) -> Self {
        match value {
            ReasoningEffortArg::None => Self::None,
            ReasoningEffortArg::Xlow => Self::Xlow,
            ReasoningEffortArg::Low => Self::Low,
            ReasoningEffortArg::Medium => Self::Medium,
            ReasoningEffortArg::High => Self::High,
            ReasoningEffortArg::Xhigh => Self::Xhigh,
            ReasoningEffortArg::TwoXHigh => Self::TwoXHigh,
            ReasoningEffortArg::ThreeXHigh => Self::ThreeXHigh,
            ReasoningEffortArg::Max => Self::Max,
        }
    }
}

#[derive(Debug, Subcommand)]
enum AuthAction {
    Status,
    Login,
}

fn launch_command(args: Vec<std::ffi::OsString>, packaged: bool) -> Result<Commands, clap::Error> {
    if packaged && args.len() == 1 {
        return Cli::try_parse_from(["opendyv", "gui", "--dry-run"]).map(|cli| cli.command);
    }
    let command = Cli::try_parse_from(args)?.command;
    if let Commands::Gui(gui) = &command
        && gui.args.ghost_cow_home
    {
        return Err(clap::Error::raw(
            clap::error::ErrorKind::ArgumentConflict,
            "--ghost-cow-home requires terminal review. Use opendyv run --ghost --ghost-cow-home instead of gui.\n",
        ));
    }
    Ok(command)
}

fn exit_with_notice(err: clap::Error, top_level: bool) -> ! {
    use clap::error::ErrorKind;

    if top_level && matches!(err.kind(), ErrorKind::DisplayVersion | ErrorKind::DisplayHelp) {
        let _ = err.print();
        let _ = std::io::stdout().flush();
        update::cli_notice();
        std::process::exit(err.exit_code());
    }
    err.exit()
}

#[tokio::main]
async fn main() -> Result<ExitCode> {
    let packaged = update::packaged()?;
    let args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let top_level = args.iter().skip(1).all(|arg| arg.to_str().is_some_and(|arg| arg.starts_with('-')));
    let command = launch_command(args, packaged).unwrap_or_else(|err| exit_with_notice(err, top_level));
    if let Some(privacy) = match &command {
        Commands::Run(SessionArgs { privacy, .. })
        | Commands::Gui(GuiArgs { args: SessionArgs { privacy, .. }, .. })
        | Commands::Mcp(McpArgs { privacy, .. })
        | Commands::Exec { privacy, .. } => Some(privacy),
        Commands::Procedure(procedure) => procedure.privacy(),
        _ => None,
    } {
        privacy.check_profile()?;
    }
    if !matches!(command, Commands::Update(_)) {
        let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
        tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();
    }

    if !matches!(
        command,
        Commands::Update(_)
            | Commands::Mcp(_)
            | Commands::Doctor { json: true, .. }
            | Commands::Privacy(
                privacy_cli::Command::Status { json: true, .. }
                    | privacy_cli::Command::List { json: true, .. }
                    | privacy_cli::Command::Pick { json: true, .. },
            )
    ) {
        update::cli_notice();
    }

    if let Commands::Run(SessionArgs { session, .. })
    | Commands::Gui(GuiArgs { args: SessionArgs { session, .. }, .. })
    | Commands::Mcp(McpArgs { session, .. }) = &command
        && session.ghost
    {
        let cow_home = matches!(&command, Commands::Run(args) if args.ghost_cow_home);
        check_ghost_prerequisites(&probe_ghost_readiness(), cow_home)?;
    }

    match command {
        Commands::Update(_) if packaged => {
            anyhow::bail!("{}", update::STORE);
        }
        Commands::Update(args) => return update::run(args).await,
        Commands::Doctor { json, privacy_profile, lens } => {
            let privacy_options = PrivacyOptions {
                cli: CliPrivacy { profile: privacy_profile, restrictions: Vec::new() },
                lens: lens.choice(),
                ..PrivacyOptions::default()
            };
            cmd_doctor(json, privacy_options).await?;
        }
        Commands::Auth { action } => match action.unwrap_or(AuthAction::Status) {
            AuthAction::Status => cmd_auth_status().await?,
            AuthAction::Login => {
                start_codex_login().await?;
                cmd_auth_status().await?;
            }
        },
        Commands::Probe { backend_url } => cmd_probe(backend_url.as_deref()).await?,
        Commands::Mcp(args) => mcp::run(args.into()).await?,
        Commands::Procedure(command) => procedure::cli::run(command).await?,
        Commands::Run(args) => run_session(args.into()).await?,
        Commands::Gui(gui) => gui::launch_gui(gui.curtain_hotkey, gui.args.into())?,
        #[cfg(target_os = "linux")]
        Commands::Fork(args) => return fork::cli::run(args.options()).await,
        #[cfg(not(target_os = "linux"))]
        Commands::Fork(_) => {
            anyhow::bail!("opendyv fork needs Linux: branch write confinement uses Landlock and cgroups")
        }
        Commands::Exec { command, dry_run, privacy } => {
            let parsed = parse_dsl_line(&command)?;
            let detected_backend = (!dry_run).then(|| detect_input_backend(detect_display_server()));
            let display = if dry_run {
                primary_display().unwrap_or(opendyv_platform::DisplayInfo {
                    id: 0,
                    name: "Fallback".into(),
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
            let options = PrivacyOptions { cli: privacy.cli_privacy(), ..PrivacyOptions::default() };
            let bound = SessionPrivacy::bind_for_exec(&options, options.tracker(), &display, EXEC_FPS).await?;
            let config = ExecutorConfig {
                dry_run,
                display,
                ghost: None,
                force_backend: detected_backend,
                privacy: Some(bound.input(EXEC_FPS)),
            };
            let exec = DesktopCommandExecutor::new(config, Arc::new(OverlayState::new()))?;
            let result = exec.execute("local-exec", &parsed).await;
            if let Some(line) = runner::refusal_line(&parsed.kind, &result, &exec.block_detail()) {
                eprintln!("{line}");
            }
            if let Err(err) = exec.release_all().await {
                tracing::warn!("Failed to release held inputs after exec: {err}");
            }
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
        Commands::Privacy(command) => return privacy_cli::run(command),
    }

    Ok(ExitCode::SUCCESS)
}

struct DoctorAuthReport {
    authenticated: bool,
    account_id_present: bool,
    source: Option<&'static str>,
    freshness: Option<TokenFreshness>,
    status: ReadinessStatus,
    summary: String,
    error: Option<String>,
    remediation: Vec<String>,
}

impl DoctorAuthReport {
    fn to_readiness_check(&self) -> ReadinessCheck {
        ReadinessCheck { status: self.status, summary: self.summary.clone(), remediation: self.remediation.clone() }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "authenticated": self.authenticated,
            "account_id_present": self.account_id_present,
            "source": self.source,
            "freshness": self.freshness,
            "status": self.status,
            "summary": self.summary,
            "error": self.error,
            "remediation": self.remediation,
        })
    }
}

struct DoctorReadiness {
    overall: ReadinessStatus,
    capture: ReadinessCheck,
    input: ReadinessCheck,
    audio: ReadinessCheck,
    auth: ReadinessCheck,
}

impl DoctorReadiness {
    fn from_parts(platform: &PlatformDiagnostics, auth: &DoctorAuthReport) -> Self {
        let capture = platform.readiness.capture.clone();
        let input = platform.readiness.input.clone();
        let audio = platform.readiness.audio.clone();
        let auth_check = auth.to_readiness_check();
        let overall = compute_overall_readiness(&capture, &input, &audio, &auth_check);
        Self { overall, capture, input, audio, auth: auth_check }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "overall": self.overall,
            "capture": self.capture,
            "input": self.input,
            "audio": self.audio,
            "auth": self.auth,
        })
    }
}

fn check_ghost_prerequisites(ghost: &GhostReadiness, cow_home: bool) -> Result<()> {
    if ghost.check.status != ReadinessStatus::Ready {
        let hint = if ghost.check.remediation.is_empty() {
            "Use --ghost on a Linux system with sway and dbus-daemon".into()
        } else {
            ghost.check.remediation.join(". ")
        };
        anyhow::bail!("Cannot start --ghost. {}. {hint}.", ghost.check.summary);
    }
    if cow_home && ghost.cow_home.status != ReadinessStatus::Ready {
        let check = &ghost.cow_home;
        anyhow::bail!("Cannot start --ghost-cow-home. {}. {}", check.summary, check.remediation.join(". "));
    }
    Ok(())
}

struct DoctorReport {
    ghost: GhostReadiness,
    platform: PlatformDiagnostics,
    auth: DoctorAuthReport,
    readiness: DoctorReadiness,
    privacy: PrivacyDiagnostics,
}

impl DoctorReport {
    fn new(platform: PlatformDiagnostics, auth: DoctorAuthReport, privacy: PrivacyDiagnostics) -> Self {
        let readiness = DoctorReadiness::from_parts(&platform, &auth);
        let mut ghost = probe_ghost_readiness();
        if ghost.check.status == ReadinessStatus::Ready {
            ghost.check.summary.push_str(". Compositor capabilities and versions are unverified");
        }
        Self { platform, auth, readiness, ghost, privacy }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "platform": self.platform,
            "ghost": self.ghost,
            "auth": self.auth.to_json(),
            "readiness": self.readiness.to_json(),
            "privacy": self.privacy.to_json(),
        })
    }

    fn to_mcp_json(&self) -> serde_json::Value {
        let mut value = self.to_json();
        value["privacy"] = self.privacy.summary_json();
        value
    }
}

fn auth_source_name(source: &AuthSource) -> &'static str {
    match source {
        AuthSource::EnvVar => "env_var",
        AuthSource::CodexAuthFile(_) => "codex_auth_file",
        AuthSource::CodexAppServer(_) => "codex_app_server",
    }
}

fn compute_overall_readiness(
    capture: &ReadinessCheck,
    input: &ReadinessCheck,
    audio: &ReadinessCheck,
    auth: &ReadinessCheck,
) -> ReadinessStatus {
    if matches!(capture.status, ReadinessStatus::Unavailable)
        || matches!(input.status, ReadinessStatus::Unavailable)
        || matches!(auth.status, ReadinessStatus::Unavailable)
    {
        ReadinessStatus::Unavailable
    } else if matches!(capture.status, ReadinessStatus::Degraded)
        || matches!(input.status, ReadinessStatus::Degraded)
        || matches!(auth.status, ReadinessStatus::Degraded)
        || !matches!(audio.status, ReadinessStatus::Ready)
    {
        ReadinessStatus::Degraded
    } else {
        ReadinessStatus::Ready
    }
}

fn sanitize_auth_error_text(raw: &str, env_token: Option<&str>, env_account_id: Option<&str>) -> String {
    let redacted = if env_token.is_some() || env_account_id.is_some() {
        let dummy = Credentials {
            access_token: env_token.unwrap_or_default().to_string(),
            account_id: env_account_id.map(str::to_string),
            source: AuthSource::EnvVar,
        };
        dummy.redact(raw)
    } else {
        raw.to_string()
    };
    sanitize_diagnostic_text(&redacted)
}

fn evaluate_doctor_auth(
    result: Result<Credentials, AuthError>,
    codex_cli_found: bool,
    auth_file_missing: bool,
    now_unix: Option<i64>,
    env_token: Option<&str>,
    env_account_id: Option<&str>,
) -> DoctorAuthReport {
    match result {
        Ok(creds) => {
            let source = auth_source_name(&creds.source);
            let account_id_present = creds.account_id.is_some();
            let freshness = match now_unix {
                Some(now) => creds.freshness_at(now, opendyv_auth::DEFAULT_EXPIRY_LEEWAY),
                None => creds.freshness(),
            };
            let is_env = matches!(creds.source, AuthSource::EnvVar);

            let (authenticated, status, summary, remediation) = match &freshness {
                TokenFreshness::Valid { .. } => {
                    (true, ReadinessStatus::Ready, format!("Authenticated via {source} ({freshness})"), Vec::new())
                }
                TokenFreshness::NearExpiry { .. } => {
                    let hint = if is_env {
                        "Refresh OPENDYV_ACCESS_TOKEN or unset it and run: opendyv auth login".into()
                    } else {
                        "Refresh credentials: opendyv auth status (or re-authenticate: opendyv auth login)".into()
                    };
                    (true, ReadinessStatus::Degraded, format!("Authenticated via {source} ({freshness})"), vec![hint])
                }
                TokenFreshness::Expired { .. } => {
                    let hint = if is_env {
                        "Replace expired OPENDYV_ACCESS_TOKEN or unset it and run: opendyv auth login".into()
                    } else {
                        "Refresh or re-authenticate: opendyv auth status (or opendyv auth login / codex login)".into()
                    };
                    (
                        false,
                        ReadinessStatus::Unavailable,
                        format!("Credentials from {source} are {freshness}"),
                        vec![hint],
                    )
                }
                TokenFreshness::Malformed => {
                    let hint = if is_env {
                        "Check OPENDYV_ACCESS_TOKEN or unset it and run: opendyv auth login".into()
                    } else {
                        "Re-authenticate: opendyv auth login (or codex login)".into()
                    };
                    (
                        false,
                        ReadinessStatus::Unavailable,
                        format!("Credentials from {source} contain a malformed JWT"),
                        vec![hint],
                    )
                }
                TokenFreshness::MissingExpiry => (
                    true,
                    ReadinessStatus::Degraded,
                    format!("Authenticated via {source} ({freshness})"),
                    vec!["Verify live token validity: opendyv probe".into()],
                ),
                TokenFreshness::NonJwt => (
                    true,
                    ReadinessStatus::Degraded,
                    format!("Authenticated via {source} ({freshness}; expiry cannot be verified locally)"),
                    vec!["Verify live token validity: opendyv probe".into()],
                ),
            };

            DoctorAuthReport {
                authenticated,
                account_id_present,
                source: Some(source),
                freshness: Some(freshness),
                status,
                summary,
                error: None,
                remediation,
            }
        }
        Err(err) => {
            let sanitized_err = sanitize_auth_error_text(&err.to_string(), env_token, env_account_id);
            let (summary, remediation) = match &err {
                AuthError::LegacyOverride(rename) => (
                    "Legacy MYDIVE_* environment variables detected".into(),
                    vec![format!("Rename {rename} or unset the legacy MYDIVE_* variables")],
                ),
                AuthError::TokenExpired(_) => {
                    ("OAuth token expired".into(), vec!["Re-authenticate: opendyv auth login (or codex login)".into()])
                }
                AuthError::CodexNotFound => (
                    "Codex CLI not found".into(),
                    vec!["Install the codex CLI or set CODEX_CLI_PATH, then run: opendyv auth login".into()],
                ),
                AuthError::NotSignedIn(_) if auth_file_missing && codex_cli_found => (
                    "Not signed in locally (no auth.json found; codex CLI detected)".into(),
                    vec![
                        "Check Codex keyring/app-server session: opendyv auth status".into(),
                        "Or sign in: opendyv auth login".into(),
                    ],
                ),
                AuthError::NotSignedIn(_) if !auth_file_missing => (
                    format!("Local auth.json unusable: {sanitized_err}"),
                    vec!["Re-authenticate with ChatGPT: opendyv auth login (or codex login)".into()],
                ),
                _ => (
                    "Not signed in to ChatGPT/Codex".into(),
                    vec!["Sign in: opendyv auth login (or codex login / set OPENDYV_ACCESS_TOKEN)".into()],
                ),
            };

            DoctorAuthReport {
                authenticated: false,
                account_id_present: false,
                source: None,
                freshness: None,
                status: ReadinessStatus::Unavailable,
                summary,
                error: Some(sanitized_err),
                remediation,
            }
        }
    }
}

/// Inspects local authentication state non-mutatingly for `opendyv doctor` without spawning
/// `codex app-server`, acquiring refresh locks, or triggering network token rotation.
async fn inspect_doctor_auth(on_credentials: impl FnOnce(&Credentials)) -> DoctorAuthReport {
    let env_token = std::env::var("OPENDYV_ACCESS_TOKEN").ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let env_account_id =
        std::env::var("OPENDYV_ACCOUNT_ID").ok().map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
    let has_legacy_override =
        std::env::var_os("MYDIVE_ACCESS_TOKEN").is_some() || std::env::var_os("MYDIVE_ACCOUNT_ID").is_some();
    let codex_cli_found = opendyv_auth::codex::locate_codex_cli().is_some();

    let (result, auth_file_missing) = if env_token.is_some() || has_legacy_override {
        // Pure in-memory resolution when env token or legacy MYDIVE_* guard applies.
        (resolve_credentials().await, false)
    } else if let Some(path) = opendyv_auth::codex::codex_auth_json_path() {
        match resolve_from_auth_file(&path) {
            Ok(creds) => (Ok(creds), false),
            Err(AuthError::Io(io_err)) if io_err.kind() == std::io::ErrorKind::NotFound => {
                (Err(AuthError::NotSignedIn("No local Codex auth.json found.".into())), true)
            }
            Err(err) => (Err(err), false),
        }
    } else {
        (Err(AuthError::NotSignedIn("No local Codex auth.json directory found.".into())), true)
    };

    if let Ok(creds) = &result {
        on_credentials(creds);
    }
    evaluate_doctor_auth(
        result,
        codex_cli_found,
        auth_file_missing,
        None,
        env_token.as_deref(),
        env_account_id.as_deref(),
    )
}

fn format_linux_probes_human(out: &mut String, linux: &LinuxCapabilities) {
    let _ = writeln!(out, "  Linux probes   :");
    let session_type = linux.session.xdg_session_type.as_deref().unwrap_or("(unset)");
    let _ = writeln!(
        out,
        "    Session      : XDG_SESSION_TYPE={session_type} (WAYLAND_DISPLAY={}, DISPLAY={})",
        if linux.session.wayland_display_set { "set" } else { "unset" },
        if linux.session.x11_display_set { "set" } else { "unset" },
    );

    let portal_bus_state = if !linux.portal.session_bus_available {
        "unavailable"
    } else if linux.portal.portal_service_running {
        "available (org.freedesktop.portal.Desktop running)"
    } else if linux.portal.portal_service_activatable {
        "available (org.freedesktop.portal.Desktop activatable, not running)"
    } else {
        "available (org.freedesktop.portal.Desktop not found)"
    };
    let _ = writeln!(out, "    Portal bus   : {portal_bus_state}");

    let screencast_state = if linux.portal.screencast.present {
        let ver = linux.portal.screencast.version.map(|v| format!("v{v}")).unwrap_or_else(|| "v?".into());
        let mon = match linux.portal.screencast.supports_monitor_source {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        };
        format!("present ({ver}, monitor={mon})")
    } else {
        "absent".into()
    };
    let _ = writeln!(out, "    ScreenCast   : {screencast_state}");

    let remote_desktop_state = if linux.portal.remote_desktop.present {
        let ver = linux.portal.remote_desktop.version.map(|v| format!("v{v}")).unwrap_or_else(|| "v?".into());
        let eis = if linux.portal.remote_desktop.supports_eis { "yes" } else { "no" };
        let dev = match linux.portal.remote_desktop.supports_pointer_and_keyboard {
            Some(true) => "yes",
            Some(false) => "no",
            None => "unknown",
        };
        if linux.portal.libei_socket_reachable {
            format!("present ({ver}, eis={eis}, pointer+keyboard={dev}, $LIBEI_SOCKET=reachable)")
        } else {
            format!("present ({ver}, eis={eis}, pointer+keyboard={dev})")
        }
    } else if linux.portal.libei_socket_reachable {
        "absent ($LIBEI_SOCKET=reachable)".into()
    } else {
        "absent".into()
    };
    let _ = writeln!(out, "    RemoteDesktop: {remote_desktop_state}");

    let pipewire_state = if linux.pipewire.socket_accessible {
        "socket present (accessible)"
    } else if linux.pipewire.socket_present {
        "socket present (not accessible)"
    } else {
        "socket not found"
    };
    let _ = writeln!(out, "    PipeWire     : {pipewire_state}");

    let x11_state = if !linux.x11.display_set {
        "DISPLAY unset".into()
    } else if !linux.x11.server_reachable {
        "server unreachable".into()
    } else {
        format!(
            "server reachable (XTEST={}, MIT-SHM={})",
            if linux.x11.xtest_available { "yes" } else { "no" },
            if linux.x11.mit_shm_available { "yes" } else { "no" },
        )
    };
    let _ = writeln!(out, "    X11          : {x11_state}");

    let ydotoold_state = if linux.ydotool.socket_reachable {
        "reachable"
    } else if linux.ydotool.socket_present {
        "stale"
    } else {
        "not found"
    };
    let cli_state = match linux.ydotool.cli_compatible {
        Some(true) => "1.x",
        Some(false) => "incompatible",
        None => "untested",
    };
    let uinput_state = if !linux.ydotool.uinput.exists {
        "missing"
    } else if linux.ydotool.uinput.writable && linux.ydotool.uinput.readable {
        "rw"
    } else if linux.ydotool.uinput.writable {
        "w"
    } else if linux.ydotool.uinput.readable {
        "ro"
    } else {
        "no-access"
    };
    let _ = writeln!(
        out,
        "    ydotool      : binary={}, ydotoold={ydotoold_state}, cli={cli_state}, /dev/uinput={uinput_state}",
        if linux.ydotool.binary_found { "yes" } else { "no" },
    );

    if linux.perfuncted.selected {
        let _ = writeln!(
            out,
            "    Perfuncted   : selected (pf={})",
            if linux.perfuncted.binary_found { "found" } else { "missing" }
        );
    }
}

fn format_doctor_report_human(report: &DoctorReport) -> String {
    let diag = &report.platform;
    let mut out = String::new();

    let _ = writeln!(out, "opendyv doctor ({}/{})", diag.os, diag.arch);
    let _ = writeln!(out, "  Display server : {:?}", diag.display_server);
    let _ = writeln!(out, "  Coordinates    : {:?}", diag.display_coordinate_space);
    let portal_pending = diag.display_server == opendyv_platform::DisplayServer::Wayland
        && diag.linux.as_ref().is_some_and(|l| l.portal.is_activatable_idle() && !l.portal.libei_socket_reachable);
    if portal_pending
        && matches!(
            diag.input_backend,
            opendyv_platform::InputBackendKind::Unavailable | opendyv_platform::InputBackendKind::LinuxYdotool
        )
    {
        let _ = writeln!(out, "  Input backend  : {:?} (XDG Desktop Portal pending activation)", diag.input_backend);
    } else {
        let _ = writeln!(out, "  Input backend  : {:?}", diag.input_backend);
    }
    let _ = writeln!(out, "  Displays       : {}", diag.displays.len());
    for d in &diag.displays {
        let _ = writeln!(
            out,
            "    - [{}] {} ({}x{} @ {},{} scale={} primary={})",
            d.id,
            sanitize_diagnostic_text(&d.name),
            d.width,
            d.height,
            d.x,
            d.y,
            d.scale_factor,
            d.is_primary
        );
    }
    let audio_inputs = diag.audio_devices.iter().filter(|d| d.is_input).count();
    let audio_outputs = diag.audio_devices.iter().filter(|d| !d.is_input).count();
    let _ =
        writeln!(out, "  Audio devices  : {} ({audio_inputs} input, {audio_outputs} output)", diag.audio_devices.len());
    let overlay = match &diag.desktop_annotations {
        AnnotationCapability::Available { backend } => format!("available ({backend})"),
        AnnotationCapability::Unavailable { reason } => format!("unavailable ({})", sanitize_diagnostic_text(reason)),
        AnnotationCapability::Unknown { reason } => format!("unknown ({})", sanitize_diagnostic_text(reason)),
    };
    let _ = writeln!(out, "  Screen overlay : {overlay}");

    if let Some(ref linux) = diag.linux {
        format_linux_probes_human(&mut out, linux);
    }

    if let Some(source) = report.auth.source {
        let acct = if report.auth.account_id_present { "present" } else { "none" };
        let freshness = report.auth.freshness.as_ref().map_or_else(|| "unknown".into(), ToString::to_string);
        let state = if report.auth.authenticated { "authenticated" } else { "not ready" };
        let _ = writeln!(out, "  Auth           : {state} (source={source}, account_id={acct}, freshness={freshness})");
    } else if let Some(ref err) = report.auth.error {
        let _ = writeln!(out, "  Auth           : not authenticated ({err})");
    } else {
        let _ = writeln!(out, "  Auth           : not authenticated");
    }

    let _ = writeln!(out, "  Readiness      :");
    let _ = writeln!(out, "    Overall      : {}", report.readiness.overall.as_label());
    let _ = writeln!(
        out,
        "    Capture      : [{}] {}",
        report.readiness.capture.status.as_label(),
        report.readiness.capture.summary
    );
    let _ = writeln!(
        out,
        "    Input        : [{}] {}",
        report.readiness.input.status.as_label(),
        report.readiness.input.summary
    );
    let _ = writeln!(
        out,
        "    Audio        : [{}] {}",
        report.readiness.audio.status.as_label(),
        report.readiness.audio.summary
    );
    let _ = writeln!(
        out,
        "    Auth         : [{}] {}",
        report.readiness.auth.status.as_label(),
        report.readiness.auth.summary
    );

    let mut hints = Vec::new();
    for check in [&report.readiness.capture, &report.readiness.input, &report.readiness.audio, &report.readiness.auth] {
        for hint in &check.remediation {
            if !hints.iter().any(|existing: &String| existing == hint) {
                hints.push(hint.clone());
            }
        }
    }
    if !hints.is_empty() {
        let _ = writeln!(out, "  Remediation    :");
        for hint in &hints {
            let _ = writeln!(out, "    - {hint}");
        }
    }

    format_privacy_human(&mut out, &report.privacy);

    let ghost = &report.ghost;
    let _ = writeln!(
        out,
        "  Ghost tools    : [{}] {} (systemd-run {})",
        ghost.check.status.as_label(),
        ghost.check.summary,
        if ghost.systemd_run { "found" } else { "not found" }
    );
    for hint in &ghost.check.remediation {
        let _ = writeln!(out, "    - {hint}");
    }
    let home = &ghost.cow_home;
    let _ = writeln!(out, "  Ghost home     : [{}] {}", home.status.as_label(), home.summary);
    for hint in &home.remediation {
        let _ = writeln!(out, "    - {hint}");
    }

    for note in &diag.notes {
        let _ = writeln!(out, "  Note           : {note}");
    }

    out
}

fn format_lens_diagnostic(lens: LensDiagnostic) -> String {
    let kind = lens.kind.name();
    let detail = match lens.kind {
        opendyv_platform::ProfileLensKind::Portal => ", watch-only",
        _ if lens.children => " with children",
        _ => "",
    };
    format!("{kind}{detail} (from {})", lens.source.name())
}

fn format_privacy_human(out: &mut String, privacy: &PrivacyDiagnostics) {
    let path = privacy.path.as_ref().map(|path| sanitize_diagnostic_text(&path.display().to_string()));
    let path = path.as_deref().unwrap_or("(unresolved)");
    let preferences = match &privacy.status {
        PreferencesStatus::Missing => format!("none saved, using defaults ({path})"),
        PreferencesStatus::Loaded => format!("loaded ({path})"),
        PreferencesStatus::Error(error) => format!("unusable: {}", sanitize_diagnostic_text(error)),
    };
    let _ = writeln!(out, "  Privacy        :");
    let _ = writeln!(out, "    Preferences  : {preferences}");
    if let Some(summary) = &privacy.summary {
        let presence = |present: bool| if present { "yes" } else { "no" };
        let _ = writeln!(
            out,
            "    Profile      : {} (app rules: {}, regions: {})",
            summary.active_profile,
            presence(summary.has_app_rules),
            presence(summary.has_regions)
        );
        if let Some(active_lens) = summary.lens {
            let _ = writeln!(out, "    Active Lens  : {}", format_lens_diagnostic(active_lens));
        }
    }
    let at_spi = if privacy.at_spi_available { "available" } else { "unavailable" };
    let _ = writeln!(out, "    AT-SPI2      : {at_spi}");
    let _ = writeln!(out, "    Secret scan  : {at_spi}");
    let lock_monitor = if privacy.lock_monitor_available { "available" } else { "unavailable" };
    let _ = writeln!(out, "    Lock monitor : {lock_monitor}");
    let probe = &privacy.window_tracking;
    let source = probe.source.map(WindowSource::as_str);
    let tracking = match (&probe.capability, source) {
        (WindowTrackingCapability::Full, Some(source)) => format!("full ({source})"),
        (WindowTrackingCapability::Full, None) => "full".into(),
        (WindowTrackingCapability::IdentityOnly, Some(source)) => format!("identity only ({source})"),
        (WindowTrackingCapability::IdentityOnly, None) => "identity only".into(),
        (WindowTrackingCapability::Unavailable { reason }, Some(source)) => format!("unavailable ({source}: {reason})"),
        (WindowTrackingCapability::Unavailable { reason }, None) => format!("unavailable ({reason})"),
    };
    let _ = writeln!(out, "    Tracking     : {}", sanitize_diagnostic_text(&tracking));
    for limit in &probe.limits {
        let _ = writeln!(out, "    Limit        : {}", sanitize_diagnostic_text(limit));
    }
    let lens = match privacy.app_lens() {
        (true, true) => "--app-lens and --workspace-lens; --app-lens portal, watch-only",
        (true, false) => "--app-lens and --workspace-lens",
        (false, true) => "--app-lens portal only, watch-only, since no window positions are readable",
        (false, false) => "unavailable, since no window positions are readable",
    };
    let _ = writeln!(out, "    App Lens     : {lens}");
}

async fn cmd_doctor(as_json: bool, privacy_options: PrivacyOptions) -> Result<()> {
    // Keep platform diagnostics on the OS main thread (macOS AppKit/NSScreen enumeration requires it).
    let diag = collect_diagnostics();
    let auth = inspect_doctor_auth(|_| {}).await;
    let report = DoctorReport::new(diag, auth, PrivacyDiagnostics::inspect_with_options(&privacy_options));

    if as_json {
        println!("{}", serde_json::to_string_pretty(&report.to_json())?);
        return Ok(());
    }

    print!("{}", format_doctor_report_human(&report));
    Ok(())
}

async fn cmd_auth_status() -> Result<()> {
    match resolve_credentials().await {
        Ok(creds) => {
            println!("Signed in to ChatGPT/Codex");
            println!("  Source     : {:?}", creds.source);
            println!("  Account ID : {}", creds.account_id.as_deref().unwrap_or("(none)"));
        }
        Err(err) => println!("{}", auth_status_error(&err)),
    }
    Ok(())
}

fn auth_status_error(err: &AuthError) -> String {
    match err {
        AuthError::LegacyOverride(_) | AuthError::TokenExpired(_) => err.to_string(),
        _ => format!("Not signed in: {err}\nRun `opendyv auth login` or `codex login` to authenticate."),
    }
}

fn parse_stun_url(raw: &str) -> Result<String, String> {
    let host_port = raw.split_once(':').filter(|(scheme, _)| scheme.eq_ignore_ascii_case("stun")).map(|(_, rest)| rest);
    match host_port {
        Some(rest) if is_host_port(rest) => Ok(raw.to_string()),
        _ => Err("only stun:host[:port] URLs are supported (TURN needs credentials opendyv cannot pass yet)".into()),
    }
}

fn is_host_port(rest: &str) -> bool {
    let (host_ok, port) = match rest.strip_prefix('[') {
        Some(bracketed) => match bracketed.split_once(']') {
            Some((v6, "")) => (v6.parse::<std::net::Ipv6Addr>().is_ok(), None),
            Some((v6, tail)) => {
                (v6.parse::<std::net::Ipv6Addr>().is_ok() && tail.starts_with(':'), tail.strip_prefix(':'))
            }
            None => return false,
        },
        None => {
            let (host, port) = rest.split_once(':').map_or((rest, None), |(h, p)| (h, Some(p)));
            (!host.is_empty() && host.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '.'), port)
        }
    };
    host_ok && port.is_none_or(|p| p.bytes().all(|b| b.is_ascii_digit()) && p.parse::<u16>().is_ok_and(|n| n != 0))
}

fn ice_server_override(ice_servers: Vec<String>, no_ice_servers: bool) -> Option<Vec<String>> {
    if no_ice_servers {
        Some(Vec::new())
    } else if ice_servers.is_empty() {
        None
    } else {
        Some(ice_servers)
    }
}

struct TboProbeSummary {
    has_valid_primary: bool,
    error_kind: Option<BackendErrorKind>,
}

async fn cmd_probe(backend_url: Option<&str>) -> Result<()> {
    let client = match backend_url {
        Some(base) => BackendClient::with_base_url(base)?,
        None => BackendClient::new()?,
    };
    let creds = resolve_credentials().await?;
    let backend_origin =
        sanitize_diagnostic_text(&creds.redact(&client.tbo_primary_url().origin().ascii_serialization()));
    println!("Probing Skydive backend endpoints (tbo/primary and wham/usage) at {backend_origin}...");
    let _ = std::io::stdout().flush();

    let tbo_result = client.fetch_tbo_primary(&creds).await;
    let tbo_ok = tbo_result.is_ok();
    let (tbo_section, tbo_summary) = format_tbo_primary_section(&client, tbo_result, &creds)?;
    print!("{tbo_section}");
    let _ = std::io::stdout().flush();

    let usage_result = client.fetch_usage(&creds).await;
    let usage_ok = usage_result.is_ok();
    let usage_section = format_usage_section(usage_result, &tbo_summary, &creds);
    print!("{usage_section}");
    let _ = std::io::stdout().flush();
    anyhow::ensure!(tbo_ok && usage_ok, "one or more backend probes failed");
    Ok(())
}

fn format_tbo_primary_section(
    client: &BackendClient,
    tbo_result: Result<EngineDiscovery, AuthError>,
    creds: &Credentials,
) -> Result<(String, TboProbeSummary)> {
    let mut out = String::new();
    let error_kind = tbo_result.as_ref().err().and_then(AuthError::http_diagnostic).map(|d| d.kind);
    let mut has_valid_primary = false;

    match tbo_result {
        Ok(engine) => {
            let _ = writeln!(out, "tbo/primary OK:");
            let primary_url_display = engine
                .primary_url
                .as_deref()
                .map(|u| sanitize_diagnostic_text(&creds.redact(u)))
                .unwrap_or_else(|| "(none)".into());
            let default_model = engine
                .default_model
                .as_deref()
                .map(|m| sanitize_diagnostic_text(&creds.redact(m)))
                .unwrap_or_else(|| "(none)".into());
            let _ = writeln!(out, "  Primary URL   : {primary_url_display}");
            let _ = writeln!(out, "  Default model : {default_model}");

            match engine.primary_url.as_deref() {
                Some(url) => match validate_discovered_signaling_url(url, client.tbo_primary_url()) {
                    Ok(_) => {
                        has_valid_primary = true;
                    }
                    Err(reason) => {
                        let _ =
                            writeln!(out, "  Discovery warning: {}", sanitize_diagnostic_text(&creds.redact(&reason)));
                    }
                },
                None => {
                    let _ = writeln!(
                        out,
                        "  Entitlement hint: tbo/primary returned no primary signaling URL; your account may not have an assigned Skydive engine (use --signaling-url to target a signaling endpoint directly, or --no-discovery for the default https://chatgpt.com/realtime/sd endpoint)."
                    );
                }
            }

            let mut raw = engine.raw;
            creds.redact_json(&mut raw);
            let _ = writeln!(out, "{}", creds.redact(&serde_json::to_string_pretty(&raw)?));
        }
        Err(err) => {
            let _ = writeln!(out, "{}", format_backend_error("tbo/primary", &err, creds));
        }
    }

    Ok((out, TboProbeSummary { has_valid_primary, error_kind }))
}

fn format_usage_section(
    usage_result: Result<UsageSummary, AuthError>,
    tbo_summary: &TboProbeSummary,
    creds: &Credentials,
) -> String {
    let mut out = String::new();
    match usage_result {
        Ok(usage) => {
            let plan_display = usage
                .plan_type
                .as_deref()
                .map(|p| sanitize_diagnostic_text(&creds.redact(p)))
                .unwrap_or_else(|| "(unknown)".into());
            let rate_status = format_rate_limit_status(&usage);

            let _ = writeln!(out, "wham/usage OK:");
            let _ = writeln!(out, "  Plan          : {plan_display}");
            let _ = writeln!(out, "  Rate limit    : {rate_status}");
            if let Some(credits) = format_credits_status(&usage) {
                let _ = writeln!(out, "  Credits       : {credits}");
            }

            if usage.is_rate_limited() {
                if let Some(secs) = usage.reset_after_seconds() {
                    let _ = writeln!(
                        out,
                        "  Rate-limit hint: Usage rate limit is currently reached (resets in {secs}s); wait before starting a Skydive session."
                    );
                } else {
                    let _ = writeln!(
                        out,
                        "  Rate-limit hint: Usage rate limit is currently reached; wait before starting a Skydive session."
                    );
                }
            }

            if let Some(hint) =
                entitlement_hint(&usage, &plan_display, tbo_summary.has_valid_primary, tbo_summary.error_kind)
            {
                let _ = writeln!(out, "  Entitlement hint: {hint}");
            }
        }
        Err(err) => {
            let _ = writeln!(out, "{}", format_backend_error("wham/usage", &err, creds));
        }
    }
    out
}

#[cfg(test)]
fn format_probe_report(
    client: &BackendClient,
    tbo_result: Result<EngineDiscovery, AuthError>,
    usage_result: Result<UsageSummary, AuthError>,
    creds: &Credentials,
) -> Result<String> {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Probing Skydive backend endpoints at {} and {}...",
        client.tbo_primary_url(),
        client.usage_url()
    );
    let (tbo_section, summary) = format_tbo_primary_section(client, tbo_result, creds)?;
    out.push_str(&tbo_section);
    out.push_str(&format_usage_section(usage_result, &summary, creds));
    Ok(out)
}

fn format_rate_limit_status(usage: &UsageSummary) -> String {
    let base = if usage.rate_limit_reached == Some(true) {
        "reached"
    } else if usage.rate_limit_allowed() == Some(false) {
        "blocked (allowed=false)"
    } else if usage.rate_limit_reached == Some(false) || usage.rate_limit_allowed() == Some(true) {
        "ok"
    } else {
        "unknown"
    };

    let mut details = Vec::new();
    if let Some(used) = usage.primary_used_percent() {
        details.push(format!("used={used}%"));
    }
    if let Some(reset) = usage.reset_after_seconds() {
        details.push(format!("resets in {reset}s"));
    }
    if details.is_empty() { base.to_string() } else { format!("{base} ({})", details.join(", ")) }
}

fn format_credits_status(usage: &UsageSummary) -> Option<&'static str> {
    if usage.unlimited_credits() == Some(true) {
        Some("unlimited")
    } else {
        match usage.has_credits() {
            Some(true) => Some("available"),
            Some(false) => Some("none"),
            None => None,
        }
    }
}

fn entitlement_hint(
    usage: &UsageSummary,
    plan_display: &str,
    tbo_has_primary: bool,
    tbo_error_kind: Option<BackendErrorKind>,
) -> Option<String> {
    if tbo_error_kind == Some(BackendErrorKind::Unauthorized) {
        return None;
    }
    if usage.plan_type.as_deref().is_some_and(|p| p.eq_ignore_ascii_case("free")) {
        return Some(
            "Plan is 'free'; Skydive access generally requires an eligible paid ChatGPT plan or workspace.".into(),
        );
    }
    if tbo_error_kind == Some(BackendErrorKind::Forbidden) {
        return Some(format!(
            "Account authenticated on plan '{plan_display}', but tbo/primary returned 403 Forbidden; verify Skydive entitlement for this plan/workspace or check OPENDYV_ACCOUNT_ID."
        ));
    }
    if tbo_has_primary && usage.is_within_rate_limit() {
        return Some(format!("Plan '{plan_display}' has an assigned Skydive engine and usage is within rate limits."));
    }
    if tbo_has_primary && !usage.is_rate_limited() {
        return Some(format!("Plan '{plan_display}' has an assigned Skydive engine (rate-limit status not reported)."));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fork_takes_ghost_flags_without_ghost_and_validates_branches() {
        let fork = |args: &[&str]| {
            let argv = ["opendyv", "fork", "--workspace", "draft"].into_iter().chain(args.iter().copied());
            let Commands::Fork(args) = Cli::try_parse_from(argv)?.command else { unreachable!() };
            Ok::<_, clap::Error>(args)
        };
        let args = fork(&[
            "--storage",
            "copies",
            "--launch",
            "editor {workspace}/page",
            "--ghost-size",
            "960x640",
            "--max-concurrent",
            "3",
            "--branch",
            " compact = make it short",
            "--branch",
            "tall=a=b",
            "--dry-run",
        ])
        .unwrap();
        assert_eq!(args.workspace, std::path::Path::new("draft"));
        assert_eq!(args.storage.as_deref(), Some(std::path::Path::new("copies")));
        assert_eq!(args.max_concurrent, 3);
        assert_eq!(args.branches, [("compact".into(), "make it short".into()), ("tall".into(), "a=b".into())]);
        assert!(args.session.dry_run);
        assert_eq!(args.session.ghost_size, (960, 640));
        assert_eq!(&*args.session.launch[0], ["editor", "{workspace}/page"]);
        assert_eq!(fork(&[]).unwrap().max_concurrent, 2);
        for invalid in [
            &["--max-concurrent", "0"][..],
            &["--max-concurrent", "17"],
            &["--branch", "compact"],
            &["--branch", "=short"],
            &["--branch", "compact= "],
        ] {
            assert!(fork(invalid).is_err(), "{invalid:?}");
        }
        assert!(Cli::try_parse_from(["opendyv", "fork"]).is_err());
        let help = Cli::try_parse_from(["opendyv", "fork", "--help"]).unwrap_err().to_string();
        for command in ["\"branch\"", "\"approve\"", "\"keep\"", "\"discard\"", "\"stop\"", "{workspace}"] {
            assert!(help.contains(command), "{command}");
        }
        assert!(!help.contains("--ghost "));
    }

    #[test]
    fn cow_home_is_opt_in_and_only_gates_the_requested_mode() {
        let cli = Cli::try_parse_from(["opendyv", "run", "--ghost", "--ghost-cow-home"]).unwrap();
        let Commands::Run(args) = cli.command else { unreachable!() };
        assert!(RunOptions::from(args).ghost.unwrap().cow_home);
        let mut ghost = GhostReadiness {
            check: ReadinessCheck { status: ReadinessStatus::Ready, summary: "Found sway".into(), remediation: vec![] },
            cow_home: ReadinessCheck {
                status: ReadinessStatus::Unavailable,
                summary: "OverlayFS unavailable".into(),
                remediation: vec![],
            },
            systemd_run: false,
        };
        check_ghost_prerequisites(&ghost, false).unwrap();
        assert!(check_ghost_prerequisites(&ghost, true).is_err());
        ghost.cow_home.status = ReadinessStatus::Ready;
        check_ghost_prerequisites(&ghost, true).unwrap();
        ghost.check.status = ReadinessStatus::Unavailable;
        assert!(check_ghost_prerequisites(&ghost, true).is_err());
    }

    #[test]
    fn run_and_gui_parse_ghost_size_and_launch_argv() {
        for command in ["run", "gui"] {
            let options = |args: &[&str]| {
                let cli = Cli::try_parse_from(["opendyv", command].into_iter().chain(args.iter().copied()))?;
                let (Commands::Run(args) | Commands::Gui(GuiArgs { args, .. })) = cli.command else { unreachable!() };
                Ok::<_, clap::Error>(RunOptions::from(args))
            };
            assert!(options(&[]).unwrap().ghost.is_none());
            assert_eq!(options(&["--ghost"]).unwrap().ghost.unwrap().size, (1280, 800));
            let opts = options(&[
                "--ghost",
                "--ghost-size",
                "960x640",
                "--launch",
                r#"editor "a b" '' path\ with\ spaces"#,
                "--launch",
                "browser '$HOME; $(false)'",
                "inspect",
            ])
            .unwrap();
            assert_eq!(opts.initial_prompt.as_deref(), Some("inspect"));
            let ghost = opts.ghost.unwrap();
            assert!(!ghost.cow_home);
            assert_eq!(ghost.size, (960, 640));
            assert_eq!(ghost.launch.len(), 2);
            assert_eq!(&*ghost.launch[0], &["editor", "a b", "", "path with spaces"]);
            assert_eq!(&*ghost.launch[1], &["browser", "$HOME; $(false)"]);
            assert!(options(&["--ghost-size", "1280x800"]).is_err());
            assert!(options(&["--launch", "editor"]).is_err());
            for invalid in ["0x640", "15x16", "1x", "12", "800x800x1", "8193x16", "4096x4097", "4294967296x16"] {
                assert!(options(&["--ghost", "--ghost-size", invalid]).is_err(), "{invalid}");
            }
            for invalid in ["", " ", "'' arg", "app 'unclosed", "app\\", "app\nother"] {
                assert!(options(&["--ghost", "--launch", invalid]).is_err(), "{invalid:?}");
            }
        }
    }

    #[test]
    fn packaged_start_menu_launch_is_idle_and_starts_in_dry_run() {
        let args = vec!["opendyv.exe".into()];
        assert!(launch_command(args.clone(), false).is_err());
        let Commands::Gui(gui) = launch_command(args, true).unwrap() else { unreachable!() };
        assert!(gui.args.session.dry_run && gui.args.prompt.is_none());
        let args = vec!["opendyv.exe".into(), "doctor".into(), "--json".into()];
        assert!(matches!(launch_command(args, true).unwrap(), Commands::Doctor { json: true, .. }));
    }

    #[test]
    fn auth_status_only_suggests_login_for_non_migration_errors() {
        let migration = AuthError::LegacyOverride("MYDIVE_ACCOUNT_ID to OPENDYV_ACCOUNT_ID");
        assert_eq!(auth_status_error(&migration), migration.to_string());
        assert!(auth_status_error(&AuthError::NotSignedIn("no tokens".into())).contains("opendyv auth login"));

        let expired = AuthError::TokenExpired("OAuth access token expired.".into());
        let shown = auth_status_error(&expired);
        assert_eq!(shown, expired.to_string());
        assert_eq!(shown.matches("opendyv auth login").count(), 1, "{shown}");
    }

    #[test]
    fn gui_passes_session_options_and_validates_ice_servers() {
        let cli = Cli::try_parse_from([
            "opendyv",
            "gui",
            "inspect",
            "--signaling-url",
            "http://127.0.0.1:8888/sd",
            "--backend-url",
            "http://127.0.0.1:8888/backend-api",
            "--no-discovery",
            "--model",
            "example",
            "--reasoning",
            "high",
            "--fps",
            "6",
            "--max-width",
            "800",
            "--dry-run",
            "--no-video",
            "--no-audio",
            "--audio-summary",
            "--telemetry-report",
            "--ice-server",
            "stun:localhost:3478",
        ])
        .unwrap();
        let Commands::Gui(args) = cli.command else { unreachable!() };
        let opts = RunOptions::from(args);
        assert_eq!(opts.initial_prompt.as_deref(), Some("inspect"));
        assert_eq!(opts.signaling_url.as_deref(), Some("http://127.0.0.1:8888/sd"));
        assert_eq!(opts.backend_url.as_deref(), Some("http://127.0.0.1:8888/backend-api"));
        assert!(opts.no_discovery);
        assert_eq!(opts.model.as_deref(), Some("example"));
        assert_eq!(opts.reasoning_effort, Some(ReasoningEffort::High));
        assert_eq!((opts.fps, opts.max_width), (6, 800));
        assert!(opts.dry_run && opts.no_video && opts.no_audio && opts.audio_summary && opts.send_telemetry_reports);
        assert!(!opts.outbound_audio_summary);
        assert_eq!(opts.ice_servers.unwrap(), ["stun:localhost:3478"]);
        assert!(Cli::try_parse_from(["opendyv", "gui", "--ice-server", "stun:localhost", "--no-ice-servers"]).is_err());
    }

    fn run_ice(args: &[&str]) -> Option<Vec<String>> {
        let cli = Cli::try_parse_from([&["opendyv", "run"], args].concat()).unwrap();
        let Commands::Run(SessionArgs { session: SessionFlags { ice_servers, no_ice_servers, .. }, .. }) = cli.command
        else {
            panic!("not a run command")
        };
        ice_server_override(ice_servers, no_ice_servers)
    }

    #[test]
    fn run_keeps_default_ice_servers_without_flags() {
        assert_eq!(run_ice(&[]), None);
    }

    #[test]
    fn run_takes_repeated_ice_servers() {
        assert_eq!(
            run_ice(&["--ice-server", "stun:127.0.0.1:3478", "--ice-server", "stun:[::1]:3478"]),
            Some(vec!["stun:127.0.0.1:3478".to_string(), "stun:[::1]:3478".to_string()])
        );
    }

    #[test]
    fn ice_server_accepts_stun_host_and_port_forms() {
        for url in ["stun:relay.example.test", "stun:127.0.0.1:3478", "stun:[::1]:3478", "stun:[::1]"] {
            assert_eq!(parse_stun_url(url).as_deref(), Ok(url), "{url}");
        }
    }

    #[test]
    fn run_takes_no_ice_servers() {
        assert_eq!(run_ice(&["--no-ice-servers"]), Some(vec![]));
    }

    #[test]
    fn no_ice_servers_conflicts_with_ice_server() {
        let err = Cli::try_parse_from(["opendyv", "run", "--no-ice-servers", "--ice-server", "stun:127.0.0.1:3478"])
            .unwrap_err();
        assert_eq!(err.kind(), clap::error::ErrorKind::ArgumentConflict);
    }

    #[test]
    fn ice_server_must_be_stun() {
        for url in [
            "turn:127.0.0.1:3478",
            "turns:relay.example.test",
            "stuns:relay.example.test",
            "stun:",
            "stun:relay.example.test?transport=tcp",
            "stun:user@relay.example.test",
            "stun:relay.example.test:70000",
            "stun:relay.example.test:",
            "stun:[::1",
            "stun:[not-v6]:3478",
            "stun:a:b:c",
            "stun:relay.example.test:+3478",
        ] {
            let err = Cli::try_parse_from(["opendyv", "run", "--ice-server", url]).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::ValueValidation, "{url}");
        }
    }

    #[test]
    fn probe_takes_backend_url() {
        let cli =
            Cli::try_parse_from(["opendyv", "probe", "--backend-url", "http://127.0.0.1:9000/backend-api"]).unwrap();
        let Commands::Probe { backend_url } = cli.command else { panic!("not a probe command") };
        assert_eq!(backend_url.as_deref(), Some("http://127.0.0.1:9000/backend-api"));
    }

    #[test]
    fn run_parses_backend_url_and_no_discovery_flags() {
        let cli = Cli::try_parse_from([
            "opendyv",
            "run",
            "--backend-url",
            "http://127.0.0.1:9000/backend-api",
            "--no-discovery",
        ])
        .unwrap();
        let Commands::Run(SessionArgs { session: SessionFlags { backend_url, no_discovery, .. }, no_audio, .. }) =
            cli.command
        else {
            panic!("not a run command")
        };
        assert_eq!(backend_url.as_deref(), Some("http://127.0.0.1:9000/backend-api"));
        assert!(no_discovery);
        assert!(!no_audio);
    }

    #[test]
    fn outbound_audio_summary_is_opt_in_for_run_and_gui() {
        for command in ["run", "gui"] {
            for enabled in [false, true] {
                let mut args = vec!["opendyv", command, "--no-audio"];
                if enabled {
                    args.push("--outbound-audio-summary");
                }
                let (Commands::Run(args) | Commands::Gui(GuiArgs { args, .. })) =
                    Cli::try_parse_from(args).unwrap().command
                else {
                    unreachable!()
                };
                let opts = RunOptions::from(args);
                assert_eq!(opts.outbound_audio_summary, enabled);
                assert!(opts.no_audio && !opts.audio_summary && !opts.send_telemetry_reports);
            }
        }
    }

    #[test]
    fn run_parses_no_audio_flag() {
        let cli = Cli::try_parse_from(["opendyv", "run", "--no-audio"]).unwrap();
        let Commands::Run(SessionArgs { no_audio, .. }) = cli.command else { panic!("not a run command") };
        assert!(no_audio);
    }

    #[test]
    fn probe_report_surfaces_plan_rate_limit_and_entitlement_hints_without_leaking_secrets() {
        let creds = Credentials {
            access_token: "synthetic-secret-token".into(),
            account_id: Some("acct-synthetic".into()),
            source: opendyv_auth::AuthSource::EnvVar,
        };

        let client = BackendClient::with_base_url("http://127.0.0.1:9000/backend-api").unwrap();

        let engine = EngineDiscovery {
            raw: serde_json::json!({
                "url": "http+skydive-v1://127.0.0.1:9000/realtime/sd",
                "model": "synthetic-model",
                "echo": "synthetic-secret-token acct-synthetic"
            }),
            primary_url: Some("http+skydive-v1://127.0.0.1:9000/realtime/sd".into()),
            default_model: Some("synthetic-model".into()),
        };
        let usage = UsageSummary {
            raw: serde_json::json!({
                "plan_type": "pro",
                "rate_limit": {
                    "limit_reached": true,
                    "primary_window": { "used_percent": 100, "reset_after_seconds": 300 }
                },
                "credits": { "has_credits": true, "unlimited": false }
            }),
            plan_type: Some("pro".into()),
            rate_limit_reached: Some(true),
        };
        let report = format_probe_report(&client, Ok(engine), Ok(usage), &creds).unwrap();
        assert!(report.contains("Primary URL   : http+skydive-v1://127.0.0.1:9000/realtime/sd"), "{report}");
        assert!(report.contains("Default model : synthetic-model"), "{report}");
        assert!(report.contains("Plan          : pro"), "{report}");
        assert!(report.contains("Rate limit    : reached (used=100%, resets in 300s)"), "{report}");
        assert!(report.contains("Credits       : available"), "{report}");
        assert!(report.contains("Rate-limit hint:"), "{report}");
        assert!(!report.contains("synthetic-secret-token"), "leaked token: {report}");
        assert!(!report.contains("acct-synthetic"), "leaked account_id: {report}");

        let forbidden_report = format_probe_report(
            &client,
            Err(AuthError::Http { status: 403, body: r#"{"error":{"message":"account mismatch"}}"#.into() }),
            Ok(UsageSummary {
                raw: serde_json::json!({ "plan_type": "plus", "rate_limit": { "limit_reached": false } }),
                plan_type: Some("plus".into()),
                rate_limit_reached: Some(false),
            }),
            &creds,
        )
        .unwrap();
        assert!(forbidden_report.contains("403 Forbidden"), "{forbidden_report}");
        assert!(forbidden_report.contains("Entitlement hint:"), "{forbidden_report}");
        assert!(forbidden_report.contains("OPENDYV_ACCOUNT_ID"), "{forbidden_report}");

        let free_report = format_probe_report(
            &client,
            Ok(EngineDiscovery { raw: serde_json::json!({}), primary_url: None, default_model: None }),
            Ok(UsageSummary {
                raw: serde_json::json!({ "plan_type": "free\x1b[31m", "rate_limit": { "limit_reached": false } }),
                plan_type: Some("free\x1b[31m".into()),
                rate_limit_reached: Some(false),
            }),
            &creds,
        )
        .unwrap();
        assert!(free_report.contains("tbo/primary returned no primary signaling URL"), "{free_report}");
        assert!(!free_report.contains('\x1b'), "ANSI escape was not stripped: {free_report:?}");

        let unknown_usage_report = format_probe_report(
            &client,
            Ok(EngineDiscovery {
                raw: serde_json::json!({ "url": "http+skydive-v1://127.0.0.1:9000/realtime/sd" }),
                primary_url: Some("http+skydive-v1://127.0.0.1:9000/realtime/sd".into()),
                default_model: None,
            }),
            Ok(UsageSummary {
                raw: serde_json::json!({ "plan_type": "pro" }),
                plan_type: Some("pro".into()),
                rate_limit_reached: None,
            }),
            &creds,
        )
        .unwrap();
        assert!(unknown_usage_report.contains("Rate limit    : unknown"), "{unknown_usage_report}");
        assert!(!unknown_usage_report.contains("within rate limits"), "{unknown_usage_report}");
        assert!(unknown_usage_report.contains("rate-limit status not reported"), "{unknown_usage_report}");

        let bad_url_report = format_probe_report(
            &client,
            Ok(EngineDiscovery {
                raw: serde_json::json!({ "url": "https://evil.example/realtime/sd" }),
                primary_url: Some("https://evil.example/realtime/sd".into()),
                default_model: None,
            }),
            Ok(UsageSummary {
                raw: serde_json::json!({ "plan_type": "pro", "rate_limit": { "limit_reached": false } }),
                plan_type: Some("pro".into()),
                rate_limit_reached: Some(false),
            }),
            &creds,
        )
        .unwrap();
        assert!(bad_url_report.contains("Discovery warning:"), "{bad_url_report}");
        assert!(!bad_url_report.contains("assigned Skydive engine"), "{bad_url_report}");
    }

    #[test]
    fn run_reasoning_defaults_to_medium() {
        let cli = Cli::try_parse_from(["opendyv", "run"]).unwrap();
        let Commands::Run(SessionArgs { session: SessionFlags { reasoning, telemetry_report, .. }, .. }) = cli.command
        else {
            panic!("not a run command")
        };
        assert_eq!(ReasoningEffort::from(reasoning), ReasoningEffort::Medium);
        assert!(!telemetry_report);
    }

    #[test]
    fn run_reasoning_accepts_all_valid_variants() {
        let cases = [
            ("none", ReasoningEffort::None),
            ("xlow", ReasoningEffort::Xlow),
            ("low", ReasoningEffort::Low),
            ("medium", ReasoningEffort::Medium),
            ("high", ReasoningEffort::High),
            ("xhigh", ReasoningEffort::Xhigh),
            ("2xhigh", ReasoningEffort::TwoXHigh),
            ("3xhigh", ReasoningEffort::ThreeXHigh),
            ("max", ReasoningEffort::Max),
        ];
        for (raw, expected) in cases {
            let cli = Cli::try_parse_from(["opendyv", "run", "--reasoning", raw]).unwrap();
            let Commands::Run(SessionArgs { session: SessionFlags { reasoning, .. }, .. }) = cli.command else {
                panic!("not a run command")
            };
            assert_eq!(ReasoningEffort::from(reasoning), expected, "{raw}");
        }
    }

    #[test]
    fn run_reasoning_rejects_invalid_values() {
        for raw in ["", "invalid", "ultra", "med", "4xhigh", "two-x-high", "MEDIUM"] {
            let err = Cli::try_parse_from(["opendyv", "run", "--reasoning", raw]).unwrap_err();
            assert_eq!(err.kind(), clap::error::ErrorKind::InvalidValue, "{raw}");
        }
    }

    #[test]
    fn run_accepts_telemetry_report_flag() {
        let cli = Cli::try_parse_from(["opendyv", "run", "--telemetry-report"]).unwrap();
        let Commands::Run(SessionArgs { session: SessionFlags { telemetry_report, .. }, .. }) = cli.command else {
            panic!("not a run command")
        };
        assert!(telemetry_report);
    }

    fn synthetic_jwt(payload_json: &str) -> String {
        fn b64url(bytes: &[u8]) -> String {
            const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
            for chunk in bytes.chunks(3) {
                let b0 = u32::from(chunk[0]);
                let b1 = chunk.get(1).copied().map_or(0, u32::from);
                let b2 = chunk.get(2).copied().map_or(0, u32::from);
                let n = (b0 << 16) | (b1 << 8) | b2;
                out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
                out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
                if chunk.len() > 1 {
                    out.push(TABLE[((n >> 6) & 0x3f) as usize] as char);
                }
                if chunk.len() > 2 {
                    out.push(TABLE[(n & 0x3f) as usize] as char);
                }
            }
            out
        }
        let header = b64url(br#"{"alg":"none","typ":"JWT"}"#);
        let payload = b64url(payload_json.as_bytes());
        let sig = b64url(b"synthetic_sig_value");
        format!("{header}.{payload}.{sig}")
    }

    fn simulated_platform_diag(
        display_server: opendyv_platform::DisplayServer,
        input_backend: opendyv_platform::InputBackendKind,
        displays: Vec<opendyv_platform::DisplayInfo>,
        audio_devices: Vec<opendyv_platform::AudioDeviceSummary>,
        linux: LinuxCapabilities,
    ) -> PlatformDiagnostics {
        let space = opendyv_platform::DisplayCoordinateSpace::for_display_server(display_server);
        let discovery =
            opendyv_platform::DisplayDiscovery::with_authority(displays.clone(), space, !displays.is_empty());
        let readiness = opendyv_platform::evaluate_platform_readiness(
            display_server,
            input_backend,
            &discovery,
            &audio_devices,
            Some(&linux),
        );
        PlatformDiagnostics {
            os: "linux".into(),
            arch: "x86_64".into(),
            display_server,
            display_coordinate_space: space,
            input_backend,
            displays,
            audio_devices,
            linux: Some(linux),
            readiness,
            desktop_annotations: AnnotationCapability::Unknown { reason: "not probed".into() },
            notes: Vec::new(),
        }
    }

    fn sample_display() -> opendyv_platform::DisplayInfo {
        opendyv_platform::DisplayInfo {
            id: 1,
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: true,
        }
    }

    fn sample_audio() -> Vec<opendyv_platform::AudioDeviceSummary> {
        vec![
            opendyv_platform::AudioDeviceSummary { name: "Mic".into(), is_input: true, is_default: true },
            opendyv_platform::AudioDeviceSummary { name: "Speaker".into(), is_input: false, is_default: true },
        ]
    }

    fn sample_privacy(status: PreferencesStatus) -> PrivacyDiagnostics {
        let summary = (!matches!(status, PreferencesStatus::Error(_))).then_some(crate::preferences::PolicySummary {
            active_profile: opendyv_platform::PrivacyProfile::Strict,
            has_app_rules: true,
            has_regions: false,
            lens: None,
        });
        PrivacyDiagnostics {
            path: Some(std::path::PathBuf::from("/synthetic-home/opendyv/preferences.json")),
            status,
            summary,
            lock_monitor_available: false,
            at_spi_available: false,
            portal_window: false,
            window_tracking: opendyv_platform::WindowTrackingProbe {
                capability: WindowTrackingCapability::Unavailable { reason: "not built".into() },
                source: None,
                limits: Vec::new(),
            },
        }
    }

    #[test]
    fn doctor_reports_the_window_source_and_its_limits() {
        let mut privacy = sample_privacy(PreferencesStatus::Missing);
        privacy.window_tracking = opendyv_platform::WindowTrackingProbe {
            capability: WindowTrackingCapability::Full,
            source: Some(WindowSource::Sway),
            limits: vec!["no notification shield".into()],
        };
        let mut human = String::new();
        format_privacy_human(&mut human, &privacy);
        assert!(human.contains("Tracking     : full (sway)\n"), "{human}");
        assert!(human.contains("Limit        : no notification shield\n"), "{human}");
        assert!(human.contains("App Lens     : --app-lens and --workspace-lens\n"), "{human}");
        assert_eq!(privacy.summary_json()["app_lens"], serde_json::json!({"desktop": true, "portal_window": false}));
        assert_eq!(
            privacy.summary_json()["window_tracking"],
            serde_json::json!({"capability": "full", "source": "sway", "limits": ["no notification shield"]})
        );

        privacy.window_tracking = opendyv_platform::WindowTrackingProbe {
            capability: WindowTrackingCapability::Unavailable { reason: "sway IPC GET_TREE failed".into() },
            source: Some(WindowSource::Sway),
            limits: Vec::new(),
        };
        let mut human = String::new();
        format_privacy_human(&mut human, &privacy);
        assert!(human.contains("Tracking     : unavailable (sway: sway IPC GET_TREE failed)\n"), "{human}");
        assert!(!human.contains("Limit"), "{human}");
        assert!(human.contains("App Lens     : unavailable, since no window positions are readable\n"), "{human}");
        privacy.portal_window = true;
        let mut human = String::new();
        format_privacy_human(&mut human, &privacy);
        assert!(human.contains("App Lens     : --app-lens portal only, watch-only"), "{human}");
        assert_eq!(privacy.summary_json()["app_lens"], serde_json::json!({"desktop": false, "portal_window": true}));
        assert_eq!(
            privacy.summary_json()["window_tracking"],
            serde_json::json!({"capability": "unavailable", "reason": "sway IPC GET_TREE failed", "source": "sway"})
        );

        privacy.portal_window = false;
        privacy.window_tracking = opendyv_platform::WindowTrackingProbe {
            capability: WindowTrackingCapability::Full,
            source: Some(WindowSource::Win32),
            limits: vec!["UIPI hides elevated executables".into()],
        };
        let mut human = String::new();
        format_privacy_human(&mut human, &privacy);
        assert!(human.contains("Tracking     : full (win32)\n"), "{human}");
        assert_eq!(
            privacy.summary_json()["window_tracking"],
            serde_json::json!({"capability": "full", "source": "win32", "limits": ["UIPI hides elevated executables"]})
        );

        privacy.window_tracking = opendyv_platform::WindowTrackingProbe {
            capability: WindowTrackingCapability::Unavailable { reason: "Screen Recording required".into() },
            source: Some(WindowSource::CoreGraphics),
            limits: Vec::new(),
        };
        let mut human = String::new();
        format_privacy_human(&mut human, &privacy);
        assert!(human.contains("Tracking     : unavailable (core_graphics: Screen Recording required)\n"), "{human}");
        assert_eq!(
            privacy.summary_json()["window_tracking"],
            serde_json::json!({"capability": "unavailable", "reason": "Screen Recording required", "source": "core_graphics"})
        );
    }

    #[test]
    fn doctor_reports_active_lens_source_and_parses_preview_flags() {
        use opendyv_platform::{LensSource, ProfileLensKind};

        let mut privacy = sample_privacy(PreferencesStatus::Loaded);
        privacy.summary.as_mut().unwrap().lens = Some(crate::preferences::LensDiagnostic {
            kind: ProfileLensKind::App,
            children: true,
            source: LensSource::Profile,
        });
        let mut human = String::new();
        format_privacy_human(&mut human, &privacy);
        assert!(human.contains("Active Lens  : app with children (from profile)\n"), "{human}");

        privacy.summary.as_mut().unwrap().lens = Some(crate::preferences::LensDiagnostic {
            kind: ProfileLensKind::Workspace,
            children: false,
            source: LensSource::Flag,
        });
        human.clear();
        format_privacy_human(&mut human, &privacy);
        assert!(human.contains("Active Lens  : workspace (from flag)\n"), "{human}");

        privacy.summary.as_mut().unwrap().lens = Some(crate::preferences::LensDiagnostic {
            kind: ProfileLensKind::Portal,
            children: false,
            source: LensSource::Profile,
        });
        human.clear();
        format_privacy_human(&mut human, &privacy);
        assert!(human.contains("Active Lens  : portal, watch-only (from profile)\n"), "{human}");

        let cli = Cli::try_parse_from([
            "opendyv",
            "doctor",
            "--json",
            "--privacy-profile",
            "Coding",
            "--app-lens",
            "org.example.Editor",
            "--lens-children",
        ])
        .unwrap();
        let Commands::Doctor { json, privacy_profile, lens } = cli.command else { unreachable!() };
        assert!(json);
        assert_eq!(privacy_profile, Some(opendyv_platform::PrivacyProfile::Coding));
        let choice = lens.choice().unwrap();
        assert_eq!(choice.to_profile().unwrap().kind(), ProfileLensKind::App);
        assert!(choice.children);
    }

    #[test]
    fn doctor_json_keeps_its_fields_and_adds_privacy_without_degrading_readiness() {
        let auth = || {
            let creds = Credentials {
                access_token: synthetic_jwt(r#"{"exp":2000003600}"#),
                account_id: None,
                source: AuthSource::EnvVar,
            };
            evaluate_doctor_auth(Ok(creds), true, false, Some(2_000_000_000), None, None)
        };
        let linux = LinuxCapabilities {
            session: opendyv_platform::LinuxSessionProbe {
                xdg_session_type: Some("x11".into()),
                wayland_display_set: false,
                wayland_socket_inherited: false,
                wayland_named_socket_present: false,
                x11_display_set: true,
            },
            portal: opendyv_platform::LinuxPortalProbe::default(),
            pipewire: opendyv_platform::LinuxPipeWireProbe::default(),
            x11: opendyv_platform::LinuxX11Probe {
                display_set: true,
                server_reachable: true,
                xtest_available: true,
                mit_shm_available: true,
            },
            ydotool: opendyv_platform::LinuxYdotoolProbe::default(),
            perfuncted: opendyv_platform::LinuxPerfunctedProbe::default(),
            audio: opendyv_platform::LinuxAudioProbe { accessible_input_nodes: 1, accessible_output_nodes: 1 },
        };
        let error = "cannot parse privacy preferences /synthetic-home/opendyv/preferences.json: unknown field `bank`";
        for status in [PreferencesStatus::Missing, PreferencesStatus::Loaded, PreferencesStatus::Error(error.into())] {
            let diag = simulated_platform_diag(
                opendyv_platform::DisplayServer::X11,
                opendyv_platform::InputBackendKind::Enigo,
                vec![sample_display()],
                sample_audio(),
                linux.clone(),
            );
            let mut diagnostics = sample_privacy(status.clone());
            let available = matches!(status, PreferencesStatus::Loaded);
            diagnostics.lock_monitor_available = available;
            diagnostics.at_spi_available = !available;
            let report = DoctorReport::new(diag, auth(), diagnostics);
            let json = report.to_json();
            let keys: Vec<_> = json.as_object().unwrap().keys().map(String::as_str).collect();
            assert_eq!(keys, ["auth", "ghost", "platform", "privacy", "readiness"]);
            let readiness: Vec<_> = json["readiness"].as_object().unwrap().keys().map(String::as_str).collect();
            assert_eq!(readiness, ["audio", "auth", "capture", "input", "overall"]);
            assert_eq!(json["readiness"]["overall"], "ready", "{status:?}");

            let privacy = &json["privacy"];
            assert_eq!(privacy["preferences"]["path"], "/synthetic-home/opendyv/preferences.json");
            assert_eq!(
                privacy["window_tracking"],
                serde_json::json!({"capability": "unavailable", "reason": "not built"})
            );
            let human = format_doctor_report_human(&report);
            assert_eq!(privacy["at_spi"], serde_json::json!({"available": !available}));
            assert_eq!(privacy["secret_scanning"], privacy["at_spi"]);
            let at_spi = if available { "unavailable" } else { "available" };
            assert!(human.contains(&format!("AT-SPI2      : {at_spi}")), "{human}");
            assert!(human.contains(&format!("Secret scan  : {at_spi}")), "{human}");
            assert_eq!(privacy["lock_monitor"], serde_json::json!({"available": available}));
            let label = if available { "available" } else { "unavailable" };
            assert!(human.contains(&format!("Lock monitor : {label}")), "{human}");
            assert!(human.contains("Tracking     : unavailable (not built)"), "{human}");
            match &status {
                PreferencesStatus::Error(error) => {
                    assert_eq!(privacy["preferences"]["status"], "error");
                    assert_eq!(privacy["preferences"]["error"], error.as_str());
                    assert_eq!(privacy["active_profile"], serde_json::Value::Null);
                    assert_eq!(privacy["has_app_rules"], serde_json::Value::Null);
                    assert!(human.contains("Preferences  : unusable: cannot parse"), "{human}");
                    assert!(!human.contains("Profile      :"), "{human}");
                }
                _ => {
                    assert_eq!(privacy["preferences"]["status"], status_label(&status));
                    assert_eq!(privacy["preferences"]["error"], serde_json::Value::Null);
                    assert_eq!(privacy["active_profile"], "Strict");
                    assert_eq!(
                        (&privacy["has_app_rules"], &privacy["has_regions"]),
                        (&serde_json::json!(true), &serde_json::json!(false))
                    );
                    assert!(human.contains("Profile      : Strict (app rules: yes, regions: no)"), "{human}");
                }
            }

            let mcp = report.to_mcp_json();
            for key in ["platform", "ghost", "auth", "readiness"] {
                assert_eq!(mcp[key], json[key]);
            }
            assert!(mcp["privacy"].get("preferences").is_none() && mcp["privacy"].get("active_profile").is_none());
            assert_eq!(mcp["privacy"]["has_app_rules"], privacy["has_app_rules"]);
            let rendered = mcp.to_string();
            assert!(!rendered.contains("synthetic-home") && !rendered.contains("bank"), "{rendered}");
        }
    }

    #[test]
    fn doctor_reports_the_screen_overlay_without_changing_readiness() {
        let creds = Credentials {
            access_token: synthetic_jwt(r#"{"exp":2000003600}"#),
            account_id: None,
            source: AuthSource::EnvVar,
        };
        let auth = || evaluate_doctor_auth(Ok(creds.clone()), true, false, Some(2_000_000_000), None, None);
        let gnome = "the compositor has no wlr-layer-shell (GNOME has none) to draw above other windows";
        let cases = [
            (
                AnnotationCapability::Available { backend: "wlr-layer-shell".into() },
                serde_json::json!({"status": "available", "backend": "wlr-layer-shell"}),
                "Screen overlay : available (wlr-layer-shell)".to_string(),
            ),
            (
                AnnotationCapability::Unavailable { reason: gnome.into() },
                serde_json::json!({"status": "unavailable", "reason": gnome}),
                format!("Screen overlay : unavailable ({gnome})"),
            ),
            (
                AnnotationCapability::Unknown { reason: "the compositor did not answer in time".into() },
                serde_json::json!({"status": "unknown", "reason": "the compositor did not answer in time"}),
                "Screen overlay : unknown (the compositor did not answer in time)".to_string(),
            ),
        ];
        let mut readiness = Vec::new();
        for (capability, json, line) in cases {
            let mut diag = simulated_platform_diag(
                opendyv_platform::DisplayServer::Wayland,
                opendyv_platform::InputBackendKind::LinuxWaylandPortal,
                vec![sample_display()],
                sample_audio(),
                LinuxCapabilities::default(),
            );
            diag.desktop_annotations = capability;
            let report = DoctorReport::new(diag, auth(), sample_privacy(PreferencesStatus::Missing));
            assert_eq!(report.to_json()["platform"]["desktop_annotations"], json);
            assert_eq!(report.to_mcp_json()["platform"]["desktop_annotations"], json);
            let human = format_doctor_report_human(&report);
            assert!(human.contains(&line), "{human}");
            readiness.push(report.to_json()["readiness"].clone());
        }
        assert!(readiness.windows(2).all(|pair| pair[0] == pair[1]), "the overlay changed readiness: {readiness:?}");
    }

    fn status_label(status: &PreferencesStatus) -> &'static str {
        match status {
            PreferencesStatus::Missing => "missing",
            PreferencesStatus::Loaded => "loaded",
            PreferencesStatus::Error(_) => "error",
        }
    }

    #[test]
    fn doctor_report_wayland_ready_never_exposes_tokens_account_id_claims_or_paths() {
        let jwt = synthetic_jwt(r#"{"exp":2000003600,"secret":"synthetic-claim-secret"}"#);
        let creds = Credentials {
            access_token: jwt.clone(),
            account_id: Some("acct-synthetic-private".into()),
            source: AuthSource::CodexAuthFile(std::path::PathBuf::from("/home/private-user/.codex/auth.json")),
        };
        let auth = evaluate_doctor_auth(Ok(creds), true, false, Some(2_000_000_000), None, None);

        let linux = LinuxCapabilities {
            session: opendyv_platform::LinuxSessionProbe {
                xdg_session_type: Some("wayland".into()),
                wayland_display_set: true,
                wayland_socket_inherited: false,
                wayland_named_socket_present: true,
                x11_display_set: false,
            },
            portal: opendyv_platform::LinuxPortalProbe {
                session_bus_available: true,
                portal_service_running: true,
                portal_service_activatable: true,
                screencast: opendyv_platform::PortalScreenCastProbe {
                    present: true,
                    version: Some(4),
                    supports_monitor_source: Some(true),
                    supports_window_source: Some(true),
                },
                remote_desktop: opendyv_platform::PortalRemoteDesktopProbe {
                    present: true,
                    version: Some(2),
                    supports_eis: true,
                    supports_pointer_and_keyboard: Some(true),
                },
                libei_socket_reachable: false,
            },
            pipewire: opendyv_platform::LinuxPipeWireProbe { socket_present: true, socket_accessible: true },
            x11: opendyv_platform::LinuxX11Probe::default(),
            ydotool: opendyv_platform::LinuxYdotoolProbe::default(),
            perfuncted: opendyv_platform::LinuxPerfunctedProbe::default(),
            audio: opendyv_platform::LinuxAudioProbe { accessible_input_nodes: 1, accessible_output_nodes: 1 },
        };
        let diag = simulated_platform_diag(
            opendyv_platform::DisplayServer::Wayland,
            opendyv_platform::InputBackendKind::LinuxWaylandPortal,
            vec![sample_display()],
            sample_audio(),
            linux,
        );

        let mut report = DoctorReport::new(diag, auth, sample_privacy(PreferencesStatus::Missing));
        report.ghost = GhostReadiness {
            check: ReadinessCheck {
                status: ReadinessStatus::Unavailable,
                summary: "Missing sway".into(),
                remediation: vec!["Install sway on PATH".into()],
            },
            systemd_run: false,
            cow_home: ReadinessCheck {
                status: ReadinessStatus::Unavailable,
                summary: "Missing bwrap".into(),
                remediation: vec![],
            },
        };
        let json_val = report.to_json();
        let json_str = serde_json::to_string_pretty(&json_val).unwrap();
        let human = format_doctor_report_human(&report);

        assert_eq!(json_val["ghost"]["cow_home"]["status"], "unavailable");
        assert!(human.contains("Ghost home     : [UNAVAILABLE] Missing bwrap"));
        assert_eq!(json_val["ghost"]["check"]["status"], "unavailable");
        assert_eq!(json_val["ghost"]["systemd_run"], false);
        assert!(human.contains("Ghost tools    : [UNAVAILABLE] Missing sway"));
        assert!(human.contains("Install sway on PATH"));
        assert_eq!(json_val["readiness"]["overall"], serde_json::json!("ready"));
        assert_eq!(json_val["readiness"]["capture"]["status"], serde_json::json!("ready"));
        assert_eq!(json_val["readiness"]["input"]["status"], serde_json::json!("ready"));
        assert_eq!(json_val["readiness"]["audio"]["status"], serde_json::json!("ready"));
        assert_eq!(json_val["readiness"]["auth"]["status"], serde_json::json!("ready"));
        assert_eq!(json_val["auth"]["authenticated"], serde_json::json!(true));
        assert_eq!(json_val["auth"]["account_id_present"], serde_json::json!(true));
        assert!(json_val["auth"].get("account_id").is_none());
        assert_eq!(json_val["auth"]["source"], serde_json::json!("codex_auth_file"));
        assert_eq!(json_val["auth"]["freshness"]["status"], serde_json::json!("valid"));
        assert_eq!(json_val["auth"]["freshness"]["expires_at_unix"], serde_json::json!(2_000_003_600));
        assert_eq!(json_val["auth"]["freshness"]["seconds_remaining"], serde_json::json!(3_600));

        assert!(human.contains("Overall      : READY"), "{human}");
        assert!(!human.contains("Remediation"), "ready report should omit remediation: {human}");

        for rendered in [&json_str, &human] {
            assert!(!rendered.contains(&jwt), "leaked JWT: {rendered}");
            assert!(!rendered.contains("synthetic-claim-secret"), "leaked claim: {rendered}");
            assert!(!rendered.contains("synthetic_sig_value"), "leaked signature: {rendered}");
            assert!(!rendered.contains("acct-synthetic-private"), "leaked account_id: {rendered}");
            assert!(!rendered.contains("private-user"), "leaked filesystem path: {rendered}");
        }
    }

    #[test]
    fn doctor_auth_freshness_variants_and_error_redaction() {
        let now = 2_000_000_000i64;

        let near_creds = Credentials {
            access_token: synthetic_jwt(r#"{"exp":2000000120}"#),
            account_id: None,
            source: AuthSource::CodexAuthFile(std::path::PathBuf::from("/tmp/auth.json")),
        };
        let near = evaluate_doctor_auth(Ok(near_creds), true, false, Some(now), None, None);
        assert!(near.authenticated);
        assert_eq!(near.status, ReadinessStatus::Degraded);
        assert!(matches!(near.freshness, Some(TokenFreshness::NearExpiry { .. })));
        assert!(near.remediation.iter().any(|h| h.contains("opendyv auth")));

        let expired_creds = Credentials {
            access_token: synthetic_jwt(r#"{"exp":1999999900}"#),
            account_id: Some("acct-expired".into()),
            source: AuthSource::EnvVar,
        };
        let expired = evaluate_doctor_auth(Ok(expired_creds), false, false, Some(now), None, None);
        assert!(!expired.authenticated);
        assert_eq!(expired.status, ReadinessStatus::Unavailable);
        assert!(matches!(expired.freshness, Some(TokenFreshness::Expired { .. })));
        assert!(expired.remediation.iter().any(|h| h.contains("OPENDYV_ACCESS_TOKEN")));

        let malformed_creds = Credentials {
            access_token: "hdr.!!!not-base64!!!.sig".into(),
            account_id: None,
            source: AuthSource::EnvVar,
        };
        let malformed = evaluate_doctor_auth(Ok(malformed_creds), false, false, Some(now), None, None);
        assert!(!malformed.authenticated);
        assert_eq!(malformed.status, ReadinessStatus::Unavailable);
        assert_eq!(malformed.freshness, Some(TokenFreshness::Malformed));

        let non_jwt_creds =
            Credentials { access_token: "opaque-synthetic-token".into(), account_id: None, source: AuthSource::EnvVar };
        let non_jwt = evaluate_doctor_auth(Ok(non_jwt_creds), false, false, Some(now), None, None);
        assert!(non_jwt.authenticated);
        assert_eq!(non_jwt.status, ReadinessStatus::Degraded);
        assert_eq!(non_jwt.freshness, Some(TokenFreshness::NonJwt));
        assert!(non_jwt.remediation.iter().any(|h| h.contains("opendyv probe")));

        // Missing auth.json with codex CLI present suggests checking Codex session.
        let leaked_err = AuthError::NotSignedIn("bad secret-env-tok acct-env-id \x1b[31m".into());
        let err_report =
            evaluate_doctor_auth(Err(leaked_err), true, true, Some(now), Some("secret-env-tok"), Some("acct-env-id"));
        assert!(!err_report.authenticated);
        assert_eq!(err_report.status, ReadinessStatus::Unavailable);
        let err_text = err_report.error.as_deref().unwrap();
        assert!(!err_text.contains("secret-env-tok"), "{err_text}");
        assert!(!err_text.contains("acct-env-id"), "{err_text}");
        assert!(!err_text.contains('\x1b'), "{err_text:?}");
        assert!(err_report.remediation.iter().any(|h| h.contains("opendyv auth status")));

        // Existing unusable auth.json (e.g. API key mode) with codex CLI present must NOT claim no auth.json found.
        let apikey_err = AuthError::NotSignedIn("Codex is using an API key; Skydive requires ChatGPT sign-in.".into());
        let apikey_report = evaluate_doctor_auth(Err(apikey_err), true, false, Some(now), None, None);
        assert!(!apikey_report.authenticated);
        assert_eq!(apikey_report.status, ReadinessStatus::Unavailable);
        assert!(apikey_report.summary.contains("API key"), "{}", apikey_report.summary);
        assert!(!apikey_report.summary.contains("no auth.json found"), "{}", apikey_report.summary);
    }

    #[test]
    fn doctor_human_report_includes_remediation_for_x11_missing_xtest_and_headless() {
        let valid_auth = evaluate_doctor_auth(
            Ok(Credentials {
                access_token: synthetic_jwt(r#"{"exp":2000003600}"#),
                account_id: None,
                source: AuthSource::EnvVar,
            }),
            false,
            false,
            Some(2_000_000_000),
            None,
            None,
        );

        let x11_linux = LinuxCapabilities {
            session: opendyv_platform::LinuxSessionProbe {
                xdg_session_type: Some("x11".into()),
                wayland_display_set: false,
                wayland_socket_inherited: false,
                wayland_named_socket_present: false,
                x11_display_set: true,
            },
            x11: opendyv_platform::LinuxX11Probe {
                display_set: true,
                server_reachable: true,
                xtest_available: false,
                mit_shm_available: true,
            },
            ..LinuxCapabilities::default()
        };
        let x11_diag = simulated_platform_diag(
            opendyv_platform::DisplayServer::X11,
            opendyv_platform::InputBackendKind::Enigo,
            vec![sample_display()],
            sample_audio(),
            x11_linux,
        );
        let x11_report = DoctorReport::new(x11_diag, valid_auth, sample_privacy(PreferencesStatus::Missing));
        assert_eq!(x11_report.readiness.overall, ReadinessStatus::Unavailable);
        let x11_human = format_doctor_report_human(&x11_report);
        assert!(x11_human.contains("XTEST=no, MIT-SHM=yes"), "{x11_human}");
        assert!(x11_human.contains("xdpyinfo | grep -i xtest"), "{x11_human}");

        let headless_auth = evaluate_doctor_auth(
            Err(AuthError::LegacyOverride("MYDIVE_ACCESS_TOKEN to OPENDYV_ACCESS_TOKEN")),
            false,
            false,
            Some(2_000_000_000),
            None,
            None,
        );
        let headless_diag = simulated_platform_diag(
            opendyv_platform::DisplayServer::Headless,
            opendyv_platform::InputBackendKind::DryRun,
            Vec::new(),
            Vec::new(),
            LinuxCapabilities::default(),
        );
        let headless_report =
            DoctorReport::new(headless_diag, headless_auth, sample_privacy(PreferencesStatus::Missing));
        let headless_human = format_doctor_report_human(&headless_report);
        assert!(headless_human.contains("Overall      : UNAVAILABLE"), "{headless_human}");
        assert!(headless_human.contains("opendyv run --no-video --dry-run"), "{headless_human}");
        assert!(headless_human.contains("MYDIVE_ACCESS_TOKEN to OPENDYV_ACCESS_TOKEN"), "{headless_human}");
    }
}
