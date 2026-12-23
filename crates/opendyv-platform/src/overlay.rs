use std::collections::VecDeque;
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(unused_imports))]
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};
#[cfg(any(target_os = "linux", target_os = "windows"))]
use std::time::Duration;
use std::time::Instant;

use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, CommandStyle, InkGesture, InkTool};

mod desktop;
mod erase;
mod raster;

pub use desktop::{
    AnnotationCapability, DesktopOverlay, MIN_SCREEN_DRAG, OverlayLink, SELECT_TIMEOUT, SELECTING_LABEL,
    ScreenSelector, Selection, ZoneBorder, probe_desktop_annotations, probe_screen_mask_tools, screen_selection,
};
use erase::Eraser;
pub(crate) use raster::{Annotations, OverlayArea};

use crate::display::PictureSize;

const DEFAULT_COLOR: &str = "#38BDF8";
const DEFAULT_RGBA: [u8; 4] = [0x38, 0xbd, 0xf8, 255];
const DEFAULT_PICTURE: PictureSize = PictureSize { width: 1280, height: 720 };
const ERASER_WIDTH: f64 = 20.0;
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

pub fn drawing_color(value: &str) -> [u8; 4] {
    let [r, g, b] = match value.trim().to_ascii_lowercase().as_str() {
        "none" | "transparent" => return [0; 4],
        "red" => [239, 68, 68],
        "orange" => [249, 115, 22],
        "yellow" => [234, 179, 8],
        "green" => [34, 197, 94],
        "cyan" => [6, 182, 212],
        "blue" => [59, 130, 246],
        "purple" => [168, 85, 247],
        "pink" => [236, 72, 153],
        "white" | "primary" => [255, 255, 255],
        "black" => [0, 0, 0],
        "gray" | "grey" | "secondary" => [156, 163, 175],
        hex => return hex_color(hex).unwrap_or(DEFAULT_RGBA),
    };
    [r, g, b, 255]
}

fn hex_color(value: &str) -> Option<[u8; 4]> {
    let digits = value.strip_prefix('#')?;
    let spread = |nibble: u8| (nibble << 4) | nibble;
    match digits.len() {
        3 => {
            let [r, gb] = u16::from_str_radix(digits, 16).ok()?.to_be_bytes();
            Some([spread(r), spread(gb >> 4), spread(gb & 15), 255])
        }
        4 => {
            let [rg, ba] = u16::from_str_radix(digits, 16).ok()?.to_be_bytes();
            Some([spread(rg >> 4), spread(rg & 15), spread(ba >> 4), spread(ba & 15)])
        }
        6 => {
            let [_, r, g, b] = u32::from_str_radix(digits, 16).ok()?.to_be_bytes();
            Some([r, g, b, 255])
        }
        8 => Some(u32::from_str_radix(digits, 16).ok()?.to_be_bytes()),
        _ => None,
    }
}

fn rectangle_origin(cmd: &CommandBody) -> CommandPoint {
    cmd.origin.or(cmd.from).or(cmd.at).unwrap_or(CommandPoint { x: cmd.x.unwrap_or(0.0), y: cmd.y.unwrap_or(0.0) })
}

fn circle_center(cmd: &CommandBody) -> Option<CommandPoint> {
    cmd.center.or(cmd.at).or_else(|| Some(CommandPoint { x: cmd.x?, y: cmd.y? }))
}

fn label_anchor(cmd: &CommandBody) -> CommandPoint {
    cmd.at.or(cmd.origin).unwrap_or(CommandPoint { x: cmd.x.unwrap_or(40.0), y: cmd.y.unwrap_or(40.0) })
}

