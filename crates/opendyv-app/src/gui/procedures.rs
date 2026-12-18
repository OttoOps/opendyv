use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use anyhow::{Result, ensure};
use eframe::egui;
use opendyv_platform::OverlayState;
use tokio::sync::{mpsc, oneshot, watch};

use super::paint_preview;
use crate::preferences::{LauncherSlot, PrivacyOptions};
use crate::procedure::modes::{Mode, Session};
use crate::procedure::{Bindings, Procedure};

enum Update {
    Line(String),
    Consent(oneshot::Sender<()>),
}

struct Task {
    stop: watch::Sender<bool>,
    updates: mpsc::UnboundedReceiver<Update>,
    consent: Option<oneshot::Sender<()>>,
    thread: thread::JoinHandle<Result<Option<Procedure>>>,
    canvas: watch::Receiver<(u32, u32)>,
    overlay: Arc<OverlayState>,
}

#[derive(Default)]
pub(super) struct Panel {
    pub open: bool,
    pub path: String,
    editor: String,
    reviewed: Option<Procedure>,
    observer: String,
    scope: String,
    values: Bindings,
    example: Bindings,
    example_session: String,
    task: Option<Task>,
    log: Vec<String>,
    error: Option<String>,
    verified: Option<Procedure>,
}

impl Panel {
    pub fn edit_recording(&mut self, id: uuid::Uuid, procedure: &Procedure) -> Result<()> {
        self.edit(procedure)?;
        self.example_session = id.to_string();
        Ok(())
    }

    pub fn edit(&mut self, procedure: &Procedure) -> Result<()> {
        self.editor = procedure.editable()?;
        self.reviewed = None;
        self.verified = None;
        self.values.clear();
        self.example.clear();
        self.example_session.clear();
        self.log.clear();
        self.error = None;
        self.open = true;
        Ok(())
    }

    fn review(&mut self) -> Result<()> {
        let mut procedure = Procedure::load(self.editor.as_bytes())?;
        procedure.review()?;
        self.reviewed = Some(procedure);
        self.error = None;
        Ok(())
    }

    pub(super) fn save(&self) -> Result<()> {
        let path = Path::new(&self.path);
        if let Some(verified) = &self.verified {
            verified.save(path)
        } else {
            Procedure::load(self.editor.as_bytes())?.save(path)
        }
    }

    fn start(&mut self, mode: Mode, live: bool, mut privacy: PrivacyOptions) -> Result<LauncherSlot> {
        ensure!(self.task.is_none() && self.reviewed.is_some(), "review the draft first");
        ensure!(live || !matches!(mode, Mode::Run), "live control disabled");
        let ui_port = if self.observer.trim().is_empty() { None } else { Some(self.observer.trim().parse()?) };
        let (stop, cancel) = watch::channel(false);
        let (canvas, size) = watch::channel((0, 0));
        let overlay = Arc::<OverlayState>::default();
        let policy = LauncherSlot::default();
        privacy.launcher_policy = Some(Arc::clone(&policy));
        let mut session = Session {
            procedure: Procedure::load(self.editor.as_bytes())?,
            mode,
            values: self.values.clone(),
            ui_port,
            scope: self.scope.clone(),
            privacy,
            canvas,
            overlay: overlay.clone(),
            cancel,
        };
        let (tx, updates) = mpsc::unbounded_channel();
        let runtime = tokio::runtime::Handle::current();
        let thread = thread::Builder::new().name("opendyv-procedure".into()).spawn(move || {
            let consent = async {
                let (allow, response) = oneshot::channel();
                tx.send(Update::Consent(allow)).is_ok() && response.await.is_ok()
            };
            runtime.block_on(session.start(
                |line| {
                    let _ = tx.send(Update::Line(line));
                },
                consent,
            ))?;
            Ok(matches!(session.mode, Mode::Validate { .. }).then_some(session.procedure))
        })?;
        self.task = Some(Task { stop, updates, thread, consent: None, overlay, canvas: size });
        self.log.clear();
        self.error = None;
        self.verified = None;
        Ok(policy)
    }

    pub fn stop(&mut self) {
        if let Some(task) = &mut self.task {
            task.consent = None;
            task.stop.send_replace(true);
        }
    }

    /// Polls the running procedure worker; returns `true` when a task just finished and joined.
    pub fn poll(&mut self, ctx: &egui::Context) -> bool {
        if ctx.input(|i| i.key_pressed(egui::Key::Escape) || i.viewport().close_requested()) {
            self.stop();
        }
        let Some(task) = &mut self.task else { return false };
        let finished = task.thread.is_finished();
        while let Ok(update) = task.updates.try_recv() {
            match update {
                Update::Line(line) => self.log.push(line),
                Update::Consent(allow) if !*task.stop.borrow() => task.consent = Some(allow),
                Update::Consent(_) => {}
            }
        }
        if finished {
            self.join();
            true
        } else {
            ctx.request_repaint_after(Duration::from_millis(50));
            false
        }
    }

