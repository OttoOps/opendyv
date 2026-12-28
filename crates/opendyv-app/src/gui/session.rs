mod confirmation;

use std::collections::VecDeque;
use std::sync::{Arc, Weak};
use std::thread;

use anyhow::{Result, bail};
use eframe::egui;
use opendyv_auth::{AuthError, Credentials, sanitize_diagnostic_text};
use opendyv_platform::{GhostPreview, InputBackendKind, OverlayState};
use opendyv_protocol::{ClientEvent, MAX_EVENT_BYTES};
use tokio::sync::{mpsc, oneshot, watch};

use super::takeover::Takeover;
use crate::preferences::{LauncherCurtain, LauncherMasks};
use crate::privacy_args::{LensChoice, LensRequest};
use crate::procedure::{Procedure, SessionTrace};
use crate::runner::{
    RunOptions, ScreenOverlay, SessionEvent, SessionHooks, ShutdownReason, StdinLine, privacy_audit_line,
    run_with_hooks,
};
use confirmation::Confirmations;

const LOG_CAPACITY: usize = 100;

#[derive(Clone, Default)]
pub(super) struct View {
    pub target: Option<(egui::Vec2, InputBackendKind)>,
    pub picture: Option<egui::Vec2>,
    pub connected: bool,
    pub status: String,
    pub safety: String,
    pub privacy: Option<String>,
    pub log: VecDeque<String>,
    pub error: Option<String>,
    pub screen: Option<(ScreenOverlay, String)>,
    stopping: bool,
    finished: bool,
}

impl View {
    fn apply(&mut self, event: SessionEvent) {
        let line = match event {
            SessionEvent::Target { width, height, backend } => {
                self.target = Some((egui::vec2(width as f32, height as f32), backend));
                return;
            }
            SessionEvent::Picture { width, height } => {
                self.picture = Some(egui::vec2(width as f32, height as f32));
                return;
            }
            SessionEvent::Connected => {
                self.connected = true;
                return;
            }
            SessionEvent::Stopping => {
                self.stopping = true;
                return;
            }
            SessionEvent::Status(status) => {
                self.status = status;
                return;
            }
            SessionEvent::Safety { outcome, explanation } => {
                self.safety = format!("{outcome:?} {}", explanation.unwrap_or_default());
                format!("Safety: {}", self.safety)
            }
            SessionEvent::SessionClosed { reason, .. } => format!("Closed {reason:?}"),
            SessionEvent::ScreenOverlay { state, line } => {
                self.screen = Some((state, line.clone()));
                line
            }
            SessionEvent::Privacy { paused: Some(reason), .. } => {
                let line = format!("Privacy paused: {reason}, sending a curtain");
                self.privacy = Some(line.clone());
                line
            }
            SessionEvent::Privacy { paused: None, curtain: true } => {
                self.privacy = Some(crate::runner::CURTAIN_RESUME.into());
                format!("Mask sources recovered. {}", crate::runner::CURTAIN_RESUME)
            }
            SessionEvent::Privacy { paused: None, curtain: false } => {
                if self.privacy.take().is_none() {
                    return;
                }
                "Privacy masks resumed".into()
            }
            SessionEvent::PrivacyAudit { kind, action, label, .. } => {
                format!("Privacy: {}", privacy_audit_line(&kind, &action, label.as_deref(), None))
            }
            SessionEvent::Action { .. }
            | SessionEvent::CommandResult { .. }
            | SessionEvent::TaskFinished { .. }
            | SessionEvent::Ended { .. } => return,
            SessionEvent::Log(line) => line,
            SessionEvent::Error(message) => {
                self.error = Some(message);
                return;
            }
        };
        if self.log.len() == LOG_CAPACITY {
            self.log.pop_front();
        }
        self.log.push_back(line);
    }
}

struct Publisher {
    updates: watch::Sender<View>,
    ctx: egui::Context,
}

impl Publisher {
    fn hooks(
        self,
        overlay: Arc<OverlayState>,
        input: mpsc::Receiver<StdinLine>,
        confirmations: &Confirmations,
    ) -> SessionHooks {
        let confirm = Some(confirmations.handler(self.ctx.clone()));
        let observe = Arc::new(move |event| {
            self.updates.send_modify(|view| view.apply(event));
            self.ctx.request_repaint();
        });
        SessionHooks { overlay, input, observe, confirm, quiet_stdout: false }
    }
}

impl Drop for Publisher {
    fn drop(&mut self) {
        self.updates.send_modify(|view| view.finished = true);
        self.ctx.request_repaint();
    }
}

type Draft = (uuid::Uuid, Procedure);

