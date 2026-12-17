use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::Duration;

use enigo::Key;
use opendyv_protocol::{CommandBody, CommandKind};
use tracing::{debug, warn};

use super::{parse_hotkey_sequence, parse_key};

/// How long the terminal keeps its signal keys off after an injected chord ends, so a terminal
/// emulator that turns the chord into a control character late still finds them off.
#[cfg_attr(not(unix), allow(dead_code))]
const SETTLE: Duration = Duration::from_secs(1);

/// The terminal whose signal keys reach this process.
pub(crate) trait Tty: Send {
    /// The control characters the terminal turns into signals for this process. Empty when it
    /// turns none into signals, or when this process is not its foreground job.
    fn signal_chars(&mut self) -> io::Result<Vec<u8>>;
    fn set_signals(&mut self, enabled: bool) -> io::Result<()>;
}

/// Turns the terminal's signal keys off while any `Suspension` lives and for `settle` after the
/// last one ends.
pub(crate) struct TtySignals {
    state: Mutex<TtyState>,
    settle: Duration,
}

struct TtyState {
    tty: Box<dyn Tty>,
    holders: usize,
    generation: u64,
    suspended: Option<Vec<u8>>,
}

pub(crate) struct Suspension(Arc<TtySignals>);

impl TtySignals {
    #[cfg_attr(not(any(unix, test)), allow(dead_code))]
    pub(crate) fn new(tty: Box<dyn Tty>, settle: Duration) -> Arc<Self> {
        Arc::new(Self { state: Mutex::new(TtyState { tty, holders: 0, generation: 0, suspended: None }), settle })
    }

    /// The process's controlling terminal, opened once. `None` without one.
    pub(crate) fn controlling() -> Option<Arc<Self>> {
        #[cfg(unix)]
        {
            static CONTROLLING: std::sync::OnceLock<Option<Arc<TtySignals>>> = std::sync::OnceLock::new();
            CONTROLLING.get_or_init(|| unix::open().map(|tty| Self::new(Box::new(tty), SETTLE))).clone()
        }
        #[cfg(not(unix))]
        {
            None
        }
    }

    fn state(&self) -> MutexGuard<'_, TtyState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Turns the signal keys off when any of `bytes` is one of them.
    pub(crate) fn suspend_for(self: &Arc<Self>, bytes: &[u8]) -> Option<Suspension> {
        if bytes.is_empty() {
            return None;
        }
        let mut state = self.state();
        let signals = match &state.suspended {
            Some(signals) => signals.clone(),
            None => match state.tty.signal_chars() {
                Ok(signals) => signals,
                Err(err) => {
                    debug!("Cannot read this terminal's signal keys: {err}");
                    return None;
                }
            },
        };
        if !bytes.iter().any(|byte| signals.contains(byte)) {
            return None;
        }
        if state.suspended.is_none() {
            if let Err(err) = state.tty.set_signals(false) {
                warn!("Cannot keep an injected chord from signalling this terminal: {err}");
                return None;
            }
            debug!("Turned this terminal's signal keys off for an injected chord");
            state.suspended = Some(signals);
        }
        state.holders += 1;
        state.generation += 1;
        Some(Suspension(Arc::clone(self)))
    }

    /// Turns the signal keys back on now, unless a chord still holds them off.
    pub(crate) fn resume_if_idle(&self) {
        self.resume(None);
    }

    fn resume(&self, generation: Option<u64>) {
        let mut state = self.state();
        if state.holders > 0 || state.suspended.is_none() || generation.is_some_and(|ended| ended != state.generation) {
            return;
        }
        match state.tty.set_signals(true) {
            Ok(()) => {
                state.suspended = None;
                debug!("Turned this terminal's signal keys back on");
            }
            Err(err) => warn!("Cannot turn this terminal's signal keys back on: {err}"),
        }
    }
}

