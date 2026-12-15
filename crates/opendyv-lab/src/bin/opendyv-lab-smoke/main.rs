#[cfg(target_os = "linux")]
mod capture;
#[cfg(target_os = "linux")]
mod expect;
#[cfg(target_os = "linux")]
mod supervisor;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
mod x11;

#[cfg(all(test, target_os = "linux"))]
struct TestDir(std::path::PathBuf);

#[cfg(all(test, target_os = "linux"))]
impl TestDir {
    fn new() -> Self {
        let mut template = *b"/tmp/odv-test-XXXXXX\0";
        // SAFETY: mkdtemp replaces the six trailing Xs in this writable, NUL-terminated template.
        let path = unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) };
        assert!(!path.is_null(), "mkdtemp: {}", std::io::Error::last_os_error());
        Self(std::str::from_utf8(&template[..template.len() - 1]).unwrap().into())
    }
}

#[cfg(all(test, target_os = "linux"))]
impl std::ops::Deref for TestDir {
    type Target = std::path::Path;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[cfg(all(test, target_os = "linux"))]
impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[cfg(not(target_os = "linux"))]
fn main() -> std::process::ExitCode {
    eprintln!("opendyv-lab-smoke runs only on Linux");
    std::process::ExitCode::from(2)
}

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux::main()
}