struct Worker {
    observe: Weak<dyn Fn(SessionEvent) + Send + Sync>,
    confirmations: Confirmations,
    preview: Option<GhostPreview>,
    takeover: Option<Takeover>,
    input: mpsc::Sender<StdinLine>,
    stop: Option<oneshot::Sender<()>>,
    updates: watch::Receiver<View>,
    thread: thread::JoinHandle<Result<Option<Draft>>>,
}

pub(super) struct Session {
    options: RunOptions,
    pub preferences: super::preferences::Panel,
    pub masks: super::mask_editor::MaskEditor,
    pub app_picker: super::app_picker::AppPicker,
    worker: Option<Worker>,
    pub overlay: Arc<OverlayState>,
    pub curtain: Arc<LauncherCurtain>,
    pub view: View,
    pub dry_run: bool,
    pub record: bool,
    pub draft: Option<Draft>,
    pending_portal_lens: bool,
}

impl Session {
    pub fn new(options: RunOptions) -> Self {
        let mut options = RunOptions { launcher: true, ..options };
        let curtain = Arc::<LauncherCurtain>::default();
        options.privacy.launcher_curtain = Some(Arc::clone(&curtain));
        let masks = Arc::new(LauncherMasks::on_desktop());
        options.privacy.launcher_masks = Some(Arc::clone(&masks));
        let ghost = options.ghost.is_some();
        let cli_lens = options.privacy.lens.clone();
        Self {
            preferences: super::preferences::Panel::new(masks, ghost, cli_lens),
            masks: super::mask_editor::MaskEditor::default(),
            app_picker: super::app_picker::AppPicker::default(),
            record: options.record_procedure,
            draft: None,
            dry_run: options.dry_run,
            options,
            worker: None,
            overlay: Arc::default(),
            curtain,
            view: View::default(),
            pending_portal_lens: false,
        }
    }

    /// Raises or lowers the curtain this launcher's sessions share, as `/curtain` does in one.
    pub fn set_curtain(&mut self, up: bool) {
        if up && let Some(takeover) = self.takeover() {
            takeover.pause();
        }
        let events = self.curtain.set(up);
        if let Some(observe) = self.worker.as_ref().and_then(|worker| worker.observe.upgrade()) {
            for event in events {
                observe(event);
            }
        }
    }

    pub fn toggle_curtain(&mut self) {
        self.set_curtain(!self.curtain.is_up());
    }

    pub fn privacy_badge(&mut self, ui: &mut egui::Ui) {
        let interactive = self.view.connected && !self.stopping() && !self.taken_over();
        self.preferences.badge(ui, &self.options.privacy.cli, interactive, self.curtain.is_up());
    }

    pub fn picker_context(&self) -> super::app_picker::PickerContext {
        super::app_picker::PickerContext {
            active: self.active(),
            ghost: self.ghost(),
            has_ghost_preview: self.preview().is_some(),
            no_video: self.options.no_video,
            curtain_up: self.curtain.is_up(),
            cli_lens_locked: self.options.privacy.lens.is_some(),
        }
    }

    pub fn app_picker_toolbar(&mut self, ui: &mut egui::Ui) {
        let picker_ctx = self.picker_context();
        self.app_picker.toolbar(ui, &mut self.preferences, picker_ctx);
    }

    pub fn ghost_preview_overlay(
        &mut self,
        ui: &mut egui::Ui,
        painter: &egui::Painter,
        area: &egui::Response,
        target: super::app_picker::GhostPreviewTarget,
    ) {
        let session = self.preferences.live_session();
        self.app_picker.ghost_preview_overlay(ui, painter, area, target, session.as_deref());
    }

    pub fn show_preferences(&mut self, ctx: &egui::Context) {
        if self.preferences.open {
            let actions = self.preferences.show(ctx, &self.options.privacy.cli);
            if actions.pick_window {
                let picker_ctx = self.picker_context();
                self.app_picker.start_pick(ctx, picker_ctx);
            }
            if actions.open_windows {
                self.app_picker.open_windows(ctx);
            }
        }
    }

    pub fn show_app_picker(&mut self, ctx: &egui::Context) -> Option<String> {
        let picker_ctx = self.picker_context();
        let command = self.app_picker.show(ctx, &mut self.preferences, &self.options.privacy.cli, picker_ctx);
        if command.start_portal_lens {
            if self.active() {
                self.pending_portal_lens = true;
                self.stop_worker();
                ctx.request_repaint();
                return None;
            }
            return self
                .submit_with_lens(
                    ctx,
                    None,
                    Some(LensChoice { request: LensRequest::Portal, children: false }),
                    opendyv_auth::resolve_credentials(),
                )
                .err()
                .map(|err| err.to_string());
        }
        None
    }

