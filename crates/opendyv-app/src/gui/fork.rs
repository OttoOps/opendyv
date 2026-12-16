use std::collections::HashMap;
use std::path::PathBuf;
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use eframe::egui;
use tokio::sync::mpsc;
use uuid::Uuid;

use super::ghost_image;
use crate::fork::cli::{create_storage, default_storage};
use crate::fork::control::{Closing, Command, Event, Outcome, Prepare, Row, Setup, State, View, drive};
use crate::fork::ghost::{GhostRunner, preflight};
use crate::fork::manager::BranchRunner;
use crate::runner::RunOptions;

const THUMBNAIL: usize = 160;
const STOP_WAIT: Duration = Duration::from_secs(30);
const DEFAULT_SIZE: (u32, u32) = (1280, 800);

struct Task {
    commands: mpsc::UnboundedSender<Command>,
    events: mpsc::UnboundedReceiver<Event>,
    thread: thread::JoinHandle<()>,
    dry_run: bool,
}

pub(super) struct Panel {
    pub open: bool,
    pub workspace: String,
    pub storage: String,
    pub launch: String,
    pub max_concurrent: usize,
    pub name: String,
    pub instruction: String,
    follow_ups: HashMap<Uuid, String>,
    destinations: HashMap<Uuid, String>,
    view: View,
    task: Option<Task>,
    textures: HashMap<Uuid, (Uuid, egui::TextureHandle)>,
    error: Option<String>,
}

impl Default for Panel {
    fn default() -> Self {
        Self {
            open: false,
            workspace: String::new(),
            storage: String::new(),
            launch: String::new(),
            max_concurrent: 2,
            name: String::new(),
            instruction: String::new(),
            follow_ups: HashMap::new(),
            destinations: HashMap::new(),
            view: View::default(),
            task: None,
            textures: HashMap::new(),
            error: None,
        }
    }
}

fn bytes(size: u64) -> String {
    match size {
        0..1024 => format!("{size} B"),
        1024..1_048_576 => format!("{:.1} KiB", size as f64 / 1024.0),
        _ => format!("{:.1} MiB", size as f64 / 1_048_576.0),
    }
}

impl Panel {
    pub fn running(&self) -> bool {
        self.task.is_some()
    }

    pub fn setup(&self, dry_run: bool) -> Result<Setup> {
        let workspace = self.workspace.trim();
        ensure!(!workspace.is_empty(), "Choose the saved workspace folder to fork");
        let storage = match self.storage.trim() {
            "" => default_storage()?,
            storage => PathBuf::from(storage),
        };
        Ok(Setup { workspace: workspace.into(), storage, max_concurrent: self.max_concurrent.clamp(1, 16), dry_run })
    }

    fn launch(&self) -> Result<Vec<Box<[String]>>> {
        match self.launch.trim() {
            "" => Ok(Vec::new()),
            launch => Ok(vec![crate::parse_launch(launch).map_err(anyhow::Error::msg).context("App launch command")?]),
        }
    }

    pub fn start(&mut self, ctx: &egui::Context, session: &RunOptions, dry_run: bool) -> Result<()> {
        let setup = self.setup(dry_run)?;
        let size = session.ghost.as_ref().map_or(DEFAULT_SIZE, |ghost| ghost.size);
        let runner = GhostRunner::new(session.clone(), size, self.launch()?);
        let (workspace, storage) = (setup.workspace.clone(), setup.storage.clone());
        let prepare: Prepare = Box::new(move || {
            create_storage(&workspace, &storage)?;
            preflight()
        });
        self.start_with(ctx, setup, runner, prepare)
    }

    pub fn start_with<R>(&mut self, ctx: &egui::Context, setup: Setup, runner: R, prepare: Prepare) -> Result<()>
    where
        R: BranchRunner,
        R::Guard: Send + Sync + 'static,
    {
        ensure!(self.task.is_none(), "A fork is already running");
        let (commands, received) = mpsc::unbounded_channel();
        let (sender, events) = mpsc::unbounded_channel();
        let repaint = ctx.clone();
        let runtime = tokio::runtime::Handle::current();
        let dry_run = setup.dry_run;
        let thread = thread::Builder::new().name("opendyv-fork".into()).spawn(move || {
            runtime.block_on(drive(setup, runner, None, prepare, received, move |event| {
                let _ = sender.send(event);
                repaint.request_repaint();
            }));
        })?;
        self.view = View::default();
        self.textures.clear();
        self.follow_ups.clear();
        self.destinations.clear();
        self.error = None;
        self.task = Some(Task { commands, events, thread, dry_run });
        Ok(())
    }

