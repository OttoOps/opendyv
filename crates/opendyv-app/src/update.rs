#[cfg(unix)]
mod accounts;
mod apply;
mod archive;
pub mod check;
mod install;
mod overlay;
mod release;
mod verify;
#[cfg(windows)]
mod windows;

use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
pub use check::cli_notice;
use check::{available, dismiss};
use install::Install;
pub use overlay::UpdateNotice;
use semver::Version;

pub(crate) const STORE: &str = "Use Microsoft Store > Library to check for and install updates to opendyv.";

#[cfg(windows)]
pub(crate) use windows::has_package_identity as packaged;

#[cfg(not(windows))]
pub(crate) fn packaged() -> Result<bool> {
    Ok(false)
}

#[derive(Debug, clap::Args)]
pub struct Args {
    #[arg(
        long,
        help = "Report versions only. Exit 10 if an update is available, 0 if current, 1 on error, 2 on invalid usage"
    )]
    check: bool,
    #[arg(long, value_name = "vX.Y.Z", value_parser = stable, help = "Target a specific release, including an older one")]
    version: Option<Version>,
    #[arg(
        long,
        conflicts_with_all = ["check", "version"],
        help = "Hide the update notice for the newest known release until a newer one is out"
    )]
    dismiss: bool,
    #[arg(long, hide = true, conflicts_with_all = ["check", "version", "dismiss"])]
    refresh_cache: bool,
}

fn stable(input: &str) -> Result<Version, &'static str> {
    Version::parse(input.strip_prefix('v').unwrap_or(input))
        .ok()
        .filter(|v| v.pre.is_empty() && v.build.is_empty())
        .ok_or("expected a stable version like v1.2.3 or 1.2.3")
}

fn installed() -> Version {
    Version::parse(env!("CARGO_PKG_VERSION")).expect("package version is semver")
}

pub(crate) fn managed_instructions(manager: &str) -> String {
    format!("Use {manager} to update this installation of opendyv.")
}

async fn resolve(
    releases: &release::Releases,
    version: Option<Version>,
    install: Option<&Install>,
) -> Result<release::Release> {
    let archive_target =
        if matches!(install, Some(Install::Managed(_))) { None } else { Some(release::current_target()?) };
    tokio::time::timeout(Duration::from_secs(30), releases.resolve(version, archive_target))
        .await
        .context("release lookup timed out")?
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Installed {
    Current,
    Managed(&'static str),
    Updated(Vec<&'static str>),
}

/// Installs the latest stable release over a standalone binary without printing, as
/// `opendyv update` does, or names the package manager of a managed one. The running process
/// keeps running its old image until it restarts. A Microsoft Store package gets the Store's
/// instruction as its error.
pub(crate) async fn install_latest(interrupted: impl Future<Output = ()>) -> Result<(Version, Version, Installed)> {
    if packaged()? {
        anyhow::bail!(STORE);
    }
    tokio::pin!(interrupted);
    let installed = installed();
    let releases = release::Releases::from_env()?;
    let lookup = async {
        let (detected, detection) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || detected.send(install::detect()));
        let install = detection.await.context("install detection stopped")??;
        let release = resolve(&releases, None, Some(&install)).await?;
        anyhow::Ok((install, release))
    };
    let (install, release) = tokio::select! {
        found = lookup => found?,
        () = &mut interrupted => anyhow::bail!("update interrupted"),
    };
    let latest = release.version;
    if installed >= latest {
        return Ok((installed, latest, Installed::Current));
    }
    let outcome = match install {
        Install::Managed(manager) => Installed::Managed(manager),
        Install::Standalone(install) => {
            let asset = release.asset.context("missing release archive")?;
            let mut notes = Vec::new();
            apply::apply(install, &releases, &asset, &latest, interrupted, |note| notes.push(note)).await?;
            check::installed_over(&latest);
            Installed::Updated(notes)
        }
    };
    Ok((installed, latest, outcome))
}

pub async fn run(args: Args) -> Result<ExitCode> {
    if args.refresh_cache {
        check::refresh().await;
        return Ok(ExitCode::SUCCESS);
    }
    if args.dismiss {
        match available().filter(|update| !update.dismissed) {
            Some(update) => {
                dismiss(&update.latest)?;
                println!("Dismissed the notice for opendyv {}.", update.latest);
            }
            None => println!("No update notice to dismiss."),
        }
        return Ok(ExitCode::SUCCESS);
    }
    let installed = installed();
    let releases = release::Releases::from_env()?;
    let requested = args.version.is_some();
    let install = if args.check { None } else { Some(install::detect()?) };
    let release = resolve(&releases, args.version, install.as_ref()).await?;
    let target = release.version;
    let label = if requested { "requested" } else { "latest stable" };
    println!("opendyv installed: {installed}, {label}: {target}");

    if installed == target || (!requested && installed > target) {
        let ahead = if installed > target { " (ahead of latest stable)" } else { "" };
        println!("opendyv is up to date{ahead}.");
        return Ok(ExitCode::SUCCESS);
    }
    match install {
        None => {
            println!("{} available.", if installed > target { "Requested downgrade" } else { "Update" });
            return Ok(ExitCode::from(10));
        }
        Some(Install::Managed(manager)) => println!("{}", managed_instructions(manager)),
        Some(Install::Standalone(install)) => {
            let asset = release.asset.context("missing release archive")?;
            let interrupted = apply::signals()?;
            apply::apply(install, &releases, &asset, &target, interrupted, |note| println!("{note}")).await?;
            check::installed_over(&target);
            println!("Updated opendyv to {target}.");
        }
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_canonical_stable_versions_compare_numerically() {
        assert_eq!(stable("v1.2.3"), stable("1.2.3"));
        assert!(stable("1.10.0").unwrap() > stable("1.9.99").unwrap());
        for bad in [
            "v",
            "vv1.2.3",
            "+1.0.0",
            "1.2",
            "1.2.3.4",
            "01.2.3",
            "1.02.3",
            "1.0.03",
            "1.2.3-rc1",
            "1.2.3+build",
            "1.2.3 ",
            " 1.2.3",
            "١.2.3",
            "18446744073709551616.0.0",
        ] {
            assert!(stable(bad).is_err(), "{bad}");
        }
    }
}