    pub fn show_masks(&mut self, ctx: &egui::Context) {
        let launcher = super::mask_editor::Launcher {
            sharing: self.active() && !self.options.no_video && !self.ghost(),
            ghost: self.ghost(),
            dry_run: self.options.dry_run || self.dry_run,
            curtain: self.curtain.is_up(),
            display: self.view.target.map(|(size, _)| size),
        };
        if self.masks.open {
            self.masks.show(ctx, &mut self.preferences, &self.options.privacy.cli, launcher);
        }
        self.masks.keep_border(ctx, &mut self.preferences, &self.options.privacy.cli, launcher);
    }

    #[cfg(target_os = "linux")]
    pub fn options(&self) -> &RunOptions {
        &self.options
    }

    pub fn procedure_privacy(&self) -> anyhow::Result<crate::preferences::PrivacyOptions> {
        self.preferences.procedure_privacy(self.options.privacy.clone())
    }

    pub fn active(&self) -> bool {
        self.worker.is_some()
    }

    pub fn ghost(&self) -> bool {
        self.options.ghost.is_some()
    }

    pub fn preview(&self) -> Option<(&GhostPreview, std::time::Duration)> {
        let preview = self.worker.as_ref()?.preview.as_ref()?;
        let fps = self.options.fps.clamp(1, 60);
        Some((preview, std::time::Duration::from_secs_f64(1.0 / f64::from(fps))))
    }

    pub fn takeover(&mut self) -> Option<&mut Takeover> {
        self.worker.as_mut()?.takeover.as_mut()
    }

    pub fn taken_over(&self) -> bool {
        self.worker.as_ref().and_then(|w| w.takeover.as_ref()).is_some_and(Takeover::active)
    }

    pub fn can_drive(&self) -> bool {
        self.view.connected
            && !self.stopping()
            && self.view.privacy.is_none()
            && !self.curtain.is_up()
            && !self.preferences.open
            && !self.masks.open
            && !self.app_picker.windows_open
            && !self.app_picker.captures_escape()
            && self.worker.as_ref().is_some_and(|w| w.takeover.is_some() && !w.confirmations.pending())
            && self.preferences.live_session().is_some_and(|s| crate::runner::ghost_control::full_preview(&s.provider))
    }

