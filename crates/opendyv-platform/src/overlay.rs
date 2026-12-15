use std::collections::VecDeque;
use std::sync::Mutex;

use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, CommandStyle};

const DEFAULT_COLOR: &str = "#38BDF8";
const MAX_DRAWINGS: usize = 256;

#[derive(Debug, Clone, PartialEq)]
pub struct OverlayStyle {
    pub stroke: Option<String>,
    pub fill: Option<String>,
    pub width: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub enum OverlayDrawable {
    Rect {
        id: Option<String>,
        origin: CommandPoint,
        normalized_origin: bool,
        width: f64,
        height: f64,
        style: OverlayStyle,
    },
    Circle {
        id: Option<String>,
        center: CommandPoint,
        radius: f64,
        style: OverlayStyle,
    },
    Polyline {
        id: Option<String>,
        points: Vec<CommandPoint>,
        color: String,
        width: f64,
    },
    Label {
        id: Option<String>,
        at: CommandPoint,
        text: String,
        color: String,
    },
}

fn valid_length(value: f64) -> bool {
    value.is_finite() && value > 0.0 && value <= u32::MAX as f64
}

fn valid_point(point: &CommandPoint) -> bool {
    point.x.abs() <= u32::MAX as f64 && point.y.abs() <= u32::MAX as f64
}

pub fn normalized(point: &CommandPoint) -> bool {
    (0.0..=1.0).contains(&point.x) && (0.0..=1.0).contains(&point.y)
}

fn rectangle(cmd: &CommandBody, style: OverlayStyle) -> Option<OverlayDrawable> {
    let mut origin =
        cmd.origin.or(cmd.from).or(cmd.at).unwrap_or(CommandPoint { x: cmd.x.unwrap_or(0.0), y: cmd.y.unwrap_or(0.0) });
    let normalized_origin = normalized(&origin) && cmd.to.as_ref().is_none_or(normalized);
    let (width, height) = if let Some(to) = cmd.to {
        let dimensions = ((to.x - origin.x).abs(), (to.y - origin.y).abs());
        origin.x = origin.x.min(to.x);
        origin.y = origin.y.min(to.y);
        dimensions
    } else if let Some(size) = &cmd.size {
        if let Some(side) = size.as_f64() {
            (side, side)
        } else if let Some(pair) = size.as_array() {
            let [w, h] = pair.as_slice() else { return None };
            (w.as_f64()?, h.as_f64()?)
        } else {
            let w = size.get("width").or_else(|| size.get("w")).or_else(|| size.get("x"))?;
            let h = size.get("height").or_else(|| size.get("h")).or_else(|| size.get("y"))?;
            (w.as_f64()?, h.as_f64()?)
        }
    } else {
        (120.0, 60.0)
    };
    (valid_point(&origin) && valid_length(width) && valid_length(height)).then(|| OverlayDrawable::Rect {
        id: cmd.drawing_id.clone(),
        origin,
        normalized_origin,
        width,
        height,
        style,
    })
}

impl OverlayDrawable {
    fn from_command(cmd: &CommandBody) -> Option<Self> {
        let default = CommandStyle::default();
        let style = cmd.style.as_ref().unwrap_or(&default);
        let color = style.color.as_deref().unwrap_or(DEFAULT_COLOR);
        let stroke = style.stroke.as_deref().unwrap_or(color);
        let width = style.width.filter(|w| valid_length(*w)).unwrap_or(3.0);
        let shape_style = || {
            let filled = cmd.kind == CommandKind::Fill;
            OverlayStyle {
                stroke: if filled { style.stroke.clone() } else { Some(stroke.into()) },
                fill: style.fill.clone().or_else(|| filled.then(|| color.into())),
                width,
            }
        };
        let xy = || Some(CommandPoint { x: cmd.x?, y: cmd.y? });
        let path = |points: &[CommandPoint], color: &str, width| {
            (!points.is_empty() && points.iter().all(valid_point)).then(|| Self::Polyline {
                id: cmd.drawing_id.clone(),
                points: points.to_vec(),
                color: color.into(),
                width,
            })
        };
        match cmd.kind {
            CommandKind::Box | CommandKind::Rect | CommandKind::Fill => rectangle(cmd, shape_style()),
            CommandKind::Circle => {
                let center = cmd.center.or(cmd.at).or_else(xy).filter(valid_point)?;
                let radius = cmd.radius.unwrap_or(32.0);
                valid_length(radius).then(|| Self::Circle {
                    id: cmd.drawing_id.clone(),
                    center,
                    radius,
                    style: shape_style(),
                })
            }
            CommandKind::Line => path(&[cmd.from?, cmd.to?], stroke, width),
            CommandKind::Polyline => path(cmd.points.as_deref()?, stroke, width),
            CommandKind::Ink => {
                let ink = cmd.ink.as_ref()?;
                path(
                    &ink.points,
                    ink.color.as_deref().unwrap_or(stroke),
                    ink.size.filter(|size| valid_length(*size)).unwrap_or(width),
                )
            }
            CommandKind::Label => {
                let at = cmd
                    .at
                    .or(cmd.origin)
                    .unwrap_or(CommandPoint { x: cmd.x.unwrap_or(40.0), y: cmd.y.unwrap_or(40.0) });
                let text = cmd.text.as_ref().or(cmd.title.as_ref())?;
                let color = style
                    .color
                    .as_deref()
                    .or(style.stroke.as_deref())
                    .or(style.fill.as_deref())
                    .unwrap_or(DEFAULT_COLOR);
                (valid_point(&at) && !text.is_empty()).then(|| Self::Label {
                    id: cmd.drawing_id.clone(),
                    at,
                    text: text.clone(),
                    color: color.into(),
                })
            }
            _ => None,
        }
    }
}

#[derive(Default)]
struct Drawings {
    revision: u64,
    items: VecDeque<OverlayDrawable>,
}

#[derive(Default)]
pub struct OverlayState {
    drawings: Mutex<Drawings>,
    status_label: Mutex<Option<String>>,
}

impl OverlayState {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&self) {
        let mut drawings = self.drawings.lock().unwrap();
        if !drawings.items.is_empty() {
            drawings.items.clear();
            drawings.revision = drawings.revision.wrapping_add(1);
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
        self.drawings.lock().unwrap().items.iter().cloned().collect()
    }

