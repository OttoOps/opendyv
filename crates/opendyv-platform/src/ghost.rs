use crate::{DisplayInfo, ExecutorConfig, H264ScreenCapturer, PlatformError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
#[doc(hidden)]
pub mod bridge;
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
        Self::start_inner(width, height, dry_run).map_err(ghost_error)
    }

    fn start_inner(width: u32, height: u32, dry_run: bool) -> anyhow::Result<Self> {
        let probe = crate::probe_ghost_readiness();
        anyhow::ensure!(probe.check.status == crate::ReadinessStatus::Ready, "{}", probe.check.summary);
        let (supervisor, target) = supervisor::Supervisor::start(width, height)?;
        let bridge = if dry_run {
            None
        } else {
            let worker = bridge::InputWorker::connect(
                &mut bridge::Timeout,
                target.wayland.clone(),
                target.wayland.parent().unwrap().into(),
                (width, height),
                std::time::Duration::from_secs(5),
            )?;
            Some(worker.start_bridge(target.eis.clone())?)
        };
        Ok(Self { target, bridge, supervisor })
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
    use std::os::unix::fs::MetadataExt;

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
