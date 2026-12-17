use std::time::{Duration, Instant};

use arc_swap::ArcSwapOption;

use super::{PrivacyPolicyHandle, SourceFault};

#[derive(Default)]
pub(super) struct LockMonitor {
    sample: ArcSwapOption<Sample>,
    #[cfg(target_os = "linux")]
    started: std::sync::OnceLock<()>,
}

#[derive(Clone, Copy)]
struct Sample {
    at: Instant,
    locked: Result<bool, SourceFault>,
}

impl LockMonitor {
    fn read(&self, limit: Duration) -> Result<bool, SourceFault> {
        let sample = self.sample.load();
        let sample = sample.as_ref().ok_or(SourceFault::Missing)?;
        let locked = sample.locked?;
        if sample.at.elapsed() > limit {
            return Err(SourceFault::Stale);
        }
        Ok(locked)
    }
}

impl PrivacyPolicyHandle {
    pub(super) fn lock_state(&self, limit: Duration) -> Result<bool, SourceFault> {
        self.inner.lock.read(limit)
    }

    pub fn admits_microphone(&self, captured_at: Instant) -> bool {
        let state = self.load();
        let shields = &state.policy().shields;
        state.mic_resumed_at.is_none_or(|resume| captured_at > resume)
            && !state.curtain_mutes_mic()
            && (!shields.mute_mic_on_curtain
                || !shields.blank_on_screen_lock
                || self.lock_state(super::sources::MIN_STALE_AFTER) == Ok(false))
    }

    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn publish_lock(&self, at: Instant, locked: Result<bool, SourceFault>) {
        use super::{PolicyEdit, PolicyOrigin};

        let _writer = self.inner.writer.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let monitor = &self.inner.lock;
        let missed = monitor.read(super::sources::MIN_STALE_AFTER) == Err(SourceFault::Stale);
        if locked != Ok(false) || missed {
            let state = self.load();
            if state.policy().shields.blank_on_screen_lock
                && !state.curtain_active()
                && self.update_locked(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).is_err()
            {
                monitor.sample.store(Some(std::sync::Arc::new(Sample { at, locked: Err(SourceFault::Failed) })));
                self.health().raise_protect_epoch();
                return;
            }
        }
        monitor.sample.store(Some(std::sync::Arc::new(Sample { at, locked })));
    }

    #[cfg(target_os = "linux")]
    pub(super) fn start_lock_monitor(&self, wait: bool) {
        let monitor = &self.inner.lock;
        if monitor.sample.load().is_none() && monitor.started.set(()).is_ok() {
            linux::spawn(Some(std::sync::Arc::downgrade(&self.inner)), wait);
        }
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn start_lock_monitor(&self, _wait: bool) {}
}

pub fn lock_monitor_available() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::spawn(None, true)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::sync::{Weak, mpsc};
    use std::thread;

    use dbus::arg::{PropMap, prop_cast};
    use dbus::blocking::{Connection, stdintf::org_freedesktop_dbus::Properties};
    use dbus::{Error, Message, Path};

    use super::super::HandleInner;
    use super::*;

    const LOGIN: &str = "org.freedesktop.login1";
    const SESSION: &str = "org.freedesktop.login1.Session";
    const SAVER: &str = "org.freedesktop.ScreenSaver";
    const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
    const CALL: Duration = Duration::from_millis(100);
    const REFRESH: Duration = Duration::from_millis(100);
    const RETRY: Duration = Duration::from_millis(500);
    const STARTUP: Duration = Duration::from_secs(2);

    type Update = (usize, Sample);
    type Connect = fn() -> Result<Source, Error>;
    const CONNECT: [Connect; 2] = [Source::login, Source::saver];

    pub(super) fn spawn(target: Option<Weak<HandleInner>>, wait: bool) -> bool {
        let (tx, rx) = mpsc::channel();
        let worker = move || supervise(target, tx);
        thread::Builder::new().name("screen-lock".into()).spawn(worker).is_ok()
            && wait
            && rx.recv_timeout(STARTUP).unwrap_or(false)
    }

    #[derive(Default)]
    struct Readings([Option<Sample>; 2]);

    impl Readings {
        fn record(&mut self, index: usize, mut sample: Sample) {
            if sample.locked == Err(SourceFault::Missing)
                && self.0[index].is_some_and(|last| last.locked != Err(SourceFault::Missing))
            {
                sample.locked = Err(SourceFault::Failed);
            }
            self.0[index] = Some(sample);
        }

        fn combined(&self) -> Sample {
            let mut at = Instant::now();
            let mut locked = Err(SourceFault::Missing);
            for sample in self.0.iter().flatten() {
                match sample.locked {
                    Err(SourceFault::Missing) => continue,
                    Err(_) => return *sample,
                    Ok(value) => {
                        at = at.min(sample.at);
                        locked = Ok(value || locked == Ok(true));
                    }
                }
            }
            if at.elapsed() > super::super::sources::MIN_STALE_AFTER {
                locked = Err(SourceFault::Stale);
            }
            Sample { at, locked }
        }
    }

