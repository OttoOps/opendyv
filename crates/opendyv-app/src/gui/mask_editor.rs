use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, mpsc};
use std::thread;
use std::time::Duration;

use eframe::egui::{self, Color32, Pos2, Rect, Stroke, Vec2, pos2, vec2};
use opendyv_auth::sanitize_diagnostic_text;
use opendyv_platform::{
    CaptureTarget, DisplayInfo, DisplayStill, NormalizedRect, PolicyEdit, PolicyLock, PrivacyPolicyState,
    PrivacyProfile, RegionKind, RegionMask, RevealTarget, RuleScope, capture_still, paint_region_preview,
    same_session_display,
};

use super::preferences::{Access, Panel, Policy, Reveals};

mod screen;
use crate::preferences::{CliPrivacy, ProfileEdit};

const MIN_DRAG: f32 = 8.0;
const GRIP: f32 = 6.0;
const STILL_SIDE: u32 = 1280;
const UNDO_LIMIT: usize = 64;
const WIDE: Vec2 = vec2(16.0, 9.0);
const BACKDROP: Color32 = Color32::from_rgb(10, 13, 19);
const EXCLUDE: Color32 = Color32::from_rgb(235, 87, 87);
const SPOTLIGHT: Color32 = Color32::from_rgb(86, 204, 150);
const OFF: Color32 = Color32::from_rgb(140, 146, 160);
const SHARING_HIDES: &str = "Your screen is shared, so the snapshot stays hidden until the session stops sharing it.";
const OTHER_DISPLAY: &str = "The session captures another display than the snapshot. Take a new snapshot.";

/// What the launcher knows about the session the mask editor sits beside.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Launcher {
    /// A running session captures this desktop, launcher included.
    pub sharing: bool,
    pub ghost: bool,
    pub dry_run: bool,
    /// The launcher's curtain is up, so a session it starts sends nothing of the screen.
    pub curtain: bool,
    /// The size of the display the session captures.
    pub display: Option<Vec2>,
}

#[derive(Debug, Clone, PartialEq)]
struct MaskEdit {
    saved: bool,
    edit: PolicyEdit,
}

impl MaskEdit {
    fn on(region: &RegionMask, edit: PolicyEdit) -> Self {
        Self { saved: region.scope == RuleScope::Persistent, edit }
    }

    fn profile(&self) -> ProfileEdit {
        if self.saved { ProfileEdit::Policy(self.edit.clone()) } else { ProfileEdit::Session(self.edit.clone()) }
    }
}

/// Edits applied together, each with the edit that undoes it, or `None` when it cannot be undone.
type Step = Vec<(MaskEdit, Option<MaskEdit>)>;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Grip {
    left: bool,
    right: bool,
    top: bool,
    bottom: bool,
}

impl Grip {
    fn moves(self) -> bool {
        self == Self::default()
    }
}

#[derive(Debug, Clone, PartialEq)]
enum Gesture {
    Draw,
    Edit(RegionMask, Grip),
}

#[derive(Debug, Clone, PartialEq)]
struct Drag {
    gesture: Gesture,
    from: Pos2,
    to: Pos2,
}

struct Still {
    picture: DisplayStill,
    texture: egui::TextureHandle,
    model: Option<(Arc<PrivacyPolicyState>, Result<egui::TextureHandle, String>)>,
}

#[derive(Default)]
enum Snapshot {
    #[default]
    None,
    Taking(mpsc::Receiver<Result<DisplayStill, String>>, Arc<AtomicBool>),
    Ready(Box<Still>),
    Failed(String),
}

impl Drop for Snapshot {
    fn drop(&mut self) {
        if let Self::Taking(_, cancel) = self {
            cancel.store(true, Ordering::Release);
        }
    }
}

impl Snapshot {
    fn still(&self) -> Option<&Still> {
        match self {
            Self::Ready(still) => Some(still),
            _ => None,
        }
    }
}

/// Draws region masks over a still picture of the display. Every edit goes to the same policy
/// Preferences edits, so a session masks the next frame behind a keyframe and refuses input there.
#[derive(Default)]
pub(super) struct MaskEditor {
    pub open: bool,
    spotlight: bool,
    save: bool,
    model_view: bool,
    drag: Option<Drag>,
    selected: Option<String>,
    menu: Option<String>,
    reveal: Option<ProfileEdit>,
    name: String,
    undo: Vec<(PrivacyProfile, Step)>,
    saved_ids: Vec<String>,
    snapshot: Snapshot,
    error: Option<String>,
    screen: screen::ScreenTools,
}

