//! Guards shared with the other opendyv processes of this user: each registry publishes its own
//! in one file of a private directory under `$XDG_RUNTIME_DIR`, and reads the others' files each
//! time it is asked what is guarded.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{self, Write as _};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use super::{Entry, GUARD_LINGER, Seen, exclusion};
use crate::privacy::NormalizedRect;

pub(super) const NO_RUNTIME_DIR: &str =
    "there is no private runtime directory ($XDG_RUNTIME_DIR) to share screen guards with other opendyv sessions";
pub(super) const UNSAFE_DIR: &str = "the screen guard directory is not private to this user";
pub(super) const NOT_SHARED: &str = "cannot share the screen guard with other opendyv sessions on this desktop";
const DIR: &str = "opendyv-screen-guards";
const VERSION: u32 = 1;

static REGISTRIES: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Serialize, Deserialize)]
struct Record {
    version: u32,
    pid: u32,
    started: u64,
    guards: Vec<Published>,
    pruned: Vec<Span>,
}

#[derive(Debug, Serialize, Deserialize)]
struct Published {
    display: String,
    rect: [f64; 4],
    from: u64,
    until: Option<u64>,
    input: bool,
}

#[derive(Debug, Serialize, Deserialize)]
struct Span {
    display: String,
    from: u64,
    until: u64,
}

/// Converts between `Instant`, which is `CLOCK_MONOTONIC` on Linux, and that clock's nanoseconds,
/// which every process on the machine shares.
struct Clock {
    at: Instant,
    mono: u64,
}

impl Clock {
    fn now() -> Self {
        let mut time = libc::timespec { tv_sec: 0, tv_nsec: 0 };
        // SAFETY: `time` is a valid, writable timespec for the duration of the call.
        unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut time) };
        let mono = u64::try_from(time.tv_sec).unwrap_or(0) * 1_000_000_000 + u64::try_from(time.tv_nsec).unwrap_or(0);
        Self { at: Instant::now(), mono }
    }

    fn to_mono(&self, instant: Instant) -> u64 {
        match instant.checked_duration_since(self.at) {
            Some(later) => self.mono.saturating_add(later.as_nanos() as u64),
            None => self.mono.saturating_sub(self.at.duration_since(instant).as_nanos() as u64),
        }
    }

    fn to_instant(&self, mono: u64) -> Instant {
        if mono >= self.mono {
            self.at + Duration::from_nanos(mono - self.mono)
        } else {
            self.at.checked_sub(Duration::from_nanos(self.mono - mono)).unwrap_or(self.at)
        }
    }
}

/// When the process `pid` started, in clock ticks since boot, which tells a live process from a
/// later one that reused its number.
fn started(pid: u32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.split_whitespace().nth(19)?.parse().ok()
}

/// Whether the process that wrote the file at `path`, named `<pid>-<start>-<n>.json`, still runs.
fn alive(path: &Path) -> bool {
    let name = path.file_stem().and_then(|name| name.to_str()).unwrap_or_default();
    let mut parts = name.split('-');
    let pid = parts.next().and_then(|pid| pid.parse().ok());
    let start = parts.next().and_then(|start| start.parse::<u64>().ok());
    pid.zip(start).is_some_and(|(pid, start)| started(pid) == Some(start))
}

/// This registry's file in the shared directory, and what it knows of files whose process died.
#[derive(Debug)]
pub(super) struct Shared {
    dir: PathBuf,
    own: PathBuf,
    pid: u32,
    started: u64,
    dead: HashMap<PathBuf, Instant>,
    /// The files of live processes this registry has read. One that goes missing while its process
    /// lives held guards this registry can no longer see.
    known: HashSet<PathBuf>,
    published: bool,
    /// The last publish failed, so the others may read guards this registry no longer holds.
    stale: bool,
}

/// Creates `dir` private to this user if it is missing, and checks that it is.
fn private(dir: &Path) -> Result<(), &'static str> {
    match fs::DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(_) => return Err(NO_RUNTIME_DIR),
    }
    checked(dir)
}

fn checked(dir: &Path) -> Result<(), &'static str> {
    let meta = fs::symlink_metadata(dir).map_err(|_| NO_RUNTIME_DIR)?;
    // SAFETY: geteuid has no preconditions and cannot fail.
    let uid = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != uid || meta.permissions().mode() & 0o077 != 0 {
        return Err(UNSAFE_DIR);
    }
    Ok(())
}

