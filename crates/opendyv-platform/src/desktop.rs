//! Detection and coordination for OS desktop switches (such as Windows UAC Secure Desktop or
//! lock screen) so live sessions pause capture, reject remote input, and resume cleanly when the
//! original session desktop returns.

use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError, Weak};
use std::thread::ThreadId;
use std::time::Instant;

/// Whether this session's desktop is currently the active input desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DesktopAccess {
    /// The session's desktop is active and receiving user input.
    Active,
    /// The OS switched the active input desktop away from this session's desktop
    /// (for example, a Windows UAC Secure Desktop prompt or lock screen).
    SwitchedAway,
}

/// Snapshot of session desktop availability and observed transition count.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DesktopState {
    pub access: DesktopAccess,
    /// Monotonic counter incremented on every observed `Active <-> SwitchedAway` transition.
    pub generation: u64,
    /// When the session desktop last returned from a pause, if it has paused at least once.
    pub resumed_at: Option<Instant>,
}

impl Default for DesktopState {
    fn default() -> Self {
        Self { access: DesktopAccess::Active, generation: 0, resumed_at: None }
    }
}

/// Callback invoked whenever a [`SessionDesktop`] observes a transition between
/// [`DesktopAccess::Active`] and [`DesktopAccess::SwitchedAway`].
pub type DesktopHook = dyn Fn(DesktopAccess) + Send + Sync;

struct Polled {
    probe: Box<dyn Fn() -> DesktopAccess + Send + Sync>,
    state: DesktopState,
}

#[derive(Default)]
struct NotifyState {
    pending: VecDeque<(u64, DesktopAccess)>,
    delivered_generation: u64,
    active_thread: Option<ThreadId>,
    draining_generation: Option<u64>,
}

struct DesktopInner {
    polled: Mutex<Polled>,
    notify: Mutex<NotifyState>,
    notify_cv: Condvar,
    paused: AtomicBool,
    generation: AtomicU64,
    polls_os: bool,
    hooks: Mutex<Vec<Weak<DesktopHook>>>,
    #[cfg(test)]
    before_guard_drop: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

/// Shared session desktop monitor used by capture, input, privacy, and runner loops to detect
/// when Windows switches away from the session desktop (e.g. UAC Secure Desktop) and when the
/// original desktop returns.
#[derive(Clone)]
pub struct SessionDesktop {
    inner: Arc<DesktopInner>,
}

impl Default for SessionDesktop {
    fn default() -> Self {
        Self::for_current_session()
    }
}

impl fmt::Debug for SessionDesktop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionDesktop")
            .field("paused", &self.cached_paused())
            .field("generation", &self.generation())
            .finish()
    }
}

impl SessionDesktop {
    /// Creates a desktop monitor bound to the current process's session desktop.
    ///
    /// On Windows, queries whether the session desktop on a visible window station is still the
    /// active input desktop. On non-Windows platforms, always reports [`DesktopAccess::Active`].
    #[must_use]
    pub fn for_current_session() -> Self {
        #[cfg(target_os = "windows")]
        {
            let expected_name = win32::current_thread_desktop_name();
            Self::from_probe(move || win32::probe_session_desktop(expected_name.as_deref()), true)
        }
        #[cfg(not(target_os = "windows"))]
        {
            Self::from_probe(|| DesktopAccess::Active, false)
        }
    }

