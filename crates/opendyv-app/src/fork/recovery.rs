use std::fs::{self, File, OpenOptions, Permissions};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, Result, ensure};
use tempfile::TempDir;
use uuid::Uuid;

use super::checkpoint::Checkpoint;
use super::{fd_path, pin};

const MARKER: &str = ".opendyv-lease-v1-";
const RANDOM_LEN: usize = 12;

pub(super) struct Lease {
    storage: File,
    id: Uuid,
}

impl Lease {
    pub fn acquire(checkpoint: &mut Checkpoint) -> Result<()> {
        let root = &mut checkpoint.storage;
        root.check_path()?;
        checkpoint.source.check_path()?;
        let storage = File::open(fd_path(&root.handle))?;
        let metadata = storage.metadata()?;
        // SAFETY: geteuid takes no arguments and has no preconditions.
        ensure!(
            metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o022 == 0,
            "fork storage must be owned by the user and writable only by the owner"
        );
        storage.try_lock().context("cannot exclusively lock fork storage")?;
        for entry in fs::read_dir(fd_path(&storage))? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(id) = name.to_str().and_then(|s| s.strip_prefix(MARKER)).and_then(|s| Uuid::parse_str(s).ok())
            else {
                continue;
            };
            let meta = entry.metadata()?;
            if name == format!("{MARKER}{id}").as_str()
                && meta.is_file()
                && meta.len() == 0
                && meta.nlink() == 1
                && meta.uid() == metadata.uid()
                && meta.mode() & 0o777 == 0o600
            {
                sweep(&storage, id)?;
            }
        }
        let id = Uuid::new_v4();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(fd_path(&storage).join(format!("{MARKER}{id}")))?;
        root.lease = Some(Self { storage, id });
        Ok(())
    }

    pub fn workspace(&self) -> Result<TempDir> {
        Ok(tempfile::Builder::new()
            .prefix(&format!(".opendyv-fork-{}-", self.id))
            .rand_bytes(RANDOM_LEN)
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(fd_path(&self.storage))?)
    }

    pub fn close(&self) -> Result<()> {
        sweep(&self.storage, self.id)
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn sweep(storage: &File, id: Uuid) -> Result<()> {
    let prefix = format!(".opendyv-fork-{id}-");
    for entry in fs::read_dir(fd_path(storage))? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(suffix) = name.to_str().and_then(|s| s.strip_prefix(&prefix)) else {
            continue;
        };
        if suffix.len() == RANDOM_LEN
            && suffix.bytes().all(|b| b.is_ascii_alphanumeric())
            && entry.file_type()?.is_dir()
        {
            remove_tree(storage, Path::new(&name))?;
        }
    }
    fs::remove_file(fd_path(storage).join(format!("{MARKER}{id}")))?;
    Ok(())
}

fn remove_tree(parent: &File, name: &Path) -> Result<()> {
    let directory = pin(Some(parent), name)?;
    let path = fd_path(&directory);
    fs::set_permissions(&path, Permissions::from_mode(0o700))?;
    for child in fs::read_dir(path)? {
        let child = child?;
        if child.file_type()?.is_dir() {
            remove_tree(&directory, Path::new(&child.file_name()))?;
        } else {
            fs::remove_file(child.path())?;
        }
    }
    fs::remove_dir(fd_path(parent).join(name))?;
    Ok(())
}
