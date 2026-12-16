use std::path::Path;

use anyhow::{Result, ensure};
use uuid::Uuid;

use super::diff::Preview;
use super::workspace::{Workspace, WriteIsolation};

#[derive(Clone, Debug)]
pub(crate) struct Branch {
    pub id: Uuid,
    pub name: String,
    pub instruction: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Review {
    branch: Uuid,
    attempt: Uuid,
}

impl Review {
    pub fn attempt(&self) -> Uuid {
        self.attempt
    }
}

pub(crate) struct Completed<G> {
    pub artifact: Vec<u8>,
    pub preview: Preview,
    pub review: Review,
    pub approved: bool,
    workspace: Workspace<G>,
}

pub(crate) enum Status<G> {
    Queued,
    Running,
    Cancelled,
    Failed(anyhow::Error),
    Completed(Box<Completed<G>>),
}

pub(crate) struct Comparison<G> {
    pub branch: Branch,
    pub status: Status<G>,
}

impl<G: WriteIsolation> Completed<G> {
    pub(super) fn capture(workspace: Workspace<G>, artifact: Vec<u8>) -> Result<Self> {
        let preview = workspace.preview()?;
        let review = Review { branch: preview.branch, attempt: Uuid::new_v4() };
        Ok(Self { artifact, preview, review, approved: false, workspace })
    }
}

impl<G: WriteIsolation> Comparison<G> {
    pub(super) fn approve(&mut self, review: Review) -> Result<()> {
        let Status::Completed(result) = &mut self.status else {
            anyhow::bail!("branch has no completed preview");
        };
        ensure!(result.review == review, "review is for a different branch or attempt");
        result.approved = true;
        Ok(())
    }

    pub(super) fn resume(&mut self, instruction: String) -> Result<Workspace<G>> {
        ensure!(matches!(self.status, Status::Completed(_)), "only a completed branch can continue");
        let Status::Completed(result) = std::mem::replace(&mut self.status, Status::Queued) else { unreachable!() };
        self.branch.instruction = instruction;
        Ok(result.workspace)
    }

    pub(super) fn keep(&self, review: Review, destination: &Path) -> Result<()> {
        let Status::Completed(result) = &self.status else {
            anyhow::bail!("branch has no completed preview");
        };
        ensure!(result.review == review && result.approved, "approve the current preview before keeping it");
        result.workspace.export(&result.preview, destination)
    }
}