impl MaskEditor {
    pub fn show(&mut self, ctx: &egui::Context, panel: &mut Panel, cli: &CliPrivacy, launcher: Launcher) {
        let mut bounds = ctx.content_rect();
        bounds.min.y += 46.0;
        let mut open = self.open;
        egui::Window::new("Mask zones")
            .open(&mut open)
            .collapsible(false)
            .constrain_to(bounds)
            .default_width(470.0)
            .default_height(380.0)
            .max_height(bounds.height() - 50.0)
            .show(ctx, |ui| {
                egui::ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                    self.ui(ui, panel, cli, launcher);
                });
            });
        if !open {
            self.close();
        }
    }

    fn close(&mut self) {
        self.open = false;
        self.drag = None;
        self.snapshot = Snapshot::None;
        self.screen.cancel();
    }

    /// Keeps the on-screen zone outline open while it is on, whether or not the editor is.
    pub fn keep_border(&mut self, ctx: &egui::Context, panel: &mut Panel, cli: &CliPrivacy, launcher: Launcher) {
        if !self.screen.wants_border() {
            return;
        }
        if !launcher.ghost {
            self.screen.check(ctx, panel.session_display(), launcher.dry_run);
        }
        let handle = match panel.policy(cli) {
            Access::Ready(policy) => Some(policy.handle().clone()),
            Access::Waiting | Access::Failed => None,
        };
        self.screen.keep_border(handle.as_ref(), launcher.ghost);
    }

    /// Draws the editor and returns where it drew the display, when it could.
    fn ui(&mut self, ui: &mut egui::Ui, panel: &mut Panel, cli: &CliPrivacy, launcher: Launcher) -> Option<Rect> {
        self.poll_snapshot(ui.ctx());
        let session = panel.session_display();
        if let (Some(session), Some(still)) = (&session, self.snapshot.still())
            && !same_session_display(session, &still.picture.display)
        {
            self.snapshot = Snapshot::None;
            self.error = Some(OTHER_DISPLAY.into());
        }
        let mut policy = match panel.policy(cli) {
            Access::Ready(policy) => policy,
            Access::Waiting => {
                ui.label("Waiting for the session privacy policy…");
                ui.ctx().request_repaint_after(Duration::from_millis(100));
                return None;
            }
            Access::Failed => {
                ui.label("Cannot load privacy preferences. Check opendyv doctor and the launch flags.");
                if ui.button("Reload").clicked() {
                    panel.reload();
                }
                return None;
            }
        };
        let state = policy.state();
        if policy.save_failed() {
            ui.colored_label(ui.visuals().error_fg_color, "Save failed. Retry it in Preferences.");
        }
        let display = self
            .snapshot
            .still()
            .map(|still| still.picture.display.name.clone())
            .or_else(|| session.as_ref().map(|session| session.name.clone()));
        let active = state.active_profile();
        self.undo.retain(|(profile, step)| *profile == active && current(&state, step));
        self.saved_ids = policy.saved_region_ids();
        let reveals = policy.reveals();
        if !launcher.ghost {
            self.screen.check(ui.ctx(), session.clone(), launcher.dry_run);
        }
        let mut step = self.toolbar(ui, &state, display.as_deref(), launcher, session);
        let on_screen = self.screen.ui(ui, policy.handle(), self.kind(), launcher.ghost);
        step = step.or_else(|| on_screen.map(|rect| self.new_zone(rect, &state)));
        let undo = self.drag.is_none()
            && ui.memory(|memory| memory.focused().is_none())
            && ui.input(|i| i.modifiers.command && i.key_pressed(egui::Key::Z));
        ui.horizontal_wrapped(|ui| {
            if ui.add_enabled(!self.undo.is_empty(), egui::Button::new("Undo")).clicked() || undo {
                self.undo(&mut policy);
            }
            ui.checkbox(&mut self.model_view, "View as model sees");
        });
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        let hidden = launcher.sharing;
        let (canvas, drawn) = self.canvas(ui, &state, display.as_deref(), launcher, hidden, &reveals);
        step = step.or(drawn);
        step = step.or_else(|| self.details(ui, &state, display.as_deref(), &reveals));
        if let Some(step) = step {
            self.commit(&mut policy, step);
        }
        if let Some(reveal) = self.reveal.take() {
            self.error = policy.apply([(reveal, None)]).err();
            ui.ctx().request_repaint();
        }
        Some(canvas)
    }

    fn toolbar(
        &mut self,
        ui: &mut egui::Ui,
        state: &PrivacyPolicyState,
        display: Option<&str>,
        launcher: Launcher,
        session: Option<DisplayInfo>,
    ) -> Option<Step> {
        let whole = NormalizedRect::new(0.0, 0.0, 1.0, 1.0).expect("the whole display");
        let probe = RegionMask { kind: RegionKind::Spotlight, ..new_region(String::new(), whole) };
        let spotlight_lock = state.spotlight_lock(&probe).is_some();
        if spotlight_lock {
            self.spotlight = false;
        }
        ui.horizontal_wrapped(|ui| {
            ui.label("Draw");
            ui.selectable_value(&mut self.spotlight, false, "Exclude").on_hover_text("Hide the area you draw");
            ui.add_enabled_ui(!spotlight_lock, |ui| {
                ui.selectable_value(&mut self.spotlight, true, "Spotlight")
                    .on_hover_text("Hide everything outside the area you draw")
                    .on_disabled_hover_text("A launch flag sets the spotlight");
            });
            ui.separator();
            ui.label("Keep");
            ui.selectable_value(&mut self.save, false, "Session only")
                .on_hover_text("New zones last until you quit the launcher");
            ui.selectable_value(&mut self.save, true, "Saved").on_hover_text("New zones are saved to Preferences");
        });
        ui.horizontal_wrapped(|ui| {
            let flip = invert(state, display, &self.saved_ids);
            let mut step = None;
            if ui
                .add_enabled(!flip.is_empty(), egui::Button::new("Invert"))
                .on_hover_text("Turn exclusions into spotlights and spotlights into exclusions")
                .clicked()
            {
                step = Some(flip);
            }
            let (text, taking) = match &self.snapshot {
                Snapshot::Taking(..) => ("Taking snapshot…", true),
                Snapshot::Ready(_) => ("Retake snapshot", false),
                _ => ("Take snapshot", false),
            };
            if ui
                .add_enabled(!taking && !launcher.ghost, egui::Button::new(text))
                .on_hover_text("Show a still picture of the display a session captures. It never leaves this computer.")
                .on_disabled_hover_text("A ghost session shows its desktop in the launcher's preview")
                .clicked()
            {
                self.take_snapshot(ui.ctx(), session, launcher.dry_run);
            }
            if matches!(self.snapshot, Snapshot::Ready(_)) && ui.button("Clear snapshot").clicked() {
                self.snapshot = Snapshot::None;
            }
            step
        })
        .inner
    }

    #[allow(clippy::too_many_arguments)]
    fn canvas(
        &mut self,
        ui: &mut egui::Ui,
        state: &Arc<PrivacyPolicyState>,
        display: Option<&str>,
        launcher: Launcher,
        hidden: bool,
        reveals: &Reveals,
    ) -> (Rect, Option<Step>) {
        let size = match self.snapshot.still() {
            Some(still) => vec2(still.picture.width as f32, still.picture.height as f32),
            None => launcher.display.filter(|size| size.min_elem() > 0.0).unwrap_or(WIDE),
        };
        let width = ui.available_width().max(120.0);
        let height = (width * size.y / size.x).clamp(90.0, 360.0);
        let (response, painter) = ui.allocate_painter(vec2(width, height), egui::Sense::click_and_drag());
        let canvas = fit(response.rect, size);
        painter.rect_filled(response.rect, 6, BACKDROP);
        let regions: Vec<&RegionMask> = drawn(state, display).collect();
        let curtained = launcher.curtain || state.curtain_active();
        let picture = self.picture(ui.ctx(), state, hidden || (self.model_view && curtained));
        match picture {
            Some(texture) => {
                painter.image(texture, canvas, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0)), Color32::WHITE);
            }
            None if self.model_view => {
                let shown = |region: &&RegionMask| !reveals.active(&RevealTarget::Region(region.id.clone()));
                paint_model(&painter, canvas, curtained, &regions.iter().copied().filter(shown).collect::<Vec<_>>());
            }
            None => {}
        }
        if !self.model_view || picture.is_none() {
            painter.rect_stroke(canvas, 0, Stroke::new(1.0, Color32::from_gray(70)), egui::StrokeKind::Inside);
        }
        let note = match (&self.snapshot, hidden) {
            (Snapshot::Ready(_), true) => Some(SHARING_HIDES.to_owned()),
            (Snapshot::Failed(error), _) => Some(format!("Cannot take a snapshot: {error}")),
            (Snapshot::Taking(..), _) => Some("Taking a snapshot…".into()),
            (Snapshot::None, _) if launcher.ghost => {
                Some("Drag to draw a mask zone over the ghost desktop layout.".into())
            }
            (Snapshot::None, _) => Some("Drag to draw a mask zone. Take a snapshot to see your screen here.".into()),
            _ => None,
        };
        if let Some(note) = note {
            let galley =
                painter.layout(note, egui::FontId::proportional(12.0), Color32::from_gray(190), canvas.width() - 16.0);
            painter.galley(canvas.left_top() + vec2(8.0, 8.0), galley, Color32::from_gray(190));
        }
        if !self.model_view {
            for region in &regions {
                let selected = self.selected.as_deref() == Some(region.id.as_str());
                let locked = state.is_locked(&PolicyLock::Region(region.id.clone()));
                let revealed = reveals.active(&RevealTarget::Region(region.id.clone()));
                paint_zone(&painter, canvas, region, selected, locked, revealed);
            }
        }
        let step = self.interact(ui, &response, canvas, state, &regions);
        if response.secondary_clicked()
            && let Some(pos) = response.interact_pointer_pos()
        {
            self.menu = zone_at(canvas, &regions, pos).map(|region| region.id.clone());
        }
        if let Some(region) = regions.iter().find(|region| self.menu.as_deref() == Some(region.id.as_str())) {
            response.context_menu(|ui| self.reveal_items(ui, state, region, reveals));
        }
        if let Some(drag) = &self.drag
            && let Some(rect) = drag_rect(drag, canvas)
        {
            let color = if matches!(drag.gesture, Gesture::Draw) { self.tool_color() } else { Color32::WHITE };
            let rect = project(canvas, &rect);
            painter.rect_filled(rect, 0, color.gamma_multiply(0.18));
            painter.rect_stroke(rect, 0, Stroke::new(1.5, color), egui::StrokeKind::Middle);
        }
        (canvas, step)
    }

    fn reveal_items(&mut self, ui: &mut egui::Ui, state: &PrivacyPolicyState, region: &RegionMask, reveals: &Reveals) {
        ui.strong(name(region));
        if hides(region) {
            let edit = reveals.items(ui, state, &RevealTarget::Region(region.id.clone()));
            self.reveal = edit.or(self.reveal.take());
        } else {
            ui.small("Only an enabled Exclude zone hides its area");
        }
    }

    fn kind(&self) -> RegionKind {
        if self.spotlight { RegionKind::Spotlight } else { RegionKind::Exclude }
    }

    /// Adds a zone over `rect` of the kind and keep the toolbar sets, as a drag on the canvas or on
    /// the screen draws it.
    fn new_zone(&self, rect: NormalizedRect, state: &PrivacyPolicyState) -> Step {
        let mut region = new_region(free_id(state, &self.saved_ids), rect);
        region.kind = self.kind();
        if self.save {
            region.scope = RuleScope::Persistent;
        }
        let undo = MaskEdit::on(&region, PolicyEdit::RemoveRegion(region.id.clone()));
        let add = MaskEdit::on(&region, PolicyEdit::AddRegion(region.clone()));
        vec![(add, Some(undo))]
    }

    fn tool_color(&self) -> Color32 {
        if self.spotlight { SPOTLIGHT } else { EXCLUDE }
    }

    fn interact(
        &mut self,
        ui: &egui::Ui,
        response: &egui::Response,
        canvas: Rect,
        state: &PrivacyPolicyState,
        regions: &[&RegionMask],
    ) -> Option<Step> {
        if self.drag.is_some() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
            self.drag = None;
        }
        if response.drag_started_by(egui::PointerButton::Primary)
            && let Some(origin) = ui.input(|i| i.pointer.press_origin())
        {
            let from = to_unit(canvas, origin);
            let editable = |region: &&&RegionMask| {
                region.scope.is_active(std::time::Instant::now())
                    && !state.is_locked(&PolicyLock::Region(region.id.clone()))
            };
            let gesture = regions
                .iter()
                .filter(editable)
                .find(|region| self.selected.as_deref() == Some(region.id.as_str()))
                .and_then(|region| grip(project(canvas, &region.rect), origin).map(|grip| (*region, grip)))
                .map_or(Gesture::Draw, |(region, grip)| Gesture::Edit(region.clone(), grip));
            self.drag = Some(Drag { gesture, from, to: from });
        }
        if let Some(drag) = &mut self.drag
            && let Some(pos) = response.interact_pointer_pos()
        {
            drag.to = to_unit(canvas, pos);
        }
        if response.drag_stopped() {
            let drag = self.drag.take()?;
            return self.finish(drag, canvas, state);
        }
        if response.clicked()
            && let Some(pos) = response.interact_pointer_pos()
        {
            match zone_at(canvas, regions, pos) {
                Some(region) if self.selected.as_deref() != Some(region.id.as_str()) => self.select(region),
                _ => self.selected = None,
            }
        }
        None
    }

    fn finish(&mut self, drag: Drag, canvas: Rect, state: &PrivacyPolicyState) -> Option<Step> {
        let rect = drag_rect(&drag, canvas)?;
        match drag.gesture {
            Gesture::Draw => {
                let size = project(canvas, &rect).size();
                if size.x < MIN_DRAG || size.y < MIN_DRAG {
                    return None;
                }
                Some(self.new_zone(rect, state))
            }
            Gesture::Edit(region, _) if region.rect == rect => None,
            Gesture::Edit(region, _) => Some(update(&region, RegionMask { rect, ..region.clone() })),
        }
    }

    fn details(
        &mut self,
        ui: &mut egui::Ui,
        state: &PrivacyPolicyState,
        display: Option<&str>,
        reveals: &Reveals,
    ) -> Option<Step> {
        let mut step = None;
        ui.separator();
        let regions = &state.policy().regions;
        if regions.is_empty() {
            ui.small("No mask zones yet.");
        }
        ui.horizontal_wrapped(|ui| {
            for region in regions {
                let selected = self.selected.as_deref() == Some(region.id.as_str());
                let mut text = format!("{} · {}", name(region), kind_name(region.kind));
                if let Some(other) = region.display.as_deref().filter(|other| display != Some(*other)) {
                    text.push_str(&format!(" · {other}"));
                }
                let label = ui.selectable_label(selected, text);
                label.context_menu(|ui| self.reveal_items(ui, state, region, reveals));
                if label.clicked() {
                    self.select(region);
                }
            }
        });
        let Some(region) = self.selected.as_ref().and_then(|id| regions.iter().find(|r| &r.id == id)) else {
            self.selected = None;
            return None;
        };
        let locked = state.is_locked(&PolicyLock::Region(region.id.clone()));
        let active = region.scope.is_active(std::time::Instant::now());
        ui.separator();
        ui.horizontal_wrapped(|ui| {
            ui.strong(name(region));
            ui.label(format!(
                "{} · {}",
                kind_name(region.kind),
                if region.scope == RuleScope::Persistent { "Saved" } else { "Session only" }
            ));
            if locked {
                ui.small(super::preferences::LOCK);
            }
        });
        ui.add_enabled_ui(!locked && active, |ui| {
            ui.horizontal_wrapped(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.name)
                        .hint_text("Label shown on the mask")
                        .desired_width(180.0),
                );
                if ui.add_enabled(self.name != region.label, egui::Button::new("Rename")).clicked() {
                    step = Some(update(region, RegionMask { label: self.name.trim().to_owned(), ..region.clone() }));
                }
            });
        });
        ui.horizontal_wrapped(|ui| {
            let mut enabled = region.enabled;
            let enable_locked = !enabled && state.spotlight_lock(region).is_some();
            if ui
                .add_enabled(!locked && !enable_locked && active, egui::Checkbox::new(&mut enabled, "Enabled"))
                .changed()
            {
                step = Some(update(region, RegionMask { enabled, ..region.clone() }));
            }
            if region.scope != RuleScope::Persistent
                && ui
                    .add_enabled(!locked && active, egui::Button::new("Save to Preferences"))
                    .on_hover_text("Keep this zone for every session")
                    .clicked()
            {
                step = Some(vec![(MaskEdit { saved: true, edit: PolicyEdit::PromoteRegion(region.id.clone()) }, None)]);
            }
            if ui.add_enabled(!locked, egui::Button::new("Delete")).clicked() {
                let undo = MaskEdit::on(region, PolicyEdit::AddRegion(region.clone()));
                step = Some(vec![(MaskEdit::on(region, PolicyEdit::RemoveRegion(region.id.clone())), Some(undo))]);
            }
            if hides(region) && active {
                let edit = reveals.button(ui, state, &RevealTarget::Region(region.id.clone()));
                self.reveal = edit.or(self.reveal.take());
            }
        });
        step
    }

    fn select(&mut self, region: &RegionMask) {
        if self.selected.as_deref() != Some(region.id.as_str()) {
            self.selected = Some(region.id.clone());
            self.name.clone_from(&region.label);
        }
    }

    fn commit(&mut self, policy: &mut Policy<'_>, step: Step) {
        let edits = step.iter().map(|(edit, undo)| (edit.profile(), undo.as_ref().map(MaskEdit::profile)));
        match policy.apply(edits) {
            Ok(()) => {
                self.error = None;
                if step.iter().all(|(_, undo)| undo.is_some()) {
                    if self.undo.len() == UNDO_LIMIT {
                        self.undo.remove(0);
                    }
                    self.undo.push((policy.state().active_profile(), step));
                }
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn undo(&mut self, policy: &mut Policy<'_>) {
        let Some((_, step)) = self.undo.pop() else { return };
        let back = step.into_iter().rev().filter_map(|(edit, undo)| Some((undo?.profile(), Some(edit.profile()))));
        match policy.apply(back) {
            Ok(()) => self.error = None,
            Err(error) => self.error = Some(error),
        }
    }

    fn take_snapshot(&mut self, ctx: &egui::Context, session: Option<DisplayInfo>, dry_run: bool) {
        self.error = None;
        let cancel = Arc::new(AtomicBool::new(false));
        let (send, receive) = mpsc::channel();
        let (flag, ctx) = (Arc::clone(&cancel), ctx.clone());
        let spawned = thread::Builder::new().name("opendyv-mask-still".into()).spawn(move || {
            let still = snapshot(session, dry_run, &flag);
            let _ = send.send(still.map_err(|error| sanitize_diagnostic_text(&error)));
            ctx.request_repaint();
        });
        self.snapshot = match spawned {
            Ok(_) => Snapshot::Taking(receive, cancel),
            Err(error) => Snapshot::Failed(error.to_string()),
        };
    }

    fn poll_snapshot(&mut self, ctx: &egui::Context) {
        let Snapshot::Taking(receive, _) = &self.snapshot else { return };
        self.snapshot = match receive.try_recv() {
            Ok(Ok(picture)) => self.still(ctx, picture),
            Ok(Err(error)) => Snapshot::Failed(error),
            Err(mpsc::TryRecvError::Empty) => return,
            Err(mpsc::TryRecvError::Disconnected) => Snapshot::Failed("the capture stopped".into()),
        };
    }

    fn still(&self, ctx: &egui::Context, picture: DisplayStill) -> Snapshot {
        let size = [picture.width as usize, picture.height as usize];
        let image = egui::ColorImage::from_rgba_unmultiplied(size, &picture.rgba);
        let texture = ctx.load_texture("mask_still", image, egui::TextureOptions::LINEAR);
        Snapshot::Ready(Box::new(Still { picture, texture, model: None }))
    }

    /// The picture the canvas shows: the snapshot, or what the stream would send of it.
    fn picture(
        &mut self,
        ctx: &egui::Context,
        state: &Arc<PrivacyPolicyState>,
        hidden: bool,
    ) -> Option<egui::TextureId> {
        let Snapshot::Ready(still) = &mut self.snapshot else { return None };
        if hidden {
            return None;
        }
        if !self.model_view {
            return Some(still.texture.id());
        }
        if !still.model.as_ref().is_some_and(|(shown, _)| Arc::ptr_eq(shown, state)) {
            let picture = &still.picture;
            let mut rgba = picture.rgba.clone();
            let model = paint_region_preview(state, &picture.display, (picture.width, picture.height), &mut rgba)
                .map(|()| {
                    let image = egui::ColorImage::from_rgba_unmultiplied(
                        [picture.width as usize, picture.height as usize],
                        &rgba,
                    );
                    ctx.load_texture("mask_model", image, egui::TextureOptions::LINEAR)
                })
                .map_err(|error| error.to_string());
            still.model = Some((Arc::clone(state), model));
        }
        match &still.model {
            Some((_, Ok(texture))) => Some(texture.id()),
            Some((_, Err(error))) => {
                self.error = Some(format!("Cannot draw the model's view: {error}"));
                None
            }
            None => None,
        }
    }

    #[cfg(test)]
    fn set_still(&mut self, ctx: &egui::Context, picture: DisplayStill) {
        self.snapshot = self.still(ctx, picture);
    }
}

/// Takes a still of the display the session captures, or the one a session would capture now.
fn snapshot(session: Option<DisplayInfo>, dry_run: bool, cancel: &AtomicBool) -> Result<DisplayStill, String> {
    let display = match session {
        Some(display) => display,
        None => crate::runner::launch_display(dry_run, false).map_err(|error| format!("{error:#}"))?.1,
    };
    let still = capture_still(&CaptureTarget::Display(display.clone()), STILL_SIDE, Some(cancel))
        .map_err(|error| error.to_string())?;
    if !same_session_display(&display, &still.display) {
        return Err("the display changed while the snapshot was taken".into());
    }
    Ok(still)
}

fn new_region(id: String, rect: NormalizedRect) -> RegionMask {
    RegionMask {
        id,
        label: String::new(),
        kind: RegionKind::Exclude,
        display: None,
        rect,
        enabled: true,
        scope: RuleScope::Session,
    }
}

fn update(region: &RegionMask, updated: RegionMask) -> Step {
    let undo = MaskEdit::on(region, PolicyEdit::UpdateRegion(region.clone()));
    vec![(MaskEdit::on(region, PolicyEdit::UpdateRegion(updated)), Some(undo))]
}

fn name(region: &RegionMask) -> &str {
    if region.label.is_empty() { &region.id } else { &region.label }
}

/// Whether the zone hides the area it covers, which a reveal can lift.
fn hides(region: &RegionMask) -> bool {
    region.enabled && region.kind == RegionKind::Exclude
}

/// The topmost zone on the canvas at `pos`.
fn zone_at<'a>(canvas: Rect, regions: &[&'a RegionMask], pos: Pos2) -> Option<&'a RegionMask> {
    regions.iter().rev().copied().find(|region| project(canvas, &region.rect).expand(GRIP).contains(pos))
}

