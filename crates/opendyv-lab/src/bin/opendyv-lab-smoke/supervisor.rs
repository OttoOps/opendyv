use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::os::fd::RawFd;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicI32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};

const POLL: Duration = Duration::from_millis(20);
const TERM_GRACE: Duration = Duration::from_secs(3);
const KILL_GRACE: Duration = Duration::from_secs(3);
const HANDED_FD: RawFd = 3;

static SIGNAL: AtomicI32 = AtomicI32::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Interrupted(pub i32);

impl fmt::Display for Interrupted {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "interrupted by {}", signal_name(self.0))
    }
}

impl std::error::Error for Interrupted {}

/// Configures a child `Command` with the smoke supervisor's process-isolation guarantees:
/// unblocks inherited signals (such as `SIGTERM`), places the child in its own process group,
/// sets `PR_SET_PDEATHSIG(SIGKILL)`, verifies the parent is still alive, and optionally exposes
/// `handed_fd` as descriptor `HANDED_FD`.
pub fn configure_child_isolation(command: &mut Command, parent: i32, handed_fd: Option<RawFd>) {
    // SAFETY: the hook runs between fork and exec and calls only async-signal-safe functions.
    unsafe {
        command.pre_exec(move || {
            let mut empty: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&mut empty);
            let rc = libc::pthread_sigmask(libc::SIG_SETMASK, &empty, std::ptr::null_mut());
            if rc != 0 {
                return Err(io::Error::from_raw_os_error(rc));
            }
            if libc::setpgid(0, 0) != 0 || libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::getppid() != parent {
                return Err(io::Error::from_raw_os_error(libc::ESRCH));
            }
            match handed_fd {
                Some(HANDED_FD) if libc::fcntl(HANDED_FD, libc::F_SETFD, 0) != 0 => {
                    return Err(io::Error::last_os_error());
                }
                Some(fd) if fd != HANDED_FD && libc::dup2(fd, HANDED_FD) < 0 => {
                    return Err(io::Error::last_os_error());
                }
                _ => {}
            }
            Ok(())
        });
    }
}

pub fn signal_name(signal: i32) -> String {
    match signal {
        libc::SIGINT => "SIGINT".into(),
        libc::SIGTERM => "SIGTERM".into(),
        libc::SIGHUP => "SIGHUP".into(),
        libc::SIGKILL => "SIGKILL".into(),
        other => format!("signal {other}"),
    }
}

pub fn take_over_signals_and_orphans() -> Result<()> {
    // Unreaped direct children must retain their PIDs until our waitpid call.
    if unsafe { libc::signal(libc::SIGCHLD, libc::SIG_DFL) } == libc::SIG_ERR {
        return Err(io::Error::last_os_error()).context("cannot reset SIGCHLD");
    }
    fs::read("/proc/thread-self/children").context("cannot enumerate child processes")?;
    let set = stop_signals();
    // SAFETY: plain libc calls on a sigset owned by this frame; the mask is set before any thread starts.
    let rc = unsafe { libc::pthread_sigmask(libc::SIG_BLOCK, &set, std::ptr::null_mut()) };
    if rc != 0 {
        return Err(io::Error::from_raw_os_error(rc)).context("cannot block stop signals");
    }
    thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            loop {
                let mut signal = 0;
                // SAFETY: sigwait only reads the set and writes the caught signal number.
                if unsafe { libc::sigwait(&set, &mut signal) } == 0 {
                    SIGNAL.store(signal, Ordering::SeqCst);
                }
            }
        })
        .context("cannot start the signal thread")?;
    // SAFETY: PR_SET_CHILD_SUBREAPER takes an integer flag and touches no memory.
    if unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) } != 0 {
        return Err(io::Error::last_os_error()).context("cannot become a child subreaper");
    }
    Ok(())
}

fn stop_signals() -> libc::sigset_t {
    // SAFETY: sigemptyset initialises the zeroed set before sigaddset reads it.
    unsafe {
        let mut set: libc::sigset_t = std::mem::zeroed();
        libc::sigemptyset(&mut set);
        for signal in [libc::SIGINT, libc::SIGTERM, libc::SIGHUP] {
            libc::sigaddset(&mut set, signal);
        }
        set
    }
}

