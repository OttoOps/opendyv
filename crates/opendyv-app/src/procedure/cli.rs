use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Result, ensure};
use clap::{Args, Subcommand};
use tokio::sync::watch;
use uuid::Uuid;

use super::modes::{Mode, Session};
use super::{Bindings, MAX_BYTES, Procedure};

#[derive(Debug, Args)]
pub(crate) struct Use {
    file: PathBuf,
    #[arg(long, value_name = "FILE", help = "Local JSON object of input names to strings (never saved)")]
    bindings: Option<PathBuf>,
    #[arg(long, help = "Trusted local UI observer on 127.0.0.1 (one fresh JSON snapshot per connection)")]
    ui_port: Option<u16>,
    #[arg(long, default_value = "", help = "Exact trusted observer subtree (application/window/ancestor)")]
    ui_scope: String,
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

fn bindings(path: Option<&Path>) -> Result<Bindings> {
    let Some(path) = path else { return Ok(Bindings::new()) };
    ensure!(path.is_file(), "bindings file unavailable");
    let mut bytes = Vec::new();
    std::fs::File::open(path)?.take(MAX_BYTES as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES, "bindings too large");
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid bindings JSON"))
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
    let mut session = Session {
        mode,
        procedure: Procedure::open(&args.file)?,
        values: bindings(args.bindings.as_deref())?,
        ui_port: args.ui_port,
        scope: args.ui_scope,
        overlay: Arc::default(),
        canvas: watch::channel((0, 0)).0,
        cancel,
    };
    {
        let task = session.start(|line| println!("{line}"), crate::runner::confirm_procedure());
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
