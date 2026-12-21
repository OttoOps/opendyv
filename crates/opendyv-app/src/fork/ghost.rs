use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};

use anyhow::{Context, Result, anyhow, bail, ensure};
use opendyv_auth::{AuthError, Credentials};
use opendyv_platform::{GhostDesktop, GhostFrame, GhostInput, GhostPreview, GhostTarget, WindowTracker, WriterPause};
use opendyv_protocol::CommandKind;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use super::manager::BranchRunner;
use super::state::Branch;
use super::workspace::{IsolationProvider, Workspace, WriteIsolation};
use crate::preferences::PrivacyOptions;
use crate::privacy_args::SessionLens;
use crate::runner::{
    GhostOptions, RunOptions, SessionBindMeta, SessionEvent, SessionHooks, SessionPrivacy, ShutdownReason,
    run_with_hooks,
};

pub(crate) const WORKSPACE: &str = "{workspace}";
const FRAME_MAGIC: &[u8; 8] = b"ODVGHST1";
const SESSION_STOP: std::time::Duration = std::time::Duration::from_secs(10);

type CredentialFuture = Pin<Box<dyn Future<Output = Result<Credentials, AuthError>> + Send>>;
pub(crate) type CredentialSource = Arc<dyn Fn() -> CredentialFuture + Send + Sync>;
pub(crate) type Endpoints = Arc<Mutex<HashMap<String, String>>>;

pub(crate) struct GhostRunner {
    session: RunOptions,
    size: (u32, u32),
    launch: Vec<Box<[String]>>,
    credentials: CredentialSource,
    endpoints: Endpoints,
}

pub(crate) fn preflight() -> Result<()> {
    let ghost = opendyv_platform::probe_ghost_readiness();
    ensure!(
        ghost.check.status == opendyv_platform::ReadinessStatus::Ready,
        "ghost desktops are unavailable: {}. {}",
        ghost.check.summary,
        ghost.check.remediation.join(". ")
    );
    GhostDesktop::reap_stale()?;
    Ok(())
}

impl GhostRunner {
    pub fn new(session: RunOptions, size: (u32, u32), launch: Vec<Box<[String]>>) -> Self {
        Self::with_credentials(session, size, launch, Arc::new(|| Box::pin(opendyv_auth::resolve_credentials())))
    }

    pub fn with_credentials(
        session: RunOptions,
        size: (u32, u32),
        launch: Vec<Box<[String]>>,
        credentials: CredentialSource,
    ) -> Self {
        Self { session, size, launch, credentials, endpoints: Endpoints::default() }
    }

    pub fn endpoints(&self) -> Endpoints {
        self.endpoints.clone()
    }
}

struct Desktop {
    ghost: GhostDesktop,
    parked: Option<WriterPause>,
    launched: bool,
}

pub(crate) struct GhostBranch(Mutex<Desktop>);

impl GhostBranch {
    fn lock(&self) -> MutexGuard<'_, Desktop> {
        self.0.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn resume(&self) -> MutexGuard<'_, Desktop> {
        let mut desktop = self.lock();
        desktop.parked = None;
        desktop
    }
}

struct Paused<'a> {
    _pause: Option<WriterPause>,
    _desktop: MutexGuard<'a, Desktop>,
}

impl Drop for Paused<'_> {
    fn drop(&mut self) {}
}

impl WriteIsolation for GhostBranch {
    fn pause_writers(&self) -> Result<impl Drop + '_> {
        let desktop = self.lock();
        let pause = match desktop.parked {
            Some(_) => None,
            None => Some(desktop.ghost.pause_writers()?),
        };
        Ok(Paused { _pause: pause, _desktop: desktop })
    }
}

impl IsolationProvider for GhostRunner {
    type Guard = GhostBranch;

    fn restrict_writes_to(&self, workspace: &Path) -> Result<GhostBranch> {
        let ghost = GhostDesktop::start_confined(self.size.0, self.size.1, workspace)?;
        Ok(GhostBranch(Mutex::new(Desktop { ghost, parked: None, launched: false })))
    }
}

