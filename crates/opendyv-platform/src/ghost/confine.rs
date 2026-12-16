use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

use anyhow::{Context, Result, bail, ensure};

const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: u32 = 1;
const MINIMUM_ABI: i64 = 9;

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
const RESOLVE_UNIX: u64 = 1 << 16;
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
const SCOPE_SIGNAL: u64 = 1 << 1;

const FILE_WRITES: u64 = WRITE_FILE | TRUNCATE;
const SHM_WRITES: u64 = FILE_WRITES | MAKE_REG | REMOVE_FILE;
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
    pub(super) static ABI_OVERRIDE: std::cell::Cell<Option<i64>> = const { std::cell::Cell::new(None) };
}

fn abi() -> io::Result<i64> {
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

pub(super) struct Ruleset(OwnedFd);

impl Ruleset {
    pub fn new(trees: &[&Path]) -> Result<Self> {
        let abi = match abi() {
            Ok(abi) => abi,
            Err(err) => bail!("ghost write confinement is unavailable: Landlock is not enabled in this kernel ({err})"),
        };
        ensure!(
            abi >= MINIMUM_ABI,
            "ghost write confinement is unavailable: Landlock ABI {abi} cannot stop applications from asking \
             services outside the ghost to write for them, ABI {MINIMUM_ABI} or newer is required"
        );
        let attr = RulesetAttr {
            handled_access_fs: TREE_WRITES | RESOLVE_UNIX,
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
        this.allow(Path::new("/dev/null"), FILE_WRITES, 0)?;
        let shm = Path::new("/dev/shm");
        if shm.is_dir() {
            this.allow(shm, SHM_WRITES, libc::O_DIRECTORY)?;
        }
        Ok(this)
    }

    fn allow(&self, path: &Path, access: u64, flags: i32) -> Result<()> {
        let name = CString::new(path.as_os_str().as_bytes())?;
        // SAFETY: name is a valid C string. O_PATH opens without following access checks on content.
        let raw = unsafe { libc::open(name.as_ptr(), libc::O_PATH | libc::O_CLOEXEC | flags) };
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
                .with_context(|| format!("cannot allow writes to {}", path.display()));
        }
        Ok(())
    }

    /// The descriptor for `enforce`, valid while this ruleset lives.
    pub fn fd(&self) -> RawFd {
        self.0.as_raw_fd()
    }
}

/// Runs between fork and exec, so it only makes async-signal-safe syscalls.
pub(super) fn enforce(ruleset: RawFd) -> io::Result<()> {
    // SAFETY: prctl and landlock_restrict_self take integer arguments and a descriptor the caller keeps open.
    unsafe {
        if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
        if libc::syscall(libc::SYS_landlock_restrict_self, ruleset, 0u32) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::process::CommandExt;
    use std::process::Command;

    fn confined(trees: &[&Path], script: &str) -> std::process::Output {
        let ruleset = Ruleset::new(trees).unwrap();
        let fd = ruleset.fd();
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        // SAFETY: enforce only makes raw syscalls, and the ruleset outlives the spawn.
        unsafe {
            command.pre_exec(move || enforce(fd));
        }
        let output = command.output().unwrap();
        drop(ruleset);
        output
    }

    fn supported() -> bool {
        let supported = abi().is_ok_and(|abi| abi >= MINIMUM_ABI);
        if !supported {
            let error = Ruleset::new(&[Path::new("/")]).err().unwrap().to_string();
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
                echo shared > /dev/shm/opendyv-confine-$$ && rm /dev/shm/opendyv-confine-$$ || exit 13
                mkdir /dev/shm/opendyv-confine-$$ && exit 28
            fi
            echo leak > '{o}/new' && exit 20
            (: > '{o}/kept') && exit 21
            truncate -s 0 '{o}/kept' && exit 22
            rm '{o}/kept' && exit 23
            mkdir '{o}/dir' && exit 24
            ln -s '{i}' '{o}/link' && exit 25
            mv '{i}/dir/moved' '{o}/moved' && exit 26
            ln '{i}/dir/moved' '{o}/hard' && exit 27
            exit 0",
            i = inside.display(),
            o = outside.display(),
        );
        let output = confined(&[&inside], &script);
        assert!(output.status.success(), "{output:?}");
        assert_eq!(fs::read_to_string(inside.join("dir/moved")).unwrap(), "branch\n");
        assert_eq!(fs::read_to_string(outside.join("kept")).unwrap(), "original");
        assert_eq!(fs::read_dir(&outside).unwrap().count(), 1);
    }

    #[test]
    fn outside_services_and_processes_are_unreachable() {
        if !supported() {
            return;
        }
        let base = tempfile::tempdir().unwrap();
        let outside = base.path().join("service");
        let _service = std::os::unix::net::UnixListener::bind(&outside).unwrap();
        let abstract_name = format!("opendyv-confine-{}", std::process::id());
        let address = <std::os::unix::net::SocketAddr as std::os::linux::net::SocketAddrExt>::from_abstract_name(
            abstract_name.as_bytes(),
        )
        .unwrap();
        let _abstract = std::os::unix::net::UnixListener::bind_addr(&address).unwrap();
        let mut neighbour = Command::new("sleep").arg("10").spawn().unwrap();
        let inside = base.path().join("inside");
        fs::create_dir(&inside).unwrap();
        let ruleset = Ruleset::new(&[&inside]).unwrap();
        let fd = ruleset.fd();
        let pid = neighbour.id() as i32;
        let errors = std::thread::spawn(move || {
            enforce(fd).unwrap();
            let own = inside.join("own");
            let listener = std::os::unix::net::UnixListener::bind(&own).unwrap();
            std::os::unix::net::UnixStream::connect(&own).unwrap();
            drop(listener);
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
    fn missing_or_old_landlock_refuses_to_build_a_ruleset() {
        let dir = tempfile::tempdir().unwrap();
        for (abi, expected) in
            [(-libc::ENOSYS as i64, "not enabled"), (-libc::EOPNOTSUPP as i64, "not enabled"), (8, "ABI 8")]
        {
            ABI_OVERRIDE.with(|cell| cell.set(Some(abi)));
            let error = Ruleset::new(&[dir.path()]).err().unwrap().to_string();
            ABI_OVERRIDE.with(|cell| cell.set(None));
            assert!(error.contains("unavailable") && error.contains(expected), "{error}");
        }
        if supported() {
            assert!(Ruleset::new(&[Path::new("relative")]).is_err());
            assert!(Ruleset::new(&[&dir.path().join("absent")]).is_err());
        }
    }
}
