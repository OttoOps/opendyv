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

use crate::PlatformError;
use crate::display::{DisplayCoordinateSpace, DisplayInfo};
use crate::input::InputDriver;
use crate::linux_evdev::{KEY_BACKSLASH, KEY_ENTER, KEY_LEFTSHIFT, KEY_TAB, evdev_for_key};

#[cfg(target_os = "linux")]
const YDOTOOL_SOCKET_PROBE_TIMEOUT: Duration = Duration::from_millis(200);
const YDOTOOL_CMD_TIMEOUT: Duration = Duration::from_secs(5);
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

#[cfg(not(target_os = "linux"))]
pub(crate) fn probe_unix_socket_reachable(_path: &Path, _timeout: Duration) -> bool {
    false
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
    let Some(reader) = pipe.as_mut() else {
        return;
    };
    let mut tmp = [0u8; 512];
    loop {
        if buf.len() >= cap {
            *pipe = None;
            return;
        }
        let max_read = (cap - buf.len()).min(tmp.len());
        match reader.read(&mut tmp[..max_read]) {
            Ok(0) => {
                *pipe = None;
                return;
            }
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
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
fn spawn_with_pidfd(cmd: &mut Command) -> Option<(std::process::Child, std::os::fd::OwnedFd)> {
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

    let mut child = cmd.spawn().ok()?;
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
        let _ = child.try_wait();
        return None;
    }

    // SAFETY: `msg` was populated by a successful `recvmsg` call.
    let cmsg = unsafe { libc::CMSG_FIRSTHDR(&raw const msg) };
    if cmsg.is_null() {
        let _ = child.try_wait();
        return None;
    }
    // SAFETY: `cmsg` is non-null and within `msg.msg_control`.
    let (level, ty, len) = unsafe { ((*cmsg).cmsg_level, (*cmsg).cmsg_type, (*cmsg).cmsg_len) };
    let expected_len = unsafe { libc::CMSG_LEN(std::mem::size_of::<libc::c_int>() as libc::c_uint) } as _;
    if level != libc::SOL_SOCKET || ty != libc::SCM_RIGHTS || len < expected_len {
        let _ = child.try_wait();
        return None;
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
        let _ = child.try_wait();
        return None;
    }
    // SAFETY: `received_fd` was just delivered to this process with `MSG_CMSG_CLOEXEC` and is uniquely owned here.
    let pidfd = unsafe { OwnedFd::from_raw_fd(received_fd) };
    Some((child, pidfd))
}

/// Signals the exact child task bound to `pidfd` via Linux `pidfd_send_signal(2)`, which is
/// immune to PID reuse, process-group changes (`setpgid`), concurrent reapers, and `SIGCHLD=SIG_IGN`.
#[cfg(target_os = "linux")]
fn pidfd_kill_and_try_reap(child: &mut std::process::Child, pidfd: std::os::fd::RawFd) {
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
    // Bound cleanup wait: wait briefly on `pidfd` readiness then reap non-blockingly so cleanup
    // never hangs even if the child is in uninterruptible sleep or was auto-reaped (`ECHILD`).
    let mut pfd = libc::pollfd { fd: pidfd, events: libc::POLLIN, revents: 0 };
    // SAFETY: `pfd` points to one initialized `pollfd` for the duration of `poll`.
    let _ = unsafe { libc::poll(&raw mut pfd, 1, 50) };
    let _ = child.try_wait();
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
    let pidfd = pidfd_owned.as_raw_fd();

    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    if stdout.as_ref().is_some_and(|p| !set_fd_nonblocking(p.as_raw_fd()))
        || stderr.as_ref().is_some_and(|p| !set_fd_nonblocking(p.as_raw_fd()))
    {
        drop(stdout);
        drop(stderr);
        pidfd_kill_and_try_reap(&mut child, pidfd);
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
            pidfd_kill_and_try_reap(&mut child, pidfd);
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

#[cfg(any(target_os = "linux", test))]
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
    let code = format!("0x{:02X}", action_bits | button_bits);
    Ok(vec!["click".into(), "--".into(), code])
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

/// Validates and plans literal text typing for `ydotool`.
///
/// Rejects NUL bytes, non-ASCII characters (which `ydotool type` silently corrupts while exiting
/// 0), and unsupported control characters upfront before emitting any events. Splits on `\`,
/// `\t`, and `\n` so plain ASCII runs use `type -- <run>` while backslashes and tab/newline are
/// emitted via explicit `key -- <code>:1 <code>:0` events, preventing `ydotool` 1.x backslash
/// escape processing (e.g. turning literal `A\tB` into a focus-changing Tab).
pub(crate) fn plan_ydotool_text(text: &str) -> Result<Vec<Vec<String>>, PlatformError> {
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
                invocations.push(argv_text(&text[start..idx])?);
            }
            invocations.push(argv_key_events(&[(code, true), (code, false)]));
        } else if plain_start.is_none() {
            plain_start = Some(idx);
        }
    }

    if let Some(start) = plain_start {
        invocations.push(argv_text(&text[start..])?);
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

pub(crate) trait YdotoolRunner: Send {
    fn run(&mut self, args: &[String]) -> Result<(), PlatformError>;
}

pub(crate) struct ProcessYdotoolRunner {
    socket_path: PathBuf,
}

impl ProcessYdotoolRunner {
    #[cfg(target_os = "linux")]
    pub(crate) fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }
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
    fn run(&mut self, args: &[String]) -> Result<(), PlatformError> {
        let mut child = Command::new("ydotool")
            .args(args)
            .env("YDOTOOL_SOCKET", &self.socket_path)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| PlatformError::Input(format!("failed to invoke ydotool: {e}")))?;

        let deadline = Instant::now() + YDOTOOL_CMD_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(PlatformError::Input(format!(
                            "ydotool timed out after {}s (check ydotoold on {})",
                            YDOTOOL_CMD_TIMEOUT.as_secs(),
                            self.socket_path.display()
                        )));
                    }
                    std::thread::sleep(YDOTOOL_POLL_INTERVAL);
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

        // `ydotool` 1.0.4 can exit 0 after ignoring a write error if `ydotoold` exits mid-command;
        // verify the daemon socket is still reachable before reporting success.
        #[cfg(target_os = "linux")]
        if !probe_unix_socket_reachable(&self.socket_path, Duration::from_millis(50)) {
            return Err(PlatformError::Input(format!(
                "ydotoold socket {} became unreachable during ydotool invocation",
                self.socket_path.display()
            )));
        }

        Ok(())
    }
}