enum Ending {
    Finished,
    Closed,
    Failed(String),
}

fn ending(event: &SessionEvent) -> Option<Ending> {
    match event {
        SessionEvent::TaskFinished { .. } => Some(Ending::Finished),
        SessionEvent::CommandResult { kind: CommandKind::Stop | CommandKind::Hangup, ok: true, .. } => {
            Some(Ending::Finished)
        }
        SessionEvent::SessionClosed { .. } => Some(Ending::Closed),
        SessionEvent::Error(error) => Some(Ending::Failed(error.clone())),
        _ => None,
    }
}

impl BranchRunner for GhostRunner {
    type Input = GhostInput;

    fn open_input(&self, _: &Branch, workspace: &Workspace<GhostBranch>) -> Result<GhostInput> {
        Ok(workspace.guard.resume().ghost.open_input()?)
    }

    async fn run(
        &self,
        branch: &Branch,
        workspace: &Workspace<GhostBranch>,
        input: Option<GhostInput>,
    ) -> Result<Vec<u8>> {
        let target = {
            let mut desktop = workspace.guard.resume();
            if !desktop.launched {
                desktop.launched = true;
                let path = workspace.path().to_str().context("branch workspace path is not UTF-8")?;
                for (i, argv) in self.launch.iter().enumerate() {
                    let argv: Vec<_> = argv.iter().map(|arg| arg.replace(WORKSPACE, path)).collect();
                    desktop.ghost.launch(&argv).map_err(|err| anyhow!("--launch #{} failed: {err}", i + 1))?;
                }
            }
            desktop.ghost.target().clone()
        };
        let mut options = self.session.clone();
        options.dry_run = input.is_none();
        options.initial_prompt = Some(branch.instruction.clone());
        options.record_procedure = false;
        options.save_as_procedure = None;
        options.no_audio = true;
        let endpoint = self.endpoints.lock().unwrap_or_else(|err| err.into_inner()).get(&branch.name).cloned();
        if let Some(url) = endpoint {
            options.signaling_url = Some(url);
            options.no_discovery = true;
        }
        options.ghost = Some(GhostOptions {
            cow_home: false,
            size: self.size,
            launch: Vec::new(),
            preview: GhostPreview::default(),
            control: None,
            attached: Some(target.clone()),
        });
        let session = Session::start(options, self.credentials.clone())?;
        let end = session.finish().await;
        drop(input);
        match end? {
            Some(Ending::Finished) => {}
            Some(Ending::Failed(error)) => bail!("{error}"),
            Some(Ending::Closed) | None => bail!("session ended before the task finished"),
        }
        {
            let mut desktop = workspace.guard.lock();
            desktop.parked = Some(desktop.ghost.pause_writers()?);
        }
        if self.session.no_video {
            return Ok(Vec::new());
        }
        let width = self.size.0;
        let frame = final_frame(&target, width, &self.session.privacy).await?;
        Ok(encode_frame(branch.id, &frame))
    }
}

struct Session {
    stop: Option<oneshot::Sender<()>>,
    done: Option<oneshot::Receiver<Result<Option<Ending>>>>,
    exited: std::sync::mpsc::Receiver<()>,
}

impl Session {
    fn start(options: RunOptions, credentials: CredentialSource) -> Result<Self> {
        let (stop, stopped) = oneshot::channel::<()>();
        let (finished, done) = oneshot::channel();
        let (alive, exited) = std::sync::mpsc::channel::<()>();
        std::thread::Builder::new().name("fork-branch-session".into()).spawn(move || {
            let _alive = alive;
            let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build();
            let result = runtime.map_err(anyhow::Error::from).and_then(|runtime| {
                runtime.block_on(async move {
                    let (events, mut observed) = mpsc::unbounded_channel();
                    let (_prompts, input) = mpsc::channel(1);
                    let hooks = SessionHooks {
                        confirm: None,
                        quiet_stdout: true,
                        overlay: Arc::default(),
                        input,
                        observe: Arc::new(move |event| {
                            if let Some(end) = ending(&event) {
                                let _ = events.send(end);
                            }
                        }),
                    };
                    let mut end = None;
                    let shutdown = async {
                        tokio::select! {
                            observed = observed.recv() => end = observed,
                            _ = stopped => {}
                        }
                        ShutdownReason::ExplicitQuit
                    };
                    run_with_hooks(options, credentials(), Some(hooks), shutdown).await?;
                    Ok(end.or_else(|| observed.try_recv().ok()))
                })
            });
            let _ = finished.send(result);
        })?;
        Ok(Self { stop: Some(stop), done: Some(done), exited })
    }

