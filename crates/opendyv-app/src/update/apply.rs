#[cfg(windows)]
use std::fs::File;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};
use same_file::Handle;
use semver::Version;
use tempfile::{Builder, TempPath};

use super::install::Standalone;
use super::release::{Asset, Releases};
use super::{archive, verify};

pub(super) async fn apply(install: Standalone, releases: &Releases, asset: &Asset, version: &Version) -> Result<()> {
    #[cfg(unix)]
    let interrupted = {
        use tokio::signal::unix::{SignalKind, signal};
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let mut hangup = signal(SignalKind::hangup())?;
        async move {
            tokio::select! {
                _ = interrupt.recv() => (),
                _ = terminate.recv() => (),
                _ = hangup.recv() => (),
            }
        }
    };
    #[cfg(windows)]
    let interrupted = tokio::signal::ctrl_c();

    let staged = tokio::select! {
        biased;
        _ = interrupted => bail!("update interrupted"),
        staged = prepare(&install, releases, asset, version) => staged?,
    };
    install.check_target()?;
    replace(staged, &install.path).context("cannot replace opendyv, previous installation unchanged")
}

async fn prepare(install: &Standalone, releases: &Releases, asset: &Asset, version: &Version) -> Result<TempPath> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let dir = install.path.parent().context("missing installation directory")?;
    let mut builder = Builder::new();
    builder.prefix(".opendyv-update-");
    #[cfg(unix)]
    builder.permissions(std::fs::Permissions::from_mode(0o700));
    let scratch =
        builder.tempdir_in(dir).context("cannot create private scratch directory in installation directory")?;
    let path = scratch.path().join(&asset.name);
    releases.download(asset, &path).await?;
    verify::provenance(&path).await?;
    let mut file = Builder::new().prefix(".opendyv-").suffix(std::env::consts::EXE_SUFFIX).tempfile_in(dir)?;
    archive::extract(&path, &asset.name, file.as_file_mut()).context("cannot extract opendyv")?;
    #[cfg(unix)]
    file.as_file().set_permissions(std::fs::Permissions::from_mode(0o700))?;
    file.as_file().sync_all()?;
    let candidate = Handle::from_path(file.path())?;
    let staged = file.into_temp_path();
    verify::binary(&staged, version).await?;
    ensure!(
        staged.symlink_metadata()?.is_file() && Handle::from_path(&staged)? == candidate,
        "staged executable changed during verification"
    );
    #[cfg(unix)]
    candidate.as_file().set_permissions(install.permissions()?)?;
    Ok(staged)
}

#[cfg(unix)]
fn replace(staged: TempPath, target: &Path) -> std::io::Result<()> {
    staged.persist(target).map_err(|error| error.error)
}

#[cfg(windows)]
fn replace(staged: TempPath, target: &Path) -> std::io::Result<()> {
    use std::mem::{offset_of, size_of, size_of_val};
    use std::os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_RENAME_INFO, FileRenameInfoEx, SetFileInformationByHandle,
    };
    use windows_sys::Win32::System::WindowsProgramming::{
        FILE_RENAME_FLAG_POSIX_SEMANTICS, FILE_RENAME_FLAG_REPLACE_IF_EXISTS,
    };

    let file = File::options().access_mode(DELETE).open(&staged)?;
    let name: Vec<u16> = target.as_os_str().encode_wide().collect();
    let length = size_of_val(name.as_slice());
    let bytes = size_of::<FILE_RENAME_INFO>() + length;
    let mut buffer = vec![0usize; bytes.div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // FILE_RENAME_INFO ends in a variable-length UTF-16 name. The zeroed allocation is pointer-aligned.
    let ok = unsafe {
        (*info).Anonymous.Flags = FILE_RENAME_FLAG_POSIX_SEMANTICS | FILE_RENAME_FLAG_REPLACE_IF_EXISTS;
        (*info).FileNameLength = length as u32;
        let dest = info.byte_add(offset_of!(FILE_RENAME_INFO, FileName)).cast::<u16>();
        dest.copy_from_nonoverlapping(name.as_ptr(), name.len());
        SetFileInformationByHandle(file.as_raw_handle(), FileRenameInfoEx, info.cast(), bytes as u32)
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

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
        let staged = tempfile::NamedTempFile::new_in(dir.path()).unwrap().into_temp_path();
        fs::remove_file(&staged).unwrap();
        assert!(replace(staged, &target).is_err());
        let result = std::process::Command::new(target).output().unwrap();
        assert!(result.status.success());
        assert_eq!(result.stdout, b"original\n");
    }
}