fn kind_name(kind: RegionKind) -> &'static str {
    match kind {
        RegionKind::Exclude => "Exclude",
        RegionKind::Spotlight => "Spotlight",
    }
}

/// Whether every zone `step` touches still lives in the layer the step edits. A zone saved since,
/// through this editor or Preferences, would take a session override from the step's undo.
fn current(state: &PrivacyPolicyState, step: &Step) -> bool {
    step.iter().flat_map(|(edit, undo)| std::iter::once(edit).chain(undo)).all(|edit| {
        let id = match &edit.edit {
            PolicyEdit::AddRegion(region) | PolicyEdit::UpdateRegion(region) => region.id.as_str(),
            PolicyEdit::RemoveRegion(id) | PolicyEdit::PromoteRegion(id) => id.as_str(),
            _ => return true,
        };
        let region = state.policy().regions.iter().find(|region| region.id == id);
        region.is_none_or(|region| (region.scope == RuleScope::Persistent) == edit.saved)
    })
}

/// An id no zone in the policy or in any saved profile uses, so switching profiles never meets a duplicate.
fn free_id(state: &PrivacyPolicyState, saved: &[String]) -> String {
    let taken = |id: &str| {
        state.policy().regions.iter().chain(&state.persistent_policy().regions).any(|r| r.id == id)
            || saved.iter().any(|saved| saved == id)
    };
    (1..).map(|i| format!("gui-region-{i}")).find(|id| !taken(id)).expect("free region id")
}

