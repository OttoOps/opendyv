use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[cfg(unix)]
use anyhow::anyhow;
use anyhow::{Context, Result, ensure};

#[cfg(unix)]
use super::accounts::Exclusivity;
use same_file::Handle;

const SNAP: &str = "snap";
const FLATPAK: &str = "flatpak";
const HOMEBREW: &str = "Homebrew (brew)";
const WINGET: &str = "WinGet (winget upgrade)";
const SCOOP: &str = "Scoop (scoop update)";
const APT: &str = "apt (dpkg)";
const RPM: &str = "your RPM package manager";
const SYSTEM: &str = "your system package manager or the original installer";
const CARGO_INSTALL: &str = "Cargo (cargo install)";
const CARGO_SOURCE: &str = "Cargo (rebuild from source)";
const MANAGERS: [&str; 10] = [SNAP, FLATPAK, HOMEBREW, WINGET, SCOOP, APT, RPM, SYSTEM, CARGO_INSTALL, CARGO_SOURCE];

pub(super) fn known_manager(label: &str) -> Option<&'static str> {
    MANAGERS.into_iter().find(|manager| *manager == label)
}

pub(super) enum Install {
    Managed(&'static str),
    Standalone(Standalone),
}

pub(super) struct Standalone {
    pub path: PathBuf,
    image: Handle,
    _lock: File,
    #[cfg(windows)]
    _directory: File,
}

pub(super) fn running() -> Result<PathBuf> {
    let exe = env::current_exe().context("cannot locate the running opendyv binary")?;
    exe.canonicalize().context("cannot resolve the running opendyv binary")
}

pub(super) fn managed(path: &Path) -> Result<Option<&'static str>> {
    if let Some(manager) = classify(
        path,
        |key| env::var_os(key),
        |program, flag| cfg!(target_os = "linux") && package_owned_or_uncertain(program, flag, path),
    ) {
        return Ok(Some(manager));
    }
    #[cfg(windows)]
    if super::windows::winget_owns(path).context("cannot establish WinGet ownership, update manually")? {
        return Ok(Some(WINGET));
    }
    Ok(None)
}

pub(super) fn detect() -> Result<Install> {
    let path = running()?;
    if let Some(manager) = managed(&path)? {
        return Ok(Install::Managed(manager));
    }
    let dir = path.parent().context("missing installation directory")?;
    #[cfg(target_os = "linux")]
    let image = Handle::from_path("/proc/self/exe")?;
    #[cfg(not(target_os = "linux"))]
    let image = Handle::from_path(&path)?;
    let metadata = image.as_file().metadata()?;
    ensure!(
        metadata.is_file() && !metadata.permissions().readonly(),
        "installation binary {} is not a writable file, update manually",
        path.display()
    );
    #[cfg(unix)]
    let lock = File::open(dir)?;
    #[cfg(unix)]
    {
        let uid = unsafe { libc::geteuid() };
        for (kind, target, file) in [("binary", path.as_path(), image.as_file()), ("directory", dir, &lock)] {
            let entry = Entry::read(file)
                .with_context(|| format!("cannot inspect installation {kind} {}", target.display()))?;
            vet(&entry, uid, |gid| super::accounts::exclusivity(uid, gid))
                .map_err(|problem| anyhow!("installation {kind} {} {problem}, update manually", target.display()))?;
        }
    }
    #[cfg(windows)]
    let (directory, lock) = super::windows::preflight(dir, image.as_file())?;
    lock.try_lock().context("cannot lock installation, another opendyv update may be running")?;
    let install = Standalone {
        path,
        image,
        _lock: lock,
        #[cfg(windows)]
        _directory: directory,
    };
    install.check_target()?;
    Ok(Install::Standalone(install))
}

#[cfg(unix)]
struct Entry {
    mode: u32,
    uid: u32,
    gid: u32,
    links: u64,
    directory: bool,
    acl: bool,
}

#[cfg(unix)]
impl Entry {
    fn read(file: &File) -> std::io::Result<Self> {
        use std::os::unix::fs::MetadataExt;
        let metadata = file.metadata()?;
        #[cfg(target_os = "linux")]
        let acl = access_list(file)?;
        #[cfg(not(target_os = "linux"))]
        let acl = false;
        Ok(Self {
            mode: metadata.mode(),
            uid: metadata.uid(),
            gid: metadata.gid(),
            links: metadata.nlink(),
            directory: metadata.is_dir(),
            acl,
        })
    }
}