    fn supervise(target: Option<Weak<HandleInner>>, ready: mpsc::Sender<bool>) {
        let (tx, rx) = mpsc::sync_channel(4);
        let start = |index: usize| {
            let tx = tx.clone();
            thread::Builder::new().name("lock-source".into()).spawn(move || watch(index, tx))
        };
        let mut workers = [start(0), start(1)];
        let mut readings = Readings::default();
        let mut ready = Some(ready);
        let started = Instant::now();
        loop {
            if let Ok((index, sample)) = rx.recv_timeout(Duration::from_millis(25)) {
                readings.record(index, sample);
            }
            for (index, worker) in workers.iter_mut().enumerate() {
                if worker.as_ref().map_or(true, thread::JoinHandle::is_finished) {
                    readings.record(index, Sample { at: Instant::now(), locked: Err(SourceFault::Failed) });
                    *worker = start(index);
                }
            }
            let sample = readings.combined();
            let initialized = readings.0.iter().all(Option::is_some);
            if let Some(target) = &target {
                let Some(inner) = target.upgrade() else { return };
                let handle = PrivacyPolicyHandle { inner };
                if initialized {
                    handle.publish_lock(sample.at, sample.locked);
                } else if sample.locked == Ok(true) || started.elapsed() >= STARTUP {
                    handle.publish_lock(sample.at, Err(SourceFault::Missing));
                }
            } else if started.elapsed() >= STARTUP {
                return;
            }
            if initialized && let Some(tx) = ready.take() {
                let _ = tx.send(sample.locked.is_ok());
                if target.is_none() {
                    return;
                }
            }
        }
    }

    fn watch(index: usize, tx: mpsc::SyncSender<Update>) {
        let send = |at, locked| tx.send((index, Sample { at, locked })).is_ok();
        loop {
            match CONNECT[index]() {
                Ok(mut source) => {
                    if !send(Instant::now(), Ok(source.initial)) {
                        return;
                    }
                    while let Ok(sample) = source.next() {
                        if !send(sample.at, sample.locked) {
                            return;
                        }
                    }
                    if !send(Instant::now(), Err(SourceFault::Failed)) {
                        return;
                    }
                }
                Err(_) if !send(Instant::now(), Err(SourceFault::Missing)) => return,
                Err(_) => {}
            }
            thread::sleep(RETRY);
        }
    }

    struct Source {
        bus: Connection,
        path: Path<'static>,
        name: &'static str,
        pending_lock: bool,
        initial: bool,
    }

    impl Source {
        fn subscribe(&self, interface: &str, member: &str) -> Result<(), Error> {
            let proxy = self.bus.with_proxy("org.freedesktop.DBus", "/org/freedesktop/DBus", CALL);
            let rule = format!(
                "type='signal',sender='{}',path='{}',interface='{interface}',member='{member}'",
                self.name, self.path
            );
            proxy.method_call("org.freedesktop.DBus", "AddMatch", (rule,))
        }

        fn login() -> Result<Self, Error> {
            let bus = Connection::new_system()?;
            let manager = bus.with_proxy(LOGIN, "/org/freedesktop/login1", CALL);
            let (path,): (Path<'static>,) =
                manager.method_call("org.freedesktop.login1.Manager", "GetSession", ("auto",))?;
            let mut source = Self { bus, path, name: LOGIN, pending_lock: false, initial: false };
            source.subscribe(SESSION, "Lock")?;
            source.subscribe(SESSION, "Unlock")?;
            source.subscribe(PROPERTIES, "PropertiesChanged")?;
            source.initial = source.read()?;
            Ok(source)
        }

        fn saver() -> Result<Self, Error> {
            let bus = Connection::new_session()?;
            let mut source = Self {
                bus,
                path: "/org/freedesktop/ScreenSaver".into(),
                name: SAVER,
                pending_lock: false,
                initial: false,
            };
            source.subscribe(SAVER, "ActiveChanged")?;
            source.initial = match source.read() {
                Ok(active) => active,
                Err(_) => {
                    source.path = "/ScreenSaver".into();
                    source.subscribe(SAVER, "ActiveChanged")?;
                    source.read()?
                }
            };
            Ok(source)
        }

        fn next(&mut self) -> Result<Sample, Error> {
            let start = Instant::now();
            while let Some(remaining) = REFRESH.checked_sub(start.elapsed()) {
                let Some(message) = self.bus.channel().blocking_pop_message(remaining)? else { break };
                if event(&mut self.pending_lock, &message)? {
                    return Ok(Sample { at: Instant::now(), locked: Ok(true) });
                }
            }
            Ok(Sample { at: Instant::now(), locked: Ok(self.read()?) })
        }

        fn read(&mut self) -> Result<bool, Error> {
            let proxy = self.bus.with_proxy(self.name, &self.path, CALL);
            if self.name == SAVER {
                let (active,): (bool,) = proxy.method_call(SAVER, "GetActive", ())?;
                return Ok(active);
            }
            let hint: bool = proxy.get(SESSION, "LockedHint")?;
            if hint {
                self.pending_lock = false;
            }
            Ok(hint || self.pending_lock)
        }
    }

