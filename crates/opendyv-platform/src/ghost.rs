use crate::{DisplayInfo, ExecutorConfig, H264ScreenCapturer, PlatformError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
#[doc(hidden)]
pub mod bridge;
#[cfg(target_os = "linux")]
mod confine;
#[cfg(target_os = "linux")]
mod launch;
#[cfg(target_os = "linux")]
mod supervisor;

pub struct GhostFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

#[derive(Clone, Default)]
pub struct GhostPreview(Arc<Mutex<Option<Arc<GhostFrame>>>>);

impl GhostPreview {
    pub fn latest(&self) -> Option<Arc<GhostFrame>> {
        self.0.lock().unwrap_or_else(|err| err.into_inner()).clone()
    }

    #[cfg(target_os = "linux")]
    pub(crate) fn publish(&self, width: u32, height: u32, rgba: &[u8]) {
        if Arc::strong_count(&self.0) > 1 {
            let frame = Arc::new(GhostFrame { width, height, rgba: rgba.to_vec() });
            *self.0.lock().unwrap_or_else(|err| err.into_inner()) = Some(frame);
        }
    }
}

#[derive(Debug, Clone)]
pub struct GhostTarget {
    pub(crate) wayland: PathBuf,
    pub(crate) eis: PathBuf,
    display: DisplayInfo,
}

impl GhostTarget {
    pub fn display(&self) -> &DisplayInfo {
        &self.display
    }
    pub fn wayland_socket(&self) -> &Path {
        &self.wayland
    }
    pub fn eis_socket(&self) -> &Path {
        &self.eis
    }

    pub fn executor_config(&self, dry_run: bool) -> ExecutorConfig {
        ExecutorConfig { dry_run, display: self.display.clone(), force_backend: None, ghost: Some(self.clone()) }
    }

    #[cfg(target_os = "linux")]
    pub fn open_capture(
        &self,
        max_width: u32,
        fps: u32,
        preview: GhostPreview,
    ) -> Result<H264ScreenCapturer, PlatformError> {
        crate::capture::screencopy::open(self, max_width, fps, preview)
    }
    #[cfg(not(target_os = "linux"))]
    pub fn open_capture(&self, _: u32, _: u32, _: GhostPreview) -> Result<H264ScreenCapturer, PlatformError> {
        Err(unsupported())
    }
}

#[cfg(target_os = "linux")]
pub use supervisor::WriterPause;

#[cfg(not(target_os = "linux"))]
pub struct WriterPause;

/// Live input for a ghost desktop. Dropping it releases held keys and buttons.
pub struct GhostInput {
    #[cfg(target_os = "linux")]
    _bridge: bridge::EisBridge,
}

pub struct GhostDesktop {
    target: GhostTarget,
    #[cfg(target_os = "linux")]
    bridge: Option<bridge::EisBridge>,
    #[cfg(target_os = "linux")]
    supervisor: supervisor::Supervisor,
}

impl GhostDesktop {
    pub fn target(&self) -> &GhostTarget {
        &self.target
    }
    pub fn runtime_dir(&self) -> &Path {
        self.target.wayland.parent().expect("absolute Wayland socket")
    }
}

#[cfg(not(target_os = "linux"))]
fn unsupported() -> PlatformError {
    PlatformError::Ghost("ghost desktops require Linux".into())
}

#[cfg(not(target_os = "linux"))]
impl GhostDesktop {
    pub fn start(_: u32, _: u32, _: bool) -> Result<Self, PlatformError> {
        Err(unsupported())
    }
    pub fn start_confined(_: u32, _: u32, _: &Path) -> Result<Self, PlatformError> {
        Err(unsupported())
    }
    pub fn open_input(&self) -> Result<GhostInput, PlatformError> {
        Err(unsupported())
    }
    pub fn pause_writers(&self) -> Result<WriterPause, PlatformError> {
        Err(unsupported())
    }
    pub fn launch(&mut self, _: &[String]) -> Result<(), PlatformError> {
        Err(unsupported())
    }
    pub fn stop(self) -> Result<(), PlatformError> {
        Err(unsupported())
    }
}

#[cfg(target_os = "linux")]
impl GhostDesktop {
    pub fn start(width: u32, height: u32, dry_run: bool) -> Result<Self, PlatformError> {
        Self::start_inner(width, height, dry_run, None).map_err(ghost_error)
    }

    /// Starts a ghost whose processes can write only below `workspace` and the ghost's private directory.
    /// Fails when the kernel cannot enforce that. Input stays closed until `open_input`.
    pub fn start_confined(width: u32, height: u32, workspace: &Path) -> Result<Self, PlatformError> {
        Self::start_inner(width, height, true, Some(workspace)).map_err(ghost_error)
    }

    fn start_inner(width: u32, height: u32, dry_run: bool, writable: Option<&Path>) -> anyhow::Result<Self> {
        let probe = crate::probe_ghost_readiness();
        anyhow::ensure!(probe.check.status == crate::ReadinessStatus::Ready, "{}", probe.check.summary);
        let (supervisor, target) = supervisor::Supervisor::start(width, height, writable)?;
        let mut this = Self { target, bridge: None, supervisor };
        if !dry_run {
            this.bridge = Some(this.bridge()?);
        }
        Ok(this)
    }

    fn bridge(&self) -> anyhow::Result<bridge::EisBridge> {
        let worker = bridge::InputWorker::connect(
            &mut bridge::Timeout,
            self.target.wayland.clone(),
            self.runtime_dir().into(),
            (self.target.display.width, self.target.display.height),
            std::time::Duration::from_secs(5),
        )?;
        worker.start_bridge(self.target.eis.clone())
    }

    /// Opens the EIS bridge at `target().eis_socket()`. Only one input can be open at a time.
    pub fn open_input(&self) -> Result<GhostInput, PlatformError> {
        if self.bridge.is_some() {
            return Err(PlatformError::Ghost("ghost input is already open".into()));
        }
        self.bridge().map(|bridge| GhostInput { _bridge: bridge }).map_err(ghost_error)
    }

    /// Stops every process in the ghost and returns once all of them have stopped.
    pub fn pause_writers(&self) -> Result<WriterPause, PlatformError> {
        self.supervisor.pause().map_err(ghost_error)
    }

    pub fn launch(&mut self, argv: &[String]) -> Result<(), PlatformError> {
        let args = launch::prepare(self.runtime_dir(), argv).map_err(ghost_error)?;
        self.supervisor.launch(&self.target.wayland, &args).map_err(ghost_error)
    }

    pub fn stop(mut self) -> Result<(), PlatformError> {
        drop(self.bridge.take());
        self.supervisor.stop().map_err(ghost_error)
    }
}

#[cfg(target_os = "linux")]
fn ghost_error(err: anyhow::Error) -> PlatformError {
    PlatformError::Ghost(format!("{err:#}"))
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::{DesktopCommandExecutor, InputBackendKind, OverlayState};
    use opendyv_protocol::{CommandBody, CommandKind};
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    #[tokio::test]
    async fn dry_run_leaves_the_listener_empty_and_missing_eis_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let target = GhostTarget {
            display: DisplayInfo {
                id: 1,
                name: "HEADLESS-1".into(),
                x: 0,
                y: 0,
                width: 640,
                height: 400,
                scale_factor: 1.,
                is_primary: true,
            },
            wayland: dir.path().join("wayland-0"),
            eis: dir.path().join("eis"),
        };
        let listener = std::os::unix::net::UnixListener::bind(target.eis_socket()).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut command = CommandBody::empty(CommandKind::Move);
        command.x = Some(0.25);
        command.y = Some(0.5);
        let make = |dry_run| {
            let mut config = target.executor_config(dry_run);
            config.force_backend = Some(InputBackendKind::LinuxYdotool);
            DesktopCommandExecutor::new(config, Arc::default()).unwrap()
        };
        let dry = make(true);
        assert!(dry.execute("move", &command).await.ok);
        dry.shutdown().await.unwrap();
        drop(dry);
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        drop(listener);
        std::fs::remove_file(target.eis_socket()).unwrap();
        let live = make(false);
        assert_eq!(live.backend(), InputBackendKind::LinuxGhost);
        let result = live.execute("move", &command).await;
        assert!(!result.ok);
        assert!(result.error.unwrap().contains("ghost EIS connection failed"));
    }

    fn wait_until(mut check: impl FnMut() -> bool) {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while !check() {
            assert!(std::time::Instant::now() < deadline, "ghost test timed out");
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
    }

    #[test]
    fn confined_ghost_writes_only_its_workspace_and_pauses_every_writer() {
        if crate::probe_ghost_readiness().check.status != crate::ReadinessStatus::Ready
            || crate::ydotool::find_executable_on_path("setsid").is_none()
        {
            return;
        }
        let base = tempfile::tempdir().unwrap();
        let (workspace, outside) = (base.path().join("workspace"), base.path().join("outside"));
        std::fs::create_dir(&workspace).unwrap();
        std::fs::create_dir(&outside).unwrap();
        confine::ABI_OVERRIDE.with(|abi| abi.set(Some(2)));
        let refused = GhostDesktop::start_confined(480, 320, &workspace).err().unwrap().to_string();
        confine::ABI_OVERRIDE.with(|abi| abi.set(None));
        assert!(refused.contains("confinement is unavailable"), "{refused}");
        let mut ghost = GhostDesktop::start_confined(480, 320, &workspace).unwrap();
        let runtime = ghost.runtime_dir().to_owned();
        assert!(!ghost.target().eis_socket().exists());
        let home = std::env::var("HOME").unwrap();
        let app = base.path().join("firefox");
        std::fs::write(
            &app,
            r#"#!/bin/sh
echo branch > "$4/inside"
echo leak > "$5/outside"
echo leak > "$EXPECTED_HOME/opendyv-ghost-leak"
echo private > "$HOME/private" && printf '%s\n%s\n%s' "$HOME" "$TMPDIR" "$PWD" > "$4/env"
setsid -f sh -c 'n=0; while :; do n=$((n+1)); echo $n > "$0/counter"; sleep 0.01; done' "$4"
exec sleep 60
"#
            .replace("$EXPECTED_HOME", &home),
        )
        .unwrap();
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o700)).unwrap();
        let args = [&app, &workspace, &outside].map(|path| path.display().to_string());
        ghost.launch(&args).unwrap();
        wait_until(|| {
            std::fs::read_to_string(workspace.join("counter")).is_ok_and(|n| n.trim().parse::<u32>().is_ok())
        });
        wait_until(|| workspace.join("env").exists());
        assert_eq!(std::fs::read_to_string(workspace.join("inside")).unwrap(), "branch\n");
        assert_eq!(std::fs::read_dir(&outside).unwrap().count(), 0);
        assert!(!std::path::Path::new(&home).join("opendyv-ghost-leak").exists());
        let env = std::fs::read_to_string(workspace.join("env")).unwrap();
        let workspace_real = workspace.canonicalize().unwrap();
        let expected = [runtime.join("home"), runtime.join("tmp"), workspace_real];
        assert_eq!(env.lines().map(std::path::PathBuf::from).collect::<Vec<_>>(), expected);
        assert_eq!(std::fs::read_to_string(runtime.join("home/private")).unwrap(), "private\n");
        let count = || std::fs::read_to_string(workspace.join("counter")).unwrap();
        for _ in 0..2 {
            let pause = ghost.pause_writers().unwrap();
            let frozen = count();
            std::thread::sleep(std::time::Duration::from_millis(150));
            assert_eq!(count(), frozen);
            drop(pause);
            wait_until(|| count() != frozen);
        }
        let input = ghost.open_input().unwrap();
        assert!(ghost.target().eis_socket().exists());
        assert!(ghost.open_input().is_err());
        drop(input);
        assert!(!ghost.target().eis_socket().exists());
        drop(ghost.open_input().unwrap());
        let _paused = ghost.pause_writers().unwrap();
        ghost.stop().unwrap();
        assert!(!runtime.exists());
        let last = count();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(count(), last);
    }

    #[tokio::test]
    async fn headless_capture_and_direct_eis() {
        if crate::probe_ghost_readiness().check.status != crate::ReadinessStatus::Ready {
            return;
        }
        let ghost = GhostDesktop::start(640, 400, false).unwrap();
        let dir = ghost.runtime_dir().to_owned();
        assert_eq!(dir.metadata().unwrap().mode() & 0o777, 0o700);
        let target = ghost.target();
        let preview = GhostPreview::default();
        let mut capture = target.open_capture(640, 15, preview.clone()).unwrap();
        assert_eq!(capture.backend_name(), "wlr-screencopy");
        for _ in 0..2 {
            let encoded = capture.capture_and_encode().unwrap();
            assert_eq!((encoded.width, encoded.height), (640, 400));
            assert!(!encoded.annex_b.is_empty());
            let frame = preview.latest().unwrap();
            assert_eq!((frame.width, frame.height, frame.rgba.len()), (640, 400, 640 * 400 * 4));
            assert!(frame.rgba.as_chunks::<4>().0.iter().all(|p| p[3] == 255));
        }
        let bridge = ghost.bridge.as_ref().unwrap();
        for dry_run in [true, false] {
            let mut config = target.executor_config(dry_run);
            config.force_backend = Some(InputBackendKind::Enigo);
            let executor = DesktopCommandExecutor::new(config, Arc::new(OverlayState::new())).unwrap();
            assert_eq!(
                executor.backend(),
                if dry_run { InputBackendKind::DryRun } else { InputBackendKind::LinuxGhost }
            );
            let mut command = CommandBody::empty(CommandKind::Move);
            command.x = Some(0.4);
            command.y = Some(0.3);
            let result = executor.execute("move", &command).await;
            assert!(result.ok, "{:?}", result.error);
            executor.shutdown().await.unwrap();
            drop(executor);
            let (count, _) = bridge.sync_snapshot(&mut bridge::Timeout, std::time::Duration::from_secs(3)).unwrap();
            assert_eq!(count, usize::from(!dry_run));
        }
        ghost.stop().unwrap();
        assert!(!dir.exists());
        assert!(capture.capture_and_encode().is_err());
    }
}