    /// Creates a desktop monitor driven by a custom probe for cross-platform regression tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn with_probe(probe: impl Fn() -> DesktopAccess + Send + Sync + 'static) -> Self {
        Self::from_probe(probe, true)
    }

    /// Creates an always-active desktop monitor that needs no background polling, matching the
    /// non-Windows production path on every OS for tests.
    #[cfg(any(test, feature = "test-support"))]
    #[must_use]
    pub fn never_paused() -> Self {
        Self::from_probe(|| DesktopAccess::Active, false)
    }

    fn from_probe(probe: impl Fn() -> DesktopAccess + Send + Sync + 'static, polls_os: bool) -> Self {
        Self {
            inner: Arc::new(DesktopInner {
                polled: Mutex::new(Polled { probe: Box::new(probe), state: DesktopState::default() }),
                notify: Mutex::new(NotifyState::default()),
                notify_cv: Condvar::new(),
                paused: AtomicBool::new(false),
                generation: AtomicU64::new(0),
                polls_os,
                hooks: Mutex::new(Vec::new()),
                #[cfg(test)]
                before_guard_drop: Mutex::new(None),
            }),
        }
    }

    /// Whether this monitor actively probes live desktop transitions (Windows sessions and
    /// probe-backed tests) and therefore benefits from background polling when video capture is
    /// disabled or idle.
    pub fn needs_polling(&self) -> bool {
        self.inner.polls_os
    }

    /// Probes the live desktop state, updates the shared transition state if it changed, and
    /// notifies registered hooks outside all internal locks in strict generation order.
    ///
    /// Non-reentrant callers wait until hooks for the returned generation have finished, so a
    /// `poll()` observing `Active` after a pause never outruns the resume hooks that arm privacy
    /// and input settle barriers.
    pub fn poll(&self) -> DesktopState {
        let state = {
            let mut polled = self.inner.polled.lock().unwrap_or_else(PoisonError::into_inner);
            let access = (polled.probe)();
            if polled.state.access != access {
                polled.state.access = access;
                polled.state.generation = polled.state.generation.saturating_add(1);
                if access == DesktopAccess::Active {
                    polled.state.resumed_at = Some(Instant::now());
                }
                self.inner.paused.store(access == DesktopAccess::SwitchedAway, Ordering::Release);
                self.inner.generation.store(polled.state.generation, Ordering::Release);
                // Lock ordering: always `polled` -> `notify`, never the reverse. Enqueuing while
                // still holding `polled` guarantees `pending` is strictly monotonic in generation.
                let mut notify = self.inner.notify.lock().unwrap_or_else(PoisonError::into_inner);
                notify.pending.push_back((polled.state.generation, access));
            }
            polled.state
        };
        if state.generation > 0 {
            self.drain_or_wait(state.generation);
        }
        state
    }

    fn drain_or_wait(&self, target_generation: u64) {
        let me = std::thread::current().id();
        let should_drain = {
            let mut notify = self.inner.notify.lock().unwrap_or_else(PoisonError::into_inner);
            if notify.active_thread == Some(me) {
                // Re-entrant `poll()` from inside a hook: any new transition was enqueued above
                // and will be delivered by this thread's outer drain loop right after the hook.
                false
            } else {
                loop {
                    if notify.active_thread.is_none() && !notify.pending.is_empty() {
                        notify.active_thread = Some(me);
                        break true;
                    }
                    if notify.delivered_generation >= target_generation {
                        break false;
                    }
                    notify = self.inner.notify_cv.wait(notify).unwrap_or_else(PoisonError::into_inner);
                }
            }
        };
        if !should_drain {
            return;
        }

        struct DrainGuard<'a> {
            inner: &'a DesktopInner,
            owner: ThreadId,
            armed: bool,
        }
        impl Drop for DrainGuard<'_> {
            fn drop(&mut self) {
                if !self.armed {
                    return;
                }
                let mut notify = self.inner.notify.lock().unwrap_or_else(PoisonError::into_inner);
                if notify.active_thread != Some(self.owner) {
                    return;
                }
                if let Some(generation) = notify.draining_generation.take() {
                    notify.delivered_generation = notify.delivered_generation.max(generation);
                }
                notify.active_thread = None;
                self.inner.notify_cv.notify_all();
            }
        }
        let mut guard = DrainGuard { inner: &self.inner, owner: me, armed: true };

        loop {
            let next = {
                let mut notify = self.inner.notify.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(done) = notify.draining_generation.take() {
                    notify.delivered_generation = notify.delivered_generation.max(done);
                    self.inner.notify_cv.notify_all();
                }
                match notify.pending.pop_front() {
                    Some((generation, access)) => {
                        notify.draining_generation = Some(generation);
                        access
                    }
                    None => {
                        debug_assert_eq!(notify.active_thread, Some(me));
                        notify.active_thread = None;
                        guard.armed = false;
                        self.inner.notify_cv.notify_all();
                        break;
                    }
                }
            };
            let hooks = {
                let mut guard = self.inner.hooks.lock().unwrap_or_else(PoisonError::into_inner);
                guard.retain(|entry| entry.strong_count() > 0);
                guard.clone()
            };
            for hook in hooks.iter().filter_map(Weak::upgrade) {
                hook(next);
            }
        }
        #[cfg(test)]
        if let Some(cb) = self.inner.before_guard_drop.lock().unwrap_or_else(PoisonError::into_inner).clone() {
            cb();
        }
        drop(guard);
    }

    /// Returns whether the last polled state was [`DesktopAccess::SwitchedAway`], without invoking
    /// the OS probe.
    pub fn cached_paused(&self) -> bool {
        self.inner.paused.load(Ordering::Acquire)
    }

    /// Returns the monotonic transition count without invoking the OS probe.
    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    /// Polls the live desktop state and returns `true` when switched away from the session desktop.
    pub fn is_paused(&self) -> bool {
        self.poll().access == DesktopAccess::SwitchedAway
    }

    /// Returns when the session desktop last resumed from a pause, if ever.
    pub fn resumed_at(&self) -> Option<Instant> {
        self.inner.polled.lock().unwrap_or_else(PoisonError::into_inner).state.resumed_at
    }

    /// Registers a weak transition hook invoked whenever [`Self::poll`] observes a switch away
    /// from or back to the session desktop.
    pub fn on_transition(&self, hook: &Arc<DesktopHook>) {
        let mut hooks = self.inner.hooks.lock().unwrap_or_else(PoisonError::into_inner);
        hooks.retain(|entry| entry.strong_count() > 0);
        hooks.push(Arc::downgrade(hook));
    }
}

