use std::env;
use std::io;
use std::path::Path;
use std::process::{Output, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use semver::Version;
use tokio::io::AsyncReadExt;
use tokio::process::Command;

async fn output(stop: &mut (impl Future + Unpin), cmd: &mut Command) -> io::Result<Output> {
    let mut child =
        cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped()).kill_on_drop(true).spawn()?;
    let result = tokio::select! {
        biased;
        _ = stop => Err(io::Error::new(io::ErrorKind::Interrupted, "update interrupted")),
        _ = tokio::time::sleep(Duration::from_secs(30)) => Err(io::ErrorKind::TimedOut.into()),
        result = collect(&mut child) => result,
    };
    if result.is_err() {
        child.kill().await?;
    }
    result
}

async fn collect(child: &mut tokio::process::Child) -> io::Result<Output> {
    let mut stdout = Vec::new();
    let mut stderr = Vec::new();
    let mut out = child.stdout.take().unwrap().take(65537);
    let mut err = child.stderr.take().unwrap().take(65537);
    let (_, _, status) = tokio::try_join!(out.read_to_end(&mut stdout), err.read_to_end(&mut stderr), child.wait())?;
    if stdout.len() > 65536 || stderr.len() > 65536 {
        return Err(io::Error::other("excessive command output"));
    }
    Ok(Output { status, stdout, stderr })
}

fn supported_gh(bytes: &[u8]) -> bool {
    let Some(version) = std::str::from_utf8(bytes)
        .ok()
        .and_then(|text| text.strip_prefix("gh version "))
        .and_then(|text| text.split_ascii_whitespace().next())
        .and_then(|text| Version::parse(text).ok())
    else {
        return false;
    };
    version >= Version::new(2, 49, 0)
}

fn absent(program: &std::ffi::OsStr) -> bool {
    let path = Path::new(program);
    let missing = |file: &Path| file.symlink_metadata().is_err_and(|error| error.kind() == io::ErrorKind::NotFound);
    if path.components().count() > 1 {
        return missing(path);
    }
    env::var_os("PATH").is_some_and(|paths| {
        env::split_paths(&paths).all(|dir| {
            let path = dir.join(program);
            missing(&path) && (!cfg!(windows) || missing(&path.with_extension("exe")))
        })
    })
}

pub(super) async fn provenance(
    archive: &Path,
    stop: &mut (impl Future + Unpin),
    note: &mut impl FnMut(&'static str),
) -> Result<()> {
    let program = env::var_os("OPENDYV_GH").filter(|s| !s.is_empty()).unwrap_or_else(|| "gh".into());
    let gh = || {
        let mut command = Command::new(&program);
        command.env("GH_HOST", "github.com").env("GH_PROMPT_DISABLED", "1").env("NO_COLOR", "1");
        command
    };
    let version = match output(stop, gh().arg("--version")).await {
        Err(e) if e.kind() == io::ErrorKind::NotFound && absent(&program) => {
            note("Skipped provenance verification because gh is not installed.");
            return Ok(());
        }
        result => result.context("cannot run gh --version")?,
    };
    ensure!(
        version.status.success() && supported_gh(&version.stdout),
        "provenance verification requires gh 2.49 or newer"
    );

    let token =
        output(stop, gh().args(["auth", "token", "--hostname", "github.com"])).await.context("cannot probe gh auth")?;
    if !token.status.success() {
        let has_token = ["GH_TOKEN", "GITHUB_TOKEN"].iter().any(|key| env::var_os(key).is_some());
        if !has_token
            && token.status.code() == Some(1)
            && token.stdout.is_empty()
            && matches!(token.stderr.trim_ascii(), b"" | b"no oauth token found for github.com")
        {
            let config = output(stop, gh().args(["config", "get", "-h", "github.com", "user"]))
                .await
                .context("cannot probe gh config")?;
            if config.status.code() == Some(1)
                && config.stdout.is_empty()
                && config.stderr.trim_ascii() == b"could not find key \"user\""
            {
                note("Skipped provenance verification because gh is not signed in to github.com.");
                return Ok(());
            }
        }
        bail!("cannot confirm gh authentication for github.com, fix gh auth before updating");
    }
    ensure!(!token.stdout.trim_ascii().is_empty(), "gh auth returned no token for github.com");
    let result = output(
        stop,
        gh().args(["attestation", "verify"]).arg(archive).args(["-R", "OttoOps/opendyv", "--hostname", "github.com"]),
    )
    .await
    .context("cannot run gh attestation verify")?;
    ensure!(result.status.success(), "build provenance verification failed (gh attestation verify)");
    note("Verified build provenance for OttoOps/opendyv.");
    Ok(())
}

pub(super) async fn binary(path: &Path, version: &Version, stop: &mut (impl Future + Unpin)) -> Result<()> {
    let result = output(
        stop,
        Command::new(path)
            .arg("--version")
            .env_remove("GH_TOKEN")
            .env_remove("GITHUB_TOKEN")
            .env_remove("OPENDYV_ACCESS_TOKEN"),
    )
    .await
    .context("cannot run extracted opendyv --version")?;
    let line =
        result.stdout.strip_suffix(b"\r\n").or_else(|| result.stdout.strip_suffix(b"\n")).unwrap_or(&result.stdout);
    ensure!(
        result.status.success() && line == format!("opendyv {version}").as_bytes(),
        "extracted binary failed --version check, expected opendyv {version}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn require_a_recognizable_gh_version_with_attestation_support() {
        assert!(supported_gh(b"gh version 2.49.0 (date)\n"));
        assert!(supported_gh(b"gh version 2.107.0\n"));
        for version in ["gh version 2.48.9", "gh version 2.49.0-rc.1", "gh version unknown", "2.49.0"] {
            assert!(!supported_gh(version.as_bytes()));
        }
    }
}
