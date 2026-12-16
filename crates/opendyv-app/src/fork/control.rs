use std::collections::{HashMap, VecDeque};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::{Context, Result, bail, ensure};
use opendyv_platform::GhostFrame;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use super::checkpoint::{Checkpoint, Manifest};
use super::diff::Kind;
use super::ghost::{Endpoints, decode_frame};
use super::manager::{BranchRunner, Manager};
use super::state::{Comparison, Review, Status};

#[derive(Clone, Debug)]
pub(crate) struct Setup {
    pub workspace: PathBuf,
    pub storage: PathBuf,
    pub max_concurrent: usize,
    pub dry_run: bool,
}

#[derive(Debug)]
pub(crate) enum Command {
    Branch { name: String, instruction: String, endpoint: Option<String> },
    Cancel(String),
    Continue { branch: String, instruction: String },
    Approve { branch: String, review: Uuid },
    Keep { branch: String, review: Uuid, destination: PathBuf },
    Discard,
    Stop,
    Status,
}

#[derive(Clone, Debug)]
pub(crate) struct FileRow {
    pub path: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug)]
pub(crate) struct Summary {
    pub source: PathBuf,
    pub storage: PathBuf,
    pub files: Vec<FileRow>,
    pub directories: usize,
    pub bytes: u64,
}

#[derive(Clone, Debug)]
pub(crate) struct ChangeRow {
    pub path: String,
    pub kind: &'static str,
    pub diff: Option<String>,
}

#[derive(Clone)]
pub(crate) struct Outcome {
    pub review: Uuid,
    pub approved: bool,
    pub digest: String,
    pub frame: Option<Arc<GhostFrame>>,
    pub changes: Vec<ChangeRow>,
}

#[derive(Clone)]
pub(crate) enum State {
    Queued,
    Running,
    Cancelled,
    Failed(String),
    Completed(Box<Outcome>),
}

impl State {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Cancelled => "cancelled",
            Self::Failed(_) => "failed",
            Self::Completed(_) => "completed",
        }
    }
}

#[derive(Clone)]
pub(crate) struct Row {
    pub id: Uuid,
    pub name: String,
    pub instruction: String,
    pub state: State,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Closing {
    Kept,
    Discarded,
    Stopped,
    Failed(String),
}

impl Closing {
    pub fn label(&self) -> &'static str {
        match self {
            Self::Kept => "kept",
            Self::Discarded => "discarded",
            Self::Stopped => "stopped",
            Self::Failed(_) => "failed",
        }
    }
}

#[derive(Clone)]
pub(crate) enum Event {
    Checkpoint(Summary),
    Branch(Row),
    Kept { branch: Uuid, name: String, destination: PathBuf },
    Rejected(String),
    Closed(Closing),
}

pub(crate) fn message(error: &anyhow::Error) -> String {
    opendyv_auth::sanitize_diagnostic_text(&format!("{error:#}"))
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::with_capacity(bytes.len() * 2), |mut out, byte| {
        let _ = write!(out, "{byte:02x}");
        out
    })
}

fn summary(setup: &Setup, manifest: &Manifest) -> Summary {
    let files = manifest
        .files
        .iter()
        .map(|(path, info)| FileRow { path: path.display().to_string(), size: info.size, sha256: hex(&info.sha256) })
        .collect();
    Summary {
        source: setup.workspace.clone(),
        storage: setup.storage.clone(),
        files,
        directories: manifest.directories.len(),
        bytes: manifest.bytes,
    }
}

fn row<G>(comparison: &Comparison<G>) -> Row {
    let branch = &comparison.branch;
    let state = match &comparison.status {
        Status::Queued => State::Queued,
        Status::Running => State::Running,
        Status::Cancelled => State::Cancelled,
        Status::Failed(error) => State::Failed(message(error)),
        Status::Completed(result) => State::Completed(Box::new(Outcome {
            review: result.review.attempt(),
            approved: result.approved,
            digest: hex(&result.preview.digest()),
            frame: decode_frame(branch.id, &result.artifact).ok().map(Arc::new),
            changes: result
                .preview
                .changes()
                .iter()
                .map(|change| ChangeRow {
                    path: change.path.display().to_string(),
                    kind: match change.kind {
                        Kind::Added => "added",
                        Kind::Modified => "modified",
                        Kind::Deleted => "deleted",
                    },
                    diff: change.text.clone(),
                })
                .collect(),
        })),
    };
    Row { id: branch.id, name: branch.name.clone(), instruction: branch.instruction.clone(), state }
}

