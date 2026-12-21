mod app_picker;
#[cfg(target_os = "linux")]
mod fork;
mod mask_editor;
mod preferences;
mod procedures;
mod session;
mod takeover;
mod update_banner;

use std::sync::Arc;

use anyhow::Result;
use eframe::egui;

use opendyv_auth::resolve_credentials;
use opendyv_platform::{
    DisplayServer, GhostFrame, InputBackendKind, OverlayDrawable, detect_display_server, detect_input_backend,
    overlay::{OverlayStyle, drawing_color, normalized},
};
use opendyv_protocol::{CommandPoint, MAX_EVENT_BYTES};

use crate::runner::{RunOptions, ScreenOverlay};
use session::Session;
use update_banner::UpdateBanner;

const MAX_PREVIEW_LABEL_BYTES: usize = 1024;
const PROMPT_ID: &str = "launcher_prompt";

/// The launcher's curtain key chord, `None` when the user turned it off.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurtainHotkey(Option<egui::KeyboardShortcut>);

pub fn parse_curtain_hotkey(text: &str) -> Result<CurtainHotkey, String> {
    let text = text.trim();
    if text.eq_ignore_ascii_case("none") {
        return Ok(CurtainHotkey(None));
    }
    let mut modifiers = egui::Modifiers::NONE;
    let mut key = None;
    for part in text.split('+').map(str::trim) {
        let modifier = match part.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => egui::Modifiers::CTRL,
            "cmd" | "command" => egui::Modifiers::COMMAND,
            "alt" | "option" => egui::Modifiers::ALT,
            "shift" => egui::Modifiers::SHIFT,
            _ if key.is_some() => return Err("name one key, after its modifiers".into()),
            _ => {
                let named = egui::Key::from_name(part).or_else(|| egui::Key::from_name(&part.to_ascii_uppercase()));
                key = Some(named.ok_or_else(|| format!("unknown key `{part}`"))?);
                continue;
            }
        };
        if key.is_some() {
            return Err("name the modifiers before the key".into());
        }
        modifiers |= modifier;
    }
    let key = key.ok_or("name a key, such as ctrl+shift+p")?;
    if !(modifiers.ctrl || modifiers.command || modifiers.alt) {
        return Err("hold ctrl, cmd or alt with the key, so typing a prompt cannot move the curtain".into());
    }
    if key == egui::Key::Escape {
        return Err("Esc stops the session, so choose another key".into());
    }
    Ok(CurtainHotkey(Some(egui::KeyboardShortcut::new(modifiers, key))))
}

struct PromptBuffer<'a>(&'a mut String);

impl egui::TextBuffer for PromptBuffer<'_> {
    fn is_mutable(&self) -> bool {
        true
    }

    fn as_str(&self) -> &str {
        self.0
    }

    fn insert_text(&mut self, text: &str, index: egui::text::CharIndex) -> usize {
        let remaining = MAX_EVENT_BYTES.saturating_sub(self.0.len());
        self.0.insert_text(&text[..text.floor_char_boundary(remaining)], index)
    }

    fn delete_char_range(&mut self, range: std::ops::Range<egui::text::CharIndex>) {
        self.0.delete_char_range(range);
    }

    fn type_id(&self) -> std::any::TypeId {
        std::any::TypeId::of::<PromptBuffer<'static>>()
    }
}

struct GhostTexture {
    frame: Arc<GhostFrame>,
    texture: egui::TextureHandle,
}

fn ghost_image(frame: &GhostFrame, limit: usize) -> egui::ColorImage {
    let (w, h) = (frame.width as usize, frame.height as usize);
    let step = w.max(h).div_ceil(limit);
    if step == 1 {
        return egui::ColorImage::from_rgba_unmultiplied([w, h], &frame.rgba);
    }
    let pixels = frame
        .rgba
        .chunks_exact(w * 4)
        .step_by(step)
        .flat_map(|row| row.as_chunks::<4>().0.iter().step_by(step))
        .map(|p| egui::Color32::from_rgba_unmultiplied(p[0], p[1], p[2], p[3]))
        .collect();
    egui::ColorImage::new([w.div_ceil(step), h.div_ceil(step)], pixels)
}

struct OpenDyvGui {
    video: Option<GhostTexture>,
    icon: egui::TextureHandle,
    prompt: String,
    session: Session,
    procedures: procedures::Panel,
    #[cfg(target_os = "linux")]
    fork: fork::Panel,
    server: DisplayServer,
    backend: InputBackendKind,
    error: Option<String>,
    revision: u64,
    drawables: Vec<OverlayDrawable>,
    last_paint: Option<(u64, PaintCounts)>,
    curtain_hotkey: CurtainHotkey,
    update: UpdateBanner,
}

impl OpenDyvGui {
    fn new(
        icon: egui::TextureHandle,
        curtain_hotkey: CurtainHotkey,
        mut options: RunOptions,
        update: UpdateBanner,
        ctx: &egui::Context,
    ) -> Self {
        let initial = options.initial_prompt.take();
        let server = detect_display_server();
        let backend = if options.dry_run {
            InputBackendKind::DryRun
        } else if options.ghost.is_some() {
            InputBackendKind::LinuxGhost
        } else {
            detect_input_backend(server)
        };
        let mut procedures = procedures::Panel::default();
        if let Some(path) = options.save_as_procedure.take() {
            procedures.path = path.to_string_lossy().into_owned();
        }
        let mut app = Self {
            procedures,
            #[cfg(target_os = "linux")]
            fork: fork::Panel::default(),
            video: None,
            icon,
            prompt: String::new(),
            session: Session::new(options),
            server,
            backend,
            error: None,
            revision: 0,
            drawables: Vec::new(),
            last_paint: None,
            curtain_hotkey,
            update,
        };
        if let Some(prompt) = initial {
            app.prompt = prompt;
            app.send(ctx);
        }
        app
    }

    fn send(&mut self, ctx: &egui::Context) {
        self.error = self.session.submit(ctx, Some(&self.prompt), resolve_credentials()).err().map(|e| e.to_string());
        if self.error.is_none() {
            self.prompt.clear();
        }
    }

    fn update_video(&mut self, ctx: &egui::Context, frame: Option<Arc<GhostFrame>>) {
        let Some(frame) = frame else {
            self.video = None;
            return;
        };
        if self.video.as_ref().is_some_and(|video| Arc::ptr_eq(&video.frame, &frame)) {
            return;
        }
        let image = ghost_image(&frame, ctx.input(|i| i.max_texture_side));
        let options = egui::TextureOptions::LINEAR;
        if let Some(video) = &mut self.video {
            video.texture.set(image, options);
            video.frame = frame;
        } else {
            let texture = ctx.load_texture("ghost", image, options);
            self.video = Some(GhostTexture { frame, texture });
        }
    }

