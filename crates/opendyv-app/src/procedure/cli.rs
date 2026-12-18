use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, ensure};
use clap::{Args, Subcommand};
use opendyv_platform::{OverlayDrawable, OverlayState};
use tokio::sync::watch;
use uuid::Uuid;

use super::modes::{Mode, Session};
use super::{Bindings, MAX_BYTES, Procedure};
use crate::preferences::PrivacyOptions;
use crate::privacy_args::PrivacyArgs;

#[derive(Debug, Args)]
pub(crate) struct Use {
    file: PathBuf,
    #[arg(long, value_name = "FILE", help = "Local JSON object of input names to strings (never saved)")]
    bindings: Option<PathBuf>,
    #[arg(
        long,
        help = "Trusted UI observer on 127.0.0.1. Each snapshot must confirm owns_center for clicks by hit-testing across windows"
    )]
    ui_port: Option<u16>,
    #[arg(long, default_value = "", help = "Exact trusted observer subtree (application/window/ancestor)")]
    ui_scope: String,
    #[command(flatten)]
    privacy: PrivacyArgs,
}

#[derive(Debug, Subcommand)]
pub(crate) enum Command {
    #[command(about = "Print editable draft JSON and check its completeness without executing it")]
    Review { file: PathBuf },
    #[command(about = "Guide a person through the steps without controlling the desktop")]
    Teach(Use),
    #[command(about = "Preview actions and ask for consent before live control")]
    Run {
        #[command(flatten)]
        args: Use,
        #[arg(long, help = "Preview only, without opening desktop control")]
        dry_run: bool,
    },
    #[command(about = "Check an existing result without repeating the steps")]
    Verify(Use),
    #[command(about = "Teach on fresh inputs and save a verified copy after all checks pass")]
    Validate {
        #[command(flatten)]
        args: Use,
        #[arg(long, required = true, help = "Confirm author review of the edited draft")]
        reviewed: bool,
        #[arg(
            long,
            conflicts_with = "example_session",
            required_unless_present = "example_session",
            help = "Original JSON bindings file"
        )]
        example: Option<PathBuf>,
        #[arg(long, help = "For input-free procedures, the original session UUID")]
        example_session: Option<Uuid>,
        #[arg(long)]
        save_as: PathBuf,
    },
}

impl Command {
    pub(crate) fn privacy(&self) -> Option<&PrivacyArgs> {
        match self {
            Self::Review { .. } => None,
            Self::Teach(args) | Self::Verify(args) | Self::Run { args, .. } | Self::Validate { args, .. } => {
                Some(&args.privacy)
            }
        }
    }
}

fn bindings(path: Option<&Path>) -> Result<Bindings> {
    let Some(path) = path else { return Ok(Bindings::new()) };
    ensure!(path.is_file(), "bindings file unavailable");
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES, "bindings too large");
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid bindings JSON"))
}

fn target_map(items: &[OverlayDrawable], (width, height): (u32, u32)) -> Option<String> {
    let [OverlayDrawable::Rect { origin, normalized_origin: true, width: w, height: h, .. }] = items else {
        return None;
    };
    let cols = 48;
    let rows = (cols * u64::from(height) / (2 * u64::from(width.max(1)))).clamp(4, 24);
    let span = |start: f64, length: f64, cells: u64| {
        (start * cells as f64).floor() as u64..((start + length) * cells as f64).ceil() as u64
    };
    let x = span(origin.x, *w, cols);
    let y = span(origin.y, *h, rows);
    let edge = format!("+{}+", "-".repeat(cols as usize));
    let mut map = format!("Target (#) on primary display\n{edge}\n");
    for row in 0..rows {
        map.push('|');
        for col in 0..cols {
            map.push(if x.contains(&col) && y.contains(&row) { '#' } else { ' ' });
        }
        map.push_str("|\n");
    }
    map.push_str(&edge);
    Some(map)
}

pub(crate) async fn run(command: Command) -> Result<()> {
    let mut destination = None;
    let (args, mode) = match command {
        Command::Review { file } => {
            let mut procedure = Procedure::open(&file)?;
            println!("{}", procedure.editable()?);
            procedure.review()?;
            return Ok(());
        }
        Command::Teach(args) => (args, Mode::Teach),
        Command::Verify(args) => (args, Mode::Verify),
        Command::Run { args, dry_run } => (args, if dry_run { Mode::DryRun } else { Mode::Run }),
        Command::Validate { args, example, example_session, reviewed, save_as } => {
            ensure!(reviewed, "author review required");
            destination = Some(save_as);
            (args, Mode::Validate { example: bindings(example.as_deref())?, example_session })
        }
    };
    let (stop, cancel) = watch::channel(false);
    let overlay = Arc::<OverlayState>::default();
    let (canvas, size) = watch::channel((0, 0));
    let mut session = Session {
        mode,
        procedure: Procedure::open(&args.file)?,
        values: bindings(args.bindings.as_deref())?,
        ui_port: args.ui_port,
        scope: args.ui_scope,
        privacy: PrivacyOptions { cli: args.privacy.cli_privacy(), ..PrivacyOptions::default() },
        overlay: overlay.clone(),
        canvas,
        cancel,
    };
    {
        let mut previous = None;
        let report = |line| {
            println!("{line}");
            let map = target_map(&overlay.snapshot(), *size.borrow());
            if map != previous {
                if let Some(target) = &map {
                    println!("{target}");
                }
                previous = map;
            }
        };
        let task = session.start(report, crate::runner::confirm_procedure());
        tokio::pin!(task);
        tokio::select! {
            biased;
            _ = tokio::signal::ctrl_c() => {
                stop.send_replace(true);
                task.await?;
            }
            result = &mut task => result?,
        }
    }
    if let Some(path) = destination {
        session.procedure.save(&path)?;
        println!("Verified procedure saved");
    }
    Ok(())
}