#[cfg(unix)]
#[derive(Debug, PartialEq)]
enum Unsafe {
    Owner(u32),
    WorldWritable,
    AccessList,
    SetId,
    HardLinks(u64),
    NotExecutable,
    ReadOnly,
    Unwritable,
    GroupWritable(u32, Exclusivity),
}

#[cfg(unix)]
impl std::fmt::Display for Unsafe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Owner(uid) => write!(f, "is owned by uid {uid}, not the current user"),
            Self::WorldWritable => f.write_str("is world-writable"),
            Self::AccessList => f.write_str("has an extended access control list"),
            Self::SetId => f.write_str("has the setuid or setgid bit set"),
            Self::HardLinks(links) => write!(f, "has {links} hard links"),
            Self::NotExecutable => f.write_str("is not executable by its owner"),
            Self::ReadOnly => f.write_str("is not writable by its owner"),
            Self::Unwritable => f.write_str("is not writable and searchable by its owner"),
            Self::GroupWritable(gid, Exclusivity::Shared) => {
                write!(f, "is writable by group {gid}, which is not exclusive to the current user")
            }
            Self::GroupWritable(gid, _) => {
                write!(f, "is writable by group {gid}, which cannot be confirmed as exclusive to the current user")
            }
        }
    }
}

#[cfg(unix)]
fn vet(entry: &Entry, uid: u32, exclusivity: impl Fn(u32) -> Exclusivity) -> Result<(), Unsafe> {
    if entry.uid != uid {
        return Err(Unsafe::Owner(entry.uid));
    }
    if entry.mode & 0o002 != 0 {
        return Err(Unsafe::WorldWritable);
    }
    if entry.acl {
        return Err(Unsafe::AccessList);
    }
    if entry.directory {
        if entry.mode & 0o300 != 0o300 {
            return Err(Unsafe::Unwritable);
        }
    } else if entry.mode & 0o6000 != 0 {
        return Err(Unsafe::SetId);
    } else if entry.links != 1 {
        return Err(Unsafe::HardLinks(entry.links));
    } else if entry.mode & 0o100 == 0 {
        return Err(Unsafe::NotExecutable);
    } else if entry.mode & 0o200 == 0 {
        return Err(Unsafe::ReadOnly);
    }
    match entry.mode & 0o020 {
        0 => Ok(()),
        _ => match exclusivity(entry.gid) {
            Exclusivity::Exclusive => Ok(()),
            other => Err(Unsafe::GroupWritable(entry.gid, other)),
        },
    }
}

#[cfg(target_os = "linux")]
fn access_list(file: &File) -> std::io::Result<bool> {
    use std::os::fd::AsRawFd;
    let size =
        unsafe { libc::fgetxattr(file.as_raw_fd(), c"system.posix_acl_access".as_ptr(), std::ptr::null_mut(), 0) };
    if size >= 0 {
        return Ok(true);
    }
    let error = std::io::Error::last_os_error();
    match error.raw_os_error() {
        Some(libc::ENODATA | libc::ENOTSUP) => Ok(false),
        _ => Err(error),
    }
}

impl Standalone {
    #[cfg(unix)]
    pub fn preserve_permissions(&self, file: &File) -> Result<()> {
        use std::os::unix::fs::{MetadataExt, fchown};
        #[cfg(target_os = "linux")]
        ensure!(
            matches!(access_list(file), Ok(false)),
            "cannot safely preserve installation access controls, update manually"
        );
        let original = self.image.as_file().metadata()?;
        if original.gid() != file.metadata()?.gid() {
            fchown(file, None, Some(original.gid())).context("cannot preserve installation group")?;
        }
        file.set_permissions(original.permissions())?;
        Ok(())
    }

    pub fn check_target(&self) -> Result<()> {
        ensure!(
            self.path.symlink_metadata()?.is_file() && Handle::from_path(&self.path)? == self.image,
            "installation changed during update, run opendyv update again"
        );
        Ok(())
    }
}