    fn preview(&mut self, ui: &mut egui::Ui) {
        let frame = self.session.preview().and_then(|(preview, interval)| {
            ui.ctx().request_repaint_after(interval);
            preview.latest()
        });
        self.update_video(ui.ctx(), frame);
        ui.horizontal(|ui| {
            let is_ghost_preview = self.session.preview().is_some();
            let takeover_active = self.session.taken_over();
            ui.strong(if is_ghost_preview {
                if takeover_active { "Ghost preview (user takeover)" } else { "Ghost preview (watch only)" }
            } else {
                "Annotations"
            });
            if is_ghost_preview {
                let enabled = self.video.is_some() && self.session.can_drive() && ui.input(|i| i.focused);
                if let Some(control) = self.session.takeover() {
                    control.toolbar(ui, enabled);
                }
            }
            if is_ghost_preview && !takeover_active {
                let picker_ctx = self.session.picker_context();
                if self.session.app_picker.is_ghost_preview_picking() {
                    if ui.small_button("Cancel pick").clicked() {
                        self.session.app_picker.cancel_pick("Selection cancelled. No preferences changed.");
                    }
                } else if ui
                    .small_button("Pick window")
                    .on_hover_text("Click a window in this ghost preview to block, allow, or lens it")
                    .clicked()
                {
                    self.session.app_picker.start_pick(ui.ctx(), picker_ctx);
                }
                if ui
                    .small_button("Windows")
                    .on_hover_text("Open the live running-windows list for this ghost desktop")
                    .clicked()
                {
                    self.session.app_picker.open_windows(ui.ctx());
                }
            }
            if self.session.active()
                && let Some((state, line)) = &self.session.view.screen
                && let Some(label) = screen_label(*state)
            {
                ui.small(label).on_hover_text(line);
            }
            if ui.add_enabled(self.ready(), egui::Button::new("Clear").small()).clicked() {
                self.error =
                    self.session.submit(ui.ctx(), Some("/clear"), resolve_credentials()).err().map(|e| e.to_string());
            }
        });
        if let Some((revision, items)) = self.session.overlay.snapshot_since(self.revision) {
            self.revision = revision;
            self.drawables = items;
            ui.ctx().request_repaint();
        }
        let sense = if self.session.app_picker.is_ghost_preview_picking() {
            egui::Sense::click()
        } else {
            egui::Sense::hover()
        };
        let (area, painter) = ui.allocate_painter(ui.available_size(), sense);
        painter.rect_filled(area.rect, 6, egui::Color32::from_rgb(10, 13, 19));
        if let Some((display, _)) = self.session.view.target {
            let texture = self.video.as_ref().map(|v| v.texture.id());
            let picture = self.session.view.picture;
            let preview_bounds = area.rect.shrink(6.0);
            let live_session = self.session.preferences.live_session();
            let lens_active = live_session.as_ref().is_some_and(|s| s.provider.lens().load().is_some());
            let curtained = self.session.curtain.is_up()
                || self.session.view.privacy.is_some()
                || live_session.as_ref().is_some_and(|s| {
                    s.provider.policy().load().curtain_active() || s.provider.health().fail_closed().is_some()
                });
            let frame_size = if lens_active {
                self.video
                    .as_ref()
                    .map(|v| egui::vec2(v.frame.width as f32, v.frame.height as f32))
                    .or(picture)
                    .unwrap_or(display)
            } else {
                display
            };
            let drawables: &[OverlayDrawable] = if curtained { &[] } else { &self.drawables };
            let counts = paint_preview(&painter, preview_bounds, frame_size, picture, texture, drawables);
            if (self.session.app_picker.is_ghost_preview_picking() || self.session.taken_over())
                && preview_bounds.is_positive()
                && preview_bounds.is_finite()
                && display.is_finite()
                && display.min_elem() > 0.0
            {
                let scale = (preview_bounds.size() / display).min_elem();
                let canvas = egui::Rect::from_center_size(preview_bounds.center(), display * scale);
                let target = app_picker::GhostPreviewTarget { canvas, display };
                if self.session.app_picker.is_ghost_preview_picking() {
                    self.session.ghost_preview_overlay(ui, &painter, &area, target);
                } else if self.session.can_drive() && self.video.is_some() {
                    if let Some(control) = self.session.takeover() {
                        control.forward(target);
                    }
                } else if let Some(control) = self.session.takeover() {
                    control.pause();
                }
            } else if let Some(control) = self.session.takeover() {
                control.pause();
            }
            if self.last_paint != Some((self.revision, counts)) {
                self.last_paint = Some((self.revision, counts));
                tracing::debug!(
                    revision = self.revision,
                    painted = counts.in_bounds + counts.partial,
                    skipped = counts.off_canvas + counts.invalid_canvas + counts.invisible,
                    invisible = counts.invisible,
                    in_bounds = counts.in_bounds,
                    partial = counts.partial,
                    off_canvas = counts.off_canvas,
                    invalid_canvas = counts.invalid_canvas,
                    "Painted annotations"
                );
            }
        }
    }

    fn curtain_shortcut(&mut self, ctx: &egui::Context) {
        let CurtainHotkey(Some(shortcut)) = self.curtain_hotkey else { return };
        let pressed = ctx.input_mut(|input| {
            let mut pressed = false;
            input.events.retain(|event| match event {
                egui::Event::Key { key, modifiers, pressed: true, repeat, .. }
                    if *key == shortcut.logical_key && modifiers.matches_exact(shortcut.modifiers) =>
                {
                    pressed |= !repeat;
                    false
                }
                _ => true,
            });
            pressed
        });
        if pressed {
            self.session.toggle_curtain();
            ctx.request_repaint();
        }
    }

    fn curtain_button(&mut self, ui: &mut egui::Ui) {
        let curtain = &self.session.curtain;
        let (up, locked) = (curtain.is_up(), curtain.is_locked());
        let (text, ink, fill) = if up {
            ("CURTAIN ON", egui::Color32::BLACK, egui::Color32::from_rgb(245, 179, 66))
        } else {
            ("Curtain", egui::Color32::WHITE, egui::Color32::from_rgb(58, 66, 84))
        };
        let shortcut = self.curtain_hotkey.0.map(|shortcut| ui.ctx().format_shortcut(&shortcut));
        let hint = match (up, &shortcut) {
            (true, Some(keys)) => format!("Lower the curtain ({keys}) to show the screen and accept input again"),
            (true, None) => "Lower the curtain to show the screen and accept input again".to_owned(),
            (false, Some(keys)) => format!("Blank the video and refuse all input ({keys}), without disconnecting"),
            (false, None) => "Blank the video and refuse all input, without disconnecting".to_owned(),
        };
        let button = egui::Button::new(egui::RichText::new(text).strong().color(ink)).fill(fill);
        if ui
            .add_enabled(!locked, button)
            .on_hover_text(hint)
            .on_disabled_hover_text("The command line keeps the curtain up for this session")
            .clicked()
        {
            self.session.toggle_curtain();
        }
    }

    fn ready(&self) -> bool {
        !self.session.active() || (self.session.view.connected && !self.session.stopping())
    }

    fn controls(&mut self, ui: &mut egui::Ui) {
        if let Some(control) = self.session.takeover() {
            control.capture(ui.ctx());
        }
        let active = self.session.active();
        let stopping = self.session.stopping();
        let takeover = self.session.taken_over();
        let state = if stopping {
            "Stopping"
        } else if self.session.view.connected {
            "Connected"
        } else if active {
            "Connecting"
        } else {
            "Disconnected"
        };
        ui.horizontal(|ui| {
            ui.image((self.icon.id(), egui::Vec2::splat(24.0)));
            ui.heading("opendyv");
            ui.label(state);
            if active {
                if ui.add_enabled(!stopping, egui::Button::new("Disconnect")).clicked() {
                    self.session.stop();
                }
            } else if ui.button("Connect").clicked() {
                self.error = self.session.submit(ui.ctx(), None, resolve_credentials()).err().map(|e| e.to_string());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let stop = egui::Button::new(egui::RichText::new("STOP (Esc)").strong().color(egui::Color32::WHITE))
                    .fill(egui::Color32::from_rgb(172, 35, 42));
                if ui.add_enabled(active && !stopping, stop).clicked() {
                    self.session.stop();
                }
                self.curtain_button(ui);
                if ui.add_enabled(!takeover, egui::Button::new("Preferences")).clicked() {
                    self.session.preferences.open = true;
                }
                if ui
                    .add_enabled(!takeover, egui::Button::new("Masks"))
                    .on_hover_text("Draw the areas the session must not see or touch")
                    .clicked()
                {
                    self.session.masks.open = true;
                }
            });
        });
        self.session.privacy_badge(ui);
        if !takeover {
            self.session.app_picker_toolbar(ui);
        }
        ui.horizontal(|ui| {
            ui.add_enabled(self.session.can_change_mode(), egui::Checkbox::new(&mut self.session.dry_run, "Dry run"))
                .on_hover_text("Disables desktop input. Video and audio use the launch flags.");
            let (mode, color) = if self.session.dry_run {
                ("DRY RUN", egui::Color32::LIGHT_BLUE)
            } else {
                ("LIVE CONTROL", egui::Color32::LIGHT_RED)
            };
            ui.colored_label(color, egui::RichText::new(mode).strong());
            let backend = if self.session.dry_run {
                InputBackendKind::DryRun
            } else if active {
                self.session.view.target.map_or(self.backend, |(_, backend)| backend)
            } else {
                self.backend
            };
            if self.session.ghost() {
                ui.strong("GHOST DESKTOP");
                ui.small("Uses your home files");
            } else {
                ui.small(format!("{:?} / {backend:?}", self.server));
            }
        });
        ui.horizontal(|ui| {
            ui.add_enabled(!active, egui::Checkbox::new(&mut self.session.record, "Record procedure"));
            if ui.add_enabled(!active, egui::Button::new("Procedures")).clicked() {
                self.procedures.open = true;
            }
            #[cfg(target_os = "linux")]
            if ui
                .add_enabled(!active, egui::Button::new(if self.fork.running() { "Fork (running)" } else { "Fork" }))
                .on_hover_text("Try several instructions on copies of one saved workspace and keep one")
                .clicked()
            {
                self.fork.open = true;
            }
            if let Some((id, draft)) = &self.session.draft
                && ui.button("Save as procedure").clicked()
            {
                self.error = self.procedures.edit_recording(*id, draft).err().map(|e| e.to_string());
            }
        });
        if self.procedures.open {
            return;
        }
        if !active {
            ui.horizontal_wrapped(|ui| {
                ui.small(self.session.sharing_notice());
                ui.hyperlink_to("Privacy", "https://ottoops.com/opendyv/privacy.html");
            });
        }
        if takeover {
            let paused = self.session.preferences.live_session().is_some_and(|s| s.provider.is_takeover_active());
            ui.label(if paused {
                "Agent input paused. Hand back to resume. Esc stops the session."
            } else {
                "Switching control. Esc stops the session."
            });
        } else {
            ui.horizontal(|ui| {
                let resp = ui.add(
                    egui::TextEdit::singleline(&mut PromptBuffer(&mut self.prompt))
                        .id(egui::Id::unique(PROMPT_ID))
                        .hint_text("Ask Skydive about your desktop…")
                        .desired_width(ui.available_width() - 64.0),
                );
                let send = ui.add_enabled(self.ready() && !self.prompt.trim().is_empty(), egui::Button::new("Send"));
                if send.clicked()
                    || (self.ready() && resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                {
                    self.send(ui.ctx());
                }
            });
        }
        let view = &self.session.view;
        if let Some(error) = view.error.as_ref().or(self.error.as_ref()) {
            ui.add(egui::Label::new(egui::RichText::new(error).color(egui::Color32::LIGHT_RED)).truncate());
        }
        if active && !view.status.is_empty() {
            ui.add(egui::Label::new(format!("Status: {}", view.status)).truncate());
        }
        if !view.safety.is_empty() {
            ui.add(egui::Label::new(format!("Safety: {}", view.safety)).truncate());
        }
        if let Some(privacy) = &view.privacy {
            ui.add(egui::Label::new(egui::RichText::new(privacy).color(egui::Color32::LIGHT_RED)).truncate());
        }
        egui::ScrollArea::vertical().max_height(72.0).stick_to_bottom(true).show(ui, |ui| {
            for line in &view.log {
                let label = egui::Label::new(egui::RichText::new(line).monospace().size(11.5));
                ui.add(if line.starts_with("inbound_audio ") { label.wrap() } else { label.truncate() });
            }
        });
    }
}

