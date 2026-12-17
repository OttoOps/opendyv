use std::pin::Pin;
use std::sync::Arc;
use std::thread;

use anyhow::Result;
use eframe::egui;
use semver::Version;
use tokio::sync::oneshot::error::TryRecvError;
use tokio::sync::{oneshot, watch};

use crate::update::check::{self, InstallKind, Update};
use crate::update::{self, Installed};

type Outcome = Result<(Version, Version, Installed)>;
type Install = Arc<dyn Fn(oneshot::Receiver<()>) -> Pin<Box<dyn Future<Output = Outcome>>> + Send + Sync>;
type Dismiss = Box<dyn FnMut(&Version) -> Result<()>>;

const UPDATE_HINT: &str = "Download, verify and install the latest release. Restart opendyv afterwards to run it.";
const SESSION_HINT: &str = "Disconnect to update opendyv. While a session runs, Skydive can click the launcher.";
const DISMISS_HINT: &str = "Hide this notice until a newer release is out";

#[derive(Debug, PartialEq)]
enum State {
    Idle,
    Managed(String),
    Current,
    Failed(String),
    Restart(Version, Vec<&'static str>),
}

struct Task {
    cancel: Option<oneshot::Sender<()>>,
    outcome: oneshot::Receiver<Outcome>,
    thread: thread::JoinHandle<()>,
}

enum Click {
    Update,
    Dismiss(Version),
    Cancel,
}

/// The launcher's update notice, with the Update and Dismiss actions the CLI and MCP tools offer.
pub(super) struct UpdateBanner {
    notice: watch::Receiver<Option<Update>>,
    _follow: Option<oneshot::Sender<()>>,
    install: Install,
    dismiss: Dismiss,
    task: Option<Task>,
    state: State,
}

impl Default for UpdateBanner {
    fn default() -> Self {
        Self::new(watch::channel(None).1, None, Arc::new(install_latest), Box::new(check::dismiss))
    }
}

fn install_latest(cancel: oneshot::Receiver<()>) -> Pin<Box<dyn Future<Output = Outcome>>> {
    Box::pin(update::install_latest(async move {
        let _ = cancel.await;
    }))
}

impl UpdateBanner {
    /// Starts a background check when the saved answer is stale, and follows the saved answer and
    /// the dismissal as the overlay card does.
    pub fn follow(ctx: &egui::Context) -> Self {
        check::refresh_in_background();
        let (publish, notice) = watch::channel(None);
        let (stop, stopped) = oneshot::channel::<()>();
        let ctx = ctx.clone();
        tokio::spawn(check::follow(check::available, stopped, move |update| {
            let changed = publish.send_if_modified(|shown| {
                let changed = *shown != update;
                *shown = update;
                changed
            });
            if changed {
                ctx.request_repaint();
            }
        }));
        Self::new(notice, Some(stop), Arc::new(install_latest), Box::new(check::dismiss))
    }

    fn new(
        notice: watch::Receiver<Option<Update>>,
        follow: Option<oneshot::Sender<()>>,
        install: Install,
        dismiss: Dismiss,
    ) -> Self {
        Self { notice, _follow: follow, install, dismiss, task: None, state: State::Idle }
    }

    pub fn poll(&mut self) {
        if self.notice.has_changed().unwrap_or(false) {
            self.notice.mark_unchanged();
            if !matches!(self.state, State::Restart(..)) {
                self.state = State::Idle;
            }
        }
        let Some(task) = &mut self.task else { return };
        let outcome = match task.outcome.try_recv() {
            Ok(outcome) => Some(outcome),
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Closed) => None,
        };
        let Some(Task { cancel, .. }) = self.task.take() else { return };
        self.state = match outcome {
            Some(Ok((_, latest, Installed::Updated(notes)))) => State::Restart(latest, notes),
            Some(Ok((_, _, Installed::Managed(manager)))) => State::Managed(update::managed_instructions(manager)),
            Some(Ok((_, _, Installed::Current))) => State::Current,
            Some(Err(_)) if cancel.is_none() => State::Idle,
            Some(Err(err)) => State::Failed(format!("Update failed: {err:#}")),
            None => State::Failed("The update stopped unexpectedly".into()),
        };
    }

    /// Interrupts a running update where `opendyv update` stops on a signal, so the binary is
    /// either the old one or the new one.
    pub fn stop(&mut self) {
        if let Some(task) = &mut self.task {
            task.cancel = None;
        }
    }

