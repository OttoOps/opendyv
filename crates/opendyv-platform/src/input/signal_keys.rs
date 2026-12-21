use std::io;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use enigo::Key;
use opendyv_protocol::{CommandBody, CommandKind};
use tracing::{debug, warn};

use super::{PlatformError, is_modifier_key, parse_hotkey_sequence, parse_key};

/// How long the terminal keeps its signal keys off after an injected chord ends, so a terminal
/// emulator that turns the chord into a control character late still finds them off.
#[cfg_attr(not(unix), allow(dead_code))]
const SETTLE: Duration = Duration::from_secs(1);

/// The longest stretch injected input may keep the signal keys off, so the operator's own Ctrl+C
/// still stops opendyv while a peer holds a signal chord or keeps sending them.
#[cfg_attr(not(unix), allow(dead_code))]
const LONGEST_OFF: Duration = Duration::from_secs(10);

/// How long the signal keys must stay on before injected input may start a new stretch. A shorter
/// time on counts as part of the stretch.
#[cfg_attr(not(unix), allow(dead_code))]
const REST: Duration = Duration::from_secs(3);

/// The signal keys of a terminal with the default `stty` settings.
#[cfg(not(target_vendor = "apple"))]
const DEFAULT_SIGNAL_CHARS: [u8; 3] = [0x03, 0x1c, 0x1a];
#[cfg(target_vendor = "apple")]
const DEFAULT_SIGNAL_CHARS: [u8; 4] = [0x03, 0x1c, 0x1a, 0x19];

/// The terminal whose signal keys reach this process.
pub(crate) trait Tty: Send {
    /// The characters the terminal turns into signals for this process. Empty when it turns none
    /// into signals, or when this process is not its foreground job.
    fn signal_chars(&mut self) -> io::Result<Vec<u8>>;
    fn set_signals(&mut self, enabled: bool) -> io::Result<()>;
}

/// Turns the terminal's signal keys off while any `Suspension` lives and for `settle` after the
/// last one ends, for at most `longest_off` plus `settle` at a stretch. A stretch only ends once
/// they have been on for `rest`.
pub(crate) struct TtySignals {
    state: Mutex<TtyState>,
    settle: Duration,
    longest_off: Duration,
    rest: Duration,
}

struct TtyState {
    tty: Box<dyn Tty>,
    holders: usize,
    generation: u64,
    stretch: u64,
    suspended: Option<Vec<u8>>,
    off_since: Option<Instant>,
    on_since: Option<Instant>,
}

pub(crate) struct Suspension(Arc<TtySignals>, u64);

impl Suspension {
    /// Whether the signal keys are still off for this suspension, rather than back on because its
    /// stretch reached the limit.
    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    pub(crate) fn holds(&self) -> bool {
        let state = self.0.state();
        state.stretch == self.1 && state.suspended.is_some()
    }
}

impl TtySignals {
    #[cfg_attr(not(any(unix, test)), allow(dead_code))]
    pub(crate) fn new(tty: Box<dyn Tty>, settle: Duration) -> Arc<Self> {
        Self::with_limits(tty, settle, LONGEST_OFF, REST)
    }