/// The zones that apply to the display on the canvas: `display` names it, or nothing does.
fn drawn<'a>(state: &'a PrivacyPolicyState, display: Option<&'a str>) -> impl Iterator<Item = &'a RegionMask> {
    let now = std::time::Instant::now();
    state.policy().regions.iter().filter(move |region| {
        region.scope.is_active(now) && (region.display.is_none() || region.display.as_deref() == display)
    })
}

/// Turns every enabled zone on the canvas that the user may edit into the other kind.
/// Flips every unlocked zone's kind. Flips publish one at a time, and a mixed set can pass through a
/// state that shows more than both ends, so a full-display exclusion hides the screen while they run.
fn invert(state: &PrivacyPolicyState, display: Option<&str>, saved: &[String]) -> Step {
    let flips: Step = drawn(state, display)
        .filter(|region| region.enabled && !state.is_locked(&PolicyLock::Region(region.id.clone())))
        .flat_map(|region| {
            let kind = match region.kind {
                RegionKind::Exclude => RegionKind::Spotlight,
                RegionKind::Spotlight => RegionKind::Exclude,
            };
            update(region, RegionMask { kind, ..region.clone() })
        })
        .collect();
    if flips.len() < 2 {
        return flips;
    }
    let whole = NormalizedRect::new(0.0, 0.0, 1.0, 1.0).expect("the whole display is a valid rectangle");
    let shield = new_region(free_id(state, saved), whole);
    let add = MaskEdit::on(&shield, PolicyEdit::AddRegion(shield.clone()));
    let remove = MaskEdit::on(&shield, PolicyEdit::RemoveRegion(shield.id.clone()));
    std::iter::once((add.clone(), Some(remove.clone()))).chain(flips).chain([(remove, Some(add))]).collect()
}

