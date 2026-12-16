use std::collections::BTreeMap;
use std::fs::{self, File, Permissions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};

use super::{Root, fd_path, pin};

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct FileInfo {
    pub size: u64,
    pub mode: u32,
    pub sha256: [u8; 32],
}

#[derive(Debug, Default, Eq, PartialEq)]
pub(crate) struct Manifest {
    pub root_mode: u32,
    pub files: BTreeMap<PathBuf, FileInfo>,
    pub directories: BTreeMap<PathBuf, u32>,
    pub bytes: u64,
}

impl Manifest {
    pub(super) fn read(root: &File) -> Result<Self> {
        Self::scan(root, &mut io::sink(), &mut BTreeMap::new())
    }

    fn scan(root: &File, output: &mut impl Write, offsets: &mut BTreeMap<PathBuf, u64>) -> Result<Self> {
        let mut manifest = Self { root_mode: root.metadata()?.mode() & 0o777, ..Self::default() };
        let mut pending = vec![PathBuf::new()];
        let mut buffer = vec![0; 64 * 1024];
        while let Some(relative) = pending.pop() {
            let dir = if relative.as_os_str().is_empty() { root.try_clone()? } else { pin(Some(root), &relative)? };
            for entry in fs::read_dir(fd_path(&dir))? {
                let name = entry?.file_name();
                let name = name.to_str().context("workspace names must be UTF-8")?;
                ensure!(!is_lock(name), "save and close open documents before taking a snapshot");
                let path = relative.join(name);
                let handle = pin(Some(root), &path)?;
                let metadata = handle.metadata()?;
                if metadata.is_dir() {
                    pending.push(path.clone());
                    ensure!(
                        manifest.directories.insert(path, metadata.mode() & 0o777).is_none(),
                        "directory changed during scan"
                    );
                    continue;
                }
                ensure!(
                    metadata.is_file() && metadata.nlink() == 1,
                    "expected a regular workspace file without hard links"
                );
                let mut file = File::open(fd_path(&handle))?;
                let size = metadata.len();
                let mut hash = Sha256::new();
                let mut left = size;
                while left > 0 {
                    let n = left.min(buffer.len() as u64) as usize;
                    file.read_exact(&mut buffer[..n])?;
                    hash.update(&buffer[..n]);
                    output.write_all(&buffer[..n])?;
                    left -= n as u64;
                }
                ensure!(file.metadata()?.len() == size, "file changed during scan");
                let info = FileInfo { size, mode: metadata.mode() & 0o777, sha256: hash.finalize().into() };
                offsets.insert(path.clone(), manifest.bytes);
                manifest.bytes = manifest.bytes.checked_add(size).context("workspace size overflow")?;
                ensure!(manifest.files.insert(path, info).is_none(), "file changed during scan");
            }
        }
        Ok(manifest)
    }
}

fn is_lock(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    name.starts_with(".~lock.")
        || name.starts_with("~$")
        || name.starts_with(".#")
        || [".lock", ".lck", ".swp", ".swo", ".swn", ".swx"].iter().any(|suffix| name.ends_with(suffix))
}

pub(super) struct Snapshot {
    pub manifest: Manifest,
    contents: File,
    offsets: BTreeMap<PathBuf, u64>,
}

impl Snapshot {
    pub fn capture(root: &File, storage: &Root) -> Result<Self> {
        storage.check_path()?;
        let mut output = tempfile::tempfile_in(fd_path(&storage.handle))?;
        let mut offsets = BTreeMap::new();
        let manifest = Manifest::scan(root, &mut output, &mut offsets)?;
        output.set_permissions(Permissions::from_mode(0o400))?;
        let contents = File::open(fd_path(&output))?;
        drop(output);
        ensure!(Manifest::read(root)? == manifest, "workspace changed during capture");
        Ok(Self { manifest, contents, offsets })
    }

    pub fn reader(&self, path: &Path) -> Result<impl Read> {
        let mut file = File::open(fd_path(&self.contents))?;
        file.seek(SeekFrom::Start(self.offsets[path]))?;
        Ok(file.take(self.manifest.files[path].size))
    }

    pub fn materialize(&self, destination: &Path, writable: bool) -> Result<()> {
        for (path, mode) in &self.manifest.directories {
            let directory = destination.join(path);
            fs::create_dir(&directory)?;
            let mode = if writable { mode | 0o700 } else { *mode };
            fs::set_permissions(directory, Permissions::from_mode(mode))?;
        }
        for (path, info) in &self.manifest.files {
            let mut file = File::create_new(destination.join(path))?;
            ensure!(io::copy(&mut self.reader(path)?, &mut file)? == info.size, "incomplete snapshot");
            let mode = if writable { info.mode | 0o600 } else { info.mode };
            file.set_permissions(Permissions::from_mode(mode))?;
            file.sync_all()?;
        }
        Ok(())
    }

    pub fn verify(&self, root: &File, writable: bool) -> Result<()> {
        let actual = Manifest::read(root)?;
        ensure!(actual.root_mode == 0o700, "copy root must be private and owner-writable");
        ensure!(
            actual.directories.len() == self.manifest.directories.len()
                && actual.files.len() == self.manifest.files.len(),
            "copy tree mismatch"
        );
        for (path, mode) in &self.manifest.directories {
            let expected = if writable { mode | 0o700 } else { *mode };
            ensure!(actual.directories.get(path) == Some(&expected), "directory verification failed");
        }
        for (path, file) in &self.manifest.files {
            let mut expected = file.clone();
            if writable {
                expected.mode |= 0o600;
            }
            ensure!(actual.files.get(path) == Some(&expected), "copy verification failed");
        }
        Ok(())
    }
}

pub(crate) struct Checkpoint {
    pub(super) source: Root,
    pub(super) storage: Root,
    pub(super) snapshot: Snapshot,
}

impl Checkpoint {
    pub fn capture(source: &Path, fork_storage: &Path) -> Result<Self> {
        let source = Root::open(source)?;
        let storage = Root::open(fork_storage)?;
        ensure!(
            !storage.path.starts_with(&source.path) && !source.path.starts_with(&storage.path),
            "overlapping roots"
        );
        source.check_mount(&storage)?;
        let snapshot = Snapshot::capture(&source.handle, &storage)?;
        source.check_path()?;
        Ok(Self { source, storage, snapshot })
    }

    pub fn manifest(&self) -> &Manifest {
        &self.snapshot.manifest
    }
}
