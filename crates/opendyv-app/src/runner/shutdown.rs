use std::fmt;
use std::future::Future;
use std::sync::{Arc, OnceLock};

use anyhow::Result;
use tracing::info;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownReason {
    LocalInterrupt(InterruptSource),
    ExplicitQuit,
    RemoteClose,
    Failure,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub enum InterruptSource {
    Terminal,
    Process,
    Unknown,
}

impl fmt::Display for ShutdownReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::LocalInterrupt(_) => "local_interrupt",
            Self::ExplicitQuit => "explicit_quit",
            Self::RemoteClose => "remote_close",
            Self::Failure => "failure",
            Self::Unknown => "unknown",
        })
    }
}

impl fmt::Display for InterruptSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Terminal => "terminal",
            Self::Process => "process",
            Self::Unknown => "unknown",
        })
    }
}

#[derive(Clone, Default)]
pub(super) struct SessionEnd(Arc<OnceLock<ShutdownReason>>);

impl SessionEnd {
    pub(super) fn record(&self, reason: ShutdownReason) {
        let _ = self.0.set(reason);
    }

    pub(super) fn recorded(&self) -> Option<ShutdownReason> {
        self.0.get().copied()
    }

    pub(super) fn watch(&self, stop: impl Future<Output = ShutdownReason>) -> impl Future<Output = ()> {
        let end = self.clone();
        async move { end.record(stop.await) }
    }

    pub(super) fn finish<T>(&self, result: &Result<T>) -> ShutdownReason {
        let fallback = if result.is_ok() { ShutdownReason::Unknown } else { ShutdownReason::Failure };
        let reason = self.recorded().unwrap_or(fallback);
        match reason {
            ShutdownReason::LocalInterrupt(source) => info!(reason = %reason, source = %source, "Session ended"),
            _ => info!(reason = %reason, "Session ended"),
        }
        reason
    }
}

pub(super) struct Interrupts(());

impl Interrupts {
    pub(super) fn watch() -> Self {
        #[cfg(target_os = "linux")]
        origin::install();
        Self(())
    }

    #[cfg(target_os = "linux")]
    pub(super) fn source(&self) -> InterruptSource {
        origin::take()
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn source(&self) -> InterruptSource {
        InterruptSource::Unknown
    }
}

#[cfg(target_os = "linux")]
mod origin {
    use std::sync::Once;
    use std::sync::atomic::{AtomicI32, Ordering};

    use tracing::warn;

    use super::InterruptSource;

    const NONE: i32 = i32::MIN;

    static CODE: AtomicI32 = AtomicI32::new(NONE);
    static INSTALL: Once = Once::new();

    pub(super) fn install() {
        INSTALL.call_once(|| {
            // SAFETY: the action only stores an integer in a static atomic, which is async-signal-safe.
            let installed = unsafe {
                signal_hook_registry::register_sigaction(libc::SIGINT, |info| {
                    CODE.store(info.si_code, Ordering::SeqCst);
                })
            };
            if let Err(err) = installed {
                warn!("Cannot attribute local interrupts: {err}");
            }
        });
    }

    pub(super) fn take() -> InterruptSource {
        source(CODE.swap(NONE, Ordering::SeqCst))
    }

    pub(super) fn source(code: i32) -> InterruptSource {
        match code {
            libc::SI_KERNEL => InterruptSource::Terminal,
            libc::SI_USER | libc::SI_QUEUE | libc::SI_TKILL => InterruptSource::Process,
            _ => InterruptSource::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use anyhow::anyhow;

    use super::*;

    #[test]
    fn the_first_recorded_reason_wins_and_names_only_the_category() {
        let end = SessionEnd::default();
        end.record(ShutdownReason::LocalInterrupt(InterruptSource::Terminal));
        end.record(ShutdownReason::RemoteClose);
        assert_eq!(
            end.finish(&Err::<(), _>(anyhow!("teardown"))),
            ShutdownReason::LocalInterrupt(InterruptSource::Terminal)
        );
        assert_eq!(end.recorded().unwrap().to_string(), "local_interrupt");
        assert_eq!(InterruptSource::Terminal.to_string(), "terminal");
    }

    #[test]
    fn an_unattributed_end_is_unknown_or_a_failure() {
        assert_eq!(SessionEnd::default().finish(&Ok(())), ShutdownReason::Unknown);
        assert_eq!(SessionEnd::default().finish(&Err::<(), _>(anyhow!("connect"))), ShutdownReason::Failure);
    }

    #[tokio::test]
    async fn a_watched_stop_records_its_reason_when_it_fires() {
        let end = SessionEnd::default();
        let stop = end.watch(async { ShutdownReason::ExplicitQuit });
        assert_eq!(end.recorded(), None);
        stop.await;
        assert_eq!(end.recorded(), Some(ShutdownReason::ExplicitQuit));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn only_the_kernel_code_attributes_an_interrupt_to_the_terminal() {
        assert_eq!(origin::source(libc::SI_KERNEL), InterruptSource::Terminal);
        for code in [libc::SI_USER, libc::SI_QUEUE, libc::SI_TKILL] {
            assert_eq!(origin::source(code), InterruptSource::Process);
        }
        for code in [i32::MIN, libc::SI_TIMER, libc::SI_ASYNCIO] {
            assert_eq!(origin::source(code), InterruptSource::Unknown);
        }
    }
}