    async fn finish(mut self) -> Result<Option<Ending>> {
        let done = self.done.take().context("branch session already finished")?;
        done.await.context("branch session thread stopped")?
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = self.exited.recv_timeout(SESSION_STOP) {
            tracing::warn!("branch session did not stop within {SESSION_STOP:?}, still waiting");
            let _ = self.exited.recv();
        }
    }
}

async fn final_frame(target: &GhostTarget, width: u32, privacy_options: &PrivacyOptions) -> Result<Arc<GhostFrame>> {
    let mut options = privacy_options.clone();
    options.launcher_policy = None;
    #[cfg(target_os = "linux")]
    let tracker = target.window_tracker().map(|tracker| Box::new(tracker) as Box<dyn WindowTracker>);
    #[cfg(not(target_os = "linux"))]
    let tracker: Result<Box<dyn WindowTracker>, String> = Err("ghost desktops require Linux".into());
    #[cfg(target_os = "linux")]
    let ghost_dbus = target.dbus_address();
    #[cfg(not(target_os = "linux"))]
    let ghost_dbus = None;
    let meta = SessionBindMeta {
        max_width: width,
        video_enabled: true,
        is_ghost: true,
        ghost_dbus,
        cli_lens_locked: options.lens.is_some(),
        ..SessionBindMeta::default()
    };
    let privacy = SessionPrivacy::bind_with_meta(&options, tracker, target.display(), 4, meta).await?;
    let provider = Arc::clone(privacy.provider());
    let lens = privacy.lens().cloned();
    let lens_source = privacy.lens_source();
    let target = target.clone();
    let frame = tokio::task::spawn_blocking(move || -> Result<Arc<GhostFrame>> {
        let preview = GhostPreview::default();
        let mut capture = target.open_capture(width, 4, preview.clone())?;
        capture.set_privacy(Arc::clone(&provider));
        let slot = Arc::clone(provider.lens());
        match lens {
            Some(SessionLens::Desktop(scope)) => {
                let rect = opendyv_platform::WindowRect::from(target.display());
                let encoded = capture.lens_frame_size(rect)?;
                slot.show_with_source(scope, rect, encoded, lens_source)
                    .map_err(|err| anyhow!("cannot start the App Lens: {err}"))?;
            }
            Some(SessionLens::Portal) => {
                anyhow::bail!(
                    "--app-lens portal cannot be used with --ghost; ghost desktops do not run a desktop portal"
                );
            }
            None => {}
        }
        capture.set_lens(slot);
        capture.capture_and_encode()?;
        preview.latest().context("ghost capture produced no frame")
    })
    .await??;
    drop(privacy);
    Ok(frame)
}

pub(crate) fn encode_frame(branch: Uuid, frame: &GhostFrame) -> Vec<u8> {
    let mut artifact = Vec::with_capacity(32 + frame.rgba.len());
    artifact.extend_from_slice(FRAME_MAGIC);
    artifact.extend_from_slice(branch.as_bytes());
    artifact.extend_from_slice(&frame.width.to_be_bytes());
    artifact.extend_from_slice(&frame.height.to_be_bytes());
    artifact.extend_from_slice(&frame.rgba);
    artifact
}

