use opendyv_platform::{
    DesktopCommandExecutor, DisplayInfo, GhostTarget, GhostUserInput, PlatformError, PrivacyMaskProvider, WindowRect,
};
use std::sync::Arc;
use tokio::sync::{mpsc, watch};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Request {
    Watch,
    Drive,
    Pause,
}

pub(crate) enum PointerAction {
    Move,
    Press(&'static str),
    Scroll(i32, i32),
}

pub(crate) enum Input {
    Pointer(i32, i32, PointerAction),
    Release(&'static str),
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
        fps: u32,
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
                let ghost = target.clone();
                let input = super::SessionGhost::run_if_active(move || ghost.open_user_input(dry_run)).await??;
                self.drive(input, provider, target.display(), fps).await?;
            }
            if !self.request.has_changed()? {
                self.mode.send_replace(Mode::Paused);
            }
        }
        Ok(())
    }

    async fn drive(
        &self,
        mut input: GhostUserInput,
        provider: &Arc<PrivacyMaskProvider>,
        display: &DisplayInfo,
        fps: u32,
    ) -> anyhow::Result<()> {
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
            let display = display.clone();
            let pending = request.clone();
            let session = self.mode.subscribe();
            let (client, interrupted) = super::SessionGhost::run_if_active(move || {
                let active = || {
                    !pending.has_changed().unwrap_or(true) && session.has_changed().is_ok() && full_preview(&provider)
                };
                for event in events {
                    if !active() {
                        return Ok((input, true));
                    }
                    match event {
                        Input::Pointer(x, y, action) => {
                            let pixel = WindowRect::new(x, y, 1, 1);
                            let allowed = || provider.check_target(&display, pixel, false, fps).is_ok() && active();
                            if !allowed() {
                                continue;
                            }
                            input.pointer_to(x, y)?;
                            match action {
                                PointerAction::Move => {}
                                _ if !allowed() => continue,
                                PointerAction::Press(button) => input.button(button, true)?,
                                PointerAction::Scroll(dx, dy) => input.scroll_discrete(dx, dy)?,
                            }
                        }
                        Input::Release(button) => input.button(button, false)?,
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
