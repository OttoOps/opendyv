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
    if exe.starts_with("/opt/homebrew")
        || exe.starts_with("/home/linuxbrew/.linuxbrew")
        || exe.components().any(|part| part.as_os_str() == "Cellar")
    {
        return Some("Homebrew (brew)");
    }
    let under = |key| env(key).filter(|root| !root.is_empty()).is_some_and(|root| exe.starts_with(root));
    if under("CARGO_TARGET_DIR") || exe.ancestors().skip(1).any(|dir| dir.ends_with("target")) {
        return Some("Cargo (rebuild from source)");
    }
    if under("CARGO_HOME")
        || under("CARGO_INSTALL_ROOT")
        || exe.ancestors().any(|dir| dir.ends_with(".cargo/bin"))
        || exe.parent().and_then(Path::parent).is_some_and(|root| root.join(".crates2.json").is_file())
    {
        return Some("Cargo (cargo install)");
    }
    if owns("/usr/bin/dpkg-query", "-S") {
        return Some("apt (dpkg)");
    }
    if owns("/usr/bin/rpm", "-qf") {
        return Some("dnf (rpm)");
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_outside_package_roots_can_be_standalone() {
        let exe = Path::new("/opt/opendyv/bin/opendyv");
        assert_eq!(classify(exe, |_| None, |_, _| false), None);
        assert_eq!(
            classify(exe, |_| None, |cmd, flag| cmd.ends_with("dpkg-query") && flag == "-S"),
            Some("apt (dpkg)")
        );
        assert_eq!(classify(exe, |_| None, |cmd, flag| cmd.ends_with("rpm") && flag == "-qf"), Some("dnf (rpm)"));
    }

    #[test]
    fn managed_layouts_and_custom_roots() {
        for (path, manager) in [
            ("/snap/opendyv/current/bin/opendyv", "snap"),
            ("/app/bin/opendyv", "flatpak"),
            ("/usr/local/Cellar/opendyv/1.0/bin/opendyv", "Homebrew"),
            ("/opt/homebrew/bin/opendyv", "Homebrew"),
            (".cargo/bin/opendyv", "Cargo"),
            ("project/target/release/opendyv", "Cargo"),
            ("project/target/x86_64-unknown-linux-gnu/debug/opendyv", "Cargo"),
        ] {
            assert!(classify(Path::new(path), |_| None, |_, _| false).unwrap().starts_with(manager), "{path}");
        }
        for (key, manager) in [
            ("FLATPAK_ID", "flatpak"),
            ("SNAP", "snap"),
            ("CARGO_HOME", "Cargo"),
            ("CARGO_INSTALL_ROOT", "Cargo"),
            ("CARGO_TARGET_DIR", "Cargo"),
        ] {
            let env = |k: &str| (k == key).then(|| "custom".into());
            assert!(classify(Path::new("custom/bin/opendyv"), env, |_, _| false).unwrap().starts_with(manager));
        }
    }
}