pub(crate) fn decode_frame(branch: Uuid, artifact: &[u8]) -> Result<GhostFrame> {
    let (header, rgba) = artifact.split_at_checked(32).context("truncated ghost preview")?;
    ensure!(&header[..8] == FRAME_MAGIC, "not a ghost preview");
    ensure!(header[8..24] == *branch.as_bytes(), "ghost preview belongs to another branch");
    let width = u32::from_be_bytes(header[24..28].try_into()?);
    let height = u32::from_be_bytes(header[28..32].try_into()?);
    ensure!(
        u64::from(width) * u64::from(height) * 4 == rgba.len() as u64,
        "ghost preview size does not match its pixels"
    );
    Ok(GhostFrame { width, height, rgba: rgba.to_vec() })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::Duration;

    use clap::Parser;
    use opendyv_auth::AuthSource;
    use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
    use opendyv_platform::{ReadinessStatus, probe_ghost_readiness};
    use opendyv_protocol::{ClientEvent, CommandBody, CommandUpdate, CommandUpdateOp, parse_dsl_line};
    use tempfile::TempDir;

    use super::super::checkpoint::{Checkpoint, Manifest};
    use super::super::manager::Manager;
    use super::super::state::Status;
    use super::*;

    const WAIT: Duration = Duration::from_secs(20);
    const SIZE: (u32, u32) = (480, 320);

    #[test]
    fn previews_are_bound_to_their_branch() {
        let branch = Uuid::new_v4();
        let frame = GhostFrame { width: 2, height: 1, rgba: vec![1, 2, 3, 255, 4, 5, 6, 255] };
        let artifact = encode_frame(branch, &frame);
        let decoded = decode_frame(branch, &artifact).unwrap();
        assert_eq!((decoded.width, decoded.height, decoded.rgba), (2, 1, frame.rgba.clone()));
        assert!(decode_frame(Uuid::new_v4(), &artifact).err().unwrap().to_string().contains("another branch"));
        assert!(decode_frame(branch, &artifact[..artifact.len() - 1]).is_err());
        assert!(decode_frame(branch, &artifact[..31]).is_err());
        let mut forged = artifact.clone();
        forged[0] ^= 1;
        assert!(decode_frame(branch, &forged).is_err());
    }

    #[test]
    fn a_host_without_ghost_support_refuses_to_start_a_branch() {
        if ready() {
            return;
        }
        let argv = ["opendyv", "run", "--no-audio", "--signaling-url", "ws://127.0.0.1:9/unused"];
        let crate::Commands::Run(args) = crate::Cli::try_parse_from(argv).unwrap().command else { unreachable!() };
        let workspace = tempfile::tempdir().unwrap();
        assert!(GhostRunner::new(args.into(), SIZE, Vec::new()).restrict_writes_to(workspace.path()).is_err());
        assert_eq!(fs::read_dir(workspace.path()).unwrap().count(), 0);
    }

    fn ready() -> bool {
        let setsid = std::env::var_os("PATH")
            .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("setsid").is_file()));
        let workspace = tempfile::tempdir().unwrap();
        setsid
            && probe_ghost_readiness().check.status == ReadinessStatus::Ready
            && GhostDesktop::start_confined(SIZE.0, SIZE.1, workspace.path()).is_ok()
    }

    fn update(id: &str, command: CommandBody) -> CommandUpdate {
        CommandUpdate {
            id: id.into(),
            op: CommandUpdateOp::Ready,
            input_video_capture_ntp_ms: None,
            command: Some(command),
            preview: None,
            append: None,
            field: None,
            command_type: None,
        }
    }

    fn alive(pid: u32) -> bool {
        fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| stat.rsplit(')').next().is_some_and(|rest| !rest.trim_start().starts_with('Z')))
    }

    async fn wait_until(mut check: impl FnMut() -> bool) {
        tokio::time::timeout(WAIT, async {
            while !check() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .expect("fork ghost test timed out");
    }

    struct Fixture {
        base: TempDir,
        server: MockServer,
        peer: MockPeer,
    }

    impl Fixture {
        async fn new() -> Self {
            let base = tempfile::tempdir().unwrap();
            fs::create_dir(base.path().join("source")).unwrap();
            fs::write(base.path().join("source/draft"), "original\n").unwrap();
            fs::create_dir(base.path().join("storage")).unwrap();
            fs::set_permissions(base.path().join("storage"), fs::Permissions::from_mode(0o700)).unwrap();
            fs::create_dir(base.path().join("outside")).unwrap();
            let app = base.path().join("firefox");
            fs::write(
                &app,
                r#"#!/bin/sh
w="$4"
ghost=${WAYLAND_DISPLAY%/*}
echo edited > "$w/draft"
(echo leak > "$5/leak") 2>/dev/null
printf '%s' "$ghost" > "$w/runtime"
setsid -f sh -c '
echo $$ > "$0/writer"
n=0
while :; do
    [ -S "$1/eis" ] && : > "$0/input-opened"
    n=$((n+1))
    echo $n > "$0/counter"
    sleep 0.01
done' "$w" "$ghost"
exec sleep 60
"#,
            )
            .unwrap();
            fs::set_permissions(&app, fs::Permissions::from_mode(0o700)).unwrap();
            let peer = MockPeer::new();
            let server =
                MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
            Self { base, server, peer }
        }

        fn manager(&self, dry_run: bool) -> Manager<GhostRunner> {
            let url = self.server.signaling_url();
            let argv = ["opendyv", "run", "--no-audio", "--no-ice-servers", "--signaling-url", &url];
            let crate::Commands::Run(args) = crate::Cli::try_parse_from(argv).unwrap().command else { unreachable!() };
            let app = self.base.path().join("firefox").display().to_string();
            let outside = self.base.path().join("outside").display().to_string();
            let runner = GhostRunner::with_credentials(
                args.into(),
                SIZE,
                vec![Box::new([app, WORKSPACE.into(), outside])],
                Arc::new(|| {
                    Box::pin(async {
                        Ok(Credentials {
                            access_token: "synthetic-fork-token".into(),
                            account_id: None,
                            source: AuthSource::EnvVar,
                        })
                    })
                }),
            );
            let checkpoint =
                Checkpoint::capture(&self.base.path().join("source"), &self.base.path().join("storage")).unwrap();
            Manager::new(checkpoint, runner, 1, dry_run).unwrap()
        }

        fn workspace(&self) -> Option<PathBuf> {
            fs::read_dir(self.base.path().join("storage"))
                .unwrap()
                .map(|entry| entry.unwrap().path())
                .find(|path| path.is_dir() && path.join("counter").is_file())
        }

        async fn started(&self) -> (PathBuf, PathBuf, u32) {
            wait_until(|| self.workspace().is_some_and(|w| w.join("runtime").is_file() && w.join("writer").is_file()))
                .await;
            let workspace = self.workspace().unwrap();
            let runtime = PathBuf::from(fs::read_to_string(workspace.join("runtime")).unwrap());
            let writer = fs::read_to_string(workspace.join("writer")).unwrap().trim().parse().unwrap();
            (workspace, runtime, writer)
        }

        async fn prompt(&self, instruction: &str) {
            let event = self.peer.wait_for_received(1, WAIT).await.unwrap();
            assert!(matches!(event, ClientEvent::InputTextAppend { text, .. } if text == instruction));
        }

        async fn finish(&self) {
            self.end(CommandKind::TaskFinish).await;
        }

        async fn end(&self, kind: CommandKind) {
            let commands =
                vec![update("move", parse_dsl_line("move 10,20").unwrap()), update("end", CommandBody::empty(kind))];
            self.peer.act(vec![PeerAction::commands(1, commands)]).await.unwrap();
        }

        fn assert_contained(&self) {
            assert_eq!(fs::read_dir(self.base.path().join("outside")).unwrap().count(), 0);
            assert_eq!(fs::read_to_string(self.base.path().join("source/draft")).unwrap(), "original\n");
        }

        async fn shutdown(self) {
            self.peer.shutdown().await;
            self.server.shutdown().await;
        }
    }

    async fn next(manager: &mut Manager<GhostRunner>) -> Uuid {
        tokio::time::timeout(WAIT, manager.next()).await.unwrap().unwrap()
    }

    fn counter(workspace: &Path) -> String {
        fs::read_to_string(workspace.join("counter")).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_branch_stays_confined_and_paused_through_review_and_export() {
        if !ready() {
            return;
        }
        let fixture = Fixture::new().await;
        let mut manager = fixture.manager(false);
        let id = manager.submit("edit".into(), "edit the draft".into()).unwrap();
        let (workspace, runtime, writer) = fixture.started().await;
        fixture.prompt("edit the draft").await;
        assert!(workspace.join("input-opened").exists());
        fixture.finish().await;
        assert_eq!(next(&mut manager).await, id);
        let Status::Completed(result) = &manager.comparison()[0].status else {
            panic!("branch did not complete");
        };
        let frame = decode_frame(id, &result.artifact).unwrap();
        assert_eq!((frame.width, frame.height), SIZE);
        assert!(frame.rgba.as_chunks::<4>().0.iter().all(|pixel| pixel[3] == 255));
        let changes = result.preview.changes();
        let draft = changes.iter().find(|change| change.path == Path::new("draft")).unwrap();
        assert!(draft.text.as_ref().unwrap().contains("+edited"));
        let reviewed = counter(&workspace);
        std::thread::sleep(Duration::from_millis(150));
        assert_eq!(counter(&workspace), reviewed);
        assert!(alive(writer));
        let (review, digest) = (result.review, result.preview.digest());
        manager.approve(id, review).unwrap();
        let export = fixture.base.path().join("kept");
        manager.keep(id, review, &export).await.unwrap();
        assert_eq!(Manifest::read(&fs::File::open(&export).unwrap()).unwrap().digest(), digest);
        assert_eq!(counter(&export), reviewed);
        assert!(!runtime.exists() && !workspace.exists());
        wait_until(|| !alive(writer)).await;
        fixture.assert_contained();
        fixture.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_branch_ended_by_stop_or_hangup_completes() {
        if !ready() {
            return;
        }
        for kind in [CommandKind::Stop, CommandKind::Hangup] {
            let fixture = Fixture::new().await;
            let mut manager = fixture.manager(true);
            let id = manager.submit("end".into(), "end the task".into()).unwrap();
            fixture.started().await;
            fixture.prompt("end the task").await;
            fixture.end(kind.clone()).await;
            assert_eq!(next(&mut manager).await, id);
            assert!(matches!(manager.comparison()[0].status, Status::Completed(_)), "{kind:?} did not complete");
            manager.discard_all().await.unwrap();
            fixture.assert_contained();
            fixture.shutdown().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn dry_run_branch_never_opens_an_input_bridge() {
        if !ready() {
            return;
        }
        let fixture = Fixture::new().await;
        let mut manager = fixture.manager(true);
        let id = manager.submit("dry".into(), "look only".into()).unwrap();
        let (workspace, runtime, _) = fixture.started().await;
        fixture.prompt("look only").await;
        fixture.finish().await;
        assert_eq!(next(&mut manager).await, id);
        assert!(matches!(manager.comparison()[0].status, Status::Completed(_)));
        assert!(!workspace.join("input-opened").exists());
        assert!(!runtime.join("eis").exists());
        manager.discard_all().await.unwrap();
        assert!(!runtime.exists());
        fixture.assert_contained();
        fixture.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancelling_or_dropping_a_live_branch_releases_input_and_stops_its_ghost() {
        if !ready() {
            return;
        }
        for cancel in [true, false] {
            let fixture = Fixture::new().await;
            let mut manager = fixture.manager(false);
            let id = manager.submit("abandoned".into(), "never finish".into()).unwrap();
            let (workspace, runtime, writer) = fixture.started().await;
            fixture.prompt("never finish").await;
            assert!(runtime.join("eis").exists());
            if cancel {
                manager.cancel(id).unwrap();
                assert_eq!(next(&mut manager).await, id);
                assert!(matches!(manager.comparison()[0].status, Status::Cancelled));
                assert!(!runtime.exists() && !workspace.exists());
            } else {
                drop(manager);
            }
            wait_until(|| !runtime.exists() && !workspace.exists() && !alive(writer)).await;
            fixture.assert_contained();
            fixture.shutdown().await;
        }
    }
}
