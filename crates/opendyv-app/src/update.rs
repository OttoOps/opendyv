#[cfg(unix)]
mod accounts;
mod apply;
mod archive;
mod install;
mod release;
mod verify;
#[cfg(windows)]
mod windows;

use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result};
use install::Install;
use semver::Version;

#[derive(Debug, clap::Args)]
pub struct Args {
    #[arg(
        long,
        help = "Report versions only. Exit 10 if an update is available, 0 if current, 1 on error, 2 on invalid usage"
    )]
    check: bool,
    #[arg(long, value_name = "vX.Y.Z", value_parser = stable, help = "Target a specific release, including an older one")]
    version: Option<Version>,
}

fn stable(input: &str) -> Result<Version, &'static str> {
    Version::parse(input.strip_prefix('v').unwrap_or(input))
        .ok()
        .filter(|v| v.pre.is_empty() && v.build.is_empty())
        .ok_or("expected a stable version like v1.2.3 or 1.2.3")
}

pub async fn run(args: Args) -> Result<ExitCode> {
    let installed = Version::parse(env!("CARGO_PKG_VERSION"))?;
    let releases = release::Releases::from_env()?;
    let requested = args.version.is_some();
    let install = if args.check { None } else { Some(install::detect()?) };
    let archive_target =
        if matches!(install, Some(Install::Managed(_))) { None } else { Some(release::current_target()?) };
    let release = tokio::time::timeout(Duration::from_secs(30), releases.resolve(args.version, archive_target))
        .await
        .context("release lookup timed out")??;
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
        Some(Install::Managed(manager)) => println!("Use {manager} to update this installation of opendyv."),
        Some(Install::Standalone(install)) => {
            let asset = release.asset.context("missing release archive")?;
            apply::apply(install, &releases, &asset, &target).await?;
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
