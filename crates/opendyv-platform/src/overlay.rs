use std::sync::Mutex;

use opendyv_protocol::{CommandBody, CommandKind, CommandPoint};

#[derive(Debug, Clone)]
pub enum OverlayDrawable {
    Rect { id: Option<String>, origin: CommandPoint, width: f64, height: f64, color: String, filled: bool },
    Circle { id: Option<String>, center: CommandPoint, radius: f64, color: String },
    Polyline { id: Option<String>, points: Vec<CommandPoint>, color: String, width: f64 },
    Label { id: Option<String>, at: CommandPoint, text: String, color: String },
}

/// Shared cross-platform drawing/ink overlay state updated by Skydive commands
/// and rendered by the native overlay window.
#[derive(Default)]
pub struct OverlayState {
    drawables: Mutex<Vec<OverlayDrawable>>,
    status_label: Mutex<Option<String>>,
}

impl OverlayState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        if let Ok(mut d) = self.drawables.lock() {
            d.clear();
        }
    }

    pub fn set_status_label(&self, label: Option<String>) {
        if let Ok(mut s) = self.status_label.lock() {
            *s = label;
        }
    }

    pub fn status_label(&self) -> Option<String> {
        self.status_label.lock().ok().and_then(|s| s.clone())
    }

    pub fn snapshot(&self) -> Vec<OverlayDrawable> {
        self.drawables.lock().map(|d| d.clone()).unwrap_or_default()
    }

    pub fn apply_command(&self, cmd: &CommandBody) {
        let color = cmd
            .style
            .as_ref()
            .and_then(|s| s.color.clone().or_else(|| s.stroke.clone()))
            .unwrap_or_else(|| "#38BDF8".to_string());
        let width = cmd.style.as_ref().and_then(|s| s.width).unwrap_or(3.0);

        let drawable = match &cmd.kind {
            CommandKind::Box | CommandKind::Rect | CommandKind::Fill => {
                let origin = cmd
                    .origin
                    .or(cmd.from)
                    .unwrap_or(CommandPoint { x: cmd.x.unwrap_or(0.0), y: cmd.y.unwrap_or(0.0) });
                let (w, h) = if let Some(to) = cmd.to {
                    ((to.x - origin.x).abs(), (to.y - origin.y).abs())
                } else {
                    (120.0, 60.0)
                };
                Some(OverlayDrawable::Rect {
                    id: cmd.drawing_id.clone(),
                    origin,
                    width: w,
                    height: h,
                    color,
                    filled: matches!(cmd.kind, CommandKind::Fill),
                })
            }
            CommandKind::Circle => cmd.center.map(|center| OverlayDrawable::Circle {
                id: cmd.drawing_id.clone(),
                center,
                radius: cmd.radius.unwrap_or(32.0),
                color,
            }),
            CommandKind::Line => match (cmd.from, cmd.to) {
                (Some(from), Some(to)) => {
                    Some(OverlayDrawable::Polyline { id: cmd.drawing_id.clone(), points: vec![from, to], color, width })
                }
                _ => None,
            },
            CommandKind::Polyline => cmd.points.clone().map(|points| OverlayDrawable::Polyline {
                id: cmd.drawing_id.clone(),
                points,
                color,
                width,
            }),
            CommandKind::Ink => cmd.ink.as_ref().map(|ink| OverlayDrawable::Polyline {
                id: cmd.drawing_id.clone(),
                points: ink.points.clone(),
                color: ink.color.clone().unwrap_or(color),
                width: ink.size.unwrap_or(width),
            }),
            CommandKind::Label => {
                let at = cmd
                    .at
                    .or(cmd.origin)
                    .unwrap_or(CommandPoint { x: cmd.x.unwrap_or(40.0), y: cmd.y.unwrap_or(40.0) });
                let text = cmd.text.clone().or_else(|| cmd.title.clone()).unwrap_or_default();
                Some(OverlayDrawable::Label { id: cmd.drawing_id.clone(), at, text, color })
            }
            _ => None,
        };

        if let Some(item) = drawable
            && let Ok(mut list) = self.drawables.lock()
        {
            list.push(item);
        }
    }
}
