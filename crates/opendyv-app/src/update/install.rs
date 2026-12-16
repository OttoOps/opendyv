use std::env;
use std::ffi::OsString;
use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use same_file::Handle;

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

pub(super) fn detect() -> Result<Install> {
    let exe = env::current_exe().context("cannot locate the running opendyv binary")?;
    let path = exe.canonicalize().context("cannot resolve the running opendyv binary")?;
    if let Some(manager) = classify(
        &path,
        |key| env::var_os(key),
        |program, flag| cfg!(target_os = "linux") && package_owned_or_uncertain(program, flag, &path),
    ) {
        return Ok(Install::Managed(manager));
    }
    #[cfg(windows)]
    if super::windows::winget_owns(&path).context("cannot establish WinGet ownership, update manually")? {
        return Ok(Install::Managed("WinGet (winget upgrade)"));
    }
    let dir = path.parent().context("missing installation directory")?;
    #[cfg(target_os = "linux")]
    let image = Handle::from_path("/proc/self/exe")?;
    #[cfg(not(target_os = "linux"))]
    let image = Handle::from_path(&path)?;
    let metadata = image.as_file().metadata()?;
    ensure!(metadata.is_file() && !metadata.permissions().readonly(), "opendyv is not a writable standalone binary");
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let parent = dir.metadata()?;
        let uid = unsafe { libc::geteuid() };
        ensure!(
            metadata.uid() == uid
                && metadata.nlink() == 1
                && metadata.mode() & 0o6122 == 0o100
                && parent.uid() == uid
                && parent.mode() & 0o322 == 0o300,
            "unsafe or unwritable installation directory or binary, update manually"
        );
    }
    #[cfg(target_os = "linux")]
    plain_permissions(image.as_file())?;
    #[cfg(unix)]
    let lock = File::open(dir)?;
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

#[cfg(target_os = "linux")]
fn plain_permissions(file: &File) -> Result<()> {
    use std::os::fd::AsRawFd;
    let size =
        unsafe { libc::fgetxattr(file.as_raw_fd(), c"system.posix_acl_access".as_ptr(), std::ptr::null_mut(), 0) };
    ensure!(
        size < 0 && matches!(std::io::Error::last_os_error().raw_os_error(), Some(libc::ENODATA | libc::ENOTSUP)),
        "cannot safely preserve installation access controls, update manually"
    );
    Ok(())
}

impl Standalone {
    #[cfg(unix)]
    pub fn preserve_permissions(&self, file: &File) -> Result<()> {
        use std::os::unix::fs::{MetadataExt, fchown};
        #[cfg(target_os = "linux")]
        plain_permissions(file)?;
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
        return Some("snap");
    }
    if exe.starts_with("/app") || env("FLATPAK_ID").is_some() {
        return Some("flatpak");
    }
    if exe.ancestors().any(|dir| dir.ends_with("Cellar") || dir.ends_with("Caskroom")) {
        return Some("Homebrew (brew)");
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
        return Some("WinGet (winget upgrade)");
    }
    if in_tree("scoop", &["apps", "shims"]) || ["SCOOP", "SCOOP_GLOBAL"].iter().filter_map(|key| env(key)).any(under) {
        return Some("Scoop (scoop update)");
    }
    if owns("/usr/bin/dpkg-query", "-S") {
        return Some("apt (dpkg)");
    }
    if owns("/usr/bin/rpm", "-qf") {
        return Some("your RPM package manager");
    }
    if ["/bin", "/sbin", "/usr", "/opt", "/nix/store", "/System", "/Applications"]
        .iter()
        .any(|root| exe.starts_with(root))
        || ["ProgramFiles", "ProgramFiles(x86)", "ProgramData", "SystemRoot"]
            .iter()
            .filter_map(|key| env(key))
            .any(under)
    {
        return Some("your system package manager or the original installer");
    }
    let dir = exe.parent()?;
    if dir.ends_with("bin") && cargo_installed(dir.parent()?, exe) {
        return Some("Cargo (cargo install)");
    }
    let target = env("CARGO_TARGET_DIR").filter(|p| !p.is_empty()).and_then(|p| Path::new(&p).canonicalize().ok());
    if target.is_some_and(|root| exe.starts_with(root))
        || dir.join(".cargo-lock").is_file()
        || dir.join(".fingerprint").is_dir()
        || (dir.ancestors().any(|d| d.ends_with("target")) && (dir.ends_with("debug") || dir.ends_with("release")))
    {
        return Some("Cargo (rebuild from source)");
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
