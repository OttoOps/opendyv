use std::fs::{self, File, Permissions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::SystemTime;

use anyhow::{Context, Result, ensure};
use rustix::fs::{Mode, OFlags, ResolveFlags, openat2};

use super::supervisor;
use crate::{ReadinessCheck, ReadinessStatus};

mod plan;
pub(super) use plan::Plan;
#[cfg(test)]
mod tests;

pub(super) struct Overlay {
    bwrap: PathBuf,
    path: PathBuf,
    home: File,
    started: SystemTime,
}

impl Overlay {
    pub(super) fn new(runtime: &Path) -> Result<Self> {
        let bwrap = crate::ydotool::find_executable_on_path("bwrap").context("Missing bwrap")?;
        let path = PathBuf::from(std::env::var_os("HOME").context("Missing HOME")?);
        ensure!(path.is_absolute() && path.is_dir(), "HOME must be an absolute directory");
        let path = path.canonicalize()?;
        ensure!(
            !runtime.starts_with(&path) && !path.starts_with(runtime),
            "ghost runtime directory must be outside HOME"
        );
        let home = File::open(&path)?;
        ensure!(home.metadata()?.uid() == unsafe { libc::geteuid() }, "HOME must belong to the current user");
        Ok(Self { bwrap, path, home, started: SystemTime::now() })
    }

    fn namespace(&self) -> Command {
        let mut cmd = Command::new(&self.bwrap);
        cmd.args(["--unshare-user", "--unshare-pid", "--die-with-parent", "--ro-bind", "/", "/"])
            .args(["--proc", "/proc", "--dev", "/dev", "--chdir"])
            .arg(&self.path)
            .args(["--setenv", "HOME"])
            .arg(&self.path)
            .arg("--overlay-src")
            .arg(&self.path);
        cmd
    }

    pub(super) fn command(&self, dir: &Path) -> Command {
        let mut cmd = self.namespace();
        let cow = dir.join("cow");
        let run = dir.join("run");
        cmd.arg("--overlay")
            .arg(cow.join("upper"))
            .arg(cow.join("work"))
            .arg(&self.path)
            .arg("--tmpfs")
            .arg(cow)
            .arg("--bind")
            .arg(&run)
            .arg(&run)
            .args(["--", "/bin/sh"]);
        cmd
    }

    pub(super) fn review(&self, dir: &Path) -> Result<Plan> {
        let upper = open(&File::open(dir)?, Path::new("cow/upper"), OFlags::DIRECTORY)?;
        Plan::review(self, upper)
    }
}

pub(crate) fn probe() -> ReadinessCheck {
    let result = supervisor::runtime_path().and_then(|root| Overlay::new(&root)).and_then(|overlay| {
        let mut cmd = overlay.namespace();
        cmd.arg("--tmp-overlay").arg(&overlay.path).args(["--", "/bin/true"]);
        ensure!(supervisor::succeeds(&mut cmd), "bwrap could not mount a temporary HOME overlay");
        Ok(())
    });
    match result {
        Ok(()) => ReadinessCheck {
            status: ReadinessStatus::Ready,
            summary: "Bubblewrap mounted a HOME overlay in a user namespace".into(),
            remediation: vec![],
        },
        Err(err) => ReadinessCheck {
            status: ReadinessStatus::Unavailable,
            summary: format!("Copy-on-write ghost home unavailable: {err}"),
            remediation: vec![
                "Check bwrap --overlay support, unprivileged user namespaces, OverlayFS and the HOME and runtime filesystems".into()
            ],
        },
    }
}

pub(super) fn prepare(dir: &Path) -> Result<()> {
    for sub in ["run", "cow", "cow/upper", "cow/work"] {
        fs::DirBuilder::new().mode(0o700).create(dir.join(sub))?;
    }
    Ok(())
}

fn open(root: &File, path: &Path, flags: OFlags) -> io::Result<File> {
    let path = if path.as_os_str().is_empty() { Path::new(".") } else { path };
    Ok(openat2(
        root,
        path,
        flags | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_XDEV,
    )?
    .into())
}

fn fd_path(file: &File) -> PathBuf {
    PathBuf::from(format!("/proc/self/fd/{}", file.as_raw_fd()))
}

pub(super) fn remove_runtime(dir: &Path) -> Result<()> {
    match fs::remove_dir_all(dir) {
        Ok(()) => return Ok(()),
        Err(err) if err.kind() == io::ErrorKind::PermissionDenied => (),
        Err(err) => return Err(err.into()),
    }
    // OverlayFS leaves a mode-000 work/work. Repair only pinned directories, never symlink targets.
    let root = File::open(dir)?;
    let mut pending = vec![PathBuf::new()];
    while let Some(relative) = pending.pop() {
        let handle = open(&root, &relative, OFlags::PATH | OFlags::DIRECTORY)?;
        let path = fd_path(&handle);
        fs::set_permissions(&path, Permissions::from_mode(0o700))?;
        for entry in fs::read_dir(path)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                pending.push(relative.join(entry.file_name()));
            }
        }
    }
    Ok(fs::remove_dir_all(dir)?)
}
