use std::collections::BTreeSet;
use std::io::Read;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use super::checkpoint::{FileInfo, Manifest, Snapshot};
use super::workspace::{Workspace, WriteIsolation};

const TEXT_LIMIT: u64 = 64 * 1024;
const PREVIEW_BUDGET: usize = 1024 * 1024;

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Entry {
    File(FileInfo),
    Directory { mode: u32 },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Change {
    pub path: PathBuf,
    pub kind: Kind,
    pub before: Option<Entry>,
    pub after: Option<Entry>,
    pub text: Option<String>,
}

pub(crate) struct Preview {
    pub(super) branch: Uuid,
    pub(super) snapshot: Snapshot,
    pub(super) digest: [u8; 32],
    changes: Vec<Change>,
}

impl Preview {
    pub fn changes(&self) -> &[Change] {
        &self.changes
    }

    pub fn digest(&self) -> [u8; 32] {
        self.digest
    }
}

impl Manifest {
    fn paths(&self) -> impl Iterator<Item = &PathBuf> {
        self.files.keys().chain(self.directories.keys())
    }

    fn entry(&self, path: &Path) -> Option<Entry> {
        self.files
            .get(path)
            .cloned()
            .map(Entry::File)
            .or_else(|| self.directories.get(path).map(|&mode| Entry::Directory { mode }))
    }

    pub(super) fn digest(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(self.root_mode.to_be_bytes());
        for (path, mode) in &self.directories {
            hash.update(b"D");
            hash.update(path.as_os_str().as_bytes());
            hash.update([0]);
            hash.update(mode.to_be_bytes());
        }
        for (path, info) in &self.files {
            hash.update(b"F");
            hash.update(path.as_os_str().as_bytes());
            hash.update([0]);
            hash.update(info.mode.to_be_bytes());
            hash.update(info.size.to_be_bytes());
            hash.update(info.sha256);
        }
        hash.finalize().into()
    }
}

impl<G: WriteIsolation> Workspace<G> {
    pub fn preview(&self) -> Result<Preview> {
        let snapshot = {
            let _paused = self.guard.pause_writers()?;
            self.root.check_path()?;
            Snapshot::capture(&self.root.handle, &self.checkpoint.storage)?
        };
        ensure!(snapshot.manifest.root_mode == 0o700, "branch root must be private and owner-writable");
        ensure!(
            snapshot.manifest.directories.values().all(|mode| mode & 0o700 == 0o700),
            "branch directories must remain readable, writable and searchable by the owner"
        );
        let base = &self.checkpoint.snapshot;
        let paths = base.manifest.paths().chain(snapshot.manifest.paths()).collect::<BTreeSet<_>>();
        let mut changes = Vec::new();
        let mut budget = PREVIEW_BUDGET;
        for path in paths {
            let before = base.manifest.entry(path);
            let after = snapshot.manifest.entry(path);
            let kind = match (&before, &after) {
                (Some(Entry::Directory { mode: a }), Some(Entry::Directory { mode: b })) if (a | 0o700) == *b => {
                    continue;
                }
                (Some(Entry::File(a)), Some(Entry::File(b))) if a.sha256 == b.sha256 && (a.mode | 0o600) == b.mode => {
                    continue;
                }
                (Some(_), Some(_)) => Kind::Modified,
                (Some(_), None) => Kind::Deleted,
                _ => Kind::Added,
            };
            let text = text_diff(base, &snapshot, path, &mut budget)?;
            changes.push(Change { path: path.clone(), kind, before, after, text });
        }
        Ok(Preview { branch: self.id, digest: snapshot.manifest.digest(), snapshot, changes })
    }
}

fn text(snapshot: &Snapshot, path: &Path) -> Result<Option<String>> {
    let Some(info) = snapshot.manifest.files.get(path) else {
        return Ok(Some(String::new()));
    };
    if info.size > TEXT_LIMIT {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    snapshot.reader(path)?.read_to_end(&mut bytes)?;
    Ok(String::from_utf8(bytes).ok().filter(|s| !s.contains('\0')))
}

fn text_diff(base: &Snapshot, current: &Snapshot, path: &Path, budget: &mut usize) -> Result<Option<String>> {
    if *budget == 0 {
        return Ok(None);
    }
    let (Some(old), Some(new)) = (text(base, path)?, text(current, path)?) else {
        return Ok(None);
    };
    if old == new {
        return Ok(None);
    }
    let mut a = old.split_inclusive('\n').collect::<Vec<_>>();
    let mut b = new.split_inclusive('\n').collect::<Vec<_>>();
    let start = a.iter().zip(&b).take_while(|(a, b)| a == b).count();
    while a.len() > start && b.len() > start && a.last() == b.last() {
        a.pop();
        b.pop();
    }
    let range = |len: usize| (start + usize::from(len > start), len - start);
    let (old_start, removed) = range(a.len());
    let (new_start, added) = range(b.len());
    let mut diff = format!("@@ -{old_start},{removed} +{new_start},{added} @@\n");
    for (prefix, lines) in [('-', &a[start..]), ('+', &b[start..])] {
        for line in lines {
            diff.push(prefix);
            diff.push_str(line);
            if !line.ends_with('\n') {
                diff.push_str("\n\\ No newline at end of file\n");
            }
        }
    }
    if diff.len() > *budget {
        return Ok(None);
    }
    *budget -= diff.len();
    Ok(Some(diff))
}