/// Returns whether the calling thread's desktop is currently the active Windows input desktop.
/// On non-Windows platforms this always returns `true`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) fn is_current_desktop_active() -> bool {
    #[cfg(target_os = "windows")]
    {
        win32::probe_session_desktop(None) == DesktopAccess::Active
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}

/// Returns whether this process runs on a visible Windows window station.
#[cfg(target_os = "windows")]
pub(crate) fn on_visible_desktop() -> bool {
    win32::on_visible_window_station()
}

#[cfg(any(target_os = "windows", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DesktopProbeObservation<'a> {
    /// `GetUserObjectInformationW(..., UOI_IO, ...)` succeeded on the calling thread's desktop.
    IoFlag { is_input: bool, expected_name: Option<&'a [u16]>, thread_name: Option<&'a [u16]> },
    /// `UOI_IO` failed; `OpenInputDesktop` returned `ERROR_ACCESS_DENIED`.
    OpenInputDenied,
    /// `UOI_IO` failed; `OpenInputDesktop` succeeded and returned a desktop handle.
    OpenInputOpened { expected_name: Option<&'a [u16]>, input_name: Option<&'a [u16]> },
    /// `UOI_IO` failed and `OpenInputDesktop` failed with a non-access-denied OS error.
    OpenInputOtherError,
}

#[cfg(any(target_os = "windows", test))]
fn names_equal_utf16(a: &[u16], b: &[u16]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(&x, &y)| {
            let fold = |u: u16| if (u16::from(b'A')..=u16::from(b'Z')).contains(&u) { u + 32 } else { u };
            fold(x) == fold(y)
        })
}