/// Where a picture of `size` lies when fitted, centred, into `bounds`.
fn fit(bounds: Rect, size: Vec2) -> Rect {
    let scale = (bounds.size() / size).min_elem();
    Rect::from_center_size(bounds.center(), size * scale)
}

fn to_unit(canvas: Rect, pos: Pos2) -> Pos2 {
    let unit = (pos - canvas.min) / canvas.size();
    pos2(unit.x.clamp(0.0, 1.0), unit.y.clamp(0.0, 1.0))
}

fn project(canvas: Rect, rect: &NormalizedRect) -> Rect {
    let min = vec2(rect.x() as f32, rect.y() as f32) * canvas.size();
    let size = vec2(rect.width() as f32, rect.height() as f32) * canvas.size();
    Rect::from_min_size(canvas.min + min, size)
}

fn unit_rect(a: Pos2, b: Pos2) -> Option<NormalizedRect> {
    let (min, max) = (a.min(b), a.max(b));
    let (x, y) = (f64::from(min.x), f64::from(min.y));
    NormalizedRect::new(x, y, f64::from(max.x) - x, f64::from(max.y) - y).ok()
}

fn grip(rect: Rect, pos: Pos2) -> Option<Grip> {
    if !rect.expand(GRIP).contains(pos) {
        return None;
    }
    let edges = |pos: f32, low: f32, high: f32| {
        let reach = GRIP.min((high - low) / 4.0);
        let (to_low, to_high) = (pos - low, high - pos);
        let low_side = to_low <= reach && to_low <= to_high;
        (low_side, !low_side && to_high <= reach)
    };
    let (left, right) = edges(pos.x, rect.left(), rect.right());
    let (top, bottom) = edges(pos.y, rect.top(), rect.bottom());
    Some(Grip { left, right, top, bottom })
}