fn package_owned_or_uncertain(program: &str, flag: &str, path: &Path) -> bool {
    let result = Command::new(program).args([flag, "--"]).arg(path).env("LC_ALL", "C").stdin(Stdio::null()).output();
    match result {
        Err(err) => err.kind() != std::io::ErrorKind::NotFound,
        Ok(out) if out.status.code() == Some(1) => match flag {
            "-S" => !out.stderr.starts_with(b"dpkg-query: no path found matching pattern "),
            _ => !out.stdout.ends_with(b" is not owned by any package\n"),
        },
        Ok(_) => true,
    }
}

fn classify(
    exe: &Path,
    env: impl Fn(&str) -> Option<OsString>,
    owns: impl Fn(&str, &str) -> bool,
) -> Option<&'static str> {
    if exe.starts_with("/snap") || exe.starts_with("/var/lib/snapd/snap") || env("SNAP").is_some() {
        return Some(SNAP);
    }
    if exe.starts_with("/app") || env("FLATPAK_ID").is_some() {
        return Some(FLATPAK);
    }
    if exe.ancestors().any(|dir| dir.ends_with("Cellar") || dir.ends_with("Caskroom")) {
        return Some(HOMEBREW);
    }
    let in_tree = |manager: &str, folders: &[&str]| {
        exe.ancestors().any(|dir| {
            dir.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| folders.iter().any(|name| name.eq_ignore_ascii_case(s)))
                && dir
                    .parent()
                    .and_then(Path::file_name)
                    .is_some_and(|name| name.eq_ignore_ascii_case(std::ffi::OsStr::new(manager)))
        })
    };
    let under = |root: OsString| {
        !root.is_empty() && (exe.starts_with(&root) || fs::canonicalize(root).is_ok_and(|dir| exe.starts_with(dir)))
    };
    if in_tree("WinGet", &["Packages", "Links"])
        || env("LOCALAPPDATA").is_some_and(|root| {
            let link = Path::new(&root).join("Microsoft/WinGet/Links/opendyv.exe");
            same_file::is_same_file(link, exe).unwrap_or(false)
        })
    {
        return Some(WINGET);
    }
    if in_tree("scoop", &["apps", "shims"]) || ["SCOOP", "SCOOP_GLOBAL"].iter().filter_map(|key| env(key)).any(under) {
        return Some(SCOOP);
    }
    if owns("/usr/bin/dpkg-query", "-S") {
        return Some(APT);
    }
    if owns("/usr/bin/rpm", "-qf") {
        return Some(RPM);
    }
    if ["/bin", "/sbin", "/usr", "/opt", "/nix/store", "/System", "/Applications"]
        .iter()
        .any(|root| exe.starts_with(root))
        || ["ProgramFiles", "ProgramFiles(x86)", "ProgramData", "SystemRoot"]
            .iter()
            .filter_map(|key| env(key))
            .any(under)
    {
        return Some(SYSTEM);
    }
    let dir = exe.parent()?;
    if dir.ends_with("bin") && cargo_installed(dir.parent()?, exe) {
        return Some(CARGO_INSTALL);
    }
    let target = env("CARGO_TARGET_DIR").filter(|p| !p.is_empty()).and_then(|p| Path::new(&p).canonicalize().ok());
    if target.is_some_and(|root| exe.starts_with(root))
        || dir.join(".cargo-lock").is_file()
        || dir.join(".fingerprint").is_dir()
        || (dir.ancestors().any(|d| d.ends_with("target")) && (dir.ends_with("debug") || dir.ends_with("release")))
    {
        return Some(CARGO_SOURCE);
    }
    None
}

