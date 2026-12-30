//! Hardened Wayland `ydotool` fallback input driver (`/dev/uinput` via `ydotoold`).
//!
//! All negative or user-supplied values are preceded by `--` to prevent CLI option injection,
//! text is validated upfront and split around backslashes/whitespace control keys so `ydotool`
//! cannot interpret backslash escapes or emit garbled non-ASCII keycodes, coordinates account for
//! display origin/extent and HiDPI `scale_factor` (rejecting ambiguous mixed-scale non-zero
//! origins), and every key/button hold integrates with `InputDriver` / `HeldState` for
//! deterministic teardown.
//!
//! Note: `ydotool` is a best-effort `/dev/uinput` fallback; `mousemove --absolute` is still
//! subject to compositor/libinput pointer acceleration, which is why Wayland Portal/EIS is the
//! primary Wayland input backend.

use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use enigo::{Axis, Button, Coordinate, Direction, Key};
use tracing::warn;

use crate::PlatformError;
use crate::display::{DisplayCoordinateSpace, DisplayInfo};
use crate::input::{HeldInput, InputDriver, InputGuard, MAX_HELD_RELEASE_ATTEMPTS, ReleaseOutcome, ReleasePassKind};
use crate::linux_evdev::{
    KEY_BACKSLASH, KEY_CAPSLOCK, KEY_ENTER, KEY_LEFTALT, KEY_LEFTCTRL, KEY_LEFTMETA, KEY_LEFTSHIFT, KEY_TAB,
    evdev_for_char, evdev_for_key,
};

#[cfg(target_os = "linux")]
const YDOTOOL_SOCKET_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
const YDOTOOL_CMD_TIMEOUT: Duration = Duration::from_secs(5);
const YDOTOOL_RELEASE_STEP_TIMEOUT: Duration = Duration::from_secs(1);
const YDOTOOL_RELEASE_BUDGET: Duration = Duration::from_secs(3);
/// Default per-key delay (`--key-delay=12` ms) that `ydotool key` applies.
pub(crate) const YDOTOOL_KEY_DELAY: Duration = Duration::from_millis(12);
/// Default per-edge delay (`--next-delay=25` ms) that `ydotool click` applies per press/release edge.
pub(crate) const YDOTOOL_CLICK_DELAY: Duration = Duration::from_millis(25);
/// Default per-character delay (`--key-hold=20` ms + `--key-delay=20` ms) that `ydotool type` applies.
pub(crate) const YDOTOOL_TYPE_CHAR_DELAY: Duration = Duration::from_millis(40);
const YDOTOOL_POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Returns the ordered list of `ydotoold` Unix socket paths to probe.
///
/// If `$YDOTOOL_SOCKET` is explicitly set and non-empty, only that path is returned so a broken
/// explicit override never silently falls back to another daemon's socket.
pub(crate) fn ydotool_socket_candidates(env_socket: Option<&OsStr>, xdg_runtime_dir: Option<&OsStr>) -> Vec<PathBuf> {
    if let Some(explicit) = env_socket.filter(|v| !v.is_empty()) {
        return vec![PathBuf::from(explicit)];
    }

    let mut candidates = Vec::with_capacity(2);
    if let Some(runtime_dir) = xdg_runtime_dir.filter(|v| !v.is_empty()) {
        candidates.push(PathBuf::from(runtime_dir).join(".ydotool_socket"));
    }
    candidates.push(PathBuf::from("/tmp/.ydotool_socket"));
    candidates
}

#[cfg(target_os = "linux")]
fn try_connect_unix_socket(path: &Path, sock_type: libc::c_int, timeout: Duration) -> Result<(), i32> {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;

    let bytes = path.as_os_str().as_bytes();
    // SAFETY: `socket` returns a new fd or -1 on error; wrapped immediately in `OwnedFd`.
    let raw_fd = unsafe { libc::socket(libc::AF_UNIX, sock_type | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
    if raw_fd < 0 {
        return Err(io::Error::last_os_error().raw_os_error().unwrap_or(libc::EIO));
    }
    // SAFETY: `raw_fd` was just created by `socket()` and is owned exclusively here.
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

    // SAFETY: `sockaddr_un` is a plain C struct safe to zero-initialize.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    let max_len = addr.sun_path.len();
    if bytes.is_empty() || bytes.len() >= max_len || bytes.contains(&0) {
        return Err(libc::EINVAL);
    }
    for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
        *dst = src as libc::c_char;
    }
    let path_offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);
    let addr_len = (path_offset + bytes.len() + 1) as libc::socklen_t;

    // SAFETY: `addr` is initialized for `addr_len` bytes and `fd` is a valid AF_UNIX socket.
    let rc = unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast::<libc::sockaddr>(), addr_len) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    let raw = err.raw_os_error().unwrap_or(libc::EIO);
    if raw != libc::EINPROGRESS && raw != libc::EAGAIN {
        return Err(raw);
    }

    let deadline = Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(libc::ETIMEDOUT);
        }
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as i32;
        let mut pfd = libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLOUT, revents: 0 };
        // SAFETY: `pfd` points to a single initialized `pollfd` struct for the duration of `poll`.
        let poll_rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if poll_rc > 0 {
            let mut so_error: libc::c_int = 0;
            let mut opt_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
            // SAFETY: `so_error` is a valid `c_int` buffer matching `opt_len`.
            let opt_rc = unsafe {
                libc::getsockopt(
                    fd.as_raw_fd(),
                    libc::SOL_SOCKET,
                    libc::SO_ERROR,
                    (&raw mut so_error).cast::<libc::c_void>(),
                    &raw mut opt_len,
                )
            };
            return if opt_rc == 0 && so_error == 0 {
                Ok(())
            } else {
                Err(if so_error != 0 { so_error } else { libc::EIO })
            };
        }
        if poll_rc == 0 {
            return Err(libc::ETIMEDOUT);
        }
        let poll_err = io::Error::last_os_error();
        if poll_err.kind() != io::ErrorKind::Interrupted {
            return Err(poll_err.raw_os_error().unwrap_or(libc::EIO));
        }
    }
}

/// Verifies that a live `ydotoold` 1.x daemon is accepting `AF_UNIX/SOCK_DGRAM` connections at
/// `path` within `timeout`.
///
/// Modern `ydotoold` (1.x) binds `AF_UNIX/SOCK_DGRAM` and honors `$YDOTOOL_SOCKET`. Legacy
/// `ydotoold` (0.1.x, `SOCK_STREAM`) is rejected because its client lacks `--absolute`/`--wheel`
/// and ignores `$YDOTOOL_SOCKET`.
#[cfg(target_os = "linux")]
pub(crate) fn probe_unix_socket_reachable(path: &Path, timeout: Duration) -> bool {
    try_connect_unix_socket(path, libc::SOCK_DGRAM, timeout).is_ok()
}

/// Checks whether the `ydotool mousemove --help` output matches the `ydotool` 1.x CLI flags
/// (`--absolute` and `--wheel`) rather than the incompatible legacy 0.1.x CLI.
pub(crate) fn ydotool_mousemove_help_is_compatible(output: &str) -> bool {
    output.contains("--absolute") && output.contains("--wheel")
}

#[cfg(target_os = "linux")]
const YDOTOOL_HELP_PROBE_TIMEOUT: Duration = Duration::from_millis(500);

#[cfg(target_os = "linux")]
pub(crate) fn find_executable_on_path(name: &str) -> Option<PathBuf> {
    find_executable_on_path_in(name, std::env::var_os("PATH").as_deref())
}

#[cfg(target_os = "linux")]
pub(crate) fn find_executable_on_path_in(name: &str, path_env: Option<&OsStr>) -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok();
    find_executable_on_path_in_with_cwd(name, path_env, cwd.as_deref())
}

#[cfg(target_os = "linux")]
fn find_executable_on_path_in_with_cwd(name: &str, path_env: Option<&OsStr>, cwd: Option<&Path>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;

    let path = path_env?;
    for dir in std::env::split_paths(path) {
        let candidate = if dir.as_os_str().is_empty() {
            let Some(base) = cwd else { continue };
            base.join(name)
        } else if dir.is_relative() {
            let Some(base) = cwd else { continue };
            base.join(&dir).join(name)
        } else {
            dir.join(name)
        };
        if let Ok(meta) = std::fs::metadata(&candidate)
            && meta.is_file()
            && (meta.permissions().mode() & 0o111 != 0)
        {
            return Some(candidate);
        }
    }
    None
}

#[cfg(target_os = "linux")]
fn set_fd_nonblocking(fd: std::os::fd::RawFd) -> bool {
    // SAFETY: `F_GETFL` / `F_SETFL` on a valid open pipe fd owned by `ChildStdout`/`ChildStderr`.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 {
        return false;
    }
    // SAFETY: preserves existing descriptor flags while enabling `O_NONBLOCK`.
    unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) == 0 }
}

#[cfg(target_os = "linux")]
fn drain_nonblocking_pipe(pipe: &mut Option<impl Read>, buf: &mut Vec<u8>, cap: usize) {
    const MAX_DRAIN_PER_CALL: usize = 8192;
    let Some(reader) = pipe.as_mut() else {
        return;
    };
    let mut tmp = [0u8; 512];
    let mut drained = 0usize;
    while drained < MAX_DRAIN_PER_CALL {
        match reader.read(&mut tmp) {
            Ok(0) => {
                *pipe = None;
                return;
            }
            Ok(n) => {
                drained += n;
                if buf.len() < cap {
                    let keep = (cap - buf.len()).min(n);
                    buf.extend_from_slice(&tmp[..keep]);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => return,
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => {
                *pipe = None;
                return;
            }
        }
    }
}

/// Spawns `cmd` and atomically receives a Linux `pidfd` (`OwnedFd`) bound to the child's exact
/// kernel task struct via `pidfd_open(getpid(), 0)` + `SCM_RIGHTS` in `pre_exec`, before `exec`
/// runs. This has zero PID-reuse race and works even under `SIGCHLD=SIG_IGN` or concurrent reapers.
#[cfg(target_os = "linux")]
fn spawn_with_pidfd(cmd: &mut Command) -> Option<(std::process::Child, Option<std::os::fd::OwnedFd>)> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::process::CommandExt;

    let mut sv = [0 as libc::c_int; 2];
    // SAFETY: `sv` is a valid 2-element `c_int` array; `socketpair` initializes both fds with `SOCK_CLOEXEC`.
    if unsafe { libc::socketpair(libc::AF_UNIX, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0, sv.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: `socketpair` succeeded and returned two fresh, exclusively owned fds.
    let parent_sock = unsafe { OwnedFd::from_raw_fd(sv[0]) };
    // SAFETY: same as above.
    let child_sock = unsafe { OwnedFd::from_raw_fd(sv[1]) };
    let child_sock_fd = child_sock.as_raw_fd();

    // SAFETY: closure invokes only async-signal-safe syscalls (`getpid`, `pidfd_open`, `sendmsg`, `close`)
    // with stack-allocated buffers and no heap allocations or locks.
    unsafe {
        cmd.pre_exec(move || {
            let pid = libc::getpid();
            let raw_pidfd = libc::syscall(libc::SYS_pidfd_open, pid, 0 as libc::c_uint);
            if raw_pidfd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            let pidfd = raw_pidfd as libc::c_int;

            let mut byte = [0u8; 1];
            let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast::<libc::c_void>(), iov_len: 1 };
            #[repr(C)]
            union CmsgBuf {
                buf: [u8; 64],
                _align: libc::cmsghdr,
            }
            let cmsg_space = libc::CMSG_SPACE(std::mem::size_of::<libc::c_int>() as libc::c_uint) as usize;
            let mut cmsg_buf = CmsgBuf { buf: [0u8; 64] };
            let mut msg: libc::msghdr = std::mem::zeroed();
            msg.msg_iov = &raw mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = cmsg_buf.buf.as_mut_ptr().cast::<libc::c_void>();
            msg.msg_controllen = cmsg_space;

            let cmsg = libc::CMSG_FIRSTHDR(&raw const msg);
            (*cmsg).cmsg_level = libc::SOL_SOCKET;
            (*cmsg).cmsg_type = libc::SCM_RIGHTS;
            (*cmsg).cmsg_len = libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as libc::c_uint) as _;
            std::ptr::copy_nonoverlapping(
                (&raw const pidfd).cast::<u8>(),
                libc::CMSG_DATA(cmsg),
                std::mem::size_of::<libc::c_int>(),
            );

            let sent = libc::sendmsg(child_sock_fd, &raw const msg, libc::MSG_NOSIGNAL);
            let err = if sent < 0 { Some(std::io::Error::last_os_error()) } else { None };
            libc::close(pidfd);
            if let Some(err) = err {
                return Err(err);
            }
            Ok(())
        });
    }

    let child = cmd.spawn().ok()?;
    drop(child_sock);

    // Receive the `pidfd` buffered by the child before `exec` ran.
    let mut byte = [0u8; 1];
    let mut iov = libc::iovec { iov_base: byte.as_mut_ptr().cast::<libc::c_void>(), iov_len: 1 };
    #[repr(C)]
    struct RecvCmsgBuf {
        _align: [libc::cmsghdr; 0],
        buf: [u8; 64],
    }
    let mut cmsg_buf = RecvCmsgBuf { _align: [], buf: [0u8; 64] };
    // SAFETY: `msghdr` is a plain C struct safe to zero-initialize; `cmsg_buf` is aligned for `cmsghdr`.
    let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
    msg.msg_iov = &raw mut iov;
    msg.msg_iovlen = 1;
    msg.msg_control = cmsg_buf.buf.as_mut_ptr().cast::<libc::c_void>();
    msg.msg_controllen = std::mem::size_of_val(&cmsg_buf.buf);

    // SAFETY: `parent_sock` is a valid AF_UNIX socket and `msg` points to valid stack buffers.
    let recvd =
        unsafe { libc::recvmsg(parent_sock.as_raw_fd(), &raw mut msg, libc::MSG_CMSG_CLOEXEC | libc::MSG_DONTWAIT) };
    if recvd <= 0 || (msg.msg_flags & libc::MSG_CTRUNC) != 0 {
        return Some((child, None));
    }

    // SAFETY: `msg` was populated by a successful `recvmsg` call.
    let cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const msg) };
    if cmsg.is_null() {
        return Some((child, None));
    }
    // SAFETY: `cmsg` is non-null and within `msg.msg_control`.
    let (level, ty, len) = unsafe { ((*cmsg).cmsg_level, (*cmsg).cmsg_type, (*cmsg).cmsg_len) };
    let expected_len = unsafe { libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as libc::c_uint) } as _;
    if level != libc::SOL_SOCKET || ty != libc::SCM_RIGHTS || len < expected_len {
        return Some((child, None));
    }
    let mut received_fd: libc::c_int = -1;
    // SAFETY: `cmsg` carries at least one `c_int` fd in `CMSG_DATA(cmsg)`.
    unsafe {
        std::ptr::copy_nonoverlapping(
            libc::CMSG_DATA(cmsg),
            (&raw mut received_fd).cast::<u8>(),
            std::mem::size_of::<libc::c_int>(),
        );
    }
    if received_fd < 0 {
        return Some((child, None));
    }
    // SAFETY: `received_fd` was just delivered to this process with `MSG_CMSG_CLOEXEC` and is uniquely owned here.
    let pidfd = unsafe { OwnedFd::from_raw_fd(received_fd) };
    Some((child, Some(pidfd)))
}

#[cfg(target_os = "linux")]
fn run_reaper_loop(rx: std::sync::mpsc::Receiver<std::process::Child>) {
    use std::sync::mpsc::RecvTimeoutError;

    let mut pending: Vec<std::process::Child> = Vec::new();
    loop {
        if pending.is_empty() {
            match rx.recv() {
                Ok(child) => pending.push(child),
                Err(_) => break,
            }
        } else {
            match rx.recv_timeout(YDOTOOL_POLL_INTERVAL) {
                Ok(child) => pending.push(child),
                Err(RecvTimeoutError::Timeout) => {}
                Err(RecvTimeoutError::Disconnected) => {}
            }
        }
        while let Ok(child) = rx.try_recv() {
            pending.push(child);
        }
        // Check each pending child independently with non-blocking `try_wait()` so a child that is
        // slow to exit never delays collecting later children.
        pending.retain_mut(|child| matches!(child.try_wait(), Ok(None)));
    }
}

#[cfg(target_os = "linux")]
fn hand_to_background_reaper(child: std::process::Child) {
    use std::sync::{OnceLock, mpsc};

    static REAPER_TX: OnceLock<Option<mpsc::Sender<std::process::Child>>> = OnceLock::new();
    let tx = REAPER_TX.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<std::process::Child>();
        std::thread::Builder::new()
            .name("opendyv-ydotool-reaper".into())
            .spawn(move || run_reaper_loop(rx))
            .ok()
            .map(|_| tx)
    });
    if let Some(tx) = tx {
        let _ = tx.send(child);
    }
}

/// Signals the exact child task bound to `pidfd` via Linux `pidfd_send_signal(2)`, which is
/// immune to PID reuse, process-group changes (`setpgid`), concurrent reapers, and `SIGCHLD=SIG_IGN`.
/// Any child not yet reaped when `wait_timeout` elapses is handed to a background reaper thread so
/// callers never overrun their deadline or leak zombie processes.
#[cfg(target_os = "linux")]
fn pidfd_kill_and_try_reap_within(mut child: std::process::Child, pidfd: std::os::fd::RawFd, wait_timeout: Duration) {
    // SAFETY: `pidfd` is an open Linux pidfd bound to this child before `exec`.
    // Passing NULL `info` and `flags = 0` sends `SIGKILL` solely to that task (or returns `ESRCH`
    // if it has already exited/been reaped).
    unsafe {
        libc::syscall(
            libc::SYS_pidfd_send_signal,
            pidfd as libc::c_int,
            libc::SIGKILL,
            std::ptr::null::<libc::siginfo_t>(),
            0 as libc::c_uint,
        );
    }
    // Bound cleanup wait to `wait_timeout` (0 ms when the caller's deadline has already expired)
    // then reap non-blockingly so cleanup never hangs or overruns its deadline.
    if !wait_timeout.is_zero() {
        let wait_ms = wait_timeout.min(Duration::from_millis(50)).as_millis().clamp(1, 50) as i32;
        let mut pfd = libc::pollfd { fd: pidfd, events: libc::POLLIN, revents: 0 };
        // SAFETY: `pfd` points to one initialized `pollfd` for the duration of `poll`.
        let _ = unsafe { libc::poll(&raw mut pfd, 1, wait_ms) };
    }
    if matches!(child.try_wait(), Ok(None)) {
        hand_to_background_reaper(child);
    }
}

