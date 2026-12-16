use std::collections::VecDeque;

use opendyv_protocol::CommandPoint;

use super::raster::{label_extent, segment_distance};
use super::{OverlayDrawable, OverlayStyle, drawing_color, normalized};
use crate::display::PictureSize;

const MAX_ERASE_WORK: usize = 1 << 22;

type Point = (f64, f64);

pub(super) struct Eraser {
    points: Vec<CommandPoint>,
    reach: f64,
}

impl Eraser {
    pub(super) fn new(points: Vec<CommandPoint>, width: f64) -> Self {
        Self { points, reach: width / 2.0 }
    }

    pub(super) fn sweep(&self, items: &mut VecDeque<OverlayDrawable>, picture: PictureSize) -> usize {
        let picture = Picture { width: f64::from(picture.width), height: f64::from(picture.height) };
        let path = picture.path(&self.points);
        let strokes: Vec<_> = segments(&path).collect();
        let reach = Area::around(&path, self.reach);
        let (mut budget, mut skipped) = (MAX_ERASE_WORK, 0);
        let mut hits = vec![false; items.len()];
        for (index, item) in items.iter().enumerate().rev() {
            let Some(target) = Target::new(item, &picture).filter(|target| target.area().overlaps(&reach)) else {
                continue;
            };
            match budget.checked_sub(strokes.len().saturating_mul(target.segments())) {
                Some(left) => budget = left,
                None => {
                    skipped += 1;
                    continue;
                }
            }
            hits[index] = strokes.iter().any(|&(a, b)| target.touches(a, b, self.reach));
        }
        if skipped > 0 {
            tracing::warn!(skipped, "kept drawings that would take too long to test against the eraser");
        }
        let before = items.len();
        let mut hits = hits.into_iter();
        items.retain(|_| !hits.next().unwrap_or(false));
        before - items.len()
    }
}

struct Picture {
    width: f64,
    height: f64,
}

impl Picture {
    fn point(&self, p: &CommandPoint, unit: bool) -> Point {
        if unit { (p.x * self.width, p.y * self.height) } else { (p.x + 0.5, p.y + 0.5) }
    }

    fn path(&self, points: &[CommandPoint]) -> Vec<Point> {
        let unit = points.iter().all(normalized);
        points.iter().map(|p| self.point(p, unit)).collect()
    }
}

struct Area {
    low: Point,
    high: Point,
}

impl Area {
    fn around(points: &[Point], pad: f64) -> Self {
        let low = points.iter().fold((f64::INFINITY, f64::INFINITY), |(x, y), p| (x.min(p.0), y.min(p.1)));
        let high = points.iter().fold((f64::NEG_INFINITY, f64::NEG_INFINITY), |(x, y), p| (x.max(p.0), y.max(p.1)));
        Self { low: (low.0 - pad, low.1 - pad), high: (high.0 + pad, high.1 + pad) }
    }

    fn overlaps(&self, other: &Self) -> bool {
        self.low.0 <= other.high.0
            && other.low.0 <= self.high.0
            && self.low.1 <= other.high.1
            && other.low.1 <= self.high.1
    }
}

fn segments(points: &[Point]) -> impl Iterator<Item = (Point, Point)> + '_ {
    let single = (points.len() == 1).then(|| (points[0], points[0]));
    points.windows(2).map(|w| (w[0], w[1])).chain(single)
}

fn segments_distance(a: Point, b: Point, c: Point, d: Point) -> f64 {
    let cross = |o: Point, p: Point, q: Point| (p.0 - o.0) * (q.1 - o.1) - (p.1 - o.1) * (q.0 - o.0);
    if cross(a, b, c) * cross(a, b, d) < 0.0 && cross(c, d, a) * cross(c, d, b) < 0.0 {
        return 0.0;
    }
    segment_distance(a, c, d)
        .min(segment_distance(b, c, d))
        .min(segment_distance(c, a, b))
        .min(segment_distance(d, a, b))
}

fn visible(color: Option<&str>) -> bool {
    color.is_some_and(|value| drawing_color(value)[3] != 0)
}

fn half(width: f64) -> f64 {
    (width / 2.0).max(0.5)
}

