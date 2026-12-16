use std::ffi::{CStr, CString};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: u32 = 1;
const MINIMUM_ABI: libc::c_long = 9;

const WRITE_FILE: u64 = 1 << 1;
const REMOVE_DIR: u64 = 1 << 4;
const REMOVE_FILE: u64 = 1 << 5;
const MAKE_CHAR: u64 = 1 << 6;
const MAKE_DIR: u64 = 1 << 7;
const MAKE_REG: u64 = 1 << 8;
const MAKE_SOCK: u64 = 1 << 9;
const MAKE_FIFO: u64 = 1 << 10;
const MAKE_BLOCK: u64 = 1 << 11;
const MAKE_SYM: u64 = 1 << 12;
const REFER: u64 = 1 << 13;
const TRUNCATE: u64 = 1 << 14;
const IOCTL_DEV: u64 = 1 << 15;
const RESOLVE_UNIX: u64 = 1 << 16;
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
const SCOPE_SIGNAL: u64 = 1 << 1;

const FILE_WRITES: u64 = WRITE_FILE | TRUNCATE;
const TREE_WRITES: u64 = FILE_WRITES
    | REMOVE_DIR
    | REMOVE_FILE
    | MAKE_CHAR
    | MAKE_DIR
    | MAKE_REG
    | MAKE_SOCK
    | MAKE_FIFO
    | MAKE_BLOCK
    | MAKE_SYM
    | REFER;

#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

#[cfg(test)]
thread_local! {
    pub(super) static ABI_OVERRIDE: std::cell::Cell<Option<libc::c_long>> = const { std::cell::Cell::new(None) };
}

fn abi() -> io::Result<libc::c_long> {
    #[cfg(test)]
    if let Some(abi) = ABI_OVERRIDE.with(std::cell::Cell::get) {
        return if abi < 0 { Err(io::Error::from_raw_os_error(-abi as i32)) } else { Ok(abi) };
    }
    // SAFETY: a null attribute with size 0 and the version flag only queries the supported ABI.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    if abi < 0 { Err(io::Error::last_os_error()) } else { Ok(abi) }
}

/// Fails unless this kernel and CPU can confine ghost applications.
pub(super) fn check() -> Result<()> {
    let abi = match abi() {
        Ok(abi) => abi,
        Err(err) => bail!("ghost write confinement is unavailable: Landlock is not enabled in this kernel ({err})"),
    };
    ensure!(
        abi >= MINIMUM_ABI,
        "ghost write confinement is unavailable: Landlock ABI {abi} cannot stop applications from asking \
         services outside the ghost to write for them, ABI {MINIMUM_ABI} or newer is required"
    );
    filter::program().map(drop)
}

pub(super) struct Ruleset(OwnedFd);

impl Ruleset {
    /// Allows writes below `trees` and connections to the pathname `sockets`, nothing else.
    /// Device ioctls are refused on every device opened inside the domain, so a terminal stays untouched.
    pub fn new(trees: &[&Path], sockets: &[&Path]) -> Result<Self> {
        check()?;
        let attr = RulesetAttr {
            handled_access_fs: TREE_WRITES | IOCTL_DEV | RESOLVE_UNIX,
            handled_access_net: 0,
            scoped: SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL,
        };
        // SAFETY: attr is a valid ruleset attribute that outlives the call.
        let fd = unsafe { libc::syscall(libc::SYS_landlock_create_ruleset, &attr, size_of_val(&attr), 0u32) };
        if fd < 0 {
            return Err(io::Error::last_os_error()).context("cannot create the ghost Landlock ruleset");
        }
        // SAFETY: the kernel returned a new descriptor that nothing else owns.
        let this = Self(unsafe { OwnedFd::from_raw_fd(fd as RawFd) });
        for tree in trees {
            ensure!(tree.is_absolute(), "ghost writable path must be absolute");
            this.allow(tree, TREE_WRITES, libc::O_DIRECTORY)?;
        }
        for socket in sockets {
            ensure!(socket.is_absolute(), "ghost socket path must be absolute");
            this.allow(socket, RESOLVE_UNIX, 0)?;
        }
        this.allow(Path::new("/dev/null"), FILE_WRITES, 0)?;
        Ok(this)
    }

