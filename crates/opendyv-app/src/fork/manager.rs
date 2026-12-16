use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result, ensure};
use tokio::sync::oneshot;
use tokio::task::{Id, JoinSet, spawn_blocking};
use uuid::Uuid;

use super::checkpoint::Checkpoint;
use super::recovery::Lease;
use super::state::{Branch, Comparison, Completed, Review, Status};
use super::workspace::{IsolationProvider, Workspace};

pub(crate) trait BranchRunner: IsolationProvider + Send + Sync + 'static {
    type Input: Send;

    /// The input guard must release held inputs on drop, including cancellation.
    fn open_input(&self, branch: &Branch, workspace: &Workspace<Self::Guard>) -> Result<Self::Input>;

    /// None means dry-run. Dropping this future must stop the branch and its writers.
    fn run(
        &self,
        branch: &Branch,
        workspace: &Workspace<Self::Guard>,
        input: Option<Self::Input>,
    ) -> impl Future<Output = Result<Vec<u8>>> + Send;
}

pub(crate) struct Manager<R: BranchRunner> {
    runner: Arc<R>,
    checkpoint: Option<Arc<Checkpoint>>,
    max_concurrent: usize,
    dry_run: bool,
    branches: Vec<Comparison<R::Guard>>,
    queue: VecDeque<(Uuid, Option<Workspace<R::Guard>>)>,
    tasks: JoinSet<Result<Completed<R::Guard>>>,
    active: HashMap<Id, (Uuid, Option<oneshot::Sender<()>>)>,
}

impl<R: BranchRunner> Manager<R>
where
    R::Guard: Send + Sync + 'static,
{
    pub fn new(mut checkpoint: Checkpoint, runner: R, max_concurrent: usize, dry_run: bool) -> Result<Self> {
        ensure!(max_concurrent > 0, "fork concurrency must be positive");
        Lease::acquire(&mut checkpoint)?;
        Ok(Self {
            runner: Arc::new(runner),
            checkpoint: Some(Arc::new(checkpoint)),
            max_concurrent,
            dry_run,
            branches: Vec::new(),
            queue: VecDeque::new(),
            tasks: JoinSet::new(),
            active: HashMap::new(),
        })
    }

    pub fn submit(&mut self, name: String, instruction: String) -> Result<Uuid> {
        ensure!(self.checkpoint.is_some(), "session closed");
        ensure!(!name.trim().is_empty() && !instruction.trim().is_empty(), "missing branch name or instruction");
        let id = Uuid::new_v4();
        self.queue.push_back((id, None));
        self.branches.push(Comparison { branch: Branch { id, name, instruction }, status: Status::Queued });
        self.dispatch();
        Ok(id)
    }

    pub fn closed(&self) -> bool {
        self.checkpoint.is_none()
    }

    pub fn comparison(&self) -> &[Comparison<R::Guard>] {
        &self.branches
    }

    fn index(&self, id: Uuid) -> Result<usize> {
        self.branches.iter().position(|row| row.branch.id == id).context("unknown branch")
    }

    pub fn approve(&mut self, id: Uuid, review: Review) -> Result<()> {
        let index = self.index(id)?;
        self.branches[index].approve(review)
    }

    pub fn continue_branch(&mut self, id: Uuid, instruction: String) -> Result<()> {
        ensure!(!instruction.trim().is_empty(), "missing instruction");
        let index = self.index(id)?;
        let workspace = self.branches[index].resume(instruction)?;
        self.queue.push_back((id, Some(workspace)));
        self.dispatch();
        Ok(())
    }

    fn dispatch(&mut self) {
        while self.tasks.len() < self.max_concurrent {
            let Some((id, workspace)) = self.queue.pop_front() else {
                break;
            };
            let index = self.index(id).unwrap();
            let row = &mut self.branches[index];
            row.status = Status::Running;
            let branch = row.branch.clone();
            let runner = self.runner.clone();
            let checkpoint = self.checkpoint.as_ref().unwrap().clone();
            let dry_run = self.dry_run;
            let (cancel, mut stop) = oneshot::channel();
            let task = self.tasks.spawn(async move {
                let workspace = match workspace {
                    Some(workspace) => workspace,
                    None => {
                        let provider = runner.clone();
                        spawn_blocking(move || {
                            let mut workspace = checkpoint.branch(&*provider)?;
                            workspace.id = branch.id;
                            Ok::<_, anyhow::Error>(workspace)
                        })
                        .await??
                    }
                };
                let artifact = tokio::select! {
                    biased;
                    _ = &mut stop => anyhow::bail!("cancelled"),
                    result = async {
                        workspace.root.check_path()?;
                        let input = (!dry_run).then(|| runner.open_input(&branch, &workspace)).transpose()?;
                        runner.run(&branch, &workspace, input).await
                    } => result?,
                };
                spawn_blocking(move || Completed::capture(workspace, artifact)).await?
            });
            self.active.insert(task.id(), (id, Some(cancel)));
        }
    }

    /// Drive completions and fill free slots until this returns None.
    pub async fn next(&mut self) -> Option<Uuid> {
        let (task, outcome) = match self.tasks.join_next_with_id().await? {
            Ok(pair) => pair,
            Err(error) => (error.id(), Err(error.into())),
        };
        let (id, _) = self.active.remove(&task)?;
        let index = self.index(id).unwrap();
        let row = &mut self.branches[index];
        if matches!(row.status, Status::Running) {
            row.status = match outcome {
                Ok(result) => Status::Completed(Box::new(result)),
                Err(error) => Status::Failed(error),
            };
        }
        self.dispatch();
        Some(id)
    }

    pub fn cancel(&mut self, id: Uuid) -> Result<()> {
        let index = self.index(id)?;
        match self.branches[index].status {
            Status::Queued => self.queue.retain(|(queued, _)| *queued != id),
            Status::Running => {
                let (_, sender) = self.active.values_mut().find(|(running, _)| *running == id).unwrap();
                sender.take();
            }
            _ => anyhow::bail!("branch is not pending"),
        }
        self.branches[index].status = Status::Cancelled;
        Ok(())
    }

    pub async fn keep(&mut self, id: Uuid, review: Review, destination: &Path) -> Result<()> {
        self.branches[self.index(id)?].keep(review, destination)?;
        self.stop_all().await.context("export succeeded but fork cleanup failed")
    }

    #[cfg(test)]
    pub async fn discard_all(mut self) -> Result<()> {
        self.stop_all().await
    }

    pub async fn stop_all(&mut self) -> Result<()> {
        let checkpoint = self.checkpoint.take();
        self.queue.clear();
        self.branches.clear();
        self.active.clear();
        while self.tasks.join_next().await.is_some() {}
        if let Some(checkpoint) = checkpoint {
            checkpoint.storage.lease.as_ref().unwrap().close()?;
        }
        Ok(())
    }
}
