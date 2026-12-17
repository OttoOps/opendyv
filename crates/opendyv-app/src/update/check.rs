use std::ffi::OsStr;
use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use semver::Version;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::futures::Notified;
use tokio::sync::{Notify, oneshot};

use super::{install, installed, managed_instructions, release, stable};
use crate::preferences;

const OPT_OUT: &str = "OPENDYV_NO_UPDATE_CHECK";
const CHECK_FILE: &str = "update-check.json";
const DISMISS_FILE: &str = "update-dismissed.json";
const LOCK_FILE: &str = "update-check.lock";
const FRESH: u64 = 24 * 60 * 60;
const RETRY: u64 = 60 * 60;
const MAX_FILE: u64 = 64 * 1024;
const DEADLINE: Duration = Duration::from_secs(10);
pub(super) const POLL: Duration = Duration::from_secs(2);

static CHANGED: Notify = Notify::const_new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InstallKind {
    Standalone,
    Managed(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Update {
    pub installed: Version,
    pub latest: Version,
    pub install: Option<InstallKind>,
    pub dismissed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    pub latest: Version,
    pub install: Option<InstallKind>,
    pub unsaved: Option<String>,
}

impl Update {
    pub fn notice(&self) -> String {
        notice(&self.installed, &self.latest, self.install)
    }
}

fn notice(installed: &Version, latest: &Version, install: Option<InstallKind>) -> String {
    let action = match install {
        Some(InstallKind::Managed(manager)) => managed_instructions(manager),
        Some(InstallKind::Standalone) | None => "Run `opendyv update` to install it.".to_owned(),
    };
    format!(
        "opendyv {latest} is available (installed: {installed}). {action}\n\
         Run `opendyv update --dismiss` to hide this notice until a newer release."
    )
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Checked {
    source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    latest: Option<String>,
    #[serde(default)]
    checked_at: u64,
    #[serde(default)]
    tried_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    install: Option<Classified>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Classified {
    exe: PathBuf,
    manager: Option<String>,
}

impl Checked {
    fn stale(&self, now: u64) -> bool {
        !within(self.checked_at, now, FRESH) && !within(self.tried_at, now, RETRY)
    }
}

impl Classified {
    fn kind(&self) -> Option<InstallKind> {
        match &self.manager {
            None => Some(InstallKind::Standalone),
            Some(label) => install::known_manager(label).map(InstallKind::Managed),
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Dismissed {
    version: String,
}

struct State {
    dir: PathBuf,
    checked: Checked,
}

impl State {
    fn load() -> Option<Self> {
        if !enabled() {
            return None;
        }
        let dir = preferences::config_directory().ok()?;
        let source = release::base_from_env().ok()?.to_string();
        let checked = read::<Checked>(&dir.join(CHECK_FILE))
            .filter(|checked| checked.source == source)
            .unwrap_or_else(|| Checked { source, ..Checked::default() });
        Some(Self { dir, checked })
    }

    fn update(&self) -> Option<Update> {
        let latest = stable(self.checked.latest.as_deref()?).ok()?;
        let installed = installed();
        if latest <= installed {
            return None;
        }
        let dismissed = dismissed_in(&self.dir, &latest);
        let install = self
            .checked
            .install
            .as_ref()
            .filter(|classified| install::running().is_ok_and(|exe| exe == classified.exe))
            .and_then(Classified::kind);
        Some(Update { installed, latest, install, dismissed })
    }

    fn refresh_in_background(&self) {
        if self.checked.stale(now()) {
            let _ = spawn_refresh();
        }
    }
}

pub fn enabled() -> bool {
    !set(std::env::var_os(OPT_OUT).as_deref())
        && !set(std::env::var_os("CI").as_deref())
        && !super::packaged().unwrap_or(true)
}

fn set(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false"))
}

pub fn available() -> Option<Update> {
    State::load()?.update()
}

pub fn dismiss(version: &Version) -> Result<()> {
    let dir = preferences::config_directory()?;
    write(&dir, DISMISS_FILE, &Dismissed { version: version.to_string() })
        .context("cannot dismiss the update notice")?;
    notify_changed();
    Ok(())
}

pub(super) fn notify_changed() {
    CHANGED.notify_waiters();
}

/// Hides the notice for `version` once it is installed, in sessions still running the old binary.
pub(super) fn installed_over(version: &Version) {
    if enabled() && !dismissed(version) {
        let _ = dismiss(version);
    }
}

pub fn dismissed(version: &Version) -> bool {
    preferences::config_directory().is_ok_and(|dir| dismissed_in(&dir, version))
}

fn dismissed_in(dir: &Path, latest: &Version) -> bool {
    read::<Dismissed>(&dir.join(DISMISS_FILE))
        .and_then(|dismissed| stable(&dismissed.version).ok())
        .is_some_and(|version| version >= *latest)
}

/// Resolves once this process dismisses a notice; enable it before reading the state it guards.
pub fn changed() -> Notified<'static> {
    CHANGED.notified()
}

/// Hands `show` the update to announce, or `None`, at once, every `POLL` and whenever this process
/// dismisses a notice, until `stop` resolves or its sender drops, and then `None`.
pub async fn follow<T>(
    current: impl Fn() -> Option<Update>,
    mut stop: oneshot::Receiver<T>,
    mut show: impl FnMut(Option<Update>),
) {
    loop {
        let changed = changed();
        tokio::pin!(changed);
        changed.as_mut().enable();
        show(current().filter(|update| !update.dismissed));
        tokio::select! {
            _ = &mut stop => break,
            () = changed => {}
            () = tokio::time::sleep(POLL) => {}
        }
    }
    show(None);
}

/// Starts a background check when the saved answer is stale. The caller never writes, waits or
/// probes a package manager.
pub fn refresh_in_background() {
    if let Some(state) = State::load() {
        state.refresh_in_background();
    }
}

pub fn cli_notice() {
    if !io::stderr().is_terminal() {
        return;
    }
    let Some(state) = State::load() else { return };
    state.refresh_in_background();
    if let Some(update) = state.update().filter(|update| !update.dismissed) {
        eprintln!("{}", update.notice());
    }
}

pub async fn refresh() {
    let Some(dir) = State::load().map(|state| state.dir) else { return };
    let Some(_lock) = lock(&dir) else { return };
    let Some(State { dir, checked: mut tried }) = State::load() else { return };
    if !tried.stale(now()) {
        return;
    }
    tried.tried_at = now();
    if write(&dir, CHECK_FILE, &tried).is_err() {
        return;
    }
    let Ok((latest, install)) = lookup().await else { return };
    let _ = write(&dir, CHECK_FILE, &Checked { latest: Some(latest.to_string()), checked_at: now(), install, ..tried });
}

/// Looks up the latest release now, whatever the saved answer's age, and saves the answer when
/// update checks are on.
pub async fn check_now() -> Result<Release> {
    let (latest, classified) = lookup().await?;
    let install = classified.as_ref().and_then(Classified::kind);
    let unsaved = match State::load() {
        Some(state) => save(&state.dir, &latest, classified).await.err().map(|err| format!("{err:#}")),
        None => None,
    };
    Ok(Release { latest, install, unsaved })
}

async fn save(dir: &Path, latest: &Version, install: Option<Classified>) -> Result<()> {
    let _lock = wait_for_lock(dir).await.context("cannot take the update check lock")?;
    let State { dir, checked } = State::load().context("update checks are off")?;
    let at = now();
    let checked = Checked { latest: Some(latest.to_string()), checked_at: at, tried_at: at, install, ..checked };
    write(&dir, CHECK_FILE, &checked)
}

async fn lookup() -> Result<(Version, Option<Classified>)> {
    let started = Instant::now();
    let left = || DEADLINE.saturating_sub(started.elapsed());
    let releases = release::Releases::from_env()?;
    let release =
        tokio::time::timeout(left(), releases.resolve(None, None)).await.context("release lookup timed out")??;
    Ok((release.version, classify(left()).await))
}

fn lock(dir: &Path) -> Option<fs::File> {
    let file = lock_file(dir)?;
    file.try_lock().ok()?;
    Some(file)
}

/// Takes the lock once a background check lets it go, which it does within `DEADLINE`.
async fn wait_for_lock(dir: &Path) -> Option<fs::File> {
    let file = lock_file(dir)?;
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Some(file),
            Err(fs::TryLockError::WouldBlock) if started.elapsed() < DEADLINE + Duration::from_secs(1) => {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(_) => return None,
        }
    }
}

fn lock_file(dir: &Path) -> Option<fs::File> {
    preferences::create_private_dir(dir).ok()?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    options.open(dir.join(LOCK_FILE)).ok()
}

async fn classify(limit: Duration) -> Option<Classified> {
    let (sender, receiver) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let classified = install::running().and_then(|exe| {
            let manager = install::managed(&exe)?;
            Ok(Classified { exe, manager: manager.map(str::to_owned) })
        });
        let _ = sender.send(classified);
    });
    tokio::time::timeout(limit, receiver).await.ok()?.ok()?.ok().filter(|classified| classified.exe.to_str().is_some())
}

fn spawn_refresh() -> io::Result<()> {
    let mut command = Command::new(std::env::current_exe()?);
    command.args(["update", "--refresh-cache"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW};
        std::os::windows::process::CommandExt::creation_flags(
            &mut command,
            CREATE_NEW_PROCESS_GROUP | CREATE_NO_WINDOW,
        );
    }
    let mut child = command.spawn()?;
    std::thread::spawn(move || child.wait());
    Ok(())
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs())
}

fn within(at: u64, now: u64, span: u64) -> bool {
    at <= now && now - at < span
}

fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = options.open(path).ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > MAX_FILE {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_FILE).read_to_end(&mut bytes).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn write(dir: &Path, name: &str, value: &impl Serialize) -> Result<()> {
    preferences::create_private_dir(dir)?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(".update-").suffix(".tmp");
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600));
    let mut temp = builder.tempfile_in(dir)?;
    serde_json::to_writer(&mut temp, value)?;
    temp.write_all(b"\n")?;
    temp.as_file().sync_all()?;
    let path = dir.join(name);
    temp.persist(&path).with_context(|| format!("cannot save {}", path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(raw: &str) -> Version {
        Version::parse(raw).unwrap()
    }

    fn private_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(unix)]
        fs::set_permissions(dir.path(), std::os::unix::fs::PermissionsExt::from_mode(0o700)).unwrap();
        dir
    }

    fn state(dir: &Path, latest: Option<&str>) -> State {
        State {
            dir: dir.to_owned(),
            checked: Checked {
                source: "https://mirror.test/releases".into(),
                latest: latest.map(str::to_owned),
                ..Checked::default()
            },
        }
    }

    #[test]
    fn opt_out_values_follow_the_documented_spelling() {
        for on in ["1", "true", "yes", "anything"] {
            assert!(set(Some(OsStr::new(on))), "{on}");
        }
        for off in ["", "0", "false", "FALSE", "False"] {
            assert!(!set(Some(OsStr::new(off))), "{off}");
        }
        assert!(!set(None));
    }

    #[test]
    fn a_check_stays_fresh_for_a_day_and_a_failed_try_waits_an_hour() {
        let now = 10 * FRESH;
        let at = |checked_at, tried_at| Checked { checked_at, tried_at, ..Checked::default() };
        assert!(at(0, 0).stale(now));
        assert!(!at(now - FRESH + 1, 0).stale(now));
        assert!(at(now - FRESH, 0).stale(now));
        assert!(!at(0, now - RETRY + 1).stale(now));
        assert!(at(0, now - RETRY).stale(now));
        assert!(at(now + 60, 0).stale(now), "a check from the future is not fresh");
        assert!(at(0, now + 60).stale(now), "a try from the future does not hold back a check");
    }

    #[test]
    fn only_a_newer_stable_release_is_an_update() {
        let dir = private_dir();
        let installed = installed();
        let newer = Version::new(installed.major + 1, 0, 0);
        assert_eq!(state(dir.path(), None).update(), None);
        assert_eq!(state(dir.path(), Some(&installed.to_string())).update(), None);
        assert_eq!(state(dir.path(), Some("0.0.1")).update(), None);
        for bad in ["1000.0.0-rc.1", "v1000.0.0 ", "1000.0", "\u{1b}[31m1000.0.0"] {
            assert_eq!(state(dir.path(), Some(bad)).update(), None, "{bad:?}");
        }
        let update = state(dir.path(), Some(&newer.to_string())).update().unwrap();
        assert_eq!(update, Update { installed, latest: newer, install: None, dismissed: false });
    }

    #[test]
    fn a_saved_install_kind_counts_only_for_this_binary_and_known_managers() {
        let dir = private_dir();
        let newer = Version::new(installed().major + 1, 0, 0).to_string();
        let exe = install::running().unwrap();
        let with = |exe: &Path, manager: Option<&str>| {
            let mut state = state(dir.path(), Some(&newer));
            state.checked.install = Some(Classified { exe: exe.to_owned(), manager: manager.map(str::to_owned) });
            state.update().unwrap().install
        };
        assert_eq!(with(&exe, None), Some(InstallKind::Standalone));
        assert_eq!(with(&exe, Some("apt (dpkg)")), Some(InstallKind::Managed("apt (dpkg)")));
        assert_eq!(with(&exe, Some("\u{1b}]8;;https://evil.test\u{7}apt")), None);
        assert_eq!(with(&exe.with_file_name("another-opendyv"), None), None);
    }

    #[test]
    fn dismissing_a_release_hides_it_and_older_ones_but_not_a_newer_one() {
        let dir = private_dir();
        let installed = installed();
        let next = Version::new(installed.major + 1, 0, 0);
        let after = Version::new(installed.major + 2, 0, 0);
        write(dir.path(), DISMISS_FILE, &Dismissed { version: next.to_string() }).unwrap();
        assert!(state(dir.path(), Some(&next.to_string())).update().unwrap().dismissed);
        assert!(!state(dir.path(), Some(&after.to_string())).update().unwrap().dismissed);
        write(dir.path(), DISMISS_FILE, &Dismissed { version: after.to_string() }).unwrap();
        assert!(state(dir.path(), Some(&next.to_string())).update().unwrap().dismissed);
    }

    #[test]
    fn state_files_round_trip_and_unreadable_ones_count_as_missing() {
        let dir = private_dir();
        let install = Classified { exe: dir.path().join("opendyv"), manager: Some("snap".into()) };
        let checked = Checked {
            source: "s".into(),
            latest: Some("1.2.3".into()),
            checked_at: 5,
            tried_at: 7,
            install: Some(install.clone()),
        };
        write(dir.path(), CHECK_FILE, &checked).unwrap();
        let back = read::<Checked>(&dir.path().join(CHECK_FILE)).unwrap();
        assert_eq!(
            (back.source, back.latest, back.checked_at, back.tried_at, back.install),
            ("s".into(), Some("1.2.3".into()), 5, 7, Some(install))
        );
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1, "no temporary file left behind");
        let path = dir.path().join("other.json");
        for bad in [b"{".to_vec(), b"[]".to_vec(), vec![b' '; MAX_FILE as usize + 1]] {
            fs::write(&path, bad).unwrap();
            assert!(read::<Checked>(&path).is_none());
        }
        assert!(read::<Checked>(&dir.path().join("missing.json")).is_none());
        assert!(read::<Checked>(dir.path()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_in_place_of_a_state_file_does_not_block() {
        let dir = private_dir();
        let path = dir.path().join(CHECK_FILE);
        let raw = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
        assert_eq!(unsafe { libc::mkfifo(raw.as_ptr(), 0o600) }, 0);
        assert!(read::<Checked>(&path).is_none());
    }

    #[test]
    fn the_notice_names_both_versions_and_how_to_update_or_dismiss() {
        let standalone = notice(&v("0.35.0"), &v("0.36.0"), Some(InstallKind::Standalone));
        assert_eq!(notice(&v("0.35.0"), &v("0.36.0"), None), standalone);
        assert_eq!(
            standalone,
            "opendyv 0.36.0 is available (installed: 0.35.0). Run `opendyv update` to install it.\n\
             Run `opendyv update --dismiss` to hide this notice until a newer release."
        );
        let managed = notice(&v("0.35.0"), &v("0.36.0"), Some(InstallKind::Managed("apt (dpkg)")));
        assert!(managed.contains("Use apt (dpkg) to update this installation of opendyv."), "{managed}");
        assert!(managed.contains("opendyv update --dismiss"), "{managed}");
    }
}
