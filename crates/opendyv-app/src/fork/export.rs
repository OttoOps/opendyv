use std::ffi::{CString, OsStr};
use std::fs;
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

use anyhow::{Context, Result, ensure};

use super::checkpoint::Manifest;
use super::diff::Preview;
use super::workspace::{Workspace, WriteIsolation};
use super::{Root, fd_path, pin};

impl<G: WriteIsolation> Workspace<G> {
    pub fn export(&self, reviewed: &Preview, destination: &Path) -> Result<()> {
        ensure!(reviewed.branch == self.id, "preview belongs to another branch");
        let name = destination.file_name().context("expected a new directory name")?;
        let parent = destination.parent().context("missing destination parent")?;
        let parent = Root::open(if parent.as_os_str().is_empty() { Path::new(".") } else { parent })?;
        let target = parent.path.join(name);
        for protected in [&self.checkpoint.source, &self.checkpoint.storage] {
            protected.check_path()?;
            protected.check_mount(&parent)?;
            ensure!(!target.starts_with(&protected.path) && !protected.path.starts_with(&target), "overlapping export");
        }
        match fs::symlink_metadata(fd_path(&parent.handle).join(name)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
            Ok(_) => anyhow::bail!("destination already exists"),
        }
        let stage = parent.private_dir()?;
        let staging_name = stage.path().file_name().context("missing staging name")?;
        let staging = pin(Some(&parent.handle), Path::new(staging_name))?;
        let tree = fd_path(&staging).join("tree");
        fs::DirBuilder::new().mode(0o700).create(&tree)?;
        reviewed.snapshot.materialize(&tree, false)?;
        let _paused = self.guard.pause_writers()?;
        self.root.check_path()?;
        ensure!(Manifest::read(&self.root.handle)?.digest() == reviewed.digest(), "branch changed, review again");
        reviewed.snapshot.verify(&pin(Some(&staging), Path::new("tree"))?, false)?;
        self.checkpoint.source.check_path()?;
        self.checkpoint.storage.check_path()?;
        parent.check_path()?;
        publish(&parent, &staging, name)
    }
}

fn publish(parent: &Root, staging: &fs::File, name: &OsStr) -> Result<()> {
    let to = CString::new(name.as_bytes())?;
    // SAFETY: both names are single components and the buffers and directory fds outlive the syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            staging.as_raw_fd(),
            c"tree".as_ptr(),
            parent.handle.as_raw_fd(),
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error()).context("cannot publish without overwriting");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn atomic_publish_never_replaces_even_an_empty_directory_created_after_preflight() -> Result<()> {
        let base = tempfile::tempdir()?;
        let parent = Root::open(base.path())?;
        let stage = parent.private_dir()?;
        fs::create_dir(stage.path().join("tree"))?;
        fs::write(stage.path().join("tree/result"), "reviewed")?;
        let destination = base.path().join("winner");
        fs::create_dir(&destination)?;
        assert!(publish(&parent, &fs::File::open(stage.path())?, OsStr::new("winner")).is_err());
        assert_eq!(fs::read_dir(&destination)?.count(), 0);
        assert!(stage.path().join("tree/result").is_file());
        Ok(())
    }
}
