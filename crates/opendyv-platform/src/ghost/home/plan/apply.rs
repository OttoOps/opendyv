use std::fs::{self, File, Permissions};
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::UNIX_EPOCH;

use anyhow::{Context, Result, bail, ensure};
use rustix::fs::{AtFlags, OFlags, RenameFlags, renameat_with, unlinkat};

use super::{Entry, Plan, entry, fd_path, open};

impl Plan {
    pub(in crate::ghost) fn apply(&self) -> Result<()> {
        if self.edits.is_empty() {
            return Ok(());
        }
        let started = self.started.duration_since(UNIX_EPOCH)?;
        for (path, edit) in &self.edits {
            if let Some(before) = &edit.before {
                ensure!(
                    before.changed < (started.as_secs() as i64, started.subsec_nanos() as i64),
                    "host entry changed during session: {path:?}"
                );
            }
        }
        let temp = tempfile::Builder::new()
            .prefix(".opendyv-keep-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(fd_path(&self.home))?;
        let stage = File::open(temp.path())?;
        let mut operations = Vec::new();
        for (idx, (path, edit)) in self.edits.iter().enumerate().rev() {
            if let Some(before) = &edit.before
                && edit.after.is_none()
            {
                operations.push(Operation { path, idx, before: Some(before), staged: None });
            }
        }
        for (idx, (path, edit)) in self.edits.iter().enumerate() {
            if let Some(after) = &edit.after {
                let slot = temp.path().join(idx.to_string());
                self.stage(path, after, &slot)?;
                let staged = Entry::from_meta(&slot.symlink_metadata()?)?;
                operations.push(Operation { path, idx, before: edit.before.as_ref(), staged: Some(staged) });
            }
        }
        ensure!(self.scan()? == self.edits, "HOME or ghost files changed since review");
        let backup = temp.keep();
        let recovery = self.path.join(backup.file_name().unwrap());
        for (i, op) in operations.iter().enumerate() {
            if let Err(error) = op.transfer(&self.home, &stage, false) {
                for done in operations[..i].iter().rev() {
                    if let Err(rollback) = done.transfer(&self.home, &stage, true) {
                        bail!("keep failed ({error}), rollback failed ({rollback}), recover files in {recovery:?}");
                    }
                }
                clean_slots(&operations, &stage, &backup, true)
                    .with_context(|| format!("keep failed ({error}), check {recovery:?}"))?;
                return Err(error).with_context(|| format!("cannot keep {:?}", op.path));
            }
        }
        clean_slots(&operations, &stage, &backup, false)
            .with_context(|| format!("changes kept, check remaining backups in {recovery:?}"))
    }

    fn stage(&self, path: &Path, after: &Entry, destination: &Path) -> Result<()> {
        if after.directory() {
            fs::create_dir(destination)?;
        } else {
            let mut source = open(&self.upper, path, OFlags::RDONLY | OFlags::NONBLOCK)?;
            ensure!(Entry::from_meta(&source.metadata()?)? == *after, "ghost file changed");
            let mut file = File::create_new(destination)?;
            io::copy(&mut source, &mut file)?;
            file.sync_all()?;
        }
        Ok(fs::set_permissions(destination, Permissions::from_mode(after.mode & 0o777))?)
    }
}

struct Operation<'a> {
    path: &'a Path,
    idx: usize,
    before: Option<&'a Entry>,
    staged: Option<Entry>,
}

impl Operation<'_> {
    fn transfer(&self, home: &File, stage: &File, undo: bool) -> Result<()> {
        let parent = open(home, self.path.parent().unwrap(), OFlags::DIRECTORY)?;
        let name = self.path.file_name().unwrap();
        let slot = self.idx.to_string();
        let (old, new) = if undo { (self.staged.as_ref(), self.before) } else { (self.before, self.staged.as_ref()) };
        if let Some(expected) = old {
            verify(&parent, name.as_ref(), expected, undo)?;
            if new.is_some() {
                renameat_with(stage, slot, parent, name, RenameFlags::EXCHANGE)?;
            } else {
                renameat_with(parent, name, stage, slot, RenameFlags::NOREPLACE)?;
            }
        } else {
            renameat_with(stage, slot, parent, name, RenameFlags::NOREPLACE)?;
        }
        Ok(())
    }
}

fn verify(parent: &File, name: &Path, expected: &Entry, moved: bool) -> Result<()> {
    let current = entry(parent, name, false)?.context("entry disappeared")?;
    ensure!(current.inode == expected.inode && current.mode == expected.mode, "entry was replaced");
    if expected.directory() {
        let dir = open(parent, name, OFlags::DIRECTORY)?;
        ensure!(fs::read_dir(fd_path(&dir))?.next().is_none(), "directory gained entries");
    } else {
        ensure!(
            current.size == expected.size
                && current.modified == expected.modified
                && (moved || current.changed == expected.changed),
            "file changed"
        );
    }
    Ok(())
}

fn clean_slots(ops: &[Operation<'_>], stage: &File, backup: &Path, rolled_back: bool) -> Result<()> {
    for op in ops {
        let expected = if rolled_back { op.staged.as_ref() } else { op.before };
        if let Some(expected) = expected {
            let slot = op.idx.to_string();
            verify(stage, Path::new(&slot), expected, true)?;
            let flags = if expected.directory() { AtFlags::REMOVEDIR } else { AtFlags::empty() };
            unlinkat(stage, slot, flags)?;
        }
    }
    Ok(fs::remove_dir(backup)?)
}