    #[cfg_attr(not(any(unix, test)), allow(dead_code))]
    fn with_limits(tty: Box<dyn Tty>, settle: Duration, longest_off: Duration, rest: Duration) -> Arc<Self> {
        let state =
            TtyState { tty, holders: 0, generation: 0, stretch: 0, suspended: None, off_since: None, on_since: None };
        Arc::new(Self { state: Mutex::new(state), settle, longest_off, rest })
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

    /// Turns the signal keys off when the terminal could read one of them in `typed`. Fails when
    /// it could and they can't be turned off, or must stay on so the operator can stop opendyv.
    fn suspend_for(self: &Arc<Self>, typed: &Typed) -> io::Result<Option<Suspension>> {
        let mut state = self.state();
        let Some(signals) = state.signals_in(typed)? else { return Ok(None) };
        let now = Instant::now();
        let since = match (state.off_since, state.on_since) {
            (Some(since), on) if on.is_none_or(|on| now < on + self.rest) => since,
            _ => now,
        };
        if now >= since + self.longest_off {
            return Err(io::Error::other(format!(
                "they stay off for at most {:?} and must then be on for {:?}, so the operator can stop opendyv \
                 with Ctrl+C",
                self.longest_off, self.rest
            )));
        }
        if state.suspended.is_none() {
            state.stretch += 1;
            self.limit(state.stretch, since + self.longest_off + self.settle)?;
            state.tty.set_signals(false)?;
            debug!("Turned this terminal's signal keys off for injected input");
            state.suspended = Some(signals);
            state.off_since = Some(since);
            state.on_since = None;
        }
        state.holders += 1;
        state.generation += 1;
        Ok(Some(Suspension(Arc::clone(self), state.stretch)))
    }

    fn limit(self: &Arc<Self>, stretch: u64, deadline: Instant) -> io::Result<()> {
        let later = Arc::downgrade(self);
        let retry = self.settle / 10;
        thread::Builder::new()
            .name("opendyv-tty-limit".into())
            .spawn(move || {
                thread::sleep(deadline.saturating_duration_since(Instant::now()));
                for attempt in 0u64.. {
                    let Some(signals) = later.upgrade() else { return };
                    match signals.end_stretch(stretch) {
                        Ok(()) => return,
                        Err(err) if attempt == 0 => warn!("Cannot turn this terminal's signal keys back on: {err}"),
                        Err(err) => debug!("Still cannot turn this terminal's signal keys back on: {err}"),
                    }
                    drop(signals);
                    thread::sleep(retry);
                }
            })
            .map(drop)
    }

    /// Turns the signal keys back on when `stretch` still keeps them off, whatever still holds it.
    fn end_stretch(&self, stretch: u64) -> io::Result<()> {
        let mut state = self.state();
        if state.stretch != stretch || state.suspended.is_none() {
            return Ok(());
        }
        state.tty.set_signals(true)?;
        state.suspended = None;
        state.on_since = Some(Instant::now());
        state.holders = 0;
        state.generation += 1;
        warn!(
            "Turned this terminal's signal keys back on after {:?} off, so Ctrl+C can stop opendyv",
            self.longest_off
        );
        Ok(())
    }

    /// Turns the signal keys back on now, unless injected input still holds them off.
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
                state.on_since = Some(Instant::now());
                debug!("Turned this terminal's signal keys back on");
            }
            Err(err) => warn!("Cannot turn this terminal's signal keys back on: {err}"),
        }
    }
}

impl TtyState {
    /// The terminal's signal keys, when the terminal could read one of them in `typed`.
    fn signals_in(&mut self, typed: &Typed) -> io::Result<Option<Vec<u8>>> {
        if typed.is_empty() {
            return Ok(None);
        }
        let signals = match &self.suspended {
            Some(signals) => signals.clone(),
            None => match self.tty.signal_chars() {
                Ok(signals) => signals,
                Err(err) if DEFAULT_SIGNAL_CHARS.iter().any(|&byte| typed.includes(byte)) => return Err(err),
                Err(err) => {
                    debug!("Cannot read this terminal's signal keys: {err}");
                    return Ok(None);
                }
            },
        };
        Ok(signals.iter().any(|&byte| typed.includes(byte)).then_some(signals))
    }
}

impl Drop for Suspension {
    fn drop(&mut self) {
        let Self(signals, stretch) = self;
        let generation = {
            let mut state = signals.state();
            if state.stretch != *stretch || state.suspended.is_none() {
                return;
            }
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
            warn!("Cannot wait for injected input to settle: {err}");
            signals.resume(Some(generation));
        }
    }
}

/// Keeps injected input from reaching this process as signals through its own terminal. Callers
/// pass the keys their backend holds down, as it tracks them.
#[derive(Default)]
pub(crate) struct SignalKeys {
    tty: Option<Arc<TtySignals>>,
    held: Mutex<Option<Suspension>>,
}

impl SignalKeys {
    pub(crate) fn new(tty: Option<Arc<TtySignals>>) -> Self {
        Self { tty, held: Mutex::default() }
    }