#[cfg(any(windows, test))]
pub(super) fn portable_install(exe: &Path, value: impl Fn(&str) -> std::io::Result<OsString>) -> std::io::Result<bool> {
    let kind = match value("WinGetInstallerType") {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        result => result?,
    };
    if !kind.eq_ignore_ascii_case(std::ffi::OsStr::new("portable")) {
        return Ok(false);
    }
    let location = PathBuf::from(value("InstallLocation")?);
    if !location.is_absolute() {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    match location.canonicalize() {
        Ok(root) => Ok(exe.starts_with(root)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

fn cargo_installed(root: &Path, exe: &Path) -> bool {
    let Some(name) = exe.file_name().and_then(|n| n.to_str()) else { return false };
    let file = match File::open(root.join(".crates2.json")) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            return fs::exists(root.join(".crates.toml")).unwrap_or(true);
        }
        Err(_) => return true,
    };
    let Ok(data) = serde_json::from_reader::<_, serde_json::Value>(file) else { return true };
    data["installs"].as_object().is_none_or(|installs| {
        installs
            .values()
            .any(|package| package["bins"].as_array().is_some_and(|bins| bins.iter().any(|bin| bin == name)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn entry(mode: u32, uid: u32, links: u64) -> Entry {
        let directory = mode & 0o170000 == 0o040000;
        Entry { mode, uid, gid: 1234, links, directory, acl: false }
    }

    #[cfg(unix)]
    #[test]
    fn group_write_needs_a_group_exclusive_to_the_owner() {
        let lookup = |answer| {
            move |gid| {
                assert_eq!(gid, 1234);
                answer
            }
        };
        let never = |_| panic!("group lookup without group write");
        for (mode, links) in [(0o100755, 1), (0o100750, 1), (0o100700, 1), (0o040755, 2), (0o040700, 7)] {
            assert_eq!(vet(&entry(mode, 1000, links), 1000, never), Ok(()), "{mode:o}");
        }
        for (mode, links) in [(0o100775, 1), (0o100770, 1), (0o040775, 2), (0o042770, 3)] {
            let target = entry(mode, 1000, links);
            assert_eq!(vet(&target, 1000, lookup(Exclusivity::Exclusive)), Ok(()), "{mode:o}");
            for answer in [Exclusivity::Shared, Exclusivity::Unconfirmed] {
                assert_eq!(vet(&target, 1000, lookup(answer)), Err(Unsafe::GroupWritable(1234, answer)), "{mode:o}");
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn unsafe_entries_fail_whatever_their_group() {
        let exclusive = |_| Exclusivity::Exclusive;
        for (mode, uid, links, problem) in [
            (0o100755, 0, 1, Unsafe::Owner(0)),
            (0o040775, 1001, 2, Unsafe::Owner(1001)),
            (0o100757, 1000, 1, Unsafe::WorldWritable),
            (0o100777, 1000, 1, Unsafe::WorldWritable),
            (0o040777, 1000, 2, Unsafe::WorldWritable),
            (0o041777, 1000, 2, Unsafe::WorldWritable),
            (0o104755, 1000, 1, Unsafe::SetId),
            (0o102775, 1000, 1, Unsafe::SetId),
            (0o100775, 1000, 2, Unsafe::HardLinks(2)),
            (0o100664, 1000, 1, Unsafe::NotExecutable),
            (0o100075, 1000, 1, Unsafe::NotExecutable),
            (0o100575, 1000, 1, Unsafe::ReadOnly),
            (0o100570, 1000, 1, Unsafe::ReadOnly),
            (0o040555, 1000, 2, Unsafe::Unwritable),
            (0o040675, 1000, 2, Unsafe::Unwritable),
        ] {
            assert_eq!(vet(&entry(mode, uid, links), 1000, exclusive), Err(problem), "{mode:o}");
        }
        for (mode, links) in [(0o100755, 1), (0o100775, 1), (0o040755, 2), (0o040775, 2)] {
            let listed = Entry { acl: true, ..entry(mode, 1000, links) };
            assert_eq!(vet(&listed, 1000, exclusive), Err(Unsafe::AccessList), "{mode:o}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn rejections_name_the_failed_condition() {
        for (problem, message) in [
            (Unsafe::Owner(0), "is owned by uid 0, not the current user"),
            (Unsafe::WorldWritable, "is world-writable"),
            (Unsafe::AccessList, "has an extended access control list"),
            (Unsafe::SetId, "has the setuid or setgid bit set"),
            (Unsafe::HardLinks(3), "has 3 hard links"),
            (Unsafe::NotExecutable, "is not executable by its owner"),
            (Unsafe::ReadOnly, "is not writable by its owner"),
            (Unsafe::Unwritable, "is not writable and searchable by its owner"),
            (
                Unsafe::GroupWritable(100, Exclusivity::Shared),
                "is writable by group 100, which is not exclusive to the current user",
            ),
            (
                Unsafe::GroupWritable(100, Exclusivity::Unconfirmed),
                "is writable by group 100, which cannot be confirmed as exclusive to the current user",
            ),
        ] {
            assert_eq!(problem.to_string(), message);
        }
    }

    #[test]
    fn system_package_ownership_selects_native_guidance() {
        let exe = Path::new("/usr/bin/opendyv");
        assert_eq!(
            classify(exe, |_| None, |cmd, flag| cmd.ends_with("dpkg-query") && flag == "-S"),
            Some("apt (dpkg)")
        );
        assert_eq!(
            classify(exe, |_| None, |cmd, flag| cmd.ends_with("rpm") && flag == "-qf"),
            Some("your RPM package manager")
        );
    }

    #[test]
    fn shared_bin_directories_do_not_imply_ownership() {
        for path in [".cargo/bin/opendyv", "target/bin/opendyv"] {
            assert_eq!(classify(Path::new(path), |_| None, |_, _| false), None);
        }
        for path in ["/usr/bin/opendyv", "/usr/local/bin/opendyv", "/opt/homebrew/bin/opendyv"] {
            assert!(classify(Path::new(path), |_| None, |_, _| false).unwrap().contains("original installer"));
        }
        let root = tempfile::tempdir().unwrap();
        let exe = root.path().join("bin/opendyv");
        let metadata = root.path().join(".crates2.json");
        let detect = || classify(&exe, |_| None, |_, _| false);
        std::fs::write(&metadata, r#"{"installs":{"other":{"bins":["other"]}}}"#).unwrap();
        assert_eq!(detect(), None);
        std::fs::write(&metadata, r#"{"installs":{"opendyv-app":{"bins":["opendyv"]}}}"#).unwrap();
        assert_eq!(detect(), Some("Cargo (cargo install)"));
    }

    #[test]
    fn cargo_source_builds_support_custom_output_directories() {
        let root = tempfile::tempdir().unwrap();
        let profile = root.path().canonicalize().unwrap().join("build/release");
        std::fs::create_dir_all(&profile).unwrap();
        let exe = profile.join("opendyv");
        std::fs::write(profile.join(".cargo-lock"), "").unwrap();
        std::fs::write(exe.with_extension("d"), "").unwrap();
        assert_eq!(classify(&exe, |_| None, |_, _| false), Some("Cargo (rebuild from source)"));

        let absolute = env::current_dir().unwrap().canonicalize().unwrap().join("src/release/opendyv");
        let env = |key: &str| (key == "CARGO_TARGET_DIR").then(|| "src".into());
        assert_eq!(classify(&absolute, env, |_, _| false), Some("Cargo (rebuild from source)"));
    }

    #[test]
    fn winget_portable_install_in_a_custom_path_needs_no_link() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let location = root.join("custom").join("example");
        fs::create_dir_all(&location).unwrap();
        let registered = |key: &str| match key {
            "WinGetInstallerType" => Ok("Portable".into()),
            "InstallLocation" => Ok(location.clone().into_os_string()),
            _ => Err(std::io::ErrorKind::NotFound.into()),
        };
        assert!(portable_install(&location.join("opendyv.exe"), registered).unwrap());
        assert!(!portable_install(&root.join("other/opendyv.exe"), registered).unwrap());
        assert!(portable_install(&location, |_| Err(std::io::ErrorKind::PermissionDenied.into())).is_err());
    }

    #[test]
    fn managed_layouts_and_sandbox_environments() {
        for (path, manager) in [
            ("local/Microsoft/WinGet/Packages/example/opendyv.exe", "WinGet"),
            ("local/scoop/apps/opendyv/current/opendyv.exe", "Scoop"),
            ("/snap/opendyv/current/bin/opendyv", "snap"),
            ("/app/bin/opendyv", "flatpak"),
            ("/usr/local/Cellar/opendyv/1.0/bin/opendyv", "Homebrew"),
            ("/opt/homebrew/Cellar/opendyv/1.0/bin/opendyv", "Homebrew"),
        ] {
            assert!(classify(Path::new(path), |_| None, |_, _| false).unwrap().starts_with(manager), "{path}");
        }
        for (key, manager) in [("FLATPAK_ID", "flatpak"), ("SNAP", "snap")] {
            let env = |k: &str| (k == key).then(|| "custom".into());
            assert_eq!(classify(Path::new("custom/bin/opendyv"), env, |_, _| false), Some(manager));
        }
    }
}