/// The zone a drag would leave: a new one between its ends, or the edited one moved or resized,
/// kept on the display and at least `MIN_DRAG` across.
fn drag_rect(drag: &Drag, canvas: Rect) -> Option<NormalizedRect> {
    let Gesture::Edit(region, grip) = &drag.gesture else { return unit_rect(drag.from, drag.to) };
    let start = &region.rect;
    let delta = drag.to - drag.from;
    let (dx, dy) = (f64::from(delta.x), f64::from(delta.y));
    let least = vec2(MIN_DRAG, MIN_DRAG) / canvas.size();
    let (wide, tall) = (f64::from(least.x).min(start.width()), f64::from(least.y).min(start.height()));
    let (mut x0, mut y0) = (start.x(), start.y());
    let (mut x1, mut y1) = (x0 + start.width(), y0 + start.height());
    if grip.moves() {
        let dx = dx.max(-x0).min(1.0 - x1);
        let dy = dy.max(-y0).min(1.0 - y1);
        (x0, x1, y0, y1) = (x0 + dx, x1 + dx, y0 + dy, y1 + dy);
    } else {
        if grip.left {
            x0 = (x0 + dx).min(x1 - wide).max(0.0);
        }
        if grip.right {
            x1 = (x1 + dx).max(x0 + wide).min(1.0);
        }
        if grip.top {
            y0 = (y0 + dy).min(y1 - tall).max(0.0);
        }
        if grip.bottom {
            y1 = (y1 + dy).max(y0 + tall).min(1.0);
        }
    }
    NormalizedRect::new(x0, y0, x1 - x0, y1 - y0).ok()
}