fn edge(style: &OverlayStyle) -> Option<f64> {
    visible(style.stroke.as_deref()).then(|| half(style.width))
}

enum Target {
    Path { points: Vec<Point>, half: f64 },
    Box { rect: [f64; 4], fill: bool, edge: Option<f64> },
    Disc { center: Point, radius: f64, fill: bool, edge: Option<f64> },
}

impl Target {
    fn new(item: &OverlayDrawable, picture: &Picture) -> Option<Self> {
        let target = match item {
            OverlayDrawable::Rect { origin, normalized_origin, width, height, style, .. } => {
                let unit_size = *normalized_origin && *width <= 1.0 && *height <= 1.0;
                let (x, y) = picture.point(origin, *normalized_origin);
                let (w, h) =
                    if unit_size { (width * picture.width, height * picture.height) } else { (*width, *height) };
                Self::Box { rect: [x, y, x + w, y + h], fill: visible(style.fill.as_deref()), edge: edge(style) }
            }
            OverlayDrawable::Circle { center, radius, style, .. } => {
                let unit = normalized(center);
                let scale = if unit && *radius <= 1.0 { picture.width.min(picture.height) } else { 1.0 };
                Self::Disc {
                    center: picture.point(center, unit),
                    radius: radius * scale,
                    fill: visible(style.fill.as_deref()),
                    edge: edge(style),
                }
            }
            OverlayDrawable::Polyline { points, color, width, .. } if visible(Some(color)) => {
                Self::Path { points: picture.path(points), half: half(*width) }
            }
            OverlayDrawable::Label { at, text, color, .. } if visible(Some(color)) => {
                let (x, y) = if normalized(at) { (at.x * picture.width, at.y * picture.height) } else { (at.x, at.y) };
                let (w, h) = label_extent(text);
                Self::Box { rect: [x, y, x + w, y + h], fill: true, edge: None }
            }
            OverlayDrawable::Polyline { .. } | OverlayDrawable::Label { .. } => return None,
        };
        match target {
            Self::Box { fill: false, edge: None, .. } | Self::Disc { fill: false, edge: None, .. } => None,
            target => Some(target),
        }
    }

    fn area(&self) -> Area {
        match self {
            Self::Path { points, half } => Area::around(points, *half),
            Self::Box { rect: [x0, y0, x1, y1], edge, .. } => {
                Area::around(&[(*x0, *y0), (*x1, *y1)], edge.unwrap_or(0.0))
            }
            Self::Disc { center, radius, edge, .. } => Area::around(&[*center], radius + edge.unwrap_or(0.0)),
        }
    }

    fn segments(&self) -> usize {
        match self {
            Self::Path { points, .. } => points.len().saturating_sub(1).max(1),
            Self::Box { .. } => 4,
            Self::Disc { .. } => 1,
        }
    }