pub fn check_interrupt() -> Result<()> {
    match SIGNAL.load(Ordering::SeqCst) {
        0 => Ok(()),
        signal => Err(Interrupted(signal).into()),
    }
}

pub fn deadline(timeout: Duration) -> Result<Instant> {
    Instant::now().checked_add(timeout).context("timeout exceeds the monotonic clock range")
}

pub fn pause(duration: Duration) -> Result<()> {
    let deadline = deadline(duration)?;
    while Instant::now() < deadline {
        check_interrupt()?;
        thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
    check_interrupt()
}

pub struct ExpectedDaemon {
    name: String,
    pid: i32,
    log: PathBuf,
}

impl ExpectedDaemon {
    pub fn interrupt(&self) -> Result<()> {
        self.signal(libc::SIGINT)
    }

    pub fn terminate(&self) -> Result<()> {
        self.signal(libc::SIGTERM)
    }

    fn signal(&self, signal: i32) -> Result<()> {
        if self.pid <= 1 || wait_nohang(self.pid)?.is_some() {
            bail!("{} exited before {}", self.name, signal_name(signal));
        }
        // SAFETY: only the supervisor reaps this direct child, so its PID cannot be reused here.
        if unsafe { libc::kill(self.pid, signal) } != 0 {
            return Err(io::Error::last_os_error()).context("cannot interrupt supervised child");
        }
        Ok(())
    }
}

struct Daemon {
    name: String,
    pid: i32,
    log: PathBuf,
}

pub struct ToolOutput {
    pub status: i32,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

impl ToolOutput {
    pub fn success(&self) -> bool {
        libc::WIFEXITED(self.status) && libc::WEXITSTATUS(self.status) == 0
    }

    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
}

#[derive(Debug, Default)]
pub struct Cleanup {
    pub stopped: usize,
    pub killed: Vec<String>,
    pub left: Vec<String>,
}

impl fmt::Display for Cleanup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} process(es) stopped", self.stopped)?;
        if !self.killed.is_empty() {
            write!(f, ", {} needed SIGKILL ({})", self.killed.len(), self.killed.join(", "))?;
        }
        if self.left.is_empty() {
            write!(f, ", none left")
        } else {
            write!(f, ", STILL RUNNING: {}", self.left.join(", "))
        }
    }
}

pub struct Supervisor {
    dir: PathBuf,
    env: BTreeMap<OsString, OsString>,
    daemons: Vec<Daemon>,
    exited: HashMap<i32, i32>,
    tools_run: usize,
    me: i32,
    active: bool,
    after_shutdown: Vec<Box<dyn FnOnce()>>,
}

impl Supervisor {
    pub fn new(dir: &Path, env: BTreeMap<OsString, OsString>) -> Result<Self> {
        fs::create_dir(dir.join("logs")).context("cannot create the log directory")?;
        Ok(Self {
            dir: dir.to_owned(),
            env,
            daemons: Vec::new(),
            exited: HashMap::new(),
            tools_run: 0,
            me: std::process::id() as i32,
            active: false,
            after_shutdown: Vec::new(),
        })
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn set_env(&mut self, key: &str, value: impl AsRef<OsStr>) {
        self.env.insert(key.into(), value.as_ref().to_owned());
    }

    pub fn remove_env(&mut self, key: &str) -> Option<OsString> {
        self.env.remove(OsStr::new(key))
    }

    pub fn env(&self, key: &str) -> Option<&OsStr> {
        self.env.get(OsStr::new(key)).map(OsString::as_os_str)
    }

    pub fn env_vars(&self) -> &BTreeMap<OsString, OsString> {
        &self.env
    }

    pub fn take_exit_status(&mut self, pid: i32) -> Option<i32> {
        self.reap();
        self.exited.remove(&pid)
    }

    fn command<I, S>(&self, program: &OsStr, args: I, extra_env: &[(&str, &str)], handed_fd: Option<RawFd>) -> Command
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut command = Command::new(program);
        command.args(args).env_clear().envs(&self.env).stdin(Stdio::null());
        for (key, value) in extra_env {
            command.env(key, value);
        }
        configure_child_isolation(&mut command, self.me, handed_fd);
        command
    }