impl Shared {
    /// Opens the shared directory under `runtime`, creating it private to this user.
    pub(super) fn open(runtime: Option<PathBuf>) -> Result<Self, &'static str> {
        let runtime = runtime.filter(|dir| dir.is_absolute()).ok_or(NO_RUNTIME_DIR)?;
        let dir = runtime.join(DIR);
        private(&dir)?;
        let pid = std::process::id();
        let started = started(pid).ok_or(NO_RUNTIME_DIR)?;
        let n = REGISTRIES.fetch_add(1, Ordering::Relaxed);
        let own = dir.join(format!("{pid}-{started}-{n}.json"));
        Ok(Self { dir, own, pid, started, dead: HashMap::new(), known: HashSet::new(), published: false, stale: false })
    }

    /// Whether this registry must publish again: its last publish failed, or its file is gone.
    pub(super) fn wants_publish(&self) -> bool {
        self.stale || (self.published && !self.own.exists())
    }

    /// Writes this registry's guards for the others to read, replacing what it wrote before, and
    /// recreates the shared directory if it is gone.
    pub(super) fn publish(
        &mut self,
        entries: &[Entry],
        pruned: &HashMap<String, (Instant, Instant)>,
    ) -> Result<(), &'static str> {
        self.stale = true;
        private(&self.dir)?;
        let clock = Clock::now();
        let guards = entries
            .iter()
            .filter_map(|entry| {
                let rect = entry.region.rect;
                Some(Published {
                    display: entry.region.display.clone()?,
                    rect: [rect.x(), rect.y(), rect.width(), rect.height()],
                    from: clock.to_mono(entry.from),
                    until: entry.until.map(|until| clock.to_mono(until)),
                    input: entry.holds_input,
                })
            })
            .collect();
        let pruned = pruned
            .iter()
            .map(|(display, &(from, until))| Span {
                display: display.clone(),
                from: clock.to_mono(from),
                until: clock.to_mono(until),
            })
            .collect();
        let record = Record { version: VERSION, pid: self.pid, started: self.started, guards, pruned };
        let text = serde_json::to_vec(&record).map_err(|_| NOT_SHARED)?;
        let temporary = self.own.with_extension("tmp");
        let written = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&temporary)
            .and_then(|mut file| file.write_all(&text))
            .and_then(|()| fs::rename(&temporary, &self.own));
        written.map_err(|_| {
            let _ = fs::remove_file(&temporary);
            NOT_SHARED
        })?;
        self.published = true;
        self.stale = false;
        Ok(())
    }

    /// Removes the files of processes that died long enough ago, once their guards' spans are
    /// published in this registry's own file.
    pub(super) fn retire(&mut self, gone: &[PathBuf]) {
        for path in gone {
            let _ = fs::remove_file(path);
            self.dead.remove(path);
            self.known.remove(path);
        }
    }

    /// The guards of every other registry. A process that has died keeps its guards until
    /// `GUARD_LINGER` after this registry first saw it gone, and after that its file is listed in
    /// `gone`, with the spans of its guards in `retired`. A directory that is missing or no longer
    /// private reads as unreadable: the guards it held are unknown.
    pub(super) fn read(&mut self, now: Instant) -> Seen {
        let mut seen = Seen::default();
        let listing = match checked(&self.dir).and_then(|()| fs::read_dir(&self.dir).map_err(|_| NO_RUNTIME_DIR)) {
            Ok(listing) => listing,
            Err(_) => {
                seen.unreadable = true;
                return seen;
            }
        };
        let clock = Clock::now();
        let mut present = Vec::new();
        for item in listing {
            let Ok(item) = item else {
                seen.unreadable = true;
                continue;
            };
            let path = item.path();
            if path == self.own || path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            present.push(path.clone());
            if let Err(Gone) = self.read_one(&path, &clock, now, &mut seen) {
                seen.gone.push(path);
            }
        }
        self.dead.retain(|path, _| present.contains(path));
        self.known.retain(|path| present.contains(path) || alive(path));
        if self.known.iter().any(|path| !present.contains(path)) {
            seen.unreadable = true;
        }
        self.known.extend(present.into_iter().filter(|path| !seen.gone.contains(path)));
        seen
    }

    fn read_one(&mut self, path: &Path, clock: &Clock, now: Instant, seen: &mut Seen) -> Result<(), Gone> {
        let record = match fs::read(path) {
            Ok(text) => serde_json::from_slice::<Record>(&text).ok().filter(|record| record.version == VERSION),
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(_) => None,
        };
        let Some(record) = record else {
            seen.unreadable = true;
            return Ok(());
        };
        let ended = (started(record.pid) != Some(record.started))
            .then(|| *self.dead.entry(path.to_owned()).or_insert(now) + GUARD_LINGER);
        let gone = ended.is_some_and(|ended| now >= ended + GUARD_LINGER);
        let pruned = record
            .pruned
            .into_iter()
            .map(|span| (span.display, clock.to_instant(span.from), clock.to_instant(span.until)));
        if gone {
            seen.retired.extend(pruned);
            let ended = ended.unwrap_or(now);
            for guard in record.guards {
                let until = guard.until.map_or(ended, |until| clock.to_instant(until).min(ended));
                seen.retired.push((guard.display, clock.to_instant(guard.from), until));
            }
            return Err(Gone);
        }
        seen.pruned.extend(pruned);
        for guard in record.guards {
            let [x, y, width, height] = guard.rect;
            let Ok(rect) = NormalizedRect::new(x, y, width, height) else {
                seen.unreadable = true;
                continue;
            };
            let until = guard.until.map(|until| clock.to_instant(until));
            let until = match (until, ended) {
                (Some(until), Some(ended)) => Some(until.min(ended)),
                (until, ended) => until.or(ended),
            };
            seen.entries.push(Entry {
                id: 0,
                region: exclusion("screen-guard-shared".into(), "", &guard.display, rect),
                from: clock.to_instant(guard.from),
                until,
                holds_input: guard.input,
            });
        }
        Ok(())
    }
}