#[cfg(target_os = "linux")]
pub use linux::{Context, DisplayProbe, HEIGHT, WIDTH, check_capture, probe_displays};

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeMap;
    use std::ffi::OsString;
    use std::fs::{self, DirBuilder};
    use std::io::{self, Write as _};
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::fs::{DirBuilderExt, FileTypeExt, OpenOptionsExt};
    use std::path::{Path, PathBuf};
    use std::process::ExitCode;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use anyhow::{Context as _, Result, bail};
    use clap::{Parser, ValueEnum};
    use opendyv_lab::fiducial::Pattern;
    use opendyv_platform::{
        DisplayCoordinateSpace, DisplayInfo, DisplayServer, detect_display_server, list_displays_detailed,
    };
    use serde::{Deserialize, Serialize};

    use crate::capture::{Comparison, Frame, compare};
    use crate::supervisor::{self, Interrupted, Supervisor, pause};
    use crate::{wayland, x11};

    pub const WIDTH: u32 = 1280;
    pub const HEIGHT: u32 = 720;
    const CAPTURE_RETRY: Duration = Duration::from_millis(250);
    const DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

    #[derive(Debug, Parser)]
    #[command(
        name = "opendyv-lab-smoke",
        about = "Start an isolated X11 or headless Wayland session, run opendyv-lab in it, and check capture and input"
    )]
    struct Args {
        #[arg(value_enum)]
        session: Session,

        #[arg(long, help = "opendyv-lab binary to test [default: the one next to this program]")]
        lab_bin: Option<PathBuf>,

        #[arg(long, help = "Keep the work directory (logs, captures, JSONL) after a pass")]
        keep: bool,

        #[arg(long, default_value_t = 20, help = "Seconds to wait for each step")]
        timeout: u64,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
    enum Session {
        X11,
        Wayland,
        #[value(name = "probe-displays", hide = true)]
        ProbeDisplays,
    }

    impl Session {
        fn name(self) -> &'static str {
            match self {
                Session::X11 => "x11",
                Session::Wayland => "wayland",
                Session::ProbeDisplays => "probe-displays",
            }
        }

        fn tools(self) -> &'static [&'static str] {
            match self {
                Session::X11 => x11::TOOLS,
                Session::Wayland => wayland::TOOLS,
                Session::ProbeDisplays => &[],
            }
        }
    }

    #[derive(Debug, Clone, Serialize, Deserialize)]
    pub struct DisplayProbe {
        pub display_server: DisplayServer,
        pub coordinate_space: DisplayCoordinateSpace,
        pub displays: Vec<DisplayInfo>,
        pub primary: DisplayInfo,
        pub geometry_authoritative: bool,
    }

    pub fn probe_displays(supervisor: &mut Supervisor, until: Instant) -> Result<DisplayProbe> {
        let exe = std::env::current_exe().context("cannot locate opendyv-lab-smoke for display probe")?;
        let output = supervisor.run_named("probe-displays", exe, ["probe-displays"], until)?;
        serde_json::from_slice(&output.stdout).context("cannot parse display probe JSON")
    }

    fn run_probe_displays() -> ExitCode {
        let display_server = detect_display_server();
        let discovery = match list_displays_detailed() {
            Ok(discovery) => discovery,
            Err(err) => {
                eprintln!("list_displays_detailed failed: {err}");
                return ExitCode::FAILURE;
            }
        };
        let primary = match discovery.primary_display() {
            Ok(primary) => primary,
            Err(err) => {
                eprintln!("primary_display failed: {err}");
                return ExitCode::FAILURE;
            }
        };
        let probe = DisplayProbe {
            display_server,
            coordinate_space: discovery.coordinate_space,
            displays: discovery.displays,
            primary,
            geometry_authoritative: discovery.geometry_authoritative,
        };
        if let Err(err) = serde_json::to_writer(io::stdout(), &probe) {
            eprintln!("cannot serialize display probe: {err}");
            return ExitCode::FAILURE;
        }
        ExitCode::SUCCESS
    }

    pub struct Context<'a> {
        pub lab_bin: &'a Path,
        pub timeout: Duration,
        pub say: &'a dyn Fn(&str),
        pub gap: &'a dyn Fn(&str),
    }

    pub fn check_capture(
        supervisor: &mut Supervisor,
        context: &Context,
        saved_at: &Path,
        mut grab: impl FnMut(&mut Supervisor, Instant) -> Result<Frame>,
    ) -> Result<Comparison> {
        let pattern = Pattern::new(WIDTH, HEIGHT).expect("the lab size is larger than the grid");
        let deadline = supervisor::deadline(context.timeout)?;
        let mut mismatch = None;
        loop {
            supervisor::check_interrupt()?;
            supervisor.check_daemons()?;
            if Instant::now() >= deadline {
                if let Some(comparison) = mismatch {
                    bail!("the capture does not show the fiducial: {comparison} (saved at {})", saved_at.display());
                }
                bail!("timed out waiting for the fiducial");
            }
            let comparison = compare(&grab(supervisor, deadline)?, &pattern)?;
            if comparison.matches() {
                if Instant::now() >= deadline {
                    bail!("timed out comparing the fiducial");
                }
                return Ok(comparison);
            }
            mismatch = Some(comparison);
            pause(CAPTURE_RETRY.min(deadline.saturating_duration_since(Instant::now())))?;
        }
    }

    struct Output {
        file: fs::File,
        socket: bool,
    }

    impl Output {
        fn open(stream: impl AsFd) -> io::Result<Self> {
            let mut file = fs::File::from(stream.as_fd().try_clone_to_owned()?);
            let kind = file.metadata()?.file_type();
            if kind.is_fifo() || kind.is_char_device() {
                // A dup shares O_NONBLOCK with the caller. Reopen to keep the flag private.
                file = fs::OpenOptions::new()
                    .write(true)
                    .custom_flags(libc::O_NONBLOCK | libc::O_NOCTTY)
                    .open(format!("/proc/self/fd/{}", file.as_raw_fd()))?;
            }
            Ok(Self { file, socket: kind.is_socket() })
        }

        fn write(&self, line: &str) -> io::Result<usize> {
            if !self.socket {
                return (&self.file).write(line.as_bytes());
            }
            // SAFETY: the file and the entire byte slice stay live for the send.
            let n = unsafe {
                libc::send(
                    self.file.as_raw_fd(),
                    line.as_ptr().cast(),
                    line.len(),
                    libc::MSG_DONTWAIT | libc::MSG_NOSIGNAL,
                )
            };
            if n < 0 { Err(io::Error::last_os_error()) } else { Ok(n as usize) }
        }
    }

    pub fn main() -> ExitCode {
        let args = Args::parse();
        if args.session == Session::ProbeDisplays {
            return run_probe_displays();
        }
        if let Err(error) = supervisor::take_over_signals_and_orphans() {
            let _ = writeln!(std::io::stderr(), "FAIL {}: {error:#}", args.session.name());
            return ExitCode::FAILURE;
        }
        let output = Output::open(io::stdout()).or_else(|_| Output::open(io::stderr())).ok();
        let session = args.session.name();
        let report = |line: &str| {
            if let Some(output) = &output {
                let _ = output.write(&format!("{line}\n"));
            }
        };
        let say = |line: &str| report(&format!("{session}: {line}"));
        let gap = |line: &str| report(&format!("GAP {session}: {line}"));
        let work = match WorkDir::create(session) {
            Ok(work) => work,
            Err(error) => {
                report(&format!("FAIL {session}: {error:#}"));
                return ExitCode::FAILURE;
            }
        };
        say(&format!("work directory {}", work.root.display()));

        let started = Instant::now();
        let mut supervisor = None;
        let outcome = prepare(&args, &work).and_then(|(lab_bin, env)| {
            let supervisor = supervisor.insert(Supervisor::new(&work.root, env)?);
            let context =
                Context { lab_bin: &lab_bin, timeout: Duration::from_secs(args.timeout), say: &say, gap: &gap };
            match args.session {
                Session::X11 => x11::run(supervisor, &context),
                Session::Wayland => wayland::run(supervisor, &context),
                Session::ProbeDisplays => unreachable!("handled before supervisor setup"),
            }
        });
        let cleanup = supervisor.as_mut().map(Supervisor::shutdown).unwrap_or_default();
        say(&format!("cleanup: {cleanup}"));

        let seconds = started.elapsed().as_secs_f64();
        let root = work.root.clone();
        drop(work);
        if args.keep {
            say(&format!("kept {}", root.display()));
        }
        let result = outcome.and_then(|()| {
            if !cleanup.left.is_empty() {
                bail!("processes outlived the session");
            }
            Ok(())
        });
        let deadline = Instant::now() + Duration::from_millis(250);
        loop {
            let interrupt = supervisor::check_interrupt().err();
            let (status, line) = match interrupt.as_ref().or(result.as_ref().err()) {
                None => (ExitCode::SUCCESS, format!("PASS {session} in {seconds:.1} s\n")),
                Some(error) => match error.downcast_ref::<Interrupted>() {
                    Some(Interrupted(signal)) => (
                        ExitCode::from(128u8.saturating_add(*signal as u8)),
                        format!("INTERRUPTED {session}: {error}; logs in {}\n", root.display()),
                    ),
                    None => (
                        ExitCode::FAILURE,
                        format!("FAIL {session}: {error:#}\nFAIL {session}: logs in {}\n", root.display()),
                    ),
                },
            };
            if let Some(output) = &output
                && let Err(error) = output.write(&line)
                && matches!(error.kind(), io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted)
                && Instant::now() < deadline
            {
                std::thread::sleep(Duration::from_millis(5));
                continue;
            }
            if status == ExitCode::SUCCESS
                && !args.keep
                && let Err(error) = fs::remove_dir_all(&root)
            {
                say(&format!("cannot remove {}: {error}", root.display()));
            }
            return status;
        }
    }

    fn prepare(args: &Args, work: &WorkDir) -> Result<(PathBuf, BTreeMap<OsString, OsString>)> {
        let path = std::env::var_os("PATH").unwrap_or_else(|| DEFAULT_PATH.into());
        let missing: Vec<&str> =
            args.session.tools().iter().copied().filter(|tool| find_in_path(&path, tool).is_none()).collect();
        if !missing.is_empty() {
            bail!("missing tools: {}; install them with lab/install-deps.sh", missing.join(", "));
        }
        let lab_bin = match &args.lab_bin {
            Some(path) => path.clone(),
            None => std::env::current_exe().context("cannot locate this program")?.with_file_name("opendyv-lab"),
        };
        if !lab_bin.is_file() {
            bail!("{} does not exist; build it with cargo build -p opendyv-lab --bins", lab_bin.display());
        }
        Ok((lab_bin.canonicalize()?, work.env(path)))
    }

    fn find_in_path(path: &std::ffi::OsStr, tool: &str) -> Option<PathBuf> {
        std::env::split_paths(path).map(|dir| dir.join(tool)).find(|candidate| candidate.is_file())
    }

    struct WorkDir {
        root: PathBuf,
        runtime: PathBuf,
    }

    impl Drop for WorkDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.runtime);
        }
    }

    impl WorkDir {
        fn create(session: &str) -> Result<Self> {
            let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_millis();
            let root = std::env::temp_dir().join(format!("opendyv-lab-smoke-{session}-{stamp}-{}", std::process::id()));
            let mut builder = DirBuilder::new();
            builder.mode(0o700);
            builder.create(&root).with_context(|| format!("cannot create {}", root.display()))?;
            for dir in ["home", "home/.config", "home/.cache", "home/.local/share", "home/.local/state", "tmp"] {
                builder.recursive(true).create(root.join(dir))?;
            }
            let runtime = PathBuf::from(format!("/tmp/odv-{stamp}-{}", std::process::id()));
            builder.recursive(false).create(&runtime).context("cannot create the private runtime directory")?;
            Ok(Self { root, runtime })
        }

        fn env(&self, path: OsString) -> BTreeMap<OsString, OsString> {
            let home = self.root.join("home");
            let runtime = &self.runtime;
            let mut env = BTreeMap::new();
            let mut set = |key: &str, value: OsString| env.insert(OsString::from(key), value);
            set("PATH", path);
            set("LANG", "C.UTF-8".into());
            set("HOME", home.clone().into());
            set("XDG_CONFIG_HOME", home.join(".config").into());
            set("XDG_CACHE_HOME", home.join(".cache").into());
            set("XDG_DATA_HOME", home.join(".local/share").into());
            set("XDG_STATE_HOME", home.join(".local/state").into());
            set("XDG_RUNTIME_DIR", runtime.clone().into());
            set("TMPDIR", self.root.join("tmp").into());
            set("DBUS_SESSION_BUS_ADDRESS", format!("unix:path={}", runtime.join("bus").display()).into());
            set("DBUS_SYSTEM_BUS_ADDRESS", format!("unix:path={}", runtime.join("no-system-bus").display()).into());
            env
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn a_full_pipe_returns_would_block_without_changing_the_callers_flags() {
            let (_reader, writer) = io::pipe().unwrap();
            let output = Output::open(&writer).unwrap();
            let flags = |file: &dyn AsFd| {
                let flags = unsafe { libc::fcntl(file.as_fd().as_raw_fd(), libc::F_GETFL) };
                assert!(flags >= 0);
                flags & libc::O_NONBLOCK
            };
            assert_eq!(flags(&writer), 0);
            assert_ne!(flags(&output.file), 0);
            let page = "x".repeat(4096);
            while output.write(&page).is_ok() {}
            assert_eq!(output.write("PASS\n").unwrap_err().kind(), io::ErrorKind::WouldBlock);
        }

        #[test]
        fn children_get_a_private_session_and_none_of_the_callers() {
            let work = WorkDir::create("test").unwrap();
            let env = work.env("/bin".into());
            for leaked in ["DISPLAY", "WAYLAND_DISPLAY", "SWAYSOCK", "XAUTHORITY"] {
                assert!(!env.contains_key(&OsString::from(leaked)), "{leaked} must not be set");
            }
            assert_eq!(env[&OsString::from("XDG_RUNTIME_DIR")], work.runtime);
            for (key, name) in [("DBUS_SESSION_BUS_ADDRESS", "bus"), ("DBUS_SYSTEM_BUS_ADDRESS", "no-system-bus")] {
                assert_eq!(
                    env[&OsString::from(key)],
                    OsString::from(format!("unix:path={}", work.runtime.join(name).display()))
                );
            }
            assert_eq!(env[&OsString::from("HOME")], work.root.join("home"));
            fs::remove_dir_all(&work.root).unwrap();
        }
    }
}