    pub fn start<I, S>(&mut self, name: &str, program: impl AsRef<OsStr>, args: I) -> Result<i32>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.start_with(name, program, args, &[], None)
    }

    pub fn start_with<I, S>(
        &mut self,
        name: &str,
        program: impl AsRef<OsStr>,
        args: I,
        extra_env: &[(&str, &str)],
        handed_fd: Option<RawFd>,
    ) -> Result<i32>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let command = self.command(program.as_ref(), args, extra_env, handed_fd);
        self.start_daemon(name, command, None)
    }

    pub fn start_piped(
        &mut self,
        name: &str,
        program: impl AsRef<OsStr>,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Result<(i32, io::PipeWriter, io::PipeReader)> {
        let (stdin, input) = io::pipe()?;
        let (output, stdout) = io::pipe()?;
        let mut command = self.command(program.as_ref(), args, extra_env, None);
        command.stdin(stdin);
        let pid = self.start_daemon(name, command, Some(stdout.into()))?;
        Ok((pid, input, output))
    }

    pub fn start_terminal(
        &mut self,
        name: &str,
        program: &Path,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Result<(i32, File)> {
        use std::os::fd::FromRawFd;
        let (mut master, mut slave) = (-1, -1);
        // SAFETY: openpty initializes two owned descriptors on success. Null arguments select defaults.
        let (terminal, child) = unsafe {
            if libc::openpty(&mut master, &mut slave, std::ptr::null_mut(), std::ptr::null(), std::ptr::null()) != 0 {
                return Err(io::Error::last_os_error().into());
            }
            (File::from_raw_fd(master), File::from_raw_fd(slave))
        };
        // SAFETY: both descriptors remain live through the calls.
        if unsafe { libc::fcntl(master, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
            || unsafe { libc::fcntl(slave, libc::F_SETFD, libc::FD_CLOEXEC) } < 0
            || unsafe { libc::fcntl(master, libc::F_SETFL, libc::O_NONBLOCK) } < 0
        {
            return Err(io::Error::last_os_error().into());
        }
        let mut command = self.command(program.as_os_str(), args, extra_env, None);
        command.stdin(child.try_clone()?);
        let pid = self.start_daemon(name, command, Some(child.into()))?;
        Ok((pid, terminal))
    }

    fn start_daemon(&mut self, name: &str, mut command: Command, stdout: Option<Stdio>) -> Result<i32> {
        check_interrupt()?;
        let log = self.dir.join("logs").join(format!("{name}.log"));
        let file = File::create(&log).with_context(|| format!("cannot create {}", log.display()))?;
        let stdout = match stdout {
            Some(pipe) => pipe,
            None => file.try_clone()?.into(),
        };
        let child = command.stdout(stdout).stderr(file).spawn().with_context(|| format!("cannot start {name}"))?;
        let pid = child.id() as i32;
        drop(child);
        self.active = true;
        self.daemons.push(Daemon { name: name.to_owned(), pid, log });
        Ok(pid)
    }

    pub fn run<I, S>(&mut self, program: &str, args: I, deadline: Instant) -> Result<ToolOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.run_named(program, OsStr::new(program), args, deadline)
    }

    pub fn run_named<I, S>(
        &mut self,
        name: &str,
        program: impl AsRef<OsStr>,
        args: I,
        deadline: Instant,
    ) -> Result<ToolOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.run_named_with(name, program, args, &[], deadline)
    }

    pub fn run_named_with<I, S>(
        &mut self,
        name: &str,
        program: impl AsRef<OsStr>,
        args: I,
        extra_env: &[(&str, &str)],
        deadline: Instant,
    ) -> Result<ToolOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let output = self.try_run_named_with(name, program, args, extra_env, deadline)?;
        if output.success() {
            return Ok(output);
        }
        bail!("{name} failed ({}): {}", describe_status(output.status), output.stderr.trim())
    }

    pub fn try_run<I, S>(&mut self, program: &str, args: I, deadline: Instant) -> Result<ToolOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.try_run_named_with(program, OsStr::new(program), args, &[], deadline)
    }

    pub fn try_run_named_with<I, S>(
        &mut self,
        name: &str,
        program: impl AsRef<OsStr>,
        args: I,
        extra_env: &[(&str, &str)],
        deadline: Instant,
    ) -> Result<ToolOutput>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        check_interrupt()?;
        self.active = true;
        if Instant::now() >= deadline {
            bail!("timed out before starting {name}");
        }
        self.tools_run += 1;
        let base = self.dir.join("logs").join(format!("tool-{:03}-{name}", self.tools_run));
        let (out_path, err_path) = (base.with_extension("out"), base.with_extension("err"));
        let child = self
            .command(program.as_ref(), args, extra_env, None)
            .stdout(File::create(&out_path)?)
            .stderr(File::create(&err_path)?)
            .spawn()
            .with_context(|| format!("cannot run {name}"))?;
        let pid = child.id() as i32;
        drop(child);
        let status = loop {
            let stop = check_interrupt()
                .err()
                .or_else(|| (Instant::now() >= deadline).then(|| anyhow!("timed out waiting for {name}")));
            if let Some(error) = stop {
                signal_child(pid, libc::SIGKILL);
                return Err(error);
            }
            if let Some(status) = wait_nohang(pid)? {
                break status;
            }
            thread::sleep(Duration::from_millis(5).min(deadline.saturating_duration_since(Instant::now())));
        };
        let output = ToolOutput {
            status,
            stdout: fs::read(&out_path)?,
            stderr: String::from_utf8_lossy(&fs::read(&err_path)?).into_owned(),
        };
        if Instant::now() >= deadline {
            bail!("timed out waiting for {name}");
        }
        Ok(output)
    }

    pub fn check_daemons(&mut self) -> Result<()> {
        if self.daemons.is_empty() {
            return Ok(());
        }
        self.reap();
        for daemon in &self.daemons {
            if let Some(status) = self.exited.get(&daemon.pid) {
                bail!(
                    "{} exited early ({}); last lines of {}:\n{}",
                    daemon.name,
                    describe_status(*status),
                    daemon.log.display(),
                    tail(&daemon.log, 15)
                );
            }
        }
        Ok(())
    }

    pub fn expect_daemon_exit(&mut self, pid: i32) -> Result<ExpectedDaemon> {
        let daemon = self
            .daemons
            .iter()
            .position(|d| d.pid == pid)
            .map(|idx| self.daemons.remove(idx))
            .ok_or_else(|| anyhow!("unknown daemon pid {pid}"))?;
        Ok(ExpectedDaemon { name: daemon.name, pid: daemon.pid, log: daemon.log })
    }

    pub fn kill_daemon(&mut self, pid: i32, deadline: Instant) -> Result<()> {
        let daemon = self.expect_daemon_exit(pid)?;
        daemon.signal(libc::SIGKILL)?;
        self.wait_for_exit(daemon, deadline, |status| {
            libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL
        })?;
        Ok(())
    }

    pub fn finish_expected_daemon(&mut self, daemon: ExpectedDaemon, deadline: Instant) -> Result<i32> {
        self.wait_for_exit(daemon, deadline, |status| libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0)
    }

    pub fn finish_rejected(&mut self, daemon: ExpectedDaemon, until: Instant) -> Result<()> {
        self.wait_for_exit(daemon, until, |status| libc::WIFEXITED(status) && libc::WEXITSTATUS(status) != 0).map(drop)
    }

    fn wait_for_exit(
        &mut self,
        daemon: ExpectedDaemon,
        deadline: Instant,
        expected: impl Fn(i32) -> bool,
    ) -> Result<i32> {
        let pid = daemon.pid;
        loop {
            check_interrupt()?;
            self.reap();
            if let Some(status) = self.exited.remove(&pid) {
                if expected(status) {
                    return Ok(status);
                }
                bail!(
                    "{} exited with failure ({}); last lines of {}:\n{}",
                    daemon.name,
                    describe_status(status),
                    daemon.log.display(),
                    tail(&daemon.log, 15)
                );
            }
            if Instant::now() >= deadline {
                signal_child(pid, libc::SIGKILL);
                bail!(
                    "timed out waiting for {} to exit; last lines of {}:\n{}",
                    daemon.name,
                    daemon.log.display(),
                    tail(&daemon.log, 15)
                );
            }
            thread::sleep(Duration::from_millis(5).min(deadline.saturating_duration_since(Instant::now())));
        }
    }

    pub fn wait_for<T>(
        &mut self,
        timeout: Duration,
        what: &str,
        mut poll: impl FnMut(&mut Self, Instant) -> Result<Option<T>>,
    ) -> Result<T> {
        let deadline = deadline(timeout)?;
        let check_time = || {
            if Instant::now() >= deadline {
                bail!("timed out after {timeout:?} waiting for {what}");
            }
            Ok(())
        };
        loop {
            check_interrupt()?;
            self.check_daemons()?;
            check_time()?;
            let value = poll(self, deadline)?;
            check_time()?;
            if let Some(value) = value {
                return Ok(value);
            }
            thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
        }
    }

    fn reap(&mut self) -> bool {
        loop {
            let mut status = 0;
            // SAFETY: waitpid writes the status of a reaped child into a local.
            let pid = unsafe { libc::waitpid(-1, &mut status, libc::WNOHANG) };
            if pid == 0 {
                return false;
            }
            if pid < 0 {
                return io::Error::last_os_error().raw_os_error() == Some(libc::ECHILD);
            }
            self.exited.insert(pid, status);
        }
    }

    pub fn after_shutdown(&mut self, cleanup: impl FnOnce() + 'static) {
        self.after_shutdown.push(Box::new(cleanup));
    }

    pub fn shutdown(&mut self) -> Cleanup {
        self.active = false;
        let started = Instant::now();
        let mut signalled = HashSet::new();
        let mut killed = BTreeSet::new();
        let mut left = Vec::new();
        while !self.reap() {
            let children = direct_children();
            if started.elapsed() > TERM_GRACE + KILL_GRACE {
                left = children.iter().map(ToString::to_string).collect();
                if left.is_empty() {
                    left.push("waitpid could not confirm all children exited".into());
                }
                break;
            }
            for pid in children {
                if started.elapsed() >= TERM_GRACE {
                    signal_child(pid, libc::SIGKILL);
                    killed.insert(pid);
                } else if signalled.insert(pid) {
                    signal_child(pid, libc::SIGTERM);
                }
            }
            thread::sleep(POLL);
        }
        signalled.extend(&killed);
        let cleanups = std::mem::take(&mut self.after_shutdown);
        if left.is_empty() {
            cleanups.into_iter().for_each(|cleanup| cleanup());
        }
        Cleanup { stopped: signalled.len(), killed: killed.iter().map(ToString::to_string).collect(), left }
    }
}

