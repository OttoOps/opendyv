use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, Result};
use clap::Parser;
use opendyv_lab::mock::{CannedAnswerer, DEFAULT_SESSION_ID, MockConfig, MockServer};
use serde_json::Value;

#[derive(Debug, Parser)]
#[command(
    name = "opendyv-mock",
    about = "Mock Skydive backend and signaling server on 127.0.0.1 for offline opendyv testing"
)]
struct Args {
    #[arg(long, default_value_t = 0, help = "Port to bind on 127.0.0.1; 0 picks a free one")]
    port: u16,

    #[arg(long, help = "JSON file served from GET /backend-api/tbo/primary")]
    tbo_json: Option<PathBuf>,

    #[arg(long, help = "JSON file served from GET /backend-api/wham/usage")]
    usage_json: Option<PathBuf>,

    #[arg(long, help = "SDP file returned as the answer to every POST /realtime/sd offer")]
    answer_sdp: Option<PathBuf>,

    #[arg(long, default_value = DEFAULT_SESSION_ID, help = "Session ID carried by every answer")]
    session_id: String,
}

fn read_json(path: &Path) -> Result<Value> {
    let text = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parsing {}", path.display()))
}

#[tokio::main]
async fn main() -> Result<()> {
    let args = Args::parse();
    let mut config = MockConfig { session_id: args.session_id, ..MockConfig::default() };
    if let Some(path) = &args.tbo_json {
        config.tbo_primary = Some(read_json(path)?);
    }
    if let Some(path) = &args.usage_json {
        config.usage = read_json(path)?;
    }
    if let Some(path) = &args.answer_sdp {
        let sdp = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        config.answerer = Arc::new(CannedAnswerer::new(sdp));
    }

    let server = MockServer::start_on(config, args.port).await.context("binding the mock server")?;
    println!("opendyv-mock listening on {}", server.addr());
    println!("backend base: {}", server.backend_base_url());
    println!("signaling:    {}", server.signaling_url());

    tokio::signal::ctrl_c().await.context("waiting for Ctrl-C")?;
    server.shutdown().await;
    Ok(())
}
