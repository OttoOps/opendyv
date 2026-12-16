use std::fs::{self, Permissions};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use tempfile::TempDir;
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use super::checkpoint::Checkpoint;
use super::control::Setup;
use super::manager::{BranchRunner, Manager};
use super::state::Branch;
use super::workspace::{IsolationProvider, Workspace};

pub(crate) struct Edit {
    pub branch: Branch,
    pub path: PathBuf,
    pub before: String,
    pub live: bool,
    pub finish: oneshot::Sender<Result<()>>,
}

impl Edit {
    pub fn finish(self) {
        self.finish.send(Ok(())).unwrap();
    }
}

#[derive(Default)]
pub(crate) struct Inputs {
    pub opened: AtomicUsize,
    pub released: AtomicUsize,
}

pub(crate) struct Held(Arc<Inputs>);

impl Drop for Held {
    fn drop(&mut self) {
        self.0.released.fetch_add(1, Ordering::SeqCst);
    }
}

pub(crate) struct Runner {
    pub inputs: Arc<Inputs>,
    pub started: mpsc::UnboundedSender<Edit>,
}

impl IsolationProvider for Runner {
    type Guard = Mutex<()>;

    fn restrict_writes_to(&self, _: &Path) -> Result<Self::Guard> {
        Ok(Mutex::new(()))
    }
}

impl BranchRunner for Runner {
    type Input = Held;

    fn open_input(&self, _: &Branch, _: &Workspace<Self::Guard>) -> Result<Held> {
        self.inputs.opened.fetch_add(1, Ordering::SeqCst);
        Ok(Held(self.inputs.clone()))
    }

    async fn run(&self, branch: &Branch, workspace: &Workspace<Self::Guard>, input: Option<Held>) -> Result<Vec<u8>> {
        let path = workspace.path().to_path_buf();
        let before = fs::read_to_string(path.join("draft"))?;
        fs::write(path.join("draft"), &branch.instruction)?;
        let (finish, wait) = oneshot::channel();
        self.started.send(Edit { branch: branch.clone(), path, before, live: input.is_some(), finish }).unwrap();
        wait.await??;
        Ok(branch.name.as_bytes().to_vec())
    }
}

pub(crate) struct Fixture {
    pub base: TempDir,
    pub inputs: Arc<Inputs>,
    pub edits: mpsc::UnboundedReceiver<Edit>,
    pub runner: Runner,
}

impl Fixture {
    pub fn new() -> Result<Self> {
        let base = tempfile::tempdir()?;
        fs::create_dir(base.path().join("source"))?;
        fs::write(base.path().join("source/draft"), "original")?;
        let storage = base.path().join("storage");
        fs::create_dir(&storage)?;
        fs::set_permissions(storage, Permissions::from_mode(0o700))?;
        let (started, edits) = mpsc::unbounded_channel();
        let inputs = Arc::new(Inputs::default());
        Ok(Self { base, inputs: inputs.clone(), edits, runner: Runner { inputs, started } })
    }

    pub fn base(&self) -> &Path {
        self.base.path()
    }

    pub fn source(&self) -> PathBuf {
        self.base.path().join("source")
    }

    pub fn storage(&self) -> PathBuf {
        self.base.path().join("storage")
    }

    pub fn runner(&self) -> Runner {
        Runner { inputs: self.inputs.clone(), started: self.runner.started.clone() }
    }

    pub fn setup(&self, max_concurrent: usize, dry_run: bool) -> Setup {
        Setup { workspace: self.source(), storage: self.storage(), max_concurrent, dry_run }
    }

    pub fn session(&self, limit: usize, dry_run: bool) -> Result<Manager<Runner>> {
        let checkpoint = Checkpoint::capture(&self.source(), &self.storage())?;
        Manager::new(checkpoint, self.runner(), limit, dry_run)
    }

    pub async fn edit(&mut self) -> Edit {
        timeout(Duration::from_secs(5), self.edits.recv()).await.unwrap().unwrap()
    }

    pub fn clean(&self, opened: usize) -> Result<()> {
        assert_eq!(self.inputs.opened.load(Ordering::SeqCst), opened);
        assert_eq!(self.inputs.released.load(Ordering::SeqCst), opened);
        assert_eq!(fs::read_dir(self.storage())?.count(), 0);
        assert_eq!(fs::read_to_string(self.source().join("draft"))?, "original");
        Ok(())
    }
}