    fn start(&mut self, ctx: &egui::Context) {
        let (cancel, cancelled) = oneshot::channel();
        let (done, outcome) = oneshot::channel();
        let runtime = tokio::runtime::Handle::current();
        let install = Arc::clone(&self.install);
        let ctx = ctx.clone();
        let spawned = thread::Builder::new().name("opendyv-update".into()).spawn(move || {
            let _ = done.send(runtime.block_on(install(cancelled)));
            ctx.request_repaint();
        });
        match spawned {
            Ok(thread) => {
                self.task = Some(Task { cancel: Some(cancel), outcome, thread });
                self.state = State::Idle;
            }
            Err(err) => self.state = State::Failed(format!("Cannot start the update: {err}")),
        }
    }

    /// Draws the banner while a newer release is known, an update runs or one waits for a restart.
    /// `session` turns Update off, because a session's remote input can click the launcher.
    pub fn show(&mut self, ui: &mut egui::Ui, session: bool) {
        let notice = self.notice.borrow().clone();
        if self.task.is_none() && !matches!(self.state, State::Restart(..)) && notice.is_none() {
            return;
        }
        let frame = egui::Frame::new()
            .fill(egui::Color32::from_rgb(26, 42, 66))
            .stroke(egui::Stroke::new(1.0, egui::Color32::from_rgb(86, 136, 204)))
            .corner_radius(6)
            .inner_margin(egui::Margin::symmetric(8, 4));
        let click = frame.show(ui, |ui| self.contents(ui, notice.as_ref(), session)).inner;
        ui.add_space(4.0);
        match click {
            Some(Click::Update) => self.start(ui.ctx()),
            Some(Click::Dismiss(version)) => {
                self.state = match (self.dismiss)(&version) {
                    Ok(()) => State::Idle,
                    Err(err) => State::Failed(format!("{err:#}")),
                };
            }
            Some(Click::Cancel) => self.stop(),
            None => {}
        }
    }

    fn contents(&self, ui: &mut egui::Ui, notice: Option<&Update>, session: bool) -> Option<Click> {
        ui.set_width(ui.available_width());
        if let Some(task) = &self.task {
            return ui
                .horizontal(|ui| {
                    ui.spinner();
                    if task.cancel.is_none() {
                        ui.label("Stopping the update…");
                        return None;
                    }
                    ui.label("Updating opendyv…");
                    ui.button("Cancel").clicked().then_some(Click::Cancel)
                })
                .inner;
        }
        if let State::Restart(version, notes) = &self.state {
            ui.label(format!("Updated opendyv to {version}. Restart opendyv to run it."));
            for note in notes {
                ui.small(*note);
            }
            return None;
        }
        let update = notice?;
        let click = ui
            .horizontal_wrapped(|ui| {
                ui.label(egui::RichText::new(format!("opendyv {} is available", update.latest)).strong());
                ui.label(format!("(installed: {}).", update.installed));
                let mut click = None;
                let managed = match (&self.state, update.install) {
                    (State::Managed(instructions), _) => Some(instructions.clone()),
                    (_, Some(InstallKind::Managed(manager))) => Some(update::managed_instructions(manager)),
                    _ => None,
                };
                if let Some(instructions) = managed {
                    ui.label(instructions);
                } else if self.state == State::Current {
                    ui.label("The release server reports no newer release.");
                } else if ui
                    .add_enabled(!session, egui::Button::new("Update"))
                    .on_hover_text(UPDATE_HINT)
                    .on_disabled_hover_text(SESSION_HINT)
                    .clicked()
                {
                    click = Some(Click::Update);
                }
                if ui.button("Dismiss").on_hover_text(DISMISS_HINT).clicked() {
                    click = Some(Click::Dismiss(update.latest.clone()));
                }
                click
            })
            .inner;
        if let State::Failed(error) = &self.state {
            let text = egui::RichText::new(error).color(egui::Color32::LIGHT_RED);
            ui.add(egui::Label::new(text).truncate()).on_hover_text(error);
        }
        click
    }
}