impl Drop for Suspension {
    fn drop(&mut self) {
        let signals = &self.0;
        let generation = {
            let mut state = signals.state();
            state.holders -= 1;
            state.generation += 1;
            state.generation
        };
        let later = Arc::downgrade(signals);
        let settle = signals.settle;
        let timer = thread::Builder::new().name("opendyv-tty-settle".into()).spawn(move || {
            thread::sleep(settle);
            if let Some(signals) = later.upgrade() {
                signals.resume(Some(generation));
            }
        });
        if let Err(err) = timer {
            warn!("Cannot wait for an injected chord to settle: {err}");
            signals.resume(Some(generation));
        }
    }
}

/// Keeps the executor's injected chords from reaching this process as signals through its own
/// terminal.
#[derive(Default)]
pub(crate) struct SignalKeys {
    tty: Option<Arc<TtySignals>>,
    held: Mutex<Held>,
}

#[derive(Default)]
struct Held {
    keys: Vec<Key>,
    suspension: Option<Suspension>,
}

impl SignalKeys {
    pub(crate) fn new(tty: Option<Arc<TtySignals>>) -> Self {
        Self { tty, held: Mutex::default() }
    }

    fn held(&self) -> MutexGuard<'_, Held> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(crate) fn before(&self, cmd: &CommandBody) -> Option<Suspension> {
        let tty = self.tty.as_ref()?;
        let held = self.held().keys.clone();
        tty.suspend_for(&chord_bytes(cmd, &held))
    }

    pub(crate) fn after(&self, cmd: &CommandBody, ok: bool, during: Option<Suspension>) {
        let Some(tty) = &self.tty else { return };
        let mut held = self.held();
        match cmd.kind {
            CommandKind::Hold if ok => held.keys.extend(command_key(cmd)),
            CommandKind::Release if ok => held.keys.clear(),
            _ => {}
        }
        let bytes = control_bytes(&held.keys);
        if bytes.is_empty() {
            held.suspension = None;
        } else if held.suspension.is_none() {
            held.suspension = tty.suspend_for(&bytes);
        }
        drop(held);
        drop(during);
    }

    /// Forgets held keys once the executor has released them.
    pub(crate) fn released(&self) {
        let mut held = self.held();
        held.keys.clear();
        held.suspension = None;
    }

    pub(crate) fn shut_down(&self) {
        self.released();
        if let Some(tty) = &self.tty {
            tty.resume_if_idle();
        }
    }
}

fn command_key(cmd: &CommandBody) -> Option<Key> {
    cmd.key.as_deref().or(cmd.character.as_deref()).and_then(|name| parse_key(name).ok())
}

/// The control characters a terminal could receive while `cmd` runs with `held` keys down.
fn chord_bytes(cmd: &CommandBody, held: &[Key]) -> Vec<u8> {
    let mut keys = held.to_vec();
    let mut bytes = Vec::new();
    match cmd.kind {
        CommandKind::Hotkey => {
            let sequence = cmd.name.as_deref().or(cmd.key.as_deref());
            keys.extend(sequence.and_then(|sequence| parse_hotkey_sequence(sequence).ok()).unwrap_or_default());
        }
        CommandKind::Press | CommandKind::Hold => keys.extend(command_key(cmd)),
        CommandKind::Text => {
            let text = cmd.text.as_deref().unwrap_or_default();
            bytes.extend(text.chars().filter(char::is_ascii_control).map(|ch| ch as u8));
            if holds_control(&keys) {
                keys.extend(text.chars().map(Key::Unicode));
            }
        }
        _ => {}
    }
    bytes.extend(control_bytes(&keys));
    bytes
}

fn holds_control(keys: &[Key]) -> bool {
    keys.iter().any(|key| matches!(key, Key::Control | Key::LControl | Key::RControl))
}

fn control_bytes(keys: &[Key]) -> Vec<u8> {
    if !holds_control(keys) {
        return Vec::new();
    }
    keys.iter().copied().filter_map(control_byte).collect()
}

