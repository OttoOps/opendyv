use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};

use super::{GhostTarget, WriterPause, home};

pub(super) enum Mode<'a> {
    Shared,
    CowHome,
    Confined(&'a Path),
}

const TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP: Duration = Duration::from_millis(50);

#[derive(Serialize, Deserialize)]
struct Identity {
    pid: u32,
    start: u64,
    scope: Option<String>,
}

fn stat(pid: u32) -> io::Result<(u8, u32, u64)> {
    let stat = fs::read(format!("/proc/{pid}/stat"))?;
    // The comm field can contain spaces, closing parentheses and non-UTF8 bytes.
    let tail = stat.rsplit(|byte| *byte == b')').next().unwrap_or_default();
    let mut fields = str::from_utf8(tail).map_err(io::Error::other)?.split_ascii_whitespace();
    let state = fields.next().and_then(|field| field.bytes().next()).unwrap_or_default();
    let parent = fields.next().unwrap_or_default().parse().map_err(io::Error::other)?;
    let start = fields.nth(17).unwrap_or_default().parse().map_err(io::Error::other)?;
    Ok((state, parent, start))
}

fn process(pid: u32) -> io::Result<(u32, u64, bool)> {
    let (state, parent, start) = stat(pid)?;
    Ok((parent, start, state == b'Z'))
}

/// Pins a live process whose parent and start time pass `matches`, so later signals cannot reach a reused PID.
fn pin(pid: u32, matches: impl FnOnce(u32, u64) -> bool) -> Result<Option<(OwnedFd, u8, u64)>> {
    let raw = unsafe { libc::syscall(libc::SYS_pidfd_open, pid, 0) } as i32;
    if raw < 0 {
        let err = io::Error::last_os_error();
        if err.raw_os_error() == Some(libc::ESRCH) {
            return Ok(None);
        }
        return Err(err.into());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw) };
    let (state, parent, start) = match stat(pid) {
        Ok(value) => value,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    Ok((state != b'Z' && state != b'X' && matches(parent, start)).then_some((fd, state, start)))
}

fn send(fd: &OwnedFd, sig: i32) -> Result<()> {
    if unsafe {
        libc::syscall(libc::SYS_pidfd_send_signal, fd.as_raw_fd(), sig, std::ptr::null::<libc::siginfo_t>(), 0)
    } < 0
    {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::ESRCH) {
            return Err(err.into());
        }
    }
    Ok(())
}

fn signal(pid: u32, matches: impl FnOnce(u32, u64) -> bool, sig: i32) -> Result<bool> {
    let Some((fd, _, _)) = pin(pid, matches)? else {
        return Ok(false);
    };
    send(&fd, sig)?;
    Ok(true)
}

fn systemctl(args: &[&str]) -> bool {
    let mut command = Command::new("systemctl");
    succeeds(command.arg("--user").args(args))
}

pub(super) fn succeeds(command: &mut Command) -> bool {
    scrub(command);
    let Ok(mut child) = command.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn() else {
        return false;
    };
    let until = Instant::now() + Duration::from_secs(2);
    while Instant::now() < until {
        if let Ok(Some(status)) = child.try_wait() {
            return status.success();
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    let _ = child.kill();
    let _ = child.wait();
    false
}

fn supervisor_command(dir: &Path, cmdline: &[u8]) -> bool {
    let args: Vec<_> = cmdline.split(|byte| *byte == 0).collect();
    let run = dir.join("run");
    let (script, runtime, expected) = match args.as_slice() {
        [_, script, runtime, b""] | [_, script, runtime, b"confined", b""] => (script, runtime, dir),
        [.., b"--", b"/bin/sh", script, runtime, b"cow", b""] => (script, runtime, run.as_path()),
        _ => return false,
    };
    *script == expected.join("supervisor.sh").as_os_str().as_bytes() && *runtime == expected.as_os_str().as_bytes()
}

impl Identity {
    fn terminate(&self, dir: &Path) -> Result<()> {
        if let Some(scope) = &self.scope {
            ensure!(scope == &scope_name(dir), "unexpected ghost scope");
            if systemctl(&["kill", "--signal=KILL", scope]) {
                let _ = systemctl(&["stop", scope]);
                return Ok(());
            }
        }
        let pid = self.pid;
        let Some((supervisor, _, _)) = pin(pid, |_, start| start == self.start)? else {
            return Ok(());
        };
        let cmdline = match fs::read(format!("/proc/{pid}/cmdline")) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) => return Err(err.into()),
        };
        if !supervisor_command(dir, &cmdline) {
            return Ok(());
        }
        send(&supervisor, libc::SIGSTOP)?;
        let until = Instant::now() + TIMEOUT;
        loop {
            let Some((_, state, _)) = pin(pid, |_, start| start == self.start)? else {
                return Ok(());
            };
            if state != b'T' {
                ensure!(Instant::now() < until, "ghost supervisor did not stop");
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            let children = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children"))?;
            let mut live = false;
            for child in children.split_whitespace() {
                live |= signal(child.parse()?, |parent, _| parent == pid, libc::SIGKILL)?;
            }
            if !live {
                break;
            }
            ensure!(Instant::now() < until, "ghost descendants did not exit");
            std::thread::sleep(Duration::from_millis(5));
        }
        send(&supervisor, libc::SIGKILL)
    }
}

fn scope_name(dir: &Path) -> String {
    format!("opendyv-{}.scope", dir.file_name().unwrap().to_string_lossy())
}

fn apps_name(dir: &Path) -> String {
    format!("opendyv-{}", dir.file_name().unwrap().to_string_lossy())
}

pub(super) fn runtime_path() -> Result<PathBuf> {
    let parent = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir() && p.as_os_str().len() <= 36)
        .unwrap_or_else(std::env::temp_dir);
    let uid = unsafe { libc::geteuid() };
    Ok(parent.canonicalize()?.join(format!("opendyv-{uid}")))
}