    fn held(&self) -> MutexGuard<'_, Option<Suspension>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Turns the terminal's signal keys off when `cmd`, run with `held` keys down, could type one
    /// of them, as `Typed::by` reads it with `keys_follow_layout`. Fails, before anything is injected, when it could and they can't be turned off, and
    /// for text that could, which could keep them off for as long as it takes to type.
    pub(crate) fn before(
        &self,
        cmd: &CommandBody,
        held: &[Key],
        keys_follow_layout: bool,
    ) -> Result<Option<Suspension>, PlatformError> {
        let Some(tty) = &self.tty else { return Ok(None) };
        let typed = Typed::by(cmd, held, keys_follow_layout);
        let unguarded = |err| {
            PlatformError::Input(format!(
                "refused input that could type a signal key into opendyv's own terminal, since its signal keys \
                 can't be turned off: {err}"
            ))
        };
        if cmd.kind == CommandKind::Text {
            return match tty.state().signals_in(&typed) {
                Ok(None) => Ok(None),
                Ok(Some(_)) => Err(PlatformError::Input(
                    "refused text that could type a signal key into opendyv's own terminal; send that key with \
                     press or hotkey"
                        .into(),
                )),
                Err(err) => Err(unguarded(err)),
            };
        }
        tty.suspend_for(&typed).map_err(unguarded)
    }

    /// Keeps the signal keys off while the keys still `held` after a command repeat one of them,
    /// and lets the command's own suspension settle.
    pub(crate) fn after(&self, held: &[Key], keys_follow_layout: bool, during: Option<Suspension>) {
        let Some(tty) = &self.tty else { return };
        let repeating = Typed::repeating(held, keys_follow_layout);
        let mut kept = self.held();
        let repeats_signal = tty.state().signals_in(&repeating);
        match repeats_signal {
            Ok(None) => *kept = None,
            Ok(Some(_)) if kept.is_some() => {}
            _ => {
                *kept = tty.suspend_for(&repeating).unwrap_or_else(|err| {
                    warn!("Cannot keep held keys from signalling this terminal: {err}");
                    None
                });
            }
        }
        drop(kept);
        drop(during);
    }

    /// Whether held keys keep the signal keys off.
    pub(crate) fn holds(&self) -> bool {
        self.held().is_some()
    }

    /// Lets the held keys' suspension settle once the backend has released them.
    pub(crate) fn released(&self) {
        *self.held() = None;
    }

    pub(crate) fn shut_down(&self) {
        self.released();
        if let Some(tty) = &self.tty {
            tty.resume_if_idle();
        }
    }
}

/// The bytes xterm, rxvt and the Linux console send in escape sequences for keys without a
/// character and for modified keys, as in `ESC [ Z` for Shift+Tab or `CSI 27 ; 5 ; 99 ~`.
const ESCAPE_SEQUENCES: &[u8] = b"\x1b\x7f[O0123456789;~$^@ABCDEFHPQRSZabcdu";

/// What a terminal could read from injected input: `bytes`, and any printable byte when
/// `printable`.
#[derive(Debug, Default)]
struct Typed {
    bytes: Vec<u8>,
    printable: bool,
    unknown_layout: bool,
}

impl Typed {
    /// `keys_follow_layout` is false for a backend that sends the US-QWERTY key for a character,
    /// which another layout can turn into any character.
    fn by(cmd: &CommandBody, held: &[Key], keys_follow_layout: bool) -> Self {
        let mut typed = Self { unknown_layout: !keys_follow_layout, ..Self::default() };
        match cmd.kind {
            CommandKind::Press => {
                if let Some(key) = command_key(cmd) {
                    typed.key(key, held);
                }
            }
            CommandKind::Hold if cmd.button.is_none() => {
                let mut keys = held.to_vec();
                keys.extend(command_key(cmd));
                typed = Self::repeating(&keys, keys_follow_layout);
            }
            CommandKind::Hotkey => {
                let sequence = cmd.name.as_deref().or(cmd.key.as_deref());
                let parts = sequence.and_then(|sequence| parse_hotkey_sequence(sequence).ok()).unwrap_or_default();
                let mut down = held.to_vec();
                for part in parts {
                    typed.key(part, &down);
                    down.push(part);
                }
            }
            CommandKind::Text => {
                for ch in cmd.text.as_deref().unwrap_or_default().chars() {
                    typed.key(Key::Unicode(ch), held);
                }
            }
            _ => {}
        }
        typed
    }