    pub fn snapshot_since(&self, revision: u64) -> Option<(u64, Vec<OverlayDrawable>)> {
        let drawings = self.drawings.lock().unwrap();
        (drawings.revision != revision).then(|| (drawings.revision, drawings.items.iter().cloned().collect()))
    }

    pub fn apply_command(&self, cmd: &CommandBody) {
        if cmd.kind == CommandKind::ClearAnnotations {
            self.clear();
        } else if let Some(item) = OverlayDrawable::from_command(cmd) {
            let mut drawings = self.drawings.lock().unwrap();
            if drawings.items.len() == MAX_DRAWINGS {
                drawings.items.pop_front();
            }
            drawings.items.push_back(item);
            drawings.revision = drawings.revision.wrapping_add(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(x: f64, y: f64) -> CommandPoint {
        CommandPoint { x, y }
    }

    #[test]
    fn reversed_box_preserves_stroke_and_fill() {
        let state = OverlayState::new();
        let mut cmd = CommandBody::empty(CommandKind::Box);
        cmd.from = Some(point(110.0, 60.0));
        cmd.to = Some(point(10.0, 20.0));
        cmd.style = Some(CommandStyle {
            fill: Some("#1234".into()),
            color: Some("#fff".into()),
            stroke: Some("#abc".into()),
            width: Some(5.0),
            ..Default::default()
        });
        state.apply_command(&cmd);
        assert_eq!(
            state.snapshot(),
            [OverlayDrawable::Rect {
                id: None,
                origin: point(10.0, 20.0),
                normalized_origin: false,
                width: 100.0,
                height: 40.0,
                style: OverlayStyle { fill: Some("#1234".into()), stroke: Some("#abc".into()), width: 5.0 }
            }]
        );
    }

    #[test]
    fn revisions_track_only_drawing_changes() {
        let state = OverlayState::new();
        let mut line = CommandBody::empty(CommandKind::Line);
        line.from = Some(point(0.0, 0.0));
        state.apply_command(&line);
        line.to = Some(point(f64::NAN, 10.0));
        state.apply_command(&line);
        state.apply_command(&CommandBody::empty(CommandKind::Click));
        state.clear();
        assert!(state.snapshot_since(0).is_none());

        line.to = Some(point(20.0, 10.0));
        state.apply_command(&line);
        let (revision, items) = state.snapshot_since(0).unwrap();
        assert_eq!(revision, 1);
        assert_eq!(
            items,
            [OverlayDrawable::Polyline {
                id: None,
                points: vec![line.from.unwrap(), line.to.unwrap()],
                color: DEFAULT_COLOR.into(),
                width: 3.0,
            }]
        );
        assert!(state.snapshot_since(revision).is_none());
        state.clear();
        assert_eq!(state.snapshot_since(revision), Some((2, vec![])));
    }

    #[test]
    fn keeps_recent_drawings_in_arrival_order() {
        let state = OverlayState::new();
        let mut label = CommandBody::empty(CommandKind::Label);
        for n in 0..=MAX_DRAWINGS {
            label.title = Some(n.to_string());
            state.apply_command(&label);
        }
        let items = state.snapshot();
        assert_eq!(items.len(), MAX_DRAWINGS);
        for (index, item) in items.iter().enumerate() {
            assert!(matches!(item, OverlayDrawable::Label { text, .. } if *text == (index + 1).to_string()));
        }
    }

    #[test]
    fn clear_command_removes_drawings_but_keeps_status() {
        let state = OverlayState::new();
        state.set_status_label(Some("Ready".into()));
        let mut label = CommandBody::empty(CommandKind::Label);
        label.text = Some("Example".into());
        state.apply_command(&label);
        assert_eq!(state.snapshot().len(), 1);
        state.apply_command(&CommandBody::empty(CommandKind::ClearAnnotations));
        assert!(state.snapshot().is_empty());
        assert_eq!(state.status_label().as_deref(), Some("Ready"));
    }
}