fn runtime_root(root: PathBuf) -> Result<PathBuf> {
    let uid = unsafe { libc::geteuid() };
    if let Err(err) = fs::DirBuilder::new().mode(0o700).create(&root)
        && err.kind() != io::ErrorKind::AlreadyExists
    {
        return Err(err.into());
    }
    let meta = root.symlink_metadata()?;
    ensure!(meta.is_dir() && meta.uid() == uid && meta.mode() & 0o777 == 0o700, "insecure ghost runtime root");
    Ok(root.canonicalize()?)
}

fn lock_root(root: &Path) -> Result<File> {
    let guard = File::open(root)?;
    guard.lock()?;
    Ok(guard)
}

fn abandoned(root: &Path) -> Result<Vec<(PathBuf, File)>> {
    let _guard = lock_root(root)?;
    let mut stale = Vec::new();
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() || !entry.file_name().as_encoded_bytes().starts_with(b"ghost-") {
            continue;
        }
        let path = entry.path();
        let lock = File::open(&path)?;
        match lock.try_lock() {
            Ok(()) => stale.push((path, lock)),
            Err(fs::TryLockError::WouldBlock) => continue,
            Err(err) => return Err(err.into()),
        }
    }
    Ok(stale)
}

fn reap(root: &Path) -> Result<()> {
    for (path, _lock) in abandoned(root)? {
        match fs::read(path.join("apps")) {
            Ok(apps) => {
                let apps = PathBuf::from(std::ffi::OsString::from_vec(apps));
                ensure!(super::cgroup::owned(&apps, &apps_name(&path)), "unexpected ghost application cgroup");
                super::cgroup::kill(&apps)?;
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        match fs::read(path.join("owner.json")) {
            Ok(data) => serde_json::from_slice::<Identity>(&data)?.terminate(&path)?,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        let _guard = lock_root(root)?;
        home::remove_runtime(&path)?;
    }
    Ok(())
}

pub(super) fn reap_stale() -> Result<()> {
    reap(&runtime_root(runtime_path()?)?)
}

fn reserve(root: &Path) -> Result<(PathBuf, File)> {
    reap(root)?;
    let _guard = lock_root(root)?;
    let dir = tempfile::Builder::new()
        .prefix("ghost-")
        .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o700))
        .tempdir_in(root)?;
    let lock = File::open(dir.path())?;
    lock.lock()?;
    Ok((dir.keep(), lock))
}

fn scrub(command: &mut Command) {
    for (key, _) in std::env::vars_os() {
        if key.as_encoded_bytes().ends_with(b"_PROPERTIES") {
            command.env_remove(key);
        }
    }
    for key in [
        "DISPLAY",
        "WAYLAND_DISPLAY",
        "WAYLAND_SOCKET",
        "LIBEI_SOCKET",
        "SWAYSOCK",
        "I3SOCK",
        "DESKTOP_STARTUP_ID",
        "XDG_ACTIVATION_TOKEN",
        "OPENDYV_ACCESS_TOKEN",
        "OPENDYV_ACCOUNT_ID",
        "MYDIVE_ACCESS_TOKEN",
        "MYDIVE_ACCOUNT_ID",
        "AT_SPI_BUS_ADDRESS",
        "AT_SPI_DISPLAY",
        "VSCODE_IPC_HOOK_CLI",
        "VSCODE_IPC_HOOK",
        "VSCODE_PORTABLE",
        "CHROME_USER_DATA_DIR",
        "CHROME_CONFIG_HOME",
        "MOZ_PROFILE",
        "MOZ_DBUS_REMOTE",
        "MOZ_ENABLE_WAYLAND",
        "VSCODE_GIT_IPC_HANDLE",
        "VSCODE_CWD",
        "VSCODE_NLS_CONFIG",
        "CHROMIUM_FLAGS",
        "CHROME_FLAGS",
        "ELECTRON_OZONE_PLATFORM_HINT",
        "DBUS_SESSION_BUS_PID",
        "XAUTHORITY",
        "YDOTOOL_SOCKET",
        "DBUS_STARTER_ADDRESS",
        "DBUS_STARTER_BUS_TYPE",
        "GDK_BACKEND",
        "QT_QPA_PLATFORM",
        "BASH_ENV",
        "ENV",
    ] {
        command.env_remove(key);
    }
}

struct Confined {
    workspace: PathBuf,
    apps: Arc<super::cgroup::Apps>,
    confinement: Option<super::confine::Confinement>,
    launched: Vec<Child>,
}

pub(super) struct Supervisor {
    dir: PathBuf,
    _lock: File,
    overlay: Option<home::Overlay>,
    confined: Option<Confined>,
    child: Option<Child>,
    identity: Option<Identity>,
    channel: Option<BufReader<UnixStream>>,
    stopped: bool,
}

impl Supervisor {
    pub(super) fn reserve(root: PathBuf, overlay: Option<home::Overlay>) -> Result<Self> {
        let root = runtime_root(root)?;
        let (dir, lock) = reserve(&root)?;
        let this = Self {
            dir,
            _lock: lock,
            overlay,
            confined: None,
            child: None,
            identity: None,
            channel: None,
            stopped: false,
        };
        if this.overlay.is_some() {
            home::prepare(&this.dir)?;
        }
        Ok(this)
    }

    pub fn start(width: u32, height: u32, mode: Mode<'_>) -> Result<(Self, GhostTarget)> {
        ensure!(
            (16..=8192).contains(&width) && (16..=8192).contains(&height) && width * height <= 16_777_216,
            "invalid ghost dimensions"
        );
        let (check, systemd_run) = crate::linux_probe::ghost_tools();
        ensure!(check.status == crate::ReadinessStatus::Ready, "{}", check.summary);
        let root = runtime_path()?;
        let overlay = match mode {
            Mode::CowHome => Some(home::Overlay::new(&root)?),
            Mode::Confined(_) => {
                super::confine::check()?;
                None
            }
            Mode::Shared => None,
        };
        let mut this = Self::reserve(root, overlay)?;
        let runtime = this.runtime();
        let dir = &runtime;
        ensure!(
            dir.to_str().is_some_and(|s| s.bytes().all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(&b)))
                && dir.as_os_str().len() < 72,
            "unsupported ghost runtime path"
        );
        for sub in ["config", "data", "cache", "state"] {
            fs::create_dir(dir.join(sub))?;
        }
        if let Mode::Confined(workspace) = mode {
            let workspace = workspace.canonicalize().context("cannot resolve the ghost workspace")?;
            ensure!(workspace.is_dir(), "ghost workspace is not a directory");
            ensure!(
                !dir.starts_with(&workspace) && !workspace.starts_with(dir),
                "ghost workspace overlaps the ghost runtime directory"
            );
            for sub in ["", "home", "tmp", "run", "config", "data", "cache", "state"] {
                fs::DirBuilder::new().mode(0o700).create(dir.join("app").join(sub))?;
            }
            let bus = dir.join("bus");
            fs::write(dir.join("dbus.conf"), include_str!("dbus.conf").replace("BUS_PATH", &bus.to_string_lossy()))?;
            let apps = super::cgroup::Apps::create(&apps_name(dir), |path| {
                fs::write(dir.join("apps.tmp"), path.as_os_str().as_bytes())?;
                Ok(fs::rename(dir.join("apps.tmp"), dir.join("apps"))?)
            })?;
            this.confined = Some(Confined { workspace, apps, confinement: None, launched: Vec::new() });
        }
        fs::write(
            dir.join("sway.conf"),
            format!(
                "output HEADLESS-1 mode {width}x{height} position 0 0 scale 1\nxwayland disable\ndefault_border none\ndefault_floating_border none\nfocus_follows_mouse no\n"
            ),
        )?;
        fs::write(dir.join("supervisor.sh"), include_str!("supervisor.sh"))?;
        let scope = (systemd_run && systemctl(&["show", "--property=Version"])).then(|| scope_name(&this.dir));
        this.spawn(scope)?;
        let target = this.wait_for_display(width, height)?;
        if let Some(confined) = &mut this.confined {
            let app = this.dir.join("app");
            let bus = this.dir.join("bus");
            confined.confinement = Some(super::confine::Confinement::new(
                &[&app, &confined.workspace],
                &[&target.wayland, &bus],
                &confined.apps.path().join("cgroup.procs"),
            )?);
        }
        Ok((this, target))
    }

    fn runtime(&self) -> PathBuf {
        if self.overlay.is_some() { self.dir.join("run") } else { self.dir.clone() }
    }

    /// Where launches keep private browser and editor profiles.
    pub fn profiles(&self) -> PathBuf {
        if self.confined.is_some() { self.dir.join("app") } else { self.runtime() }
    }

    fn handshake(&mut self, scope: Option<&str>) -> Result<(u32, BufReader<UnixStream>)> {
        let payload =
            if let Some(overlay) = &self.overlay { overlay.command(&self.dir) } else { Command::new("/bin/sh") };
        let mut command = if let Some(unit) = scope {
            let mut cmd = Command::new("systemd-run");
            cmd.args(["--user", "--scope", "--quiet", "--collect", "--unit", unit])
                .arg(payload.get_program())
                .args(payload.get_args());
            cmd
        } else {
            payload
        };
        scrub(&mut command);
        let (control, remote) = UnixStream::pair()?;
        control.set_read_timeout(Some(TIMEOUT))?;
        control.set_write_timeout(Some(TIMEOUT))?;
        let runtime = self.runtime();
        command.arg(runtime.join("supervisor.sh")).arg(&runtime);
        if self.confined.is_some() {
            command.arg("confined");
        } else if self.overlay.is_some() {
            command.arg("cow").env("TMPDIR", runtime);
        }
        command
            .stdin(OwnedFd::from(remote.try_clone()?))
            .stdout(OwnedFd::from(remote))
            .stderr(Stdio::null())
            .process_group(0);
        // Only the dedicated child adopts orphaned descendants. Never change the GUI's reaping policy.
        unsafe {
            command.pre_exec(|| {
                if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) < 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let child = command.spawn()?;
        drop(command);
        let pid = child.id();
        self.child = Some(child);
        let mut channel = BufReader::new(control);
        let mut response = String::new();
        channel.read_line(&mut response)?;
        if self.overlay.is_some() {
            ensure!(response.trim() == "cow", "failed to start copy-on-write ghost home with bwrap --overlay");
        } else {
            ensure!(response.trim() == pid.to_string(), "failed to start ghost supervisor");
        }
        Ok((pid, channel))
    }

    fn spawn(&mut self, mut scope: Option<String>) -> Result<()> {
        let (pid, mut channel) = match self.handshake(scope.as_deref()) {
            Err(_) if scope.is_some() => {
                if let Some(mut child) = self.child.take() {
                    let _ = child.kill();
                    child.wait()?;
                }
                scope = None;
                self.handshake(None)?
            }
            result => result?,
        };
        let identity = Identity { pid, start: process(pid)?.1, scope };
        fs::write(self.dir.join("owner.tmp"), serde_json::to_vec(&identity)?)?;
        fs::rename(self.dir.join("owner.tmp"), self.dir.join("owner.json"))?;
        self.identity = Some(identity);
        channel.get_mut().write_all(b"start\n")?;
        self.channel = Some(channel);
        Ok(())
    }

    fn wait_for_display(&mut self, width: u32, height: u32) -> Result<GhostTarget> {
        let runtime = self.runtime();
        let until = Instant::now() + TIMEOUT;
        loop {
            ensure!(self.child.as_mut().unwrap().try_wait()?.is_none(), "ghost supervisor exited");
            if runtime.join("bus").symlink_metadata().is_ok_and(|meta| meta.file_type().is_socket()) {
                for entry in fs::read_dir(&runtime)? {
                    let entry = entry?;
                    if entry.file_name().to_string_lossy().starts_with("wayland-") && entry.file_type()?.is_socket() {
                        let wayland = entry.path();
                        if let Ok(discovery) = crate::display::ghost_displays(&wayland) {
                            let display = discovery.primary_display()?;
                            if (display.width, display.height) == (width, height) {
                                let target = GhostTarget { display, wayland, eis: runtime.join("eis") };
                                if target.sway_ipc_socket().is_some() {
                                    return Ok(target);
                                }
                            }
                        }
                    }
                }
            }
            ensure!(
                Instant::now() < until,
                "timed out starting private dbus-daemon and sway HEADLESS-1 at {width}x{height}"
            );
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn request(&mut self, request: &str) -> Result<String> {
        let mut channel = self.channel.take().context("ghost supervisor unavailable")?;
        channel.get_mut().write_all(request.as_bytes())?;
        let mut response = String::new();
        channel.read_line(&mut response)?;
        self.channel = Some(channel);
        Ok(response.trim().to_owned())
    }

    pub fn launch(&mut self, wayland: &Path, args: &[String]) -> Result<()> {
        if self.confined.is_some() {
            return self.launch_confined(wayland, args);
        }
        let mut request = format!("{}\n{}\n", wayland.display(), args.len());
        for arg in args {
            request.push_str(arg);
            request.push('\n');
        }
        let response = self.request(&request)?;
        ensure!(
            response != "delay-failed",
            "cannot check ghost application startup, ensure sleep supports fractional seconds on PATH"
        );
        if let Some(code) = response.strip_prefix("failed ") {
            bail!("ghost application failed at startup with exit status {code}");
        }
        response.parse::<u32>().context("ghost session ended before launch")?;
        Ok(())
    }

    fn launch_confined(&mut self, wayland: &Path, args: &[String]) -> Result<()> {
        ensure!(!self.stopped, "ghost desktop stopped");
        let confined = self.confined.as_ref().context("ghost desktop is not confined")?;
        ensure!(!confined.apps.paused(), "cannot launch a ghost application while its writers are paused");
        ensure!(self.request("\n")? == "alive", "ghost session ended before launch");
        let confined = self.confined.as_mut().context("ghost desktop is not confined")?;
        let confinement = confined.confinement.as_ref().context("ghost confinement is not ready")?;
        let (program, args) = args.split_first().context("empty ghost launch command")?;
        let (dir, app) = (&self.dir, self.dir.join("app"));
        let mut command = Command::new(program);
        scrub(&mut command);
        command
            .args(args)
            .env("XDG_RUNTIME_DIR", app.join("run"))
            .env("HOME", app.join("home"))
            .env("TMPDIR", app.join("tmp"))
            .env("XDG_CONFIG_HOME", app.join("config"))
            .env("XDG_DATA_HOME", app.join("data"))
            .env("XDG_CACHE_HOME", app.join("cache"))
            .env("XDG_STATE_HOME", app.join("state"))
            .env("XDG_SESSION_TYPE", "wayland")
            .env("XDG_CURRENT_DESKTOP", "sway")
            .env("WAYLAND_DISPLAY", wayland)
            .env("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", dir.join("bus").display()))
            .current_dir(&confined.workspace)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // SAFETY: the hook only makes async-signal-safe syscalls, and the confinement outlives the spawn.
        unsafe {
            command.pre_exec(confinement.hook());
        }
        let mut child = command.spawn().context("cannot start the confined ghost application")?;
        std::thread::sleep(STARTUP);
        let status = child.try_wait()?;
        confined.launched.push(child);
        if let Some(status) = status.filter(|status| !status.success()) {
            let code = status.code().map_or_else(|| status.to_string(), |code| code.to_string());
            bail!("ghost application failed at startup with exit status {code}");
        }
        Ok(())
    }

    pub fn pause(&self) -> Result<WriterPause> {
        ensure!(!self.stopped, "ghost desktop stopped");
        let confined = self.confined.as_ref().context("only a confined ghost can pause its writers")?;
        confined.apps.freeze()
    }

    pub fn review_home(&mut self) -> Result<home::Plan> {
        self.quiesce()?;
        self.overlay.as_ref().context("ghost has no copy-on-write home")?.review(&self.dir)
    }

    fn quiesce(&mut self) -> Result<()> {
        if let Some(confined) = &mut self.confined {
            super::cgroup::kill(confined.apps.path())?;
            for child in &mut confined.launched {
                child.wait()?;
            }
            confined.launched.clear();
        }
        if let Some(identity) = &self.identity {
            identity.terminate(&self.dir)?;
        }
        if let Some(child) = &mut self.child {
            let _ = child.kill();
            child.wait()?;
        }
        self.child = None;
        self.identity = None;
        self.channel = None;
        Ok(())
    }

    pub fn stop(&mut self) -> Result<()> {
        if self.stopped {
            return Ok(());
        }
        self.quiesce()?;
        let _guard = lock_root(self.dir.parent().unwrap())?;
        home::remove_runtime(&self.dir)?;
        self.stopped = true;
        Ok(())
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        if let Err(err) = self.stop() {
            tracing::warn!("ghost cleanup failed: {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{GhostDesktop, ReadinessStatus};
    use std::os::unix::fs::PermissionsExt;

    const OWNER: &str = "ghost::supervisor::tests::owner";
    const FIXTURE: &str = "OPENDYV_GHOST_TEST_DIR";
    const STRIPPED: &[&str] = &[
        "DISPLAY",
        "WAYLAND_SOCKET",
        "LIBEI_SOCKET",
        "DESKTOP_STARTUP_ID",
        "XDG_ACTIVATION_TOKEN",
        "OPENDYV_ACCESS_TOKEN",
        "OPENDYV_ACCOUNT_ID",
        "MYDIVE_ACCESS_TOKEN",
        "MYDIVE_ACCOUNT_ID",
        "AT_SPI_BUS_ADDRESS",
        "AT_SPI_DISPLAY",
        "VSCODE_IPC_HOOK_CLI",
        "SWAYSOCK",
        "IDEA_PROPERTIES",
        "GOLAND_PROPERTIES",
    ];

    fn wait_until(mut check: impl FnMut() -> bool) {
        let deadline = Instant::now() + TIMEOUT * 3;
        while !check() {
            assert!(Instant::now() < deadline, "ghost test timed out");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn owner() {
        let Some(fixture) = std::env::var_os(FIXTURE).map(PathBuf::from) else {
            return;
        };
        let mut ghost = GhostDesktop::start(480, 320, true).unwrap();
        assert!(!ghost.target().eis_socket().exists());
        let identity: Identity =
            serde_json::from_slice(&fs::read(ghost.runtime_dir().join("owner.json")).unwrap()).unwrap();
        if fixture.join("systemd-run").exists() {
            assert!(fixture.join("rejected").exists());
            assert!(identity.scope.is_none());
            let sleep = fixture.join("sleep");
            let app = fixture.join("opendyv-lab");
            fs::write(&sleep, "#!/bin/sh\nexit 1\n").unwrap();
            fs::write(&app, "#!/bin/sh\necho $$ > \"$OPENDYV_GHOST_TEST_DIR/started\"\nexec /bin/sleep 30\n").unwrap();
            for path in [&sleep, &app] {
                fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
            }
            let err = ghost.launch(&[app.display().to_string()]).unwrap_err();
            assert!(err.to_string().contains("sleep"), "{err}");
            fs::remove_file(sleep).unwrap();
            wait_until(|| fs::read_to_string(fixture.join("started")).is_ok_and(|s| !s.is_empty()));
        }
        if let Some(scope) = identity.scope {
            assert!(fs::read_to_string(format!("/proc/{}/cgroup", identity.pid)).unwrap().contains(&scope));
        }
        let app = fixture.join("firefox");
        fs::write(
            &app,
            r#"#!/bin/sh
set -eu
test "$1" = --no-remote
test "$2" = --profile
test -d "$3"
test "${3%/*}" = "$XDG_RUNTIME_DIR"
test "$4" = 'a b; $(false)'
test "$HOME" = "$EXPECTED_HOME"
test "$XDG_SESSION_TYPE" = wayland
test "$XDG_CURRENT_DESKTOP" = sway
test -S "$WAYLAND_DISPLAY"
test "${WAYLAND_DISPLAY%/*}" = "$XDG_RUNTIME_DIR"
test "$DBUS_SESSION_BUS_ADDRESS" = "unix:path=$XDG_RUNTIME_DIR/bus"
test -S "$XDG_RUNTIME_DIR/bus"
test -z "${OPENDYV_ACCESS_TOKEN+x}${OPENDYV_ACCOUNT_ID+x}${DISPLAY+x}${WAYLAND_SOCKET+x}${LIBEI_SOCKET+x}"
test -z "${MYDIVE_ACCESS_TOKEN+x}${MYDIVE_ACCOUNT_ID+x}${AT_SPI_BUS_ADDRESS+x}${AT_SPI_DISPLAY+x}"
test -z "${IDEA_PROPERTIES+x}${GOLAND_PROPERTIES+x}"
test -z "${DESKTOP_STARTUP_ID+x}${XDG_ACTIVATION_TOKEN+x}${VSCODE_IPC_HOOK_CLI+x}${SWAYSOCK+x}"
setsid -f sh -c 'echo "$$" > "$OPENDYV_GHOST_TEST_DIR/detached"; exec sleep 60'
"#,
        )
        .unwrap();
        fs::set_permissions(&app, fs::Permissions::from_mode(0o700)).unwrap();
        ghost.launch(&[app.display().to_string(), "a b; $(false)".into()]).unwrap();
        for key in STRIPPED {
            assert_eq!(std::env::var(key).unwrap(), "sentinel");
        }
        assert_eq!(std::env::var("WAYLAND_DISPLAY").unwrap(), "outer-wayland");
        assert_eq!(std::env::var("DBUS_SESSION_BUS_ADDRESS").unwrap(), "unix:path=outer-bus");
        wait_until(|| fs::read_to_string(fixture.join("detached")).is_ok_and(|text| !text.is_empty()));
        fs::write(fixture.join("runtime"), ghost.runtime_dir().as_os_str().as_encoded_bytes()).unwrap();
        if fixture.join("crash").exists() {
            std::thread::sleep(Duration::from_secs(30));
        }
        drop(ghost);
    }

    #[test]
    fn supervisor_commands_belong_only_to_their_own_ghost() {
        let shared = b"/bin/sh\0/a/supervisor.sh\0/a\0";
        let confined = b"/bin/sh\0/a/supervisor.sh\0/a\0confined\0";
        let cow = b"bwrap\0--unshare-pid\0--\0/bin/sh\0/a/run/supervisor.sh\0/a/run\0cow\0";
        for command in [shared.as_slice(), confined, cow] {
            assert!(supervisor_command(Path::new("/a"), command));
            assert!(!supervisor_command(Path::new("/b"), command));
        }
    }

    #[test]
    fn concurrent_reservations_and_reapers_skip_live_and_claimed_directories() {
        let root = tempfile::tempdir().unwrap();
        let root = root.path();
        let (live, _live) = reserve(root).unwrap();
        let stale = root.join("ghost-stale");
        fs::create_dir(&stale).unwrap();
        let claimed = abandoned(root).unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!(claimed[0].0, stale);
        let barrier = std::sync::Barrier::new(4);
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    let (dir, _lock) = reserve(root).unwrap();
                    barrier.wait();
                    reap(root).unwrap();
                    assert!(dir.exists() && live.exists() && stale.exists());
                });
            }
        });
        drop(claimed);
        reap(root).unwrap();
        assert_eq!(fs::read_dir(root).unwrap().count(), 1);
        assert!(live.exists());
    }

    fn ghost_processes(dir: &Path) -> Vec<u32> {
        let owner: Identity = serde_json::from_slice(&fs::read(dir.join("owner.json")).unwrap()).unwrap();
        let pid = owner.pid;
        let children = fs::read_to_string(format!("/proc/{pid}/task/{pid}/children")).unwrap();
        let mut pids = vec![pid];
        pids.extend(children.split_whitespace().map(|s| s.parse::<u32>().unwrap()));
        assert!(pids.len() >= 3, "missing ghost bus or compositor");
        pids
    }

    fn alive(pid: u32) -> bool {
        process(pid).is_ok_and(|(_, _, zombie)| !zombie)
    }

    #[test]
    fn launch_isolation_drop_and_recovery_after_sigkill() {
        if crate::probe_ghost_readiness().check.status != ReadinessStatus::Ready
            || crate::ydotool::find_executable_on_path("setsid").is_none()
        {
            return;
        }
        for (crash, reject_scope) in [(false, false), (true, false), (false, true)] {
            let fixture = tempfile::tempdir().unwrap();
            let dir = fixture.path();
            if crash {
                File::create(dir.join("crash")).unwrap();
            }
            let mut command = Command::new(std::env::current_exe().unwrap());
            if reject_scope {
                for (name, script) in
                    [("systemctl", "exit 0"), ("systemd-run", r#": > "$OPENDYV_GHOST_TEST_DIR/rejected"; exit 1"#)]
                {
                    let file = dir.join(name);
                    fs::write(&file, format!("#!/bin/sh\n{script}\n")).unwrap();
                    fs::set_permissions(file, fs::Permissions::from_mode(0o700)).unwrap();
                }
                let path = std::env::var_os("PATH").unwrap();
                let paths = std::iter::once(dir.to_owned()).chain(std::env::split_paths(&path));
                command.env("PATH", std::env::join_paths(paths).unwrap());
            }
            let mut child = command
                .args(["--exact", OWNER, "--nocapture"])
                .env(FIXTURE, dir)
                .env("EXPECTED_HOME", std::env::var_os("HOME").unwrap())
                .env("WAYLAND_DISPLAY", "outer-wayland")
                .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=outer-bus")
                .envs(STRIPPED.iter().map(|name| (*name, "sentinel")))
                .spawn()
                .unwrap();
            wait_until(|| {
                fs::read_to_string(dir.join("runtime")).is_ok_and(|text| !text.is_empty())
                    || child.try_wait().unwrap().is_some()
            });
            let old = PathBuf::from(fs::read_to_string(dir.join("runtime")).unwrap());
            let detached = fs::read_to_string(dir.join("detached")).unwrap().trim().parse().unwrap();
            if crash {
                let siblings = [480, 512].map(|width| GhostDesktop::start(width, 320, false).unwrap());
                let survivors = siblings.each_ref().map(|ghost| ghost_processes(ghost.runtime_dir()));
                let abandoned = ghost_processes(&old);
                assert!(alive(detached));
                child.kill().unwrap();
                child.wait().unwrap();
                std::thread::scope(|scope| {
                    scope.spawn(|| GhostDesktop::reap_stale().unwrap());
                    let next = GhostDesktop::start(480, 320, true).unwrap();
                    assert_ne!(old, next.runtime_dir());
                    next.stop().unwrap();
                });
                wait_until(|| !old.exists() && !abandoned.iter().copied().any(alive));
                for (ghost, pids) in siblings.into_iter().zip(survivors) {
                    let runtime = ghost.runtime_dir().to_owned();
                    assert!(pids.iter().copied().all(alive));
                    assert!(ghost.target().eis_socket().exists());
                    let mut capture = ghost.target().open_capture(640, 15, Default::default()).unwrap();
                    assert_eq!(capture.capture_and_encode().unwrap().width, ghost.target().display().width);
                    ghost.stop().unwrap();
                    assert!(!runtime.exists());
                    wait_until(|| !pids.iter().copied().any(alive));
                }
            } else {
                assert!(child.wait().unwrap().success());
            }
            assert!(!old.exists());
            wait_until(|| !process(detached).is_ok_and(|(_, _, zombie)| !zombie));
            if reject_scope {
                let started = fs::read_to_string(dir.join("started")).unwrap().trim().parse().unwrap();
                wait_until(|| !process(started).is_ok_and(|(_, _, zombie)| !zombie));
            }
        }
    }

    #[test]
    fn cleanup_kills_the_application_cgroup_of_a_ghost_that_crashed_before_its_owner_file() {
        let root = tempfile::tempdir().unwrap();
        let stale = root.path().join("ghost-crashed");
        fs::create_dir(&stale).unwrap();
        let record = |path: &Path| Ok(fs::write(stale.join("apps"), path.as_os_str().as_bytes())?);
        let apps = match super::super::cgroup::Apps::create(&apps_name(&stale), record) {
            Ok(apps) => apps,
            Err(err) if err.to_string().contains("confinement is unavailable") => return,
            Err(err) => panic!("{err:#}"),
        };
        let mut app = Command::new("sleep").arg("30").spawn().unwrap();
        fs::write(apps.path().join("cgroup.procs"), app.id().to_string()).unwrap();
        let other = tempfile::tempdir().unwrap();
        let forged = other.path().join("ghost-forged");
        fs::create_dir(&forged).unwrap();
        fs::write(forged.join("apps"), apps.path().as_os_str().as_bytes()).unwrap();
        let err = reserve(other.path()).err().unwrap();
        assert!(err.to_string().contains("unexpected ghost application cgroup"), "{err}");
        assert!(app.try_wait().unwrap().is_none());
        let (_dir, _guard) = reserve(root.path()).unwrap();
        assert!(!app.wait().unwrap().success());
        assert!(!apps.path().exists() && !stale.exists());
    }

    #[test]
    fn cleanup_skips_locked_ghost_and_reused_pid() {
        let root = tempfile::tempdir().unwrap();
        let (live, _guard) = reserve(root.path()).unwrap();
        let stale = root.path().join("ghost-stale");
        fs::create_dir(&stale).unwrap();
        let mut unrelated = Command::new("sleep").arg("10").spawn().unwrap();
        let fake = Identity { pid: unrelated.id(), start: 0, scope: None };
        fs::write(stale.join("owner.json"), serde_json::to_vec(&fake).unwrap()).unwrap();
        let copied = root.path().join("ghost-copied");
        fs::create_dir(&copied).unwrap();
        let wrong_dir = Identity { start: process(unrelated.id()).unwrap().1, ..fake };
        fs::write(copied.join("owner.json"), serde_json::to_vec(&wrong_dir).unwrap()).unwrap();
        let (_new, _guard2) = reserve(root.path()).unwrap();
        assert!(unrelated.try_wait().unwrap().is_none());
        unrelated.kill().unwrap();
        unrelated.wait().unwrap();
        assert!(live.exists());
        assert!(!stale.exists());
        assert!(!copied.exists());
    }
}
