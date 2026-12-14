mod gui;
mod runner;

use std::sync::Arc;

use anyhow::Result;
use clap::{Parser, Subcommand};
use tracing_subscriber::EnvFilter;

use opendyv_auth::{BackendClient, resolve_credentials, start_codex_login};
use opendyv_platform::{DesktopCommandExecutor, ExecutorConfig, OverlayState, collect_diagnostics, primary_display};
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
    Probe,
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
    tracing_subscriber::fmt().with_env_filter(filter).init();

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
        Commands::Probe => cmd_probe().await?,
        Commands::Run { prompt, signaling_url, model, reasoning, fps, max_width, dry_run, no_video } => {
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
            })
            .await?;
        }
        Commands::Gui { signaling_url, dry_run } => {
            gui::launch_gui(signaling_url, dry_run)?;
        }
        Commands::Exec { command, dry_run } => {
            let parsed = parse_dsl_line(&command)?;
            let display = primary_display().unwrap_or(opendyv_platform::DisplayInfo {
                id: 0,
                name: "Fallback".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
                is_primary: true,
            });
            let overlay = Arc::new(OverlayState::new());
            let exec = DesktopCommandExecutor::new(ExecutorConfig { dry_run, display, force_backend: None }, overlay)?;
            let result = exec.execute("local-exec", &parsed).await;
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
        Err(err) => {
            println!("Not signed in: {err}");
            println!("Run `opendyv auth login` or `codex login` to authenticate.");
        }
    }
    Ok(())
}

async fn cmd_probe() -> Result<()> {
    let creds = resolve_credentials().await?;
    let client = BackendClient::new()?;
    println!("Probing Skydive backend endpoints...");
    match client.fetch_tbo_primary(&creds).await {
        Ok(engine) => {
            println!("tbo/primary OK:");
            println!("{}", serde_json::to_string_pretty(&engine.raw)?);
        }
        Err(err) => {
            println!("tbo/primary error: {err}");
        }
    }
    match client.fetch_usage(&creds).await {
        Ok(usage) => {
            println!("wham/usage OK (plan={:?}, rate_limit_reached={:?})", usage.plan_type, usage.rate_limit_reached);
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