    fn allow(&self, path: &Path, access: u64, flags: i32) -> Result<()> {
        let name = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: name is a valid C string. O_PATH opens without following access checks on content.
        let raw = unsafe { libc::open(name.as_ptr(), libc::O_PATH | libc::O_CLOEXEC | libc::O_NOFOLLOW | flags) };
        if raw < 0 {
            return Err(io::Error::last_os_error()).with_context(|| format!("cannot open {}", path.display()));
        }
        // SAFETY: open returned a new descriptor that nothing else owns.
        let target = unsafe { OwnedFd::from_raw_fd(raw) };
        let rule = PathBeneathAttr { allowed_access: access, parent_fd: target.as_raw_fd() };
        // SAFETY: rule is a valid path-beneath attribute and both descriptors stay open through the call.
        let result =
            unsafe { libc::syscall(libc::SYS_landlock_add_rule, self.0.as_raw_fd(), RULE_PATH_BENEATH, &rule, 0u32) };
        if result < 0 {
            return Err(io::Error::last_os_error())
                .with_context(|| format!("cannot allow access to {}", path.display()));
        }
        Ok(())
    }
}

/// Everything an application needs to enter its ghost confinement between fork and exec.
pub(super) struct Confinement {
    ruleset: Ruleset,
    filter: Vec<libc::sock_filter>,
    procs: CString,
}

impl Confinement {
    pub fn new(trees: &[&Path], sockets: &[&Path], procs: &Path) -> Result<Self> {
        Ok(Self {
            ruleset: Ruleset::new(trees, sockets)?,
            filter: filter::program()?,
            procs: CString::new(procs.as_os_str().as_bytes())?,
        })
    }

    /// A `pre_exec` hook that only makes async-signal-safe syscalls on data prepared here.
    /// It starts a new session, so the application has no controlling terminal.
    /// It stays valid while this confinement lives.
    pub fn hook(&self) -> impl FnMut() -> io::Result<()> + Send + Sync + 'static {
        let (ruleset, filter, procs) = (self.ruleset.0.as_raw_fd(), self.filter.clone(), self.procs.clone());
        move || {
            // SAFETY: setsid takes no arguments. The child is not a group leader, so it gets a new session.
            if unsafe { libc::setsid() } < 0 {
                return Err(io::Error::last_os_error());
            }
            join(&procs)?;
            restrict(ruleset, &filter)
        }
    }
}

