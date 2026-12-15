use std::sync::Arc;

use anyhow::Result;
use eframe::egui;

use opendyv_platform::{OverlayDrawable, OverlayState, collect_diagnostics};

struct OpenDyvGui {
    icon: egui::TextureHandle,
    prompt: String,
    status: String,
    signaling_url: Option<String>,
    dry_run: bool,
    overlay: Arc<OverlayState>,
    log: Vec<String>,
}

impl OpenDyvGui {
    fn new(icon: egui::TextureHandle, signaling_url: Option<String>, dry_run: bool) -> Self {
        let diag = collect_diagnostics();
        let status =
            format!("Ready • {}/{} • {:?} • {:?}", diag.os, diag.arch, diag.display_server, diag.input_backend);
        Self {
            icon,
            prompt: String::new(),
            status,
            signaling_url,
            dry_run,
            overlay: Arc::new(OverlayState::new()),
            log: vec![
                "opendyv floating launcher initialized.".into(),
                "Use `opendyv run \"<prompt>\"` for full live WebRTC streaming or submit a prompt below.".into(),
            ],
        }
    }
}

impl eframe::App for OpenDyvGui {
    fn clear_color(&self, _visuals: &egui::Visuals) -> [f32; 4] {
        [0.0, 0.0, 0.0, 0.0]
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
                ui.horizontal(|ui| {
                    ui.image((self.icon.id(), egui::Vec2::splat(24.0)));
                    ui.heading(egui::RichText::new("opendyv").color(egui::Color32::from_rgb(125, 211, 252)).strong());
                    ui.label(egui::RichText::new(&self.status).small().color(egui::Color32::LIGHT_GRAY));
                });

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let resp = ui.add(
                        egui::TextEdit::singleline(&mut self.prompt)
                            .hint_text("Ask Skydive to inspect or control your desktop...")
                            .desired_width(420.0),
                    );
                    let submitted = (resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)))
                        || ui.button("Send").clicked();
                    if submitted && !self.prompt.trim().is_empty() {
                        let text = std::mem::take(&mut self.prompt);
                        self.log.push(format!("> {text}"));
                        if let Some(url) = &self.signaling_url {
                            self.log.push(format!("(target signaling: {url}, dry_run={})", self.dry_run));
                        }
                    }
                });

                ui.add_space(6.0);
                egui::ScrollArea::vertical().max_height(140.0).show(ui, |ui| {
                    for line in &self.log {
                        ui.label(egui::RichText::new(line).monospace().size(11.5));
                    }
                });

                // Render any active overlay drawables in preview mode
                let drawables = self.overlay.snapshot();
                if !drawables.is_empty() {
                    let painter = ui.painter();
                    for item in drawables {
                        if let OverlayDrawable::Label { text, .. } = item {
                            painter.text(
                                ui.min_rect().left_bottom() + egui::vec2(8.0, -8.0),
                                egui::Align2::LEFT_BOTTOM,
                                text,
                                egui::FontId::proportional(12.0),
                                egui::Color32::from_rgb(56, 189, 248),
                            );
                        }
                    }
                }
            });
    }
}

pub fn launch_gui(signaling_url: Option<String>, dry_run: bool) -> Result<()> {
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../../../assets/icon.png"))?;
    let image = egui::ColorImage::from_rgba_unmultiplied([icon.width as usize, icon.height as usize], &icon.rgba);
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_icon(icon)
            .with_inner_size([560.0, 260.0])
            .with_transparent(true)
            .with_always_on_top()
            .with_title("opendyv - Skydive Launcher"),
        ..Default::default()
    };
    eframe::run_native(
        "opendyv",
        options,
        Box::new(move |cc| {
            let filtering = egui::TextureOptions::LINEAR.with_mipmap_mode(Some(egui::TextureFilter::Linear));
            let texture = cc.egui_ctx.load_texture("opendyv", image, filtering);
            Ok(Box::new(OpenDyvGui::new(texture, signaling_url, dry_run)))
        }),
    )
    .map_err(|e| anyhow::anyhow!("failed to start GUI: {e}"))
}