type Signature = (&'static str, String, Option<(Uuid, bool)>);

fn signature<G>(comparison: &Comparison<G>) -> Signature {
    let review = match &comparison.status {
        Status::Completed(result) => Some((result.review.attempt(), result.approved)),
        _ => None,
    };
    let tag = match comparison.status {
        Status::Queued => "queued",
        Status::Running => "running",
        Status::Cancelled => "cancelled",
        Status::Failed(_) => "failed",
        Status::Completed(_) => "completed",
    };
    (tag, comparison.branch.instruction.clone(), review)
}

struct Driver<R: BranchRunner, F> {
    manager: Manager<R>,
    endpoints: Option<Endpoints>,
    emit: F,
    seen: HashMap<Uuid, Signature>,
}

impl<R: BranchRunner, F: FnMut(Event)> Driver<R, F>
where
    R::Guard: Send + Sync + 'static,
{
    fn publish(&mut self) {
        for comparison in self.manager.comparison() {
            let signature = signature(comparison);
            if self.seen.get(&comparison.branch.id) != Some(&signature) {
                self.seen.insert(comparison.branch.id, signature);
                (self.emit)(Event::Branch(row(comparison)));
            }
        }
    }

    fn find(&self, target: &str) -> Result<usize> {
        let rows = self.manager.comparison();
        let id = Uuid::parse_str(target).ok();
        rows.iter()
            .position(|row| Some(row.branch.id) == id || row.branch.name == target)
            .with_context(|| format!("no branch named {target:?}"))
    }

    fn review(&self, target: &str, attempt: Uuid) -> Result<(Uuid, Review)> {
        let row = &self.manager.comparison()[self.find(target)?];
        let Status::Completed(result) = &row.status else {
            bail!("branch {:?} has no completed preview to review", row.branch.name);
        };
        ensure!(result.review.attempt() == attempt, "review {attempt} is stale or belongs to another branch");
        Ok((row.branch.id, result.review))
    }

    async fn step(&mut self, command: Command) -> Option<Closing> {
        let closing = self.handle(command).await;
        self.publish();
        closing.unwrap_or_else(|error| {
            (self.emit)(Event::Rejected(message(&error)));
            None
        })
    }

    async fn handle(&mut self, command: Command) -> Result<Option<Closing>> {
        match command {
            Command::Branch { name, instruction, endpoint } => {
                let name = name.trim().to_owned();
                ensure!(Uuid::parse_str(&name).is_err(), "branch names cannot be branch ids");
                ensure!(
                    !self.manager.comparison().iter().any(|row| row.branch.name == name),
                    "a branch named {name:?} already exists"
                );
                let endpoints = match (&self.endpoints, endpoint) {
                    (_, None) => None,
                    (Some(endpoints), Some(url)) => {
                        endpoints.lock().unwrap_or_else(|err| err.into_inner()).insert(name.clone(), url);
                        Some(endpoints)
                    }
                    (None, Some(_)) => bail!("per-branch signaling URLs need a ghost branch runner"),
                };
                if let Err(error) = self.manager.submit(name.clone(), instruction) {
                    if let Some(endpoints) = endpoints {
                        endpoints.lock().unwrap_or_else(|err| err.into_inner()).remove(&name);
                    }
                    return Err(error);
                }
            }
            Command::Cancel(target) => {
                let id = self.manager.comparison()[self.find(&target)?].branch.id;
                self.manager.cancel(id)?;
            }
            Command::Continue { branch, instruction } => {
                let id = self.manager.comparison()[self.find(&branch)?].branch.id;
                self.manager.continue_branch(id, instruction)?;
            }
            Command::Approve { branch, review } => {
                let (id, review) = self.review(&branch, review)?;
                self.manager.approve(id, review)?;
            }
            Command::Keep { branch, review, destination } => {
                let (id, review) = self.review(&branch, review)?;
                let name = self.manager.comparison()[self.find(&branch)?].branch.name.clone();
                let kept = self.manager.keep(id, review, &destination).await;
                if kept.is_ok() || self.manager.closed() {
                    (self.emit)(Event::Kept { branch: id, name, destination });
                }
                return match kept {
                    Ok(()) => Ok(Some(Closing::Kept)),
                    Err(error) if self.manager.closed() => Ok(Some(Closing::Failed(message(&error)))),
                    Err(error) => Err(error),
                };
            }
            Command::Discard | Command::Stop => {
                let closing = if matches!(command, Command::Discard) { Closing::Discarded } else { Closing::Stopped };
                return Ok(Some(match self.manager.stop_all().await {
                    Ok(()) => closing,
                    Err(error) => Closing::Failed(message(&error)),
                }));
            }
            Command::Status => self.seen.clear(),
        }
        Ok(None)
    }
}

pub(crate) type Prepare = Box<dyn FnOnce() -> Result<()> + Send>;

type Started<R> = Result<(Summary, Manager<R>)>;

fn start<R>(setup: Setup, runner: R, prepare: Prepare) -> Result<oneshot::Receiver<Started<R>>>
where
    R: BranchRunner,
    R::Guard: Send + Sync + 'static,
{
    let (done, started) = oneshot::channel();
    std::thread::Builder::new().name("fork-checkpoint".into()).spawn(move || {
        let started = prepare().and_then(|()| {
            ensure!(!done.is_closed(), "fork checkpoint stopped");
            let checkpoint = Checkpoint::capture(&setup.workspace, &setup.storage)?;
            ensure!(!done.is_closed(), "fork checkpoint stopped");
            let summary = summary(&setup, checkpoint.manifest());
            Ok((summary, Manager::new(checkpoint, runner, setup.max_concurrent, setup.dry_run)?))
        });
        let _ = done.send(started);
    })?;
    Ok(started)
}

pub(crate) async fn drive<R, F>(
    setup: Setup,
    runner: R,
    endpoints: Option<Endpoints>,
    prepare: Prepare,
    mut commands: mpsc::UnboundedReceiver<Command>,
    mut emit: F,
) where
    R: BranchRunner,
    R::Guard: Send + Sync + 'static,
    F: FnMut(Event) + Send,
{
    let mut started = match start(setup, runner, prepare) {
        Ok(started) => started,
        Err(error) => return emit(Event::Closed(Closing::Failed(message(&error)))),
    };
    let mut pending = VecDeque::new();
    let (summary, manager) = loop {
        tokio::select! {
            started = &mut started => match started.context("fork checkpoint stopped").and_then(|started| started) {
                Ok(started) => break started,
                Err(error) => return emit(Event::Closed(Closing::Failed(message(&error)))),
            },
            command = commands.recv() => match command {
                None | Some(Command::Stop) => return emit(Event::Closed(Closing::Stopped)),
                Some(Command::Discard) => return emit(Event::Closed(Closing::Discarded)),
                Some(command) => pending.push_back(command),
            },
        }
    };
    emit(Event::Checkpoint(summary));
    let mut driver = Driver { manager, endpoints, emit, seen: HashMap::new() };
    loop {
        while let Ok(command) = commands.try_recv() {
            pending.push_back(command);
        }
        let urgent = pending.iter().position(|command| matches!(command, Command::Stop | Command::Discard));
        let Some(command) = urgent.and_then(|at| pending.remove(at)).or_else(|| pending.pop_front()) else {
            break;
        };
        if let Some(closing) = driver.step(command).await {
            return (driver.emit)(Event::Closed(closing));
        }
    }
    let mut idle = false;
    loop {
        tokio::select! {
            command = commands.recv() => {
                if let Some(closing) = driver.step(command.unwrap_or(Command::Stop)).await {
                    return (driver.emit)(Event::Closed(closing));
                }
                idle = false;
            }
            next = driver.manager.next(), if !idle => {
                idle = next.is_none();
                driver.publish();
            }
        }
    }
}

#[derive(Default)]
pub(crate) struct View {
    pub summary: Option<Summary>,
    pub rows: Vec<Row>,
    pub kept: Option<(String, PathBuf)>,
    pub rejected: Option<String>,
    pub closed: Option<Closing>,
}

impl View {
    pub fn apply(&mut self, event: Event) {
        match event {
            Event::Checkpoint(summary) => self.summary = Some(summary),
            Event::Branch(row) => match self.rows.iter_mut().find(|known| known.id == row.id) {
                Some(known) => *known = row,
                None => self.rows.push(row),
            },
            Event::Kept { name, destination, .. } => self.kept = Some((name, destination)),
            Event::Rejected(error) => self.rejected = Some(error),
            Event::Closed(closing) => {
                self.rows.clear();
                self.closed = Some(closing);
            }
        }
    }

    pub fn pending(&self) -> impl Iterator<Item = &Row> {
        self.rows.iter().filter(|row| matches!(row.state, State::Queued | State::Running))
    }

    pub fn completed(&self) -> impl Iterator<Item = (&Row, &Outcome)> {
        self.rows.iter().filter_map(|row| match &row.state {
            State::Completed(outcome) => Some((row, &**outcome)),
            _ => None,
        })
    }

    pub fn unsuccessful(&self) -> impl Iterator<Item = &Row> {
        self.rows.iter().filter(|row| matches!(row.state, State::Failed(_) | State::Cancelled))
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::time::Duration;

    use tokio::time::timeout;

    use super::super::testing::{Edit, Fixture};
    use super::*;

    struct Harness {
        fixture: Fixture,
        commands: mpsc::UnboundedSender<Command>,
        events: mpsc::UnboundedReceiver<Event>,
        view: View,
        driver: tokio::task::JoinHandle<()>,
    }

    impl Harness {
        fn start(limit: usize, dry_run: bool) -> Self {
            Self::with_endpoints(limit, dry_run, None)
        }

        fn with_endpoints(limit: usize, dry_run: bool, endpoints: Option<Endpoints>) -> Self {
            Self::with(limit, dry_run, endpoints, Box::new(|| Ok(())))
        }

        fn with(limit: usize, dry_run: bool, endpoints: Option<Endpoints>, prepare: Prepare) -> Self {
            let fixture = Fixture::new().unwrap();
            let setup = fixture.setup(limit, dry_run);
            let (commands, received) = mpsc::unbounded_channel();
            let (sender, events) = mpsc::unbounded_channel();
            let driver = tokio::spawn(drive(setup, fixture.runner(), endpoints, prepare, received, move |event| {
                let _ = sender.send(event);
            }));
            Self { fixture, commands, events, view: View::default(), driver }
        }

        fn send(&self, command: Command) {
            self.commands.send(command).unwrap();
        }

        async fn until(&mut self, mut done: impl FnMut(&View) -> bool) {
            timeout(Duration::from_secs(5), async {
                while !done(&self.view) {
                    let event = self.events.recv().await.expect("driver stopped");
                    self.view.apply(event);
                }
            })
            .await
            .expect("fork driver test timed out");
        }

        fn state(&self, name: &str) -> &State {
            &self.view.rows.iter().find(|row| row.name == name).unwrap().state
        }

        fn review(&self, name: &str) -> Uuid {
            let State::Completed(outcome) = self.state(name) else { panic!("{name} has not completed") };
            outcome.review
        }

        async fn edit(&mut self) -> Edit {
            self.fixture.edit().await
        }

        async fn branch(&mut self, name: &str, instruction: &str) -> Edit {
            self.send(Command::Branch { name: name.into(), instruction: instruction.into(), endpoint: None });
            self.edit().await
        }

        async fn closed(mut self) -> (Fixture, View) {
            self.until(|view| view.closed.is_some()).await;
            timeout(Duration::from_secs(5), self.driver).await.unwrap().unwrap();
            (self.fixture, self.view)
        }
    }

    fn completed(view: &View, name: &str) -> bool {
        view.completed().any(|(row, _)| row.name == name)
    }

    #[tokio::test]
    async fn checkpoint_summary_lists_each_file_with_its_size_and_hash() {
        let mut harness = Harness::start(1, true);
        harness.until(|view| view.summary.is_some()).await;
        let summary = harness.view.summary.clone().unwrap();
        assert_eq!(summary.bytes, 8);
        assert_eq!(summary.directories, 0);
        assert_eq!(summary.files.len(), 1);
        assert_eq!(summary.files[0].path, "draft");
        assert_eq!(summary.files[0].size, 8);
        assert_eq!(summary.files[0].sha256, "0682c5f2076f099c34cfdd15a9e063849ed437a49677e6fcc5b4198c76575be5");
        harness.send(Command::Discard);
        let (fixture, view) = harness.closed().await;
        assert_eq!(view.closed, Some(Closing::Discarded));
        fixture.clean(0).unwrap();
    }

    #[tokio::test]
    async fn refused_checkpoints_close_with_the_reason() {
        let fixture = Fixture::new().unwrap();
        fs::write(fixture.source().join(".~lock.draft#"), "").unwrap();
        let (_commands, received) = mpsc::unbounded_channel();
        let mut events = Vec::new();
        drive(fixture.setup(1, false), fixture.runner(), None, Box::new(|| Ok(())), received, |event| {
            events.push(event)
        })
        .await;
        let [Event::Closed(Closing::Failed(reason))] = events.as_slice() else { panic!("expected one refusal") };
        assert!(reason.contains("save and close"), "{reason}");
        assert_eq!(fs::read_dir(fixture.storage()).unwrap().count(), 0);
    }

    #[tokio::test]
    async fn a_failed_preflight_closes_before_any_checkpoint() {
        let prepare: Prepare = Box::new(|| anyhow::bail!("ghost desktops are unavailable: sway is missing"));
        let harness = Harness::with(1, false, None, prepare);
        let (fixture, view) = harness.closed().await;
        assert!(view.summary.is_none());
        assert!(matches!(view.closed, Some(Closing::Failed(error)) if error.contains("sway is missing")));
        fixture.clean(0).unwrap();
    }

    #[tokio::test]
    async fn a_stop_sent_with_the_checkpoint_event_runs_before_buffered_branches() {
        let fixture = Fixture::new().unwrap();
        let (commands, received) = mpsc::unbounded_channel();
        for name in ["one", "two"] {
            commands.send(Command::Branch { name: name.into(), instruction: "edit".into(), endpoint: None }).unwrap();
        }
        let interrupt = commands.clone();
        let mut events = Vec::new();
        drive(fixture.setup(2, false), fixture.runner(), None, Box::new(|| Ok(())), received, |event| {
            if matches!(event, Event::Checkpoint(_)) {
                interrupt.send(Command::Stop).unwrap();
            }
            events.push(event);
        })
        .await;
        let [Event::Checkpoint(_), Event::Closed(Closing::Stopped)] = events.as_slice() else {
            panic!("expected the stop to close before any branch started")
        };
        fixture.clean(0).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_during_the_checkpoint_closes_at_once_and_commands_wait_for_it() {
        for stop in [true, false] {
            let (release, gate) = std::sync::mpsc::channel::<()>();
            let (entered, inside) = std::sync::mpsc::channel::<()>();
            let prepare: Prepare = Box::new(move || {
                entered.send(()).unwrap();
                let _ = gate.recv();
                Ok(())
            });
            let mut harness = Harness::with(1, false, None, prepare);
            inside.recv_timeout(Duration::from_secs(5)).unwrap();
            harness.send(Command::Branch { name: "early".into(), instruction: "one".into(), endpoint: None });
            if stop {
                harness.send(Command::Stop);
                let (fixture, view) = harness.closed().await;
                assert!(view.summary.is_none());
                assert_eq!(view.closed, Some(Closing::Stopped));
                release.send(()).unwrap();
                timeout(Duration::from_secs(5), async {
                    while fs::read_dir(fixture.storage()).unwrap().count() > 0 {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .unwrap();
                fixture.clean(0).unwrap();
            } else {
                release.send(()).unwrap();
                let edit = harness.edit().await;
                assert_eq!(edit.branch.name, "early");
                harness.until(|view| view.summary.is_some() && view.pending().count() == 1).await;
                edit.finish();
                harness.send(Command::Discard);
                harness.closed().await.0.clean(1).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn reverse_completion_stays_bound_to_each_branch_and_failures_stay_separate() {
        let mut harness = Harness::start(3, false);
        let first = harness.branch("compact", "short").await;
        let second = harness.branch("columns", "two").await;
        let third = harness.branch("large", "tall").await;
        third.finish();
        harness.until(|view| completed(view, "large")).await;
        second.finish.send(Err(anyhow::anyhow!("the mock peer hung up"))).unwrap();
        harness.until(|view| view.unsuccessful().count() == 1).await;
        first.finish();
        harness.until(|view| completed(view, "compact")).await;
        let view = &harness.view;
        let completed = view.completed().map(|(row, _)| row.name.as_str()).collect::<Vec<_>>();
        assert_eq!(completed, ["compact", "large"]);
        assert_eq!(view.unsuccessful().map(|row| row.name.as_str()).collect::<Vec<_>>(), ["columns"]);
        assert!(matches!(harness.state("columns"), State::Failed(error) if error.contains("mock peer hung up")));
        for (row, outcome) in view.completed() {
            let diff = outcome.changes[0].diff.as_deref().unwrap();
            assert!(diff.contains(&format!("+{}", row.instruction)), "{} shows {diff}", row.name);
            assert_eq!(outcome.changes[0].path, "draft");
            assert!(!outcome.approved);
        }
        assert_ne!(harness.review("compact"), harness.review("large"));
        harness.send(Command::Stop);
        let (fixture, view) = harness.closed().await;
        assert_eq!(view.closed, Some(Closing::Stopped));
        fixture.clean(3).unwrap();
    }

    #[tokio::test]
    async fn approval_is_per_branch_and_continuing_requires_a_fresh_one() {
        let mut harness = Harness::start(2, false);
        harness.branch("a", "one").await.finish();
        harness.branch("b", "two").await.finish();
        harness.until(|view| view.completed().count() == 2).await;
        let (a, b) = (harness.review("a"), harness.review("b"));
        harness.send(Command::Approve { branch: "b".into(), review: a });
        harness.until(|view| view.rejected.as_deref().is_some_and(|e| e.contains("stale"))).await;
        harness.send(Command::Approve { branch: "a".into(), review: a });
        harness.until(|view| matches!(&view.rows[0].state, State::Completed(o) if o.approved)).await;
        assert!(matches!(harness.state("b"), State::Completed(o) if !o.approved));
        let destination = harness.fixture.base().join("kept");
        harness.send(Command::Keep { branch: "b".into(), review: b, destination: destination.clone() });
        harness.until(|view| view.rejected.as_deref().is_some_and(|e| e.contains("approve"))).await;
        harness.send(Command::Continue { branch: "a".into(), instruction: "one more".into() });
        let follow_up = harness.edit().await;
        assert_eq!(follow_up.before, "one");
        harness.until(|view| matches!(view.rows[0].state, State::Running)).await;
        follow_up.finish();
        harness.until(|view| matches!(&view.rows[0].state, State::Completed(o) if o.review != a)).await;
        let fresh = harness.review("a");
        assert!(matches!(harness.state("a"), State::Completed(o) if !o.approved));
        for stale in [
            Command::Approve { branch: "a".into(), review: a },
            Command::Keep { branch: "a".into(), review: fresh, destination: destination.clone() },
        ] {
            harness.send(stale);
            harness.view.rejected = None;
            harness.until(|view| view.rejected.is_some()).await;
        }
        assert!(!destination.exists());
        harness.send(Command::Approve { branch: "a".into(), review: fresh });
        harness.send(Command::Keep { branch: "a".into(), review: fresh, destination: destination.clone() });
        let (fixture, view) = harness.closed().await;
        assert_eq!(view.closed, Some(Closing::Kept));
        assert_eq!(view.kept, Some(("a".into(), destination.clone())));
        assert_eq!(fs::read_to_string(destination.join("draft")).unwrap(), "one more");
        fixture.clean(3).unwrap();
    }

    #[tokio::test]
    async fn dry_run_never_opens_input_and_discard_all_exports_nothing() {
        let mut harness = Harness::start(1, true);
        let edit = harness.branch("look", "only").await;
        assert!(!edit.live);
        edit.finish();
        harness.until(|view| completed(view, "look")).await;
        let review = harness.review("look");
        harness.send(Command::Approve { branch: "look".into(), review });
        harness.send(Command::Discard);
        let (fixture, view) = harness.closed().await;
        assert_eq!(view.closed, Some(Closing::Discarded));
        assert!(view.kept.is_none());
        assert_eq!(fs::read_dir(fixture.base()).unwrap().count(), 2);
        fixture.clean(0).unwrap();
    }

    #[tokio::test]
    async fn stop_all_cancels_running_and_queued_branches_and_releases_input() {
        let mut harness = Harness::start(1, false);
        let running = harness.branch("running", "one").await;
        harness.send(Command::Branch { name: "queued".into(), instruction: "two".into(), endpoint: None });
        harness.send(Command::Branch { name: "queued".into(), instruction: "dupe".into(), endpoint: None });
        harness.until(|view| view.rejected.as_deref().is_some_and(|e| e.contains("already exists"))).await;
        harness.until(|view| view.pending().count() == 2).await;
        assert!(matches!(harness.state("queued"), State::Queued));
        harness.send(Command::Cancel("queued".into()));
        harness.until(|view| view.unsuccessful().count() == 1).await;
        harness.send(Command::Branch { name: "later".into(), instruction: "three".into(), endpoint: None });
        harness.until(|view| view.rows.len() == 3).await;
        harness.send(Command::Stop);
        let (fixture, view) = harness.closed().await;
        assert!(running.finish.is_closed());
        assert_eq!(view.closed, Some(Closing::Stopped));
        assert!(view.rows.is_empty());
        fixture.clean(1).unwrap();
    }

    #[tokio::test]
    async fn branch_endpoints_apply_only_to_branches_the_driver_accepts() {
        let endpoints = Endpoints::default();
        let mut harness = Harness::with_endpoints(1, true, Some(endpoints.clone()));
        let running = harness.branch("a", "one").await;
        let branch = |name: &str, instruction: &str, url: &str| Command::Branch {
            name: name.into(),
            instruction: instruction.into(),
            endpoint: Some(url.into()),
        };
        harness.send(branch(" b ", "two", "http://127.0.0.1:1/sd"));
        harness.until(|view| view.rows.len() == 2).await;
        for (rejected, why) in [
            (branch("a", "again", "http://127.0.0.1:2/sd"), "already exists"),
            (branch("b", "again", "http://127.0.0.1:3/sd"), "already exists"),
            (branch("c", " ", "http://127.0.0.1:4/sd"), "missing"),
        ] {
            harness.view.rejected = None;
            harness.send(rejected);
            harness.until(|view| view.rejected.as_deref().is_some_and(|e| e.contains(why))).await;
        }
        assert_eq!(*endpoints.lock().unwrap(), HashMap::from([("b".into(), "http://127.0.0.1:1/sd".into())]));
        let mut bare = Harness::start(1, true);
        bare.send(branch("x", "one", "http://127.0.0.1:1/sd"));
        bare.until(|view| view.rejected.as_deref().is_some_and(|e| e.contains("ghost branch runner"))).await;
        assert!(bare.view.rows.is_empty());
        bare.send(Command::Stop);
        bare.closed().await.0.clean(0).unwrap();
        drop(running);
        harness.send(Command::Stop);
        harness.closed().await.0.clean(0).unwrap();
    }

    #[tokio::test]
    async fn a_closed_command_channel_stops_every_branch() {
        let mut harness = Harness::start(1, false);
        let running = harness.branch("running", "one").await;
        let Harness { fixture, commands, mut events, driver, .. } = harness;
        drop(commands);
        timeout(Duration::from_secs(5), driver).await.unwrap().unwrap();
        let mut last = None;
        while let Ok(event) = events.try_recv() {
            last = Some(event);
        }
        assert!(matches!(last, Some(Event::Closed(Closing::Stopped))));
        assert!(running.finish.is_closed());
        fixture.clean(1).unwrap();
    }
}