/// A file whose process died long enough ago to forget.
struct Gone;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::display::DisplayInfo;
    use crate::privacy::{PrivacyPolicyHandle, guard::ScreenGuards};

    struct Runtime(PathBuf);

    impl Runtime {
        fn new() -> Self {
            static N: AtomicU64 = AtomicU64::new(0);
            let n = N.fetch_add(1, Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!("opendyv-guards-{}-{n}", std::process::id()));
            let _ = fs::remove_dir_all(&dir);
            fs::DirBuilder::new().mode(0o700).create(&dir).unwrap();
            Self(dir)
        }

        fn handle(&self) -> PrivacyPolicyHandle {
            let handle = PrivacyPolicyHandle::default();
            handle.share_guards(&ScreenGuards::shared_in(Some(self.0.clone())));
            handle
        }

        fn shared(&self) -> PathBuf {
            self.0.join(DIR)
        }

        fn files(&self) -> usize {
            fs::read_dir(self.shared()).map_or(0, Iterator::count)
        }

        fn has(&self, name: &str) -> bool {
            self.shared().join(name).exists()
        }
    }

    impl Drop for Runtime {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn display(name: &str) -> DisplayInfo {
        DisplayInfo {
            id: 1,
            name: name.into(),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            scale_factor: 1.0,
            is_primary: true,
        }
    }

    fn whole(regions: &[crate::privacy::RegionMask]) -> bool {
        regions.iter().any(|region| region.rect == NormalizedRect::new(0.0, 0.0, 1.0, 1.0).unwrap())
    }

    #[test]
    fn a_guard_masks_and_holds_its_display_in_every_registry_on_the_desktop() {
        let runtime = Runtime::new();
        let (launcher, session) = (runtime.handle(), runtime.handle());
        let (main, side) = (display("DP-1"), display("DP-2"));
        let before = Instant::now();
        assert!(!session.guarded());
        let selecting = launcher.guard_display(&main, "Selecting a mask zone").unwrap();
        let area = NormalizedRect::new(0.25, 0.25, 0.5, 0.5).unwrap();
        let border = launcher.guard(&main, area, "").unwrap();
        let now = Instant::now();
        let held = session.guards(&main, before, now);
        assert_eq!(held.len(), 2, "{held:?}");
        assert!(held.iter().any(|region| region.rect == area));
        assert!(session.holds_input(&main, now) && !session.holds_input(&side, now));
        assert!(session.guards(&side, before, now).is_empty());
        assert!(session.guarded());
        let meta = fs::metadata(runtime.shared()).unwrap();
        assert_eq!(meta.permissions().mode() & 0o777, 0o700);

        let shown_until = Instant::now();
        selecting.release_at(shown_until);
        drop(border);
        assert!(session.holds_input(&main, shown_until), "the release lingers across processes too");
        let later = Instant::now() + GUARD_LINGER + Duration::from_millis(5);
        assert!(!session.holds_input(&main, later));
        assert!(session.guards(&main, later, later).is_empty());
        assert_eq!(session.guards(&main, shown_until, later).len(), 2, "a late frame from before the end");
    }

    fn write_dead(runtime: &Runtime, display: &DisplayInfo) -> Clock {
        let clock = Clock::now();
        let record = Record {
            version: VERSION,
            pid: std::process::id(),
            started: 0,
            guards: vec![Published {
                display: display.name.clone(),
                rect: [0.0, 0.0, 1.0, 1.0],
                from: clock.mono,
                until: None,
                input: true,
            }],
            pruned: Vec::new(),
        };
        fs::write(runtime.shared().join(DEAD), serde_json::to_vec(&record).unwrap()).unwrap();
        clock
    }

    const DEAD: &str = "1-0-0.json";

    #[test]
    fn a_dead_process_keeps_its_guards_only_until_they_linger_out() {
        let runtime = Runtime::new();
        let (session, other) = (runtime.handle(), runtime.handle());
        let main = display("DP-1");
        write_dead(&runtime, &main);
        let now = Instant::now();
        assert!(other.holds_input(&main, now));
        assert!(session.holds_input(&main, now), "its guard holds when first seen dead");
        let lingering = now + GUARD_LINGER / 2;
        assert!(session.holds_input(&main, lingering));
        let ended = now + GUARD_LINGER + Duration::from_millis(1);
        assert!(!session.holds_input(&main, ended));
        assert!(runtime.has(DEAD));
        let gone = now + 2 * GUARD_LINGER + Duration::from_millis(1);
        assert!(session.guards(&main, gone, gone).is_empty());
        assert!(!runtime.has(DEAD), "its file is removed");
        assert_eq!(runtime.files(), 1, "the remover publishes what the dead guards covered");
        assert!(whole(&session.guards(&main, now, gone)), "a frame from while it held is still masked");
        assert!(whole(&other.guards(&main, now, gone)), "and so is it for a reader that never saw the file go");
        assert!(!whole(&other.guards(&main, gone, gone)));
    }

    #[test]
    fn a_missing_directory_guards_every_display_until_the_publisher_restores_it() {
        let runtime = Runtime::new();
        let (launcher, session) = (runtime.handle(), runtime.handle());
        let main = display("DP-1");
        let _held = launcher.guard_display(&main, "").unwrap();
        fs::remove_dir_all(runtime.shared()).unwrap();
        let now = Instant::now();
        assert!(whole(&session.guards(&main, now, now)) && session.holds_input(&display("DP-2"), now));
        assert!(launcher.guarded(), "the publisher reads, and writes its record again");
        assert!(session.holds_input(&main, now) && !session.holds_input(&display("DP-2"), now));
    }

    #[test]
    fn a_live_process_whose_file_goes_missing_guards_every_display() {
        let runtime = Runtime::new();
        let session = runtime.handle();
        let main = display("DP-1");
        let pid = std::process::id();
        let name = format!("{pid}-{}-999.json", started(pid).unwrap());
        let record =
            Record { version: VERSION, pid, started: started(pid).unwrap(), guards: Vec::new(), pruned: Vec::new() };
        fs::write(runtime.shared().join(&name), serde_json::to_vec(&record).unwrap()).unwrap();
        let now = Instant::now();
        assert!(!session.holds_input(&main, now));
        fs::remove_file(runtime.shared().join(&name)).unwrap();
        assert!(whole(&session.guards(&main, now, now)), "what it guards now is unknown");
        fs::write(runtime.shared().join(&name), serde_json::to_vec(&record).unwrap()).unwrap();
        assert!(!session.holds_input(&main, now), "until its file is back");
    }

    #[test]
    fn an_idle_registry_restores_its_record_without_being_read() {
        let runtime = Runtime::new();
        let (launcher, session) = (runtime.handle(), runtime.handle());
        let main = display("DP-1");
        let _held = launcher.guard_display(&main, "").unwrap();
        fs::remove_dir_all(runtime.shared()).unwrap();
        std::thread::sleep(GUARD_LINGER + Duration::from_millis(100));
        let now = Instant::now();
        assert!(session.holds_input(&main, now) && !session.holds_input(&display("DP-2"), now));
    }

    #[test]
    fn a_release_that_cannot_be_published_is_published_on_the_next_read() {
        let runtime = Runtime::new();
        let (launcher, session) = (runtime.handle(), runtime.handle());
        let main = display("DP-1");
        let held = launcher.guard_display(&main, "").unwrap();
        fs::set_permissions(runtime.shared(), fs::Permissions::from_mode(0o500)).unwrap();
        held.release_at(Instant::now() - GUARD_LINGER);
        fs::set_permissions(runtime.shared(), fs::Permissions::from_mode(0o700)).unwrap();
        let now = Instant::now();
        assert!(session.holds_input(&main, now), "the others still read the guard it could not end");
        std::thread::sleep(GUARD_LINGER + Duration::from_millis(100));
        assert!(!session.holds_input(&main, Instant::now()), "the idle publisher ended it for them");
    }

    #[test]
    fn a_file_that_cannot_be_read_guards_every_display() {
        let runtime = Runtime::new();
        let session = runtime.handle();
        let (main, side) = (display("DP-1"), display("DP-2"));
        session.guarded();
        fs::write(runtime.shared().join(format!("{}-1-0.json", std::process::id())), b"{").unwrap();
        let now = Instant::now();
        assert!(whole(&session.guards(&main, now, now)) && whole(&session.guards(&side, now, now)));
        assert!(session.holds_input(&side, now));
        assert!(session.guarded());
        fs::remove_file(runtime.shared().join(format!("{}-1-0.json", std::process::id()))).unwrap();
        assert!(!session.guarded());
    }

    #[test]
    fn without_a_private_runtime_directory_no_guard_is_taken() {
        let main = display("DP-1");
        let handle = PrivacyPolicyHandle::default();
        handle.share_guards(&ScreenGuards::shared_in(None));
        assert_eq!(handle.guard_display(&main, "").unwrap_err(), NO_RUNTIME_DIR);
        assert!(!handle.guarded(), "a session with no runtime directory shares nothing to wait for");

        let runtime = Runtime::new();
        fs::DirBuilder::new().mode(0o755).create(runtime.shared()).unwrap();
        fs::set_permissions(runtime.shared(), fs::Permissions::from_mode(0o755)).unwrap();
        let handle = runtime.handle();
        assert_eq!(handle.guard(&main, NormalizedRect::new(0.0, 0.0, 0.5, 0.5).unwrap(), "").unwrap_err(), UNSAFE_DIR);
        assert_eq!(runtime.files(), 0);
        let now = Instant::now();
        assert!(whole(&handle.guards(&main, now, now)) && handle.holds_input(&main, now), "it fails closed");

        fs::set_permissions(runtime.shared(), fs::Permissions::from_mode(0o700)).unwrap();
        assert!(!handle.holds_input(&main, Instant::now()), "and opens the directory once it is private");
        assert!(handle.guard_display(&main, "").is_ok());
    }

    #[test]
    fn a_guard_that_cannot_be_published_is_not_taken() {
        let runtime = Runtime::new();
        let handle = runtime.handle();
        let main = display("DP-1");
        handle.guarded();
        fs::set_permissions(runtime.shared(), fs::Permissions::from_mode(0o500)).unwrap();
        let refused = handle.guard_display(&main, "");
        fs::set_permissions(runtime.shared(), fs::Permissions::from_mode(0o700)).unwrap();
        assert_eq!(refused.unwrap_err(), NOT_SHARED);
        assert!(!handle.holds_input(&main, Instant::now()), "nothing is left guarded behind the failure");
    }

    #[test]
    fn the_clock_round_trips_instants() {
        let clock = Clock::now();
        let later = clock.at + Duration::from_millis(1500);
        let earlier = clock.at - Duration::from_millis(250);
        for instant in [later, earlier, clock.at] {
            let back = clock.to_instant(clock.to_mono(instant));
            let off = if back > instant { back - instant } else { instant - back };
            assert!(off < Duration::from_micros(1), "{off:?}");
        }
        let other = Clock::now();
        let off = other.to_instant(clock.mono);
        let off = if off > clock.at { off - clock.at } else { clock.at - off };
        assert!(off < Duration::from_millis(5), "two readings of the clock agree: {off:?}");
    }

    #[test]
    fn this_process_reports_when_it_started() {
        assert!(started(std::process::id()).is_some());
        assert!(started(u32::MAX).is_none());
    }
}