    /// What `held` keys type as they repeat.
    fn repeating(held: &[Key], keys_follow_layout: bool) -> Self {
        let mut typed = Self { unknown_layout: !keys_follow_layout, ..Self::default() };
        for &key in held {
            typed.key(key, held);
        }
        typed
    }

    /// Follows xterm: Alt sends Escape first, Control sends the control character, and keys without
    /// a character send an escape sequence.
    fn key(&mut self, key: Key, held: &[Key]) {
        if is_modifier_key(key) {
            return;
        }
        if held.iter().any(|&down| matches!(down, Key::Alt | Key::Option)) {
            self.bytes.push(0x1b);
        }
        if held.iter().any(|&down| matches!(down, Key::Control | Key::LControl | Key::RControl)) {
            match key {
                Key::Unicode(_) if self.unknown_layout => self.bytes.extend((0x00..=0x1f).chain([0x7f])),
                _ => self.bytes.extend(control_byte(key)),
            }
        }
        let modifiers = held.iter().filter(|&&down| is_modifier_key(down) && down != Key::CapsLock);
        let modified = match key {
            Key::Unicode(_) => {
                modifiers.filter(|&&down| !matches!(down, Key::Shift | Key::LShift | Key::RShift)).count() > 0
            }
            _ => modifiers.count() > 0,
        };
        if modified {
            self.bytes.extend(ESCAPE_SEQUENCES);
        }
        match key {
            Key::Unicode('\r' | '\n') | Key::Return => self.bytes.extend(b"\r\n"),
            Key::Unicode(ch) => self.character(ch, held),
            Key::Space => self.bytes.push(b' '),
            Key::Tab => self.bytes.push(b'\t'),
            Key::Backspace => self.bytes.extend([0x7f, 0x08]),
            Key::Escape => self.bytes.push(0x1b),
            _ => self.bytes.extend(ESCAPE_SEQUENCES),
        }
    }

    /// `ch` in either case, since Shift or Caps Lock may be down. Shift turns a character without
    /// case into whatever the keyboard layout puts there.
    fn character(&mut self, ch: char, held: &[Key]) {
        let mut encoded = [0; 4];
        for variant in ch.to_lowercase().chain(ch.to_uppercase()).chain([ch]) {
            self.bytes.extend_from_slice(variant.encode_utf8(&mut encoded).as_bytes());
        }
        let shifted = held.iter().any(|&down| matches!(down, Key::Shift | Key::LShift | Key::RShift));
        if self.unknown_layout || (shifted && ch.to_lowercase().eq(ch.to_uppercase())) {
            self.printable = true;
        }
    }

    fn includes(&self, byte: u8) -> bool {
        self.bytes.contains(&byte) || (self.printable && !byte.is_ascii_control())
    }

    fn is_empty(&self) -> bool {
        self.bytes.is_empty() && !self.printable
    }
}

