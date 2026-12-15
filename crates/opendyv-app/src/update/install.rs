use std::env;
use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, Stdio};

use anyhow::{Context, Result};

pub(super) fn manager() -> Result<Option<&'static str>> {
    let exe = env::current_exe().context("cannot locate the running opendyv binary")?;
    let exe = exe.canonicalize().context("cannot resolve the running opendyv binary")?;
    Ok(classify(
        &exe,
        |key| env::var_os(key),
        |program, flag| {
            cfg!(target_os = "linux")
                && Command::new(program)
                    .args([flag, "--"])
                    .arg(&exe)
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|status| status.success())
        },
    ))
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
    let dir = exe.parent()?;
    if dir.ends_with("bin") && cargo_installed(dir.parent()?, exe) {
        return Some("Cargo (cargo install)");
    }
    let target = env("CARGO_TARGET_DIR").filter(|p| !p.is_empty()).and_then(|p| Path::new(&p).canonicalize().ok());
    if target.is_some_and(|root| exe.starts_with(root))
        || (dir.join(".cargo-lock").is_file()
            && (exe.with_extension("d").is_file() || dir.join(".fingerprint").is_dir()))
    {
        return Some("Cargo (rebuild from source)");
    }
    None
}

fn cargo_installed(root: &Path, exe: &Path) -> bool {
    let Some(name) = exe.file_name().and_then(|n| n.to_str()) else { return false };
    let Ok(file) = std::fs::File::open(root.join(".crates2.json")) else { return false };
    let Ok(data) = serde_json::from_reader::<_, serde_json::Value>(file) else { return false };
    data["installs"].as_object().is_some_and(|installs| {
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
        for path in
            ["/opt/opendyv/bin/opendyv", "/opt/homebrew/bin/opendyv", ".cargo/bin/opendyv", "target/bin/opendyv"]
        {
            assert_eq!(classify(Path::new(path), |_| None, |_, _| false), None);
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
