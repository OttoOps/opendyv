use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

const ROOT: &str = "/sys/fs/cgroup";
const TIMEOUT: Duration = Duration::from_secs(5);

/// The cgroup that holds every confined application of one ghost, and nothing else.
pub(super) struct Apps {
    path: PathBuf,
    pauses: Mutex<usize>,
}

/// Keeps a confined ghost's applications frozen until dropped.
pub struct WriterPause(Arc<Apps>);

impl Drop for WriterPause {
    fn drop(&mut self) {
        let mut pauses = self.0.pauses.lock().unwrap_or_else(|err| err.into_inner());
        *pauses -= 1;
        if *pauses == 0
            && let Err(err) = control(&self.0.path, "cgroup.freeze", "0")
            && self.0.path.exists()
        {
            tracing::warn!("cannot resume ghost applications: {err}");
        }
    }
}

fn control(dir: &Path, file: &str, value: &str) -> io::Result<()> {
    OpenOptions::new().write(true).open(dir.join(file))?.write_all(value.as_bytes())
}

fn events(dir: &Path, key: &str) -> io::Result<bool> {
    let events = fs::read_to_string(dir.join("cgroup.events"))?;
    Ok(events.lines().any(|line| line.strip_prefix(key).is_some_and(|value| value.trim() == "1")))
}

fn own_cgroup() -> Result<PathBuf> {
    let mut stat = std::mem::MaybeUninit::<libc::statfs>::uninit();
    // SAFETY: the path is a valid C string and stat is a valid out pointer.
    let mounted = unsafe { libc::statfs(c"/sys/fs/cgroup".as_ptr(), stat.as_mut_ptr()) } == 0
        // SAFETY: statfs succeeded, so it filled stat.
        && i128::from(unsafe { stat.assume_init() }.f_type) == i128::from(libc::CGROUP2_SUPER_MAGIC);
    ensure!(mounted, "ghost write confinement is unavailable: cgroup v2 is not mounted at {ROOT}");
    let membership = fs::read_to_string("/proc/self/cgroup")?;
    let own = membership
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .context("ghost write confinement is unavailable: this process is not in a cgroup v2 hierarchy")?;
    ensure!(!own.split('/').any(|part| part == ".."), "unexpected cgroup path");
    Ok(Path::new(ROOT).join(own.trim_start_matches('/')))
}

impl Apps {
    /// Creates `name` below this process's own cgroup, or fails when the kernel cannot freeze and kill it.
    /// `record` stores the path first, so a crash at any later point leaves a cgroup stale cleanup can find.
    pub fn create(name: &str, record: impl FnOnce(&Path) -> Result<()>) -> Result<Arc<Self>> {
        let path = own_cgroup()?.join(name);
        record(&path)?;
        if let Err(err) = fs::create_dir(&path) {
            bail!(
                "ghost write confinement is unavailable: cannot create the ghost application cgroup in {} ({err})",
                path.parent().unwrap().display()
            );
        }
        let this = Arc::new(Self { path, pauses: Mutex::new(0) });
        if !this.path.join("cgroup.freeze").exists() || !this.path.join("cgroup.kill").exists() {
            let _ = fs::remove_dir(&this.path);
            bail!("ghost write confinement is unavailable: the cgroup v2 freezer and kill need Linux 5.14 or newer");
        }
        Ok(this)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn paused(&self) -> bool {
        *self.pauses.lock().unwrap_or_else(|err| err.into_inner()) > 0
    }

    /// Freezes every application and returns once the kernel reports all of them frozen.
    pub fn freeze(self: &Arc<Self>) -> Result<WriterPause> {
        let mut pauses = self.pauses.lock().unwrap_or_else(|err| err.into_inner());
        if *pauses == 0 {
            control(&self.path, "cgroup.freeze", "1").context("cannot pause ghost applications")?;
            let until = Instant::now() + TIMEOUT;
            while !events(&self.path, "frozen ")? {
                if Instant::now() >= until {
                    let _ = control(&self.path, "cgroup.freeze", "0");
                    bail!("ghost applications did not pause");
                }
                std::thread::sleep(Duration::from_millis(2));
            }
        }
        *pauses += 1;
        Ok(WriterPause(self.clone()))
    }
}

/// Kills every process in the cgroup at `path` and removes it. A missing cgroup is already gone.
pub(super) fn kill(path: &Path) -> Result<()> {
    match control(path, "cgroup.kill", "1") {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        result => result.context("cannot stop ghost applications")?,
    }
    let until = Instant::now() + TIMEOUT;
    loop {
        match fs::remove_dir(path) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(err) if err.raw_os_error() == Some(libc::EBUSY) && Instant::now() < until => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(err) => return Err(err).context("ghost applications did not exit"),
        }
    }
}

/// Whether `path` names a ghost application cgroup called `name`, so stale cleanup never kills another cgroup.
pub(super) fn owned(path: &Path, name: &str) -> bool {
    path.starts_with(ROOT)
        && path.file_name().is_some_and(|file| file == name)
        && !path.components().any(|part| part == std::path::Component::ParentDir)
}