    fn join(&mut self) {
        let Some(task) = self.task.take() else { return };
        match task.thread.join() {
            Ok(Ok(verified)) => {
                self.verified = verified;
                self.log.push("Complete".into());
            }
            Ok(Err(e)) => self.error = Some(e.to_string()),
            Err(_) => self.error = Some("Procedure worker stopped unexpectedly".into()),
        }
    }

    pub fn show(
        &mut self,
        ui: &mut egui::Ui,
        live: bool,
        privacy: impl FnOnce() -> Result<PrivacyOptions>,
    ) -> Option<LauncherSlot> {
        let mut started = None;
        ui.horizontal(|ui| {
            ui.heading("Procedure");
            if self.task.is_some() {
                if ui.button("STOP (Esc)").clicked() {
                    self.stop();
                }
            } else if ui.button("Back to launcher").clicked() {
                self.open = false;
                self.values.clear();
                self.example.clear();
            }
        });
        if let Some(message) = &self.error {
            ui.colored_label(egui::Color32::LIGHT_RED, message);
        }
        if let Some(task) = &mut self.task {
            if let Some(label) = task.overlay.status_label() {
                ui.strong(label);
            }
            let (w, h) = *task.canvas.borrow();
            if w > 0 {
                let (area, painter) = ui.allocate_painter(egui::vec2(ui.available_width(), 100.), egui::Sense::hover());
                let size = egui::vec2(w as f32, h as f32);
                let scale = (area.rect.size() / size).min_elem();
                let rect = egui::Rect::from_center_size(area.rect.center(), size * scale);
                painter.rect_filled(rect, 0, egui::Color32::BLACK);
                paint_preview(&painter, rect, size, None, None, &task.overlay.snapshot());
            }
            if task.consent.is_some() {
                ui.label("Review the actions below. Live control uses your current desktop.");
                if ui.button("Allow live control once").clicked() {
                    let _ = task.consent.take().unwrap().send(());
                }
            }
        } else {
            let height = if self.log.is_empty() { ui.available_height() } else { ui.available_height() * 0.55 };
            egui::ScrollArea::vertical().id_salt("procedure-form").max_height(height).show(ui, |ui| {
                match self.form(ui, live, privacy) {
                    Ok(slot) => started = slot,
                    Err(e) => self.error = Some(e.to_string()),
                }
            });
        }
        egui::ScrollArea::vertical().id_salt("procedure-results").stick_to_bottom(true).show(ui, |ui| {
            for line in &self.log {
                ui.label(line);
            }
        });
        started
    }

    fn form(
        &mut self,
        ui: &mut egui::Ui,
        live: bool,
        privacy: impl FnOnce() -> Result<PrivacyOptions>,
    ) -> Result<Option<LauncherSlot>> {
        let mut load = false;
        let mut save = false;
        ui.horizontal(|ui| {
            ui.label("File");
            ui.text_edit_singleline(&mut self.path);
            load = ui.button("Open").clicked();
            save =
                ui.button(if self.verified.is_some() { "Save verified copy" } else { "Save as procedure" }).clicked();
        });
        if load {
            self.edit(&Procedure::open(self.path.as_ref())?)?;
        }
        if save {
            self.save()?;
            self.error = None;
            self.log.push("Saved to new file".into());
        }
        let Some(procedure) = &self.reviewed else {
            if !self.example_session.is_empty() {
                ui.label(format!("Example session UUID {}", self.example_session));
            }
            ui.label("Edit draft JSON. Keep private values out of this file.");
            egui::ScrollArea::both().id_salt("editor").max_height(150.).show(ui, |ui| {
                ui.add(egui::TextEdit::multiline(&mut self.editor).code_editor());
            });
            if ui.button("Review edited draft and bind inputs").clicked() {
                self.review()?;
            }
            return Ok(None);
        };
        if ui.button("Edit draft").clicked() {
            self.reviewed = None;
            self.verified = None;
            self.values.clear();
            self.example.clear();
            self.log.clear();
            return Ok(None);
        }
        ui.horizontal(|ui| {
            ui.label("Trusted local UI observer port");
            ui.text_edit_singleline(&mut self.observer);
        });
        ui.horizontal(|ui| {
            ui.label("Application/window/ancestor");
            ui.text_edit_singleline(&mut self.scope);
        });
        let field = |ui: &mut egui::Ui, values: &mut Bindings| {
            for input in procedure.inputs() {
                ui.horizontal(|ui| {
                    ui.label(&input.name);
                    ui.add(
                        egui::TextEdit::singleline(values.entry(input.name.clone()).or_default())
                            .password(input.private),
                    );
                });
            }
        };
        field(ui, &mut self.values);
        let mut mode = None;
        ui.horizontal(|ui| {
            if ui.button("Teach").clicked() {
                mode = Some(Mode::Teach);
            }
            if ui.button("Verify").clicked() {
                mode = Some(Mode::Verify);
            }
            if ui.button("Dry run").clicked() {
                mode = Some(Mode::DryRun);
            }
            if ui.add_enabled(live, egui::Button::new("Preview live run")).clicked() {
                mode = Some(Mode::Run);
            }
        });
        let mut validate = false;
        ui.collapsing("Author validation", |ui| {
            if procedure.inputs().is_empty() {
                ui.label("Original session UUID");
                ui.text_edit_singleline(&mut self.example_session);
            } else {
                ui.label("Original example inputs (fresh inputs above)");
                field(ui, &mut self.example);
            }
            validate = ui.button("I reviewed the steps. Validate by teaching").clicked();
        });
        if validate {
            mode = Some(Mode::Validate {
                example: self.example.clone(),
                example_session: if procedure.inputs().is_empty() { Some(self.example_session.parse()?) } else { None },
            });
        }
        if let Some(mode) = mode {
            return Ok(Some(self.start(mode, live, privacy()?)?));
        }
        Ok(None)
    }
}