pub(crate) struct YdotoolDriver<R: YdotoolRunner = ProcessYdotoolRunner> {
    runner: R,
    shift_held: bool,
    /// Keys/buttons whose `Press` failed (e.g. timeout) and whose immediate compensating
    /// `Release` also failed; retried by `release_pending_cleanup()` on `release_all` and `Drop`.
    unreleased_keys: Vec<u32>,
    unreleased_buttons: Vec<Button>,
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
        Self { runner, shift_held: false, unreleased_keys: Vec::new(), unreleased_buttons: Vec::new() }
    }
}

impl<R: YdotoolRunner> Drop for YdotoolDriver<R> {
    fn drop(&mut self) {
        let _ = self.release_pending_cleanup();
    }
}

impl<R: YdotoolRunner> InputDriver for YdotoolDriver<R> {
    fn move_mouse(&mut self, x: i32, y: i32, coordinate: Coordinate) -> Result<(), PlatformError> {
        let args = match coordinate {
            Coordinate::Abs => argv_move_abs(x, y),
            Coordinate::Rel => argv_move_rel(x, y),
        };
        self.runner.run(&args)
    }

    fn location(&self) -> Result<(i32, i32), PlatformError> {
        Err(PlatformError::Input("cursor location readback is unavailable under Wayland ydotool".into()))
    }

