use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use rustix::fs::{OFlags, fgetxattr, fgetxattr_query};
use rustix::io::Errno;

use super::{Overlay, fd_path, open};
use crate::{GhostHomeChange, GhostHomeChangeKind};

mod apply;

#[derive(Debug, Eq, PartialEq)]
struct Entry {
    inode: u64,
    mode: u32,
    changed: (i64, i64),
    modified: (i64, i64),
    size: u64,
}

impl Entry {
    fn from_meta(meta: &Metadata) -> Result<Self> {
        ensure!(meta.is_dir() || meta.is_file(), "cannot keep links or special files");
        ensure!(meta.is_dir() || meta.nlink() == 1, "cannot keep hard-linked files");
        Ok(Self {
            inode: meta.ino(),
            mode: meta.mode(),
            changed: (meta.ctime(), meta.ctime_nsec()),
            modified: (meta.mtime(), meta.mtime_nsec()),
            size: meta.len(),
        })
    }

    fn directory(&self) -> bool {
        self.mode & libc::S_IFMT == libc::S_IFDIR
    }
}

#[derive(Debug, Eq, PartialEq)]
struct Edit {
    before: Option<Entry>,
    after: Option<Entry>,
}

impl Edit {
    fn summary(&self, path: &Path) -> GhostHomeChange {
        let kind = match (&self.before, &self.after) {
            (None, _) => GhostHomeChangeKind::Added,
            (_, None) => GhostHomeChangeKind::Deleted,
            _ => GhostHomeChangeKind::Modified,
        };
        let directory = self.after.as_ref().or(self.before.as_ref()).is_some_and(Entry::directory);
        GhostHomeChange { path: path.to_owned(), kind, directory }
    }
}

type Edits = BTreeMap<PathBuf, Edit>;

pub(in crate::ghost) struct Plan {
    path: PathBuf,
    home: File,
    upper: File,
    started: SystemTime,
    edits: Edits,
}

impl Plan {
    pub(super) fn review(overlay: &Overlay, upper: File) -> Result<Self> {
        let mut plan = Self {
            path: overlay.path.clone(),
            home: overlay.home.try_clone()?,
            upper,
            started: overlay.started,
            edits: Edits::new(),
        };
        plan.edits = plan.scan()?;
        Ok(plan)
    }

    pub(in crate::ghost) fn changes(&self) -> Vec<GhostHomeChange> {
        self.edits.iter().map(|(path, edit)| edit.summary(path)).collect()
    }

    fn scan(&self) -> Result<Edits> {
        let meta = self.path.symlink_metadata()?;
        let pinned = self.home.metadata()?;
        ensure!((meta.dev(), meta.ino()) == (pinned.dev(), pinned.ino()), "HOME was replaced");
        let mut edits = Edits::new();
        let mut pending = vec![(PathBuf::new(), true, true, false)];
        while let Some((dir, lower, upper, hidden)) = pending.pop() {
            let mut names = BTreeSet::new();
            let opaque = if upper {
                let handle = open(&self.upper, &dir, OFlags::DIRECTORY)?;
                collect(&handle, &mut names)?;
                hidden || is_opaque(&handle)?
            } else {
                true
            };
            if lower && opaque {
                collect(&open(&self.home, &dir, OFlags::DIRECTORY)?, &mut names)?;
            }
            for name in names {
                let path = dir.join(name);
                let edit = self.inspect(&path, lower, upper).with_context(|| format!("cannot review {path:?}"))?;
                let old_dir = edit.before.as_ref().is_some_and(Entry::directory);
                let new_dir = edit.after.as_ref().is_some_and(Entry::directory);
                if old_dir || new_dir {
                    pending.push((path.clone(), old_dir, new_dir, opaque));
                }
                if old_dir && new_dir || edit.before.is_none() && edit.after.is_none() {
                    continue;
                }
                edits.insert(path, edit);
            }
        }
        Ok(edits)
    }

    fn inspect(&self, path: &Path, lower: bool, upper: bool) -> Result<Edit> {
        let before = if lower { entry(&self.home, path, false)? } else { None };
        let after = if upper { entry(&self.upper, path, true)? } else { None };
        Ok(Edit { before, after })
    }
}

fn collect(dir: &File, names: &mut BTreeSet<std::ffi::OsString>) -> Result<()> {
    for entry in fs::read_dir(fd_path(dir))? {
        names.insert(entry?.file_name());
    }
    Ok(())
}

fn attribute(file: &File, name: &str) -> Result<bool> {
    match fgetxattr_query(file, name) {
        Ok(_) => Ok(true),
        Err(Errno::NODATA) => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn is_opaque(dir: &File) -> Result<bool> {
    ensure!(!attribute(dir, "user.overlay.redirect")?, "unsupported redirected overlay directory");
    let mut value = [0];
    match fgetxattr(dir, "user.overlay.opaque", &mut value[..]) {
        Ok(1) if value[0] == b'y' => Ok(true),
        Ok(1) if value[0] == b'x' => Ok(false),
        Err(Errno::NODATA) => Ok(false),
        Err(err) => Err(err.into()),
        _ => anyhow::bail!("invalid overlay opacity marker"),
    }
}

fn entry(root: &File, path: &Path, upper: bool) -> Result<Option<Entry>> {
    let handle = match open(root, path, OFlags::PATH | OFlags::NOFOLLOW) {
        Ok(handle) => handle,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let meta = handle.metadata()?;
    if upper {
        if meta.file_type().is_char_device() && meta.rdev() == 0 {
            return Ok(None);
        }
        if meta.is_file() {
            let file = File::open(fd_path(&handle))?;
            if meta.len() == 0 && attribute(&file, "user.overlay.whiteout")? {
                return Ok(None);
            }
            ensure!(!attribute(&file, "user.overlay.metacopy")?, "unsupported metadata-only copy");
        }
    }
    Ok(Some(Entry::from_meta(&meta)?))
}