#[cfg(any(target_os = "windows", test))]
fn classify_desktop_observation(obs: DesktopProbeObservation<'_>) -> DesktopAccess {
    match obs {
        DesktopProbeObservation::IoFlag { is_input: false, .. } | DesktopProbeObservation::OpenInputDenied => {
            DesktopAccess::SwitchedAway
        }
        DesktopProbeObservation::IoFlag { is_input: true, expected_name, thread_name } => {
            match (expected_name, thread_name) {
                (Some(expected), Some(actual)) if !names_equal_utf16(expected, actual) => DesktopAccess::SwitchedAway,
                _ => DesktopAccess::Active,
            }
        }
        DesktopProbeObservation::OpenInputOpened { expected_name, input_name } => match (expected_name, input_name) {
            (Some(expected), Some(actual)) if !names_equal_utf16(expected, actual) => DesktopAccess::SwitchedAway,
            (Some(_), None) => DesktopAccess::SwitchedAway,
            _ => DesktopAccess::Active,
        },
        DesktopProbeObservation::OpenInputOtherError => DesktopAccess::Active,
    }
}

#[cfg(target_os = "windows")]
mod win32 {
    use std::ffi::c_void;
    use std::mem::size_of;

    use windows::Win32::Foundation::{ERROR_ACCESS_DENIED, ERROR_INSUFFICIENT_BUFFER, HANDLE};
    use windows::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_CONTROL_FLAGS, DESKTOP_READOBJECTS, GetProcessWindowStation, GetThreadDesktop,
        GetUserObjectInformationW, HDESK, OpenInputDesktop, UOI_FLAGS, UOI_IO, UOI_NAME, USEROBJECTFLAGS,
    };
    use windows::Win32::System::Threading::GetCurrentThreadId;
    use windows::core::BOOL;

    use super::{DesktopAccess, DesktopProbeObservation, classify_desktop_observation};

    const WSF_VISIBLE: u32 = 1;
    const MAX_DESKTOP_NAME_UTF16: usize = 4096;

    struct OwnedDesktop(HDESK);

    impl Drop for OwnedDesktop {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` was opened by `OpenInputDesktop` and is exclusively owned here.
                let _ = unsafe { CloseDesktop(self.0) };
            }
        }
    }

    pub(super) fn on_visible_window_station() -> bool {
        let mut flags = USEROBJECTFLAGS::default();
        // SAFETY: `GetProcessWindowStation` returns a process-owned handle that must not be closed,
        // and `flags` is writable for `size_of::<USEROBJECTFLAGS>()` bytes.
        let known = unsafe {
            GetProcessWindowStation().is_ok_and(|station| {
                GetUserObjectInformationW(
                    HANDLE(station.0),
                    UOI_FLAGS,
                    Some((&raw mut flags).cast::<c_void>()),
                    size_of::<USEROBJECTFLAGS>() as u32,
                    None,
                )
                .is_ok()
            })
        };
        known && flags.dwFlags & WSF_VISIBLE != 0
    }

    fn desktop_name(hdesk: HDESK) -> Option<Vec<u16>> {
        if hdesk.is_invalid() {
            return None;
        }
        let mut buf = vec![0u16; 128];
        let mut needed = 0u32;
        loop {
            let byte_len = u32::try_from(buf.len().checked_mul(size_of::<u16>())?).ok()?;
            // SAFETY: `hdesk` is a valid desktop handle and `buf` is writable for `byte_len` bytes.
            let res = unsafe {
                GetUserObjectInformationW(
                    HANDLE(hdesk.0),
                    UOI_NAME,
                    Some(buf.as_mut_ptr().cast::<c_void>()),
                    byte_len,
                    Some(&raw mut needed),
                )
            };
            match res {
                Ok(()) => {
                    let units = (needed as usize / size_of::<u16>()).min(buf.len());
                    buf.truncate(units);
                    while buf.last() == Some(&0) {
                        buf.pop();
                    }
                    return (!buf.is_empty()).then_some(buf);
                }
                Err(err) if err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() => {
                    let needed_units = (needed as usize).div_ceil(size_of::<u16>());
                    if needed_units == 0 || needed_units > MAX_DESKTOP_NAME_UTF16 || needed_units <= buf.len() {
                        return None;
                    }
                    buf.resize(needed_units, 0);
                }
                Err(_) => return None,
            }
        }
    }

    pub(super) fn current_thread_desktop_name() -> Option<Vec<u16>> {
        // SAFETY: `GetCurrentThreadId` and `GetThreadDesktop` take value arguments; the returned
        // desktop handle is owned by the system and must not be closed.
        let hdesk = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok()?;
        desktop_name(hdesk)
    }

    pub(super) fn probe_session_desktop(expected_name: Option<&[u16]>) -> DesktopAccess {
        // Do not misclassify a non-interactive window station (such as Session 0 or SSH) as a
        // transient UAC desktop switch; let capture and input surface their real errors there.
        if !on_visible_window_station() {
            return DesktopAccess::Active;
        }
        // SAFETY: `GetCurrentThreadId` and `GetThreadDesktop` return the calling thread's
        // system-owned desktop handle without transferring ownership.
        let thread_desktop = unsafe { GetThreadDesktop(GetCurrentThreadId()) }.ok();
        if let Some(hdesk) = thread_desktop {
            let mut is_input = BOOL(0);
            // SAFETY: `hdesk` is the live thread desktop handle and `is_input` is writable for
            // `size_of::<BOOL>()` bytes.
            let io_res = unsafe {
                GetUserObjectInformationW(
                    HANDLE(hdesk.0),
                    UOI_IO,
                    Some((&raw mut is_input).cast::<c_void>()),
                    size_of::<BOOL>() as u32,
                    None,
                )
            };
            if io_res.is_ok() {
                let thread_name =
                    if is_input.as_bool() && expected_name.is_some() { desktop_name(hdesk) } else { None };
                return classify_desktop_observation(DesktopProbeObservation::IoFlag {
                    is_input: is_input.as_bool(),
                    expected_name,
                    thread_name: thread_name.as_deref(),
                });
            }
        }

        let fallback_expected = expected_name.map(ToOwned::to_owned).or_else(|| thread_desktop.and_then(desktop_name));
        // SAFETY: `OpenInputDesktop` returns an owned handle closed by `OwnedDesktop::drop`.
        let obs = match unsafe { OpenInputDesktop(DESKTOP_CONTROL_FLAGS(0), false, DESKTOP_READOBJECTS) } {
            Ok(input_desktop) => {
                let guard = OwnedDesktop(input_desktop);
                let input_name = desktop_name(guard.0);
                return classify_desktop_observation(DesktopProbeObservation::OpenInputOpened {
                    expected_name: fallback_expected.as_deref(),
                    input_name: input_name.as_deref(),
                });
            }
            Err(err) if err.code() == ERROR_ACCESS_DENIED.to_hresult() => DesktopProbeObservation::OpenInputDenied,
            Err(_) => DesktopProbeObservation::OpenInputOtherError,
        };
        classify_desktop_observation(obs)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::*;

    fn utf16(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn desktop_observation_classifier_handles_io_flag_and_open_input_fallback() {
        let default = utf16("Default");
        let default_lower = utf16("default");
        let winlogon = utf16("Winlogon");

        assert_eq!(
            classify_desktop_observation(DesktopProbeObservation::IoFlag {
                is_input: true,
                expected_name: Some(&default),
                thread_name: Some(&default_lower),
            }),
            DesktopAccess::Active
        );
        assert_eq!(
            classify_desktop_observation(DesktopProbeObservation::IoFlag {
                is_input: false,
                expected_name: Some(&default),
                thread_name: Some(&default),
            }),
            DesktopAccess::SwitchedAway
        );
        assert_eq!(
            classify_desktop_observation(DesktopProbeObservation::IoFlag {
                is_input: true,
                expected_name: Some(&default),
                thread_name: Some(&winlogon),
            }),
            DesktopAccess::SwitchedAway
        );
        assert_eq!(classify_desktop_observation(DesktopProbeObservation::OpenInputDenied), DesktopAccess::SwitchedAway);
        assert_eq!(
            classify_desktop_observation(DesktopProbeObservation::OpenInputOpened {
                expected_name: Some(&default),
                input_name: Some(&default),
            }),
            DesktopAccess::Active
        );
        assert_eq!(
            classify_desktop_observation(DesktopProbeObservation::OpenInputOpened {
                expected_name: Some(&default),
                input_name: Some(&winlogon),
            }),
            DesktopAccess::SwitchedAway
        );
        assert_eq!(
            classify_desktop_observation(DesktopProbeObservation::OpenInputOpened {
                expected_name: Some(&default),
                input_name: None,
            }),
            DesktopAccess::SwitchedAway
        );
        assert_eq!(classify_desktop_observation(DesktopProbeObservation::OpenInputOtherError), DesktopAccess::Active);
    }

    #[test]
    fn session_desktop_tracks_transitions_generations_and_hooks() {
        let switched = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&switched);
        let desktop = SessionDesktop::with_probe(move || {
            if flag.load(Ordering::Acquire) { DesktopAccess::SwitchedAway } else { DesktopAccess::Active }
        });
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let reentrant_reads = Arc::new(AtomicUsize::new(0));
        let reentrant_count = Arc::clone(&reentrant_reads);
        let desktop_in_hook = desktop.clone();
        let hook: Arc<DesktopHook> = Arc::new(move |access| {
            sink.lock().unwrap().push(access);
            // Hooks run outside internal locks, so reading cached state and generation cannot deadlock.
            let _ = (desktop_in_hook.cached_paused(), desktop_in_hook.generation());
            reentrant_count.fetch_add(1, Ordering::AcqRel);
        });
        desktop.on_transition(&hook);

        let s0 = desktop.poll();
        assert_eq!((s0.access, s0.generation, s0.resumed_at), (DesktopAccess::Active, 0, None));
        assert!(seen.lock().unwrap().is_empty());

        switched.store(true, Ordering::Release);
        let s1 = desktop.poll();
        assert_eq!((s1.access, s1.generation, s1.resumed_at), (DesktopAccess::SwitchedAway, 1, None));
        assert!(desktop.cached_paused());
        assert_eq!(desktop.poll().generation, 1, "repeated polls in the same state do not re-trigger transitions");

        switched.store(false, Ordering::Release);
        let s2 = desktop.poll();
        assert_eq!(s2.access, DesktopAccess::Active);
        assert_eq!(s2.generation, 2);
        assert!(s2.resumed_at.is_some());
        assert!(!desktop.cached_paused());
        assert_eq!(*seen.lock().unwrap(), [DesktopAccess::SwitchedAway, DesktopAccess::Active]);
        assert_eq!(reentrant_reads.load(Ordering::Acquire), 2);

        drop(hook);
        switched.store(true, Ordering::Release);
        assert_eq!(desktop.poll().generation, 3);
        assert_eq!(seen.lock().unwrap().len(), 2, "dropped weak hooks are pruned");
    }

    #[test]
    fn concurrent_polls_deliver_hooks_in_generation_order_and_wait_for_resume_barrier() {
        use std::sync::mpsc;
        use std::time::Duration;

        let switched = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&switched);
        let desktop = SessionDesktop::with_probe(move || {
            if flag.load(Ordering::Acquire) { DesktopAccess::SwitchedAway } else { DesktopAccess::Active }
        });

        let order = Arc::new(Mutex::new(Vec::new()));
        let resume_armed = Arc::new(AtomicBool::new(false));
        let (entered_pause_tx, entered_pause_rx) = mpsc::channel();
        let (release_pause_tx, release_pause_rx) = mpsc::channel();
        let release_pause_rx = Arc::new(Mutex::new(release_pause_rx));

        let order_hook = Arc::clone(&order);
        let armed_hook = Arc::clone(&resume_armed);
        let desktop_in_hook = desktop.clone();
        let hook: Arc<DesktopHook> = Arc::new(move |access| match access {
            DesktopAccess::SwitchedAway => {
                // Re-entrant poll inside a hook must not deadlock.
                let _ = desktop_in_hook.poll();
                let _ = entered_pause_tx.send(());
                let _ = release_pause_rx.lock().unwrap().recv_timeout(Duration::from_secs(2));
                armed_hook.store(false, Ordering::Release);
                order_hook.lock().unwrap().push(DesktopAccess::SwitchedAway);
            }
            DesktopAccess::Active => {
                armed_hook.store(true, Ordering::Release);
                order_hook.lock().unwrap().push(DesktopAccess::Active);
            }
        });
        desktop.on_transition(&hook);

        // Thread 1 transitions Active -> SwitchedAway (gen 1) and stalls inside its pause hook.
        switched.store(true, Ordering::Release);
        let d1 = desktop.clone();
        let t1 = std::thread::spawn(move || d1.poll());
        entered_pause_rx.recv_timeout(Duration::from_secs(2)).expect("t1 did not enter pause hook");

        // While Thread 1 is stalled inside the pause hook, Thread 2 transitions SwitchedAway -> Active (gen 2).
        switched.store(false, Ordering::Release);
        let (t2_done_tx, t2_done_rx) = mpsc::channel();
        let d2 = desktop.clone();
        let armed_t2 = Arc::clone(&resume_armed);
        let t2 = std::thread::spawn(move || {
            let state = d2.poll();
            let armed_when_returned = armed_t2.load(Ordering::Acquire);
            let _ = t2_done_tx.send((state, armed_when_returned));
        });

        // Thread 2 must wait until Thread 1 finishes pause + resume hooks rather than racing ahead.
        assert!(
            t2_done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "poll() returning Active must wait for resume hooks to complete"
        );

        let _ = release_pause_tx.send(());
        let s1 = t1.join().unwrap();
        let (s2, armed_when_returned) = t2_done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        t2.join().unwrap();

        assert_eq!((s1.access, s1.generation), (DesktopAccess::SwitchedAway, 1));
        assert_eq!((s2.access, s2.generation), (DesktopAccess::Active, 2));
        assert!(armed_when_returned, "resume barrier must be armed before Active poll returns");
        assert!(resume_armed.load(Ordering::Acquire), "late pause hook must never overwrite resume barrier");
        assert_eq!(*order.lock().unwrap(), [DesktopAccess::SwitchedAway, DesktopAccess::Active]);
    }

    #[test]
    fn drain_guard_drop_after_normal_release_never_steals_next_owners_generation() {
        use std::sync::mpsc;
        use std::time::Duration;

        let switched = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&switched);
        let desktop = SessionDesktop::with_probe(move || {
            if flag.load(Ordering::Acquire) { DesktopAccess::SwitchedAway } else { DesktopAccess::Active }
        });

        let resume_armed = Arc::new(AtomicBool::new(false));
        let (a_at_guard_drop_tx, a_at_guard_drop_rx) = mpsc::channel();
        let (let_a_drop_tx, let_a_drop_rx) = mpsc::channel();
        let let_a_drop_rx = Arc::new(Mutex::new(let_a_drop_rx));
        let a_once = Arc::new(AtomicBool::new(false));
        *desktop.inner.before_guard_drop.lock().unwrap() = Some(Arc::new(move || {
            if !a_once.swap(true, Ordering::AcqRel) {
                let _ = a_at_guard_drop_tx.send(());
                let _ = let_a_drop_rx.lock().unwrap().recv_timeout(Duration::from_secs(2));
            }
        }));

        let (b_entered_active_tx, b_entered_active_rx) = mpsc::channel();
        let (release_b_tx, release_b_rx) = mpsc::channel();
        let release_b_rx = Arc::new(Mutex::new(release_b_rx));
        let armed_hook = Arc::clone(&resume_armed);
        let hook: Arc<DesktopHook> = Arc::new(move |access| {
            if access == DesktopAccess::Active {
                let _ = b_entered_active_tx.send(());
                let _ = release_b_rx.lock().unwrap().recv_timeout(Duration::from_secs(2));
                armed_hook.store(true, Ordering::Release);
            }
        });
        desktop.on_transition(&hook);

        // 1. Thread A drains SwitchedAway (gen 1), releases active_thread under notify, and
        //    pauses right before its DrainGuard drops.
        switched.store(true, Ordering::Release);
        let da = desktop.clone();
        let ta = std::thread::spawn(move || da.poll());
        a_at_guard_drop_rx.recv_timeout(Duration::from_secs(2)).expect("thread A did not reach guard drop seam");

        // 2. While Thread A is paused before DrainGuard::drop, Thread B claims ownership for
        //    Active (gen 2), pops gen 2, and stalls inside the Active hook before arming the barrier.
        switched.store(false, Ordering::Release);
        let db = desktop.clone();
        let tb = std::thread::spawn(move || db.poll());
        b_entered_active_rx.recv_timeout(Duration::from_secs(2)).expect("thread B did not claim Active hook");

        // 3. Now let Thread A's DrainGuard drop while Thread B owns active_thread & gen 2.
        let _ = let_a_drop_tx.send(());
        let sa = ta.join().unwrap();
        assert_eq!((sa.access, sa.generation), (DesktopAccess::SwitchedAway, 1));

        // 4. Thread C calls poll() while Thread B is still stalled inside Active hook. If A's
        //    Drop stole B's draining_generation, C would return Active with resume_armed == false.
        let (c_done_tx, c_done_rx) = mpsc::channel();
        let dc = desktop.clone();
        let armed_c = Arc::clone(&resume_armed);
        let tc = std::thread::spawn(move || {
            let state = dc.poll();
            let _ = c_done_tx.send((state, armed_c.load(Ordering::Acquire)));
        });
        assert!(
            c_done_rx.recv_timeout(Duration::from_millis(60)).is_err(),
            "thread C must wait for thread B's Active hook instead of seeing stolen delivery"
        );

        // 5. Release Thread B's Active hook -> barrier arms, then both B and C complete cleanly.
        let _ = release_b_tx.send(());
        let sb = tb.join().unwrap();
        let (sc, armed_when_c_returned) = c_done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        tc.join().unwrap();
        assert_eq!((sb.access, sb.generation), (DesktopAccess::Active, 2));
        assert_eq!((sc.access, sc.generation), (DesktopAccess::Active, 2));
        assert!(armed_when_c_returned, "resume barrier must be armed before thread C returns Active");
    }

    #[test]
    fn drain_guard_recovers_ownership_and_advances_generation_if_a_hook_panics() {
        let switched = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&switched);
        let desktop = SessionDesktop::with_probe(move || {
            if flag.load(Ordering::Acquire) { DesktopAccess::SwitchedAway } else { DesktopAccess::Active }
        });

        let resumed_seen = Arc::new(AtomicBool::new(false));
        let resumed_hook = Arc::clone(&resumed_seen);
        let hook: Arc<DesktopHook> = Arc::new(move |access| match access {
            DesktopAccess::SwitchedAway => panic!("synthetic hook panic"),
            DesktopAccess::Active => resumed_hook.store(true, Ordering::Release),
        });
        desktop.on_transition(&hook);

        switched.store(true, Ordering::Release);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| desktop.poll()));
        assert!(panicked.is_err());

        // Subsequent transition on another thread must not hang and must deliver Active cleanly.
        switched.store(false, Ordering::Release);
        let d2 = desktop.clone();
        let state = std::thread::spawn(move || d2.poll()).join().unwrap();
        assert_eq!((state.access, state.generation), (DesktopAccess::Active, 2));
        assert!(resumed_seen.load(Ordering::Acquire));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn live_windows_session_desktop_probe_reports_active_without_panicking() {
        let desktop = SessionDesktop::for_current_session();
        let state = desktop.poll();
        assert_eq!(state.access, DesktopAccess::Active);
        assert!(is_current_desktop_active());
    }
}
