use crate::{DisplayInfo, ExecutorConfig, H264ScreenCapturer, PlatformError};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[cfg(target_os = "linux")]
use crate::{input::InputDriver, wayland_portal::EisClient};
#[cfg(target_os = "linux")]
use enigo::{Axis, Coordinate, Direction};

#[cfg(target_os = "linux")]
#[doc(hidden)]
pub mod bridge;
#[cfg(target_os = "linux")]
mod cgroup;
#[cfg(target_os = "linux")]
mod confine;
#[cfg(target_os = "linux")]
pub(crate) mod home;
#[cfg(target_os = "linux")]
mod launch;
#[cfg(all(test, target_os = "linux"))]
mod privacy_tests;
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

    pub(crate) fn is_observed(&self) -> bool {
        Arc::strong_count(&self.0) > 1
    }

    pub(crate) fn publish(&self, width: u32, height: u32, rgba: &[u8]) {
        if self.is_observed() {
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

    /// Opens a separate connection to this ghost's input bridge for the launcher.
    #[cfg(target_os = "linux")]
    pub fn open_user_input(&self, dry_run: bool) -> Result<GhostUserInput, PlatformError> {
        if dry_run {
            return Err(PlatformError::Ghost("user input is disabled during a dry run".into()));
        }
        let client = EisClient::connect_ghost(&self.eis, self.display.clone())?;
        Ok(GhostUserInput { client: Some(client) })
    }

    #[cfg(not(target_os = "linux"))]
    pub fn open_user_input(&self, _: bool) -> Result<GhostUserInput, PlatformError> {
        Err(unsupported())
    }

    /// The ghost desktop's private D-Bus session socket beside its Wayland socket.
    pub fn dbus_socket(&self) -> PathBuf {
        self.wayland.parent().map_or_else(|| PathBuf::from("bus"), |dir| dir.join("bus"))
    }

    /// The ghost desktop's private D-Bus address (`unix:path=...`), or `None` when the path
    /// cannot form a valid single D-Bus address. Never reads `$DBUS_SESSION_BUS_ADDRESS`.
    #[cfg(target_os = "linux")]
    pub fn dbus_address(&self) -> Option<String> {
        let path = self.dbus_socket();
        let text = path.to_str()?;
        if text.is_empty() || text.contains([';', '\0', '\n', '\r']) {
            return None;
        }
        Some(format!("unix:path={text}"))
    }

    /// Constructs a synthetic `GhostTarget` for offline isolation tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn from_sockets_for_test(wayland: PathBuf, eis: PathBuf, display: DisplayInfo) -> Self {
        Self { wayland, eis, display }
    }

    /// Finds the ghost Sway compositor's IPC socket (`sway-ipc.*.sock`) beside its Wayland socket.
    #[cfg(target_os = "linux")]
    pub fn sway_ipc_socket(&self) -> Option<PathBuf> {
        use std::os::unix::fs::FileTypeExt as _;

        let dir = self.wayland.parent()?;
        let mut entries: Vec<PathBuf> = std::fs::read_dir(dir)
            .ok()?
            .filter_map(|entry| {
                let entry = entry.ok()?;
                let name = entry.file_name();
                let name = name.to_str()?;
                if name.starts_with("sway-ipc.") && name.ends_with(".sock") && entry.file_type().ok()?.is_socket() {
                    Some(entry.path())
                } else {
                    None
                }
            })
            .collect();
        entries.sort();
        entries.into_iter().next()
    }

    /// Opens a `SwayWindowTracker` bound directly to this ghost desktop's IPC and Wayland sockets.
    #[cfg(target_os = "linux")]
    pub fn window_tracker(&self) -> Result<crate::SwayWindowTracker, String> {
        let sway = self.sway_ipc_socket().ok_or_else(|| "ghost desktop has no sway IPC socket".to_owned())?;
        Ok(crate::SwayWindowTracker::new(sway, &self.wayland, vec![self.display.clone()]))
    }

    pub fn executor_config(&self, dry_run: bool) -> ExecutorConfig {
        ExecutorConfig {
            dry_run,
            display: self.display.clone(),
            force_backend: None,
            ghost: Some(self.clone()),
            privacy: None,
        }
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
pub use cgroup::WriterPause;

#[cfg(not(target_os = "linux"))]
pub struct WriterPause;

/// Live input for a ghost desktop. Dropping it releases held keys and buttons.
pub struct GhostInput {
    #[cfg(target_os = "linux")]
    _bridge: bridge::EisBridge,
}

/// Input from a user driving the ghost preview. The bridge releases this client's
/// holds on disconnect, including when the handle is dropped.
pub struct GhostUserInput {
    #[cfg(target_os = "linux")]
    client: Option<EisClient>,
}

#[cfg(target_os = "linux")]
impl GhostUserInput {
    fn send(&mut self, action: impl FnOnce(&mut EisClient) -> Result<(), PlatformError>) -> Result<(), PlatformError> {
        let client = self.client.as_mut().ok_or_else(|| PlatformError::Ghost("user input disconnected".into()))?;
        action(client).inspect_err(|_| self.client = None)
    }

    /// Absolute coordinates in the ghost display's logical pixels.
    pub fn pointer_to(&mut self, x: i32, y: i32) -> Result<(), PlatformError> {
        self.send(|client| client.move_mouse(x, y, Coordinate::Abs))
    }

    pub fn button(&mut self, name: &str, pressed: bool) -> Result<(), PlatformError> {
        let button = crate::input::parse_mouse_button(Some(name))?;
        self.send(|client| client.button(button, if pressed { Direction::Press } else { Direction::Release }))
    }

    /// Wheel clicks, positive to the right and down.
    pub fn scroll_discrete(&mut self, dx: i32, dy: i32) -> Result<(), PlatformError> {
        if dx.unsigned_abs().max(dy.unsigned_abs()) > crate::input::MAX_SCROLL_TICKS as u32 {
            return Err(PlatformError::Input("excessive scroll".into()));
        }
        self.send(|client| {
            client.scroll(dy, Axis::Vertical)?;
            client.scroll(dx, Axis::Horizontal)
        })
    }

    /// Uses the same key names as the command executor. Send modifiers separately.
    pub fn key(&mut self, name: &str, pressed: bool) -> Result<(), PlatformError> {
        let key = crate::input::parse_key(name)?;
        self.send(|client| client.ghost_user_key(key, pressed))
    }

    /// Waits for the bridge to process this client's releases before handing control back.
    pub fn release_all(&mut self) -> Result<(), PlatformError> {
        self.send(EisClient::release_ghost_input)
    }
}

#[cfg(not(target_os = "linux"))]
impl GhostUserInput {
    pub fn pointer_to(&mut self, _: i32, _: i32) -> Result<(), PlatformError> {
        Err(unsupported())
    }
    pub fn button(&mut self, _: &str, _: bool) -> Result<(), PlatformError> {
        Err(unsupported())
    }
    pub fn scroll_discrete(&mut self, _: i32, _: i32) -> Result<(), PlatformError> {
        Err(unsupported())
    }
    pub fn key(&mut self, _: &str, _: bool) -> Result<(), PlatformError> {
        Err(unsupported())
    }
    pub fn release_all(&mut self) -> Result<(), PlatformError> {
        Err(unsupported())
    }
}

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum GhostHomeChangeKind {
    Added,
    Modified,
    Deleted,
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub struct GhostHomeChange {
    pub path: PathBuf,
    pub kind: GhostHomeChangeKind,
    pub directory: bool,
}

/// A stopped desktop's changes, relative to HOME. Dropping the review discards them.
pub struct GhostHomeReview {
    changes: Vec<GhostHomeChange>,
    #[cfg(target_os = "linux")]
    plan: home::Plan,
    #[cfg(target_os = "linux")]
    supervisor: supervisor::Supervisor,
}

impl GhostHomeReview {
    pub fn changes(&self) -> &[GhostHomeChange] {
        &self.changes
    }

    pub fn keep(self) -> Result<(), PlatformError> {
        #[cfg(target_os = "linux")]
        {
            self.plan.apply().map_err(ghost_error)?;
            self.discard()
        }
        #[cfg(not(target_os = "linux"))]
        Err(unsupported())
    }

    pub fn discard(self) -> Result<(), PlatformError> {
        #[cfg(target_os = "linux")]
        {
            let mut supervisor = self.supervisor;
            supervisor.stop().map_err(ghost_error)
        }
        #[cfg(not(target_os = "linux"))]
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
    pub fn start_cow_home(_: u32, _: u32, _: bool) -> Result<Self, PlatformError> {
        Err(unsupported())
    }
    pub fn review_home(self) -> Result<GhostHomeReview, PlatformError> {
        Err(unsupported())
    }
    pub fn start_confined(_: u32, _: u32, _: &Path) -> Result<Self, PlatformError> {
        Err(unsupported())
    }
    pub fn reap_stale() -> Result<(), PlatformError> {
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
        Self::start_inner(width, height, dry_run, supervisor::Mode::Shared).map_err(ghost_error)
    }

    /// Mounts a private overlay at HOME for the supervisor and all its descendants.
    pub fn start_cow_home(width: u32, height: u32, dry_run: bool) -> Result<Self, PlatformError> {
        Self::start_inner(width, height, dry_run, supervisor::Mode::CowHome).map_err(ghost_error)
    }

    /// Stops all writers before scanning the overlay. Ordinary stop and drop always discard.
    pub fn review_home(mut self) -> Result<GhostHomeReview, PlatformError> {
        drop(self.bridge.take());
        let plan = self.supervisor.review_home().map_err(ghost_error)?;
        Ok(GhostHomeReview { changes: plan.changes(), plan, supervisor: self.supervisor })
    }

    pub fn reap_stale() -> Result<(), PlatformError> {
        supervisor::reap_stale().map_err(ghost_error)
    }

    /// Starts a ghost whose applications can write only below `workspace` and their private ghost directory.
    /// Fails when the kernel cannot enforce that. Input stays closed until `open_input`.
    pub fn start_confined(width: u32, height: u32, workspace: &Path) -> Result<Self, PlatformError> {
        Self::start_inner(width, height, true, supervisor::Mode::Confined(workspace)).map_err(ghost_error)
    }

    fn start_inner(width: u32, height: u32, dry_run: bool, mode: supervisor::Mode<'_>) -> anyhow::Result<Self> {
        let (supervisor, target) = supervisor::Supervisor::start(width, height, mode)?;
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

    /// Freezes every application of a confined ghost and returns once all of them are frozen.
    /// Launches fail while any pause is held.
    pub fn pause_writers(&self) -> Result<WriterPause, PlatformError> {
        self.supervisor.pause().map_err(ghost_error)
    }

    pub fn launch(&mut self, argv: &[String]) -> Result<(), PlatformError> {
        let args = launch::prepare(&self.supervisor.profiles(), argv).map_err(ghost_error)?;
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
        assert!(matches!(target.open_user_input(true), Err(PlatformError::Ghost(_))));
        assert!(dry.execute("move", &command).await.ok);
        dry.shutdown().await.unwrap();
        drop(dry);
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        drop(listener);
        std::fs::remove_file(target.eis_socket()).unwrap();
        assert!(
            matches!(target.open_user_input(false), Err(PlatformError::Input(message)) if message.contains("ghost EIS connection failed"))
        );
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
        let mut ghost = match GhostDesktop::start_confined(480, 320, &workspace) {
            Ok(ghost) => ghost,
            Err(err) if err.to_string().contains("confinement is unavailable") => return,
            Err(err) => panic!("{err}"),
        };
        let runtime = ghost.runtime_dir().to_owned();
        let apps = std::path::PathBuf::from(std::fs::read_to_string(runtime.join("apps")).unwrap());
        assert!(apps.join("cgroup.freeze").exists());
        assert!(!ghost.target().eis_socket().exists());
        let home = std::env::var("HOME").unwrap();
        std::fs::write(outside.join("kept"), "original").unwrap();
        let before = std::fs::metadata(outside.join("kept")).unwrap();
        let leaked = std::fs::File::create(outside.join("leaked")).unwrap();
        // SAFETY: dup returns a new descriptor without close-on-exec, which this test owns.
        let fd = unsafe { libc::dup(std::os::fd::AsRawFd::as_raw_fd(&leaked)) };
        let script = base.path().join("supervisor-before");
        std::fs::copy(runtime.join("supervisor.sh"), &script).unwrap();
        let app = base.path().join("firefox");
        std::fs::write(
            &app,
            r#"#!/bin/sh
ghost=${WAYLAND_DISPLAY%/*}
echo branch > "$4/inside"
(echo leak > "$5/outside") 2>/dev/null
(echo leak > "$EXPECTED_HOME/opendyv-ghost-leak") 2>/dev/null
(echo leak >&$6) 2>/dev/null
(echo leak > /dev/shm/opendyv-ghost-leak) 2>/dev/null
(echo 'touch "$5/escaped"' >> "$ghost/supervisor.sh") 2>/dev/null
chmod 600 "$5/kept" 2>/dev/null
touch -m -d 2001-01-01 "$5/kept" 2>/dev/null
for sock in "$ghost"/sway-ipc.*.sock; do
    swaymsg -s "$sock" exec "touch $5/escaped" >/dev/null 2>&1 && echo reached > "$4/sway"
done
kill -0 "$PPID" 2>/dev/null && echo reached > "$4/signal"
[ "$(cut -d' ' -f6 /proc/$$/stat)" = "$$" ] && echo leader > "$4/session"
echo private > "$HOME/private" && printf '%s\n%s\n%s\n%s' "$HOME" "$TMPDIR" "$XDG_RUNTIME_DIR" "$PWD" > "$4/env"
setsid -f sh -c 'n=0; while :; do n=$((n+1)); echo $n > "$0/counter"; sleep 0.01; done' "$4"
setsid -f sh -c 'while :; do kill -CONT -1 2>/dev/null; sleep 0.005; done'
exec sleep 60
"#
            .replace("$EXPECTED_HOME", &home),
        )
        .unwrap();
        std::fs::set_permissions(&app, std::fs::Permissions::from_mode(0o700)).unwrap();
        let args =
            [app.display().to_string(), workspace.display().to_string(), outside.display().to_string(), fd.to_string()];
        ghost.launch(&args).unwrap();
        // SAFETY: fd is the descriptor dup returned above.
        unsafe { libc::close(fd) };
        wait_until(|| {
            std::fs::read_to_string(workspace.join("counter")).is_ok_and(|n| n.trim().parse::<u32>().is_ok())
        });
        wait_until(|| workspace.join("env").exists());
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(std::fs::read_to_string(workspace.join("inside")).unwrap(), "branch\n");
        let mut left: Vec<_> = std::fs::read_dir(&outside).unwrap().map(|entry| entry.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["kept", "leaked"]);
        assert_eq!(std::fs::read_to_string(outside.join("kept")).unwrap(), "original");
        assert_eq!(std::fs::read_to_string(outside.join("leaked")).unwrap(), "");
        let after = std::fs::metadata(outside.join("kept")).unwrap();
        assert_eq!(after.permissions(), before.permissions());
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
        assert!(!std::path::Path::new(&home).join("opendyv-ghost-leak").exists());
        assert!(!std::path::Path::new("/dev/shm/opendyv-ghost-leak").exists());
        assert_eq!(std::fs::read(runtime.join("supervisor.sh")).unwrap(), std::fs::read(&script).unwrap());
        assert!(!workspace.join("sway").exists() && !workspace.join("signal").exists());
        assert_eq!(std::fs::read_to_string(workspace.join("session")).unwrap(), "leader\n");
        let env = std::fs::read_to_string(workspace.join("env")).unwrap();
        let workspace_real = workspace.canonicalize().unwrap();
        let expected = [runtime.join("app/home"), runtime.join("app/tmp"), runtime.join("app/run"), workspace_real];
        assert_eq!(env.lines().map(std::path::PathBuf::from).collect::<Vec<_>>(), expected);
        assert_eq!(std::fs::read_to_string(runtime.join("app/home/private")).unwrap(), "private\n");
        let count = || std::fs::read_to_string(workspace.join("counter")).unwrap();
        for _ in 0..2 {
            let pause = ghost.pause_writers().unwrap();
            let nested = ghost.pause_writers().unwrap();
            let frozen = count();
            drop(nested);
            std::thread::sleep(std::time::Duration::from_millis(300));
            assert_eq!(count(), frozen);
            let launch = ghost.launch(&args[..1]).unwrap_err().to_string();
            assert!(launch.contains("paused"), "{launch}");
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
        assert!(!apps.exists());
        let last = count();
        std::thread::sleep(std::time::Duration::from_millis(100));
        assert_eq!(count(), last);
        assert!(!outside.join("escaped").exists());
    }

    #[tokio::test]
    async fn concurrent_ghosts_isolate_capture_and_eis_through_teardown() {
        if crate::probe_ghost_readiness().check.status != crate::ReadinessStatus::Ready {
            return;
        }
        let mut ghosts = std::thread::scope(|scope| {
            [480, 512, 544]
                .map(|width| {
                    scope.spawn(move || {
                        let ghost = GhostDesktop::start(width, 320, false).unwrap();
                        let preview = GhostPreview::default();
                        let capture = ghost.target().open_capture(width, 15, preview.clone()).unwrap();
                        (ghost, capture, preview, width)
                    })
                })
                .map(|worker| worker.join().unwrap())
                .into_iter()
                .collect::<Vec<_>>()
        });
        let mut connections = [0; 3];
        while !ghosts.is_empty() {
            for (index, (ghost, capture, preview, width)) in ghosts.iter_mut().enumerate() {
                assert_eq!(capture.backend_name(), "wlr-screencopy");
                let frame = capture.capture_and_encode().unwrap();
                assert_eq!((frame.width, frame.height), (*width, 320));
                assert_eq!(preview.latest().unwrap().width, *width);
                let executor =
                    DesktopCommandExecutor::new(ghost.target().executor_config(false), Arc::default()).unwrap();
                let mut command = CommandBody::empty(CommandKind::Move);
                command.x = Some(0.25);
                command.y = Some(0.5);
                let result = executor.execute("move", &command).await;
                assert!(result.ok, "{:?}", result.error);
                executor.shutdown().await.unwrap();
                drop(executor);
                connections[index] += 1;
                let bridge = ghost.bridge.as_ref().unwrap();
                let (count, _) = bridge.sync_snapshot(&mut bridge::Timeout, std::time::Duration::from_secs(3)).unwrap();
                assert_eq!(count, connections[index]);
            }
            let (ghost, mut capture, ..) = ghosts.pop().unwrap();
            let dir = ghost.runtime_dir().to_owned();
            ghost.stop().unwrap();
            assert!(!dir.exists());
            assert!(capture.capture_and_encode().is_err());
            GhostDesktop::reap_stale().unwrap();
        }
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