#[cfg(target_os = "linux")]
fn pidfd_kill_and_try_reap(child: std::process::Child, pidfd: std::os::fd::RawFd) {
    pidfd_kill_and_try_reap_within(child, pidfd, Duration::from_millis(50));
}

#[cfg(target_os = "linux")]
fn kill_and_reap(mut child: std::process::Child, pidfd: Option<std::os::fd::OwnedFd>, remaining: Duration) {
    use std::os::fd::AsRawFd;
    if let Some(fd) = pidfd {
        pidfd_kill_and_try_reap_within(child, fd.as_raw_fd(), remaining);
    } else {
        let _ = child.kill();
        if matches!(child.try_wait(), Ok(None)) {
            hand_to_background_reaper(child);
        }
    }
}

/// Verifies that `ydotool` is executable on `PATH` and implements the 1.x `mousemove` flags
/// (`--absolute` and `--wheel`) within a bounded timeout, passing `socket_path` via
/// `$YDOTOOL_SOCKET` because `ydotool 1.0.4` connects to `ydotoold` before printing `--help`.
#[cfg(target_os = "linux")]
pub(crate) fn is_supported_ydotool_cli_available(socket_path: &Path) -> bool {
    let Some(bin) = find_executable_on_path("ydotool") else {
        return false;
    };
    is_supported_ydotool_cli_at(&bin, socket_path, YDOTOOL_HELP_PROBE_TIMEOUT)
}

#[cfg(target_os = "linux")]
pub(crate) fn is_supported_ydotool_cli_at(bin: &Path, socket_path: &Path, timeout: Duration) -> bool {
    use std::os::fd::AsRawFd;

    const MAX_PIPE_BYTES: usize = 4096;

    // Resolve relative paths to absolute before `env_clear()` so `Command::new` never falls back
    // to libc's default PATH search and executes a different binary than the one discovered.
    let abs_bin = if bin.is_absolute() {
        bin.to_path_buf()
    } else {
        let Ok(cwd) = std::env::current_dir() else {
            return false;
        };
        cwd.join(bin)
    };

    let mut cmd = Command::new(abs_bin);
    cmd.args(["mousemove", "--help"])
        .env_clear()
        .env("YDOTOOL_SOCKET", socket_path)
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if let Some(xdg_runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
        cmd.env("XDG_RUNTIME_DIR", xdg_runtime_dir);
    }

    let Some((mut child, pidfd_owned)) = spawn_with_pidfd(&mut cmd) else {
        return false;
    };
    let Some(pidfd_owned) = pidfd_owned else {
        kill_and_reap(child, None, Duration::ZERO);
        return false;
    };
    let pidfd = pidfd_owned.as_raw_fd();

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    if stdout.as_ref().is_some_and(|p| !set_fd_nonblocking(p.as_raw_fd()))
        || stderr.as_ref().is_some_and(|p| !set_fd_nonblocking(p.as_raw_fd()))
    {
        drop(stdout);
        drop(stderr);
        pidfd_kill_and_try_reap(child, pidfd);
        return false;
    }

    let mut out_bytes = Vec::new();
    let mut err_bytes = Vec::new();
    let deadline = Instant::now() + timeout;
    let mut exited = false;

    loop {
        drain_nonblocking_pipe(&mut stdout, &mut out_bytes, MAX_PIPE_BYTES);
        drain_nonblocking_pipe(&mut stderr, &mut err_bytes, MAX_PIPE_BYTES);

        if !exited {
            let mut pid_pfd = libc::pollfd { fd: pidfd, events: libc::POLLIN, revents: 0 };
            // SAFETY: `pid_pfd` points to one initialized `pollfd`; timeout 0 is non-blocking.
            let rc = unsafe { libc::poll(&raw mut pid_pfd, 1, 0) };
            if rc > 0 && (pid_pfd.revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
                exited = true;
            }
        }

        if exited && stdout.is_none() && stderr.is_none() {
            // Reap non-blockingly (harmlessly ignores ECHILD when SIGCHLD=SIG_IGN auto-reaped it).
            let _ = child.try_wait();
            break;
        }

        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            drop(stdout);
            drop(stderr);
            pidfd_kill_and_try_reap(child, pidfd);
            return false;
        }

        let mut pfds = Vec::with_capacity(3);
        if let Some(ref p) = stdout {
            pfds.push(libc::pollfd { fd: p.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        if let Some(ref p) = stderr {
            pfds.push(libc::pollfd { fd: p.as_raw_fd(), events: libc::POLLIN, revents: 0 });
        }
        if !exited {
            pfds.push(libc::pollfd { fd: pidfd, events: libc::POLLIN, revents: 0 });
        }

        let wait_ms = remaining.min(YDOTOOL_POLL_INTERVAL).as_millis().clamp(1, i32::MAX as u128) as i32;
        if !pfds.is_empty() {
            // SAFETY: `pfds` points to a valid slice of `pollfd` structs for `pfds.len()` entries.
            let _ = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, wait_ms) };
        } else {
            std::thread::sleep(Duration::from_millis(wait_ms as u64));
        }
    }

    let mut combined = String::from_utf8_lossy(&out_bytes).into_owned();
    combined.push_str(&String::from_utf8_lossy(&err_bytes));
    ydotool_mousemove_help_is_compatible(&combined)
}

/// Finds the first reachable `ydotoold` socket in standard candidate locations.
#[cfg(target_os = "linux")]
pub(crate) fn find_reachable_ydotoold_socket() -> Option<PathBuf> {
    let env_socket = std::env::var_os("YDOTOOL_SOCKET");
    let xdg_runtime_dir = std::env::var_os("XDG_RUNTIME_DIR");
    find_reachable_ydotoold_socket_from(env_socket.as_deref(), xdg_runtime_dir.as_deref(), YDOTOOL_SOCKET_PROBE_TIMEOUT)
}

#[cfg(target_os = "linux")]
pub(crate) fn find_reachable_ydotoold_socket_from(
    env_socket: Option<&OsStr>,
    xdg_runtime_dir: Option<&OsStr>,
    timeout: Duration,
) -> Option<PathBuf> {
    ydotool_socket_candidates(env_socket, xdg_runtime_dir)
        .into_iter()
        .find(|path| probe_unix_socket_reachable(path, timeout))
}

/// Resolves an absolute Skydive coordinate into physical `/dev/uinput` space for `ydotool`,
/// accounting for display origin `(x, y)`, logical extent `(width, height)`, and HiDPI
/// `scale_factor`.
///
/// Rejects scaled displays with a non-zero logical origin because multiplying one output's logical
/// origin by its own scale cannot reconstruct mixed-DPI desktop coordinates from a single
/// `DisplayInfo`.
pub(crate) fn resolve_ydotool_point(
    display: &DisplayInfo,
    raw_x: f64,
    raw_y: f64,
) -> Result<(i32, i32), PlatformError> {
    if !raw_x.is_finite() || !raw_y.is_finite() {
        return Err(PlatformError::Input("non-finite coordinate".into()));
    }
    if display.width == 0 || display.height == 0 {
        return Err(PlatformError::Input("display has zero width or height".into()));
    }

    let scale = display.effective_scale_factor();
    if (display.x != 0 || display.y != 0) && (scale - 1.0).abs() > 1e-6 {
        return Err(PlatformError::Input(format!(
            "ydotool cannot reliably map absolute coordinates for scaled display {:?} (scale={scale}) at non-zero origin ({}, {}); use Wayland Portal/EIS instead",
            display.name, display.x, display.y
        )));
    }

    let (phys_w, phys_h) = display.physical_size_in(DisplayCoordinateSpace::Logical);
    let is_norm = (0.0..=1.0).contains(&raw_x) && (0.0..=1.0).contains(&raw_y);

    let local_x = resolve_scaled_axis_offset(raw_x, phys_w, scale, is_norm);
    let local_y = resolve_scaled_axis_offset(raw_y, phys_h, scale, is_norm);

    let origin_x = i64::from(display.x);
    let origin_y = i64::from(display.y);

    let abs_x = (origin_x + local_x).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    let abs_y = (origin_y + local_y).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32;
    Ok((abs_x, abs_y))
}

/// Resolves a relative Skydive pointer delta into physical `/dev/uinput` units for `ydotool`,
/// scaling by HiDPI `scale_factor` and rejecting out-of-range values.
pub(crate) fn resolve_ydotool_relative(display: &DisplayInfo, dx: f64, dy: f64) -> Result<(i32, i32), PlatformError> {
    if !dx.is_finite() || !dy.is_finite() {
        return Err(PlatformError::Input("non-finite coordinate".into()));
    }
    let scale = display.effective_scale_factor();
    let rx = (dx * scale).round();
    let ry = (dy * scale).round();
    let bounds = (i32::MIN as f64)..=(i32::MAX as f64);
    if !bounds.contains(&rx) || !bounds.contains(&ry) {
        return Err(PlatformError::Input("relative coordinate out of i32 range".into()));
    }
    Ok((rx as i32, ry as i32))
}

fn resolve_scaled_axis_offset(raw: f64, phys_extent: u32, scale: f64, normalized: bool) -> i64 {
    if phys_extent == 0 {
        return 0;
    }
    let max_offset = f64::from(phys_extent.saturating_sub(1));
    let scaled = if normalized { raw.clamp(0.0, 1.0) * f64::from(phys_extent) } else { raw * scale };
    scaled.round().clamp(0.0, max_offset) as i64
}

pub(crate) fn argv_move_abs(x: i32, y: i32) -> Vec<String> {
    vec!["mousemove".into(), "--absolute".into(), "--".into(), x.to_string(), y.to_string()]
}

pub(crate) fn argv_move_rel(dx: i32, dy: i32) -> Vec<String> {
    vec!["mousemove".into(), "--".into(), dx.to_string(), dy.to_string()]
}

pub(crate) fn argv_scroll(dx: i32, dy: i32) -> Vec<String> {
    vec!["mousemove".into(), "--wheel".into(), "--".into(), dx.to_string(), dy.to_string()]
}

pub(crate) fn argv_button(button: Button, direction: Direction) -> Result<Vec<String>, PlatformError> {
    argv_button_events(&[(button, direction)])
}

pub(crate) fn argv_button_events(events: &[(Button, Direction)]) -> Result<Vec<String>, PlatformError> {
    let mut args = Vec::with_capacity(events.len() + 2);
    args.push("click".into());
    args.push("--".into());
    for &(button, direction) in events {
        let button_bits: u8 = match button {
            Button::Left => 0x00,
            Button::Right => 0x01,
            Button::Middle => 0x02,
            other => return Err(PlatformError::Input(format!("unsupported mouse button for ydotool: {other:?}"))),
        };
        let action_bits: u8 = match direction {
            Direction::Press => 0x40,
            Direction::Release => 0x80,
            Direction::Click => 0xC0,
        };
        args.push(format!("0x{:02X}", action_bits | button_bits));
    }
    Ok(args)
}

pub(crate) fn argv_text(text: &str) -> Result<Vec<String>, PlatformError> {
    if text.contains('\0') {
        return Err(PlatformError::Input("text command cannot contain NUL bytes".into()));
    }
    Ok(vec!["type".into(), "--".into(), text.to_string()])
}

pub(crate) fn argv_key_events(events: &[(u32, bool)]) -> Vec<String> {
    let mut args = Vec::with_capacity(events.len() + 2);
    args.push("key".into());
    args.push("--".into());
    for &(code, pressed) in events {
        args.push(format!("{code}:{}", u8::from(pressed)));
    }
    args
}

struct YdotoolTextStep {
    args: Vec<String>,
    pressed: Vec<u32>,
}

impl YdotoolTextStep {
    fn plain(text: &str) -> Result<Self, PlatformError> {
        let mut pressed = Vec::new();
        for ch in text.chars() {
            let key = evdev_for_char(ch).ok_or_else(|| PlatformError::Input("unmapped ydotool character".into()))?;
            if key.needs_shift && !pressed.contains(&KEY_LEFTSHIFT) {
                pressed.insert(0, KEY_LEFTSHIFT);
            }
            if !pressed.contains(&key.code) {
                pressed.push(key.code);
            }
        }
        Ok(Self { args: argv_text(text)?, pressed })
    }
}

/// Validates and plans literal text typing for `ydotool`.
///
/// Rejects NUL bytes, non-ASCII characters (which `ydotool type` silently corrupts while exiting
/// 0), and unsupported control characters upfront before emitting any events. Splits on `\`,
/// `\t`, and `\n` so plain ASCII runs use `type -- <run>` while backslashes and tab/newline are
/// emitted via explicit `key -- <code>:1 <code>:0` events, preventing `ydotool` 1.x backslash
/// escape processing (e.g. turning literal `A\tB` into a focus-changing Tab).
fn plan_ydotool_text(text: &str) -> Result<Vec<YdotoolTextStep>, PlatformError> {
    validate_ydotool_text(text)?;
    let mut invocations = Vec::new();
    let mut plain_start: Option<usize> = None;

    for (idx, ch) in text.char_indices() {
        let special_code = match ch {
            '\\' => Some(KEY_BACKSLASH),
            '\t' => Some(KEY_TAB),
            '\n' => Some(KEY_ENTER),
            _ => None,
        };
        if let Some(code) = special_code {
            if let Some(start) = plain_start.take() {
                invocations.push(YdotoolTextStep::plain(&text[start..idx])?);
            }
            invocations
                .push(YdotoolTextStep { args: argv_key_events(&[(code, true), (code, false)]), pressed: vec![code] });
        } else if plain_start.is_none() {
            plain_start = Some(idx);
        }
    }

    if let Some(start) = plain_start {
        invocations.push(YdotoolTextStep::plain(&text[start..])?);
    }

    Ok(invocations)
}

pub(crate) fn validate_ydotool_text(text: &str) -> Result<(), PlatformError> {
    if text.contains('\0') {
        return Err(PlatformError::Input("text command cannot contain NUL bytes".into()));
    }
    for ch in text.chars() {
        if !matches!(ch, ' '..='~' | '\t' | '\n') {
            return Err(PlatformError::Input(format!(
                "ydotool text only supports printable ASCII, tab, and newline characters (rejected {ch:?})"
            )));
        }
    }
    Ok(())
}

fn positional_args_after_double_dash(args: &[String]) -> &[String] {
    match args.iter().position(|arg| arg == "--") {
        Some(idx) => &args[idx + 1..],
        None if !args.is_empty() => &args[1..],
        None => &[],
    }
}

fn click_code_edges(arg: &str) -> u32 {
    let parsed = arg
        .strip_prefix("0x")
        .or_else(|| arg.strip_prefix("0X"))
        .and_then(|hex| u8::from_str_radix(hex, 16).ok())
        .or_else(|| arg.parse::<u8>().ok());
    match parsed {
        Some(code) => (u32::from((code & 0x40) != 0) + u32::from((code & 0x80) != 0)).max(1),
        None => 2,
    }
}

/// Estimates the built-in inter-event delay `ydotool` 1.x adds when executing `args`.
pub(crate) fn ydotool_expected_delay(args: &[String]) -> Duration {
    let Some(subcommand) = args.first().map(String::as_str) else {
        return Duration::ZERO;
    };
    let positional = positional_args_after_double_dash(args);
    match subcommand {
        "key" => YDOTOOL_KEY_DELAY.saturating_mul(u32::try_from(positional.len()).unwrap_or(u32::MAX)),
        "click" => {
            let edges: u32 = positional.iter().fold(0u32, |acc, arg| acc.saturating_add(click_code_edges(arg)));
            YDOTOOL_CLICK_DELAY.saturating_mul(edges)
        }
        "type" => {
            let chars: usize = positional.iter().map(|s| s.chars().count()).sum();
            // `ydotool 1.0.4` `tool_type.c` uses 20 ms `--key-hold` + 20 ms `--key-delay` per char.
            YDOTOOL_TYPE_CHAR_DELAY.saturating_mul(u32::try_from(chars).unwrap_or(u32::MAX))
        }
        _ => Duration::ZERO,
    }
}

