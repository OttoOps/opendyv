use std::fs::File;
use std::io::{self, Read, Seek};
#[cfg(unix)]
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use same_file::Handle;
use semver::Version;
use sha2::{Digest, Sha256};
use tempfile::Builder;
#[cfg(unix)]
use tempfile::NamedTempFile;

use super::install::Standalone;
use super::release::{Asset, Releases};
use super::{archive, verify};

/// Resolves when the user interrupts or terminates the command. Registering replaces the default
/// action of these signals for the rest of the process, so only the CLI calls it.
pub(super) fn signals() -> io::Result<impl Future<Output = ()>> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        Ok(async move {
            tokio::select! {
                _ = interrupt.recv() => (),
                _ = terminate.recv() => (),
                _ = hangup.recv() => (),
            }
        })
    }
    #[cfg(windows)]
    {
        let mut ctrl_c = tokio::signal::windows::ctrl_c()?;
        Ok(async move {
            ctrl_c.recv().await;
        })
    }
}

pub(super) async fn apply(
    install: Standalone,
    releases: &Releases,
    asset: &Asset,
    version: &Version,
    interrupted: impl Future<Output = ()>,
    mut note: impl FnMut(&'static str),
) -> Result<()> {
    tokio::pin!(interrupted);

    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let dir = install.path.parent().context("missing installation directory")?;
    let mut builder = Builder::new();
    builder.prefix(".opendyv-update-");
    #[cfg(unix)]
    builder.permissions(std::fs::Permissions::from_mode(0o700));
    let scratch =
        builder.tempdir_in(dir).context("cannot create private scratch directory in installation directory")?;
    #[cfg(windows)]
    super::windows::private(Handle::from_path(scratch.path())?.as_file())?;
    let path = scratch.path().join(&asset.name);
    tokio::select! {
        biased;
        _ = &mut interrupted => bail!("update interrupted"),
        result = releases.download(asset, &path) => result?,
    }
    verify::provenance(&path, &mut interrupted, &mut note).await?;
    let probe = scratch.path().join(format!("opendyv{}", std::env::consts::EXE_SUFFIX));
    let mut file = File::create_new(&probe)?;
    archive::extract(&path, &asset.name, &mut file).context("cannot extract opendyv")?;
    #[cfg(unix)]
    file.set_permissions(std::fs::Permissions::from_mode(0o700))?;
    drop(file);
    let mut candidate = Handle::from_path(&probe)?;
    let size = candidate.as_file().metadata()?.len();
    let digest = hash(candidate.as_file_mut(), size)?;
    verify::binary(&probe, version, &mut interrupted).await?;
    ensure!(
        probe.symlink_metadata()?.is_file() && Handle::from_path(&probe)? == candidate,
        "staged executable changed during verification"
    );
    let mut staged = stage(dir)?;
    candidate.as_file_mut().rewind()?;
    io::copy(&mut candidate.as_file().take(size + 1), staged.as_file_mut())?;
    ensure!(hash(staged.as_file_mut(), size)? == digest, "staged executable changed during verification");
    #[cfg(unix)]
    install.preserve_permissions(staged.as_file())?;
    staged.as_file().sync_all()?;
    drop(candidate);
    scratch.close().context("cannot clean update scratch directory")?;
    tokio::select! {
        biased;
        _ = &mut interrupted => bail!("update interrupted"),
        _ = tokio::task::yield_now() => {
            install.check_target()?;
            replace(staged, &install.path).context("cannot replace opendyv, previous installation unchanged")
        }
    }
}

fn hash(file: &mut File, size: u64) -> Result<[u8; 32]> {
    file.rewind()?;
    let mut hash = Sha256::new();
    ensure!(io::copy(&mut file.take(size + 1), &mut hash)? == size, "staged executable changed during verification");
    Ok(hash.finalize().into())
}

#[cfg(unix)]
fn stage(dir: &Path) -> io::Result<NamedTempFile> {
    Builder::new().prefix(".opendyv-").tempfile_in(dir)
}

#[cfg(unix)]
fn replace(staged: NamedTempFile, target: &Path) -> io::Result<()> {
    staged.into_temp_path().persist(target).map_err(|error| error.error)
}

#[cfg(windows)]
use super::windows::{replace, stage};

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn rename_failure_leaves_the_original_executable_usable() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("opendyv");
        fs::write(&target, "#!/bin/sh\necho original\n").unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o700)).unwrap();
        let staged = stage(dir.path()).unwrap();
        fs::remove_file(staged.path()).unwrap();
        assert!(replace(staged, &target).is_err());
        let result = std::process::Command::new(target).output().unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, b"original\n");
    }
}
