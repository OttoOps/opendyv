mod session;

use anyhow::Result;
use eframe::egui;

use opendyv_auth::resolve_credentials;
use opendyv_platform::{
    DisplayServer, InputBackendKind, OverlayDrawable, detect_display_server, detect_input_backend,
    overlay::{OverlayStyle, normalized},
};
use opendyv_protocol::{CommandPoint, MAX_EVENT_BYTES};

use crate::runner::RunOptions;
use session::Session;

const MAX_PREVIEW_LABEL_BYTES: usize = 1024;
const PROMPT_ID: &str = "launcher_prompt";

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

struct OpenDyvGui {
    icon: egui::TextureHandle,
    prompt: String,
    session: Session,
    server: DisplayServer,
    backend: InputBackendKind,
    error: Option<String>,
    revision: u64,
    drawables: Vec<OverlayDrawable>,
}

impl OpenDyvGui {
    fn new(icon: egui::TextureHandle, mut options: RunOptions, ctx: &egui::Context) -> Self {
        let initial = options.initial_prompt.take();
        let server = detect_display_server();
        let backend = if options.dry_run { InputBackendKind::DryRun } else { detect_input_backend(server) };
        let mut app = Self {
            icon,
            prompt: String::new(),
            session: Session::new(options),
            server,
            backend,
            error: None,
            revision: 0,
            drawables: Vec::new(),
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

    fn preview(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong("Annotations");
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
        let (area, painter) = ui.allocate_painter(ui.available_size(), egui::Sense::hover());
        painter.rect_filled(area.rect, 6, egui::Color32::from_rgb(10, 13, 19));
        if let Some((display, _)) = self.session.view.target {
            paint_annotations(&painter, area.rect.shrink(6.0), display, &self.drawables);
        }
    }

    fn ready(&self) -> bool {
        !self.session.active() || (self.session.view.connected && !self.session.stopping())
    }

    fn controls(&mut self, ui: &mut egui::Ui) {
        let active = self.session.active();
        let stopping = self.session.stopping();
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
            });
        });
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
            ui.small(format!("{:?} / {backend:?}", self.server));
        });
        ui.horizontal(|ui| {
            let resp = ui.add(
                egui::TextEdit::singleline(&mut PromptBuffer(&mut self.prompt))
                    .id(egui::Id::unique(PROMPT_ID))
                    .hint_text("Ask Skydive about your desktop…")
                    .desired_width(ui.available_width() - 64.0),
            );
            let send = ui.add_enabled(self.ready() && !self.prompt.trim().is_empty(), egui::Button::new("Send"));
            if send.clicked() || (self.ready() && resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter))) {
                self.send(ui.ctx());
            }
        });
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
        egui::ScrollArea::vertical().max_height(72.0).stick_to_bottom(true).show(ui, |ui| {
            for line in &view.log {
                ui.add(egui::Label::new(egui::RichText::new(line).monospace().size(11.5)).truncate());
            }
        });
    }
}

fn color(value: &str) -> egui::Color32 {
    match value.trim() {
        "none" | "transparent" => egui::Color32::TRANSPARENT,
        hex => egui::Color32::from_hex(hex).unwrap_or(egui::Color32::from_rgb(56, 189, 248)),
    }
}