    pub fn sharing_notice(&self) -> &'static str {
        if self.ghost() && !self.options.no_video {
            return if self.options.no_audio {
                "Connect or Send shares the ghost desktop with the session."
            } else {
                "Connect or Send shares the ghost desktop and your microphone with the session."
            };
        }
        match (self.options.no_video, self.options.no_audio) {
            (false, false) => "Connect or Send shares your screen and microphone with the session.",
            (false, true) => "Connect or Send shares your screen with the session.",
            (true, false) => "Connect or Send shares your microphone with the session.",
            (true, true) => "Send shares your prompts with the session.",
        }
    }

    pub fn can_change_mode(&self) -> bool {
        !self.active() && !self.options.dry_run
    }

    pub fn stopping(&self) -> bool {
        self.worker.as_ref().is_some_and(|worker| worker.stop.is_none() || self.view.stopping)
    }

    fn stop_worker(&mut self) {
        self.app_picker.stop();
        if let Some(takeover) = self.takeover() {
            takeover.pause();
        }
        if let Some(worker) = &mut self.worker
            && let Some(stop) = worker.stop.take()
        {
            let _ = stop.send(());
            worker.confirmations.dismiss();
        }
    }

    pub fn stop(&mut self) {
        self.pending_portal_lens = false;
        self.stop_worker();
    }

    pub fn show_confirmation(&mut self, ctx: &egui::Context) {
        if let Some(worker) = &self.worker
            && !self.stopping()
            && worker.confirmations.show(ctx)
        {
            self.stop();
        }
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        let live_session = self.preferences.live_session();
        self.app_picker.poll(ctx, live_session.as_deref(), self.active(), self.ghost());
        if let Some(live) = live_session.as_deref()
            && self.preferences.wants_windows()
        {
            live.set_watching_windows(true);
        }
        let (escape, close) = ctx.input(|i| (i.key_pressed(egui::Key::Escape), i.viewport().close_requested()));
        if close || (escape && !self.app_picker.handle_escape()) {
            self.stop();
        }
        let Some(worker) = &mut self.worker else { return };
        if worker.updates.has_changed().unwrap_or(true) {
            self.view = worker.updates.borrow_and_update().clone();
        }
        if self.taken_over() {
            let focused = ctx.input(|i| {
                i.raw.focused
                    && i.viewport().minimized != Some(true)
                    && i.viewport().occluded != Some(true)
                    && !i.events.contains(&egui::Event::WindowFocused(false))
            });
            if (!focused || !self.can_drive())
                && let Some(takeover) = self.takeover()
            {
                takeover.pause();
            }
        }
        if self.view.finished {
            self.join();
            if std::mem::take(&mut self.pending_portal_lens)
                && let Err(err) = self.submit_with_lens(
                    ctx,
                    None,
                    Some(LensChoice { request: LensRequest::Portal, children: false }),
                    opendyv_auth::resolve_credentials(),
                )
            {
                self.view.error = Some(err.to_string());
            }
        }
    }

    fn join(&mut self) {
        if let Some(worker) = self.worker.take() {
            self.preferences.bind(None);
            self.app_picker.reset_session_visibility();
            self.view.connected = false;
            self.view.privacy = None;
            match worker.thread.join() {
                Ok(Ok(draft)) => self.draft = draft,
                Ok(Err(err)) => {
                    self.view.error = Some(sanitize_diagnostic_text(&err.to_string()).chars().take(1024).collect());
                }
                Err(_) => self.view.error = Some("Session worker stopped unexpectedly".into()),
            }
        }
    }

    pub fn submit(
        &mut self,
        ctx: &egui::Context,
        prompt: Option<&str>,
        credentials: impl Future<Output = Result<Credentials, AuthError>> + Send + 'static,
    ) -> Result<()> {
        self.submit_with_lens(ctx, prompt, None, credentials)
    }

    pub fn submit_with_lens(
        &mut self,
        ctx: &egui::Context,
        prompt: Option<&str>,
        lens_override: Option<LensChoice>,
        credentials: impl Future<Output = Result<Credentials, AuthError>> + Send + 'static,
    ) -> Result<()> {
        let prompt = prompt.map(str::trim);
        if let Some(text) = prompt {
            match text {
                "" => return Ok(()),
                "/quit" | "/exit" => {
                    self.stop();
                    return Ok(());
                }
                "/clear" if !self.active() => {
                    self.overlay.clear();
                    return Ok(());
                }
                "/curtain" => {
                    self.toggle_curtain();
                    return Ok(());
                }
                "/audio-clear" if !self.active() => bail!("Connect before clearing audio"),
                _ => {}
            }
            if text.len() > MAX_EVENT_BYTES || ClientEvent::text_prompt(text).to_wire_bytes().is_err() {
                bail!("Prompt exceeds the session message limit");
            }
        }
        if let Some(worker) = &self.worker {
            if self.stopping() || !self.view.connected {
                bail!("Wait for the session to finish connecting or stopping");
            }
            if let Some(text) = prompt {
                worker.input.try_send(StdinLine::now(text)).map_err(|err| match err {
                    mpsc::error::TrySendError::Full(_) => anyhow::anyhow!("Prompt queue full. Try again shortly."),
                    mpsc::error::TrySendError::Closed(_) => anyhow::anyhow!("Session closed"),
                })?;
            }
            return Ok(());
        }

        let mut options = self.options.clone();
        if let Some(lens) = lens_override
            && options.privacy.lens.is_none()
        {
            options.privacy.session_lens = Some(lens);
        }
        let policy = Arc::default();
        options.privacy.launcher_policy = Some(Arc::clone(&policy));
        let record = self.record;
        options.dry_run |= self.dry_run;
        let mut takeover = None;
        let preview = options.ghost.as_mut().filter(|_| !options.no_video).map(|ghost| {
            if !options.dry_run {
                let (ui, control) = Takeover::new();
                ghost.control = Some(control);
                takeover = Some(ui);
            }
            ghost.preview.clone()
        });
        options.initial_prompt = prompt.map(str::to_owned);
        self.overlay.clear();
        self.overlay.set_status_label(None);
        self.view = View::default();
        let (tx, input) = mpsc::channel(16);
        let (stop, stopped) = oneshot::channel();
        let (updates, rx) = watch::channel(View::default());
        let confirmations = Confirmations::default();
        let publisher = Publisher { updates, ctx: ctx.clone() };
        let mut hooks = publisher.hooks(self.overlay.clone(), input, &confirmations);
        let observe = Arc::downgrade(&hooks.observe);
        let runtime = tokio::runtime::Handle::current();
        let thread = thread::Builder::new().name("opendyv-session".into()).spawn(move || {
            let trace = record.then(|| SessionTrace::attach(&mut hooks));
            runtime.block_on(run_with_hooks(options, credentials, Some(hooks), async {
                let _ = stopped.await;
                ShutdownReason::ExplicitQuit
            }))?;
            Ok(trace.and_then(|trace| trace.draft().ok().map(|draft| (trace.session_id(), draft))))
        })?;
        self.preferences.bind(Some(policy));
        self.app_picker.reset_session_visibility();
        self.draft = None;
        self.worker = Some(Worker {
            observe,
            confirmations,
            preview,
            takeover,
            input: tx,
            stop: Some(stop),
            updates: rx,
            thread,
        });
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
        self.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    use clap::Parser;
    use opendyv_auth::AuthSource;
    use opendyv_lab::mock::{MockConfig, MockPeer, MockServer, PeerAction};
    use opendyv_platform::{MaskSource, SourceFault, Unavailable};
    use opendyv_protocol::{CommandUpdate, SafetyOutcome, ServerEvent};
    use serde_json::json;
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(10);

    async fn credentials() -> Result<Credentials, AuthError> {
        Ok(Credentials {
            access_token: "synthetic-gui-token".into(),
            account_id: Some("synthetic-account".into()),
            source: AuthSource::EnvVar,
        })
    }

    #[test]
    fn structured_events_preserve_launcher_messages() {
        let mut view = View::default();
        view.apply(SessionEvent::Safety { outcome: SafetyOutcome::Blocked, explanation: Some("denied".into()) });
        view.apply(SessionEvent::TaskFinished { seq: 1 });
        view.apply(SessionEvent::SessionClosed {
            reason: Some(opendyv_protocol::CloseReason::Expired),
            message: Some("private".into()),
        });
        assert_eq!(view.safety, "Blocked denied");
        assert_eq!(view.log, ["Safety: Blocked denied", "Closed Some(Expired)"]);
    }

    #[test]
    fn overlay_states_reach_the_launcher_as_the_session_logged_them() {
        let state = ScreenOverlay::Unavailable(
            "the compositor has no wlr-layer-shell (GNOME has none) to draw above other windows",
        );
        let line = state.line(true, true);
        let mut view = View::default();
        view.apply(SessionEvent::ScreenOverlay { state, line: line.clone() });
        assert_eq!(view.log, std::slice::from_ref(&line));
        assert_eq!(view.screen, Some((state, line)));

        let crate::Commands::Gui(args) = crate::Cli::try_parse_from(["opendyv", "gui"]).unwrap().command else {
            unreachable!()
        };
        let session = Session::new(args.into());
        assert!(session.options.launcher, "launcher sessions must name the preview");
        let shared = session.options.privacy.launcher_curtain.as_ref();
        assert!(
            shared.is_some_and(|curtain| Arc::ptr_eq(curtain, &session.curtain)),
            "every session started from these options, a fork's branches included, joins the launcher's curtain"
        );
        let masks = session.options.privacy.launcher_masks.as_ref();
        assert!(
            masks.is_some_and(|masks| Arc::ptr_eq(masks, &session.preferences.masks)),
            "every session starts with the mask zones the launcher holds"
        );
    }

    #[test]
    fn picture_events_set_the_preview_picture_without_logging() {
        let mut view = View::default();
        view.apply(SessionEvent::Picture { width: 1280, height: 720 });
        assert_eq!(view.picture, Some(egui::vec2(1280.0, 720.0)));
        assert!(view.log.is_empty());
    }

    #[test]
    fn a_privacy_pause_stays_in_the_launcher_until_it_recovers() {
        let mut view = View::default();
        let missing = Unavailable { source: MaskSource::Windows, fault: SourceFault::Stale };
        view.apply(SessionEvent::Privacy { paused: Some(missing), curtain: false });
        view.apply(SessionEvent::Status("reading the screen".into()));
        let paused = format!("Privacy paused: {missing}, sending a curtain");
        assert_eq!(view.privacy.as_deref(), Some(paused.as_str()));
        view.apply(SessionEvent::Privacy { paused: None, curtain: false });
        assert_eq!(view.privacy, None);
        assert_eq!(view.log, [paused, "Privacy masks resumed".into()]);
    }

    #[test]
    fn monitor_recovery_keeps_resume_instructions_until_the_curtain_is_lowered() {
        let mut view = View::default();
        let missing = Unavailable { source: MaskSource::LockState, fault: SourceFault::Stale };
        view.apply(SessionEvent::Privacy { paused: Some(missing), curtain: true });
        view.apply(SessionEvent::Privacy { paused: None, curtain: true });
        view.apply(SessionEvent::Status("waiting".into()));
        assert!(view.privacy.as_deref().unwrap().contains("/curtain"));
        assert!(!view.log.iter().any(|line| line.contains("resumed")));
        view.apply(SessionEvent::Privacy { paused: None, curtain: false });
        assert_eq!(view.privacy, None);
    }

    #[tokio::test]
    async fn refused_commands_reach_the_launcher_log_with_redaction() {
        let (updates, rx) = watch::channel(View::default());
        let publisher = Publisher { updates, ctx: egui::Context::default() };
        let hooks = publisher.hooks(Arc::default(), mpsc::channel(1).1, &Confirmations::default());
        crate::runner::tests::consent::send_refusals(hooks.observe).await;
        let view = rx.borrow();
        for code in ["denied_hotkey", "confirmation_denied", "confirmation_unavailable", "denied_app"] {
            assert!(
                view.log.iter().any(|line| line.starts_with("Privacy: refused ") && line.contains(code)),
                "{:?}",
                view.log
            );
        }
        assert!(view.log.iter().any(|line| line.contains("Inbox <redacted>")), "{:?}", view.log);
        assert!(view.log.iter().all(|line| !line.contains("synthetic") && !line.contains('\n')));
    }

    #[test]
    fn the_launcher_log_names_no_window_title_since_the_launcher_is_on_screen() {
        let mut view = View::default();
        view.apply(SessionEvent::PrivacyAudit {
            seq: 1,
            kind: opendyv_protocol::CommandKind::Click,
            action: crate::runner::PrivacyAction::Refused("denied_app".into()),
            label: Some("Inbox".into()),
            title: Some("synthetic title".into()),
        });
        assert_eq!(view.log, ["Privacy: refused click: denied_app (Inbox)"]);
    }

    #[test]
    fn dry_run_notice_respects_capture_flags() {
        let crate::Commands::Gui(args) = crate::Cli::try_parse_from(["opendyv", "gui", "--dry-run"]).unwrap().command
        else {
            unreachable!()
        };
        let mut session = Session::new(args.into());
        for video in [true, false] {
            for audio in [true, false] {
                session.options.no_video = !video;
                session.options.no_audio = !audio;
                assert_eq!(session.sharing_notice().contains("screen"), video);
                assert_eq!(session.sharing_notice().contains("microphone"), audio);
            }
        }
    }

    async fn launcher(peer: &MockPeer) -> (MockServer, Session, egui::Context) {
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
        let args = crate::Cli::try_parse_from([
            "opendyv",
            "gui",
            "--dry-run",
            "--no-video",
            "--no-audio",
            "--no-ice-servers",
            "--signaling-url",
            &server.signaling_url(),
        ])
        .unwrap();
        let crate::Commands::Gui(args) = args.command else { unreachable!() };
        (server, Session::new(args.into()), egui::Context::default())
    }

    async fn wait(session: &mut Session, ctx: &egui::Context, ready: impl Fn(&View) -> bool) {
        let mut updates = session.worker.as_ref().unwrap().updates.clone();
        timeout(WAIT, updates.wait_for(|view| ready(view) || view.finished)).await.unwrap().unwrap();
        session.poll(ctx);
        assert!(ready(&session.view), "session ended early: {:?}", session.view.error);
    }

    fn ready(id: &str, command: serde_json::Value) -> CommandUpdate {
        serde_json::from_value(json!({"op":"ready","id":id,"command":command})).unwrap()
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn mode_is_locked_until_shutdown_even_when_authentication_hangs() {
        let crate::Commands::Gui(args) = crate::Cli::try_parse_from(["opendyv", "gui"]).unwrap().command else {
            unreachable!()
        };
        let mut session = Session::new(args.into());
        assert!(session.can_change_mode());
        session.dry_run = true;
        let ctx = egui::Context::default();
        session.submit(&ctx, None, std::future::pending()).unwrap();
        assert!(!session.can_change_mode());
        session.stop();
        assert!(!session.can_change_mode());
        wait(&mut session, &ctx, |view| view.finished).await;
        assert!(session.can_change_mode());
        assert!(session.dry_run);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn prompt_connects_and_tracks_live_events_until_escape() {
        let peer = MockPeer::new();
        let (server, mut session, ctx) = launcher(&peer).await;
        session.options.audio_summary = true;
        assert!(!session.can_change_mode());
        assert!(session.submit(&ctx, Some(&"a".repeat(MAX_EVENT_BYTES)), credentials()).is_err());
        assert!(!session.active());
        session.submit(&ctx, Some("inspect"), credentials()).unwrap();
        assert!(matches!(peer.wait_for_received(1, WAIT).await.unwrap(),
            ClientEvent::InputTextAppend { text, .. } if text == "inspect"));
        wait(&mut session, &ctx, |view| view.connected).await;
        assert_eq!(session.view.target.unwrap().1, InputBackendKind::DryRun);
        assert_eq!(peer.observation().offered_audio, [false]);

        let repaint = Arc::new(tokio::sync::Notify::new());
        let notify = repaint.clone();
        ctx.set_repaint_observer(move |_| notify.notify_one());
        peer.act(vec![
            PeerAction::Event(ServerEvent::ComputerLabelUpdated {
                label_id: None,
                title: Some("Inspecting synthetic-gui-token".into()),
            }),
            PeerAction::Event(ServerEvent::ComputerSafetyFinished {
                check_id: None,
                outcome: SafetyOutcome::Allowed,
                explanation: Some("synthetic-account".into()),
            }),
            PeerAction::commands(
                1,
                vec![
                    ready("ask", json!({"type":"confirm","title":"Continue?"})),
                    ready("move", json!({"type":"move","at":{"x":10,"y":20}})),
                    ready("draw", json!({"type":"computer.ink","tool":"text1","points":[[10,20]],"text":"Here"})),
                    ready("lift", json!({"type":"computer.ink","tool":"pen","gesture":"lift"})),
                    ready("empty", json!({"type":"computer.ink","tool":"pen","points":[]})),
                ],
            ),
        ])
        .await
        .unwrap();
        timeout(WAIT, repaint.notified()).await.unwrap();
        let ClientEvent::ComputerCommandResults { results, .. } = peer.wait_for_received(2, WAIT).await.unwrap() else {
            panic!("missing command results")
        };
        assert_eq!(results.len(), 5);
        assert!(results[..4].iter().all(|r| r.ok));
        assert!(!results[4].ok);
        assert_eq!(results[4].error.as_deref(), Some("malformed_drawing"));
        assert_eq!(results[0].command_id, "ask");
        assert_eq!(results[0].output.as_deref(), Some(opendyv_protocol::CONFIRM_CONTINUED_OUTPUT));
        assert_eq!(results[1].command_id, "move");
        assert_eq!(results[1].output, None);
        session.poll(&ctx);
        assert_eq!(session.view.status, "Inspecting <redacted>");
        assert_eq!(session.view.safety.trim(), "Allowed <redacted>");
        assert!(session.view.log.iter().any(|line| line.contains("Confirmation simulated")));
        for message in [
            "move -> ok=true",
            "ink -> ok=true (annotations changed)",
            "ink -> ok=true (non-drawing gesture)",
            "ink -> ok=false (malformed drawing)",
        ] {
            assert!(session.view.log.iter().any(|line| line.contains(message)));
        }
        assert!(session.view.log.iter().all(|line| !line.contains("Here") && !line.contains("overlay updated")));
        let (state, screen) = session.view.screen.clone().expect("the session reported the screen overlay");
        assert_eq!(session.view.log.iter().filter(|line| **line == screen).count(), 1);
        assert!(
            matches!(state, ScreenOverlay::Active(_)) || screen.ends_with("; only the launcher preview shows them")
        );
        assert!(
            matches!(session.overlay.snapshot().as_slice(), [opendyv_platform::OverlayDrawable::Label {text, ..}] if text == "Here")
        );
        session.submit(&ctx, Some("/clear"), credentials()).unwrap();
        assert!(matches!(peer.wait_for_received(3, WAIT).await.unwrap(), ClientEvent::AnnotationsClear {}));
        assert!(session.overlay.snapshot().is_empty());
        session.submit(&ctx, Some("again"), credentials()).unwrap();
        assert!(matches!(peer.wait_for_received(4, WAIT).await.unwrap(),
            ClientEvent::InputTextAppend { text, .. } if text == "again"));
        assert_eq!(peer.observation().answered, 1);

        peer.act(vec![PeerAction::commands(
            2,
            vec![
                ready("mark", json!({"type":"rect","x":4,"y":5})),
                ready("sleep", json!({"type":"sleep","ms":10000})),
                ready("later", json!({"type":"label","text":"too late"})),
            ],
        )])
        .await
        .unwrap();
        wait(&mut session, &ctx, |view| view.log.iter().any(|l| l.contains("rect -> ok=true"))).await;
        let mut input = egui::RawInput::default();
        input.events.push(egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::default(),
        });
        ctx.run_ui(input, |ui| session.poll(ui.ctx())).textures_delta.clear();
        if session.active() {
            timeout(Duration::from_secs(3), wait(&mut session, &ctx, |view| view.finished)).await.unwrap();
        }
        assert!(!session.active());
        assert!(session.view.error.is_none());
        assert_eq!(session.overlay.snapshot().len(), 1);
        assert!(session.view.log.back().unwrap().starts_with("inbound_audio outcome=disabled sink=off recv=false"));
        peer.wait_until(WAIT, |seen| seen.channel_closed).await.unwrap();
        peer.shutdown().await;
        server.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_launcher_curtain_spans_connect_refuses_input_and_keeps_the_peer() {
        let peer = MockPeer::new();
        let (server, mut session, ctx) = launcher(&peer).await;
        session.submit(&ctx, Some("/curtain"), credentials()).unwrap();
        assert!(!session.active() && session.curtain.is_up(), "/curtain before a session only arms the curtain");
        session.submit(&ctx, None, credentials()).unwrap();
        wait(&mut session, &ctx, |view| view.connected).await;
        assert!(session.curtain.is_up(), "the session starts behind the curtain");

        peer.act(vec![PeerAction::commands(1, vec![ready("typed", json!({"type":"text","text":"synthetic"}))])])
            .await
            .unwrap();
        let ClientEvent::ComputerCommandResults { results, .. } = peer.wait_for_received(1, WAIT).await.unwrap() else {
            panic!("missing command results")
        };
        assert_eq!(results[0].error.as_deref(), Some("curtain_active"));

        session.set_curtain(false);
        assert!(!session.curtain.is_up());
        wait(&mut session, &ctx, |view| view.log.iter().any(|line| line.starts_with("Curtain down"))).await;
        peer.act(vec![PeerAction::commands(2, vec![ready("again", json!({"type":"text","text":"synthetic"}))])])
            .await
            .unwrap();
        let ClientEvent::ComputerCommandResults { results, .. } = peer.wait_for_received(2, WAIT).await.unwrap() else {
            panic!("missing command results")
        };
        assert!(results[0].ok, "{:?}", results[0]);
        assert!(session.view.connected && session.active());
        assert_eq!(peer.observation().answered, 1);

        session.submit(&ctx, Some("/curtain"), credentials()).unwrap();
        wait(&mut session, &ctx, |view| view.log.iter().any(|line| line.starts_with("Curtain up"))).await;
        session.stop();
        wait(&mut session, &ctx, |view| view.finished).await;
        assert!(session.curtain.is_up(), "the next session starts behind the curtain too");
        peer.shutdown().await;
        server.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_during_handshake_and_close_after_connect_join_the_worker() {
        for handshake in [true, false] {
            let peer = if handshake { MockPeer::with_open_script(vec![]) } else { MockPeer::new() };
            let (server, mut session, ctx) = launcher(&peer).await;
            session.submit(&ctx, None, credentials()).unwrap();
            peer.wait_until(WAIT, |seen| seen.channel_opened).await.unwrap();
            if handshake {
                session.stop();
                assert!(session.stopping());
                wait(&mut session, &ctx, |view| view.finished).await;
                assert!(!session.active());
                assert!(session.view.error.is_none());
            } else {
                wait(&mut session, &ctx, |view| view.connected).await;
                let mut input = egui::RawInput::default();
                input.viewports.get_mut(&egui::ViewportId::ROOT).unwrap().events.push(egui::ViewportEvent::Close);
                ctx.run_ui(input, |ui| session.poll(ui.ctx())).textures_delta.clear();
                assert!(session.stopping() || !session.active());
                drop(session);
            }
            peer.wait_until(WAIT, |seen| seen.channel_closed).await.unwrap();
            peer.shutdown().await;
            server.shutdown().await;
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn fatal_errors_survive_shutdown_and_reconnect_starts_fresh() {
        let peer = MockPeer::new();
        let (server, mut session, ctx) = launcher(&peer).await;
        peer.push_reply(vec![PeerAction::error("failure", "synthetic-gui-token")]);
        session.submit(&ctx, Some("first"), credentials()).unwrap();
        wait(&mut session, &ctx, |view| view.finished).await;
        let message = session.view.error.as_ref().unwrap();
        assert!(message.contains("failure") && !message.contains("synthetic-gui-token"), "{message}");
        session.submit(&ctx, Some("second"), credentials()).unwrap();
        wait(&mut session, &ctx, |view| view.connected).await;
        assert!(session.view.error.is_none());
        assert_eq!(peer.observation().answered, 2);
        drop(session);
        peer.shutdown().await;
        server.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn only_successful_opt_in_sessions_offer_save_as_procedure() {
        for record in [false, true] {
            let peer = MockPeer::new();
            let (server, mut session, ctx) = launcher(&peer).await;
            assert!(!session.record);
            session.record = record;
            session.submit(&ctx, Some("inspect"), credentials()).unwrap();
            peer.wait_for_received(1, WAIT).await.unwrap();
            wait(&mut session, &ctx, |view| view.connected).await;
            peer.act(vec![PeerAction::commands(
                1,
                vec![
                    ready("write", json!({"type":"text","text":"synthetic-example"})),
                    ready("stop", json!({"type":"stop"})),
                ],
            )])
            .await
            .unwrap();
            wait(&mut session, &ctx, |view| view.finished).await;
            assert_eq!(session.draft.is_some(), record, "{:?}", session.view.error);
            if let Some((id, draft)) = &session.draft {
                assert!(!id.is_nil());
                assert!(!draft.to_json().unwrap().contains("synthetic-example"));
                assert_eq!(draft.inputs().len(), 1);
                assert!(draft.inputs()[0].private);
                let mut panel = crate::gui::procedures::Panel::default();
                panel.edit_recording(*id, draft).unwrap();
                assert!(panel.open);
                let dir = tempfile::tempdir().unwrap();
                let file = dir.path().join("draft.json");
                panel.path = file.to_str().unwrap().to_owned();
                panel.save().unwrap();
                assert!(panel.save().is_err());
                assert_eq!(Procedure::open(&file).unwrap().to_json().unwrap(), draft.to_json().unwrap());
            }
            peer.shutdown().await;
            server.shutdown().await;
        }
    }
}