fn paint_zone(
    painter: &egui::Painter,
    canvas: Rect,
    region: &RegionMask,
    selected: bool,
    locked: bool,
    revealed: bool,
) {
    let rect = project(canvas, &region.rect);
    let color = match (region.enabled, region.kind) {
        (false, _) => OFF,
        (true, RegionKind::Exclude) => EXCLUDE,
        (true, RegionKind::Spotlight) => SPOTLIGHT,
    };
    painter.rect_filled(rect, 0, color.gamma_multiply(0.16));
    let hatch = painter.with_clip_rect(rect.intersect(painter.clip_rect()));
    let ink = Stroke::new(1.0, color.gamma_multiply(0.45));
    let mut x = rect.left() - rect.height();
    while x < rect.right() {
        hatch.line_segment([pos2(x, rect.bottom()), pos2(x + rect.height(), rect.top())], ink);
        x += 10.0;
    }
    let edge = Stroke::new(if selected { 2.5 } else { 1.5 }, color);
    painter.rect_stroke(rect, 0, edge, egui::StrokeKind::Middle);
    let mut text = name(region).to_owned();
    if locked {
        text.insert_str(0, "🔒 ");
    }
    if !region.enabled {
        text.push_str(" (off)");
    } else if revealed {
        text.push_str(" (revealed)");
    }
    painter.text(
        rect.left_top() + vec2(4.0, 3.0),
        egui::Align2::LEFT_TOP,
        text,
        egui::FontId::proportional(11.0),
        color,
    );
    if selected && !locked {
        for corner in [rect.left_top(), rect.right_top(), rect.left_bottom(), rect.right_bottom()] {
            painter.rect_filled(Rect::from_center_size(corner, Vec2::splat(GRIP)), 1, Color32::WHITE);
        }
    }
}

/// Draws the masks opaque, as the stream sends them, when there is no snapshot to mask.
fn paint_model(painter: &egui::Painter, canvas: Rect, curtained: bool, regions: &[&RegionMask]) {
    if curtained {
        painter.rect_filled(canvas, 0, Color32::BLACK);
        return;
    }
    let on = regions.iter().filter(|region| region.enabled);
    let spotlights: Vec<Rect> =
        on.clone().filter(|r| r.kind == RegionKind::Spotlight).map(|r| project(canvas, &r.rect)).collect();
    if !spotlights.is_empty() {
        painter.rect_filled(canvas, 0, Color32::BLACK);
        for rect in spotlights {
            painter.rect_filled(rect, 0, BACKDROP);
        }
    }
    for region in on.filter(|r| r.kind == RegionKind::Exclude) {
        painter.rect_filled(project(canvas, &region.rect), 0, Color32::BLACK);
    }
}

#[cfg(test)]
mod tests;