fn paint_annotations(painter: &egui::Painter, bounds: egui::Rect, display: egui::Vec2, items: &[OverlayDrawable]) {
    if !bounds.is_positive() || display.min_elem() <= 0.0 {
        return;
    }
    let scale = (bounds.size() / display).min_elem();
    let canvas = egui::Rect::from_center_size(bounds.center(), display * scale);
    let painter = painter.with_clip_rect(canvas);
    let point = |p: &CommandPoint, unit: bool| {
        let pos = egui::vec2(p.x as f32, p.y as f32);
        canvas.min + if unit { pos * canvas.size() } else { pos * scale }
    };
    let stroke = |width: f64, value: &str| {
        egui::Stroke::new((width as f32 * scale).clamp(1.0, canvas.size().max_elem().max(1.0)), color(value))
    };
    let paints = |style: &OverlayStyle| {
        let fill = style.fill.as_deref().map(color).unwrap_or(egui::Color32::TRANSPARENT);
        let edge = style.stroke.as_deref().map(|s| stroke(style.width, s)).unwrap_or(egui::Stroke::NONE);
        (fill, edge)
    };
    for item in items {
        match item {
            OverlayDrawable::Rect { origin, normalized_origin, width, height, style, .. } => {
                let normalized_size = *normalized_origin && *width <= 1.0 && *height <= 1.0;
                let size = egui::vec2(*width as f32, *height as f32);
                let size = if normalized_size { size * canvas.size() } else { size * scale };
                let rect = egui::Rect::from_min_size(point(origin, *normalized_origin), size);
                let (fill, edge) = paints(style);
                painter.rect(rect, 0, fill, edge, egui::StrokeKind::Middle);
            }
            OverlayDrawable::Circle { center, radius, style, .. } => {
                let unit = normalized(center);
                let radius_scale = if unit && *radius <= 1.0 { canvas.size().min_elem() } else { scale };
                let (fill, edge) = paints(style);
                painter.circle(point(center, unit), *radius as f32 * radius_scale, fill, edge);
            }
            OverlayDrawable::Polyline { points, color, width, .. } => {
                let unit = points.iter().all(normalized);
                let pen = stroke(*width, color);
                if let [p] = points.as_slice() {
                    painter.circle_filled(point(p, unit), pen.width / 2.0, pen.color);
                } else {
                    painter.add(egui::Shape::line(points.iter().map(|p| point(p, unit)).collect(), pen));
                }
            }
            OverlayDrawable::Label { at, text, color: value, .. } => {
                painter.text(
                    point(at, normalized(at)),
                    egui::Align2::LEFT_TOP,
                    &text[..text.floor_char_boundary(MAX_PREVIEW_LABEL_BYTES)],
                    egui::FontId::proportional(13.0),
                    color(value),
                );
            }
        }
    }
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
        self.session.poll(ctx);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.session.stop();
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
                self.controls(ui);
                ui.add_space(6.0);
                self.preview(ui);
            });
    }
}

pub fn launch_gui(session_options: RunOptions) -> Result<()> {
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
            Ok(Box::new(OpenDyvGui::new(texture, session_options, &cc.egui_ctx)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("failed to start GUI: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use egui::{Color32, Event, Key, Modifiers, Rect, Shape, Stroke, epaint::color::ColorMode, pos2, vec2};
    use opendyv_platform::OverlayState;
    use opendyv_protocol::{CommandBody, CommandKind};
    use serde_json::json;

    fn launcher() -> (egui::Context, OpenDyvGui) {
        let crate::Commands::Gui(args) =
            crate::Cli::try_parse_from(["opendyv", "gui", "--dry-run", "--no-video", "--no-audio"]).unwrap().command
        else {
            unreachable!()
        };
        let ctx = egui::Context::default();
        let icon = ctx.load_texture("icon", egui::ColorImage::filled([1, 1], Color32::WHITE), Default::default());
        let app = OpenDyvGui::new(icon, args.into(), &ctx);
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
        let bounds = Rect::from_min_size(pos2(10.0, 20.0), vec2(200.0, 200.0));
        let canvas = Rect::from_min_size(pos2(10.0, 70.0), vec2(200.0, 100.0));
        let mut output = egui::Context::default().run_ui(Default::default(), |ui| {
            paint_annotations(ui.painter(), bounds, vec2(400.0, 200.0), &state.snapshot());
        });
        output.textures_delta.clear();
        output
            .shapes
            .into_iter()
            .map(|item| {
                assert_eq!(item.clip_rect, canvas);
                item.shape
            })
            .collect()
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
    fn linux_preview_stays_interactive_without_transparency() {
        for server in [DisplayServer::X11, DisplayServer::Wayland] {
            let viewport = launcher_viewport(server);
            assert_ne!(viewport.mouse_passthrough, Some(true));
            assert_ne!(viewport.transparent, Some(true));
            assert_eq!(viewport.window_level == Some(egui::WindowLevel::AlwaysOnTop), server == DisplayServer::X11);
        }
    }
}