    pub fn poll(&mut self, ctx: &egui::Context) {
        if self.open && self.task.is_some() && ctx.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.send(Command::Stop);
        }
        let Some(task) = &mut self.task else { return };
        while let Ok(event) = task.events.try_recv() {
            self.view.apply(event);
        }
        if self.view.closed.is_some() && task.thread.is_finished() {
            let task = self.task.take().expect("checked above");
            if task.thread.join().is_err() {
                self.error = Some("Fork worker stopped unexpectedly".into());
            }
        }
    }

    fn send(&mut self, command: Command) {
        self.view.rejected = None;
        self.error = match &self.task {
            Some(task) => task.commands.send(command).err().map(|_| "The fork has already closed".into()),
            None => Some("Checkpoint a workspace first".into()),
        };
    }

    pub fn add_branch(&mut self) {
        let (name, instruction) = (self.name.trim().to_owned(), self.instruction.trim().to_owned());
        if name.is_empty() || instruction.is_empty() {
            self.error = Some("Give the branch a name and an instruction".into());
            return;
        }
        self.send(Command::Branch { name, instruction, endpoint: None });
        if self.error.is_none() {
            self.name.clear();
            self.instruction.clear();
        }
    }

    pub fn cancel(&mut self, id: Uuid) {
        self.send(Command::Cancel(id.to_string()));
    }

    pub fn approve(&mut self, id: Uuid, review: Uuid) {
        self.send(Command::Approve { branch: id.to_string(), review });
    }

    pub fn continue_branch(&mut self, id: Uuid, instruction: String) {
        if instruction.trim().is_empty() {
            self.error = Some("Write a follow-up instruction".into());
            return;
        }
        self.follow_ups.remove(&id);
        self.send(Command::Continue { branch: id.to_string(), instruction });
    }

    pub fn keep(&mut self, id: Uuid, review: Uuid, destination: &str) {
        if destination.trim().is_empty() {
            self.error = Some("Choose a new destination folder".into());
            return;
        }
        let destination = PathBuf::from(destination.trim());
        self.send(Command::Keep { branch: id.to_string(), review, destination });
    }

    pub fn discard_all(&mut self) {
        self.send(Command::Discard);
    }

    pub fn stop_all(&mut self) {
        self.send(Command::Stop);
    }

    pub fn stop(&mut self) {
        let Some(task) = self.task.take() else { return };
        let _ = task.commands.send(Command::Stop);
        drop(task.commands);
        let deadline = Instant::now() + STOP_WAIT;
        while !task.thread.is_finished() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(20));
        }
        if task.thread.is_finished() {
            let _ = task.thread.join();
        } else {
            tracing::warn!("fork branches did not stop within {STOP_WAIT:?}");
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, dry_run: bool, session: &RunOptions) {
        ui.horizontal(|ui| {
            ui.heading("Fork a workspace");
            if ui.button("Back").clicked() {
                self.open = false;
            }
        });
        let live = self.task.as_ref().map_or(!dry_run, |task| !task.dry_run);
        let (mode, color) = if live {
            ("LIVE CONTROL IN EACH BRANCH GHOST", egui::Color32::LIGHT_RED)
        } else {
            ("DRY RUN: NO INPUT", egui::Color32::LIGHT_BLUE)
        };
        ui.colored_label(color, egui::RichText::new(mode).strong());
        if self.task.is_none() {
            self.setup_form(ui, dry_run, session);
        } else {
            self.session(ui);
        }
        if let Some(error) = self.error.as_ref().or(self.view.rejected.as_ref()) {
            ui.colored_label(egui::Color32::LIGHT_RED, error);
        }
    }

    fn setup_form(&mut self, ui: &mut egui::Ui, dry_run: bool, session: &RunOptions) {
        if let Some(closing) = &self.view.closed {
            let (text, color) = match (closing, &self.view.kept) {
                (Closing::Kept, Some((name, destination))) => {
                    (format!("Kept {name:?} at {}", destination.display()), egui::Color32::LIGHT_GREEN)
                }
                (Closing::Failed(error), Some((name, destination))) => (
                    format!("Kept {name:?} at {}, but cleanup failed: {error}", destination.display()),
                    egui::Color32::LIGHT_RED,
                ),
                (Closing::Failed(error), None) => (format!("Fork refused: {error}"), egui::Color32::LIGHT_RED),
                (Closing::Discarded, _) => {
                    ("Discarded every branch. Nothing was exported.".into(), ui.visuals().text_color())
                }
                _ => ("Stopped every branch. Nothing was exported.".into(), ui.visuals().text_color()),
            };
            ui.colored_label(color, text);
        }
        ui.small("Save and close your documents first. Each branch edits a private copy in a confined ghost desktop.");
        ui.horizontal_wrapped(|ui| {
            ui.small("Each branch shares its ghost desktop with its own session. Audio stays off.");
            ui.hyperlink_to("Privacy", "https://ottoops.com/opendyv/privacy.html");
        });
        egui::Grid::new("fork_setup").num_columns(2).show(ui, |ui| {
            ui.label("Workspace");
            ui.add(egui::TextEdit::singleline(&mut self.workspace).hint_text("Folder to fork (never written)"));
            ui.end_row();
            ui.label("Storage");
            ui.add(egui::TextEdit::singleline(&mut self.storage).hint_text("Default: ~/.local/state/opendyv/fork"));
            ui.end_row();
            ui.label("App launch");
            ui.add(
                egui::TextEdit::singleline(&mut self.launch).hint_text("Optional, e.g. firefox {workspace}/index.html"),
            );
            ui.end_row();
            ui.label("Parallel branches");
            ui.add(egui::DragValue::new(&mut self.max_concurrent).range(1..=16));
            ui.end_row();
        });
        if ui.button("Checkpoint").clicked() {
            self.error = self.start(ui.ctx(), session, dry_run).err().map(|error| format!("{error:#}"));
        }
    }

    fn session(&mut self, ui: &mut egui::Ui) {
        match &self.view.summary {
            Some(summary) => {
                let header = format!(
                    "Checkpoint: {} files, {} folders, {}",
                    summary.files.len(),
                    summary.directories,
                    bytes(summary.bytes)
                );
                egui::CollapsingHeader::new(header).id_salt("fork_checkpoint").show(ui, |ui| {
                    ui.small(format!("From {}", summary.source.display()));
                    let height = ui.text_style_height(&egui::TextStyle::Monospace);
                    egui::ScrollArea::vertical().id_salt("fork_files").max_height(96.0).show_rows(
                        ui,
                        height,
                        summary.files.len(),
                        |ui, rows| {
                            for file in &summary.files[rows] {
                                let line = format!("{}  {}  {}", &file.sha256[..12], bytes(file.size), file.path);
                                ui.label(egui::RichText::new(line).monospace().size(11.0));
                            }
                        },
                    );
                });
            }
            None => {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Taking the checkpoint");
                });
                return;
            }
        }
        ui.horizontal(|ui| {
            ui.add(egui::TextEdit::singleline(&mut self.name).hint_text("Branch name").desired_width(110.0));
            ui.add(
                egui::TextEdit::singleline(&mut self.instruction)
                    .hint_text("Instruction for this branch")
                    .desired_width(ui.available_width() - 90.0),
            );
            if ui.button("Add branch").clicked() {
                self.add_branch();
            }
        });
        ui.horizontal(|ui| {
            let stop = egui::Button::new(egui::RichText::new("Stop all (Esc)").strong().color(egui::Color32::WHITE))
                .fill(egui::Color32::from_rgb(172, 35, 42));
            if ui.add(stop).clicked() {
                self.stop_all();
            }
            if ui.button("Discard all").on_hover_text("Stop every branch and export nothing").clicked() {
                self.discard_all();
            }
        });
        let pending: Vec<Row> = self.view.pending().cloned().collect();
        let completed: Vec<(Row, Outcome)> =
            self.view.completed().map(|(row, outcome)| (row.clone(), outcome.clone())).collect();
        let unsuccessful: Vec<Row> = self.view.unsuccessful().cloned().collect();
        egui::ScrollArea::vertical().id_salt("fork_branches").show(ui, |ui| {
            if !pending.is_empty() {
                ui.strong("In progress");
                for row in &pending {
                    ui.horizontal(|ui| {
                        ui.label(format!("{} ({})", row.name, row.state.label()));
                        ui.small(&row.instruction);
                        if ui.small_button("Cancel").clicked() {
                            self.cancel(row.id);
                        }
                    });
                }
            }
            if !completed.is_empty() {
                ui.separator();
                ui.strong("Completed");
                for (row, outcome) in &completed {
                    self.completed_row(ui, row, outcome);
                }
            }
            if !unsuccessful.is_empty() {
                ui.separator();
                ui.strong("Failed or cancelled");
                for row in &unsuccessful {
                    let detail = match &row.state {
                        State::Failed(error) => format!("{}: failed: {error}", row.name),
                        _ => format!("{}: cancelled", row.name),
                    };
                    ui.colored_label(egui::Color32::from_rgb(230, 160, 90), detail);
                }
            }
        });
    }

    fn thumbnail(&mut self, ctx: &egui::Context, row: &Row, outcome: &Outcome) -> Option<egui::TextureId> {
        let frame = outcome.frame.as_ref()?;
        if let Some((review, texture)) = self.textures.get(&row.id)
            && *review == outcome.review
        {
            return Some(texture.id());
        }
        let image = ghost_image(frame, THUMBNAIL);
        let texture = ctx.load_texture(format!("fork-{}", row.id), image, egui::TextureOptions::LINEAR);
        let id = texture.id();
        self.textures.insert(row.id, (outcome.review, texture));
        Some(id)
    }

    fn completed_row(&mut self, ui: &mut egui::Ui, row: &Row, outcome: &Outcome) {
        let thumbnail = self.thumbnail(ui.ctx(), row, outcome);
        ui.push_id(row.id, |ui| {
            ui.horizontal(|ui| {
                if let Some(texture) = thumbnail {
                    ui.image((texture, egui::vec2(THUMBNAIL as f32, THUMBNAIL as f32 * 0.625)));
                }
                ui.vertical(|ui| {
                    ui.strong(&row.name);
                    ui.small(&row.instruction);
                    let changed = format!("{} changed files", outcome.changes.len());
                    egui::CollapsingHeader::new(changed).id_salt("changes").show(ui, |ui| {
                        for change in &outcome.changes {
                            ui.label(format!("{} {}", change.kind, change.path));
                            if let Some(diff) = &change.diff {
                                ui.label(egui::RichText::new(diff).monospace().size(11.0));
                            }
                        }
                    });
                    ui.horizontal(|ui| {
                        if outcome.approved {
                            ui.colored_label(egui::Color32::LIGHT_GREEN, "Approved");
                        } else if ui.button("Approve").on_hover_text("Approve this preview for export").clicked() {
                            self.approve(row.id, outcome.review);
                        }
                    });
                    ui.horizontal(|ui| {
                        let follow_up = self.follow_ups.entry(row.id).or_default();
                        ui.add(egui::TextEdit::singleline(follow_up).hint_text("Follow-up instruction"));
                        if ui.button("Continue").on_hover_text("Run again; approve the new preview").clicked() {
                            let instruction = std::mem::take(follow_up);
                            self.continue_branch(row.id, instruction);
                        }
                    });
                    ui.horizontal(|ui| {
                        let destination = self.destinations.entry(row.id).or_default();
                        ui.add(egui::TextEdit::singleline(destination).hint_text("New folder to export to"));
                        let destination = destination.clone();
                        let keep = ui
                            .add_enabled(outcome.approved, egui::Button::new("Keep this one"))
                            .on_disabled_hover_text("Approve the current preview first");
                        if keep.clicked() {
                            self.keep(row.id, outcome.review, &destination);
                        }
                    });
                });
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::fork::testing::{Edit, Fixture};

    fn options() -> RunOptions {
        let argv = ["opendyv", "gui", "--dry-run", "--no-video", "--no-audio"];
        let crate::Commands::Gui(args) = <crate::Cli as clap::Parser>::try_parse_from(argv).unwrap().command else {
            unreachable!()
        };
        args.into()
    }

    async fn until(ctx: &egui::Context, panel: &mut Panel, mut done: impl FnMut(&Panel) -> bool) {
        let options = options();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                panel.poll(ctx);
                ctx.run_ui(Default::default(), |ui| panel.show(ui, false, &options)).textures_delta.clear();
                if done(panel) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("fork panel test timed out");
    }

    fn outcome<'a>(panel: &'a Panel, name: &str) -> &'a Outcome {
        panel.view.completed().find(|(row, _)| row.name == name).map(|(_, outcome)| outcome).unwrap()
    }

    fn id(panel: &Panel, name: &str) -> Uuid {
        panel.view.rows.iter().find(|row| row.name == name).unwrap().id
    }

    async fn branch(fixture: &mut Fixture, panel: &mut Panel, name: &str, instruction: &str) -> Edit {
        panel.name = name.into();
        panel.instruction = instruction.into();
        panel.add_branch();
        assert!(panel.error.is_none() && panel.name.is_empty());
        fixture.edit().await
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn panel_shows_the_checkpoint_and_binds_reverse_completions_to_their_rows() {
        let ctx = egui::Context::default();
        let mut fixture = Fixture::new().unwrap();
        let mut panel = Panel { open: true, ..Default::default() };
        panel.start_with(&ctx, fixture.setup(3, false), fixture.runner(), Box::new(|| Ok(()))).unwrap();
        until(&ctx, &mut panel, |panel| panel.view.summary.is_some()).await;
        let summary = panel.view.summary.as_ref().unwrap();
        assert_eq!((summary.files.len(), summary.bytes), (1, 8));
        assert_eq!(summary.files[0].path, "draft");
        let first = branch(&mut fixture, &mut panel, "compact", "short").await;
        let second = branch(&mut fixture, &mut panel, "columns", "two").await;
        let third = branch(&mut fixture, &mut panel, "large", "tall").await;
        third.finish();
        until(&ctx, &mut panel, |panel| panel.view.completed().count() == 1).await;
        second.finish.send(Err(anyhow::anyhow!("no app window"))).unwrap();
        first.finish();
        until(&ctx, &mut panel, |panel| panel.view.completed().count() == 2).await;
        until(&ctx, &mut panel, |panel| panel.view.unsuccessful().count() == 1).await;
        assert!(outcome(&panel, "compact").changes[0].diff.as_ref().unwrap().contains("+short"));
        assert!(outcome(&panel, "large").changes[0].diff.as_ref().unwrap().contains("+tall"));
        let failed = panel.view.unsuccessful().next().unwrap();
        assert!(matches!(&failed.state, State::Failed(error) if error.contains("no app window")));
        assert_eq!(failed.name, "columns");
        let (large, review) = (id(&panel, "large"), outcome(&panel, "large").review);
        let destination = fixture.base().join("kept");
        panel.keep(large, review, destination.to_str().unwrap());
        until(&ctx, &mut panel, |panel| panel.view.rejected.is_some()).await;
        panel.approve(large, review);
        until(&ctx, &mut panel, |panel| outcome(panel, "large").approved).await;
        assert!(!outcome(&panel, "compact").approved);
        panel.keep(large, review, destination.to_str().unwrap());
        until(&ctx, &mut panel, |panel| !panel.running()).await;
        assert_eq!(panel.view.closed, Some(Closing::Kept));
        assert_eq!(fs::read_to_string(destination.join("draft")).unwrap(), "tall");
        fixture.clean(3).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn escape_stops_the_fork_only_while_its_panel_is_open() {
        let ctx = egui::Context::default();
        let mut fixture = Fixture::new().unwrap();
        let mut panel = Panel::default();
        panel.start_with(&ctx, fixture.setup(1, true), fixture.runner(), Box::new(|| Ok(()))).unwrap();
        let edit = branch(&mut fixture, &mut panel, "draft", "one").await;
        let escape = || egui::RawInput {
            events: vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            ..Default::default()
        };
        ctx.run_ui(escape(), |ui| panel.poll(ui.ctx())).textures_delta.clear();
        until(&ctx, &mut panel, |panel| panel.view.pending().count() == 1).await;
        assert!(panel.running() && !edit.finish.is_closed());
        panel.open = true;
        ctx.run_ui(escape(), |ui| panel.poll(ui.ctx())).textures_delta.clear();
        until(&ctx, &mut panel, |panel| !panel.running()).await;
        assert_eq!(panel.view.closed, Some(Closing::Stopped));
        fixture.clean(0).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn continuing_a_reviewed_branch_needs_a_fresh_approval() {
        let ctx = egui::Context::default();
        let mut fixture = Fixture::new().unwrap();
        let mut panel = Panel::default();
        panel.start_with(&ctx, fixture.setup(1, true), fixture.runner(), Box::new(|| Ok(()))).unwrap();
        branch(&mut fixture, &mut panel, "draft", "one").await.finish();
        until(&ctx, &mut panel, |panel| panel.view.completed().count() == 1).await;
        let (draft, review) = (id(&panel, "draft"), outcome(&panel, "draft").review);
        panel.approve(draft, review);
        until(&ctx, &mut panel, |panel| outcome(panel, "draft").approved).await;
        panel.continue_branch(draft, "two".into());
        let edit = fixture.edit().await;
        assert!(!edit.live);
        edit.finish();
        until(&ctx, &mut panel, |panel| panel.view.completed().any(|(_, outcome)| outcome.review != review)).await;
        assert!(!outcome(&panel, "draft").approved);
        panel.approve(draft, review);
        until(&ctx, &mut panel, |panel| panel.view.rejected.as_deref().is_some_and(|e| e.contains("stale"))).await;
        panel.discard_all();
        until(&ctx, &mut panel, |panel| !panel.running()).await;
        assert_eq!(panel.view.closed, Some(Closing::Discarded));
        assert_eq!(fs::read_dir(fixture.base()).unwrap().count(), 2);
        assert_eq!(fixture.inputs.opened.load(Ordering::SeqCst), 0);
        fixture.clean(0).unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn stop_all_and_exit_clean_up_running_and_queued_branches() {
        for exit in [false, true] {
            let ctx = egui::Context::default();
            let mut fixture = Fixture::new().unwrap();
            let mut panel = Panel::default();
            panel.start_with(&ctx, fixture.setup(1, false), fixture.runner(), Box::new(|| Ok(()))).unwrap();
            let running = branch(&mut fixture, &mut panel, "running", "one").await;
            panel.name = "queued".into();
            panel.instruction = "two".into();
            panel.add_branch();
            until(&ctx, &mut panel, |panel| panel.view.pending().count() == 2).await;
            if exit {
                panel.stop();
            } else {
                panel.stop_all();
                until(&ctx, &mut panel, |panel| !panel.running()).await;
                assert_eq!(panel.view.closed, Some(Closing::Stopped));
            }
            assert!(!panel.running());
            assert!(running.finish.is_closed());
            fixture.clean(1).unwrap();
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn refusals_are_shown_and_leave_the_form_ready() {
        let ctx = egui::Context::default();
        let fixture = Fixture::new().unwrap();
        fs::write(fixture.source().join("draft.swp"), "").unwrap();
        let mut panel = Panel::default();
        assert!(panel.setup(false).unwrap_err().to_string().contains("workspace"));
        panel.start_with(&ctx, fixture.setup(1, false), fixture.runner(), Box::new(|| Ok(()))).unwrap();
        until(&ctx, &mut panel, |panel| !panel.running()).await;
        assert!(matches!(&panel.view.closed, Some(Closing::Failed(error)) if error.contains("save and close")));
        panel.launch = "\"unclosed".into();
        assert!(panel.launch().is_err());
        panel.launch = "app {workspace}/draft".into();
        assert_eq!(&*panel.launch().unwrap()[0], ["app", "{workspace}/draft"]);
    }
}
