use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use tempfile::TempDir;
use uuid::Uuid;

use super::Root;
use super::checkpoint::Checkpoint;

pub(crate) trait IsolationProvider {
    type Guard: WriteIsolation;

    /// Confine all branch processes to this writable tree for the guard lifetime, or fail before launch.
    fn restrict_writes_to(&self, workspace: &Path) -> Result<Self::Guard>;
}

pub(crate) trait WriteIsolation {
    /// Quiesce all writers and prevent new ones until the returned guard drops.
    fn pause_writers(&self) -> Result<impl Drop + '_>;
}

pub(crate) struct Workspace<G> {
    pub(super) guard: G,
    pub(super) root: Root,
    _directory: TempDir,
    pub(super) checkpoint: Arc<Checkpoint>,
    pub(super) id: Uuid,
}

impl Checkpoint {
    pub fn branch<P: IsolationProvider>(self: &Arc<Self>, provider: &P) -> Result<Workspace<P::Guard>> {
        self.source.check_path()?;
        let directory = self.storage.private_dir()?;
        self.snapshot.materialize(directory.path(), true)?;
        let name = directory.path().file_name().context("missing branch directory")?;
        let root = Root::open(&self.storage.path.join(name))?;
        self.snapshot.verify(&root.handle, true)?;
        let guard = provider.restrict_writes_to(&root.path).context("branch write isolation unavailable")?;
        root.check_path()?;
        Ok(Workspace { guard, root, _directory: directory, checkpoint: self.clone(), id: Uuid::new_v4() })
    }
}

impl<G> Workspace<G> {
    pub fn path(&self) -> &Path {
        &self.root.path
    }
}