    fn button(&mut self, button: Button, direction: Direction) -> Result<(), PlatformError> {
        let args = argv_button(button, direction)?;
        let res = self.runner.run(&args);
        if res.is_err() && direction == Direction::Press {
            // A timed-out or failing `ydotool` press child may still have delivered button-down
            // to `ydotoold`; attempt immediate cleanup and retain for `release_all` if cleanup fails.
            let cleanup_ok = argv_button(button, Direction::Release).is_ok_and(|rel| self.runner.run(&rel).is_ok());
            if !cleanup_ok && !self.unreleased_buttons.contains(&button) {
                self.unreleased_buttons.push(button);
            }
        } else if res.is_ok() && direction == Direction::Release {
            self.unreleased_buttons.retain(|&b| b != button);
        }
        res
    }

    fn scroll(&mut self, length: i32, axis: Axis) -> Result<(), PlatformError> {
        if length == 0 {
            return Ok(());
        }
        // Linux evdev REL_WHEEL is positive for scroll-up and negative for scroll-down,
        // opposite to Skydive/enigo where positive dy scrolls down. REL_HWHEEL matches (+ = right).
        let (dx, dy) = match axis {
            Axis::Vertical => (0, length.saturating_neg()),
            Axis::Horizontal => (length, 0),
        };
        let args = argv_scroll(dx, dy);
        self.runner.run(&args)
    }

    fn validate_text(&self, text: &str) -> Result<(), PlatformError> {
        validate_ydotool_text(text)?;
        if self.shift_held {
            return Err(PlatformError::Input(
                "cannot run ydotool text while Shift is held (ydotool type releases Shift and cannot verify active Shift/CapsLock case); release Shift first".into(),
            ));
        }
        Ok(())
    }

    fn text(&mut self, text: &str) -> Result<(), PlatformError> {
        if text.is_empty() {
            return Ok(());
        }
        self.validate_text(text)?;
        for args in plan_ydotool_text(text)? {
            self.runner.run(&args)?;
        }
        Ok(())
    }