impl Drop for Supervisor {
    fn drop(&mut self) {
        if self.active {
            self.shutdown();
        }
    }
}

fn direct_children() -> Vec<i32> {
    let mut children = Vec::new();
    if let Ok(tasks) = fs::read_dir("/proc/self/task") {
        for task in tasks.flatten() {
            if let Ok(pids) = fs::read_to_string(task.path().join("children")) {
                children.extend(pids.split_whitespace().filter_map(|pid| pid.parse::<i32>().ok()));
            }
        }
    }
    children
}

pub fn process_group_empty(leader: i32) -> Result<bool> {
    if leader <= 1 {
        bail!("invalid process group leader {leader}");
    }
    // SAFETY: signal zero checks group membership without delivering a signal.
    if unsafe { libc::kill(-leader, 0) } == 0 {
        return Ok(false);
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(true);
    }
    Err(error).context("cannot check child process group")
}

fn signal_child(pid: i32, signal: i32) {
    // Only this thread reaps. A live direct child cannot release its PID between waitpid and kill.
    if pid > 0 && matches!(wait_nohang(pid), Ok(None)) {
        unsafe { libc::kill(pid, signal) };
    }
}

fn wait_nohang(pid: i32) -> Result<Option<i32>> {
    let mut status = 0;
    // SAFETY: waitpid writes the status of the given child into a local.
    match unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) } {
        0 => Ok(None),
        reaped if reaped == pid => Ok(Some(status)),
        _ => Err(io::Error::last_os_error()).context("cannot wait for a tool"),
    }
}