impl Drop for Panel {
    fn drop(&mut self) {
        self.stop();
        self.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn live_control_is_locked_in_dry_run_and_stop_revokes_each_new_preview() {
        let draft = json!({
            "version":1,"status":"verified","inputs":[{"name":"location","private":true}],
            "steps":[{"action":{"kind":"type","input":"location"},"target":{"role":"textbox","name":"File"},
                "expected":{"kind":"file_exists","input":"location"},"explanation":"Enter destination"}],
            "checks":[{"kind":"file_exists","input":"location"}]
        });
        let mut panel = Panel::default();
        panel.edit(&Procedure::load(draft.to_string().as_bytes()).unwrap()).unwrap();
        assert!(panel.task.is_none());
        panel.review().unwrap();
        panel.values.insert("location".into(), "private-location".into());
        panel.observer = "1".into();
        panel.scope = "orders/main/export".into();
        let privacy = PrivacyOptions {
            preferences: Some(crate::preferences::Preferences::default()),
            ..PrivacyOptions::default()
        };
        assert!(panel.start(Mode::Run, false, privacy.clone()).is_err());
        let dir = tempfile::tempdir().unwrap();
        panel.path = dir.path().join("copy.json").to_str().unwrap().into();
        panel.save().unwrap();
        let saved = std::fs::read_to_string(&panel.path).unwrap();
        assert!(!saved.contains("verified") && !saved.contains("private-location"));
        for _ in 0..2 {
            panel.start(Mode::Run, true, privacy.clone()).unwrap();
            let task = panel.task.as_mut().unwrap();
            let Some(Update::Line(line)) = task.updates.recv().await else { panic!() };
            assert!(line.contains("Type input location") && !line.contains("private-location"));
            assert!(
                matches!(task.updates.recv().await, Some(Update::Line(line)) if line.contains("orders/main/export"))
            );
            let Some(Update::Consent(permit)) = task.updates.recv().await else { panic!() };
            panel.stop();
            panel.join();
            assert!(permit.send(()).is_err());
            assert!(panel.error.as_deref().unwrap().contains("cancelled"));
        }
    }

    #[test]
    fn launcher_procedure_privacy_propagates_cli_curtain_and_masks_without_lens() {
        use clap::Parser;
        let crate::Commands::Gui(args) = crate::Cli::try_parse_from([
            "opendyv",
            "gui",
            "--deny-app",
            "org.example.Vault",
            "--mask-region",
            "0.5,0,0.5,1",
            "--app-lens",
            "org.example.Editor",
        ])
        .unwrap()
        .command
        else {
            unreachable!()
        };
        let session = crate::gui::session::Session::new(args.into());
        let privacy = session.procedure_privacy().unwrap();
        assert!(privacy.lens.is_none(), "procedure privacy must not inherit a video-only lens");
        assert!(privacy.launcher_policy.is_none());
        assert!(privacy.launcher_curtain.as_ref().is_some_and(|c| Arc::ptr_eq(c, &session.curtain)));
        assert!(privacy.launcher_masks.is_some());
        assert!(!privacy.cli.restrictions.is_empty());
    }
}
