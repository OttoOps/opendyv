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
                && metadata.mode() & 0o6102 == 0o100
                && parent.uid() == uid
                && parent.mode() & 0o302 == 0o300,
            "unsafe or unwritable installation directory or binary, update manually"
        );
    }
    #[cfg(unix)]
    let lock = File::open(dir)?;
    #[cfg(windows)]
    let lock = File::options().create(true).truncate(false).write(true).open(dir.join(".opendyv-update.lock"))?;
    lock.try_lock().context("cannot lock installation, another opendyv update may be running")?;
    let install = Standalone { path, image, _lock: lock };
    install.check_target()?;
    Ok(Install::Standalone(install))
}

impl Standalone {
    #[cfg(unix)]
    pub fn permissions(&self) -> Result<fs::Permissions> {
        Ok(self.image.as_file().metadata()?.permissions())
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
            .filter(|root| !root.is_empty())
            .any(|root| exe.starts_with(&root) || fs::canonicalize(root).is_ok_and(|dir| exe.starts_with(dir)))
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
    fn managed_layouts_and_sandbox_environments() {
        for (path, manager) in [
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