    fn touches(&self, a: Point, b: Point, reach: f64) -> bool {
        match self {
            Self::Path { points, half } => segments(points).any(|(c, d)| segments_distance(a, b, c, d) <= reach + half),
            Self::Box { rect: [x0, y0, x1, y1], fill, edge } => {
                let corners = [(*x0, *y0), (*x1, *y0), (*x1, *y1), (*x0, *y1)];
                let outline = (0..4)
                    .map(|i| segments_distance(a, b, corners[i], corners[(i + 1) % 4]))
                    .fold(f64::INFINITY, f64::min);
                let inside = (*x0..=*x1).contains(&a.0) && (*y0..=*y1).contains(&a.1);
                (*fill && (inside || outline <= reach + edge.unwrap_or(0.0)))
                    || edge.is_some_and(|half| outline <= reach + half)
            }
            Self::Disc { center, radius, fill, edge } => {
                let near = segment_distance(*center, a, b);
                let far = (a.0 - center.0).hypot(a.1 - center.1).max((b.0 - center.0).hypot(b.1 - center.1));
                (*fill && near <= radius + edge.unwrap_or(0.0) + reach)
                    || edge.is_some_and(|half| near <= radius + half + reach && far >= radius - half - reach)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use opendyv_protocol::{CommandBody, CommandKind, CommandStyle, InkCommand, InkGesture, InkTool};

    use super::*;
    use crate::overlay::{OverlayError, OverlayOutcome, OverlayState};

    const PICTURE: PictureSize = PictureSize { width: 1280, height: 720 };

    fn ink(tool: InkTool, points: &[(f64, f64)], size: Option<f64>) -> CommandBody {
        let mut cmd = CommandBody::empty(CommandKind::Ink);
        cmd.ink = Some(InkCommand {
            tool,
            gesture: InkGesture::Stroke,
            color: None,
            size,
            speed: None,
            points: points.iter().map(|&(x, y)| CommandPoint { x, y }).collect(),
            text: (tool == InkTool::Text1).then(|| "Click here".into()),
        });
        cmd
    }

    fn erase(state: &OverlayState, points: &[(f64, f64)], size: Option<f64>) -> OverlayOutcome {
        state.apply_command_on(&ink(InkTool::Eraser, points, size), PICTURE)
    }

    fn shape(kind: CommandKind, at: (f64, f64), style: CommandStyle) -> CommandBody {
        let circle = kind == CommandKind::Circle;
        let mut cmd = CommandBody::empty(kind);
        let at = CommandPoint { x: at.0, y: at.1 };
        if circle {
            cmd.center = Some(at);
            cmd.radius = Some(40.0);
        } else {
            cmd.from = Some(at);
            cmd.to = Some(CommandPoint { x: at.x + 100.0, y: at.y + 60.0 });
        }
        cmd.style = Some(style);
        cmd
    }

    #[test]
    fn eraser_removes_the_stroke_it_crosses_and_keeps_the_callout() {
        let state = OverlayState::new();
        state.apply_command_on(&ink(InkTool::Text1, &[(850.0, 660.0)], None), PICTURE);
        state.apply_command_on(&ink(InkTool::Pen, &[(850.0, 700.0), (920.0, 700.0)], None), PICTURE);
        let (revision, _) = state.snapshot_since(0).unwrap();

        assert_eq!(erase(&state, &[(885.0, 695.0), (885.0, 720.0)], None), OverlayOutcome::Erased(1));
        let (after, items) = state.snapshot_since(revision).unwrap();
        assert_eq!(after, revision + 1);
        assert!(matches!(items.as_slice(), [OverlayDrawable::Label { text, .. }] if text == "Click here"));

        assert_eq!(erase(&state, &[(900.0, 600.0)], None), OverlayOutcome::Erased(0));
        assert!(state.snapshot_since(after).is_none());
        assert_eq!(erase(&state, &[(900.0, 670.0)], None), OverlayOutcome::Erased(1));
        assert!(state.snapshot().is_empty());
    }

    #[test]
    fn brush_width_follows_the_ink_size() {
        let state = OverlayState::new();
        let stroke = ink(InkTool::Pen, &[(100.0, 100.0), (300.0, 100.0)], None);
        state.apply_command_on(&stroke, PICTURE);
        assert_eq!(erase(&state, &[(200.0, 113.0)], None), OverlayOutcome::Erased(0));
        assert_eq!(erase(&state, &[(200.0, 111.0)], None), OverlayOutcome::Erased(1));
        state.apply_command_on(&stroke, PICTURE);
        assert_eq!(erase(&state, &[(200.0, 120.0)], Some(50.0)), OverlayOutcome::Erased(1));
        state.apply_command_on(&stroke, PICTURE);
        let mut styled = ink(InkTool::Eraser, &[(200.0, 120.0)], None);
        styled.style = Some(CommandStyle { width: Some(50.0), ..Default::default() });
        assert_eq!(state.apply_command_on(&styled, PICTURE), OverlayOutcome::Erased(1));
    }

    #[test]
    fn eraser_compares_normalized_and_pixel_points_on_the_picture() {
        let state = OverlayState::new();
        let unit = ink(InkTool::Pen, &[(0.5, 0.25), (0.5, 0.75)], None);
        let across = ink(InkTool::Eraser, &[(620.0, 360.0), (660.0, 360.0)], None);
        state.apply_command_on(&unit, PICTURE);
        assert_eq!(
            state.apply_command_on(&across, PictureSize { width: 1600, height: 900 }),
            OverlayOutcome::Erased(0)
        );
        assert_eq!(state.apply_command_on(&across, PICTURE), OverlayOutcome::Erased(1));

        state.apply_command_on(&ink(InkTool::Pen, &[(640.0, 100.0), (640.0, 600.0)], None), PICTURE);
        let unit_eraser = ink(InkTool::Eraser, &[(0.45, 0.5), (0.55, 0.5)], None);
        assert_eq!(state.apply_command_on(&unit_eraser, PICTURE), OverlayOutcome::Erased(1));
    }

    #[test]
    fn filled_shapes_erase_anywhere_and_outlines_only_on_their_edge() {
        let state = OverlayState::new();
        let outline = CommandStyle { color: Some("#f00".into()), ..Default::default() };
        let filled = CommandStyle { fill: Some("#0f0".into()), ..Default::default() };
        state.apply_command_on(&shape(CommandKind::Box, (100.0, 100.0), outline.clone()), PICTURE);
        state.apply_command_on(&shape(CommandKind::Fill, (300.0, 100.0), filled.clone()), PICTURE);
        state.apply_command_on(&shape(CommandKind::Circle, (600.0, 130.0), outline), PICTURE);
        state.apply_command_on(&shape(CommandKind::Circle, (800.0, 130.0), filled), PICTURE);

        for centre in [(150.0, 130.0), (350.0, 130.0), (600.0, 130.0), (800.0, 130.0)] {
            erase(&state, &[centre], Some(4.0));
        }
        let kept = state.snapshot();
        assert_eq!(kept.len(), 2);
        assert!(matches!(&kept[0], OverlayDrawable::Rect { origin, .. } if origin.x == 100.0));
        assert!(matches!(&kept[1], OverlayDrawable::Circle { center, .. } if center.x == 600.0));

        assert_eq!(erase(&state, &[(100.0, 120.0), (100.0, 140.0)], Some(4.0)), OverlayOutcome::Erased(1));
        assert_eq!(erase(&state, &[(560.0, 120.0), (560.0, 140.0)], Some(4.0)), OverlayOutcome::Erased(1));
        assert!(state.snapshot().is_empty());
    }

    #[test]
    fn invisible_and_costly_drawings_stay() {
        let state = OverlayState::new();
        let hidden = CommandStyle { color: Some("none".into()), ..Default::default() };
        state.apply_command_on(&shape(CommandKind::Box, (100.0, 100.0), hidden), PICTURE);
        let zigzag: Vec<_> = (0..3000).map(|i| (f64::from(i % 2) * 1000.0, f64::from(i))).collect();
        state.apply_command_on(&ink(InkTool::Pen, &zigzag, None), PICTURE);
        state.apply_command_on(&ink(InkTool::Pen, &[(0.0, 10.0), (1000.0, 10.0)], None), PICTURE);
        let sweep: Vec<_> = (0..3000).map(|i| (100.0 + f64::from(i % 2) * 20.0, f64::from(i))).collect();
        assert_eq!(erase(&state, &sweep, None), OverlayOutcome::Erased(1));
        assert_eq!(state.snapshot().len(), 2);
    }

    #[test]
    fn malformed_erasers_change_nothing() {
        let state = OverlayState::new();
        state.apply_command_on(&ink(InkTool::Pen, &[(10.0, 10.0)], None), PICTURE);
        let mut no_ink = CommandBody::empty(CommandKind::Ink);
        no_ink.size = Some(serde_json::json!(4));
        for (cmd, error) in [
            (ink(InkTool::Eraser, &[], None), OverlayError::MissingPoints),
            (ink(InkTool::Eraser, &[(10.0, f64::NAN)], None), OverlayError::InvalidPoint),
            (ink(InkTool::Eraser, &[(10.0, 10.0)], Some(0.0)), OverlayError::InvalidDimensions),
            (ink(InkTool::Bg, &[(10.0, 10.0)], None), OverlayError::UnsupportedTool),
            (ink(InkTool::Selection, &[(10.0, 10.0)], None), OverlayError::UnsupportedTool),
        ] {
            assert_eq!(state.apply_command_on(&cmd, PICTURE), OverlayOutcome::Rejected(error));
        }
        assert_eq!(state.snapshot().len(), 1);
        assert_eq!(state.snapshot_since(0).unwrap().0, 1);
    }
}