    fn event(pending_lock: &mut bool, message: &Message) -> Result<bool, Error> {
        let interface = message.interface();
        let member = message.member();
        match (interface.as_deref(), member.as_deref()) {
            (Some(SAVER), Some("ActiveChanged")) => Ok(message.read1()?),
            (Some(SESSION), Some("Lock")) => {
                *pending_lock = true;
                Ok(true)
            }
            (Some(SESSION), Some("Unlock")) => {
                *pending_lock = false;
                Ok(false)
            }
            (Some(PROPERTIES), Some("PropertiesChanged")) => {
                let (name, changes, invalid): (String, PropMap, Vec<String>) = message.read3()?;
                if name != SESSION {
                    return Ok(false);
                }
                if let Some(hint) = prop_cast::<bool>(&changes, "LockedHint") {
                    *pending_lock = false;
                    return Ok(*hint);
                }
                Ok(invalid.iter().any(|key| key == "LockedHint"))
            }
            _ => Ok(false),
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use dbus::arg::Variant;

        #[test]
        fn a_late_source_joins_and_cannot_silently_drop_out() {
            let mut readings = Readings::default();
            let sample = |locked| Sample { at: Instant::now(), locked };
            readings.record(0, sample(Ok(false)));
            readings.record(1, sample(Err(SourceFault::Missing)));
            assert_eq!(readings.combined().locked, Ok(false));
            readings.record(1, sample(Ok(true)));
            assert_eq!(readings.combined().locked, Ok(true));
            readings.record(1, sample(Err(SourceFault::Missing)));
            assert_eq!(readings.combined().locked, Err(SourceFault::Failed));
            readings.record(1, sample(Ok(false)));
            assert_eq!(readings.combined().locked, Ok(false));
            readings.record(0, Sample { at: Instant::now() - Duration::from_secs(1), locked: Ok(false) });
            assert_eq!(readings.combined().locked, Err(SourceFault::Stale));
        }

        #[test]
        fn lock_signals_survive_a_delayed_hint_and_fast_unlock() {
            let signal = |interface, member| Message::new_signal("/test", interface, member).unwrap();
            let mut pending = false;
            assert!(event(&mut pending, &signal(SESSION, "Lock")).unwrap());
            assert!(pending);
            assert!(!event(&mut pending, &signal(SESSION, "Unlock")).unwrap());
            assert!(!pending);
            for active in [true, false] {
                let saver = signal(SAVER, "ActiveChanged").append1(active);
                assert_eq!(event(&mut pending, &saver).unwrap(), active);
                let mut changes = PropMap::new();
                changes.insert("LockedHint".into(), Variant(Box::new(active)));
                let hint = signal(PROPERTIES, "PropertiesChanged").append3(SESSION, changes, Vec::<String>::new());
                assert_eq!(event(&mut pending, &hint).unwrap(), active);
            }
            assert!(event(&mut pending, &signal(SAVER, "ActiveChanged")).is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::{MaskSource, MissingSource, PolicyEdit, PolicyOrigin, PrivacyMaskProvider, Shield};

    #[test]
    fn stale_monitor_mutes_audio_without_video_or_input() {
        let handle = PrivacyPolicyHandle::default();
        for shield in [Shield::BlankOnScreenLock, Shield::MuteMicOnCurtain] {
            handle.update(PolicyEdit::SetShield(shield, true), PolicyOrigin::Session).unwrap();
        }
        handle.publish_lock(Instant::now(), Ok(false));
        assert!(handle.admits_microphone(Instant::now()));
        handle.publish_lock(Instant::now() - Duration::from_secs(1), Ok(false));
        assert!(!handle.admits_microphone(Instant::now()));
        handle.publish_lock(Instant::now(), Ok(false));
        assert!(handle.load().curtain_active());
        let protected = Instant::now();
        assert!(!handle.admits_microphone(protected));
        handle.update(PolicyEdit::SetCurtain(false), PolicyOrigin::Session).unwrap();
        assert!(!handle.admits_microphone(protected));
        assert!(handle.admits_microphone(Instant::now()));
    }

    #[test]
    fn unavailable_monitor_refuses_startup_only_when_required() {
        let handle = PrivacyPolicyHandle::default();
        let provider = PrivacyMaskProvider::new(handle.clone());
        handle.publish_lock(Instant::now(), Err(SourceFault::Missing));
        provider.check_shields().unwrap();
        assert!(!handle.load().curtain_active());
        handle.update(PolicyEdit::SetShield(Shield::BlankOnScreenLock, true), PolicyOrigin::Session).unwrap();
        assert_eq!(
            provider.check_shields(),
            Err(MissingSource::Shield { shield: Shield::BlankOnScreenLock, needs: MaskSource::LockState })
        );
        handle.publish_lock(Instant::now(), Ok(true));
        provider.check_shields().unwrap();
        assert!(handle.load().curtain_active());
        let epoch = handle.health().protect_epoch();
        handle.publish_lock(Instant::now(), Ok(true));
        handle.publish_lock(Instant::now(), Ok(false));
        assert_eq!(handle.health().protect_epoch(), epoch);
        assert!(handle.load().curtain_active());
    }
}
