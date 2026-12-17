use std::sync::Arc;
use std::time::Duration;

use opendyv_platform::{OverlayNotice, OverlayState};
use tokio::sync::oneshot;

use super::check::{self, Update};

const POLL: Duration = Duration::from_secs(2);
const DETAIL: &str = "Ask your agent to update opendyv or to dismiss this notice.";

/// Keeps the update notice on a session's desktop overlay in step with the saved answer and the
/// dismissal, until dropped. Another process's dismissal shows within `POLL`; this one's at once.
pub struct UpdateNotice {
    _stop: oneshot::Sender<()>,
}

impl UpdateNotice {
    pub fn follow(overlay: Arc<OverlayState>) -> Self {
        check::refresh_in_background();
        let (stop, stopped) = oneshot::channel();
        tokio::spawn(follow(overlay, stopped, check::available));
        Self { _stop: stop }
    }
}

fn notice(update: &Update) -> OverlayNotice {
    OverlayNotice { title: format!("opendyv {} is available", update.latest), detail: DETAIL.into() }
}

async fn follow(overlay: Arc<OverlayState>, mut stop: oneshot::Receiver<()>, current: impl Fn() -> Option<Update>) {
    loop {
        let changed = check::changed();
        tokio::pin!(changed);
        changed.as_mut().enable();
        overlay.set_notice(current().filter(|update| !update.dismissed).as_ref().map(notice));
        tokio::select! {
            _ = &mut stop => break,
            () = changed => {}
            () = tokio::time::sleep(POLL) => {}
        }
    }
    overlay.set_notice(None);
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use semver::Version;

    use super::*;

    fn update(dismissed: bool) -> Update {
        Update { installed: Version::new(0, 1, 0), latest: Version::new(0, 2, 0), install: None, dismissed }
    }

    #[tokio::test(start_paused = true)]
    async fn the_notice_follows_the_saved_answer_and_leaves_with_the_session() {
        let overlay = Arc::new(OverlayState::new());
        let answer = Arc::new(Mutex::new(None));
        let (stop, stopped) = oneshot::channel();
        let current = {
            let answer = Arc::clone(&answer);
            move || answer.lock().unwrap().clone()
        };
        let task = tokio::spawn(follow(Arc::clone(&overlay), stopped, current));
        tokio::task::yield_now().await;
        assert_eq!(overlay.notice(), None);

        *answer.lock().unwrap() = Some(update(false));
        tokio::time::sleep(POLL).await;
        tokio::task::yield_now().await;
        let shown = overlay.notice().expect("the notice shows once an update is saved");
        assert_eq!(shown.title, "opendyv 0.2.0 is available");
        assert_eq!(shown.detail, DETAIL);

        *answer.lock().unwrap() = Some(update(true));
        check::notify_changed();
        tokio::task::yield_now().await;
        assert_eq!(overlay.notice(), None, "a dismissal in this process clears the notice at once");

        *answer.lock().unwrap() = Some(update(false));
        tokio::time::sleep(POLL).await;
        tokio::task::yield_now().await;
        assert!(overlay.notice().is_some());
        drop(stop);
        task.await.unwrap();
        assert_eq!(overlay.notice(), None, "the notice leaves with the session");
    }
}
