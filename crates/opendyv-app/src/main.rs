mod gui;
mod runner;

use std::fmt::Write as _;
use std::io::Write as _;
use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand, ValueEnum};
use tracing_subscriber::EnvFilter;

use opendyv_auth::{
    AuthError, BackendClient, BackendErrorKind, Credentials, EngineDiscovery, UsageSummary, format_backend_error,
    resolve_credentials, sanitize_diagnostic_text, start_codex_login, validate_discovered_signaling_url,
};
use opendyv_platform::{
    DesktopCommandExecutor, ExecutorConfig, OverlayState, collect_diagnostics, detect_display_server,
    detect_input_backend, list_displays_detailed, primary_display,
};
use opendyv_protocol::{ReasoningEffort, parse_dsl_line};

use crate::runner::{RunOptions, run_session};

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
    /// Inspect OS, display server (Wayland/X11/Windows/macOS), monitors, audio, input backend, and auth
    Doctor {
        #[arg(long)]
        json: bool,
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
    Run {
        /// Optional initial prompt to send as soon as `session.created` arrives
        prompt: Option<String>,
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
        /// Disable screen capture/video stream (signaling & DataChannel only)
        #[arg(long)]
        no_video: bool,
        /// Emit batched startup/command timing telemetry.report events over the DataChannel
        #[arg(long)]
        telemetry_report: bool,
        /// STUN server URL (stun:host:port), repeatable; replaces the default stun:stun.l.google.com:19302
        #[arg(long = "ice-server", value_name = "URL", value_parser = parse_stun_url)]
        ice_servers: Vec<String>,
        /// Use no ICE servers: host candidates only, loopback included, for offline local use
        #[arg(long, conflicts_with = "ice_servers")]
        no_ice_servers: bool,
    },
    /// Launch the cross-platform floating Skydive launcher & overlay UI
    Gui {
        #[arg(long, env = "OPENDYV_SIGNALING_URL")]
        signaling_url: Option<String>,
        #[arg(long)]
        dry_run: bool,
    },
    /// Parse and execute one Skydive DSL command locally (for testing input/overlay backends)
    Exec {
        command: String,
        #[arg(long)]
        dry_run: bool,
    },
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

#[tokio::main]
async fn main() -> Result<()> {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr).init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Doctor { json } => cmd_doctor(json).await?,
        Commands::Auth { action } => match action.unwrap_or(AuthAction::Status) {
            AuthAction::Status => cmd_auth_status().await?,
            AuthAction::Login => {
                start_codex_login().await?;
                cmd_auth_status().await?;
            }
        },
        Commands::Probe { backend_url } => cmd_probe(backend_url.as_deref()).await?,
        Commands::Run {
            prompt,
            signaling_url,
            backend_url,
            no_discovery,
            model,
            reasoning,
            fps,
            max_width,
            dry_run,
            no_video,
            telemetry_report,
            ice_servers,
            no_ice_servers,
        } => {
            run_session(RunOptions {
                initial_prompt: prompt,
                signaling_url,
                backend_url,
                no_discovery,
                model,
                reasoning_effort: Some(reasoning.into()),
                fps,
                max_width,
                dry_run,
                no_video,
                send_telemetry_reports: telemetry_report,
                ice_servers: ice_server_override(ice_servers, no_ice_servers),
            })
            .await?;
        }
        Commands::Gui { signaling_url, dry_run } => {
            gui::launch_gui(signaling_url, dry_run)?;
        }
        Commands::Exec { command, dry_run } => {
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
            let overlay = Arc::new(OverlayState::new());
            let exec = DesktopCommandExecutor::new(
                ExecutorConfig { dry_run, display, force_backend: detected_backend },
                overlay,
            )?;
            let result = exec.execute("local-exec", &parsed).await;
            if let Err(err) = exec.release_all().await {
                tracing::warn!("Failed to release held inputs after exec: {err}");
            }
            println!("{}", serde_json::to_string_pretty(&result)?);
        }
    }

    Ok(())
}

async fn cmd_doctor(as_json: bool) -> Result<()> {
    let diag = collect_diagnostics();
    let auth_status = match resolve_credentials().await {
        Ok(creds) => serde_json::json!({
            "authenticated": true,
            "account_id": creds.account_id,
            "source": format!("{:?}", creds.source),
        }),
        Err(err) => serde_json::json!({
            "authenticated": false,
            "error": err.to_string(),
        }),
    };

    if as_json {
        let out = serde_json::json!({
            "platform": diag,
            "auth": auth_status,
        });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }

    println!("opendyv doctor ({}/{})", diag.os, diag.arch);
    println!("  Display server : {:?}", diag.display_server);
    println!("  Input backend  : {:?}", diag.input_backend);
    println!("  Displays       : {}", diag.displays.len());
    for d in &diag.displays {
        println!(
            "    - [{}] {} ({}x{} @ {},{} scale={} primary={})",
            d.id, d.name, d.width, d.height, d.x, d.y, d.scale_factor, d.is_primary
        );
    }
    println!("  Audio devices  : {}", diag.audio_devices.len());
    println!("  Auth           : {}", auth_status);
    for note in &diag.notes {
        println!("  Note           : {note}");
    }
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
    let (tbo_section, tbo_summary) = format_tbo_primary_section(&client, tbo_result, &creds)?;
    print!("{tbo_section}");
    let _ = std::io::stdout().flush();

    let usage_result = client.fetch_usage(&creds).await;
    let usage_section = format_usage_section(usage_result, &tbo_summary, &creds);
    print!("{usage_section}");
    let _ = std::io::stdout().flush();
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
    fn auth_status_only_suggests_login_for_non_migration_errors() {
        let migration = AuthError::LegacyOverride("MYDIVE_ACCOUNT_ID to OPENDYV_ACCOUNT_ID");
        assert_eq!(auth_status_error(&migration), migration.to_string());
        assert!(auth_status_error(&AuthError::NotSignedIn("no tokens".into())).contains("opendyv auth login"));

        let expired = AuthError::TokenExpired("OAuth access token expired.".into());
        let shown = auth_status_error(&expired);
        assert_eq!(shown, expired.to_string());
        assert_eq!(shown.matches("opendyv auth login").count(), 1, "{shown}");
    }

    fn run_ice(args: &[&str]) -> Option<Vec<String>> {
        let cli = Cli::try_parse_from([&["opendyv", "run"], args].concat()).unwrap();
        let Commands::Run { ice_servers, no_ice_servers, .. } = cli.command else { panic!("not a run command") };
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
        let Commands::Run { backend_url, no_discovery, .. } = cli.command else { panic!("not a run command") };
        assert_eq!(backend_url.as_deref(), Some("http://127.0.0.1:9000/backend-api"));
        assert!(no_discovery);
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
        let Commands::Run { reasoning, telemetry_report, .. } = cli.command else { panic!("not a run command") };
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
            let Commands::Run { reasoning, .. } = cli.command else { panic!("not a run command") };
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
        let Commands::Run { telemetry_report, .. } = cli.command else { panic!("not a run command") };
        assert!(telemetry_report);
    }
}
