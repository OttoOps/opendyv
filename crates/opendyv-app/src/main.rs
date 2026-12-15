mod gui;
mod runner;

use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use opendyv_auth::{AuthError, BackendClient, resolve_credentials, start_codex_login};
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
        /// Override Skydive signaling URL (defaults to https://chatgpt.com/realtime/sd)
        #[arg(long, env = "OPENDYV_SIGNALING_URL")]
        signaling_url: Option<String>,
        /// Optional model override
        #[arg(long)]
        model: Option<String>,
        /// Reasoning effort (none, xlow, low, medium, high, xhigh, max)
        #[arg(long, default_value = "medium")]
        reasoning: String,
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
            model,
            reasoning,
            fps,
            max_width,
            dry_run,
            no_video,
            ice_servers,
            no_ice_servers,
        } => {
            let effort = parse_reasoning(&reasoning);
            run_session(RunOptions {
                initial_prompt: prompt,
                signaling_url,
                model,
                reasoning_effort: effort,
                fps,
                max_width,
                dry_run,
                no_video,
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
        AuthError::LegacyOverride(_) => err.to_string(),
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

async fn cmd_probe(backend_url: Option<&str>) -> Result<()> {
    let client = match backend_url {
        Some(base) => BackendClient::with_base_url(base)?,
        None => BackendClient::new()?,
    };
    let creds = resolve_credentials().await?;
    println!("Probing Skydive backend endpoints at {} and {}...", client.tbo_primary_url(), client.usage_url());
    match client.fetch_tbo_primary(&creds).await {
        Ok(engine) => {
            println!("tbo/primary OK:");
            let mut raw = engine.raw;
            creds.redact_json(&mut raw);
            println!("{}", creds.redact(&serde_json::to_string_pretty(&raw)?));
        }
        Err(err) => {
            println!("tbo/primary error: {err}");
        }
    }
    match client.fetch_usage(&creds).await {
        Ok(usage) => {
            let plan = usage.plan_type.as_deref().map(|plan| creds.redact(plan));
            let summary = format!("plan={plan:?}, rate_limit_reached={:?}", usage.rate_limit_reached);
            println!("wham/usage OK ({})", creds.redact(&summary));
        }
        Err(err) => {
            println!("wham/usage error: {err}");
        }
    }
    Ok(())
}

fn parse_reasoning(s: &str) -> Option<ReasoningEffort> {
    match s.to_lowercase().as_str() {
        "none" => Some(ReasoningEffort::None),
        "xlow" => Some(ReasoningEffort::Xlow),
        "low" => Some(ReasoningEffort::Low),
        "medium" => Some(ReasoningEffort::Medium),
        "high" => Some(ReasoningEffort::High),
        "xhigh" => Some(ReasoningEffort::Xhigh),
        "2xhigh" => Some(ReasoningEffort::TwoXHigh),
        "3xhigh" => Some(ReasoningEffort::ThreeXHigh),
        "max" => Some(ReasoningEffort::Max),
        _ => Some(ReasoningEffort::Medium),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auth_status_only_suggests_login_for_non_migration_errors() {
        let migration = AuthError::LegacyOverride("MYDIVE_ACCOUNT_ID to OPENDYV_ACCOUNT_ID");
        assert_eq!(auth_status_error(&migration), migration.to_string());
        assert!(auth_status_error(&AuthError::NotSignedIn("no tokens".into())).contains("opendyv auth login"));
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
}
