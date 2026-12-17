use std::time::{Duration, Instant};

use arc_swap::ArcSwapOption;

use super::{PrivacyPolicyHandle, SourceFault};

#[derive(Default)]
pub(super) struct LockMonitor {
    sample: ArcSwapOption<Sample>,
    #[cfg(target_os = "linux")]
    started: std::sync::OnceLock<()>,
}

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
    const WAIT: Duration = Duration::from_millis(5);
    const STARTUP: Duration = Duration::from_secs(2);

    pub(super) fn spawn(target: Option<Weak<HandleInner>>, wait: bool) -> bool {
        let (tx, rx) = mpsc::channel();
        let worker = move || {
            let mut sources = Sources::connect();
            let Some(target) = target else {
                let _ = tx.send(sources.is_some());
                return;
            };
            let mut ready = Some(tx);
            while target.strong_count() > 0 {
                let Some(active) = sources.as_mut() else {
                    if let Some(tx) = ready.take() {
                        let _ = tx.send(false);
                    }
                    thread::sleep(Duration::from_secs(1));
                    sources = Sources::connect();
                    continue;
                };
                let at = Instant::now();
                let result = active.refresh().map_err(|_| SourceFault::Failed);
                publish(&target, at, result);
                if let Some(tx) = ready.take() {
                    let _ = tx.send(result.is_ok());
                }
                if result.is_err() || active.wait(at, &target).is_err() {
                    publish(&target, Instant::now(), Err(SourceFault::Failed));
                    thread::sleep(Duration::from_millis(500));
                    active.reconnect();
                }
            }
        };
        thread::Builder::new().name("screen-lock".into()).spawn(worker).is_ok()
            && wait
            && rx.recv_timeout(STARTUP).unwrap_or(false)
    }

    fn publish(target: &Weak<HandleInner>, at: Instant, locked: Result<bool, SourceFault>) {
        if let Some(inner) = target.upgrade() {
            PrivacyPolicyHandle { inner }.publish_lock(at, locked);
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

    struct Sources(Vec<Source>);

    impl Sources {
        fn connect() -> Option<Self> {
            let sources: Vec<_> = [Source::login(), Source::saver()].into_iter().flatten().collect();
            (!sources.is_empty()).then_some(Self(sources))
        }

        fn reconnect(&mut self) {
            for source in &mut self.0 {
                let replacement = if source.name == LOGIN { Source::login() } else { Source::saver() };
                if let Ok(connected) = replacement {
                    *source = connected;
                }
            }
        }

        fn refresh(&mut self) -> Result<bool, Error> {
            let mut locked = false;
            for source in &mut self.0 {
                locked |= std::mem::take(&mut source.initial);
                locked |= source.read()?;
            }
            Ok(locked)
        }

        fn wait(&mut self, since: Instant, target: &Weak<HandleInner>) -> Result<(), Error> {
            while since.elapsed() < REFRESH && target.strong_count() > 0 {
                for source in &mut self.0 {
                    if let Some(message) = source.bus.channel().blocking_pop_message(WAIT)?
                        && event(&mut source.pending_lock, &message)?
                    {
                        publish(target, Instant::now(), Ok(true));
                        return Ok(());
                    }
                }
            }
            Ok(())
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use dbus::arg::Variant;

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