fn join(procs: &CStr) -> io::Result<()> {
    // SAFETY: procs is a valid C string, and the descriptor is closed before returning.
    unsafe {
        let fd = libc::open(procs.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let written = libc::write(fd, b"0".as_ptr().cast(), 1);
        let err = io::Error::last_os_error();
        libc::close(fd);
        if written != 1 {
            return Err(err);
        }
    }
    Ok(())
}

fn restrict(ruleset: RawFd, filter: &[libc::sock_filter]) -> io::Result<()> {
    let program = libc::sock_fprog { len: filter.len() as u16, filter: filter.as_ptr().cast_mut() };
    // SAFETY: each call takes integers, a descriptor the caller keeps open, or a program that outlives it.
    unsafe {
        if libc::syscall(libc::SYS_close_range, 3u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0u32) < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::syscall(libc::SYS_seccomp, libc::SECCOMP_SET_MODE_FILTER, 0u32, &program) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Landlock does not cover metadata, so a seccomp filter refuses the calls that change it on any file.
/// Filesystems keep adding ioctls that change metadata through read-only descriptors, so only ioctl families that
/// cannot reach file metadata pass, and the rest report ENOTTY. Landlock refuses device ioctls on top of that.
/// System V and POSIX IPC objects of other processes are refused, since Landlock does not scope them.
/// `clone3` could start a process in another cgroup, beyond freeze and kill, so it reports ENOSYS and libc falls
/// back to `clone`, which cannot choose a cgroup. Native AIO reports ENOSYS too, because a request
/// submitted before a freeze can still write afterwards. Terminal input injection is refused as well.
mod filter {
    use anyhow::{Result, bail};

    const LOAD: u16 = 0x20;
    const JEQ: u16 = 0x15;
    const JGE: u16 = 0x35;
    const AND: u16 = 0x54;
    const RET: u16 = 0x06;
    const NR: u32 = 0;
    const ARCH: u32 = 4;
    const ARG1_LOW: u32 = 24;
    const X32: u32 = 0x4000_0000;
    const IOC_TYPE: u32 = 0xff00;
    const ALLOWED_IOCTLS: [u32; 9] = [0x5400, 0x8900, 0x8b00, 0x0000, 0xb700, 0x6200, 0x3e00, 0xaa00, 0x2100];

    #[cfg(target_arch = "x86_64")]
    const AUDIT_ARCH: Option<u32> = Some(0xC000_003E);
    #[cfg(target_arch = "aarch64")]
    const AUDIT_ARCH: Option<u32> = Some(0xC000_00B7);
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    const AUDIT_ARCH: Option<u32> = None;

    #[derive(Clone, Copy)]
    enum To {
        Next,
        Allow,
        Deny,
        Kill,
        Unsupported,
        NotTerminal,
    }

    #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
    fn denied() -> Vec<i64> {
        let mut calls = vec![
            libc::SYS_fchmod,
            libc::SYS_fchmodat,
            452,
            libc::SYS_fchown,
            libc::SYS_fchownat,
            libc::SYS_utimensat,
            libc::SYS_setxattr,
            libc::SYS_lsetxattr,
            libc::SYS_fsetxattr,
            463,
            libc::SYS_removexattr,
            libc::SYS_lremovexattr,
            libc::SYS_fremovexattr,
            466,
            469,
            libc::SYS_io_uring_setup,
            libc::SYS_io_uring_enter,
            libc::SYS_io_uring_register,
            libc::SYS_shmget,
            libc::SYS_shmat,
            libc::SYS_shmdt,
            libc::SYS_shmctl,
            libc::SYS_msgget,
            libc::SYS_msgsnd,
            libc::SYS_msgrcv,
            libc::SYS_msgctl,
            libc::SYS_semget,
            libc::SYS_semop,
            libc::SYS_semtimedop,
            libc::SYS_semctl,
            libc::SYS_mq_open,
            libc::SYS_mq_unlink,
            libc::SYS_mq_timedsend,
            libc::SYS_mq_timedreceive,
            libc::SYS_mq_notify,
            libc::SYS_mq_getsetattr,
        ];
        #[cfg(target_arch = "x86_64")]
        calls.extend([
            libc::SYS_chmod,
            libc::SYS_chown,
            libc::SYS_lchown,
            libc::SYS_utime,
            libc::SYS_utimes,
            libc::SYS_futimesat,
        ]);
        calls
    }

    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    fn denied() -> Vec<i64> {
        Vec::new()
    }

    pub(super) fn program() -> Result<Vec<libc::sock_filter>> {
        let Some(arch) = AUDIT_ARCH else {
            bail!("ghost write confinement is unavailable on this CPU architecture");
        };
        let mut body =
            vec![(LOAD, ARCH, To::Next, To::Next), (JEQ, arch, To::Next, To::Kill), (LOAD, NR, To::Next, To::Next)];
        if cfg!(target_arch = "x86_64") {
            body.push((JGE, X32, To::Kill, To::Next));
        }
        body.extend(
            [libc::SYS_clone3, libc::SYS_io_setup, libc::SYS_io_submit]
                .map(|call| (JEQ, call as u32, To::Unsupported, To::Next)),
        );
        body.extend(denied().into_iter().map(|call| (JEQ, call as u32, To::Deny, To::Next)));
        body.extend([
            (JEQ, libc::SYS_ioctl as u32, To::Next, To::Allow),
            (LOAD, ARG1_LOW, To::Next, To::Next),
            (JEQ, libc::TIOCSTI as u32, To::Deny, To::Next),
            (JEQ, libc::TIOCLINUX as u32, To::Deny, To::Next),
            (AND, IOC_TYPE, To::Next, To::Next),
        ]);
        body.extend(ALLOWED_IOCTLS.map(|kind| (JEQ, kind, To::Allow, To::Next)));
        body.last_mut().unwrap().3 = To::NotTerminal;
        let end = body.len();
        let offset = |at: usize, to: To| -> u8 {
            let target = match to {
                To::Next => at + 1,
                To::Allow => end,
                To::Deny => end + 1,
                To::Kill => end + 2,
                To::Unsupported => end + 3,
                To::NotTerminal => end + 4,
            };
            (target - at - 1) as u8
        };
        let mut program: Vec<_> = body
            .iter()
            .enumerate()
            .map(|(at, &(code, k, yes, no))| libc::sock_filter { code, jt: offset(at, yes), jf: offset(at, no), k })
            .collect();
        program.extend([
            libc::sock_filter { code: RET, jt: 0, jf: 0, k: libc::SECCOMP_RET_ALLOW },
            libc::sock_filter { code: RET, jt: 0, jf: 0, k: libc::SECCOMP_RET_ERRNO | libc::EPERM as u32 },
            libc::sock_filter { code: RET, jt: 0, jf: 0, k: libc::SECCOMP_RET_KILL_PROCESS },
            libc::sock_filter { code: RET, jt: 0, jf: 0, k: libc::SECCOMP_RET_ERRNO | libc::ENOSYS as u32 },
            libc::sock_filter { code: RET, jt: 0, jf: 0, k: libc::SECCOMP_RET_ERRNO | libc::ENOTTY as u32 },
        ]);
        Ok(program)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    fn confined(trees: &[&Path], script: &str) -> std::process::Output {
        let ruleset = Ruleset::new(trees, &[]).unwrap();
        let (fd, filter) = (ruleset.0.as_raw_fd(), filter::program().unwrap());
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        // SAFETY: restrict only makes raw syscalls, and the ruleset outlives the spawn.
        unsafe {
            command.pre_exec(move || restrict(fd, &filter));
        }
        let output = command.output().unwrap();
        drop(ruleset);
        output
    }

    fn supported() -> bool {
        let supported = check().is_ok();
        if !supported {
            let error = Ruleset::new(&[Path::new("/")], &[]).err().unwrap().to_string();
            assert!(error.contains("confinement is unavailable"), "{error}");
        }
        supported
    }

    #[test]
    fn writes_outside_the_allowed_trees_fail() {
        if !supported() {
            return;
        }
        let base = tempfile::tempdir().unwrap();
        let inside = base.path().join("inside");
        let outside = base.path().join("outside");
        fs::create_dir(&inside).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("kept"), "original").unwrap();
        let script = format!(
            "set -u
            echo branch > '{i}/new' || exit 10
            mkdir '{i}/dir' && mv '{i}/new' '{i}/dir/moved' || exit 11
            echo quiet > /dev/null || exit 12
            if [ -d /dev/shm ]; then
                (echo shared > /dev/shm/opendyv-confine-$$) && exit 13
                mkdir /dev/shm/opendyv-confine-$$ && exit 14
            fi
            echo leak > '{o}/new' && exit 20
            (: > '{o}/kept') && exit 21
            truncate -s 0 '{o}/kept' && exit 22
            rm '{o}/kept' && exit 23
            mkdir '{o}/dir' && exit 24
            ln -s '{i}' '{o}/link' && exit 25
            mv '{i}/dir/moved' '{o}/moved' && exit 26
            ln '{i}/dir/moved' '{o}/hard' && exit 27
            ln '{o}/kept' '{i}/stolen' && exit 28
            chmod 600 '{o}/kept' && exit 29
            touch -m -d 2001-01-01 '{o}/kept' && exit 30
            chmod 600 '{i}/dir/moved' && exit 31
            exit 0",
            i = inside.display(),
            o = outside.display(),
        );
        let before = fs::metadata(outside.join("kept")).unwrap();
        let output = confined(&[&inside], &script);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(fs::read_to_string(inside.join("dir/moved")).unwrap(), "branch\n");
        assert_eq!(fs::read_to_string(outside.join("kept")).unwrap(), "original");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
        let after = fs::metadata(outside.join("kept")).unwrap();
        assert_eq!(after.permissions(), before.permissions());
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    }

    #[test]
    fn metadata_changes_and_io_uring_are_refused_through_any_descriptor() {
        if !supported() {
            return;
        }
        let base = tempfile::tempdir().unwrap();
        let outside = base.path().join("kept");
        fs::write(&outside, "original").unwrap();
        let before = fs::metadata(&outside).unwrap();
        let name = CString::new(outside.as_os_str().as_bytes()).unwrap();
        let ruleset = Ruleset::new(&[], &[]).unwrap();
        let (fd, filter) = (ruleset.0.as_raw_fd(), filter::program().unwrap());
        let file = fs::File::open(&outside).unwrap();
        fs::create_dir(base.path().join("empty")).unwrap();
        let dir = fs::File::open(base.path().join("empty")).unwrap();
        let errors = std::thread::spawn(move || {
            restrict(fd, &filter).unwrap();
            let raw = file.as_raw_fd();
            let errno = |result: libc::c_long| {
                if result < 0 { io::Error::last_os_error().raw_os_error() } else { Some(0) }
            };
            let attribute = c"user.opendyv".as_ptr();
            let mut flags: libc::c_long = 0;
            let mut params = [0u8; 120];
            let mut fsx = [0u8; 28];
            let mut policy = [0u8; 12];
            // SAFETY: every call gets a valid descriptor, a valid C string or a valid out buffer.
            unsafe {
                let errors = [
                    errno(libc::fchmod(raw, 0o600).into()),
                    errno(libc::fchown(raw, libc::getuid(), libc::getgid()).into()),
                    errno(libc::futimens(raw, std::ptr::null()).into()),
                    errno(libc::utimensat(libc::AT_FDCWD, name.as_ptr(), std::ptr::null(), 0).into()),
                    errno(libc::fsetxattr(raw, attribute, b"x".as_ptr().cast(), 1, 0).into()),
                    errno(libc::setxattr(name.as_ptr(), attribute, b"x".as_ptr().cast(), 1, 0).into()),
                    errno(libc::fremovexattr(raw, attribute).into()),
                    errno(libc::syscall(452, libc::AT_FDCWD, name.as_ptr(), 0o600, 0)),
                    errno(libc::syscall(libc::SYS_io_uring_setup, 1, params.as_mut_ptr())),
                    errno(libc::ioctl(raw, libc::TIOCSTI, c"x".as_ptr()).into()),
                    errno(libc::ioctl(raw, libc::TIOCLINUX, c"\x03".as_ptr()).into()),
                    errno(libc::shmget(libc::IPC_PRIVATE, 4096, 0o600).into()),
                    errno(libc::shmat(0, std::ptr::null(), 0) as libc::c_long),
                    errno(libc::msgget(libc::IPC_PRIVATE, 0o600).into()),
                    errno(libc::semget(libc::IPC_PRIVATE, 1, 0o600).into()),
                    errno(libc::syscall(libc::SYS_mq_open, c"opendyv".as_ptr(), libc::O_RDWR, 0, 0)),
                ];
                let ioctls = [
                    errno(libc::ioctl(raw, 0x4008_6602, &mut flags).into()),
                    errno(libc::ioctl(raw, 0x401c_5820, fsx.as_mut_ptr()).into()),
                    errno(libc::ioctl(raw, 0x4004_9409, raw).into()),
                    errno(libc::ioctl(dir.as_raw_fd(), 0x800c_6613, policy.as_mut_ptr()).into()),
                    errno(libc::ioctl(raw, 0x8008_6601, &mut flags).into()),
                    errno(libc::ioctl(raw, 0x4004_7211, &mut flags).into()),
                    errno(libc::ioctl(dir.as_raw_fd(), 0x4010_9705, policy.as_mut_ptr()).into()),
                ];
                let (mut pipe, mut queued) = ([0; 2], 0);
                assert_eq!(libc::pipe(pipe.as_mut_ptr()), 0);
                let allowed = [
                    errno(libc::ioctl(pipe[0], libc::FIONREAD, &mut queued).into()),
                    errno(libc::ioctl(raw, libc::FIOCLEX).into()),
                ];
                libc::close(pipe[0]);
                libc::close(pipe[1]);
                let mut args = [0u64; 11];
                args[0] = 0x2_0000_0000;
                args[10] = raw as u64;
                let mut context: libc::c_ulong = 0;
                let clone3 = [
                    errno(libc::syscall(libc::SYS_clone3, args.as_mut_ptr(), size_of_val(&args))),
                    errno(libc::syscall(libc::SYS_io_setup, 1, &mut context)),
                    errno(libc::syscall(libc::SYS_io_submit, context, 0, std::ptr::null::<usize>())),
                ];
                let spawned = std::process::Command::new("/bin/true").status().unwrap().success();
                (errors, ioctls, allowed, clone3, spawned)
            }
        })
        .join()
        .unwrap();
        drop(ruleset);
        let (errors, ioctls, allowed, clone3, spawned) = errors;
        assert_eq!(errors, [Some(libc::EPERM); 16]);
        assert_eq!(ioctls, [Some(libc::ENOTTY); 7]);
        assert_eq!(allowed, [Some(0); 2]);
        assert_eq!(clone3, [Some(libc::ENOSYS); 3]);
        assert!(spawned);
        let after = fs::metadata(&outside).unwrap();
        assert_eq!(after.permissions(), before.permissions());
        assert_eq!(after.modified().unwrap(), before.modified().unwrap());
    }

    #[test]
    fn outside_services_and_processes_are_unreachable() {
        if !supported() {
            return;
        }
        let base = tempfile::tempdir().unwrap();
        let outside = base.path().join("service");
        let allowed = base.path().join("allowed");
        let _service = std::os::unix::net::UnixListener::bind(&outside).unwrap();
        let _allowed = std::os::unix::net::UnixListener::bind(&allowed).unwrap();
        let abstract_name = format!("opendyv-confine-{}", std::process::id());
        let address = <std::os::unix::net::SocketAddr as std::os::linux::net::SocketAddrExt>::from_abstract_name(
            abstract_name.as_bytes(),
        )
        .unwrap();
        let _abstract = std::os::unix::net::UnixListener::bind_addr(&address).unwrap();
        let mut neighbour = Command::new("sleep").arg("10").spawn().unwrap();
        let inside = base.path().join("inside");
        fs::create_dir(&inside).unwrap();
        let ruleset = Ruleset::new(&[&inside], &[&allowed]).unwrap();
        let (fd, filter) = (ruleset.0.as_raw_fd(), filter::program().unwrap());
        let pid = neighbour.id() as i32;
        let errors = std::thread::spawn(move || {
            restrict(fd, &filter).unwrap();
            let own = inside.join("own");
            let listener = std::os::unix::net::UnixListener::bind(&own).unwrap();
            std::os::unix::net::UnixStream::connect(&own).unwrap();
            drop(listener);
            std::os::unix::net::UnixStream::connect(&allowed).unwrap();
            [
                std::os::unix::net::UnixStream::connect(&outside).unwrap_err().kind(),
                std::os::unix::net::UnixStream::connect_addr(&address).unwrap_err().kind(),
                // SAFETY: signal 0 only checks permission to signal pid.
                if unsafe { libc::kill(pid, 0) } < 0 {
                    io::Error::last_os_error().kind()
                } else {
                    io::ErrorKind::Other
                },
            ]
        })
        .join()
        .unwrap();
        drop(ruleset);
        assert_eq!(errors, [io::ErrorKind::PermissionDenied; 3]);
        neighbour.kill().unwrap();
        neighbour.wait().unwrap();
    }

    #[test]
    fn terminals_opened_inside_the_domain_cannot_be_changed() {
        if !supported() {
            return;
        }
        let (mut leader, mut follower) = (0, 0);
        // SAFETY: openpty fills both descriptors, and the null name, termios and size arguments are optional.
        let opened = unsafe {
            libc::openpty(&mut leader, &mut follower, std::ptr::null_mut(), std::ptr::null(), std::ptr::null())
        };
        assert_eq!(opened, 0);
        // SAFETY: openpty returned these descriptors and nothing else owns them.
        let (leader, follower) = unsafe { (OwnedFd::from_raw_fd(leader), OwnedFd::from_raw_fd(follower)) };
        let name = fs::read_link(format!("/proc/self/fd/{}", follower.as_raw_fd())).unwrap();
        let mut before = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: TIOCGWINSZ fills a winsize.
        assert_eq!(unsafe { libc::ioctl(follower.as_raw_fd(), libc::TIOCGWINSZ, &mut before) }, 0);
        let ruleset = Ruleset::new(&[], &[]).unwrap();
        let (fd, filter) = (ruleset.0.as_raw_fd(), filter::program().unwrap());
        let errors = std::thread::spawn(move || {
            restrict(fd, &filter).unwrap();
            let terminal = fs::OpenOptions::new().read(true).custom_flags(libc::O_NOCTTY).open(&name).unwrap();
            let size = libc::winsize { ws_row: 51, ws_col: 132, ws_xpixel: 0, ws_ypixel: 0 };
            // SAFETY: termios is plain integers and arrays, so all zero bytes is a valid value.
            let mut attributes: libc::termios = unsafe { std::mem::zeroed() };
            let errno = |result: i32| if result < 0 { io::Error::last_os_error().raw_os_error() } else { Some(0) };
            // SAFETY: each request gets a valid descriptor and a buffer of the type it expects.
            unsafe {
                [
                    errno(libc::ioctl(terminal.as_raw_fd(), libc::TIOCSWINSZ, &size)),
                    errno(libc::ioctl(terminal.as_raw_fd(), libc::TCGETS, &mut attributes)),
                    errno(libc::ioctl(terminal.as_raw_fd(), libc::TCSETS, &attributes)),
                    errno(libc::ioctl(terminal.as_raw_fd(), libc::TCFLSH, libc::TCIOFLUSH)),
                ]
            }
        })
        .join()
        .unwrap();
        drop(ruleset);
        assert_eq!(errors, [Some(libc::EACCES); 4]);
        let mut after = libc::winsize { ws_row: 0, ws_col: 0, ws_xpixel: 0, ws_ypixel: 0 };
        // SAFETY: TIOCGWINSZ fills a winsize.
        assert_eq!(unsafe { libc::ioctl(follower.as_raw_fd(), libc::TIOCGWINSZ, &mut after) }, 0);
        assert_eq!((after.ws_row, after.ws_col), (before.ws_row, before.ws_col));
        drop(leader);
    }

    #[test]
    fn inherited_descriptors_close_on_exec() {
        if !supported() {
            return;
        }
        let base = tempfile::tempdir().unwrap();
        let leaked = fs::File::create(base.path().join("leaked")).unwrap();
        // SAFETY: dup returns a new descriptor without close-on-exec, which this test owns.
        let raw = unsafe { libc::dup(leaked.as_raw_fd()) };
        assert!(raw >= 3);
        let output = confined(&[], &format!("(echo leak >&{raw}) 2>/dev/null && exit 40; exit 0"));
        // SAFETY: raw is the descriptor dup returned above.
        unsafe { libc::close(raw) };
        assert!(output.status.success(), "{output:?}");
        assert_eq!(fs::read_to_string(base.path().join("leaked")).unwrap(), "");
    }

    #[test]
    fn missing_or_old_landlock_refuses_to_build_a_ruleset() {
        let dir = tempfile::tempdir().unwrap();
        for (abi, expected) in [
            (libc::c_long::from(-libc::ENOSYS), "not enabled"),
            (libc::c_long::from(-libc::EOPNOTSUPP), "not enabled"),
            (8, "ABI 8"),
        ] {
            ABI_OVERRIDE.with(|cell| cell.set(Some(abi)));
            let error = Ruleset::new(&[dir.path()], &[]).err().unwrap().to_string();
            ABI_OVERRIDE.with(|cell| cell.set(None));
            assert!(error.contains("unavailable") && error.contains(expected), "{error}");
        }
        if supported() {
            assert!(Ruleset::new(&[Path::new("relative")], &[]).is_err());
            assert!(Ruleset::new(&[&dir.path().join("absent")], &[]).is_err());
            assert!(Ruleset::new(&[], &[&dir.path().join("absent")]).is_err());
        }
    }
}
