use anyhow::{Context, Result, bail, ensure};
use std::path::Path;

#[derive(PartialEq, Eq, Debug)]
enum Family {
    Mozilla,
    Chromium,
    Editor,
    Other,
}

fn family(name: &str) -> Result<Family> {
    let name = name.to_ascii_lowercase();
    let name = name.strip_suffix(".sh").unwrap_or(&name);
    let matches =
        |prefix: &str| name == prefix || name.strip_prefix(prefix).is_some_and(|suffix| suffix.starts_with('-'));
    if ["firefox", "librewolf", "waterfox", "floorp", "zen", "thunderbird"].into_iter().any(matches) {
        Ok(Family::Mozilla)
    } else if ["chromium", "chrome", "google-chrome", "brave", "microsoft-edge", "edge", "msedge", "vivaldi", "opera"]
        .into_iter()
        .any(matches)
    {
        Ok(Family::Chromium)
    } else if ["code", "codium", "vscodium", "vscode", "cursor", "windsurf"].into_iter().any(matches) {
        Ok(Family::Editor)
    } else if [
        "env",
        "xargs",
        "nohup",
        "gtk-launch",
        "systemd-run",
        "setsid",
        "jetbrains",
        "emacsclient",
        "sensible-terminal",
        "sh",
        "bash",
        "dash",
        "fish",
        "zsh",
        "xdg-open",
        "gio",
        "flatpak",
        "snap",
        "subl",
        "sublime_text",
        "atom",
        "idea",
        "pycharm",
        "webstorm",
        "phpstorm",
        "goland",
        "datagrip",
        "clion",
        "rider",
        "rubymine",
        "rustrover",
        "dataspell",
        "aqua",
        "fleet",
        "gateway",
        "writerside",
        "studio",
        "android-studio",
        "zed",
        "slack",
        "discord",
        "signal-desktop",
        "libreoffice",
        "soffice",
        "x-www-browser",
        "sensible-browser",
        "sensible-editor",
    ]
    .into_iter()
    .any(matches)
    {
        bail!("cannot guarantee a separate ghost instance for {name}, launch a supported application directly")
    } else {
        Ok(Family::Other)
    }
}

fn basename(path: &Path) -> Result<&str> {
    path.file_name().and_then(|v| v.to_str()).context("invalid ghost executable name")
}

fn isolated_args(dir: &Path, name: &str, kind: Family, args: &[String]) -> Result<Vec<String>> {
    for arg in args.iter().filter(|arg| arg.starts_with('-')) {
        let flag = arg.trim_start_matches('-').split('=').next().unwrap_or_default().to_ascii_lowercase();
        let conflicts = match flag.as_str() {
            "display" | "wayland-display" => true,
            "p" | "profile" | "profilemanager" | "createprofile" | "remote" | "user-data-dir" | "profile-directory"
            | "reuse-window" | "r" | "ozone-platform" | "class" | "app-id" | "shared-data-dir" => kind != Family::Other,
            _ => false,
        };
        ensure!(!conflicts, "cannot override ghost profile, display or instance selection for {name}");
    }
    if kind == Family::Other {
        return Ok(args.to_vec());
    }
    let profile = tempfile::Builder::new().prefix("profile-").tempdir_in(dir)?.keep();
    let mut argv = match kind {
        Family::Mozilla => vec!["--no-remote".into(), "--profile".into(), profile.display().to_string()],
        Family::Chromium | Family::Editor => {
            vec![format!("--user-data-dir={}", profile.display()), "--ozone-platform=wayland".into()]
        }
        Family::Other => unreachable!(),
    };
    argv.extend_from_slice(args);
    Ok(argv)
}

pub(super) fn prepare(dir: &Path, argv: &[String]) -> Result<Vec<String>> {
    let (program, args) = argv.split_first().context("empty ghost launch command")?;
    ensure!(!program.is_empty() && argv.iter().all(|v| !v.contains(['\n', '\0'])), "invalid ghost launch argument");
    let path = if program.contains('/') {
        std::path::absolute(program)?
    } else {
        crate::ydotool::find_executable_on_path(program).context("ghost launch executable not found on PATH")?
    };
    use std::os::unix::fs::PermissionsExt;
    let meta = path.metadata().context("cannot inspect ghost executable")?;
    ensure!(meta.is_file() && meta.permissions().mode() & 0o111 != 0, "ghost launch target is not executable");
    let name = basename(&path)?;
    let direct = family(name)?;
    let real = family(basename(&path.canonicalize()?)?)?;
    let kind = if real != Family::Other { real } else { direct };
    let mut result = vec![path.to_str().context("invalid ghost executable path")?.to_owned()];
    ensure!(!result[0].contains('\n'), "invalid ghost executable path");
    result.extend(isolated_args(dir, name, kind, args)?);
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn refuse_jetbrains_launchers() {
        for name in [
            "idea",
            "pycharm",
            "webstorm",
            "phpstorm",
            "goland",
            "datagrip",
            "clion",
            "rider",
            "rubymine",
            "rustrover",
            "dataspell",
            "aqua",
            "fleet",
            "jetbrains-gateway",
            "writerside",
            "studio",
            "android-studio",
            "idea-community",
        ] {
            assert!(family(name).is_err(), "{name}");
            assert!(family(&format!("{name}.sh")).is_err(), "{name}.sh");
        }
    }

    #[test]
    fn private_profiles_are_mandatory_and_disjoint() {
        let dir = tempfile::tempdir().unwrap();
        for name in [
            "firefox-esr",
            "librewolf",
            "waterfox",
            "chromium-browser",
            "google-chrome-stable",
            "brave-browser",
            "microsoft-edge",
            "code-insiders",
            "codium",
            "vscodium",
        ] {
            let make = |args: &[String]| isolated_args(dir.path(), name, family(name).unwrap(), args);
            let a = make(&[]).unwrap();
            let b = make(&[]).unwrap();
            assert_ne!(a, b);
            let profile = if a[0] == "--no-remote" {
                assert_eq!(a[1], "--profile");
                a[2].as_str()
            } else {
                a[0].strip_prefix("--user-data-dir=").unwrap()
            };
            assert!(Path::new(profile).is_dir() && Path::new(profile).starts_with(dir.path()));
            for flag in ["--user-data-dir=other", "-P", "-profile", "--PROFILE=other", "--reuse-window"] {
                assert!(make(&[flag.into()]).is_err());
            }
        }
        for name in ["env", "sh", "xdg-open", "flatpak", "emacsclient", "subl"] {
            assert!(family(name).is_err());
        }
    }
}