pub(crate) fn point_summary(cmd: &CommandBody) -> (usize, &'static str) {
    let (count, unit) = match cmd.kind {
        CommandKind::Ink => {
            let Some(ink) = &cmd.ink else { return (0, "none") };
            let unit = if ink.tool == InkTool::Text1 {
                ink.points.first().is_some_and(normalized)
            } else {
                ink.points.iter().all(normalized)
            };
            (ink.points.len(), unit)
        }
        CommandKind::Polyline => {
            let points = cmd.points.as_deref().unwrap_or_default();
            (points.len(), points.iter().all(normalized))
        }
        _ => {
            let anchors = match cmd.kind {
                CommandKind::Box | CommandKind::Rect | CommandKind::Fill => [Some(rectangle_origin(cmd)), cmd.to],
                CommandKind::Circle => [circle_center(cmd), None],
                CommandKind::Label => [Some(label_anchor(cmd)), None],
                CommandKind::Line => [cmd.from, cmd.to],
                _ => [None, None],
            };
            let mut points = anchors.iter().flatten();
            (points.clone().count(), points.all(normalized))
        }
    };
    let space = match (count, unit) {
        (0, _) => "none",
        (_, true) => "normalized",
        (_, false) => "pixel",
    };
    (count, space)
}

fn rectangle(cmd: &CommandBody, style: OverlayStyle) -> Result<OverlayDrawable, OverlayError> {
    let mut origin = rectangle_origin(cmd);
    if !valid_point(&origin) || cmd.to.as_ref().is_some_and(|p| !valid_point(p)) {
        return Err(OverlayError::InvalidPoint);
    }
    let normalized_origin = normalized(&origin) && cmd.to.as_ref().is_none_or(normalized);
    let dimensions = || {
        let size = cmd.size.as_ref()?;
        if let Some(side) = size.as_f64() {
            Some((side, side))
        } else if let Some(pair) = size.as_array() {
            let [w, h] = pair.as_slice() else { return None };
            Some((w.as_f64()?, h.as_f64()?))
        } else {
            let w = size.get("width").or_else(|| size.get("w")).or_else(|| size.get("x"))?;
            let h = size.get("height").or_else(|| size.get("h")).or_else(|| size.get("y"))?;
            Some((w.as_f64()?, h.as_f64()?))
        }
    };
    let (width, height) = if let Some(to) = cmd.to {
        let dimensions = ((to.x - origin.x).abs(), (to.y - origin.y).abs());
        origin.x = origin.x.min(to.x);
        origin.y = origin.y.min(to.y);
        dimensions
    } else if cmd.size.is_some() {
        dimensions().ok_or(OverlayError::InvalidDimensions)?
    } else {
        (120.0, 60.0)
    };
    if !valid_length(width) || !valid_length(height) {
        return Err(OverlayError::InvalidDimensions);
    }
    Ok(OverlayDrawable::Rect { id: cmd.drawing_id.clone(), origin, normalized_origin, width, height, style })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayOutcome {
    Applied,
    Erased(usize),
    Cleared,
    NonDrawing,
    Rejected(OverlayError),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum OverlayError {
    #[error("unsupported drawing kind")]
    UnsupportedKind,
    #[error("unsupported ink tool")]
    UnsupportedTool,
    #[error("unsupported ink gesture")]
    UnsupportedGesture,
    #[error("missing ink body")]
    MissingInk,
    #[error("missing drawing points")]
    MissingPoints,
    #[error("missing label text")]
    MissingText,
    #[error("invalid drawing point")]
    InvalidPoint,
    #[error("invalid drawing dimensions")]
    InvalidDimensions,
}

fn checked_length(value: Option<f64>, default: f64) -> Result<f64, OverlayError> {
    let value = value.unwrap_or(default);
    valid_length(value).then_some(value).ok_or(OverlayError::InvalidDimensions)
}

enum OverlayAction {
    Add(OverlayDrawable),
    Erase(Eraser),
    Clear,
    NonDrawing,
}

impl OverlayAction {
    fn from_command(cmd: &CommandBody) -> Result<Self, OverlayError> {
        use OverlayError::*;
        let default = CommandStyle::default();
        let style = cmd.style.as_ref().unwrap_or(&default);
        let color = style.color.as_deref().unwrap_or(DEFAULT_COLOR);
        let stroke = style.stroke.as_deref().unwrap_or(color);
        let shape_style = || -> Result<OverlayStyle, OverlayError> {
            let filled = cmd.kind == CommandKind::Fill;
            Ok(OverlayStyle {
                stroke: if filled { style.stroke.clone() } else { Some(stroke.into()) },
                fill: style.fill.clone().or_else(|| filled.then(|| color.into())),
                width: checked_length(style.width, 3.0)?,
            })
        };
        let path = |points: &[CommandPoint], color: &str, width| {
            if points.is_empty() {
                return Err(MissingPoints);
            }
            if !points.iter().all(valid_point) {
                return Err(InvalidPoint);
            }
            Ok(OverlayDrawable::Polyline {
                id: cmd.drawing_id.clone(),
                points: points.to_vec(),
                color: color.into(),
                width: checked_length(width, 3.0)?,
            })
        };
        let label = |at: CommandPoint, text: Option<&String>, color: &str| {
            if !valid_point(&at) {
                return Err(InvalidPoint);
            }
            let text = text.filter(|text| !text.trim().is_empty()).ok_or(MissingText)?;
            Ok(OverlayDrawable::Label { id: cmd.drawing_id.clone(), at, text: text.clone(), color: color.into() })
        };
        let drawable = match cmd.kind {
            CommandKind::Box | CommandKind::Rect | CommandKind::Fill => rectangle(cmd, shape_style()?)?,
            CommandKind::Circle => {
                let center = circle_center(cmd).ok_or(MissingPoints)?;
                if !valid_point(&center) {
                    return Err(InvalidPoint);
                }
                OverlayDrawable::Circle {
                    id: cmd.drawing_id.clone(),
                    center,
                    radius: checked_length(cmd.radius, 32.0)?,
                    style: shape_style()?,
                }
            }
            CommandKind::Line => {
                path(&[cmd.from.ok_or(MissingPoints)?, cmd.to.ok_or(MissingPoints)?], stroke, style.width)?
            }
            CommandKind::Polyline => path(cmd.points.as_deref().unwrap_or_default(), stroke, style.width)?,
            CommandKind::Ink => {
                let ink = cmd.ink.as_ref().ok_or(MissingInk)?;
                match ink.gesture {
                    InkGesture::Lift | InkGesture::Move | InkGesture::Hold | InkGesture::On | InkGesture::Off => {
                        return Ok(Self::NonDrawing);
                    }
                    InkGesture::Copy | InkGesture::Cut | InkGesture::Paste => return Err(UnsupportedGesture),
                    InkGesture::Stroke | InkGesture::Down => {}
                }
                if ink.size.is_some_and(|size| !valid_length(size)) || (ink.size.is_none() && cmd.size.is_some()) {
                    return Err(InvalidDimensions);
                }
                let color = ink.color.as_deref().unwrap_or(stroke);
                match ink.tool {
                    InkTool::Text1 => {
                        let (anchor, rest) = ink.points.split_first().ok_or(MissingPoints)?;
                        if !rest.iter().all(valid_point) {
                            return Err(InvalidPoint);
                        }
                        label(*anchor, ink.text.as_ref(), color)?
                    }
                    InkTool::Pen
                    | InkTool::Pen2
                    | InkTool::Pen3
                    | InkTool::Pen4
                    | InkTool::Pen5
                    | InkTool::Pen6
                    | InkTool::Pen7 => path(&ink.points, color, ink.size.or(style.width))?,
                    InkTool::Eraser => {
                        if ink.points.is_empty() {
                            return Err(MissingPoints);
                        }
                        if !ink.points.iter().all(valid_point) {
                            return Err(InvalidPoint);
                        }
                        let width = checked_length(ink.size.or(style.width), ERASER_WIDTH)?;
                        return Ok(Self::Erase(Eraser::new(ink.points.clone(), width)));
                    }
                    InkTool::Bg | InkTool::Selection => return Err(UnsupportedTool),
                }
            }
            CommandKind::Label => {
                let color = style
                    .color
                    .as_deref()
                    .or(style.stroke.as_deref())
                    .or(style.fill.as_deref())
                    .unwrap_or(DEFAULT_COLOR);
                label(label_anchor(cmd), cmd.text.as_ref().or(cmd.title.as_ref()), color)?
            }
            CommandKind::ClearAnnotations => return Ok(Self::Clear),
            _ => return Err(UnsupportedKind),
        };
        Ok(Self::Add(drawable))
    }
}

#[derive(Default)]
struct Drawings {
    revision: u64,
    updated_at: Option<Instant>,
    items: VecDeque<OverlayDrawable>,
}

/// A note from opendyv itself that the desktop window shows in the top-right corner of the
/// display. It is not a drawing: the capturer never paints it into frames, the launcher preview
/// never shows it, and clearing or erasing drawings leaves it in place.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlayNotice {
    pub title: String,
    pub detail: String,
}

pub struct OverlayState {
    drawings: Mutex<Drawings>,
    notice: Mutex<(u64, Option<OverlayNotice>)>,
    status_label: Mutex<Option<String>>,
    wake: (Mutex<u64>, Condvar),
    /// Keeps every drawing, where the default keeps the latest `MAX_DRAWINGS`. Only for drawings
    /// opendyv makes itself in bounded number, never for remote annotations.
    unbounded: bool,
}

impl Default for OverlayState {
    fn default() -> Self {
        Self {
            drawings: Mutex::default(),
            notice: Mutex::default(),
            status_label: Mutex::default(),
            wake: (Mutex::new(0), Condvar::new()),
            unbounded: false,
        }
    }
}

impl OverlayState {
    pub fn new() -> Self {
        Self::default()
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn unbounded() -> Self {
        Self { unbounded: true, ..Self::default() }
    }

    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub(crate) fn wake_seq(&self) -> u64 {
        *self.wake.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn notify(&self) {
        let mut seq = self.wake.0.lock().unwrap_or_else(|e| e.into_inner());
        *seq = seq.wrapping_add(1);
        self.wake.1.notify_all();
    }

    /// Waits up to `timeout` for `wake_seq` to advance past `seen` or for `stop` to become true.
    /// Returns `true` when `stop` is set.
    #[cfg(any(target_os = "linux", target_os = "windows"))]
    pub(crate) fn wait_for_change(&self, seen: u64, timeout: Duration, stop: &AtomicBool) -> bool {
        let mut seq = self.wake.0.lock().unwrap_or_else(|e| e.into_inner());
        let deadline = Instant::now() + timeout;
        loop {
            if stop.load(Ordering::Acquire) {
                return true;
            }
            if *seq != seen {
                return false;
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return stop.load(Ordering::Acquire);
            }
            let (next, _) = self.wake.1.wait_timeout(seq, remaining).unwrap_or_else(|e| e.into_inner());
            seq = next;
        }
    }

    pub fn clear(&self) {
        let changed = {
            let mut drawings = self.drawings.lock().unwrap();
            if !drawings.items.is_empty() {
                drawings.items.clear();
                drawings.revision = drawings.revision.wrapping_add(1);
                drawings.updated_at = Some(Instant::now());
                true
            } else {
                false
            }
        };
        if changed {
            self.notify();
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

    pub fn set_notice(&self, notice: Option<OverlayNotice>) {
        let changed = {
            let mut current = self.notice.lock().unwrap_or_else(|e| e.into_inner());
            if current.1 != notice {
                *current = (current.0.wrapping_add(1), notice);
                true
            } else {
                false
            }
        };
        if changed {
            self.notify();
        }
    }

    pub fn notice(&self) -> Option<OverlayNotice> {
        self.notice.lock().unwrap_or_else(|e| e.into_inner()).1.clone()
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn notice_since(&self, revision: u64) -> Option<(u64, Option<OverlayNotice>)> {
        let current = self.notice.lock().unwrap_or_else(|e| e.into_inner());
        (current.0 != revision).then(|| current.clone())
    }

    /// Whether the desktop window has nothing to show, neither a drawing nor the notice.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn is_blank(&self) -> bool {
        self.drawings.lock().unwrap_or_else(|e| e.into_inner()).items.is_empty() && self.notice().is_none()
    }

    pub fn snapshot(&self) -> Vec<OverlayDrawable> {
        self.drawings.lock().unwrap().items.iter().cloned().collect()
    }

    pub fn snapshot_since(&self, revision: u64) -> Option<(u64, Vec<OverlayDrawable>)> {
        let drawings = self.drawings.lock().unwrap();
        (drawings.revision != revision).then(|| (drawings.revision, drawings.items.iter().cloned().collect()))
    }

    pub(crate) fn snapshot_since_with_timestamp(
        &self,
        revision: u64,
    ) -> Option<(u64, Option<Instant>, Vec<OverlayDrawable>)> {
        let drawings = self.drawings.lock().unwrap();
        (drawings.revision != revision)
            .then(|| (drawings.revision, drawings.updated_at, drawings.items.iter().cloned().collect()))
    }

    /// Erases as if pixel coordinates addressed a 1280 x 720 picture.
    pub fn apply_command(&self, cmd: &CommandBody) -> OverlayOutcome {
        self.apply_command_on(cmd, DEFAULT_PICTURE)
    }

    pub fn apply_command_on(&self, cmd: &CommandBody, picture: PictureSize) -> OverlayOutcome {
        let action = OverlayAction::from_command(cmd);
        let mut drawings = self.drawings.lock().unwrap();
        let outcome = match action {
            Ok(OverlayAction::Clear) => {
                drawings.items.clear();
                OverlayOutcome::Cleared
            }
            Ok(OverlayAction::Add(item)) => {
                if !self.unbounded && drawings.items.len() == MAX_DRAWINGS {
                    drawings.items.pop_front();
                }
                drawings.items.push_back(item);
                OverlayOutcome::Applied
            }
            Ok(OverlayAction::Erase(eraser)) => OverlayOutcome::Erased(eraser.sweep(&mut drawings.items, picture)),
            Ok(OverlayAction::NonDrawing) => OverlayOutcome::NonDrawing,
            Err(error) => OverlayOutcome::Rejected(error),
        };
        let changed =
            matches!(outcome, OverlayOutcome::Applied | OverlayOutcome::Erased(1..) | OverlayOutcome::Cleared);
        if changed {
            drawings.revision = drawings.revision.wrapping_add(1);
            drawings.updated_at = Some(Instant::now());
        }
        let revision = drawings.revision;
        drop(drawings);
        if changed {
            self.notify();
        }
        let skip_reason = match outcome {
            OverlayOutcome::Rejected(reason) => Some(reason),
            _ => None,
        };
        tracing::debug!(
            ?outcome,
            revision,
            skip_reason = skip_reason.map(tracing::field::display),
            "Converted annotation"
        );
        outcome
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(x: f64, y: f64) -> CommandPoint {
        CommandPoint { x, y }
    }

    #[test]
    fn drawing_colors_follow_the_preview_palette() {
        assert_eq!(drawing_color("#abc"), [0xaa, 0xbb, 0xcc, 255]);
        assert_eq!(drawing_color("#1234"), [0x11, 0x22, 0x33, 0x44]);
        assert_eq!(drawing_color(" #112233 "), [0x11, 0x22, 0x33, 255]);
        assert_eq!(drawing_color("#11223344"), [0x11, 0x22, 0x33, 0x44]);
        assert_eq!(drawing_color("#+1f"), [0x00, 0x11, 0xff, 255]);
        assert_eq!(drawing_color(" RED "), [239, 68, 68, 255]);
        assert_eq!(drawing_color("Grey"), [156, 163, 175, 255]);
        assert_eq!(drawing_color("primary"), [255, 255, 255, 255]);
        for clear in ["none", "Transparent", "#fff0"] {
            assert_eq!(drawing_color(clear)[3], 0, "{clear}");
        }
        for invalid in ["", "invalid", "#12345", "112233", "#gg0000"] {
            assert_eq!(drawing_color(invalid), [56, 189, 248, 255], "{invalid}");
        }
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