fn command_key(cmd: &CommandBody) -> Option<Key> {
    cmd.key.as_deref().or(cmd.character.as_deref()).and_then(|name| parse_key(name).ok())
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
            let set = loop {
                if libc::tcsetattr(fd, libc::TCSANOW, &attrs) == 0 {
                    break Ok(());
                }
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    break Err(error);
                }
            };
            libc::pthread_sigmask(libc::SIG_SETMASK, previous.as_ptr(), ptr::null_mut());
            set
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
        pub(crate) unreadable: bool,
        pub(crate) fail: bool,
        pub(crate) failing_restores: usize,
    }

    impl FakeTty {
        pub(crate) fn new(changes: &Arc<Mutex<Vec<(bool, usize)>>>) -> Self {
            Self {
                signals: vec![0x03, 0x1c, 0x1a],
                changes: Arc::clone(changes),
                marker: Box::new(|| 0),
                unreadable: false,
                fail: false,
                failing_restores: 0,
            }
        }
    }

    impl Tty for FakeTty {
        fn signal_chars(&mut self) -> io::Result<Vec<u8>> {
            if self.unreadable {
                return Err(io::Error::other("hung up"));
            }
            Ok(self.signals.clone())
        }

        fn set_signals(&mut self, enabled: bool) -> io::Result<()> {
            if self.fail {
                return Err(io::Error::other("not a terminal"));
            }
            if enabled && self.failing_restores > 0 {
                self.failing_restores -= 1;
                return Err(io::Error::other("interrupted"));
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

    /// For a limit that must not pass while a test runs, however late the scheduler runs it.
    const MINUTE: Duration = Duration::from_secs(60);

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

    /// A terminal that records when it changed, in microseconds since the returned instant.
    fn timed(changes: &Arc<Mutex<Vec<(bool, usize)>>>) -> (FakeTty, Instant) {
        let started = Instant::now();
        let clock = Box::new(move || started.elapsed().as_micros() as usize);
        (FakeTty { marker: clock, ..FakeTty::new(changes) }, started)
    }

    /// Waits for a `timed` terminal's signal keys to go off and come back on, `due` or later.
    fn assert_restored(changes: &Arc<Mutex<Vec<(bool, usize)>>>, due: Duration, early: &str) {
        let changes = wait_for(changes, 2);
        let restored = matches!(changes[..], [(false, _), (true, at)] if at >= due.as_micros() as usize);
        assert!(restored, "{early}: {changes:?}, due at {due:?}");
    }

    /// Makes the last time the signal keys went off and on `by` longer ago.
    fn pass_time(tty: &TtySignals, by: Duration) {
        let mut state = tty.state();
        state.off_since = state.off_since.map(|since| since - by);
        state.on_since = state.on_since.map(|since| since - by);
    }

    fn typed(line: &str, held: &[Key]) -> Typed {
        Typed::by(&parse_dsl_line(line).unwrap(), held, true)
    }

    fn signalled(line: &str, held: &[Key], signals: &[u8]) -> Vec<u8> {
        let typed = typed(line, held);
        signals.iter().copied().filter(|&byte| typed.includes(byte)).collect()
    }

    fn default_signals(line: &str, held: &[Key]) -> Vec<u8> {
        signalled(line, held, &[0x03, 0x1c, 0x1a])
    }

    fn ctrl_c() -> Typed {
        Typed { bytes: vec![0x03], printable: false, ..Typed::default() }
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
    fn only_chords_with_control_down_type_the_default_signal_keys() {
        assert_eq!(default_signals("hotkey ctrl+c", &[]), [0x03]);
        assert_eq!(default_signals("hotkey ctrl+shift+z", &[]), [0x1a]);
        assert_eq!(default_signals("hotkey ctrl+c+a", &[]), [0x03], "C goes down with Control before A");
        assert!(default_signals("hotkey shift+c", &[]).is_empty());
        assert!(default_signals("hotkey alt+c", &[]).is_empty());
        assert!(default_signals("press c", &[]).is_empty());
        assert_eq!(default_signals("press c", &[Key::Control]), [0x03]);
        assert_eq!(default_signals("hold ctrl", &[Key::Unicode('c')]), [0x03]);
        assert!(default_signals("hold ctrl", &[]).is_empty());
        assert!(default_signals("type c", &[]).is_empty());
        assert_eq!(default_signals("type zc", &[Key::LControl]), [0x03, 0x1a]);
        assert!(default_signals("click 10,10", &[Key::Control]).is_empty());
        assert!(typed("move 10,10", &[Key::Control, Key::Unicode('c')]).is_empty());
        if cfg!(not(target_os = "macos")) {
            assert_eq!(default_signals("hotkey cmd+c", &[]), [0x03]);
        }
        let mut raw = CommandBody::empty(CommandKind::Text);
        raw.text = Some("a\u{3}b".into());
        assert!(Typed::by(&raw, &[], true).includes(0x03));
    }

    #[test]
    fn remapped_signal_keys_are_matched_against_everything_a_command_can_type() {
        let remapped = [b'x', 0x1b, b'\r', 0x08];
        assert_eq!(signalled("type fox", &[], &remapped), [b'x']);
        assert_eq!(signalled("type FOX", &[], &remapped), [b'x']);
        assert!(signalled("type abc", &[], &remapped).is_empty());
        assert_eq!(signalled("press X", &[], &remapped), [b'x']);
        assert!(signalled("press a", &[], &remapped).is_empty());
        assert_eq!(signalled("press escape", &[], &remapped), [0x1b]);
        assert_eq!(signalled("hotkey alt+f", &[], &remapped), [0x1b]);
        assert_eq!(signalled("press enter", &[], &remapped), [b'\r']);
        assert_eq!(signalled("press up", &[], &remapped), [0x1b]);
        assert_eq!(signalled("press backspace", &[], &remapped), [0x08]);
        assert_eq!(signalled("hotkey ctrl+h", &[], &remapped), [0x1b, 0x08]);
        assert!(signalled("hotkey shift+a", &[], &remapped).is_empty());
        assert_eq!(signalled("hotkey shift+1", &[], &remapped), [b'x'], "the layout decides what Shift+1 types");
        assert!(signalled("hold shift", &[], &remapped).is_empty());
        assert!(signalled("scroll 0,120", &[], &remapped).is_empty());
        assert_eq!(signalled("press ü", &[], &[0xc3, 0xbc]), [0xc3, 0xbc]);
        assert_eq!(signalled("hotkey shift+tab", &[], b"Z"), [b'Z'], "xterm sends ESC [ Z for Shift+Tab");
        assert!(signalled("press tab", &[], b"Z").is_empty());
        assert!(signalled("hotkey shift+a", &[], b"u").is_empty());
        assert_eq!(signalled("hotkey ctrl+shift+a", &[], b"u"), [b'u'], "modified keys may arrive as CSI u");
    }

    #[test]
    fn keys_sent_by_their_us_qwerty_place_could_type_any_character() {
        let by_place = |line: &str| Typed::by(&parse_dsl_line(line).unwrap(), &[], false);
        assert!(!typed("hotkey ctrl+y", &[]).includes(0x1a));
        assert!(by_place("hotkey ctrl+y").includes(0x1a), "QWERTZ puts Z where QWERTY has Y");
        assert!(by_place("hotkey ctrl+j").includes(0x03), "Dvorak puts C where QWERTY has J");
        assert!(by_place("press a").includes(b'x'));
        assert!(!by_place("press a").includes(0x03));
        assert!(!by_place("hotkey ctrl+tab").includes(0x03));
        assert!(Typed::repeating(&[Key::Control, Key::Unicode('y')], false).includes(0x1a));
    }

    #[test]
    fn held_keys_type_only_what_a_held_non_modifier_repeats() {
        assert!(Typed::repeating(&[Key::Control, Key::Shift], true).is_empty());
        assert!(Typed::repeating(&[Key::Control, Key::Unicode('c')], true).includes(0x03));
        assert!(!Typed::repeating(&[Key::Unicode('c')], true).includes(0x03));
    }

    #[test]
    fn a_signal_chord_turns_the_signal_keys_off_until_it_settles() {
        let changes = Arc::default();
        let (tty, started) = timed(&changes);
        let tty = signals(tty);
        let suspension = tty.suspend_for(&ctrl_c()).unwrap().expect("Ctrl+C is the terminal's interrupt key");
        assert!(matches!(changes.lock().unwrap()[..], [(false, _)]));
        let settled = started.elapsed() + TEST_SETTLE;
        drop(suspension);
        assert_restored(&changes, settled, "the signal keys stay off while the chord settles");
    }

    #[test]
    fn a_chord_sent_while_the_last_one_settles_starts_the_settle_over() {
        let mut settle = TEST_SETTLE * 2;
        loop {
            let changes = Arc::default();
            let (tty, started) = timed(&changes);
            let tty = TtySignals::new(Box::new(tty), settle);
            let first = tty.suspend_for(&ctrl_c()).unwrap().unwrap();
            let first_ended = Instant::now();
            drop(first);
            thread::sleep(settle / 4);
            let later = tty.suspend_for(&ctrl_c()).unwrap().unwrap();
            let settled = started.elapsed() + settle;
            drop(later);
            if first_ended.elapsed() < settle {
                assert_restored(&changes, settled, "the first chord's settle ended the later one's");
                return;
            }
            settle *= 2;
        }
    }

    #[test]
    fn other_input_leaves_the_terminal_alone() {
        let changes = Arc::default();
        let tty = signals(FakeTty::new(&changes));
        assert!(
            tty.suspend_for(&Typed { bytes: vec![0x01, 0x16], printable: true, ..Typed::default() }).unwrap().is_none()
        );
        assert!(tty.suspend_for(&Typed::default()).unwrap().is_none());
        let background = signals(FakeTty { signals: Vec::new(), ..FakeTty::new(&changes) });
        assert!(background.suspend_for(&ctrl_c()).unwrap().is_none());
        thread::sleep(TEST_SETTLE * 2);
        assert!(changes.lock().unwrap().is_empty());
    }

    #[test]
    fn a_signal_chord_fails_when_the_signal_keys_cannot_be_turned_off() {
        let changes = Arc::default();
        let failing = signals(FakeTty { fail: true, ..FakeTty::new(&changes) });
        assert!(failing.suspend_for(&ctrl_c()).is_err());
        assert!(
            failing.suspend_for(&Typed { bytes: vec![0x01], printable: true, ..Typed::default() }).unwrap().is_none()
        );
        let unreadable = signals(FakeTty { unreadable: true, ..FakeTty::new(&changes) });
        assert!(unreadable.suspend_for(&ctrl_c()).is_err(), "Ctrl+C is a signal key unless the terminal says not");
        assert!(
            unreadable
                .suspend_for(&Typed { bytes: vec![0x01], printable: true, ..Typed::default() })
                .unwrap()
                .is_none()
        );
        let keys = SignalKeys::new(Some(failing));
        assert!(keys.before(&parse_dsl_line("hotkey ctrl+c").unwrap(), &[], true).is_err());
        assert!(keys.before(&parse_dsl_line("hotkey ctrl+a").unwrap(), &[], true).unwrap().is_none());
    }

    #[test]
    fn text_that_could_type_a_signal_key_is_refused_without_touching_the_terminal() {
        let changes = Arc::default();
        let keys = SignalKeys::new(Some(signals(FakeTty::new(&changes))));
        let mut raw = CommandBody::empty(CommandKind::Text);
        raw.text = Some("a\u{3}b".into());
        assert!(keys.before(&raw, &[], true).is_err_and(|err| err.to_string().contains("press or hotkey")));
        assert!(keys.before(&parse_dsl_line("type cat").unwrap(), &[Key::Control], true).is_err());
        assert!(keys.before(&parse_dsl_line("type ab").unwrap(), &[Key::Control], true).unwrap().is_none());
        assert!(keys.before(&parse_dsl_line("type cat").unwrap(), &[], true).unwrap().is_none());
        thread::sleep(TEST_SETTLE * 2);
        assert!(changes.lock().unwrap().is_empty());
    }

    #[test]
    fn overlapping_chords_turn_the_signal_keys_on_once_after_the_last_settles() {
        let changes = Arc::default();
        let tty = signals(FakeTty::new(&changes));
        let first = tty.suspend_for(&ctrl_c()).unwrap().unwrap();
        let second =
            tty.suspend_for(&Typed { bytes: vec![0x1a], printable: false, ..Typed::default() }).unwrap().unwrap();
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
    fn a_held_signal_chord_keeps_the_signal_keys_off_for_the_longest_stretch_only() {
        let changes = Arc::default();
        let tty =
            TtySignals::with_limits(Box::new(FakeTty::new(&changes)), TEST_SETTLE, Duration::from_millis(100), MINUTE);
        let keys = SignalKeys::new(Some(Arc::clone(&tty)));
        let held = [Key::Control, Key::Unicode('c')];
        let during = keys.before(&parse_dsl_line("hold c").unwrap(), &[Key::Control], true).unwrap();
        keys.after(&held, true, during);
        assert_eq!(wait_for(&changes, 2), [(false, 0), (true, 0)]);
        let ctrl_c = parse_dsl_line("hotkey ctrl+c").unwrap();
        assert!(keys.before(&ctrl_c, &[], true).is_err_and(|err| err.to_string().contains("can stop opendyv")));
        keys.after(&held, true, None);
        keys.released();
        pass_time(&tty, MINUTE);
        let during = keys.before(&ctrl_c, &[], true).unwrap();
        assert!(during.is_some());
        keys.after(&held, true, during);
        assert_eq!(wait_for(&changes, 4), [(false, 0), (true, 0), (false, 0), (true, 0)]);
    }

    #[test]
    fn steady_signal_chords_are_refused_once_the_signal_keys_were_off_for_the_longest_stretch() {
        let changes = Arc::default();
        let longest_off = Duration::from_millis(100);
        let tty = TtySignals::with_limits(Box::new(FakeTty::new(&changes)), MINUTE, longest_off, MINUTE);
        let started = Instant::now();
        drop(tty.suspend_for(&ctrl_c()).unwrap().unwrap());
        let first_ended = Instant::now();
        let refused = loop {
            thread::sleep(Duration::from_millis(10));
            let asked = Instant::now();
            match tty.suspend_for(&ctrl_c()) {
                Ok(suspension) => drop(suspension),
                Err(_) => break started.elapsed(),
            }
            assert!(asked < first_ended + longest_off, "steady chords are accepted past the longest stretch");
        };
        assert!(refused >= longest_off);
        assert_eq!(*changes.lock().unwrap(), [(false, 0)], "the signal keys stay off between steady chords");
        tty.resume_if_idle();
        assert_eq!(*changes.lock().unwrap(), [(false, 0), (true, 0)]);
        assert!(tty.suspend_for(&ctrl_c()).is_err(), "the signal keys stay on for a while");
        assert!(tty.suspend_for(&Typed { bytes: vec![0x01], printable: true, ..Typed::default() }).unwrap().is_none());
    }

    #[test]
    fn time_on_shorter_than_the_rest_counts_toward_the_stretch() {
        let changes = Arc::default();
        let tty = TtySignals::with_limits(Box::new(FakeTty::new(&changes)), TEST_SETTLE, MINUTE, MINUTE);
        drop(tty.suspend_for(&ctrl_c()).unwrap().unwrap());
        assert_eq!(wait_for(&changes, 2), [(false, 0), (true, 0)]);
        pass_time(&tty, MINUTE / 2);
        let second = tty.suspend_for(&ctrl_c()).unwrap().expect("the stretch has time left");
        assert!(second.holds());
        pass_time(&tty, MINUTE / 2);
        assert!(tty.suspend_for(&ctrl_c()).is_err(), "the limit counts from the first chord, not the second");
        tty.end_stretch(second.1).unwrap();
        assert_eq!(*changes.lock().unwrap(), [(false, 0), (true, 0), (false, 0), (true, 0)]);
        assert!(!second.holds());
        assert!(tty.suspend_for(&ctrl_c()).is_err());
        drop(second);
        thread::sleep(TEST_SETTLE * 2);
        assert_eq!(changes.lock().unwrap().len(), 4);
    }

    #[test]
    fn signal_keys_that_fail_to_come_back_on_are_retried_at_the_limit() {
        let changes = Arc::default();
        let (tty, started) = timed(&changes);
        let failing = FakeTty { failing_restores: 4, ..tty };
        let longest_off = Duration::from_millis(500);
        let tty = TtySignals::with_limits(Box::new(failing), TEST_SETTLE, longest_off, MINUTE);
        let limit = started.elapsed() + longest_off;
        drop(tty.suspend_for(&ctrl_c()).unwrap().unwrap());
        assert_restored(&changes, limit, "the settled restore failed");
        assert!(tty.suspend_for(&ctrl_c()).is_err());
    }

    #[test]
    fn shutting_down_turns_the_signal_keys_on_without_waiting() {
        let changes = Arc::default();
        let keys = SignalKeys::new(Some(TtySignals::new(Box::new(FakeTty::new(&changes)), Duration::from_secs(60))));
        let during = keys.before(&parse_dsl_line("hold ctrl").unwrap(), &[], true).unwrap();
        assert!(during.is_none());
        keys.after(&[Key::Control], true, during);
        let during = keys.before(&parse_dsl_line("hold c").unwrap(), &[Key::Control], true).unwrap();
        assert!(during.is_some());
        keys.after(&[Key::Control, Key::Unicode('c')], true, during);
        assert_eq!(*changes.lock().unwrap(), [(false, 0)]);
        keys.shut_down();
        assert_eq!(*changes.lock().unwrap(), [(false, 0), (true, 0)]);
    }
}