fn screen_label(state: ScreenOverlay) -> Option<String> {
    Some(match state {
        ScreenOverlay::Active(backend) => format!("Screen window: {backend}"),
        ScreenOverlay::Off => "Screen window: off".into(),
        ScreenOverlay::Unavailable(_) => "Screen window: unavailable".into(),
        ScreenOverlay::Lost(_) => "Screen window: closed".into(),
        ScreenOverlay::Ghost => return None,
    })
}

fn color(value: &str) -> egui::Color32 {
    let [r, g, b, a] = drawing_color(value);
    egui::Color32::from_rgba_unmultiplied(r, g, b, a)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct PaintCounts {
    in_bounds: usize,
    partial: usize,
    off_canvas: usize,
    invalid_canvas: usize,
    invisible: usize,
}

fn path_intersects(path: &egui::epaint::PathShape, clip: egui::Rect) -> bool {
    let clip = clip.expand(path.stroke.width * 0.5);
    path.points.array_windows().any(|&[a, b]| {
        let normal = (b - a).rot90();
        clip.intersects(egui::Rect::from_two_pos(a, b))
            && (clip.center() - a).dot(normal).abs() <= clip.size().dot(normal.abs()) * 0.5
    })
}

fn intersects_clip(shape: &egui::Shape, clip: egui::Rect) -> bool {
    match shape {
        egui::Shape::Path(path) => path_intersects(path, clip),
        egui::Shape::Rect(rect) => {
            rect.fill != egui::Color32::TRANSPARENT || !rect.rect.shrink(rect.stroke.width * 0.5).contains_rect(clip)
        }
        egui::Shape::Circle(circle) => {
            let half_width = if circle.stroke.is_empty() { 0.0 } else { circle.stroke.width * 0.5 };
            let farthest = (clip.center() - circle.center).abs() + clip.size() * 0.5;
            clip.distance_to_pos(circle.center) <= circle.radius + half_width
                && (circle.fill != egui::Color32::TRANSPARENT || farthest.length() >= circle.radius - half_width)
        }
        _ => true,
    }
}

fn paint_preview(
    painter: &egui::Painter,
    bounds: egui::Rect,
    display: egui::Vec2,
    picture: Option<egui::Vec2>,
    video: Option<egui::TextureId>,
    items: &[OverlayDrawable],
) -> PaintCounts {
    let mut counts = PaintCounts::default();
    if !bounds.is_positive() || !bounds.is_finite() || !display.is_finite() || display.min_elem() <= 0.0 {
        counts.invalid_canvas = items.len();
        return counts;
    }
    let scale = (bounds.size() / display).min_elem();
    let canvas = egui::Rect::from_center_size(bounds.center(), display * scale);
    let pixel = scale * display / picture.filter(|size| size.min_elem() > 0.0).unwrap_or(display);
    let painter = painter.with_clip_rect(canvas);
    if let Some(texture) = video {
        painter.image(
            texture,
            canvas,
            egui::Rect::from_min_max(egui::Pos2::ZERO, egui::pos2(1.0, 1.0)),
            egui::Color32::WHITE,
        );
    }
    let clip = painter.clip_rect();
    let point = |p: &CommandPoint, unit: bool| {
        let pos = egui::vec2(p.x as f32, p.y as f32);
        canvas.min + if unit { pos * canvas.size() } else { pos * pixel }
    };
    let stroke = |width: f64, value: &str| {
        egui::Stroke::new((width as f32 * pixel.min_elem()).clamp(1.0, canvas.size().max_elem().max(1.0)), color(value))
    };
    let paints = |style: &OverlayStyle| {
        let fill = style.fill.as_deref().map(color).unwrap_or(egui::Color32::TRANSPARENT);
        let edge = style.stroke.as_deref().map(|s| stroke(style.width, s)).unwrap_or(egui::Stroke::NONE);
        (fill, edge)
    };
    for item in items {
        let shape = match item {
            OverlayDrawable::Rect { origin, normalized_origin, width, height, style, .. } => {
                let normalized_size = *normalized_origin && *width <= 1.0 && *height <= 1.0;
                let size = egui::vec2(*width as f32, *height as f32);
                let size = if normalized_size { size * canvas.size() } else { size * pixel };
                let rect = egui::Rect::from_min_size(point(origin, *normalized_origin), size);
                let (fill, edge) = paints(style);
                egui::Shape::Rect(egui::epaint::RectShape::new(rect, 0, fill, edge, egui::StrokeKind::Middle))
            }
            OverlayDrawable::Circle { center, radius, style, .. } => {
                let unit = normalized(center);
                let radius_scale = if unit && *radius <= 1.0 { canvas.size().min_elem() } else { pixel.min_elem() };
                let (fill, edge) = paints(style);
                egui::Shape::Circle(egui::epaint::CircleShape {
                    center: point(center, unit),
                    radius: *radius as f32 * radius_scale,
                    fill,
                    stroke: edge,
                })
            }
            OverlayDrawable::Polyline { points, color, width, .. } => {
                let unit = points.iter().all(normalized);
                let pen = stroke(*width, color);
                let mut projected: Vec<_> = points.iter().map(|p| point(p, unit)).collect();
                projected.dedup();
                if let [p] = projected.as_slice() {
                    egui::Shape::circle_filled(*p, pen.width / 2.0, pen.color)
                } else {
                    egui::Shape::line(projected, pen)
                }
            }
            OverlayDrawable::Label { at, text, color: value, .. } => {
                let color = color(value);
                let galley = painter.layout_no_wrap(
                    text[..text.floor_char_boundary(MAX_PREVIEW_LABEL_BYTES)].to_owned(),
                    egui::FontId::proportional(13.0),
                    color,
                );
                egui::Shape::galley(point(at, normalized(at)), galley, color)
            }
        };
        let extent = shape.visual_bounding_rect();
        if !extent.is_positive()
            || matches!(&shape, egui::Shape::Text(t) if t.fallback_color == egui::Color32::TRANSPARENT)
        {
            counts.invisible += 1;
            continue;
        }
        if !clip.intersects(extent) {
            counts.off_canvas += 1;
            continue;
        }
        if clip.contains_rect(extent) {
            counts.in_bounds += 1;
        } else if !intersects_clip(&shape, clip) {
            counts.off_canvas += 1;
            continue;
        } else {
            counts.partial += 1;
        }
        painter.add(shape);
    }
    counts
}

fn launcher_viewport(server: DisplayServer) -> egui::ViewportBuilder {
    let viewport = egui::ViewportBuilder::default()
        .with_inner_size([560.0, 400.0])
        .with_min_inner_size([500.0, 320.0])
        .with_title("opendyv - Skydive Launcher");
    match server {
        DisplayServer::Wayland | DisplayServer::Headless => viewport,
        DisplayServer::X11 => viewport.with_always_on_top(),
        _ => viewport.with_transparent(true).with_always_on_top(),
    }
}

impl eframe::App for OpenDyvGui {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
    }

    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.curtain_shortcut(ctx);
        self.update.poll();
        #[cfg(target_os = "linux")]
        if self.fork.open || self.fork.running() {
            self.fork.poll(ctx);
            if self.fork.open {
                return;
            }
        }
        self.session.poll(ctx);
        if self.procedures.poll(ctx) && !self.session.active() {
            self.session.preferences.bind(None);
        }
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.session.stop();
        self.procedures.stop();
        self.update.stop();
        #[cfg(target_os = "linux")]
        self.fork.stop();
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default()
            .frame(
                egui::Frame::NONE
                    .fill(egui::Color32::from_rgba_unmultiplied(18, 22, 30, 235))
                    .corner_radius(egui::CornerRadius::same(16))
                    .stroke(egui::Stroke::new(1.0_f32, egui::Color32::from_rgba_unmultiplied(120, 180, 255, 90)))
                    .inner_margin(egui::Margin::same(14)),
            )
            .show(ui, |ui| {
                #[cfg(target_os = "linux")]
                if self.fork.open {
                    self.fork.show(ui, self.session.dry_run, self.session.options());
                    return;
                }
                if self.procedures.open {
                    if let Some(slot) = self
                        .procedures
                        .show(ui, !self.session.dry_run && !self.session.ghost(), || self.session.procedure_privacy())
                    {
                        self.session.preferences.bind(Some(slot));
                    }
                    return;
                }
                self.update.show(ui, self.session.active());
                self.controls(ui);
                ui.add_space(6.0);
                self.preview(ui);
            });
        self.session.show_preferences(ui.ctx());
        self.session.show_masks(ui.ctx());
        if let Some(error) = self.session.show_app_picker(ui.ctx()) {
            self.error = Some(error);
        }
        self.session.show_confirmation(ui.ctx());
    }
}