impl Drop for UpdateBanner {
    fn drop(&mut self) {
        self.stop();
        if let Some(task) = self.task.take() {
            let _ = task.thread.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    use anyhow::anyhow;
    use egui::{Event, Modifiers, PointerButton, Rect, Shape, pos2, vec2};

    use super::*;

    fn v(raw: &str) -> Version {
        Version::parse(raw).unwrap()
    }

    fn update() -> Update {
        Update { installed: v("0.1.0"), latest: v("0.2.0"), install: None, dismissed: false }
    }

    struct Harness {
        ctx: egui::Context,
        notice: watch::Sender<Option<Update>>,
        banner: UpdateBanner,
        dismissed: Rc<RefCell<Vec<Version>>>,
        installs: Arc<AtomicUsize>,
    }

    impl Harness {
        fn new(install: impl Fn(oneshot::Receiver<()>) -> Outcome + Send + Sync + 'static) -> Self {
            Self::with(move |cancel| {
                let outcome = install(cancel);
                Box::pin(async move { outcome })
            })
        }

        fn with(
            install: impl Fn(oneshot::Receiver<()>) -> Pin<Box<dyn Future<Output = Outcome>>> + Send + Sync + 'static,
        ) -> Self {
            let (notice, shown) = watch::channel(Some(update()));
            let dismissed = Rc::new(RefCell::new(Vec::new()));
            let installs = Arc::new(AtomicUsize::new(0));
            let dismiss = {
                let dismissed = Rc::clone(&dismissed);
                Box::new(move |version: &Version| {
                    dismissed.borrow_mut().push(version.clone());
                    Ok(())
                })
            };
            let install = {
                let installs = Arc::clone(&installs);
                Arc::new(move |cancel| {
                    installs.fetch_add(1, Ordering::SeqCst);
                    install(cancel)
                })
            };
            let banner = UpdateBanner::new(shown, None, install, dismiss);
            Self { ctx: egui::Context::default(), notice, banner, dismissed, installs }
        }

        fn frame(&mut self, session: bool, events: Vec<Event>) -> Vec<(String, Rect)> {
            let screen_rect = Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(560.0, 400.0)));
            let input = egui::RawInput { screen_rect, events, ..Default::default() };
            self.banner.poll();
            let mut out = self.ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| self.banner.show(ui, session));
            });
            out.textures_delta.clear();
            out.shapes
                .into_iter()
                .filter_map(|shape| match shape.shape {
                    Shape::Text(text) => Some((text.galley.text().to_owned(), text.visual_bounding_rect())),
                    _ => None,
                })
                .collect()
        }

        fn texts(&mut self, session: bool) -> Vec<String> {
            self.frame(session, vec![]).into_iter().map(|(text, _)| text).collect()
        }

        fn click(&mut self, label: &str, session: bool) {
            let (_, rect) = self.frame(session, vec![]).into_iter().find(|(text, _)| text == label).unwrap();
            let pos = rect.center();
            for pressed in [true, false] {
                let press =
                    Event::PointerButton { pos, button: PointerButton::Primary, pressed, modifiers: Modifiers::NONE };
                self.frame(session, vec![Event::PointerMoved(pos), press]);
            }
        }

        async fn finish(&mut self) {
            tokio::time::timeout(Duration::from_secs(5), async {
                while self.banner.task.is_some() {
                    self.banner.poll();
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the update finished");
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_banner_shows_while_a_newer_release_is_known_and_dismiss_hides_that_version() {
        let mut harness = Harness::new(|_| unreachable!("dismiss installs nothing"));
        let texts = harness.texts(false);
        assert!(texts.contains(&"opendyv 0.2.0 is available".to_owned()), "{texts:?}");
        assert!(texts.contains(&"(installed: 0.1.0).".to_owned()), "{texts:?}");
        assert!(texts.contains(&"Update".to_owned()) && texts.contains(&"Dismiss".to_owned()), "{texts:?}");

        harness.click("Dismiss", false);
        assert_eq!(*harness.dismissed.borrow(), [v("0.2.0")]);
        harness.notice.send_replace(None);
        assert_eq!(harness.texts(false), Vec::<String>::new(), "a dismissal anywhere clears the banner");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_dismissal_that_cannot_be_saved_says_why() {
        let mut harness = Harness::new(|_| unreachable!());
        harness.banner.dismiss = Box::new(|_| Err(anyhow!("cannot dismiss the update notice")));
        harness.click("Dismiss", false);
        assert!(harness.texts(false).contains(&"cannot dismiss the update notice".to_owned()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_standalone_update_reports_the_restart_it_needs_after_the_notice_goes() {
        let note = "Verified build provenance for OttoOps/opendyv.";
        let mut harness = Harness::new(move |_| Ok((v("0.1.0"), v("0.2.0"), Installed::Updated(vec![note]))));
        harness.click("Update", false);
        harness.finish().await;
        harness.notice.send_replace(None);
        let texts = harness.texts(false);
        assert!(texts.contains(&"Updated opendyv to 0.2.0. Restart opendyv to run it.".to_owned()), "{texts:?}");
        assert!(texts.contains(&note.to_owned()), "{texts:?}");
        assert!(!texts.contains(&"Update".to_owned()), "{texts:?}");
        assert_eq!(harness.installs.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_managed_install_gets_its_package_managers_instructions_in_place_of_update() {
        let mut harness = Harness::new(|_| Ok((v("0.1.0"), v("0.2.0"), Installed::Managed("apt (dpkg)"))));
        harness.click("Update", false);
        harness.finish().await;
        let texts = harness.texts(false);
        assert!(texts.contains(&"Use apt (dpkg) to update this installation of opendyv.".to_owned()), "{texts:?}");
        assert!(!texts.contains(&"Update".to_owned()) && texts.contains(&"Dismiss".to_owned()), "{texts:?}");
        harness.notice.send_replace(None);
        assert_eq!(harness.texts(false), Vec::<String>::new());
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_known_managed_install_shows_its_instructions_without_a_lookup() {
        let mut harness = Harness::new(|_| unreachable!("a managed install looks nothing up"));
        harness.notice.send_replace(Some(Update { install: Some(InstallKind::Managed("snap")), ..update() }));
        let texts = harness.texts(false);
        assert!(texts.contains(&"Use snap to update this installation of opendyv.".to_owned()), "{texts:?}");
        assert!(!texts.contains(&"Update".to_owned()) && texts.contains(&"Dismiss".to_owned()), "{texts:?}");
        assert_eq!(harness.installs.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_outcome_is_ready_when_the_update_asks_for_a_repaint() {
        use std::sync::atomic::AtomicBool;
        let (release, gate) = oneshot::channel::<()>();
        let gate = std::sync::Mutex::new(Some(gate));
        let mut harness = Harness::with(move |_| {
            let gate = gate.lock().unwrap().take().unwrap();
            Box::pin(async move {
                let _ = gate.await;
                Ok((v("0.1.0"), v("0.2.0"), Installed::Current))
            })
        });
        let (armed, repainted) = (Arc::new(AtomicBool::new(false)), Arc::new(AtomicBool::new(false)));
        harness.ctx.set_repaint_observer(Box::new({
            let (armed, repainted) = (Arc::clone(&armed), Arc::clone(&repainted));
            move |_| {
                if armed.swap(false, Ordering::SeqCst) {
                    repainted.store(true, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(200));
                }
            }
        }));
        harness.click("Update", false);
        armed.store(true, Ordering::SeqCst);
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            while !repainted.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .expect("the update asked for a repaint");
        let started = std::time::Instant::now();
        harness.banner.poll();
        assert!(started.elapsed() < Duration::from_millis(100), "the frame waits for nothing");
        assert!(harness.banner.task.is_none(), "the frame the update asked for takes its outcome");
        assert_eq!(harness.banner.state, State::Current);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn update_waits_for_the_session_to_end() {
        let mut harness = Harness::new(|_| Ok((v("0.1.0"), v("0.2.0"), Installed::Current)));
        harness.click("Update", true);
        assert!(harness.banner.task.is_none());
        assert_eq!(harness.installs.load(Ordering::SeqCst), 0);
        harness.click("Update", false);
        harness.finish().await;
        assert!(harness.texts(false).contains(&"The release server reports no newer release.".to_owned()));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_failed_update_says_why_and_can_be_retried() {
        let mut harness = Harness::new(|_| Err(anyhow!("release lookup timed out")));
        harness.click("Update", false);
        harness.finish().await;
        let texts = harness.texts(false);
        assert!(texts.contains(&"Update failed: release lookup timed out".to_owned()), "{texts:?}");
        harness.click("Update", false);
        harness.finish().await;
        assert_eq!(harness.installs.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn cancel_interrupts_the_update_without_an_error() {
        let mut harness = Harness::with(|cancel| {
            Box::pin(async move {
                let _ = cancel.await;
                Err(anyhow!("update interrupted"))
            })
        });
        harness.click("Update", false);
        assert!(harness.texts(false).contains(&"Updating opendyv…".to_owned()));
        harness.click("Cancel", false);
        harness.finish().await;
        let texts = harness.texts(false);
        assert!(texts.contains(&"Update".to_owned()), "{texts:?}");
        assert!(!texts.iter().any(|text| text.contains("interrupted")), "{texts:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn closing_the_launcher_interrupts_the_update_and_waits_for_it() {
        let stopped = Arc::new(AtomicUsize::new(0));
        let mut harness = Harness::with({
            let stopped = Arc::clone(&stopped);
            move |cancel| {
                let stopped = Arc::clone(&stopped);
                Box::pin(async move {
                    let _ = cancel.await;
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    stopped.fetch_add(1, Ordering::SeqCst);
                    Err(anyhow!("update interrupted"))
                })
            }
        });
        harness.click("Update", false);
        drop(harness.banner);
        assert_eq!(stopped.load(Ordering::SeqCst), 1);
    }
}