/// Sizes a `ydotool` subprocess timeout from `base_timeout` plus the delay `ydotool` itself adds
/// for the events in `args`.
pub(crate) fn ydotool_timeout_for_args(base_timeout: Duration, args: &[String]) -> Duration {
    base_timeout.saturating_add(ydotool_expected_delay(args))
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct YdotoolTimeouts {
    pub(crate) command_timeout: Duration,
    pub(crate) release_step_timeout: Duration,
    pub(crate) release_budget: Duration,
    pub(crate) max_release_attempts: u8,
}

impl Default for YdotoolTimeouts {
    fn default() -> Self {
        Self {
            command_timeout: YDOTOOL_CMD_TIMEOUT,
            release_step_timeout: YDOTOOL_RELEASE_STEP_TIMEOUT,
            release_budget: YDOTOOL_RELEASE_BUDGET,
            max_release_attempts: MAX_HELD_RELEASE_ATTEMPTS,
        }
    }
}

pub(crate) enum RunFailure {
    NotStarted(PlatformError),
    Dispatched(PlatformError),
}

impl RunFailure {
    fn into_error(self) -> PlatformError {
        match self {
            Self::NotStarted(err) | Self::Dispatched(err) => err,
        }
    }
}

pub(crate) trait YdotoolRunner: Send {
    fn run_cancellable(
        &mut self,
        args: &[String],
        timeout: Duration,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), RunFailure>;

    fn run_with_timeout(&mut self, args: &[String], timeout: Duration) -> Result<(), PlatformError> {
        self.run_cancellable(args, timeout, &|| false).map_err(RunFailure::into_error)
    }
}

pub(crate) struct ProcessYdotoolRunner {
    bin_path: PathBuf,
    socket_path: PathBuf,
}

impl ProcessYdotoolRunner {
    #[cfg(target_os = "linux")]
    pub(crate) fn new(socket_path: PathBuf) -> Self {
        Self { bin_path: PathBuf::from("ydotool"), socket_path }
    }

    #[cfg(all(target_os = "linux", test))]
    pub(crate) fn with_bin(bin_path: PathBuf, socket_path: PathBuf) -> Self {
        Self { bin_path, socket_path }
    }
}

fn build_ydotool_command(bin_path: &Path, socket_path: &Path, args: &[String]) -> Command {
    let mut cmd = Command::new(bin_path);
    cmd.args(args)
        .env("YDOTOOL_SOCKET", socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    cmd
}

fn format_ydotool_failure(status: std::process::ExitStatus, stdout: &str, stderr: &str) -> String {
    let out = stdout.trim();
    let err = stderr.trim();
    match (err.is_empty(), out.is_empty()) {
        (true, true) => format!("ydotool exited with status {status}"),
        (false, true) => format!("ydotool exited with status {status}: {err}"),
        (true, false) => format!("ydotool exited with status {status}: {out}"),
        (false, false) => format!("ydotool exited with status {status}: {err} ({out})"),
    }
}

impl YdotoolRunner for ProcessYdotoolRunner {
    fn run_cancellable(
        &mut self,
        args: &[String],
        timeout: Duration,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), RunFailure> {
        is_cancelled.check_cancelled().map_err(RunFailure::NotStarted)?;
        if timeout.is_zero() {
            return Err(RunFailure::NotStarted(PlatformError::Input(format!(
                "ydotool timed out after 0ms (check ydotoold on {})",
                self.socket_path.display()
            ))));
        }

        let deadline = Instant::now() + timeout;
        #[cfg(target_os = "linux")]
        if let Some((child, pidfd)) =
            spawn_with_pidfd(&mut build_ydotool_command(&self.bin_path, &self.socket_path, args))
        {
            return self.wait(child, pidfd, deadline, timeout, is_cancelled).map_err(RunFailure::Dispatched);
        }

        is_cancelled.check_cancelled().map_err(RunFailure::NotStarted)?;
        let child = build_ydotool_command(&self.bin_path, &self.socket_path, args)
            .spawn()
            .map_err(|e| RunFailure::NotStarted(PlatformError::Input(format!("failed to invoke ydotool: {e}"))))?;
        self.wait(
            child,
            #[cfg(target_os = "linux")]
            None,
            deadline,
            timeout,
            is_cancelled,
        )
        .map_err(RunFailure::Dispatched)
    }
}

impl ProcessYdotoolRunner {
    #[cfg(target_os = "linux")]
    fn wait(
        &self,
        mut child: std::process::Child,
        pidfd_owned: Option<std::os::fd::OwnedFd>,
        deadline: Instant,
        timeout: Duration,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), PlatformError> {
        use std::os::fd::AsRawFd;

        const MAX_DIAG_BYTES: usize = 512;

        let mut stdout = child.stdout.take();
        let mut stderr = child.stderr.take();
        if stdout.as_ref().is_some_and(|p| !set_fd_nonblocking(p.as_raw_fd())) {
            stdout = None;
        }
        if stderr.as_ref().is_some_and(|p| !set_fd_nonblocking(p.as_raw_fd())) {
            stderr = None;
        }

        let mut out_bytes = Vec::new();
        let mut err_bytes = Vec::new();

        let status = loop {
            drain_nonblocking_pipe(&mut stdout, &mut out_bytes, MAX_DIAG_BYTES);
            drain_nonblocking_pipe(&mut stderr, &mut err_bytes, MAX_DIAG_BYTES);

            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let cancelled = is_cancelled.check_cancelled();
                    if cancelled.is_err() || remaining.is_zero() {
                        drop(stdout);
                        drop(stderr);
                        kill_and_reap(child, pidfd_owned, remaining);
                        cancelled?;
                        return Err(PlatformError::Input(format!(
                            "ydotool timed out after {}ms (check ydotoold on {})",
                            timeout.as_millis(),
                            self.socket_path.display()
                        )));
                    }

                    let mut pfds = Vec::with_capacity(3);
                    if let Some(ref p) = stdout {
                        pfds.push(libc::pollfd { fd: p.as_raw_fd(), events: libc::POLLIN, revents: 0 });
                    }
                    if let Some(ref p) = stderr {
                        pfds.push(libc::pollfd { fd: p.as_raw_fd(), events: libc::POLLIN, revents: 0 });
                    }
                    if let Some(ref pidfd) = pidfd_owned {
                        pfds.push(libc::pollfd { fd: pidfd.as_raw_fd(), events: libc::POLLIN, revents: 0 });
                    }

                    let wait_ms = remaining.min(YDOTOOL_POLL_INTERVAL).as_millis().clamp(1, i32::MAX as u128) as i32;
                    if !pfds.is_empty() {
                        // SAFETY: `pfds` points to a valid slice of initialized `pollfd` entries.
                        let _ = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, wait_ms) };
                    } else {
                        std::thread::sleep(YDOTOOL_POLL_INTERVAL.min(remaining));
                    }
                }
                Err(err) => {
                    drop(stdout);
                    drop(stderr);
                    kill_and_reap(child, pidfd_owned, deadline.saturating_duration_since(Instant::now()));
                    return Err(PlatformError::Input(format!("failed waiting on ydotool: {err}")));
                }
            }
        };

        // Final non-blocking drain after child exit: captures buffered child diagnostics without
        // blocking if a descendant still holds stdout or stderr open.
        drain_nonblocking_pipe(&mut stdout, &mut out_bytes, MAX_DIAG_BYTES);
        drain_nonblocking_pipe(&mut stderr, &mut err_bytes, MAX_DIAG_BYTES);
        drop(stdout);
        drop(stderr);

        if !status.success() {
            let stdout_str = String::from_utf8_lossy(&out_bytes);
            let stderr_str = String::from_utf8_lossy(&err_bytes);
            return Err(PlatformError::Input(format_ydotool_failure(status, &stdout_str, &stderr_str)));
        }

        // `ydotool` 1.0.4 can exit 0 after ignoring a write error if `ydotoold` exits mid-command;
        // verify the daemon socket is still reachable within the remaining deadline.
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(PlatformError::Input(format!(
                "ydotool timed out after {}ms (check ydotoold on {})",
                timeout.as_millis(),
                self.socket_path.display()
            )));
        }
        if !probe_unix_socket_reachable(&self.socket_path, remaining.min(Duration::from_millis(50))) {
            return Err(PlatformError::Input(format!(
                "ydotoold socket {} became unreachable during ydotool invocation",
                self.socket_path.display()
            )));
        }

        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    fn wait(
        &self,
        mut child: std::process::Child,
        deadline: Instant,
        timeout: Duration,
        is_cancelled: &dyn Fn() -> bool,
    ) -> Result<(), PlatformError> {
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    let cancelled = is_cancelled.check_cancelled();
                    if cancelled.is_err() || remaining.is_zero() {
                        let _ = child.kill();
                        let _ = child.wait();
                        cancelled?;
                        return Err(PlatformError::Input(format!(
                            "ydotool timed out after {}ms (check ydotoold on {})",
                            timeout.as_millis(),
                            self.socket_path.display()
                        )));
                    }
                    std::thread::sleep(YDOTOOL_POLL_INTERVAL.min(remaining));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(PlatformError::Input(format!("failed waiting on ydotool: {err}")));
                }
            }
        };

        if !status.success() {
            let mut stdout_buf = String::new();
            if let Some(stdout) = child.stdout.take() {
                let _ = stdout.take(512).read_to_string(&mut stdout_buf);
            }
            let mut stderr_buf = String::new();
            if let Some(stderr) = child.stderr.take() {
                let _ = stderr.take(512).read_to_string(&mut stderr_buf);
            }
            return Err(PlatformError::Input(format_ydotool_failure(status, &stdout_buf, &stderr_buf)));
        }

        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PendingYdotoolRelease {
    Key(u32),
    Button(Button),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TrackedPendingRelease {
    item: PendingYdotoolRelease,
    interrupted: bool,
    failed_attempts: u8,
    acquire_seq: u64,
}

#[derive(Debug, Clone, Copy)]
struct PlannedReleaseItem {
    held_input: Option<HeldInput>,
    target: PendingYdotoolRelease,
    remaining_attempts: Option<u8>,
    acquire_seq: u64,
}

enum ReleaseBatch {
    Keys { items: Vec<PlannedReleaseItem>, codes: Vec<u32> },
    Buttons { items: Vec<PlannedReleaseItem>, buttons: Vec<Button> },
}

pub(crate) struct YdotoolDriver<R: YdotoolRunner = ProcessYdotoolRunner> {
    runner: R,
    timeouts: YdotoolTimeouts,
    shift_held: bool,
    final_teardown_completed: bool,
    next_acquire_seq: u64,
    /// Acquisition order for confirmed holds so combined cleanup with uncertain holds preserves LIFO.
    acquired_order: Vec<(PendingYdotoolRelease, u64)>,
    /// Keys/buttons whose `Press` failed (e.g. timeout) and whose immediate compensating
    /// `Release` also failed; retried alongside `HeldState` during `release_held` and `Drop`.
    /// Exhausted items remain recorded so cleanup fails closed until confirmed released.
    pending_cleanup: Vec<TrackedPendingRelease>,
}

#[cfg(target_os = "linux")]
impl YdotoolDriver<ProcessYdotoolRunner> {
    pub(crate) fn connect() -> Result<Self, PlatformError> {
        let socket_path = find_reachable_ydotoold_socket().ok_or_else(|| {
            PlatformError::Input(
                "ydotoold 1.x datagram socket is not reachable (checked $YDOTOOL_SOCKET, $XDG_RUNTIME_DIR/.ydotool_socket, /tmp/.ydotool_socket)"
                    .into(),
            )
        })?;
        if !is_supported_ydotool_cli_available(&socket_path) {
            return Err(PlatformError::Input(
                "compatible ydotool 1.x CLI (--absolute, --wheel) is not available on PATH".into(),
            ));
        }
        Ok(Self::with_runner(ProcessYdotoolRunner::new(socket_path)))
    }
}

impl<R: YdotoolRunner> YdotoolDriver<R> {
    pub(crate) fn with_runner(runner: R) -> Self {
        Self::with_runner_and_timeouts(runner, YdotoolTimeouts::default())
    }

    pub(crate) fn with_runner_and_timeouts(runner: R, timeouts: YdotoolTimeouts) -> Self {
        Self {
            runner,
            timeouts,
            shift_held: false,
            final_teardown_completed: false,
            next_acquire_seq: 1,
            acquired_order: Vec::new(),
            pending_cleanup: Vec::new(),
        }
    }

    fn alloc_acquire_seq(&mut self) -> u64 {
        let seq = self.next_acquire_seq;
        self.next_acquire_seq = self.next_acquire_seq.saturating_add(1);
        seq
    }

    fn record_acquired_order(&mut self, item: PendingYdotoolRelease, seq: u64) {
        if !self.acquired_order.iter().any(|(existing, _)| *existing == item) {
            self.acquired_order.push((item, seq));
        }
    }

    fn clear_acquired_order(&mut self, item: PendingYdotoolRelease) {
        self.acquired_order.retain(|(existing, _)| *existing != item);
    }

    fn acquire_seq_for(&self, item: PendingYdotoolRelease) -> Option<u64> {
        self.acquired_order.iter().find_map(|&(existing, seq)| (existing == item).then_some(seq))
    }

    fn run_command(&mut self, args: &[String], guard: &dyn InputGuard) -> Result<(), RunFailure> {
        guard.before_dispatch().map_err(RunFailure::NotStarted)?;
        if self.has_exhausted_pending_cleanup() || self.pending_cleanup.iter().any(|entry| entry.interrupted) {
            return Err(RunFailure::NotStarted(PlatformError::Input(
                "cannot send ydotool input while a previous release remains unconfirmed".into(),
            )));
        }
        let timeout = ydotool_timeout_for_args(self.timeouts.command_timeout, args);
        self.runner.run_cancellable(args, timeout, &|| guard.is_cancelled())
    }

    fn run_key_command(
        &mut self,
        args: &[String],
        pressed: &[u32],
        guard: &dyn InputGuard,
    ) -> Result<(), PlatformError> {
        match self.run_command(args, guard) {
            Ok(()) => Ok(()),
            Err(RunFailure::NotStarted(err)) => Err(err),
            Err(RunFailure::Dispatched(err)) => {
                // The executor owns confirmed holds and will release them in its own unwind.
                let releases: Vec<_> = pressed
                    .iter()
                    .rev()
                    .copied()
                    .filter(|&code| self.acquire_seq_for(PendingYdotoolRelease::Key(code)).is_none())
                    .map(|code| (code, false))
                    .collect();
                if !releases.is_empty() {
                    let interrupted = guard.is_cancelled();
                    let released = self.run_immediate_cleanup(&argv_key_events(&releases)).is_ok();
                    for &(code, _) in releases.iter().rev() {
                        self.record_compensation(PendingYdotoolRelease::Key(code), released, interrupted);
                    }
                }
                Err(err)
            }
        }
    }

    fn run_immediate_cleanup(&mut self, args: &[String]) -> Result<(), PlatformError> {
        let timeout =
            ydotool_timeout_for_args(self.timeouts.release_step_timeout, args).min(self.timeouts.release_budget);
        self.runner.run_with_timeout(args, timeout)
    }

    fn record_compensation(&mut self, item: PendingYdotoolRelease, released: bool, interrupted: bool) {
        self.clear_pending_cleanup(item);
        if !released {
            let acquire_seq = self.alloc_acquire_seq();
            self.pending_cleanup.push(TrackedPendingRelease { item, interrupted, failed_attempts: 1, acquire_seq });
        }
    }

    fn clear_pending_cleanup(&mut self, item: PendingYdotoolRelease) {
        self.pending_cleanup.retain(|entry| entry.item != item);
    }

    fn note_pending_cleanup_failure(&mut self, item: PendingYdotoolRelease) {
        if let Some(entry) = self.pending_cleanup.iter_mut().find(|entry| entry.item == item) {
            entry.failed_attempts = entry.failed_attempts.saturating_add(1);
        }
    }

    fn has_exhausted_pending_cleanup(&self) -> bool {
        let limit = self.timeouts.max_release_attempts.max(1);
        self.pending_cleanup.iter().any(|entry| entry.failed_attempts >= limit)
    }

    fn build_batches(planned: Vec<PlannedReleaseItem>) -> Vec<ReleaseBatch> {
        let mut batches: Vec<ReleaseBatch> = Vec::new();
        for item in planned {
            match item.target {
                PendingYdotoolRelease::Key(code) => {
                    if let Some(ReleaseBatch::Keys { items, codes }) = batches.last_mut() {
                        items.push(item);
                        if !codes.contains(&code) {
                            codes.push(code);
                        }
                    } else {
                        batches.push(ReleaseBatch::Keys { items: vec![item], codes: vec![code] });
                    }
                }
                PendingYdotoolRelease::Button(button) => {
                    if let Some(ReleaseBatch::Buttons { items, buttons }) = batches.last_mut() {
                        items.push(item);
                        if !buttons.contains(&button) {
                            buttons.push(button);
                        }
                    } else {
                        batches.push(ReleaseBatch::Buttons { items: vec![item], buttons: vec![button] });
                    }
                }
            }
        }
        batches
    }
}

impl<R: YdotoolRunner> Drop for YdotoolDriver<R> {
    fn drop(&mut self) {
        if !self.final_teardown_completed {
            let _ = self.release_held(&[], ReleasePassKind::FinalTeardown, &|| false);
        }
    }
}

impl<R: YdotoolRunner> InputDriver for YdotoolDriver<R> {
    fn keys_follow_layout(&self) -> bool {
        false
    }

    fn move_mouse(&mut self, x: i32, y: i32, coordinate: Coordinate) -> Result<(), PlatformError> {
        self.move_mouse_cancellable(x, y, coordinate, &|| false)
    }

    fn move_mouse_cancellable(
        &mut self,
        x: i32,
        y: i32,
        coordinate: Coordinate,
        guard: &dyn InputGuard,
    ) -> Result<(), PlatformError> {
        let args = match coordinate {
            Coordinate::Abs => argv_move_abs(x, y),
            Coordinate::Rel => argv_move_rel(x, y),
        };
        self.run_command(&args, guard).map_err(RunFailure::into_error)
    }

    fn location(&self) -> Result<(i32, i32), PlatformError> {
        Err(PlatformError::Input("cursor location readback is unavailable under Wayland ydotool".into()))
    }

    fn button(&mut self, button: Button, direction: Direction) -> Result<(), PlatformError> {
        self.button_cancellable(button, direction, &|| false)
    }

    fn button_cancellable(
        &mut self,
        button: Button,
        direction: Direction,
        guard: &dyn InputGuard,
    ) -> Result<(), PlatformError> {
        let args = argv_button(button, direction)?;
        let target = PendingYdotoolRelease::Button(button);
        if direction == Direction::Release {
            self.run_immediate_cleanup(&args)?;
        } else {
            match self.run_command(&args, guard) {
                Ok(()) => {}
                Err(RunFailure::NotStarted(err)) => return Err(err),
                Err(RunFailure::Dispatched(err)) => {
                    if self.acquire_seq_for(target).is_none() {
                        let interrupted = guard.is_cancelled();
                        let released = self.run_immediate_cleanup(&argv_button(button, Direction::Release)?).is_ok();
                        self.record_compensation(target, released, interrupted);
                    }
                    return Err(err);
                }
            }
        }
        self.clear_pending_cleanup(target);
        if direction == Direction::Press {
            let seq = self.alloc_acquire_seq();
            self.record_acquired_order(target, seq);
        } else {
            self.clear_acquired_order(target);
        }
        Ok(())
    }

    fn scroll(&mut self, length: i32, axis: Axis) -> Result<(), PlatformError> {
        self.scroll_cancellable(length, axis, &|| false)
    }

    fn scroll_cancellable(&mut self, length: i32, axis: Axis, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        let tick = length.signum();
        // Linux REL_WHEEL is positive for scroll-up, opposite to Skydive. REL_HWHEEL matches.
        let args = match axis {
            Axis::Vertical => argv_scroll(0, -tick),
            Axis::Horizontal => argv_scroll(tick, 0),
        };
        for _ in 0..length.unsigned_abs() {
            self.run_command(&args, guard).map_err(RunFailure::into_error)?;
        }
        Ok(())
    }

    fn validate_text(&self, text: &str) -> Result<(), PlatformError> {
        validate_ydotool_text(text)?;
        if self.shift_held || self.has_uncertain_key_hold(Key::Shift) {
            return Err(PlatformError::Input(
                "cannot run ydotool text while Shift is held (ydotool type releases Shift and cannot verify active Shift/CapsLock case); release Shift first".into(),
            ));
        }
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<(), PlatformError> {
        self.text_cancellable(text, &|| false)
    }

    fn text_cancellable(&mut self, text: &str, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        guard.check_cancelled()?;
        if text.is_empty() {
            return Ok(());
        }
        self.validate_text(text)?;
        for step in plan_ydotool_text(text)? {
            self.run_key_command(&step.args, &step.pressed, guard)?;
        }
        Ok(())
    }

    fn key(&mut self, key: Key, direction: Direction) -> Result<(), PlatformError> {
        self.key_cancellable(key, direction, &|| false)
    }

    fn key_cancellable(&mut self, key: Key, direction: Direction, guard: &dyn InputGuard) -> Result<(), PlatformError> {
        let mapped = evdev_for_key(key)?;
        let target = PendingYdotoolRelease::Key(mapped.code);
        match direction {
            Direction::Press => {
                if mapped.needs_shift && !self.shift_held {
                    return Err(PlatformError::Input(format!(
                        "cannot hold shifted key {key:?} directly on ydotool; hold 'shift' separately"
                    )));
                }
                self.run_key_command(&argv_key_events(&[(mapped.code, true)]), &[mapped.code], guard)?;
                let seq = self.alloc_acquire_seq();
                self.record_acquired_order(target, seq);
            }
            Direction::Release => {
                self.run_immediate_cleanup(&argv_key_events(&[(mapped.code, false)]))?;
                self.clear_acquired_order(target);
            }
            Direction::Click => {
                let pressed: &[u32] =
                    if mapped.needs_shift && !self.shift_held { &[KEY_LEFTSHIFT, mapped.code] } else { &[mapped.code] };
                let events: Vec<_> = pressed
                    .iter()
                    .map(|&code| (code, true))
                    .chain(pressed.iter().rev().map(|&code| (code, false)))
                    .collect();
                self.run_key_command(&argv_key_events(&events), pressed, guard)?;
                self.clear_acquired_order(target);
            }
        }
        self.clear_pending_cleanup(target);
        if mapped.code == KEY_LEFTSHIFT {
            self.shift_held = direction == Direction::Press;
        }
        Ok(())
    }

    fn supports_split_key_click(&self, key: Key) -> bool {
        match evdev_for_key(key) {
            Ok(mapped) => !mapped.needs_shift,
            Err(_) => true,
        }
    }

    fn supports_native_relative_move(&self) -> bool {
        true
    }

    fn drag_uses_relative_segment(&self) -> bool {
        true
    }

    fn max_release_attempts(&self) -> Option<u8> {
        Some(self.timeouts.max_release_attempts)
    }

    fn has_uncertain_button_hold(&self) -> bool {
        self.pending_cleanup.iter().any(|entry| matches!(entry.item, PendingYdotoolRelease::Button(_)))
    }

    fn has_uncertain_key_hold(&self, key: Key) -> bool {
        let Ok(mapped) = evdev_for_key(key) else {
            return false;
        };
        self.pending_cleanup.iter().any(|entry| entry.item == PendingYdotoolRelease::Key(mapped.code))
    }

    fn has_any_uncertain_hold(&self) -> bool {
        !self.pending_cleanup.is_empty()
    }

    fn has_any_uncertain_modifier_hold(&self) -> bool {
        self.pending_cleanup.iter().any(|entry| {
            matches!(
                entry.item,
                PendingYdotoolRelease::Key(KEY_LEFTSHIFT | KEY_LEFTCTRL | KEY_LEFTALT | KEY_LEFTMETA | KEY_CAPSLOCK)
            )
        })
    }

    fn release_clears_hold(&self, released: HeldInput, tracked: HeldInput) -> bool {
        match (released, tracked) {
            (HeldInput::Button(a), HeldInput::Button(b)) => a == b,
            (HeldInput::Key(a), HeldInput::Key(b)) => {
                a == b
                    || matches!(
                        (evdev_for_key(a), evdev_for_key(b)),
                        (Ok(ma), Ok(mb)) if ma.code == mb.code
                    )
            }
            _ => false,
        }
    }

    fn can_reuse_physical_key_hold(&self, key: Key) -> bool {
        match evdev_for_key(key) {
            Ok(mapped) => !mapped.needs_shift || self.shift_held,
            Err(_) => false,
        }
    }

    fn release_held(
        &mut self,
        items: &[(HeldInput, Option<u8>)],
        pass_kind: ReleasePassKind,
        desktop_paused: &dyn Fn() -> bool,
    ) -> ReleaseOutcome {
        if pass_kind == ReleasePassKind::FinalTeardown {
            self.final_teardown_completed = true;
        }
        let mut outcome = ReleaseOutcome::default();
        let mut planned: Vec<PlannedReleaseItem> = Vec::with_capacity(items.len() + self.pending_cleanup.len());
        let limit = self.timeouts.max_release_attempts.max(1);

        // Preserve caller-supplied LIFO order as fallback when an item has no recorded acquire_seq.
        // Exhausted items (`remaining_attempts == Some(0)`) are skipped for dispatch and retained
        // in `items` solely so confirmed physical key/button releases clear matching aliases.
        for (idx, &(item, remaining_attempts)) in items.iter().enumerate() {
            if remaining_attempts == Some(0) {
                continue;
            }
            let fallback_seq = (items.len().saturating_sub(idx)) as u64;
            match item {
                HeldInput::Key(key) => match evdev_for_key(key) {
                    Ok(mapped) => {
                        let target = PendingYdotoolRelease::Key(mapped.code);
                        let mut seq = self.acquire_seq_for(target).unwrap_or(fallback_seq);
                        if let Some(pending) = self.pending_cleanup.iter().find(|entry| entry.item == target) {
                            seq = seq.max(pending.acquire_seq);
                        }
                        planned.push(PlannedReleaseItem {
                            held_input: Some(item),
                            target,
                            remaining_attempts,
                            acquire_seq: seq,
                        });
                    }
                    Err(err) => {
                        outcome.failed_attempts.push((item, 1));
                        if outcome.first_error.is_none() {
                            outcome.first_error = Some(err);
                        }
                    }
                },
                HeldInput::Button(button) => match argv_button(button, Direction::Release) {
                    Ok(_) => {
                        let target = PendingYdotoolRelease::Button(button);
                        let mut seq = self.acquire_seq_for(target).unwrap_or(fallback_seq);
                        if let Some(pending) = self.pending_cleanup.iter().find(|entry| entry.item == target) {
                            seq = seq.max(pending.acquire_seq);
                        }
                        planned.push(PlannedReleaseItem {
                            held_input: Some(item),
                            target,
                            remaining_attempts,
                            acquire_seq: seq,
                        });
                    }
                    Err(err) => {
                        outcome.failed_attempts.push((item, 1));
                        if outcome.first_error.is_none() {
                            outcome.first_error = Some(err);
                        }
                    }
                },
            }
        }

        // Merge eligible driver-side uncertain holds that are not already covered by `planned`,
        // preserving combined LIFO acquisition order across both sources.
        let pending_snapshot = self.pending_cleanup.clone();
        for entry in pending_snapshot {
            if entry.failed_attempts >= limit {
                continue;
            }
            if planned.iter().any(|p| p.target == entry.item) {
                continue;
            }
            if let PendingYdotoolRelease::Button(button) = entry.item
                && let Err(err) = argv_button(button, Direction::Release)
            {
                self.clear_pending_cleanup(entry.item);
                if outcome.first_error.is_none() {
                    outcome.first_error = Some(err);
                }
                continue;
            }
            planned.push(PlannedReleaseItem {
                held_input: None,
                target: entry.item,
                remaining_attempts: Some(limit.saturating_sub(entry.failed_attempts)),
                acquire_seq: entry.acquire_seq,
            });
        }

        if planned.is_empty() {
            if outcome.first_error.is_none() && self.has_exhausted_pending_cleanup() {
                outcome.first_error =
                    Some(PlatformError::Input("pending ydotool release(s) remain unreleased after retry limit".into()));
            }
            return outcome;
        }

        // Sort descending by acquisition sequence so the most recently pressed confirmed or
        // uncertain hold releases first (LIFO).
        planned.sort_by_key(|item| std::cmp::Reverse(item.acquire_seq));

        let deadline = Instant::now() + self.timeouts.release_budget;
        let mut failed_counts: Vec<(HeldInput, u8)> = Vec::new();
        let mut confirmed_targets: Vec<PendingYdotoolRelease> = Vec::new();

        loop {
            let batches = Self::build_batches(std::mem::take(&mut planned));
            if batches.is_empty() {
                break;
            }

            let mut any_dispatched = false;
            let mut budget_exhausted = false;
            let mut still_pending: Vec<PlannedReleaseItem> = Vec::new();

            for batch in batches {
                if desktop_paused() {
                    outcome.desktop_paused = true;
                    break;
                }
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    budget_exhausted = true;
                    if outcome.first_error.is_none() {
                        outcome.first_error = Some(PlatformError::Input(format!(
                            "ydotool release cleanup exceeded {}ms budget",
                            self.timeouts.release_budget.as_millis()
                        )));
                    }
                    // Budget-skipped items were never dispatched; do not charge them a failure.
                    break;
                }

                let args = match &batch {
                    ReleaseBatch::Keys { codes, .. } => {
                        let events: Vec<(u32, bool)> = codes.iter().map(|&c| (c, false)).collect();
                        argv_key_events(&events)
                    }
                    ReleaseBatch::Buttons { buttons, .. } => {
                        let events: Vec<(Button, Direction)> =
                            buttons.iter().map(|&b| (b, Direction::Release)).collect();
                        match argv_button_events(&events) {
                            Ok(args) => args,
                            Err(err) => {
                                if outcome.first_error.is_none() {
                                    outcome.first_error = Some(err);
                                }
                                continue;
                            }
                        }
                    }
                };

                let step_timeout = ydotool_timeout_for_args(self.timeouts.release_step_timeout, &args).min(remaining);
                any_dispatched = true;
                match self.runner.run_with_timeout(&args, step_timeout) {
                    Ok(()) => {
                        let batch_items = match batch {
                            ReleaseBatch::Keys { items, .. } | ReleaseBatch::Buttons { items, .. } => items,
                        };
                        for item in batch_items {
                            if let Some(hi) = item.held_input {
                                if !outcome.released.contains(&hi) {
                                    outcome.released.push(hi);
                                }
                                failed_counts.retain(|(recorded, _)| *recorded != hi);
                            }
                            if !confirmed_targets.contains(&item.target) {
                                confirmed_targets.push(item.target);
                            }
                            self.clear_acquired_order(item.target);
                            self.clear_pending_cleanup(item.target);
                            if item.target == PendingYdotoolRelease::Key(KEY_LEFTSHIFT) {
                                self.shift_held = false;
                            }
                        }
                    }
                    Err(err) => {
                        warn!("Failed to release ydotool input batch {:?}: {err}", args);
                        if outcome.first_error.is_none() {
                            outcome.first_error = Some(err);
                        }
                        let batch_items = match batch {
                            ReleaseBatch::Keys { items, .. } | ReleaseBatch::Buttons { items, .. } => items,
                        };
                        for mut item in batch_items {
                            if let Some(hi) = item.held_input {
                                if let Some((_, count)) = failed_counts.iter_mut().find(|(recorded, _)| *recorded == hi)
                                {
                                    *count = count.saturating_add(1);
                                } else {
                                    failed_counts.push((hi, 1));
                                }
                            }
                            self.note_pending_cleanup_failure(item.target);
                            if let Some(rem) = item.remaining_attempts.as_mut() {
                                *rem = rem.saturating_sub(1);
                            }
                            if item.remaining_attempts != Some(0) {
                                still_pending.push(item);
                            }
                        }
                    }
                }
            }

            let can_retry_in_teardown = pass_kind == ReleasePassKind::FinalTeardown
                && !outcome.desktop_paused
                && !budget_exhausted
                && any_dispatched
                && !still_pending.is_empty()
                && !deadline.saturating_duration_since(Instant::now()).is_zero();
            if can_retry_in_teardown {
                planned = still_pending;
                continue;
            }

            if pass_kind == ReleasePassKind::FinalTeardown
                && !outcome.desktop_paused
                && !budget_exhausted
                && still_pending.is_empty()
                && failed_counts.is_empty()
                && !self.has_exhausted_pending_cleanup()
            {
                outcome.first_error = None;
            }
            break;
        }

        // Reconcile confirmed physical releases against every tracked hold (including exhausted
        // aliases that share an evdev keycode, such as `=` and `+` on `KEY_EQUAL`).
        for &(held_input, _) in items {
            let target = match held_input {
                HeldInput::Key(key) => evdev_for_key(key).ok().map(|mapped| PendingYdotoolRelease::Key(mapped.code)),
                HeldInput::Button(button) => Some(PendingYdotoolRelease::Button(button)),
            };
            if let Some(target) = target
                && confirmed_targets.contains(&target)
                && !outcome.released.contains(&held_input)
            {
                outcome.released.push(held_input);
            }
        }

        for (hi, count) in failed_counts {
            if !outcome.released.contains(&hi) {
                outcome.failed_attempts.push((hi, count));
            }
        }
        if outcome.first_error.is_none() && self.has_exhausted_pending_cleanup() {
            outcome.first_error =
                Some(PlatformError::Input("pending ydotool release(s) remain unreleased after retry limit".into()));
        }

        outcome
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, parse_dsl_line};

    use super::*;
    use crate::input::{CoordMode, DesktopCommandExecutor, DriverFactory, ExecutorConfig, InputBackendKind};
    use crate::overlay::OverlayState;

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct RecordedAttempt {
        args: Vec<String>,
        timeout: Duration,
        succeeded: bool,
    }

    #[derive(Default)]
    struct MockYdotoolState {
        invocations: Vec<Vec<String>>,
        attempts: Vec<RecordedAttempt>,
        fail_on_prefix: Option<(Vec<String>, String)>,
        fail_all: Option<String>,
        call_delay: Duration,
        release_delay: Option<Duration>,
        cancel_during: Option<(usize, tokio::sync::watch::Sender<bool>)>,
        cancel_after: Option<(usize, tokio::sync::watch::Sender<bool>)>,
    }

    impl MockYdotoolState {
        fn is_release_args(args: &[String]) -> bool {
            match args.first().map(String::as_str) {
                Some("key") => {
                    let pos = positional_args_after_double_dash(args);
                    !pos.is_empty() && pos.iter().all(|tok| tok.ends_with(":0"))
                }
                Some("click") => {
                    let pos = positional_args_after_double_dash(args);
                    !pos.is_empty() && pos.iter().all(|tok| tok.starts_with("0x8"))
                }
                _ => false,
            }
        }

        fn release_attempts(&self) -> Vec<RecordedAttempt> {
            self.attempts.iter().filter(|a| Self::is_release_args(&a.args)).cloned().collect()
        }
    }

    struct MockYdotoolRunner {
        state: Arc<Mutex<MockYdotoolState>>,
    }

    impl YdotoolRunner for MockYdotoolRunner {
        fn run_cancellable(
            &mut self,
            args: &[String],
            timeout: Duration,
            is_cancelled: &dyn Fn() -> bool,
        ) -> Result<(), RunFailure> {
            is_cancelled.check_cancelled().map_err(RunFailure::NotStarted)?;
            self.run_mock(args, timeout, is_cancelled).map_err(RunFailure::Dispatched)
        }
    }

    impl MockYdotoolRunner {
        fn run_mock(
            &mut self,
            args: &[String],
            timeout: Duration,
            is_cancelled: &dyn Fn() -> bool,
        ) -> Result<(), PlatformError> {
            let delay = {
                let st = self.state.lock().unwrap();
                if MockYdotoolState::is_release_args(args) {
                    st.release_delay.unwrap_or(st.call_delay)
                } else {
                    st.call_delay
                }
            };
            if !delay.is_zero() {
                std::thread::sleep(delay.min(timeout));
            }
            let mut st = self.state.lock().unwrap();
            if let Some((at, sender)) = &st.cancel_during
                && *at == st.attempts.len() + 1
            {
                sender.send_replace(true);
            }
            if let Err(err) = is_cancelled.check_cancelled() {
                st.attempts.push(RecordedAttempt { args: args.to_vec(), timeout, succeeded: false });
                return Err(err);
            }
            if delay > timeout {
                st.attempts.push(RecordedAttempt { args: args.to_vec(), timeout, succeeded: false });
                return Err(PlatformError::Input(format!("ydotool timed out after {}ms", timeout.as_millis())));
            }
            if let Some(msg) = &st.fail_all {
                let msg = msg.clone();
                st.attempts.push(RecordedAttempt { args: args.to_vec(), timeout, succeeded: false });
                return Err(PlatformError::Input(msg));
            }
            if let Some((prefix, msg)) = &st.fail_on_prefix
                && args.starts_with(prefix)
            {
                let msg = msg.clone();
                st.fail_on_prefix = None;
                st.attempts.push(RecordedAttempt { args: args.to_vec(), timeout, succeeded: false });
                return Err(PlatformError::Input(msg));
            }
            st.attempts.push(RecordedAttempt { args: args.to_vec(), timeout, succeeded: true });
            st.invocations.push(args.to_vec());
            if let Some((at, sender)) = &st.cancel_after
                && *at == st.attempts.len()
            {
                sender.send_replace(true);
            }
            Ok(())
        }
    }

    fn ydotool_executor_with_timeouts(
        display: DisplayInfo,
        timeouts: YdotoolTimeouts,
    ) -> (DesktopCommandExecutor, Arc<Mutex<MockYdotoolState>>) {
        let state = Arc::new(Mutex::new(MockYdotoolState::default()));
        let state_clone = Arc::clone(&state);
        let factory: DriverFactory = Box::new(move |_| {
            Ok((
                Box::new(YdotoolDriver::with_runner_and_timeouts(MockYdotoolRunner { state: state_clone }, timeouts))
                    as Box<dyn InputDriver>,
                CoordMode::WaylandYdotoolPhysical,
            ))
        });
        let exec = DesktopCommandExecutor::new_with_driver_factory(
            ExecutorConfig {
                dry_run: false,
                display,
                ghost: None,
                force_backend: Some(InputBackendKind::LinuxYdotool),
                privacy: None,
            },
            Arc::new(OverlayState::new()),
            factory,
            CoordMode::WaylandYdotoolPhysical,
        )
        .unwrap();
        (exec, state)
    }

    fn ydotool_executor(display: DisplayInfo) -> (DesktopCommandExecutor, Arc<Mutex<MockYdotoolState>>) {
        ydotool_executor_with_timeouts(display, YdotoolTimeouts::default())
    }

    fn hidpi_origin_display() -> DisplayInfo {
        DisplayInfo {
            id: 1,
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 2.0,
            is_primary: true,
        }
    }

    #[test]
    fn argv_builders_terminate_flags_with_double_dash_and_avoid_backslash_escapes() {
        assert_eq!(argv_move_abs(-100, -50), ["mousemove", "--absolute", "--", "-100", "-50"]);
        assert_eq!(argv_move_rel(-40, -25), ["mousemove", "--", "-40", "-25"]);
        assert_eq!(argv_scroll(-2, 3), ["mousemove", "--wheel", "--", "-2", "3"]);
        assert_eq!(argv_text("--help").unwrap(), ["type", "--", "--help"]);
        assert_eq!(argv_text("-x -y --absolute").unwrap(), ["type", "--", "-x -y --absolute"]);
        assert!(argv_text("abc\0def").is_err());

        // Literal `A\tB` emits backslash via evdev keycode 43 instead of letting ydotool unescape `\t` to Tab.
        assert_eq!(
            plan_ydotool_text("A\\tB").unwrap().into_iter().map(|step| step.args).collect::<Vec<_>>(),
            vec![vec!["type", "--", "A"], vec!["key", "--", "43:1", "43:0"], vec!["type", "--", "tB"],]
        );
        assert_eq!(
            plan_ydotool_text("a\tb\nc").unwrap().into_iter().map(|step| step.args).collect::<Vec<_>>(),
            vec![
                vec!["type", "--", "a"],
                vec!["key", "--", "15:1", "15:0"],
                vec!["type", "--", "b"],
                vec!["key", "--", "28:1", "28:0"],
                vec!["type", "--", "c"],
            ]
        );
        // Non-ASCII text is rejected cleanly rather than silently corrupted.
        assert!(plan_ydotool_text("café").is_err());

        assert_eq!(argv_button(Button::Left, Direction::Press).unwrap(), ["click", "--", "0x40"]);
        assert_eq!(argv_button(Button::Left, Direction::Release).unwrap(), ["click", "--", "0x80"]);
        assert_eq!(argv_button(Button::Left, Direction::Click).unwrap(), ["click", "--", "0xC0"]);
        assert_eq!(argv_button(Button::Right, Direction::Press).unwrap(), ["click", "--", "0x41"]);
        assert_eq!(argv_button(Button::Middle, Direction::Release).unwrap(), ["click", "--", "0x82"]);
        assert_eq!(
            argv_key_events(&[(42, true), (30, true), (30, false), (42, false)]),
            ["key", "--", "42:1", "30:1", "30:0", "42:0"]
        );
    }

    #[test]
    fn hidpi_and_geometry_mapping_scales_origin_display_and_rejects_ambiguous_mixed_scale_offset() {
        // Scale 2.0 on 1920x1080 @ (0, 0) -> physical 3840x2160 @ (0, 0)
        let d2 = hidpi_origin_display();
        assert_eq!(resolve_ydotool_point(&d2, 0.0, 0.0).unwrap(), (0, 0));
        assert_eq!(resolve_ydotool_point(&d2, 0.5, 0.5).unwrap(), (1920, 1080));
        assert_eq!(resolve_ydotool_point(&d2, 1.0, 1.0).unwrap(), (3839, 2159));
        assert_eq!(resolve_ydotool_point(&d2, 200.0, 300.0).unwrap(), (400, 600));
        assert_eq!(resolve_ydotool_relative(&d2, -15.0, 20.0).unwrap(), (-30, 40));

        // Unscaled display at negative origin (-1920, 0) maps cleanly.
        let d_unscaled_neg = DisplayInfo {
            id: 2,
            name: "HDMI-1".into(),
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: false,
        };
        assert_eq!(resolve_ydotool_point(&d_unscaled_neg, 0.0, 0.0).unwrap(), (-1920, 0));
        assert_eq!(resolve_ydotool_point(&d_unscaled_neg, 100.0, 200.0).unwrap(), (-1820, 200));

        // Scaled display with non-zero origin is rejected to avoid landing clicks on the wrong
        // monitor in mixed-DPI layouts.
        let mut d_scaled_offset = d_unscaled_neg.clone();
        d_scaled_offset.scale_factor = 1.5;
        assert!(resolve_ydotool_point(&d_scaled_offset, 100.0, 200.0).is_err());
        assert_eq!(resolve_ydotool_relative(&d_scaled_offset, 10.0, -20.0).unwrap(), (15, -30));

        // Invalid scale falls back to 1.0; zero-dimension display or non-finite coords error.
        let mut bad_scale = d_unscaled_neg;
        bad_scale.scale_factor = f32::NAN;
        assert_eq!(resolve_ydotool_point(&bad_scale, 200.0, 300.0).unwrap(), (-1720, 300));

        let mut zero_dim = d2;
        zero_dim.width = 0;
        assert!(resolve_ydotool_point(&zero_dim, 10.0, 10.0).is_err());
        assert!(resolve_ydotool_point(&bad_scale, f64::NAN, 10.0).is_err());
        assert!(resolve_ydotool_relative(&bad_scale, f64::INFINITY, 0.0).is_err());
    }

    #[test]
    fn socket_candidates_respect_explicit_override_and_fallback_order() {
        let explicit =
            ydotool_socket_candidates(Some(OsStr::new("/custom/yd.sock")), Some(OsStr::new("/run/user/1000")));
        assert_eq!(explicit, vec![PathBuf::from("/custom/yd.sock")]);

        let with_xdg = ydotool_socket_candidates(None, Some(OsStr::new("/run/user/1000")));
        assert_eq!(
            with_xdg,
            vec![PathBuf::from("/run/user/1000/.ydotool_socket"), PathBuf::from("/tmp/.ydotool_socket")]
        );

        let empty_override = ydotool_socket_candidates(Some(OsStr::new("")), Some(OsStr::new("/run/user/1000")));
        assert_eq!(empty_override, with_xdg);

        let fallback_only = ydotool_socket_candidates(None, None);
        assert_eq!(fallback_only, vec![PathBuf::from("/tmp/.ydotool_socket")]);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn socket_probe_verifies_dgram_and_stream_listeners_and_rejects_stale_or_missing_sockets() {
        use std::os::unix::net::{UnixDatagram, UnixListener};

        let dir = std::env::temp_dir().join(format!(
            "opendyv-ydotool-probe-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Modern ydotoold 1.x binds AF_UNIX / SOCK_DGRAM.
        let dgram_sock = dir.join(".ydotool_socket");
        let dgram = UnixDatagram::bind(&dgram_sock).unwrap();
        let found = find_reachable_ydotoold_socket_from(None, Some(dir.as_os_str()), Duration::from_millis(200));
        assert_eq!(found, Some(dgram_sock.clone()));

        // Explicit $YDOTOOL_SOCKET pointing to a missing path does NOT fall back to XDG_RUNTIME_DIR.
        let missing = dir.join("missing.sock");
        let not_found = find_reachable_ydotoold_socket_from(
            Some(missing.as_os_str()),
            Some(dir.as_os_str()),
            Duration::from_millis(200),
        );
        assert_eq!(not_found, None);

        // Stale datagram socket file (bound socket dropped without unlinking) is rejected.
        drop(dgram);
        assert!(dgram_sock.exists(), "socket file remains on disk as stale entry");
        // A concurrent fork can keep the descriptor open until exec closes it.
        let deadline = Instant::now() + Duration::from_secs(1);
        while probe_unix_socket_reachable(&dgram_sock, Duration::from_millis(200)) {
            assert!(Instant::now() < deadline, "stale datagram socket stayed reachable");
            std::thread::sleep(YDOTOOL_POLL_INTERVAL);
        }

        // 2. Legacy ydotoold 0.1.x binds AF_UNIX / SOCK_STREAM; reject it at non-default paths
        // because legacy ydotool 0.1.8 hard-codes `/tmp/.ydotool_socket` and ignores `$YDOTOOL_SOCKET`.
        let stream_sock = dir.join("legacy.sock");
        let listener = UnixListener::bind(&stream_sock).unwrap();
        assert!(!probe_unix_socket_reachable(&stream_sock, Duration::from_millis(200)));
        drop(listener);

        let _ = std::fs::remove_dir_all(&dir);
    }

    async fn assert_interrupted(cmd: CommandBody, step: usize, in_flight: bool, mut expected: Vec<Vec<String>>) {
        let (exec, state) = ydotool_executor(hidpi_origin_display());
        let (sender, receiver) = tokio::sync::watch::channel(false);
        if in_flight {
            state.lock().unwrap().cancel_during = Some((step, sender));
        } else {
            state.lock().unwrap().cancel_after = Some((step, sender));
        }
        let result = exec.execute_cancellable("cancel", &cmd, Some(&receiver)).await;
        assert!(!result.ok);
        assert!(result.error.unwrap().contains("cancelled"));
        assert!(exec.execute("next", &parse_dsl_line("type ok").unwrap()).await.ok);
        exec.release_all().await.unwrap();
        drop(exec);
        expected.push(argv_text("ok").unwrap());
        let attempts = state.lock().unwrap().attempts.clone();
        assert_eq!(attempts.iter().map(|a| a.args.clone()).collect::<Vec<_>>(), expected);
        for (idx, attempt) in attempts.iter().enumerate() {
            assert_eq!(attempt.succeeded, !(in_flight && idx + 1 == step), "{attempt:?}");
        }
    }

    #[tokio::test]
    async fn cancelled_drag_releases_once_after_press_or_during_motion() {
        let mut cmd = CommandBody::empty(CommandKind::Drag);
        cmd.from = Some(CommandPoint { x: 10.0, y: 20.0 });
        cmd.to = Some(CommandPoint { x: 40.0, y: 60.0 });
        let down = argv_button(Button::Left, Direction::Press).unwrap();
        let up = argv_button(Button::Left, Direction::Release).unwrap();
        let prefix = vec![argv_move_abs(20, 40), down, up];
        assert_interrupted(cmd.clone(), 2, false, prefix.clone()).await;
        assert_interrupted(cmd.clone(), 2, true, prefix.clone()).await;
        let mut moving = prefix;
        moving.insert(2, argv_move_rel(60, 80));
        assert_interrupted(cmd, 3, true, moving).await;
    }

    #[tokio::test]
    async fn cancelled_multi_click_stops_after_first_release() {
        let mut cmd = CommandBody::empty(CommandKind::Click);
        cmd.action = Some("triple".into());
        assert_interrupted(
            cmd,
            1,
            false,
            vec![
                argv_button(Button::Left, Direction::Press).unwrap(),
                argv_button(Button::Left, Direction::Release).unwrap(),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn cancelled_scroll_stops_inside_chunk_and_skips_second_axis() {
        assert_interrupted(parse_dsl_line("scroll -1200,240").unwrap(), 2, false, vec![argv_scroll(0, 1); 2]).await;
        assert_interrupted(parse_dsl_line("scroll 0,-360").unwrap(), 2, true, vec![argv_scroll(-1, 0); 2]).await;
    }

    #[tokio::test]
    async fn cancelled_text_stops_between_controls_and_releases_only_the_interrupted_step() {
        let mut cmd = CommandBody::empty(CommandKind::Text);
        cmd.text = Some("ab\tC\\d\nextralong".into());
        let prefix = vec![argv_text("ab").unwrap(), argv_key_events(&[(KEY_TAB, true), (KEY_TAB, false)])];
        assert_interrupted(cmd.clone(), 2, false, prefix.clone()).await;
        let mut interrupted = prefix.clone();
        interrupted.push(argv_key_events(&[(KEY_TAB, false)]));
        assert_interrupted(cmd.clone(), 2, true, interrupted).await;
        let mut through_slash = prefix;
        through_slash
            .extend([argv_text("C").unwrap(), argv_key_events(&[(KEY_BACKSLASH, true), (KEY_BACKSLASH, false)])]);
        assert_interrupted(cmd, 4, false, through_slash).await;
    }

    #[tokio::test]
    async fn cancelled_typing_releases_distinct_keys_and_temporary_shift() {
        let mut cmd = CommandBody::empty(CommandKind::Text);
        cmd.text = Some("Aa+\nmore".into());
        assert_interrupted(
            cmd,
            1,
            true,
            vec![argv_text("Aa+").unwrap(), argv_key_events(&[(13, false), (30, false), (KEY_LEFTSHIFT, false)])],
        )
        .await;
    }

    #[tokio::test]
    async fn cancelled_hotkey_releases_the_interrupted_key_then_modifiers() {
        assert_interrupted(
            parse_dsl_line("hotkey ctrl+plus").unwrap(),
            2,
            true,
            vec![
                argv_key_events(&[(29, true)]),
                argv_key_events(&[(42, true), (13, true), (13, false), (42, false)]),
                argv_key_events(&[(13, false), (42, false)]),
                argv_key_events(&[(29, false)]),
            ],
        )
        .await;
        assert_interrupted(
            parse_dsl_line("hotkey shift+a").unwrap(),
            2,
            true,
            vec![
                argv_key_events(&[(42, true)]),
                argv_key_events(&[(30, true)]),
                argv_key_events(&[(30, false)]),
                argv_key_events(&[(42, false)]),
            ],
        )
        .await;
    }

    #[tokio::test]
    async fn cancelled_repeat_press_leaves_confirmed_hold_for_executor_cleanup() {
        for (line, down, up) in [
            (
                "hold left",
                argv_button(Button::Left, Direction::Press).unwrap(),
                argv_button(Button::Left, Direction::Release).unwrap(),
            ),
            ("hold shift", argv_key_events(&[(42, true)]), argv_key_events(&[(42, false)])),
        ] {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            let cmd = parse_dsl_line(line).unwrap();
            assert!(exec.execute("hold", &cmd).await.ok);
            let (sender, receiver) = tokio::sync::watch::channel(false);
            state.lock().unwrap().cancel_during = Some((2, sender));
            let result = exec.execute_cancellable("repeat", &cmd, Some(&receiver)).await;
            assert!(result.error.unwrap().contains("cancelled"));
            assert!(exec.execute("next", &parse_dsl_line("type ok").unwrap()).await.ok);
            drop(exec);
            let attempts = state.lock().unwrap().attempts.clone();
            assert_eq!(
                attempts.into_iter().map(|a| a.args).collect::<Vec<_>>(),
                [down.clone(), down, up, argv_text("ok").unwrap()]
            );
        }
    }

    #[test]
    fn cancellation_before_dispatch_sends_no_compensation_and_releases_are_unconditional() {
        let state = Arc::new(Mutex::new(MockYdotoolState::default()));
        let mut driver = YdotoolDriver::with_runner(MockYdotoolRunner { state: state.clone() });
        assert!(driver.button_cancellable(Button::Right, Direction::Press, &|| true).is_err());
        assert!(driver.key_cancellable(Key::Shift, Direction::Press, &|| true).is_err());
        assert!(driver.text_cancellable("A", &|| true).is_err());
        assert!(state.lock().unwrap().attempts.is_empty());
        driver.key(Key::Shift, Direction::Press).unwrap();
        driver.button(Button::Right, Direction::Press).unwrap();
        driver.button_cancellable(Button::Right, Direction::Release, &|| true).unwrap();
        driver.key_cancellable(Key::Shift, Direction::Release, &|| true).unwrap();
        assert!(driver.acquired_order.is_empty());
        assert!(!driver.shift_held);
        assert_eq!(
            state.lock().unwrap().invocations,
            [
                argv_key_events(&[(42, true)]),
                argv_button(Button::Right, Direction::Press).unwrap(),
                argv_button(Button::Right, Direction::Release).unwrap(),
                argv_key_events(&[(42, false)]),
            ]
        );
    }

    #[tokio::test]
    async fn cancelled_typing_blocks_further_input_if_both_releases_fail() {
        let (exec, state) = ydotool_executor(hidpi_origin_display());
        let (sender, receiver) = tokio::sync::watch::channel(false);
        {
            let mut st = state.lock().unwrap();
            st.cancel_during = Some((1, sender));
            st.fail_all = Some("daemon down".into());
        }
        let cmd = parse_dsl_line("type a").unwrap();
        let result = exec.execute_cancellable("cancel", &cmd, Some(&receiver)).await;
        assert!(result.error.unwrap().contains("cancelled"));
        state.lock().unwrap().fail_all = None;

        for line in ["type ok", "press delete", "move 10,20", "click", "scroll 240"] {
            let result = exec.execute(line, &parse_dsl_line(line).unwrap()).await;
            assert!(!result.ok, "{line} ran with an unresolved key");
        }
        assert!(exec.release_all().await.is_err());
        drop(exec);
        let attempts = state.lock().unwrap().attempts.clone();
        assert_eq!(attempts.len(), 3);
        assert_eq!(attempts[0].args, argv_text("a").unwrap());
        assert!(attempts[1..].iter().all(|a| a.args == ["key", "--", "30:0"] && !a.succeeded));
    }

    #[test]
    fn an_unconfirmed_ordinary_key_release_counts_as_an_uncertain_hold() {
        let (sender, receiver) = tokio::sync::watch::channel(false);
        let state = Arc::new(Mutex::new(MockYdotoolState {
            cancel_during: Some((1, sender)),
            fail_on_prefix: Some((argv_key_events(&[(30, false)]), "transient".into())),
            ..Default::default()
        }));
        let mut driver =
            YdotoolDriver::with_runner_and_timeouts(MockYdotoolRunner { state }, YdotoolTimeouts::default());
        assert!(driver.key_cancellable(Key::Unicode('a'), Direction::Click, &|| *receiver.borrow()).is_err());
        assert!(driver.has_uncertain_key_hold(Key::Unicode('a')));
        assert!(!driver.has_uncertain_button_hold() && !driver.has_any_uncertain_modifier_hold());
        assert!(driver.has_any_uncertain_hold());
        let outcome = driver.release_held(&[], ReleasePassKind::Standard, &|| false);
        assert!(outcome.first_error.is_none());
        assert!(!driver.has_any_uncertain_hold());
    }

    #[test]
    fn interrupted_shifted_click_retries_failed_compensation_in_order_within_budget() {
        let (sender, receiver) = tokio::sync::watch::channel(false);
        let releases = argv_key_events(&[(13, false), (42, false)]);
        let state = Arc::new(Mutex::new(MockYdotoolState {
            cancel_during: Some((2, sender)),
            fail_on_prefix: Some((releases.clone(), "transient".into())),
            ..Default::default()
        }));
        let budget = Duration::from_millis(90);
        let mut driver = YdotoolDriver::with_runner_and_timeouts(
            MockYdotoolRunner { state: state.clone() },
            YdotoolTimeouts { release_budget: budget, ..Default::default() },
        );
        driver.button(Button::Left, Direction::Press).unwrap();
        let err = driver.key_cancellable(Key::Unicode('+'), Direction::Click, &|| *receiver.borrow()).unwrap_err();
        assert!(err.to_string().contains("cancelled"));
        assert!(driver.has_uncertain_key_hold(Key::Unicode('=')));
        assert!(driver.has_any_uncertain_modifier_hold());
        assert!(driver.text("blocked").is_err());
        assert!(driver.scroll(1, Axis::Vertical).is_err());
        assert_eq!(driver.pending_cleanup.len(), 2);
        assert!(driver.pending_cleanup.iter().all(|entry| entry.failed_attempts == 1));
        let held = HeldInput::Button(Button::Left);
        let outcome = driver.release_held(&[(held, Some(2))], ReleasePassKind::Standard, &|| false);
        assert!(outcome.first_error.is_none());
        assert_eq!(outcome.released, [held]);
        assert!(driver.pending_cleanup.is_empty());
        assert!(driver.acquired_order.is_empty());
        driver.text("ok").unwrap();
        drop(driver);
        let attempts = state.lock().unwrap().release_attempts();
        assert_eq!(attempts.len(), 3);
        assert_eq!(attempts[0], RecordedAttempt { args: releases.clone(), timeout: budget, succeeded: false });
        assert_eq!(attempts[1].args, releases);
        assert_eq!(attempts[2].args, argv_button(Button::Left, Direction::Release).unwrap());
        assert!(attempts[1..].iter().all(|a| a.succeeded && a.timeout <= budget));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_runner_cancels_and_reaps_a_live_child_then_runs_again() {
        use std::os::unix::net::UnixDatagram;

        let dir = std::env::temp_dir().join(format!(
            "ydotool-cancel-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir(&dir).unwrap();
        let socket = dir.join("socket");
        let _daemon = UnixDatagram::bind(&socket).unwrap();
        let pid_file = dir.join("pid");
        let mut runner = ProcessYdotoolRunner::with_bin("sh".into(), socket);
        let args =
            vec!["-c".into(), r#"echo $$ > "$1"; exec sleep 10"#.into(), "stub".into(), pid_file.display().to_string()];
        let timeout = Duration::from_secs(5);
        assert!(matches!(runner.run_cancellable(&args, timeout, &|| true), Err(RunFailure::NotStarted(_))));
        let start = Instant::now();
        let Err(RunFailure::Dispatched(err)) = runner
            .run_cancellable(&args, timeout, &|| std::fs::read_to_string(&pid_file).is_ok_and(|s| s.ends_with('\n')))
        else {
            panic!("expected in-flight cancellation")
        };
        assert!(err.to_string().contains("cancelled"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(2));
        let pid: u32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
        let proc_path = PathBuf::from(format!("/proc/{pid}"));
        while proc_path.exists() && start.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(YDOTOOL_POLL_INTERVAL);
        }
        assert!(!proc_path.exists(), "cancelled child {pid} still present");
        runner.run_with_timeout(&["-c".into(), "exit 0".into()], timeout).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn ydotool_executes_full_skydive_command_set_with_hidpi_and_option_termination() {
        let (exec, state) = ydotool_executor(hidpi_origin_display());

        // Abs move (scaled 2x at origin 0,0: 200*2=400, 300*2=600)
        assert!(exec.execute("1", &parse_dsl_line("move 200,300").unwrap()).await.ok);

        // Relative negative move (scaled 2x: -10*2=-20, -5*2=-10)
        let mut rel = CommandBody::empty(CommandKind::Move);
        rel.x = Some(-10.0);
        rel.y = Some(-5.0);
        rel.relative = Some(true);
        assert!(exec.execute("2", &rel).await.ok);

        // Double right click at (10,20) -> (20,40)
        let mut dbl = CommandBody::empty(CommandKind::Click);
        dbl.x = Some(10.0);
        dbl.y = Some(20.0);
        dbl.button = Some("right".into());
        dbl.action = Some("double".into());
        assert!(exec.execute("3", &dbl).await.ok);

        // Triple middle click in place
        let mut tri = CommandBody::empty(CommandKind::Click);
        tri.button = Some("middle".into());
        tri.action = Some("triple".into());
        assert!(exec.execute("4", &tri).await.ok);

        // Drag from (10,20) to (40,60) with left button
        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.from = Some(CommandPoint { x: 10.0, y: 20.0 });
        drag.to = Some(CommandPoint { x: 40.0, y: 60.0 });
        assert!(exec.execute("5", &drag).await.ok);

        // Scroll dy=+240 (down 2 -> REL_WHEEL -2), dx=-120 (left 1 -> REL_HWHEEL -1)
        assert!(exec.execute("6", &parse_dsl_line("scroll 240,-120").unwrap()).await.ok);

        // Flag-like text (must use `--` termination) and backslash literal (must not unescape `\t`)
        assert!(exec.execute("7", &parse_dsl_line("type --help").unwrap()).await.ok);
        assert!(exec.execute("7b", &parse_dsl_line("type A\\tB").unwrap()).await.ok);

        // Press delete and shifted `plus`
        assert!(exec.execute("8", &parse_dsl_line("press delete").unwrap()).await.ok);
        assert!(exec.execute("9", &parse_dsl_line("press plus").unwrap()).await.ok);

        // Hotkey ctrl+shift+a
        assert!(exec.execute("10", &parse_dsl_line("hotkey ctrl+shift+a").unwrap()).await.ok);

        // Hold left button and shift, hotkey ctrl+shift+plus (preserves held Shift!), then release
        assert!(exec.execute("11", &parse_dsl_line("hold left").unwrap()).await.ok);
        assert!(exec.execute("12", &parse_dsl_line("hold shift").unwrap()).await.ok);
        assert!(exec.execute("13", &parse_dsl_line("hotkey ctrl+shift+plus").unwrap()).await.ok);
        assert!(exec.execute("14", &parse_dsl_line("release").unwrap()).await.ok);

        std::thread::spawn(move || drop(exec)).join().unwrap();

        let expected: Vec<Vec<&str>> = vec![
            vec!["mousemove", "--absolute", "--", "400", "600"],
            vec!["mousemove", "--", "-20", "-10"],
            vec!["mousemove", "--absolute", "--", "20", "40"],
            vec!["click", "--", "0x41"],
            vec!["click", "--", "0x81"],
            vec!["click", "--", "0x41"],
            vec!["click", "--", "0x81"],
            vec!["click", "--", "0x42"],
            vec!["click", "--", "0x82"],
            vec!["click", "--", "0x42"],
            vec!["click", "--", "0x82"],
            vec!["click", "--", "0x42"],
            vec!["click", "--", "0x82"],
            vec!["mousemove", "--absolute", "--", "20", "40"],
            vec!["click", "--", "0x40"],
            vec!["mousemove", "--", "60", "80"],
            vec!["click", "--", "0x80"],
            vec!["mousemove", "--wheel", "--", "0", "-1"],
            vec!["mousemove", "--wheel", "--", "0", "-1"],
            vec!["mousemove", "--wheel", "--", "-1", "0"],
            vec!["type", "--", "--help"],
            vec!["type", "--", "A"],
            vec!["key", "--", "43:1", "43:0"],
            vec!["type", "--", "tB"],
            vec!["key", "--", "111:1"],
            vec!["key", "--", "111:0"],
            vec!["key", "--", "42:1", "13:1", "13:0", "42:0"],
            vec!["key", "--", "29:1"],
            vec!["key", "--", "42:1"],
            vec!["key", "--", "30:1"],
            vec!["key", "--", "30:0"],
            vec!["key", "--", "42:0"],
            vec!["key", "--", "29:0"],
            vec!["click", "--", "0x40"],
            vec!["key", "--", "42:1"],
            vec!["key", "--", "29:1"],
            vec!["key", "--", "13:1", "13:0"],
            vec!["key", "--", "29:0"],
            vec!["key", "--", "42:0"],
            vec!["click", "--", "0x80"],
        ];
        let actual = state.lock().unwrap().invocations.clone();
        let expected_owned: Vec<Vec<String>> =
            expected.into_iter().map(|v| v.into_iter().map(str::to_string).collect()).collect();
        assert_eq!(actual, expected_owned);
    }

    #[tokio::test]
    async fn ydotool_releases_held_state_on_drop_and_drag_failure_and_rejects_unsupported_text_and_keys() {
        // 1. Absolute drag without `from` is rejected before pressing button; drag move failure
        // with `from`+`to` emits relative segment and still releases the mouse button.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            let mut drag_no_from = CommandBody::empty(CommandKind::Drag);
            drag_no_from.to = Some(CommandPoint { x: 40.0, y: 60.0 });
            let no_from_res = exec.execute("d0", &drag_no_from).await;
            assert!(!no_from_res.ok);
            assert!(state.lock().unwrap().invocations.is_empty());

            state.lock().unwrap().fail_on_prefix =
                Some((vec!["mousemove".into(), "--".into(), "60".into()], "ydotool move failed".into()));
            let mut drag = CommandBody::empty(CommandKind::Drag);
            drag.from = Some(CommandPoint { x: 10.0, y: 20.0 });
            drag.to = Some(CommandPoint { x: 40.0, y: 60.0 });
            let res = exec.execute("d1", &drag).await;
            assert!(!res.ok);
            std::thread::spawn(move || drop(exec)).join().unwrap();
            assert_eq!(
                state.lock().unwrap().invocations,
                vec![
                    vec!["mousemove", "--absolute", "--", "20", "40"],
                    vec!["click", "--", "0x40"],
                    vec!["click", "--", "0x80"],
                ]
            );
        }

        // 2. Drop releases held keys and buttons in LIFO order.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            assert!(exec.execute("h1", &parse_dsl_line("hold right").unwrap()).await.ok);
            assert!(exec.execute("h2", &parse_dsl_line("hold ctrl").unwrap()).await.ok);
            std::thread::spawn(move || drop(exec)).join().unwrap();
            assert_eq!(
                state.lock().unwrap().invocations,
                vec![
                    vec!["click", "--", "0x41"],
                    vec!["key", "--", "29:1"],
                    vec!["key", "--", "29:0"],
                    vec!["click", "--", "0x81"],
                ]
            );
        }

        // 3. Unsupported non-ASCII text/keys and direct hold of shifted key fail upfront with zero emitted events.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            let mut non_ascii = CommandBody::empty(CommandKind::Text);
            non_ascii.text = Some("abcdefghijklcafé".into());
            let bad_text = exec.execute("t1", &non_ascii).await;
            assert!(!bad_text.ok);
            assert!(bad_text.error.as_deref().unwrap().contains("printable ASCII"));

            let bad_press = exec.execute("p1", &parse_dsl_line("press é").unwrap()).await;
            assert!(!bad_press.ok);
            assert!(bad_press.error.as_deref().unwrap().contains("unsupported Linux evdev key"));

            let bad_hold = exec.execute("h1", &parse_dsl_line("hold plus").unwrap()).await;
            assert!(!bad_hold.ok);
            assert!(bad_hold.error.as_deref().unwrap().contains("cannot hold shifted key"));

            std::thread::spawn(move || drop(exec)).join().unwrap();
            assert!(state.lock().unwrap().invocations.is_empty());
        }

        // 4. Typing while Shift is explicitly held is rejected upfront so `ydotool type` cannot
        // release held Shift or emit wrong case under CapsLock; releasing Shift restores typing.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            assert!(exec.execute("h1", &parse_dsl_line("hold shift").unwrap()).await.ok);
            let bad_lower = exec.execute("t0", &parse_dsl_line("type a").unwrap()).await;
            assert!(!bad_lower.ok);
            assert!(bad_lower.error.as_deref().unwrap().contains("while Shift is held"));
            let bad_upper = exec.execute("t1", &parse_dsl_line("type A+").unwrap()).await;
            assert!(!bad_upper.ok);
            assert!(bad_upper.error.as_deref().unwrap().contains("while Shift is held"));
            assert!(exec.execute("r1", &parse_dsl_line("release").unwrap()).await.ok);
            std::thread::spawn(move || drop(exec)).join().unwrap();
            assert_eq!(state.lock().unwrap().invocations, vec![vec!["key", "--", "42:1"], vec!["key", "--", "42:0"]]);
        }

        // 5. Absolute ydotool drag while a mouse button is already held is rejected BEFORE any
        // `mousemove --absolute` corner reset can fire with the button down.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            assert!(exec.execute("hb", &parse_dsl_line("hold left").unwrap()).await.ok);
            let mut drag = CommandBody::empty(CommandKind::Drag);
            drag.from = Some(CommandPoint { x: 10.0, y: 20.0 });
            drag.to = Some(CommandPoint { x: 40.0, y: 60.0 });
            let drag_res = exec.execute("d_held", &drag).await;
            assert!(!drag_res.ok);
            assert!(drag_res.error.as_deref().unwrap().contains("mouse button is already held"));
            std::thread::spawn(move || drop(exec)).join().unwrap();
            assert_eq!(
                state.lock().unwrap().invocations,
                vec![vec!["click", "--", "0x40"], vec!["click", "--", "0x80"]]
            );
        }

        // 6. Failed/timed-out Press emits best-effort Release cleanup immediately, and if that
        // compensating Release also fails, `release_all` retries releasing it once recovered.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            state.lock().unwrap().fail_all = Some("ydotool timed out".into());
            let res = exec.execute("h_fail", &parse_dsl_line("hold ctrl").unwrap()).await;
            assert!(!res.ok);
            assert!(state.lock().unwrap().invocations.is_empty());
            // Both `29:1` and immediate compensating `29:0` failed while `fail_all` was active;
            // now clear the fault and verify `release_all()` retries `29:0` cleanly!
            state.lock().unwrap().fail_all = None;
            assert!(exec.release_all().await.is_ok());
            std::thread::spawn(move || drop(exec)).join().unwrap();
            assert_eq!(state.lock().unwrap().invocations, vec![vec!["key", "--", "29:0"]]);
        }
    }

    #[test]
    fn ydotool_cli_help_validator_accepts_1x_and_rejects_legacy_018() {
        assert!(ydotool_mousemove_help_is_compatible(
            "Usage: mousemove [OPTION]... <x> <y>\n  -a, --absolute\n  -w, --wheel\n"
        ));
        assert!(!ydotool_mousemove_help_is_compatible("Usage: mousemove <x> <y>\n"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn ydotool_help_probe_clears_inherited_env_and_enforces_deadline_with_descendant() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "opendyv-ydotool-probe-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Verify env_clear strips parent env (including PATH/HOME/OPENDYV_*) while keeping YDOTOOL_SOCKET.
        let env_dump = dir.join("env.txt");
        let env_script = dir.join("fake-ydotool-env");
        std::fs::write(
            &env_script,
            format!("#!/bin/sh\nexport -p > '{}'\necho '--absolute --wheel'\n", env_dump.display()),
        )
        .unwrap();
        std::fs::set_permissions(&env_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sock = dir.join(".ydotool_socket");
        assert!(is_supported_ydotool_cli_at(&env_script, &sock, Duration::from_millis(500)));
        let dumped = std::fs::read_to_string(&env_dump).unwrap();
        assert!(dumped.contains("YDOTOOL_SOCKET="), "{dumped}");
        assert!(!dumped.contains("OPENDYV_ACCESS_TOKEN"), "leaked OPENDYV_ACCESS_TOKEN: {dumped}");
        assert!(!dumped.contains("OPENDYV_ACCOUNT_ID"), "leaked OPENDYV_ACCOUNT_ID: {dumped}");
        assert!(!dumped.contains("HOME="), "unexpected inherited env var HOME: {dumped}");

        // 2. Verify a descendant holding stdout open cannot outlive the probe deadline.
        let hang_script = dir.join("fake-ydotool-hang");
        std::fs::write(&hang_script, "#!/bin/sh\nPATH=/usr/bin:/bin sleep 30 &\necho '--absolute --wheel'\nexit 0\n")
            .unwrap();
        std::fs::set_permissions(&hang_script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let started = Instant::now();
        let ok = is_supported_ydotool_cli_at(&hang_script, &sock, Duration::from_millis(200));
        let elapsed = started.elapsed();
        assert!(!ok, "probe must fail when descendant holds pipe open past deadline");
        assert!(elapsed < Duration::from_millis(1200), "probe outlived deadline: {elapsed:?}");

        // 3. Verify empty/relative PATH components resolve to an absolute path rather than a bare name.
        let empty_path_found =
            find_executable_on_path_in_with_cwd("fake-ydotool-env", Some(OsStr::new(":/nonexistent")), Some(&dir))
                .expect("empty PATH entry should resolve against cwd");
        assert!(empty_path_found.is_absolute(), "expected absolute path, got: {empty_path_found:?}");
        assert_eq!(empty_path_found, env_script);

        // 4. Verify a helper that changes its own process group (`setsid`/`setpgid`) is still killed
        // via pidfd within the deadline without blocking on `wait()`.
        let pgrp_marker = dir.join("pgrp-marker");
        let pgrp_script = dir.join("fake-ydotool-pgrp");
        std::fs::write(
            &pgrp_script,
            format!(
                "#!/bin/sh\nPATH=/usr/bin:/bin exec setsid /bin/sh -c 'sleep 1; touch {}'\n",
                pgrp_marker.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&pgrp_script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let started_pgrp = Instant::now();
        let pgrp_ok = is_supported_ydotool_cli_at(&pgrp_script, &sock, Duration::from_millis(150));
        let elapsed_pgrp = started_pgrp.elapsed();
        assert!(!pgrp_ok, "hanging helper changing process group must time out");
        assert!(elapsed_pgrp < Duration::from_millis(600), "pidfd cleanup outlived deadline: {elapsed_pgrp:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ydotool_timeout_sizing_accounts_for_per_key_and_button_delays() {
        let base = Duration::from_millis(100);
        let one_key = argv_key_events(&[(42, false)]);
        let ten_keys = argv_key_events(&[
            (30, false),
            (48, false),
            (46, false),
            (32, false),
            (18, false),
            (33, false),
            (34, false),
            (35, false),
            (23, false),
            (36, false),
        ]);
        let full_click = argv_button(Button::Left, Direction::Click).unwrap();
        let two_button_releases =
            argv_button_events(&[(Button::Right, Direction::Release), (Button::Left, Direction::Release)]).unwrap();
        let text_cmd = argv_text("abcd").unwrap();
        let move_cmd = argv_move_abs(10, 20);

        assert_eq!(ydotool_expected_delay(&one_key), YDOTOOL_KEY_DELAY);
        assert_eq!(ydotool_expected_delay(&ten_keys), YDOTOOL_KEY_DELAY * 10);
        assert_eq!(ydotool_expected_delay(&full_click), YDOTOOL_CLICK_DELAY * 2);
        assert_eq!(ydotool_expected_delay(&two_button_releases), YDOTOOL_CLICK_DELAY * 2);
        assert_eq!(ydotool_expected_delay(&text_cmd), YDOTOOL_TYPE_CHAR_DELAY * 4);
        assert_eq!(ydotool_expected_delay(&move_cmd), Duration::ZERO);

        assert_eq!(ydotool_timeout_for_args(base, &one_key), base + YDOTOOL_KEY_DELAY);
        assert_eq!(ydotool_timeout_for_args(base, &ten_keys), base + YDOTOOL_KEY_DELAY * 10);
        assert_eq!(ydotool_timeout_for_args(base, &full_click), base + YDOTOOL_CLICK_DELAY * 2);
        assert_eq!(ydotool_timeout_for_args(base, &two_button_releases), base + YDOTOOL_CLICK_DELAY * 2);
        assert_eq!(ydotool_timeout_for_args(base, &text_cmd), base + YDOTOOL_TYPE_CHAR_DELAY * 4);
        assert_eq!(ydotool_timeout_for_args(base, &move_cmd), base);
    }

    #[tokio::test]
    async fn ydotool_batches_compatible_releases_in_lifo_order_and_clears_shift() {
        let (exec, state) = ydotool_executor(hidpi_origin_display());

        for line in ["hold left", "hold right", "hold ctrl", "hold shift", "hold middle", "hold a", "hold b"] {
            assert!(exec.execute(line, &parse_dsl_line(line).unwrap()).await.ok);
        }

        // Batched release preserves exact LIFO order while grouping contiguous keys and buttons.
        assert!(exec.release_all().await.is_ok());

        // Shift was cleared by the batched key release, so typing works immediately afterward.
        assert!(exec.execute("t1", &parse_dsl_line("type ok").unwrap()).await.ok);

        // Shutdown and drop emit no further release attempts.
        assert!(exec.shutdown().await.is_ok());
        std::thread::spawn(move || drop(exec)).join().unwrap();

        let releases = state.lock().unwrap().release_attempts();
        let release_args: Vec<Vec<String>> = releases.iter().map(|a| a.args.clone()).collect();
        assert_eq!(
            release_args,
            vec![
                vec!["key", "--", "48:0", "30:0"],
                vec!["click", "--", "0x82"],
                vec!["key", "--", "42:0", "29:0"],
                vec!["click", "--", "0x81", "0x80"],
            ]
        );
        assert!(releases.iter().all(|a| a.succeeded));
    }

    #[tokio::test]
    async fn ydotool_key_batch_timeout_covers_per_key_delay_for_slow_key_release() {
        let timeouts = YdotoolTimeouts {
            command_timeout: Duration::from_secs(2),
            release_step_timeout: Duration::from_millis(40),
            release_budget: Duration::from_millis(400),
            max_release_attempts: 2,
        };
        let (exec, state) = ydotool_executor_with_timeouts(hidpi_origin_display(), timeouts);

        for line in ["hold a", "hold b", "hold c", "hold d", "hold e", "hold f"] {
            assert!(exec.execute(line, &parse_dsl_line(line).unwrap()).await.ok);
        }

        // 6 keys add 6 * 12ms = 72ms on top of the 40ms step timeout -> 112ms timeout.
        // A 75ms release takes longer than the 40ms base step timeout, so it only succeeds
        // because per-key delay was included when sizing the subprocess timeout.
        state.lock().unwrap().release_delay = Some(Duration::from_millis(75));
        assert!(exec.release_all().await.is_ok());
        std::thread::spawn(move || drop(exec)).join().unwrap();

        let releases = state.lock().unwrap().release_attempts();
        assert_eq!(releases.len(), 1);
        assert!(releases[0].succeeded);
        assert_eq!(releases[0].args, vec!["key", "--", "33:0", "18:0", "32:0", "46:0", "48:0", "30:0"]);
        assert_eq!(releases[0].timeout, Duration::from_millis(40) + YDOTOOL_KEY_DELAY * 6);
    }

    #[tokio::test]
    async fn ydotool_transient_key_error_releases_remaining_buttons_and_recovers_through_cancel_shutdown_drop() {
        let (exec, state) = ydotool_executor(hidpi_origin_display());

        for line in ["hold left", "hold right", "hold ctrl", "hold shift"] {
            assert!(exec.execute(line, &parse_dsl_line(line).unwrap()).await.ok);
        }

        // Fail the first batched key release transiently while cancelling an active scroll command.
        {
            let mut st = state.lock().unwrap();
            st.call_delay = Duration::from_millis(25);
            st.release_delay = Some(Duration::ZERO);
            st.fail_on_prefix =
                Some((vec!["key".into(), "--".into(), "42:0".into()], "transient key release error".into()));
        }

        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let mut long_scroll = CommandBody::empty(CommandKind::Scroll);
        long_scroll.dy = Some(120.0 * 24.0);
        let cancel_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(15)).await;
            let _ = cancel_tx.send(true);
        });

        let cancel_res = exec.execute_cancellable("s-cancel", &long_scroll, Some(&cancel_rx)).await;
        cancel_handle.await.unwrap();
        assert!(!cancel_res.ok);
        assert!(
            cancel_res.error.as_deref().unwrap_or("").contains("cancelled"),
            "expected cancellation error, got: {:?}",
            cancel_res.error
        );

        // Cancellation attempted the batched key release (failed transiently) and STILL released
        // the remaining batched buttons in order.
        let after_cancel = state.lock().unwrap().release_attempts();
        assert_eq!(after_cancel.len(), 2, "expected key batch + button batch on cancel: {after_cancel:?}");
        assert_eq!(after_cancel[0].args, vec!["key", "--", "42:0", "29:0"]);
        assert!(!after_cancel[0].succeeded);
        assert_eq!(after_cancel[1].args, vec!["click", "--", "0x81", "0x80"]);
        assert!(after_cancel[1].succeeded);

        // Daemon has recovered: shutdown retries only the failed key batch and succeeds.
        assert!(exec.shutdown().await.is_ok());
        let after_shutdown = state.lock().unwrap().release_attempts();
        assert_eq!(after_shutdown.len(), 3, "expected exactly one key retry on shutdown: {after_shutdown:?}");
        assert_eq!(after_shutdown[2].args, vec!["key", "--", "42:0", "29:0"]);
        assert!(after_shutdown[2].succeeded);

        // Drop makes zero additional release attempts because everything is released.
        std::thread::spawn(move || drop(exec)).join().unwrap();
        let after_drop = state.lock().unwrap().release_attempts();
        assert_eq!(after_drop.len(), 3, "drop must emit zero release attempts after recovery: {after_drop:?}");
    }

    #[tokio::test]
    async fn ydotool_slow_daemon_bounds_cleanup_time_and_caps_retries_through_cancel_shutdown_drop() {
        let timeouts = YdotoolTimeouts {
            command_timeout: Duration::from_secs(2),
            release_step_timeout: Duration::from_millis(35),
            release_budget: Duration::from_millis(600),
            max_release_attempts: 2,
        };
        let (exec, state) = ydotool_executor_with_timeouts(hidpi_origin_display(), timeouts);

        // Two batches (`[shift, ctrl]` and `[left]`) both fit inside one cleanup pass so cancel
        // and shutdown exhaust both batches while drop emits zero release attempts.
        for line in ["hold left", "hold ctrl", "hold shift"] {
            assert!(exec.execute(line, &parse_dsl_line(line).unwrap()).await.ok);
        }

        // Keep scroll fast enough to cancel promptly while stalling every release call well past budget.
        {
            let mut st = state.lock().unwrap();
            st.call_delay = Duration::from_millis(20);
            st.release_delay = Some(Duration::from_secs(5));
        }

        // 1. Command cancellation runs one bounded cleanup pass.
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let mut long_scroll = CommandBody::empty(CommandKind::Scroll);
        long_scroll.dy = Some(120.0 * 24.0);
        let cancel_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = cancel_tx.send(true);
        });

        let cancel_started = Instant::now();
        let cancel_res = exec.execute_cancellable("s-slow-cancel", &long_scroll, Some(&cancel_rx)).await;
        let cancel_elapsed = cancel_started.elapsed();
        cancel_handle.await.unwrap();
        assert!(!cancel_res.ok);
        assert!(
            cancel_res.error.as_deref().unwrap_or("").contains("cancelled"),
            "expected cancellation error, got: {:?}",
            cancel_res.error
        );

        let after_cancel = state.lock().unwrap().release_attempts();
        assert_eq!(after_cancel.len(), 2, "cancel should attempt key batch and button batch: {after_cancel:?}");
        assert!(
            after_cancel.iter().all(|a| !a.succeeded && a.timeout <= timeouts.release_budget),
            "every cleanup timeout must respect release_budget: {after_cancel:?}"
        );
        assert!(
            cancel_elapsed < Duration::from_millis(1500),
            "cancel cleanup exceeded bounded budget: {cancel_elapsed:?}"
        );

        // 2. Shutdown runs the one permitted retry pass, still bounded by release_budget.
        let shutdown_started = Instant::now();
        assert!(exec.shutdown().await.is_err());
        let shutdown_elapsed = shutdown_started.elapsed();

        let after_shutdown = state.lock().unwrap().release_attempts();
        assert_eq!(after_shutdown.len(), 4, "shutdown should retry each batch once: {after_shutdown:?}");
        assert!(
            shutdown_elapsed < Duration::from_millis(1500),
            "shutdown cleanup exceeded bounded budget: {shutdown_elapsed:?}"
        );

        // 3. Exhausted holds remain recorded as unresolved: a follow-up `release_all` fails closed
        //    with zero runner calls, and absolute drag is still rejected while the button is unresolved.
        let post_exhaust_err = exec.release_all().await.unwrap_err();
        assert!(
            post_exhaust_err.to_string().contains("remain unreleased"),
            "expected unresolved-hold error, got: {post_exhaust_err}"
        );
        assert_eq!(state.lock().unwrap().release_attempts().len(), after_shutdown.len());

        let mut drag = CommandBody::empty(CommandKind::Drag);
        drag.from = Some(CommandPoint { x: 10.0, y: 20.0 });
        drag.to = Some(CommandPoint { x: 40.0, y: 60.0 });
        let drag_res = exec.execute("drag-unresolved", &drag).await;
        assert!(!drag_res.ok);
        assert!(drag_res.error.as_deref().unwrap().contains("mouse button is already held"));

        // 4. Drop makes ZERO further release attempts because retry budget is exhausted.
        let drop_started = Instant::now();
        std::thread::spawn(move || drop(exec)).join().unwrap();
        let drop_elapsed = drop_started.elapsed();

        let after_drop = state.lock().unwrap().release_attempts();
        assert_eq!(
            after_drop.len(),
            after_shutdown.len(),
            "drop must not retry after retry limit is exhausted: {after_drop:?}"
        );
        assert!(drop_elapsed < Duration::from_millis(100), "drop stalled unexpectedly: {drop_elapsed:?}");
    }

    #[tokio::test]
    async fn ydotool_budget_skipped_holds_stay_eligible_across_exhausted_passes_and_recover() {
        let timeouts = YdotoolTimeouts {
            command_timeout: Duration::from_secs(2),
            release_step_timeout: Duration::from_millis(80),
            release_budget: Duration::from_millis(80),
            max_release_attempts: 2,
        };
        let (exec, state) = ydotool_executor_with_timeouts(hidpi_origin_display(), timeouts);

        for line in ["hold left", "hold ctrl", "hold shift"] {
            assert!(exec.execute(line, &parse_dsl_line(line).unwrap()).await.ok);
        }

        // Two consecutive budget-exhausted passes stall on batch 1 (`key -- 42:0 29:0`) and never
        // dispatch batch 2 (`click -- 0x80`).
        state.lock().unwrap().release_delay = Some(Duration::from_millis(300));
        assert!(exec.release_all().await.is_err());
        assert!(exec.release_all().await.is_err());

        let after_two_passes = state.lock().unwrap().release_attempts();
        assert_eq!(after_two_passes.len(), 2, "only key batch should have been dispatched twice: {after_two_passes:?}");
        assert!(after_two_passes.iter().all(|a| a.args == vec!["key", "--", "42:0", "29:0"] && !a.succeeded));

        // Now daemon recovers: the budget-skipped button was never charged an attempt, so shutdown
        // still dispatches `click -- 0x80` and releases it, while still failing closed because the
        // exhausted keys were never confirmed released.
        state.lock().unwrap().release_delay = Some(Duration::ZERO);
        let err = exec.shutdown().await.unwrap_err();
        assert!(err.to_string().contains("remain unreleased"), "unexpected error: {err}");

        let after_shutdown = state.lock().unwrap().release_attempts();
        assert_eq!(after_shutdown.len(), 3, "recovered shutdown must release skipped button: {after_shutdown:?}");
        assert_eq!(after_shutdown[2].args, vec!["click", "--", "0x80"]);
        assert!(after_shutdown[2].succeeded);

        // Drop emits zero further attempts.
        std::thread::spawn(move || drop(exec)).join().unwrap();
        assert_eq!(state.lock().unwrap().release_attempts().len(), 3);
    }

    #[tokio::test]
    async fn ydotool_drop_only_teardown_retries_transient_failure_within_remaining_budget() {
        let (exec, state) = ydotool_executor(hidpi_origin_display());
        assert!(exec.execute("h1", &parse_dsl_line("hold left").unwrap()).await.ok);
        assert!(exec.execute("h2", &parse_dsl_line("hold ctrl").unwrap()).await.ok);

        state.lock().unwrap().fail_on_prefix =
            Some((vec!["key".into(), "--".into(), "29:0".into()], "transient drop key error".into()));

        // Go straight to Drop without prior cancel or shutdown.
        std::thread::spawn(move || drop(exec)).join().unwrap();

        let releases = state.lock().unwrap().release_attempts();
        assert_eq!(releases.len(), 3, "drop-only teardown must retry transient key error: {releases:?}");
        assert_eq!(releases[0].args, vec!["key", "--", "29:0"]);
        assert!(!releases[0].succeeded);
        assert_eq!(releases[1].args, vec!["click", "--", "0x80"]);
        assert!(releases[1].succeeded);
        assert_eq!(releases[2].args, vec!["key", "--", "29:0"]);
        assert!(releases[2].succeeded);
    }

    #[tokio::test]
    async fn ydotool_combined_confirmed_and_uncertain_holds_preserve_lifo_order() {
        let (exec, state) = ydotool_executor(hidpi_origin_display());

        // 1. Confirmed hold: Left button (acquired first).
        assert!(exec.execute("h1", &parse_dsl_line("hold left").unwrap()).await.ok);

        // 2. Uncertain hold: Ctrl press + compensating release both fail (acquired second).
        state.lock().unwrap().fail_all = Some("transient daemon outage".into());
        assert!(!exec.execute("h2", &parse_dsl_line("hold ctrl").unwrap()).await.ok);
        state.lock().unwrap().fail_all = None;

        // Recovery must release Ctrl BEFORE Left (LIFO across confirmed and uncertain holds).
        assert!(exec.release_all().await.is_ok());
        std::thread::spawn(move || drop(exec)).join().unwrap();

        let releases = state.lock().unwrap().release_attempts();
        assert_eq!(
            releases.len(),
            3,
            "expected 1 failed compensating release + 2 LIFO recovery releases: {releases:?}"
        );
        assert_eq!(releases[1].args, vec!["key", "--", "29:0"]);
        assert!(releases[1].succeeded);
        assert_eq!(releases[2].args, vec!["click", "--", "0x80"]);
        assert!(releases[2].succeeded);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_runner_enforces_deadline_when_failing_child_leaves_pipe_open() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "opendyv-ydotool-runner-pipe-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let script = dir.join("fake-ydotool-pipe-leak");
        std::fs::write(&script, "#!/bin/sh\nPATH=/usr/bin:/bin sleep 5 &\necho 'daemon error' >&2\nexit 1\n").unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sock = dir.join(".ydotool_socket");
        let mut runner = ProcessYdotoolRunner::with_bin(script, sock);
        let started = Instant::now();
        let err = runner
            .run_with_timeout(&["key".into(), "--".into(), "29:0".into()], Duration::from_millis(80))
            .unwrap_err();
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(400),
            "failing wrapper with descendant holding pipe open blocked past deadline: {elapsed:?}"
        );
        assert!(err.to_string().contains("exited with status"), "unexpected error: {err}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ydotool_slow_daemon_recovers_between_cancel_and_shutdown() {
        let timeouts = YdotoolTimeouts {
            command_timeout: Duration::from_secs(2),
            release_step_timeout: Duration::from_millis(80),
            release_budget: Duration::from_millis(80),
            max_release_attempts: 2,
        };
        let (exec, state) = ydotool_executor_with_timeouts(hidpi_origin_display(), timeouts);

        for line in ["hold left", "hold ctrl", "hold shift"] {
            assert!(exec.execute(line, &parse_dsl_line(line).unwrap()).await.ok);
        }

        // Stall release during cancel so batch 1 times out and batch 2 is skipped by the budget.
        {
            let mut st = state.lock().unwrap();
            st.call_delay = Duration::from_millis(20);
            st.release_delay = Some(Duration::from_millis(300));
        }
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        let mut long_scroll = CommandBody::empty(CommandKind::Scroll);
        long_scroll.dy = Some(120.0 * 24.0);
        let cancel_handle = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(10)).await;
            let _ = cancel_tx.send(true);
        });
        let cancel_res = exec.execute_cancellable("s-recover", &long_scroll, Some(&cancel_rx)).await;
        cancel_handle.await.unwrap();
        assert!(!cancel_res.ok);
        assert!(
            cancel_res.error.as_deref().unwrap_or("").contains("cancelled"),
            "expected cancellation error, got: {:?}",
            cancel_res.error
        );

        let after_cancel = state.lock().unwrap().release_attempts();
        assert_eq!(after_cancel.len(), 1, "budget exhaustion after batch 1 must skip batch 2: {after_cancel:?}");
        assert_eq!(after_cancel[0].args, vec!["key", "--", "42:0", "29:0"]);
        assert!(!after_cancel[0].succeeded);

        // Daemon recovers before shutdown: both failed keys and skipped button are retried in order.
        state.lock().unwrap().release_delay = Some(Duration::ZERO);
        assert!(exec.shutdown().await.is_ok());

        let after_shutdown = state.lock().unwrap().release_attempts();
        assert_eq!(after_shutdown.len(), 3);
        assert_eq!(after_shutdown[1].args, vec!["key", "--", "42:0", "29:0"]);
        assert!(after_shutdown[1].succeeded);
        assert_eq!(after_shutdown[2].args, vec!["click", "--", "0x80"]);
        assert!(after_shutdown[2].succeeded);

        std::thread::spawn(move || drop(exec)).join().unwrap();
        assert_eq!(state.lock().unwrap().release_attempts().len(), 3);
    }

    #[tokio::test]
    async fn ydotool_failed_press_pending_cleanup_batches_and_caps_retries() {
        // Case 1: Multiple failed holds batch their pending cleanup on recovery.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            state.lock().unwrap().fail_all = Some("daemon down".into());
            for line in ["hold left", "hold ctrl", "hold shift"] {
                assert!(!exec.execute(line, &parse_dsl_line(line).unwrap()).await.ok);
            }
            // Each failed press attempted one immediate compensating release (3 failed release attempts).
            assert_eq!(state.lock().unwrap().release_attempts().len(), 3);

            state.lock().unwrap().fail_all = None;
            assert!(exec.release_all().await.is_ok());
            std::thread::spawn(move || drop(exec)).join().unwrap();

            let releases = state.lock().unwrap().release_attempts();
            assert_eq!(releases.len(), 5, "expected 3 immediate + 2 batched retries: {releases:?}");
            assert_eq!(releases[3].args, vec!["key", "--", "42:0", "29:0"]);
            assert!(releases[3].succeeded);
            assert_eq!(releases[4].args, vec!["click", "--", "0x80"]);
            assert!(releases[4].succeeded);
        }

        // Case 2: Persistent failure exhausts pending cleanup retries on shutdown so drop does 0 calls.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            state.lock().unwrap().fail_all = Some("daemon permanently down".into());
            assert!(!exec.execute("h1", &parse_dsl_line("hold ctrl").unwrap()).await.ok);
            assert_eq!(state.lock().unwrap().release_attempts().len(), 1);

            assert!(exec.shutdown().await.is_err());
            let after_shutdown = state.lock().unwrap().release_attempts().len();
            assert_eq!(after_shutdown, 2, "shutdown should run the single allowed retry");

            std::thread::spawn(move || drop(exec)).join().unwrap();
            assert_eq!(
                state.lock().unwrap().release_attempts().len(),
                after_shutdown,
                "drop must not retry after pending cleanup retries are exhausted"
            );
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_runner_drains_output_past_diagnostic_cap_without_sigpipe() {
        use std::os::unix::fs::PermissionsExt;
        use std::os::unix::net::UnixDatagram;

        let dir = std::env::temp_dir().join(format!(
            "opendyv-ydotool-runner-sigpipe-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let sock = dir.join(".ydotool_socket");
        let _dgram = UnixDatagram::bind(&sock).unwrap();

        let script = dir.join("fake-ydotool-verbose");
        std::fs::write(
            &script,
            "#!/bin/sh\n\
             i=0\n\
             while [ $i -lt 32 ]; do\n\
               printf '0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef\\n'\n\
               i=$((i + 1))\n\
             done\n\
             exit 0\n",
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let mut runner = ProcessYdotoolRunner::with_bin(script, sock);
        runner
            .run_with_timeout(&["key".into(), "--".into(), "29:0".into()], Duration::from_secs(2))
            .expect("wrapper emitting >512 bytes must not fail with SIGPIPE");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn ydotool_uncertain_button_blocks_absolute_drag_and_uncertain_modifier_blocks_hotkey() {
        // 1. Uncertain driver-side button (failed press + failed compensating release) blocks
        //    absolute drag even after retries are exhausted.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            state.lock().unwrap().fail_all = Some("daemon down".into());
            assert!(!exec.execute("h1", &parse_dsl_line("hold left").unwrap()).await.ok);
            assert!(exec.release_all().await.is_err());
            state.lock().unwrap().fail_all = None;

            let attempts_before = state.lock().unwrap().attempts.len();
            let mut drag = CommandBody::empty(CommandKind::Drag);
            drag.from = Some(CommandPoint { x: 10.0, y: 20.0 });
            drag.to = Some(CommandPoint { x: 40.0, y: 60.0 });
            let drag_res = exec.execute("d1", &drag).await;
            assert!(!drag_res.ok);
            assert!(drag_res.error.as_deref().unwrap().contains("mouse button is already held"));
            assert_eq!(state.lock().unwrap().attempts.len(), attempts_before, "blocked drag must emit zero calls");
            std::thread::spawn(move || drop(exec)).join().unwrap();
        }

        // 2. Uncertain modifier release rejects hotkey instead of skipping modifier and emitting plain `c`.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            assert!(exec.execute("h1", &parse_dsl_line("hold ctrl").unwrap()).await.ok);
            state.lock().unwrap().fail_all = Some("release failed".into());
            assert!(exec.release_all().await.is_err());
            assert!(exec.release_all().await.is_err());
            state.lock().unwrap().fail_all = None;

            let invocations_before = state.lock().unwrap().invocations.len();
            let hk = exec.execute("hk1", &parse_dsl_line("hotkey ctrl+c").unwrap()).await;
            assert!(!hk.ok);
            assert!(hk.error.as_deref().unwrap().contains("uncertain release state"));
            assert_eq!(
                state.lock().unwrap().invocations.len(),
                invocations_before,
                "rejected hotkey must not emit plain 'c'"
            );
            std::thread::spawn(move || drop(exec)).join().unwrap();
        }
    }

    #[tokio::test]
    async fn ydotool_drop_shares_one_cleanup_budget_across_worker_and_driver_drop() {
        let timeouts = YdotoolTimeouts {
            command_timeout: Duration::from_secs(2),
            release_step_timeout: Duration::from_millis(60),
            release_budget: Duration::from_millis(120),
            max_release_attempts: 2,
        };
        let (exec, state) = ydotool_executor_with_timeouts(hidpi_origin_display(), timeouts);

        // Older uncertain button (failed press + failed compensating release).
        state.lock().unwrap().fail_all = Some("transient outage".into());
        assert!(!exec.execute("h0", &parse_dsl_line("hold left").unwrap()).await.ok);
        state.lock().unwrap().fail_all = None;

        // Three newer interleaved holds so worker FinalTeardown exhausts its 120ms budget before
        // reaching the older uncertain Left button.
        for line in ["hold ctrl", "hold right", "hold a"] {
            assert!(exec.execute(line, &parse_dsl_line(line).unwrap()).await.ok);
        }

        state.lock().unwrap().release_delay = Some(Duration::from_millis(300));
        let attempts_before_drop = state.lock().unwrap().release_attempts().len();
        let started = Instant::now();
        std::thread::spawn(move || drop(exec)).join().unwrap();
        let elapsed = started.elapsed();

        let drop_attempts = state.lock().unwrap().release_attempts().len() - attempts_before_drop;
        assert!(
            drop_attempts <= 2,
            "driver Drop must not start a second cleanup budget after worker FinalTeardown (got {drop_attempts} attempts)"
        );
        assert!(elapsed < Duration::from_millis(300), "drop spent more than one cleanup budget: {elapsed:?}");
    }

    #[tokio::test]
    async fn ydotool_confirmed_release_reconciles_exhausted_physical_key_aliases() {
        let (exec, state) = ydotool_executor(hidpi_origin_display());

        // `=` and `+` both map to evdev KEY_EQUAL (13).
        for line in ["hold shift", "hold =", "hold plus"] {
            assert!(exec.execute(line, &parse_dsl_line(line).unwrap()).await.ok);
        }

        // Exhaust cleanup attempts for Shift, `=`, and `+`.
        state.lock().unwrap().fail_all = Some("daemon outage".into());
        assert!(exec.release_all().await.is_err());
        assert!(exec.release_all().await.is_err());
        state.lock().unwrap().fail_all = None;

        // Re-hold Shift and `=` after recovery; releasing them confirms `42:0` and `13:0`,
        // which must also clear the exhausted `+` alias sharing `KEY_EQUAL` (13).
        assert!(exec.execute("rh1", &parse_dsl_line("hold shift").unwrap()).await.ok);
        assert!(exec.execute("rh2", &parse_dsl_line("hold =").unwrap()).await.ok);
        assert!(exec.release_all().await.is_ok(), "confirmed KEY_EQUAL release must reconcile exhausted `+` alias");

        // Direct `press =` must also clear an exhausted `+` alias sharing `KEY_EQUAL` (13).
        for line in ["hold shift", "hold plus"] {
            assert!(exec.execute(line, &parse_dsl_line(line).unwrap()).await.ok);
        }
        state.lock().unwrap().fail_all = Some("daemon outage".into());
        assert!(exec.release_all().await.is_err());
        assert!(exec.release_all().await.is_err());
        state.lock().unwrap().fail_all = None;

        assert!(exec.execute("rh3", &parse_dsl_line("hold shift").unwrap()).await.ok);
        assert!(exec.execute("p_eq", &parse_dsl_line("press =").unwrap()).await.ok);
        assert!(exec.release_all().await.is_ok(), "direct `press =` must clear exhausted `+` alias");
        std::thread::spawn(move || drop(exec)).join().unwrap();
    }

    #[tokio::test]
    async fn ydotool_hotkey_unwind_failure_blocks_next_hotkey_and_rehold_clears_uncertain_press() {
        // 1. Failed modifier release during hotkey unwind marks modifier uncertain so the next
        //    `hotkey ctrl+c` is rejected instead of emitting plain `c`.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            state.lock().unwrap().fail_on_prefix =
                Some((vec!["key".into(), "--".into(), "29:0".into()], "unwind failed".into()));
            let first = exec.execute("hk1", &parse_dsl_line("hotkey ctrl+a").unwrap()).await;
            assert!(!first.ok);

            let invocations_before = state.lock().unwrap().invocations.len();
            let second = exec.execute("hk2", &parse_dsl_line("hotkey ctrl+c").unwrap()).await;
            assert!(!second.ok);
            assert!(second.error.as_deref().unwrap().contains("uncertain release state"));
            // A chord naming a DIFFERENT modifier (`alt+c`) must also be rejected while Ctrl is
            // uncertain so a stuck Ctrl cannot silently turn `alt+c` into `ctrl+alt+c`.
            let unrelated_chord = exec.execute("hk3", &parse_dsl_line("hotkey alt+c").unwrap()).await;
            assert!(!unrelated_chord.ok);
            assert!(unrelated_chord.error.as_deref().unwrap().contains("uncertain release state"));
            assert_eq!(
                state.lock().unwrap().invocations.len(),
                invocations_before,
                "rejected hotkeys must not emit any input"
            );
            std::thread::spawn(move || drop(exec)).join().unwrap();
        }

        // 2. Successful re-hold after a failed press clears the stale uncertain pending entry so
        //    subsequent `hotkey ctrl+c` succeeds using the confirmed hold.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            state.lock().unwrap().fail_all = Some("transient failure".into());
            assert!(!exec.execute("h_fail", &parse_dsl_line("hold ctrl").unwrap()).await.ok);
            state.lock().unwrap().fail_all = None;

            assert!(exec.execute("h_ok", &parse_dsl_line("hold ctrl").unwrap()).await.ok);
            let hk = exec.execute("hk_ok", &parse_dsl_line("hotkey ctrl+c").unwrap()).await;
            assert!(hk.ok, "hotkey after successful re-hold must succeed: {:?}", hk.error);
            assert!(exec.release_all().await.is_ok());
            std::thread::spawn(move || drop(exec)).join().unwrap();
        }

        // 3. Successful re-hold of a physical-key alias (`=` for `+` on `KEY_EQUAL`) clears the
        //    failed-release uncertainty on that physical key so `hotkey =+c` succeeds.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            assert!(exec.execute("hs", &parse_dsl_line("hold shift").unwrap()).await.ok);
            assert!(exec.execute("hl", &parse_dsl_line("hold left").unwrap()).await.ok);
            assert!(exec.execute("hp", &parse_dsl_line("hold plus").unwrap()).await.ok);
            state.lock().unwrap().fail_on_prefix =
                Some((vec!["key".into(), "--".into(), "13:0".into()], "transient key release error".into()));
            // `13:0` (`+`) fails transiently while `left` and `shift` release cleanly in later batches.
            assert!(exec.release_all().await.is_err());

            // While `+` is uncertain, `hotkey =+c` is rejected; re-holding `=` retires the stale
            // shifted `+` alias and confirms `=`, so `hotkey =+c` succeeds while `hotkey plus+c`
            // does NOT falsely treat shifted `+` as already held (still requires Shift).
            assert!(!exec.execute("hk_blocked", &parse_dsl_line("hotkey =+c").unwrap()).await.ok);
            assert!(exec.execute("h_eq", &parse_dsl_line("hold =").unwrap()).await.ok);
            let hk_eq = exec.execute("hk_eq", &parse_dsl_line("hotkey =+c").unwrap()).await;
            assert!(hk_eq.ok, "re-holding physical alias `=` must unblock `hotkey =+c`: {:?}", hk_eq.error);
            let hk_plus = exec.execute("hk_plus", &parse_dsl_line("hotkey plus+c").unwrap()).await;
            assert!(!hk_plus.ok, "re-holding unshifted `=` must not confirm shifted `+` without Shift");
            assert!(
                hk_plus.error.as_deref().unwrap_or("").contains("cannot hold shifted key"),
                "expected shifted-key rejection, got: {:?}",
                hk_plus.error
            );
            assert!(exec.release_all().await.is_ok());
            std::thread::spawn(move || drop(exec)).join().unwrap();
        }

        // 4. Holding `=` while `shift` and `+` are already confirmed preserves the existing
        //    physical `KEY_EQUAL` hold through `hotkey plus+c` without unwinding `13:0`.
        {
            let (exec, state) = ydotool_executor(hidpi_origin_display());
            for line in ["hold shift", "hold plus", "hold ="] {
                assert!(exec.execute(line, &parse_dsl_line(line).unwrap()).await.ok);
            }
            let before_hk = state.lock().unwrap().invocations.len();
            assert!(exec.execute("hk_keep", &parse_dsl_line("hotkey plus+c").unwrap()).await.ok);
            let during_hk = state.lock().unwrap().invocations[before_hk..].to_vec();
            assert_eq!(
                during_hk,
                vec![vec!["key", "--", "46:1"], vec!["key", "--", "46:0"]],
                "hotkey plus+c must reuse the confirmed KEY_EQUAL hold instead of pressing/releasing 13"
            );
            let before_release = state.lock().unwrap().release_attempts().len();
            assert!(exec.release_all().await.is_ok());
            let releases = state.lock().unwrap().release_attempts()[before_release..].to_vec();
            assert_eq!(releases.len(), 1);
            assert_eq!(releases[0].args, vec!["key", "--", "13:0", "42:0"]);
            std::thread::spawn(move || drop(exec)).join().unwrap();
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_runner_reaps_timed_out_children_without_leaving_zombies() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "opendyv-ydotool-runner-reap-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let pid_log = dir.join("pids.txt");
        let script = dir.join("fake-ydotool-stall");
        std::fs::write(
            &script,
            format!("#!/bin/sh\necho $$ >> '{}'\nPATH=/usr/bin:/bin exec sleep 10\n", pid_log.display()),
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

        let sock = dir.join(".ydotool_socket");
        let mut runner = ProcessYdotoolRunner::with_bin(script, sock);
        for _ in 0..8 {
            let err = runner
                .run_with_timeout(&["key".into(), "--".into(), "29:0".into()], Duration::from_millis(20))
                .unwrap_err();
            assert!(err.to_string().contains("timed out"), "unexpected error: {err}");
        }

        let pids: Vec<u32> = std::fs::read_to_string(&pid_log)
            .unwrap_or_default()
            .lines()
            .filter_map(|line| line.trim().parse::<u32>().ok())
            .collect();

        // Give the background reaper a brief moment to collect all SIGKILLed children.
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let zombies: Vec<u32> = pids
                .iter()
                .copied()
                .filter(|pid| {
                    std::fs::read_to_string(format!("/proc/{pid}/stat"))
                        .ok()
                        .and_then(|stat| stat.rsplit_once(") ").map(|(_, rest)| rest.starts_with('Z')))
                        .unwrap_or(false)
                })
                .collect();
            if zombies.is_empty() {
                break;
            }
            if Instant::now() >= deadline {
                panic!("timed-out ydotool children left as zombies: {zombies:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn background_reaper_collects_later_exited_child_while_earlier_child_is_still_running() {
        let (tx, rx) = std::sync::mpsc::channel();
        let reaper = std::thread::spawn(move || run_reaper_loop(rx));

        // Child 1 stays alive for a bit while child 2 exits immediately.
        let slow_child = Command::new("/bin/sh")
            .args(["-c", "PATH=/usr/bin:/bin exec sleep 5"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let slow_pid = slow_child.id();

        let fast_child = Command::new("/bin/sh")
            .args(["-c", "exit 0"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let fast_pid = fast_child.id();

        tx.send(slow_child).unwrap();
        tx.send(fast_child).unwrap();

        // Child 2 must be reaped (its `/proc/<pid>` entry disappears) promptly while child 1 is
        // still alive (not blocked behind child 1).
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if std::fs::metadata(format!("/proc/{fast_pid}")).is_err() {
                break;
            }
            if Instant::now() >= deadline {
                // SAFETY: sending SIGKILL to our own test child PID on cleanup.
                unsafe {
                    libc::kill(slow_pid as libc::pid_t, libc::SIGKILL);
                }
                drop(tx);
                let _ = reaper.join();
                panic!("later exited child {fast_pid} was not reaped while slow child {slow_pid} remained alive");
            }
            std::thread::sleep(Duration::from_millis(10));
        }

        // Confirm child 1 was still running when child 2 was collected, then clean up child 1.
        assert!(
            std::fs::metadata(format!("/proc/{slow_pid}")).is_ok(),
            "slow child {slow_pid} exited unexpectedly before assertion"
        );
        // SAFETY: sending SIGKILL to our own live test child PID.
        unsafe {
            libc::kill(slow_pid as libc::pid_t, libc::SIGKILL);
        }
        drop(tx);
        reaper.join().unwrap();
    }
}