pub fn launch_gui(curtain_hotkey: CurtainHotkey, session_options: RunOptions) -> Result<()> {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/icon.png"))?;
    let image = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
    let options = eframe::NativeOptions {
        viewport: launcher_viewport(detect_display_server()).with_icon(icon),
        ..Default::default()
    };
    eframe::run_native(
        "opendyv",
        options,
        Box::new(move |cc| {
            let filtering = egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear));
            let texture = cc.egui_ctx.load_texture("opendyv", image, filtering);
            let update = UpdateBanner::follow(&cc.egui_ctx);
            Ok(Box::new(OpenDyvGui::new(texture, curtain_hotkey, session_options, update, &cc.egui_ctx)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("failed to start GUI: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use egui::{Color32, Event, Key, Modifiers, Rect, Shape, Stroke, epaint::color::ColorMode, pos2, vec2};
    use opendyv_platform::{DesktopCommandExecutor, DisplayInfo, ExecutorConfig, OverlayState, PictureSize};
    use opendyv_protocol::{CommandBody, CommandExecutionResult, CommandKind};
    use serde_json::json;
    use std::sync::Arc;

    pub(super) fn launcher() -> (egui::Context, OpenDyvGui) {
        let crate::Commands::Gui(args) =
            crate::Cli::try_parse_from(["opendyv", "gui", "--dry-run", "--no-video", "--no-audio"]).unwrap().command
        else {
            unreachable!()
        };
        let ctx = egui::Context::default();
        let icon = ctx.load_texture("icon", egui::ColorImage::filled([1, 1], Color32::WHITE), Default::default());
        let app = OpenDyvGui::new(icon, args.curtain_hotkey, args.into(), UpdateBanner::default(), &ctx);
        (ctx, app)
    }

    fn input(ctx: &egui::Context, app: &mut OpenDyvGui, events: Vec<Event>) {
        let input = egui::RawInput { events, ..Default::default() };
        ctx.run_ui(input, |ui| app.controls(ui)).textures_delta.clear();
        assert!(!app.session.active());
    }

    fn key(key: Key, modifiers: Modifiers) -> Event {
        Event::Key { key, physical_key: None, pressed: true, repeat: false, modifiers }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn header_opens_preferences_before_and_during_a_session() {
        let (ctx, mut app) = launcher();
        let bounds = Rect::from_min_size(pos2(0., 0.), vec2(500., 320.));
        let frame = |app: &mut OpenDyvGui, events| {
            let input = egui::RawInput { screen_rect: Some(bounds), events, ..Default::default() };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| app.controls(ui));
            });
            out.textures_delta.clear();
            out.shapes
                .into_iter()
                .find_map(|s| match s.shape {
                    Shape::Text(label) if label.galley.text() == "Preferences" => Some(label.visual_bounding_rect()),
                    _ => None,
                })
                .unwrap()
        };
        for connected in [false, true] {
            if connected {
                app.session.submit(&ctx, None, std::future::pending()).unwrap();
                app.session.view.connected = true;
            }
            let button = frame(&mut app, vec![]);
            assert!(bounds.contains_rect(button));
            let pos = button.center();
            for pressed in [true, false] {
                frame(
                    &mut app,
                    vec![
                        Event::PointerMoved(pos),
                        Event::PointerButton {
                            pos,
                            pressed,
                            button: egui::PointerButton::Primary,
                            modifiers: Modifiers::NONE,
                        },
                    ],
                );
            }
            assert!(app.session.preferences.open);
            app.session.preferences.open = false;
        }
    }

    #[test]
    fn curtain_hotkeys_need_a_modifier_and_can_be_turned_off() {
        let parse = |text| parse_curtain_hotkey(text).map(|hotkey| hotkey.0);
        let chord = |modifiers, key| Ok(Some(egui::KeyboardShortcut::new(modifiers, key)));
        assert_eq!(parse("ctrl+shift+p"), chord(Modifiers::CTRL | Modifiers::SHIFT, Key::P));
        assert_eq!(parse(" Cmd + Alt + F9 "), chord(Modifiers::COMMAND | Modifiers::ALT, Key::F9));
        assert_eq!(parse("NONE"), Ok(None));
        for invalid in ["", "p", "shift+p", "ctrl+esc", "ctrl+p+q", "p+ctrl", "ctrl+", "ctrl+nope"] {
            assert!(parse(invalid).is_err(), "{invalid:?}");
        }
    }

    #[test]
    fn the_curtain_button_hotkey_and_command_move_one_curtain_before_a_session() {
        let (ctx, mut app) = launcher();
        let bounds = Rect::from_min_size(pos2(0., 0.), vec2(560., 400.));
        let chord = |app: &mut OpenDyvGui, modifiers| {
            let input = egui::RawInput { events: vec![key(Key::P, modifiers)], ..Default::default() };
            ctx.run_ui(input, |ui| app.curtain_shortcut(ui.ctx())).textures_delta.clear();
        };
        let held = |app: &mut OpenDyvGui| {
            let repeat = Event::Key {
                key: Key::P,
                physical_key: None,
                pressed: true,
                repeat: true,
                modifiers: Modifiers::CTRL | Modifiers::SHIFT,
            };
            let input = egui::RawInput { events: vec![repeat], ..Default::default() };
            ctx.run_ui(input, |ui| app.curtain_shortcut(ui.ctx())).textures_delta.clear();
        };
        let frame = |app: &mut OpenDyvGui, events| {
            let input = egui::RawInput { screen_rect: Some(bounds), events, ..Default::default() };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| app.controls(ui));
            });
            out.textures_delta.clear();
            out.shapes.into_iter().find_map(|s| match s.shape {
                Shape::Text(label) if ["Curtain", "CURTAIN ON"].contains(&label.galley.text()) => {
                    Some((label.galley.text().to_owned(), label.visual_bounding_rect()))
                }
                _ => None,
            })
        };
        let click = |app: &mut OpenDyvGui| {
            let (_, button) = frame(app, vec![]).unwrap();
            assert!(bounds.contains_rect(button));
            let pos = button.center();
            for pressed in [true, false] {
                let button = egui::PointerButton::Primary;
                let press = Event::PointerButton { pos, pressed, button, modifiers: Modifiers::NONE };
                frame(app, vec![Event::PointerMoved(pos), press]);
            }
        };

        assert_eq!(frame(&mut app, vec![]).unwrap().0, "Curtain");
        chord(&mut app, Modifiers::CTRL | Modifiers::SHIFT);
        assert!(app.session.curtain.is_up());
        for _ in 0..3 {
            held(&mut app);
        }
        assert!(app.session.curtain.is_up(), "holding the chord does not lower the curtain");
        assert_eq!(frame(&mut app, vec![]).unwrap().0, "CURTAIN ON");
        chord(&mut app, Modifiers::SHIFT);
        assert!(app.session.curtain.is_up(), "the chord needs its modifiers");
        chord(&mut app, Modifiers::CTRL | Modifiers::SHIFT | Modifiers::ALT);
        assert!(app.session.curtain.is_up(), "an extra modifier makes another chord");
        click(&mut app);
        assert!(!app.session.curtain.is_up());
        click(&mut app);
        assert!(app.session.curtain.is_up());
        app.prompt = "/curtain".into();
        app.send(&ctx);
        assert!(!app.session.curtain.is_up());
        assert!(!app.session.active() && app.prompt.is_empty() && app.error.is_none());
    }

    #[test]
    fn ghost_texture_refreshes_once_per_frame_and_clears_on_disconnect() {
        let (ctx, mut app) = launcher();
        let frame = Arc::new(GhostFrame { width: 2, height: 1, rgba: vec![255, 0, 0, 255, 0, 0, 255, 255] });
        assert_eq!(ghost_image(&frame, 1).pixels(), [Color32::RED]);
        let draw = |app: &mut OpenDyvGui, frame: Arc<GhostFrame>| {
            let mut output = ctx.run_ui(Default::default(), |ui| app.update_video(ui.ctx(), Some(frame.clone())));
            let uploads = std::mem::take(&mut output.textures_delta.set);
            output.textures_delta.clear();
            uploads
        };
        let uploads = draw(&mut app, frame.clone());
        let id = app.video.as_ref().unwrap().texture.id();
        let image = &uploads[&id][0].image;
        let egui::ImageData::Color(image) = image;
        assert_eq!(image.pixels(), [Color32::RED, Color32::BLUE]);
        assert!(!draw(&mut app, frame).contains_key(&id));
        let next = Arc::new(GhostFrame { width: 2, height: 1, rgba: vec![255; 8] });
        assert!(draw(&mut app, next).contains_key(&id));
        app.update_video(&ctx, None);
        assert!(app.video.is_none());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn ghost_preview_is_watch_only_with_ink_on_top() {
        use opendyv_auth::{AuthSource, Credentials};
        use opendyv_lab::mock::{MockConfig, MockPeer, MockServer};
        if opendyv_platform::probe_ghost_readiness().check.status != opendyv_platform::ReadinessStatus::Ready {
            return;
        }
        let peer = MockPeer::new();
        let server =
            MockServer::start(MockConfig { answerer: Arc::new(peer.clone()), ..Default::default() }).await.unwrap();
        let args = crate::Cli::try_parse_from([
            "opendyv",
            "gui",
            "--ghost",
            "--ghost-size",
            "640x400",
            "--dry-run",
            "--no-audio",
            "--no-ice-servers",
            "--signaling-url",
            &server.signaling_url(),
        ])
        .unwrap();
        let crate::Commands::Gui(args) = args.command else { unreachable!() };
        let (ctx, mut app) = launcher();
        let ghost = opendyv_platform::GhostDesktop::start(640, 400, true).unwrap();
        let listener = std::os::unix::net::UnixListener::bind(ghost.target().eis_socket()).unwrap();
        listener.set_nonblocking(true).unwrap();
        let mut options: RunOptions = args.into();
        options.ghost.as_mut().unwrap().attached = Some(ghost.target().clone());
        app.session = Session::new(options);
        assert!(app.session.sharing_notice().contains("ghost desktop"));
        app.session
            .submit(&ctx, Some("inspect"), async {
                Ok(Credentials { access_token: "synthetic".into(), account_id: None, source: AuthSource::EnvVar })
            })
            .unwrap();
        peer.wait_for_received(1, std::time::Duration::from_secs(15)).await.unwrap();
        app.session.poll(&ctx);
        assert!(app.session.takeover().is_none());
        let executor = dry_executor(app.session.overlay.clone());
        assert!(
            execute(&executor, json!({"type":"computer.ink","tool":"pen","points":[[0.25,0.5],[0.75,0.5]]})).await.ok
        );
        let render = |app: &mut OpenDyvGui, events| {
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(520., 520.))),
                    events,
                    ..Default::default()
                },
                |ui| app.preview(ui),
            )
        };
        let mut output = render(&mut app, vec![]);
        output.textures_delta.clear();
        let texture = app.video.as_ref().unwrap().texture.id();
        let mut shapes = output.shapes.iter();
        let canvas = shapes
            .find_map(|s| match &s.shape {
                Shape::Mesh(mesh) if mesh.texture_id == texture => Some(mesh.calc_bounds()),
                _ => None,
            })
            .unwrap();
        assert!((canvas.aspect_ratio() - 1.6).abs() < 0.001);
        let path = shapes
            .find_map(|s| match &s.shape {
                Shape::Path(path) => Some(path),
                _ => None,
            })
            .unwrap();
        assert_eq!(path.points, [canvas.lerp_inside(vec2(0.25, 0.5)), canvas.lerp_inside(vec2(0.75, 0.5))]);
        let pos = canvas.center();
        render(
            &mut app,
            vec![
                Event::PointerMoved(pos),
                Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Modifiers::NONE,
                },
            ],
        )
        .textures_delta
        .clear();
        assert!(!ctx.egui_is_using_pointer());
        drop(app);
        assert_eq!(listener.accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        peer.shutdown().await;
        server.shutdown().await;
    }

    #[test]
    fn paste_edits_only_the_focused_prompt_at_the_caret_or_selection() {
        let (ctx, mut app) = launcher();
        input(&ctx, &mut app, vec![Event::Paste("ignored".into())]);
        assert!(app.prompt.is_empty());
        let id = egui::Id::unique(PROMPT_ID);
        ctx.memory_mut(|m| m.request_focus(id));
        input(&ctx, &mut app, vec![Event::Text("a!".into()), key(Key::ArrowLeft, Modifiers::NONE)]);
        input(&ctx, &mut app, vec![Event::Paste("é\n界".into())]);
        assert_eq!(app.prompt, "aé 界!");
        input(&ctx, &mut app, vec![key(Key::ArrowLeft, Modifiers::SHIFT), Event::Paste("🌐".into())]);
        assert_eq!(app.prompt, "aé 🌐!");
        assert!(ctx.memory(|m| m.has_focus(id)));
        assert!(app.error.is_none());
    }

    #[test]
    fn pasted_command_waits_for_enter() {
        let (ctx, mut app) = launcher();
        ctx.memory_mut(|m| m.request_focus(egui::Id::unique(PROMPT_ID)));
        input(&ctx, &mut app, vec![Event::Paste("/clear\n".into())]);
        assert_eq!(app.prompt, "/clear ");
        input(&ctx, &mut app, vec![key(Key::Enter, Modifiers::NONE)]);
        assert!(app.prompt.is_empty());
        assert!(app.error.is_none());
    }

    #[test]
    fn paste_respects_utf8_byte_limit_and_preserves_the_suffix() {
        let (ctx, mut app) = launcher();
        ctx.memory_mut(|m| m.request_focus(egui::Id::unique(PROMPT_ID)));
        input(&ctx, &mut app, vec![Event::Text("!".into()), key(Key::ArrowLeft, Modifiers::NONE)]);
        let prefix = "a".repeat(MAX_EVENT_BYTES - 4);
        input(&ctx, &mut app, vec![Event::Paste(format!("{prefix}é界"))]);
        assert_eq!(app.prompt.len(), MAX_EVENT_BYTES - 1);
        assert!(app.prompt.ends_with("é!"));
        input(&ctx, &mut app, vec![Event::Paste("xy".into())]);
        assert_eq!(app.prompt.len(), MAX_EVENT_BYTES);
        assert!(app.prompt.ends_with("éx!"));
        assert!(app.error.is_none());
        input(&ctx, &mut app, vec![key(Key::Enter, Modifiers::NONE)]);
        assert_eq!(app.error.as_deref(), Some("Prompt exceeds the session message limit"));
        assert_eq!(app.prompt.len(), MAX_EVENT_BYTES);
    }

    fn render(state: &OverlayState) -> Vec<Shape> {
        render_with_counts(state).1
    }

    fn render_with_counts(state: &OverlayState) -> (PaintCounts, Vec<Shape>) {
        let mut counts = PaintCounts::default();
        let bounds = Rect::from_min_size(pos2(10.0, 20.0), vec2(200.0, 200.0));
        let canvas = Rect::from_min_size(pos2(10.0, 70.0), vec2(200.0, 100.0));
        let mut output = egui::Context::default().run_ui(Default::default(), |ui| {
            counts = paint_preview(ui.painter(), bounds, vec2(400.0, 200.0), None, None, &state.snapshot());
        });
        output.textures_delta.clear();
        let shapes = output
            .shapes
            .into_iter()
            .map(|item| {
                assert_eq!(item.clip_rect, canvas);
                item.shape
            })
            .collect();
        (counts, shapes)
    }

    fn dry_executor(overlay: Arc<OverlayState>) -> DesktopCommandExecutor {
        let display = DisplayInfo {
            id: 0,
            name: "Synthetic".into(),
            x: 0,
            y: 0,
            width: 400,
            height: 200,
            scale_factor: 1.0,
            is_primary: true,
        };
        DesktopCommandExecutor::new(
            ExecutorConfig { display, dry_run: true, ghost: None, force_backend: None, privacy: None },
            overlay,
        )
        .unwrap()
    }

    async fn execute(executor: &DesktopCommandExecutor, command: serde_json::Value) -> CommandExecutionResult {
        executor.execute("synthetic", &serde_json::from_value(command).unwrap()).await
    }

    #[tokio::test]
    async fn dry_run_text_ink_paints_at_the_first_anchor_and_clears() {
        let state = Arc::new(OverlayState::new());
        let executor = dry_executor(state.clone());
        let result =
            execute(&executor, json!({"type":"computer.ink","tool":"text1","points":[[10,20]],"text":"test"})).await;
        assert!(result.ok);
        assert_eq!(result.output.as_deref(), Some("overlay_updated"));
        let (revision, items) = state.snapshot_since(0).unwrap();
        assert_eq!(revision, 1);
        assert!(matches!(items.as_slice(), [OverlayDrawable::Label { at, text, .. }]
            if *at == CommandPoint { x: 10.0, y: 20.0 } && text == "test"));
        let shapes = render(&state);
        let [Shape::Text(label)] = shapes.as_slice() else { panic!("expected text ink") };
        assert_eq!(label.galley.text(), "test");
        assert_eq!(label.pos, pos2(15.0, 80.0));

        let result = execute(
            &executor,
            json!({"type":"ink","drawing_id":"sample","ink":{
            "tool":"text1","gesture":"down","points":[{"x":0.25,"y":0.75},{"x":0.5,"y":0.5}],
            "color":"#0f0","text":"second"}}),
        )
        .await;
        assert!(result.ok);
        let (revision, items) = state.snapshot_since(revision).unwrap();
        assert_eq!(revision, 2);
        assert!(
            matches!(&items[1], OverlayDrawable::Label {id: Some(id), color, ..} if id == "sample" && color == "#0f0")
        );
        let shapes = render(&state);
        let [_, Shape::Text(label)] = shapes.as_slice() else { panic!("expected second label") };
        assert_eq!(label.galley.text(), "second");
        assert_eq!(label.pos, pos2(60.0, 145.0));
        assert_eq!(label.fallback_color, Color32::GREEN);

        let result = execute(&executor, json!({"type":"annotations.clear"})).await;
        assert!(result.ok);
        assert_eq!(result.output.as_deref(), Some("annotations_cleared"));
        assert_eq!(state.snapshot_since(revision), Some((3, vec![])));
        assert!(render(&state).is_empty());
    }

    #[tokio::test]
    async fn dry_run_pen_ink_paints_paths_and_dots() {
        let state = Arc::new(OverlayState::new());
        let executor = dry_executor(state.clone());
        for command in [
            json!({"type":"computer.ink","tool":"pen","points":[[10,20],[60,80]]}),
            json!({"type":"computer.ink","tool":"pen7","points":[[0.25,0.5],[0.75,0.25]]}),
            json!({"type":"computer.ink","tool":"pen","gesture":"down","points":[[100,50]]}),
            json!({"type":"computer.ink","tool":"pen","points":[[100,50],[100,50]]}),
        ] {
            let result = execute(&executor, command).await;
            assert!(result.ok);
            assert_eq!(result.output.as_deref(), Some("overlay_updated"));
        }
        assert!(state.snapshot().iter().all(|item| matches!(item, OverlayDrawable::Polyline { .. })));
        let shapes = render(&state);
        let [Shape::Path(pixel), Shape::Path(unit), Shape::Circle(dot), Shape::Circle(stationary)] = shapes.as_slice()
        else {
            panic!("expected two paths and two dots")
        };
        assert_eq!(pixel.points, [pos2(15.0, 80.0), pos2(40.0, 110.0)]);
        assert_eq!(unit.points, [pos2(60.0, 120.0), pos2(160.0, 95.0)]);
        assert_eq!(dot.center, pos2(60.0, 95.0));
        assert_eq!(stationary, dot);
    }

    #[tokio::test]
    async fn dry_run_eraser_removes_the_strokes_it_crosses_from_the_preview() {
        let state = Arc::new(OverlayState::new());
        let executor = dry_executor(state.clone());
        for command in [
            json!({"type":"computer.ink","tool":"text1","points":[[40,20]],"text":"note"}),
            json!({"type":"computer.ink","tool":"pen","points":[[100,100],[300,100]],"color":"#00f"}),
            json!({"type":"computer.ink","tool":"pen","points":[[0.25,0.75],[0.75,0.75]]}),
        ] {
            assert!(execute(&executor, command).await.ok);
        }
        let (revision, _) = state.snapshot_since(0).unwrap();
        let eraser = |points| json!({"type":"computer.ink","tool":"eraser","points":points});

        let result = execute(&executor, eraser(json!([[200, 90], [200, 110]]))).await;
        assert!(result.ok);
        assert_eq!(result.output.as_deref(), Some("overlay_updated"));
        let (revision, items) = state.snapshot_since(revision).unwrap();
        assert_eq!(items.len(), 2);
        assert!(!items.iter().any(|item| matches!(item, OverlayDrawable::Polyline { color, .. } if color == "#00f")));
        let shapes = render(&state);
        let [Shape::Text(label), Shape::Path(unit)] = shapes.as_slice() else {
            panic!("expected the label and a path")
        };
        assert_eq!(label.galley.text(), "note");
        assert_eq!(unit.points, [pos2(60.0, 145.0), pos2(160.0, 145.0)]);

        let result = execute(&executor, eraser(json!([[200, 0], [200, 50]]))).await;
        assert!(result.ok);
        assert_eq!(result.output.as_deref(), Some("nothing_erased"));
        assert!(state.snapshot_since(revision).is_none());

        executor.set_picture_size(PictureSize { width: 800, height: 400 });
        let result = execute(&executor, eraser(json!([[200, 140], [200, 160]]))).await;
        assert_eq!(result.output.as_deref(), Some("nothing_erased"));
        let result = execute(&executor, eraser(json!([[400, 290], [400, 310]]))).await;
        assert_eq!(result.output.as_deref(), Some("overlay_updated"));
        let result = execute(&executor, eraser(json!([[0.075, 0.08]]))).await;
        assert_eq!(result.output.as_deref(), Some("overlay_updated"));
        assert!(state.snapshot().is_empty());
        assert!(render(&state).is_empty());
    }

    #[tokio::test]
    async fn pixel_annotations_land_on_the_picture_the_session_sent() {
        let (ctx, mut app) = launcher();
        let executor = dry_executor(app.session.overlay.clone());
        for command in [
            json!({"type":"computer.ink","tool":"pen","points":[[640,360]]}),
            json!({"type":"box","from":{"x":320,"y":180},"to":{"x":960,"y":540}}),
        ] {
            assert!(execute(&executor, command).await.ok);
        }
        app.session.view.target = Some((vec2(3072.0, 1728.0), InputBackendKind::DryRun));
        let mut paint = |picture| {
            app.session.view.picture = picture;
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(520.0, 420.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| app.preview(ui));
            output.textures_delta.clear();
            let [.., dot, frame] = output.shapes.as_slice() else { panic!("expected two annotations") };
            let (Shape::Circle(circle), Shape::Rect(rect)) = (&dot.shape, &frame.shape) else {
                panic!("expected a dot and a box")
            };
            assert_eq!(dot.clip_rect, frame.clip_rect);
            (dot.clip_rect, circle.center, rect.rect)
        };
        let near = |a: egui::Pos2, b: egui::Pos2| (a - b).length() < 1e-3;

        let (canvas, dot, frame) = paint(Some(vec2(1280.0, 720.0)));
        assert!((canvas.aspect_ratio() - 3072.0 / 1728.0).abs() < 1e-4);
        assert!(near(dot, canvas.center()), "{dot:?} is not the centre of {canvas:?}");
        let middle = Rect::from_center_size(canvas.center(), canvas.size() * 0.5);
        assert!(near(frame.min, middle.min) && near(frame.max, middle.max), "{frame:?} is not {middle:?}");

        let (canvas, dot, frame) = paint(None);
        assert!(near(dot, canvas.lerp_inside(vec2(640.0 / 3072.0, 360.0 / 1728.0))));
        assert!(near(frame.max, canvas.lerp_inside(vec2(960.0 / 3072.0, 540.0 / 1728.0))));
    }

    #[tokio::test]
    async fn dry_run_separates_gestures_from_rejected_drawings_without_advancing_revision() {
        let state = Arc::new(OverlayState::new());
        let executor = dry_executor(state.clone());
        for gesture in ["lift", "move", "hold", "on", "off"] {
            let result =
                execute(&executor, json!({"type":"ink","tool":"pen","gesture":gesture,"points":[[10,20]]})).await;
            assert!(result.ok);
            assert_eq!(result.output.as_deref(), Some("non_drawing"));
        }
        let missing = executor.execute("missing", &CommandBody::empty(CommandKind::Ink)).await;
        assert!(!missing.ok);
        assert_eq!(missing.output.as_deref(), Some("malformed_drawing"));
        assert_eq!(missing.error.as_deref(), Some("missing ink body"));
        for (command, reason) in [
            (json!({"type":"ink","tool":"pen","points":[]}), "missing drawing points"),
            (json!({"type":"ink","tool":"text1","text":"sample"}), "missing drawing points"),
            (json!({"type":"ink","tool":"text1","points":[[1,2]]}), "missing label text"),
            (json!({"type":"ink","tool":"text1","points":[[1,2]],"text":""}), "missing label text"),
            (json!({"type":"ink","tool":"pen","points":[[1,2],[1e25,3]]}), "invalid drawing point"),
            (json!({"type":"ink","tool":"pen","points":[[1,2]],"size":-1}), "invalid drawing dimensions"),
            (
                json!({"type":"ink","tool":"text1","text":"sample","points":[[1,2]],"size":0}),
                "invalid drawing dimensions",
            ),
            (json!({"type":"ink","tool":"pen","points":[[1,2]],"size":"bad"}), "invalid drawing dimensions"),
            (json!({"type":"rect","size":[4,0]}), "invalid drawing dimensions"),
            (json!({"type":"circle","center":{"x":1,"y":2},"radius":-3}), "invalid drawing dimensions"),
        ] {
            let result = execute(&executor, command).await;
            assert!(!result.ok);
            assert_eq!(result.output.as_deref(), Some("malformed_drawing"));
            assert_eq!(result.error.unwrap(), reason);
        }
        for tool in ["bg", "selection"] {
            let result = execute(&executor, json!({"type":"ink","tool":tool,"points":[[10,20]]})).await;
            assert!(!result.ok);
            assert_eq!(result.output.as_deref(), Some("unsupported_drawing"));
            assert_eq!(result.error.unwrap(), "unsupported ink tool");
        }
        for gesture in ["copy", "cut", "paste"] {
            let result = execute(&executor, json!({"type":"ink","tool":"pen","gesture":gesture})).await;
            assert!(!result.ok);
            assert!(result.error.unwrap().ends_with("unsupported ink gesture"));
        }
        for kind in ["platter", "arc", "angle"] {
            let result = execute(&executor, json!({"type":kind})).await;
            assert!(!result.ok);
            assert!(result.error.unwrap().ends_with("unsupported drawing kind"));
        }
        let mut invalid: CommandBody =
            serde_json::from_value(json!({"type":"ink","tool":"text1","points":[[1,2]],"text":"sample"})).unwrap();
        invalid.ink.as_mut().unwrap().points[0].y = f64::NAN;
        let result = executor.execute("bad", &invalid).await;
        assert!(!result.ok);
        assert!(result.error.unwrap().ends_with("invalid drawing point"));
        assert!(state.snapshot_since(0).is_none());
        assert!(render(&state).is_empty());
    }

    #[tokio::test]
    async fn dry_run_launcher_reports_clipping_once_per_revision_without_payloads() {
        let (_guard, logs) = crate::runner::tests::capture_logs();
        let (ctx, mut app) = launcher();
        app.session.view.target = Some((vec2(400.0, 200.0), InputBackendKind::DryRun));
        let executor = dry_executor(app.session.overlay.clone());
        let private = "private-sample";
        for command in [
            json!({"type":"computer.ink","tool":"pen","points":[[123456789,456789123],[987654321,432109876]]}),
            json!({"type":"computer.ink","tool":"pen","points":[[-100,30],[30,-100]]}),
            json!({"type":"computer.ink","tool":"pen","points":[[-20,100],[420,100]]}),
            json!({"type":"computer.ink","tool":"text1","points":[[0.25,0.25]],"text":private,"drawing_id":private}),
        ] {
            let result = execute(&executor, command).await;
            assert!(result.ok);
            assert_eq!(result.output.as_deref(), Some("overlay_updated"));
        }
        let rejected = execute(&executor, json!({"type":"ink","tool":"text1","text":private})).await;
        assert!(!rejected.ok);
        assert!(!rejected.error.unwrap().contains(private));
        let shapes = render(&app.session.overlay);
        let [Shape::Path(crossing), Shape::Text(_)] = shapes.as_slice() else {
            panic!("expected clipped stroke and label")
        };
        assert_eq!(crossing.points, [pos2(0.0, 120.0), pos2(220.0, 120.0)]);
        for _ in 0..2 {
            let mut output = ctx.run_ui(Default::default(), |ui| app.preview(ui));
            output.textures_delta.clear();
            assert!(output.shapes.iter().any(|s| matches!(&s.shape, Shape::Text(t) if t.galley.text() == private)));
            assert_eq!(output.shapes.iter().filter(|s| matches!(s.shape, Shape::Path(_))).count(), 1);
        }
        assert_eq!(
            app.last_paint,
            Some((4, PaintCounts { in_bounds: 1, partial: 1, off_canvas: 2, ..Default::default() }))
        );
        let logs = logs();
        for expected in [
            "Received annotation",
            "command_kind=\"ink\"",
            "tool=Text1",
            "gesture=Stroke",
            "point_count=2",
            "coordinate_space=\"normalized\"",
            "coordinate_space=\"pixel\"",
            "coordinate_space=\"none\"",
            "Converted annotation",
            "outcome=Applied",
            "revision=4",
            "skip_reason=missing drawing points",
            "painted=2",
            "skipped=2",
            "in_bounds=1",
            "partial=1",
            "off_canvas=2",
        ] {
            assert!(logs.contains(expected), "missing {expected}");
        }
        assert_eq!(logs.matches("Painted annotations").count(), 1);
        for sensitive in [private, "123456789", "456789123", "987654321", "432109876", "computer.ink", "drawing_id"] {
            assert!(!logs.contains(sensitive));
        }
    }

    #[test]
    fn preview_skips_outlines_surrounding_the_canvas_but_keeps_their_fills() {
        let state = OverlayState::new();
        for command in [
            json!({"type":"rect","from":[-50,-50],"to":[450,250]}),
            json!({"type":"circle","center":[200,100],"radius":300}),
            json!({"type":"circle","center":[-40,-40],"radius":45}),
            json!({"type":"fill","from":[-50,-50],"to":[450,250]}),
            json!({"type":"circle","center":[200,100],"radius":300,"style":{"fill":"#fff"}}),
            json!({"type":"circle","center":[200,100],"radius":150}),
        ] {
            state.apply_command(&serde_json::from_value(command).unwrap());
        }
        let (counts, shapes) = render_with_counts(&state);
        assert_eq!(counts, PaintCounts { partial: 3, off_canvas: 3, ..Default::default() });
        let [Shape::Rect(rect), Shape::Circle(fill), Shape::Circle(outline)] = shapes.as_slice() else {
            panic!("expected two fills and one visible outline")
        };
        assert_ne!(rect.fill, Color32::TRANSPARENT);
        assert_eq!(fill.fill, Color32::WHITE);
        assert_eq!(outline.fill, Color32::TRANSPARENT);
    }

    #[tokio::test]
    async fn receipt_counts_the_points_used_by_each_drawing_kind() {
        let (_guard, logs) = crate::runner::tests::capture_logs();
        let executor = dry_executor(Arc::default());
        for (command, count, space) in [
            (json!({"type":"line","from":[1,1],"to":[80,50]}), 2, "pixel"),
            (json!({"type":"box","from":[0,0],"to":[1,1]}), 2, "normalized"),
            (json!({"type":"rect","origin":[10,20]}), 1, "pixel"),
            (json!({"type":"fill","x":20,"y":30}), 1, "pixel"),
            (json!({"type":"circle","center":[0.5,0.5]}), 1, "normalized"),
            (json!({"type":"label","at":[20,30],"text":"sample"}), 1, "pixel"),
        ] {
            let kind = command["type"].as_str().unwrap().to_owned();
            assert!(execute(&executor, command).await.ok);
            let logs = logs();
            let receipt = logs
                .lines()
                .find(|line| line.contains("Received annotation") && line.contains(&format!("command_kind=\"{kind}\"")))
                .unwrap();
            assert!(receipt.contains(&format!("point_count={count}")));
            assert!(receipt.contains(&format!("coordinate_space=\"{space}\"")));
        }
    }

    #[test]
    fn preserves_rectangle_units_before_converting_endpoints_to_size() {
        let state = OverlayState::new();
        for command in [
            json!({"type":"rect","from":{"x":1,"y":1},"to":{"x":2,"y":2}}),
            json!({"type":"box","from":{"x":2,"y":2},"to":{"x":1,"y":1}}),
            json!({"type":"rect","origin":{"x":0.5,"y":0.5}}),
            json!({"type":"fill","origin":{"x":0.5,"y":0.5},"size":[40,20]}),
        ] {
            state.apply_command(&serde_json::from_value(command).unwrap());
        }
        let shapes = render(&state);
        let [Shape::Rect(local), Shape::Rect(reversed), Shape::Rect(default_size), Shape::Rect(sized)] =
            shapes.as_slice()
        else {
            panic!("expected four rectangles")
        };
        assert_eq!(local.rect, Rect::from_min_max(pos2(10.5, 70.5), pos2(11.0, 71.0)));
        assert_eq!(reversed.rect, local.rect);
        assert_eq!(default_size.rect, Rect::from_min_size(pos2(110.0, 120.0), vec2(60.0, 30.0)));
        assert_eq!(sized.rect, Rect::from_min_size(pos2(110.0, 120.0), vec2(20.0, 10.0)));
    }

    #[test]
    fn preserves_the_supplied_label_axis() {
        let state = OverlayState::new();
        for command in [json!({"type":"label","x":200,"text":"X"}), json!({"type":"label","y":100,"text":"Y"})] {
            state.apply_command(&serde_json::from_value(command).unwrap());
        }
        let shapes = render(&state);
        let [Shape::Text(x), Shape::Text(y)] = shapes.as_slice() else { panic!("expected two labels") };
        assert_eq!(x.pos, pos2(110.0, 90.0));
        assert_eq!(y.pos, pos2(30.0, 120.0));
    }

    #[test]
    fn projects_wire_commands_in_order_and_clears_the_preview() {
        let state = OverlayState::new();
        for command in [
            json!({"type":"box","from":{"x":0.75,"y":0.5},"to":{"x":0.25,"y":0.25}}),
            json!({"type":"rect","origin":{"x":30,"y":40},"size":{"width":80,"height":50},
                   "style":{"fill":"#00ff0080","stroke":"#f00","width":6}}),
            json!({"type":"fill","x":20,"y":30,"size":[80,40],"style":{"color":"#00f"}}),
            json!({"type":"circle","center":{"x":0.5,"y":0.5},"radius":0.25,
                   "style":{"fill":"#fff","stroke":"#000","width":4}}),
            json!({"type":"line","from":{"x":1,"y":1},"to":{"x":80,"y":40}}),
            json!({"type":"polyline","points":[{"x":0,"y":0},{"x":0.5,"y":0.25},{"x":1,"y":1}],
                   "style":{"stroke":"#0f0","width":8}}),
            json!({"type":"ink","ink":{"tool":"pen","gesture":"stroke","points":[{"x":20,"y":40},{"x":50,"y":60}],
                   "color":"#f00","size":10},"style":{"color":"#fff","width":1}}),
            json!({"type":"label","at":{"x":0.25,"y":0.75},"text":"Example","style":{"color":"#fff"}}),
        ] {
            state.apply_command(&serde_json::from_value(command).unwrap());
        }
        let shapes = render(&state);
        assert_eq!(shapes, render(&state));
        let [
            Shape::Rect(outline),
            Shape::Rect(rect),
            Shape::Rect(fill),
            Shape::Circle(circle),
            Shape::Path(line),
            Shape::Path(path),
            Shape::Path(ink),
            Shape::Text(label),
        ] = shapes.as_slice()
        else {
            panic!("unexpected shapes: {shapes:?}")
        };
        assert_eq!(outline.rect, Rect::from_min_max(pos2(60.0, 95.0), pos2(160.0, 120.0)));
        assert_eq!(outline.fill, Color32::TRANSPARENT);
        assert_eq!(rect.rect, Rect::from_min_size(pos2(25.0, 90.0), vec2(40.0, 25.0)));
        assert_eq!(rect.fill, Color32::from_rgba_unmultiplied(0, 255, 0, 128));
        assert_eq!(rect.stroke, Stroke::new(3.0, Color32::RED));
        assert_eq!(fill.rect, Rect::from_min_size(pos2(20.0, 85.0), vec2(40.0, 20.0)));
        assert_eq!(fill.fill, Color32::BLUE);
        assert_eq!(fill.stroke, Stroke::NONE);
        assert_eq!(circle.center, pos2(110.0, 120.0));
        assert_eq!(circle.radius, 25.0);
        assert_eq!(circle.fill, Color32::WHITE);
        assert_eq!(circle.stroke, Stroke::new(2.0, Color32::BLACK));
        assert_eq!(line.points, [pos2(10.5, 70.5), pos2(50.0, 90.0)]);
        assert_eq!(path.points, [pos2(10.0, 70.0), pos2(110.0, 95.0), pos2(210.0, 170.0)]);
        assert_eq!(path.stroke.color, ColorMode::Solid(Color32::GREEN));
        assert_eq!(path.stroke.width, 4.0);
        assert_eq!(ink.points, [pos2(20.0, 90.0), pos2(35.0, 100.0)]);
        assert_eq!(ink.stroke.color, ColorMode::Solid(Color32::RED));
        assert_eq!(ink.stroke.width, 5.0);
        assert_eq!(label.pos, pos2(60.0, 145.0));
        assert_eq!(label.galley.text(), "Example");
        assert_eq!(label.fallback_color, Color32::WHITE);
        state.apply_command(&serde_json::from_value(json!({"type":"annotations.clear"})).unwrap());
        assert!(render(&state).is_empty());
    }

    #[test]
    fn rejects_malformed_geometry_and_paints_single_ink_points() {
        let state = OverlayState::new();
        for command in [
            json!({"type":"rect","size":[3]}),
            json!({"type":"fill","size":{"w":-3,"h":1}}),
            json!({"type":"circle","x":10,"y":10,"radius":1e100}),
            json!({"type":"polyline","points":[]}),
            json!({"type":"ink","ink":{"tool":"pen","gesture":"down","points":[{"x":100,"y":50}],
                   "color":"invalid","size":8}}),
        ] {
            state.apply_command(&serde_json::from_value(command).unwrap());
        }
        let shapes = render(&state);
        let [Shape::Circle(dot)] = shapes.as_slice() else { panic!("expected one dot") };
        assert_eq!(dot.center, pos2(60.0, 95.0));
        assert_eq!(dot.radius, 2.0);
        assert_eq!(dot.fill, Color32::from_rgb(56, 189, 248));
    }

    #[test]
    fn parses_named_and_semantic_ink_colors_with_default_fallback() {
        assert_eq!(color("blue"), Color32::from_rgb(59, 130, 246));
        assert_eq!(color("primary"), Color32::WHITE);
        assert_eq!(color(" RED "), Color32::from_rgb(239, 68, 68));
        assert_eq!(color("transparent"), Color32::TRANSPARENT);
        assert_eq!(color("invalid"), Color32::from_rgb(56, 189, 248));
    }

    #[test]
    fn limits_label_layout_on_a_character_boundary() {
        let state = OverlayState::new();
        let mut label = CommandBody::empty(CommandKind::Label);
        label.text = Some("abc".repeat(MAX_PREVIEW_LABEL_BYTES / 3) + "é");
        state.apply_command(&label);
        let shapes = render(&state);
        let [Shape::Text(label)] = shapes.as_slice() else { panic!("expected a label") };
        assert_eq!(label.galley.text(), "abc".repeat(MAX_PREVIEW_LABEL_BYTES / 3));
    }

    #[test]
    fn the_launcher_names_the_screen_window_state_but_not_for_ghosts() {
        assert_eq!(screen_label(ScreenOverlay::Active("x11")).as_deref(), Some("Screen window: x11"));
        assert_eq!(screen_label(ScreenOverlay::Off).as_deref(), Some("Screen window: off"));
        assert_eq!(screen_label(ScreenOverlay::Unavailable("any")).as_deref(), Some("Screen window: unavailable"));
        assert_eq!(screen_label(ScreenOverlay::Lost("any")).as_deref(), Some("Screen window: closed"));
        assert_eq!(screen_label(ScreenOverlay::Ghost), None);
    }

    #[test]
    fn linux_preview_stays_interactive_without_transparency() {
        for server in [DisplayServer::X11, DisplayServer::Wayland] {
            let viewport = launcher_viewport(server);
            assert_ne!(viewport.mouse_passthrough, Some(true));
            assert_ne!(viewport.transparent, Some(true));
            assert_eq!(viewport.window_level == Some(egui::WindowLevel::AlwaysOnTop), server == DisplayServer::X11);
        }
    }

    #[test]
    fn ghost_preview_hides_annotations_when_curtained_and_uses_lens_aspect() {
        let (ctx, mut app) = launcher();
        app.session.view.target = Some((vec2(640.0, 400.0), InputBackendKind::LinuxGhost));
        app.session.overlay.apply_command(
            &serde_json::from_value(json!({
                "type": "rect",
                "x": 0.25,
                "y": 0.25,
                "width": 0.5,
                "height": 0.5
            }))
            .unwrap(),
        );
        let run_preview = |app: &mut OpenDyvGui| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(pos2(0.0, 0.0), vec2(500.0, 500.0))),
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                egui::CentralPanel::default().show(ui, |ui| {
                    app.preview(ui);
                });
            });
            out.textures_delta.clear();
            out
        };

        // Uncurtained: annotation rectangle is painted.
        let _ = run_preview(&mut app);
        let painted_before = app.last_paint.map(|(_, c)| c.in_bounds + c.partial).unwrap_or(0);
        assert!(painted_before >= 1, "annotations should paint when uncurtained");

        // Curtained: annotations are suppressed on the preview.
        app.session.curtain.set(true);
        let _ = run_preview(&mut app);
        let painted_curtained = app.last_paint.map(|(_, c)| c.in_bounds + c.partial).unwrap_or(0);
        assert_eq!(painted_curtained, 0, "annotations must not paint over a curtained preview");

        // Fail-closed privacy banner also suppresses annotations.
        app.session.curtain.set(false);
        app.session.view.privacy = Some("mask source unavailable".into());
        let _ = run_preview(&mut app);
        let painted_fail_closed = app.last_paint.map(|(_, c)| c.in_bounds + c.partial).unwrap_or(0);
        assert_eq!(painted_fail_closed, 0, "annotations must not paint while fail-closed");
    }
}