/// The byte a terminal emulator sends for Control and `key`, following xterm for digits.
fn control_byte(key: Key) -> Option<u8> {
    let Key::Unicode(ch) = key else { return (key == Key::Space).then_some(0) };
    Some(match ch.to_ascii_lowercase() {
        letter @ 'a'..='z' => letter as u8 & 0x1f,
        '@' | ' ' | '2' => 0x00,
        '[' | '3' => 0x1b,
        '\\' | '4' => 0x1c,
        ']' | '5' => 0x1d,
        '^' | '6' => 0x1e,
        '_' | '/' | '-' | '7' => 0x1f,
        '?' | '8' => 0x7f,
        _ => return None,
    })
}

#[cfg(unix)]
mod unix {
    use std::fs::{File, OpenOptions};
    use std::io;
    use std::mem::MaybeUninit;
    use std::os::fd::{AsRawFd, RawFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::ptr;
    use std::sync::Once;
    use std::sync::atomic::{AtomicI32, Ordering};

    use super::Tty;

    #[cfg(not(target_vendor = "apple"))]
    const SIGNAL_CHARS: [usize; 3] = [libc::VINTR, libc::VQUIT, libc::VSUSP];
    #[cfg(target_vendor = "apple")]
    const SIGNAL_CHARS: [usize; 4] = [libc::VINTR, libc::VQUIT, libc::VSUSP, libc::VDSUSP];

    static SUSPENDED: AtomicI32 = AtomicI32::new(-1);
    static RESTORE_AT_EXIT: Once = Once::new();

    pub(super) struct ControllingTty(File);

    pub(super) fn open() -> Option<ControllingTty> {
        let tty = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(libc::O_NOCTTY | libc::O_CLOEXEC)
            .open("/dev/tty")
            .ok()?;
        // SAFETY: isatty only inspects a descriptor this function owns.
        (unsafe { libc::isatty(tty.as_raw_fd()) } == 1).then_some(ControllingTty(tty))
    }

    impl Tty for ControllingTty {
        fn signal_chars(&mut self) -> io::Result<Vec<u8>> {
            let fd = self.0.as_raw_fd();
            // SAFETY: both calls only read the process group and the terminal's foreground group.
            if unsafe { libc::tcgetpgrp(fd) != libc::getpgrp() } {
                return Ok(Vec::new());
            }
            let attrs = attributes(fd)?;
            if attrs.c_lflag & libc::ISIG == 0 {
                return Ok(Vec::new());
            }
            Ok(SIGNAL_CHARS.iter().map(|&at| attrs.c_cc[at]).filter(|&ch| ch != libc::_POSIX_VDISABLE).collect())
        }

        fn set_signals(&mut self, enabled: bool) -> io::Result<()> {
            let fd = self.0.as_raw_fd();
            if enabled {
                set_isig(fd, true)?;
                SUSPENDED.store(-1, Ordering::SeqCst);
                return Ok(());
            }
            RESTORE_AT_EXIT.call_once(|| {
                // SAFETY: the handler only restores ISIG on a descriptor the process keeps open.
                if unsafe { libc::atexit(restore_at_exit) } != 0 {
                    tracing::warn!("Cannot make sure this terminal's signal keys come back on at exit");
                }
            });
            SUSPENDED.store(fd, Ordering::SeqCst);
            set_isig(fd, false).inspect_err(|_| SUSPENDED.store(-1, Ordering::SeqCst))
        }
    }

    extern "C" fn restore_at_exit() {
        let fd = SUSPENDED.swap(-1, Ordering::SeqCst);
        if fd >= 0 {
            let _ = set_isig(fd, true);
        }
    }

    fn attributes(fd: RawFd) -> io::Result<libc::termios> {
        let mut attrs = MaybeUninit::<libc::termios>::uninit();
        // SAFETY: tcgetattr fills the struct when it succeeds, and it is read only then.
        unsafe {
            if libc::tcgetattr(fd, attrs.as_mut_ptr()) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(attrs.assume_init())
        }
    }

    fn set_isig(fd: RawFd, enabled: bool) -> io::Result<()> {
        let mut attrs = attributes(fd)?;
        if enabled {
            attrs.c_lflag |= libc::ISIG;
        } else {
            attrs.c_lflag &= !libc::ISIG;
        }
        let mut ttou = MaybeUninit::<libc::sigset_t>::uninit();
        let mut previous = MaybeUninit::<libc::sigset_t>::uninit();
        // SAFETY: the sets are initialized before use, and the thread's own mask comes back after.
        // With SIGTTOU blocked, a job moved to the background changes the terminal instead of stopping.
        unsafe {
            libc::sigemptyset(ttou.as_mut_ptr());
            libc::sigaddset(ttou.as_mut_ptr(), libc::SIGTTOU);
            libc::pthread_sigmask(libc::SIG_BLOCK, ttou.as_ptr(), previous.as_mut_ptr());
            let set = libc::tcsetattr(fd, libc::TCSANOW, &attrs);
            let error = io::Error::last_os_error();
            libc::pthread_sigmask(libc::SIG_SETMASK, previous.as_ptr(), ptr::null_mut());
            if set == 0 { Ok(()) } else { Err(error) }
        }
    }
}

#[cfg(test)]
pub(crate) mod fake {
    use std::io;
    use std::sync::{Arc, Mutex};