pub fn describe_status(status: i32) -> String {
    if libc::WIFEXITED(status) {
        format!("exit code {}", libc::WEXITSTATUS(status))
    } else if libc::WIFSIGNALED(status) {
        format!("killed by {}", signal_name(libc::WTERMSIG(status)))
    } else {
        format!("wait status {status}")
    }
}

pub fn tail(path: &Path, lines: usize) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let all: Vec<&str> = text.lines().collect();
    all[all.len().saturating_sub(lines)..].join("\n")
}

#[cfg(test)]
pub(crate) static TEST_PROCESSES: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scratch_directories_are_private_and_logs_cannot_be_reused() {
        use std::os::unix::fs::PermissionsExt;

        let dir = crate::TestDir::new();
        let path = dir.to_path_buf();
        assert_eq!(dir.metadata().unwrap().permissions().mode() & 0o777, 0o700);
        fs::create_dir(dir.join("logs")).unwrap();
        assert!(Supervisor::new(&dir, BTreeMap::new()).is_err());
        drop(dir);
        assert!(!path.exists());
    }

    #[test]
    fn late_poll_success_is_rejected() {
        let dir = crate::TestDir::new();
        let mut supervisor = Supervisor::new(&dir, BTreeMap::new()).unwrap();
        let error = supervisor
            .wait_for(Duration::from_millis(10), "a slow poll", |_, until| {
                thread::sleep(until.saturating_duration_since(Instant::now()));
                Ok(Some(()))
            })
            .unwrap_err();
        assert!(error.to_string().contains("timed out"));
    }

    #[test]
    fn shutdown_stops_children_and_the_grandchildren_they_orphan() {
        let _serial = TEST_PROCESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // SAFETY: PR_SET_CHILD_SUBREAPER takes an integer flag and touches no memory.
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) }, 0);
        let dir = crate::TestDir::new();
        let env = BTreeMap::from([("PATH".into(), std::env::var_os("PATH").unwrap_or_default())]);
        let mut supervisor = Supervisor::new(&dir, env).unwrap();
        supervisor
            .start("shell", "sh", ["-c", "trap '' TERM; setsid sleep 300 & sleep 300 & echo ready; wait"])
            .unwrap();
        supervisor.start("plain", "sleep", ["300"]).unwrap();
        supervisor
            .wait_for(Duration::from_secs(5), "the grandchildren", |_, _| {
                Ok(tail(&dir.join("logs/shell.log"), 1).contains("ready").then_some(()))
            })
            .unwrap();
        let cleanup = supervisor.shutdown();
        assert!(cleanup.left.is_empty(), "{cleanup}");
        assert!(cleanup.stopped >= 4, "{cleanup}");
        assert!(direct_children().is_empty());
        assert!(cleanup.killed.len() >= 3);
    }

    #[test]
    fn after_shutdown_cleanups_run_once_the_children_are_gone() {
        let _serial = TEST_PROCESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = crate::TestDir::new();
        let env = BTreeMap::from([("PATH".into(), std::env::var_os("PATH").unwrap_or_default())]);
        let mut supervisor = Supervisor::new(&dir, env).unwrap();
        let pid = supervisor.start("plain", "sleep", ["300"]).unwrap();
        let seen = std::rc::Rc::new(std::cell::Cell::new(None));
        let record = seen.clone();
        supervisor.after_shutdown(move || record.set(Some(Path::new(&format!("/proc/{pid}")).exists())));
        assert!(supervisor.shutdown().left.is_empty());
        assert_eq!(seen.get(), Some(false));
    }

    #[test]
    fn a_clean_exit_can_leave_a_worker_in_the_process_group() {
        let _serial = TEST_PROCESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        assert_eq!(unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) }, 0);
        let dir = crate::TestDir::new();
        let env = BTreeMap::from([("PATH".into(), std::env::var_os("PATH").unwrap_or_default())]);
        let mut supervisor = Supervisor::new(&dir, env).unwrap();
        let pid = supervisor.start("launcher", "sh", ["-c", "sleep 300 & exit 0"]).unwrap();
        let child = supervisor.expect_daemon_exit(pid).unwrap();
        supervisor.finish_expected_daemon(child, deadline(Duration::from_secs(5)).unwrap()).unwrap();
        assert!(!process_group_empty(pid).unwrap());
        assert!(supervisor.shutdown().left.is_empty());
        assert!(process_group_empty(pid).unwrap());
    }

    #[test]
    fn a_daemon_that_dies_is_reported_with_its_log() {
        let _serial = TEST_PROCESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = crate::TestDir::new();
        let env = BTreeMap::from([("PATH".into(), std::env::var_os("PATH").unwrap_or_default())]);
        let mut supervisor = Supervisor::new(&dir, env).unwrap();
        supervisor.start("doomed", "sh", ["-c", "echo going down; exit 3"]).unwrap();
        let error =
            supervisor.wait_for(Duration::from_secs(5), "nothing", |_, _| Ok(None::<()>)).unwrap_err().to_string();
        assert!(error.contains("doomed exited early (exit code 3)"), "{error}");
        assert!(error.contains("going down"), "{error}");
        supervisor.shutdown();
    }

    #[test]
    fn tools_see_only_the_given_environment() {
        let _serial = TEST_PROCESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = crate::TestDir::new();
        let env = BTreeMap::from([
            ("PATH".into(), std::env::var_os("PATH").unwrap_or_default()),
            ("DISPLAY".into(), ":4242".into()),
        ]);
        let mut supervisor = Supervisor::new(&dir, env).unwrap();
        let output =
            supervisor.run("env", std::iter::empty::<&str>(), deadline(Duration::from_secs(5)).unwrap()).unwrap();
        let mut names: Vec<String> =
            output.stdout_text().lines().filter_map(|line| line.split_once('=')).map(|(k, _)| k.to_owned()).collect();
        names.sort();
        assert_eq!(names, ["DISPLAY", "PATH"]);
        assert!(output.stdout_text().contains("DISPLAY=:4242"));
    }

    #[test]
    fn finish_expected_daemon_handles_early_clean_exit_and_reports_failures() {
        let _serial = TEST_PROCESSES.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = crate::TestDir::new();
        let env = BTreeMap::from([("PATH".into(), std::env::var_os("PATH").unwrap_or_default())]);
        let mut supervisor = Supervisor::new(&dir, env).unwrap();

        let ok_pid = supervisor.start("quick-ok", "sh", ["-c", "exit 0"]).unwrap();
        let expected_ok = supervisor.expect_daemon_exit(ok_pid).unwrap();
        // Child exits before parent calls `check_daemons()` or `finish_expected_daemon()`.
        thread::sleep(Duration::from_millis(100));
        supervisor.check_daemons().unwrap();
        let status = supervisor.finish_expected_daemon(expected_ok, deadline(Duration::from_secs(5)).unwrap()).unwrap();
        assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);

        let fail_pid = supervisor.start("quick-fail", "sh", ["-c", "echo boom; exit 7"]).unwrap();
        let expected_fail = supervisor.expect_daemon_exit(fail_pid).unwrap();
        let err = supervisor
            .finish_expected_daemon(expected_fail, deadline(Duration::from_secs(5)).unwrap())
            .unwrap_err()
            .to_string();
        assert!(err.contains("exit code 7") && err.contains("boom"), "{err}");
        supervisor.shutdown();
    }
}