    fn key(&mut self, key: Key, direction: Direction) -> Result<(), PlatformError> {
        let mapped = evdev_for_key(key)?;
        let is_shift_key = matches!(key, Key::Shift | Key::LShift | Key::RShift);

        match direction {
            Direction::Press => {
                if mapped.needs_shift && !self.shift_held {
                    return Err(PlatformError::Input(format!(
                        "cannot hold shifted key {key:?} directly on ydotool; hold 'shift' separately"
                    )));
                }
                let args = argv_key_events(&[(mapped.code, true)]);
                if let Err(err) = self.runner.run(&args) {
                    // Best-effort release in case the child delivered key-down before timing out;
                    // retain for `release_all` / `Drop` retry if cleanup also fails.
                    if self.runner.run(&argv_key_events(&[(mapped.code, false)])).is_err()
                        && !self.unreleased_keys.contains(&mapped.code)
                    {
                        self.unreleased_keys.push(mapped.code);
                    }
                    return Err(err);
                }
                if is_shift_key {
                    self.shift_held = true;
                }
                Ok(())
            }
            Direction::Release => {
                let args = argv_key_events(&[(mapped.code, false)]);
                self.runner.run(&args)?;
                self.unreleased_keys.retain(|&c| c != mapped.code);
                if is_shift_key {
                    self.shift_held = false;
                }
                Ok(())
            }
            Direction::Click => {
                let args = if mapped.needs_shift && !self.shift_held {
                    argv_key_events(&[
                        (KEY_LEFTSHIFT, true),
                        (mapped.code, true),
                        (mapped.code, false),
                        (KEY_LEFTSHIFT, false),
                    ])
                } else {
                    argv_key_events(&[(mapped.code, true), (mapped.code, false)])
                };
                self.runner.run(&args)?;
                if is_shift_key {
                    self.shift_held = false;
                }
                Ok(())
            }
        }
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

    fn release_pending_cleanup(&mut self) -> Result<(), PlatformError> {
        let mut first_err: Option<PlatformError> = None;

        let keys = std::mem::take(&mut self.unreleased_keys);
        for code in keys.into_iter().rev() {
            if let Err(err) = self.runner.run(&argv_key_events(&[(code, false)])) {
                self.unreleased_keys.push(code);
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        let buttons = std::mem::take(&mut self.unreleased_buttons);
        for button in buttons.into_iter().rev() {
            let res = argv_button(button, Direction::Release).and_then(|args| self.runner.run(&args));
            if let Err(err) = res {
                self.unreleased_buttons.push(button);
                if first_err.is_none() {
                    first_err = Some(err);
                }
            }
        }

        match first_err {
            Some(err) => Err(err),
            None => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, parse_dsl_line};

    use super::*;
    use crate::input::{CoordMode, DesktopCommandExecutor, DriverFactory, ExecutorConfig, InputBackendKind};
    use crate::overlay::OverlayState;

    #[derive(Default)]
    struct MockYdotoolState {
        invocations: Vec<Vec<String>>,
        fail_on_prefix: Option<(Vec<String>, String)>,
        fail_all: Option<String>,
    }

    struct MockYdotoolRunner {
        state: Arc<Mutex<MockYdotoolState>>,
    }

    impl YdotoolRunner for MockYdotoolRunner {
        fn run(&mut self, args: &[String]) -> Result<(), PlatformError> {
            let mut st = self.state.lock().unwrap();
            if let Some(msg) = &st.fail_all {
                return Err(PlatformError::Input(msg.clone()));
            }
            if let Some((prefix, msg)) = &st.fail_on_prefix
                && args.starts_with(prefix)
            {
                let msg = msg.clone();
                st.fail_on_prefix = None;
                return Err(PlatformError::Input(msg));
            }
            st.invocations.push(args.to_vec());
            Ok(())
        }
    }

    fn ydotool_executor(display: DisplayInfo) -> (DesktopCommandExecutor, Arc<Mutex<MockYdotoolState>>) {
        let state = Arc::new(Mutex::new(MockYdotoolState::default()));
        let state_clone = Arc::clone(&state);
        let factory: DriverFactory = Box::new(move |_| {
            Ok((
                Box::new(YdotoolDriver::with_runner(MockYdotoolRunner { state: state_clone })) as Box<dyn InputDriver>,
                CoordMode::WaylandYdotoolPhysical,
            ))
        });
        let exec = DesktopCommandExecutor::new_with_driver_factory(
            ExecutorConfig { dry_run: false, display, force_backend: Some(InputBackendKind::LinuxYdotool) },
            Arc::new(OverlayState::new()),
            factory,
            CoordMode::WaylandYdotoolPhysical,
        )
        .unwrap();
        (exec, state)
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
            plan_ydotool_text("A\\tB").unwrap(),
            vec![vec!["type", "--", "A"], vec!["key", "--", "43:1", "43:0"], vec!["type", "--", "tB"],]
        );
        assert_eq!(
            plan_ydotool_text("a\tb\nc").unwrap(),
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
        assert!(!probe_unix_socket_reachable(&dgram_sock, Duration::from_millis(200)));

        // 2. Legacy ydotoold 0.1.x binds AF_UNIX / SOCK_STREAM; reject it at non-default paths
        // because legacy ydotool 0.1.8 hard-codes `/tmp/.ydotool_socket` and ignores `$YDOTOOL_SOCKET`.
        let stream_sock = dir.join("legacy.sock");
        let listener = UnixListener::bind(&stream_sock).unwrap();
        assert!(!probe_unix_socket_reachable(&stream_sock, Duration::from_millis(200)));
        drop(listener);

        let _ = std::fs::remove_dir_all(&dir);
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
            vec!["mousemove", "--wheel", "--", "0", "-2"],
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
}