    use super::Tty;

    /// Records each change as `(enabled, marker())` so tests can order it against other events.
    pub(crate) struct FakeTty {
        pub(crate) signals: Vec<u8>,
        pub(crate) changes: Arc<Mutex<Vec<(bool, usize)>>>,
        pub(crate) marker: Box<dyn Fn() -> usize + Send>,
        pub(crate) fail: bool,
    }

    impl FakeTty {
        pub(crate) fn new(changes: &Arc<Mutex<Vec<(bool, usize)>>>) -> Self {
            Self { signals: vec![0x03, 0x1c, 0x1a], changes: Arc::clone(changes), marker: Box::new(|| 0), fail: false }
        }
    }

    impl Tty for FakeTty {
        fn signal_chars(&mut self) -> io::Result<Vec<u8>> {
            Ok(self.signals.clone())
        }

        fn set_signals(&mut self, enabled: bool) -> io::Result<()> {
            if self.fail {
                return Err(io::Error::other("not a terminal"));
            }
            self.changes.lock().unwrap().push((enabled, (self.marker)()));
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use opendyv_protocol::parse_dsl_line;

    use super::fake::FakeTty;
    use super::*;

    const TEST_SETTLE: Duration = Duration::from_millis(40);

    fn signals(tty: FakeTty) -> Arc<TtySignals> {
        TtySignals::new(Box::new(tty), TEST_SETTLE)
    }

    fn wait_for(changes: &Arc<Mutex<Vec<(bool, usize)>>>, count: usize) -> Vec<(bool, usize)> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let seen = changes.lock().unwrap().clone();
            if seen.len() >= count || Instant::now() > deadline {
                return seen;
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn bytes(line: &str, held: &[Key]) -> Vec<u8> {
        chord_bytes(&parse_dsl_line(line).unwrap(), held)
    }

    #[test]
    fn control_chords_map_to_the_bytes_a_terminal_sends() {
        assert_eq!(control_byte(Key::Unicode('c')), Some(0x03));
        assert_eq!(control_byte(Key::Unicode('Z')), Some(0x1a));
        assert_eq!(control_byte(Key::Unicode('\\')), Some(0x1c));
        assert_eq!(control_byte(Key::Unicode('4')), Some(0x1c));
        assert_eq!(control_byte(Key::Space), Some(0x00));
        assert_eq!(control_byte(Key::Unicode('é')), None);
        assert_eq!(control_byte(Key::F1), None);
    }

    #[test]
    fn only_chords_with_control_down_reach_the_terminal_as_control_characters() {
        assert_eq!(bytes("hotkey ctrl+c", &[]), [0x03]);
        assert_eq!(bytes("hotkey ctrl+shift+z", &[]), [0x1a]);
        assert!(bytes("hotkey shift+c", &[]).is_empty());
        assert!(bytes("hotkey alt+c", &[]).is_empty());
        assert!(bytes("press c", &[]).is_empty());
        assert_eq!(bytes("press c", &[Key::Control]), [0x03]);
        assert_eq!(bytes("hold ctrl", &[Key::Unicode('c')]), [0x03]);
        assert!(bytes("hold ctrl", &[]).is_empty());
        assert!(bytes("type c", &[]).is_empty());
        assert_eq!(bytes("type ac", &[Key::LControl]), [0x01, 0x03]);
        assert!(bytes("click 10,10", &[Key::Control]).is_empty());
        if cfg!(not(target_os = "macos")) {
            assert_eq!(bytes("hotkey cmd+c", &[]), [0x03]);
        }
        let mut raw = CommandBody::empty(CommandKind::Text);
        raw.text = Some("a\u{3}b".into());
        assert_eq!(chord_bytes(&raw, &[]), [0x03]);
    }

    #[test]
    fn a_signal_chord_turns_the_signal_keys_off_until_it_settles() {
        let changes = Arc::default();
        let tty = signals(FakeTty::new(&changes));
        let suspension = tty.suspend_for(&[0x03]).expect("Ctrl+C is the terminal's interrupt key");
        assert_eq!(*changes.lock().unwrap(), [(false, 0)]);
        drop(suspension);
        assert_eq!(changes.lock().unwrap().len(), 1, "the signal keys stay off while the chord settles");
        assert_eq!(wait_for(&changes, 2), [(false, 0), (true, 0)]);
    }

    #[test]
    fn other_chords_leave_the_terminal_alone() {
        let changes = Arc::default();
        let tty = signals(FakeTty::new(&changes));
        assert!(tty.suspend_for(&[0x01, 0x16]).is_none());
        assert!(tty.suspend_for(&[]).is_none());
        let background = signals(FakeTty { signals: Vec::new(), ..FakeTty::new(&changes) });
        assert!(background.suspend_for(&[0x03]).is_none());
        let failing = signals(FakeTty { fail: true, ..FakeTty::new(&changes) });
        assert!(failing.suspend_for(&[0x03]).is_none());
        thread::sleep(TEST_SETTLE * 2);
        assert!(changes.lock().unwrap().is_empty());
    }

    #[test]
    fn overlapping_chords_turn_the_signal_keys_on_once_after_the_last_settles() {
        let changes = Arc::default();
        let tty = signals(FakeTty::new(&changes));
        let first = tty.suspend_for(&[0x03]).unwrap();
        let second = tty.suspend_for(&[0x1a]).unwrap();
        drop(first);
        thread::sleep(TEST_SETTLE * 3);
        tty.resume_if_idle();
        assert_eq!(*changes.lock().unwrap(), [(false, 0)], "a live chord keeps the signal keys off");
        drop(second);
        assert_eq!(wait_for(&changes, 2), [(false, 0), (true, 0)]);
        thread::sleep(TEST_SETTLE * 2);
        assert_eq!(changes.lock().unwrap().len(), 2);
    }

    #[test]
    fn shutting_down_turns_the_signal_keys_on_without_waiting() {
        let changes = Arc::default();
        let keys = SignalKeys::new(Some(TtySignals::new(Box::new(FakeTty::new(&changes)), Duration::from_secs(60))));
        let hold = parse_dsl_line("hold ctrl").unwrap();
        let during = keys.before(&hold);
        keys.after(&hold, true, during);
        let press = parse_dsl_line("hold c").unwrap();
        let during = keys.before(&press);
        assert!(during.is_some());
        keys.after(&press, true, during);
        assert_eq!(*changes.lock().unwrap(), [(false, 0)]);
        keys.shut_down();
        assert_eq!(*changes.lock().unwrap(), [(false, 0), (true, 0)]);
    }
}
