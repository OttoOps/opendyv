use opendyv_platform::{DesktopCommandExecutor, GhostTarget, GhostUserInput, PlatformError, PrivacyMaskProvider};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Request {
    Watch,
    Drive,
    Pause,
}

pub(crate) enum Input {
    Pointer(i32, i32),
    Button(&'static str, bool),
    Scroll(i32, i32),
    Key(&'static str, bool),
}

pub(crate) enum Mode {
    Watching,
    Driving(mpsc::Sender<Vec<Input>>),
    Paused,
}

pub(crate) struct Controller {
    pub request: watch::Sender<Request>,
    pub mode: watch::Receiver<Mode>,
}

pub(crate) struct GhostControl {
    request: watch::Receiver<Request>,
    mode: watch::Sender<Mode>,
}

pub(crate) fn channel() -> (Controller, GhostControl) {
    let (request, requests) = watch::channel(Request::Watch);
    let (mode, modes) = watch::channel(Mode::Watching);
    (Controller { request, mode: modes }, GhostControl { request: requests, mode })
}

pub(crate) fn full_preview(provider: &PrivacyMaskProvider) -> bool {
    let lens = provider.lens();
    !lens.in_transition()
        && !lens.release_pending()
        && lens.load().is_none()
        && !provider.policy().load().curtain_active()
        && provider.health().fail_closed().is_none()
        && provider.health().frame_mask().is_some_and(|frame| frame.lens_revision.is_none() && !frame.mask.is_full())
}

impl GhostControl {
    pub(super) async fn serve(
        mut self,
        executor: &DesktopCommandExecutor,
        target: GhostTarget,
        dry_run: bool,
        provider: &Arc<PrivacyMaskProvider>,
    ) -> anyhow::Result<()> {
        while self.request.changed().await.is_ok() {
            let request = *self.request.borrow_and_update();
            if request == Request::Watch {
                if executor.is_user_takeover() {
                    executor.end_user_takeover();
                }
                self.mode.send_replace(Mode::Watching);
                continue;
            }
            if !executor.is_user_takeover() {
                executor.begin_user_takeover().await?;
            }
            if request == Request::Drive && !self.request.has_changed()? && full_preview(provider) {
                let target = target.clone();
                let input = super::SessionGhost::run_if_active(move || target.open_user_input(dry_run)).await??;
                self.drive(input, provider).await?;
            }
            if !self.request.has_changed()? {
                self.mode.send_replace(Mode::Paused);
            }
        }
        Ok(())
    }

    async fn drive(&self, mut input: GhostUserInput, provider: &Arc<PrivacyMaskProvider>) -> anyhow::Result<()> {
        let (tx, mut rx) = mpsc::channel(16);
        self.mode.send_replace(Mode::Driving(tx));
        let mut request = self.request.clone();
        loop {
            let events = tokio::select! {
                biased;
                _ = request.changed() => break,
                Some(events) = rx.recv() => events,
            };
            let provider = Arc::clone(provider);
            let pending = request.clone();
            let session = self.mode.subscribe();
            let (client, interrupted) = super::SessionGhost::run_if_active(move || {
                for event in events {
                    if pending.has_changed().unwrap_or(true)
                        || session.has_changed().is_err()
                        || !full_preview(&provider)
                    {
                        return Ok((input, true));
                    }
                    match event {
                        Input::Pointer(x, y) => input.pointer_to(x, y)?,
                        Input::Button(button, pressed) => input.button(button, pressed)?,
                        Input::Scroll(dx, dy) => input.scroll_discrete(dx, dy)?,
                        Input::Key(key, pressed) => input.key(key, pressed)?,
                    }
                }
                Ok::<_, PlatformError>((input, false))
            })
            .await??;
            input = client;
            if interrupted {
                break;
            }
        }
        tokio::task::spawn_blocking(move || input.release_all()).await??;
        Ok(())
    }
}
