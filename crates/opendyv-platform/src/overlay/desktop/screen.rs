use std::sync::{Arc, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, CommandStyle};

use super::{AnnotationCapability, NO_ANSWER, NO_THREAD, OverlayState, START_TIMEOUT, STOP_TIMEOUT};
use crate::display::DisplayInfo;
use crate::privacy::{NormalizedRect, Outline, PrivacyPolicyHandle, RegionKind, ScreenGuard};

/// How far, in window pixels at scale 1, a drag has to go before it draws a zone.
pub const MIN_SCREEN_DRAG: f64 = 8.0;
/// The selector closes by itself after this long, so a forgotten one never keeps the stream masked.
pub const SELECT_TIMEOUT: Duration = Duration::from_secs(120);
pub const SELECTING_LABEL: &str = "Selecting a mask zone";
const HINT: &str = "Drag to draw a mask zone. Esc or right-click cancels.";
const TINT: &str = "#0A0D1340";
const HINT_INK: &str = "#F8FAFC";
const EXCLUDE_INK: &str = "#EB5757";
const SPOTLIGHT_INK: &str = "#56CC96";
const CURTAIN_INK: &str = "#F2C94C";
const BAND_ALPHA: &str = "38";
const BORDER_ALPHA: &str = "B0";
/// The border's width in display pixels, and the gap that keeps it off a zone's edge.
const BORDER: f64 = 2.0;
const GAP: f64 = 1.0;
/// How far the guard around each border line reaches past it, for drawing that blurs its edges.
const SPILL: f64 = 1.0;
#[cfg(not(target_os = "linux"))]
pub(super) const NOT_LINUX: &str = "on-screen mask tools are only drawn on Linux so far";

/// Input the selection window received, in window pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Pointer {
    Press(f64, f64),
    Motion(f64, f64),
    Release(f64, f64),
    Cancel,
}

/// A rubber band drawn over a window `size` pixels across, that scales `scale` window pixels to
/// one display point.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Rubber {
    size: (f64, f64),
    scale: f64,
    from: Option<(f64, f64)>,
    to: (f64, f64),
}

/// What one input did to the band.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum Step {
    Idle,
    Moved,
    Drawn(NormalizedRect),
    Cancelled,
}

impl Rubber {
    pub(super) fn new(size: (usize, usize), scale: f64) -> Self {
        Self { size: (size.0 as f64, size.1 as f64), scale: scale.max(1.0), from: None, to: (0.0, 0.0) }
    }

    pub(super) fn resize(&mut self, size: (usize, usize), scale: f64) {
        let size = (size.0 as f64, size.1 as f64);
        if size != self.size {
            *self = Self { size, scale: scale.max(1.0), from: None, to: (0.0, 0.0) };
        }
    }

    fn clamp(&self, (x, y): (f64, f64)) -> (f64, f64) {
        (x.clamp(0.0, self.size.0), y.clamp(0.0, self.size.1))
    }

    pub(super) fn feed(&mut self, input: Pointer) -> Step {
        match input {
            Pointer::Cancel => Step::Cancelled,
            Pointer::Press(x, y) => {
                self.from = Some(self.clamp((x, y)));
                self.to = self.clamp((x, y));
                Step::Moved
            }
            Pointer::Motion(x, y) if self.from.is_some() => {
                self.to = self.clamp((x, y));
                Step::Moved
            }
            Pointer::Motion(..) => Step::Idle,
            Pointer::Release(x, y) => {
                let Some(from) = self.from.take() else { return Step::Idle };
                self.to = self.clamp((x, y));
                match self.rect(from, self.to) {
                    Some(rect) => Step::Drawn(rect),
                    None => Step::Moved,
                }
            }
        }
    }

    fn rect(&self, from: (f64, f64), to: (f64, f64)) -> Option<NormalizedRect> {
        screen_selection(from, to, self.size, self.scale)
    }

    /// The band while a drag is under way, as fractions of the window.
    fn band(&self) -> Option<((f64, f64), (f64, f64))> {
        let (x0, y0) = self.from?;
        let (x1, y1) = self.to;
        let (w, h) = self.size;
        (w > 0.0 && h > 0.0).then(|| ((x0.min(x1) / w, y0.min(y1) / h), (x0.max(x1) / w, y0.max(y1) / h)))
    }
}

/// The zone a drag from `from` to `to` draws on a window `size` pixels across that scales `scale`
/// pixels to one display point, as fractions of the window, or `None` when the drag is shorter
/// than `MIN_SCREEN_DRAG` points either way. Both ends are clamped to the window.
pub fn screen_selection(from: (f64, f64), to: (f64, f64), (w, h): (f64, f64), scale: f64) -> Option<NormalizedRect> {
    if w <= 0.0 || h <= 0.0 {
        return None;
    }
    let clamp = |(x, y): (f64, f64)| (x.clamp(0.0, w), y.clamp(0.0, h));
    let ((x0, y0), (x1, y1)) = (clamp(from), clamp(to));
    let least = MIN_SCREEN_DRAG * scale.max(1.0);
    let (width, height) = ((x1 - x0).abs(), (y1 - y0).abs());
    if width < least || height < least {
        return None;
    }
    NormalizedRect::new(x0.min(x1) / w, y0.min(y1) / h, width / w, height / h).ok()
}

fn fill(from: (f64, f64), to: (f64, f64), color: String) -> CommandBody {
    let mut fill = CommandBody::empty(CommandKind::Fill);
    fill.from = Some(CommandPoint { x: from.0, y: from.1 });
    fill.to = Some(CommandPoint { x: to.0, y: to.1 });
    fill.style = Some(CommandStyle { color: Some(color), ..Default::default() });
    fill
}

fn ink(kind: RegionKind) -> &'static str {
    match kind {
        RegionKind::Exclude => EXCLUDE_INK,
        RegionKind::Spotlight => SPOTLIGHT_INK,
    }
}

/// Draws the selection window: a faint tint, the hint, and the band.
fn draw_selection(overlay: &OverlayState, rubber: &Rubber, kind: RegionKind) {
    overlay.clear();
    overlay.apply_command(&fill((0.0, 0.0), (1.0, 1.0), TINT.into()));
    let mut hint = CommandBody::empty(CommandKind::Label);
    hint.at = Some(CommandPoint { x: 0.02, y: 0.03 });
    hint.text = Some(HINT.into());
    hint.style = Some(CommandStyle { color: Some(HINT_INK.into()), ..Default::default() });
    overlay.apply_command(&hint);
    if let Some((from, to)) = rubber.band() {
        let mut band = fill(from, to, format!("{}{BAND_ALPHA}", ink(kind)));
        band.style = Some(CommandStyle {
            color: Some(format!("{}{BAND_ALPHA}", ink(kind))),
            stroke: Some(ink(kind).into()),
            width: Some(2.0),
            ..Default::default()
        });
        overlay.apply_command(&band);
    }
}

/// What came of a selection.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Selection {
    /// The zone drawn, as fractions of the display.
    Drawn(NormalizedRect),
    Cancelled,
    Failed(&'static str),
}

/// A see-through window over one display that takes the pointer and keyboard until the user
/// drags out a zone or cancels. From before it opens until after it closes, a guard masks the
/// whole display in capture and refuses every input command there, so the model can neither see
/// the window nor drive it. Dropping the selector cancels it.
pub struct ScreenSelector {
    stop: mpsc::Sender<()>,
    outcome: mpsc::Receiver<Selection>,
    finished: mpsc::Receiver<()>,
    done: Option<Selection>,
}

impl ScreenSelector {
    /// Opens the window over `display` for a zone of `kind`, or says why it cannot. `woken` runs
    /// on the window's thread once the selection ends, so a caller can poll for it.
    pub fn start(
        display: &DisplayInfo,
        policy: &PrivacyPolicyHandle,
        kind: RegionKind,
        woken: impl Fn() + Send + 'static,
    ) -> Result<Self, &'static str> {
        let (stop, stopped) = mpsc::channel();
        let (ready_tx, ready) = mpsc::sync_channel(1);
        let (outcome_tx, outcome) = mpsc::channel();
        let (done, finished) = mpsc::sync_channel(1);
        let display = display.clone();
        let policy = policy.clone();
        thread::Builder::new()
            .name("opendyv-mask-selector".into())
            .spawn(move || {
                let guard = match policy.guard_display(&display, SELECTING_LABEL) {
                    Ok(guard) => guard,
                    Err(reason) => {
                        let _ = ready_tx.send(Err(reason));
                        let _ = done.send(());
                        return;
                    }
                };
                let selection = select(&display, kind, &stopped, &ready_tx);
                guard.release_at(Instant::now());
                if let Some(selection) = selection {
                    let _ = outcome_tx.send(selection);
                    woken();
                }
                let _ = done.send(());
            })
            .map_err(|_| NO_THREAD)?;
        match ready.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => Ok(Self { stop, outcome, finished, done: None }),
            Ok(Err(reason)) => Err(reason),
            Err(_) => {
                let _ = stop.send(());
                Err(NO_ANSWER)
            }
        }
    }

    /// The outcome once the selection has ended, and `None` while it runs.
    pub fn poll(&mut self) -> Option<Selection> {
        if self.done.is_none() {
            self.done = match self.outcome.try_recv() {
                Ok(selection) => Some(selection),
                Err(mpsc::TryRecvError::Empty) => None,
                Err(mpsc::TryRecvError::Disconnected) => Some(Selection::Failed(NO_ANSWER)),
            };
        }
        self.done
    }
}

impl Drop for ScreenSelector {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if self.finished.recv_timeout(STOP_TIMEOUT).is_err() {
            tracing::warn!("Mask selector window did not close in time");
        }
    }
}

fn whole() -> NormalizedRect {
    NormalizedRect::new(0.0, 0.0, 1.0, 1.0).expect("the whole display")
}

type Ready = mpsc::SyncSender<Result<(), &'static str>>;

#[cfg(not(target_os = "linux"))]
fn select(_: &DisplayInfo, _: RegionKind, _: &mpsc::Receiver<()>, ready: &Ready) -> Option<Selection> {
    let _ = ready.send(Err(NOT_LINUX));
    None
}

/// Runs the selection window until the user ends it, the caller stops it, or it times out, and
/// returns the outcome; `None` when the window never opened or the caller stopped it.
#[cfg(target_os = "linux")]
fn select(display: &DisplayInfo, kind: RegionKind, stop: &mpsc::Receiver<()>, ready: &Ready) -> Option<Selection> {
    use super::Sheet;

    let mut surface = match super::open_screen(display, true) {
        Ok(surface) => surface,
        Err(reason) => {
            let _ = ready.send(Err(reason));
            return None;
        }
    };
    if ready.send(Ok(())).is_err() {
        return None;
    }
    let overlay = Arc::new(OverlayState::new());
    let mut sheet = Sheet::new(Arc::clone(&overlay));
    let picture = (display.width as usize, display.height as usize);
    let mut rubber = Rubber::new(surface.size(), surface.scale());
    draw_selection(&overlay, &rubber, kind);
    let started = Instant::now();
    let mut repaint = true;
    loop {
        repaint |= match surface.pump() {
            Ok(repaint) => repaint,
            Err(reason) => return Some(Selection::Failed(reason)),
        };
        rubber.resize(surface.size(), surface.scale());
        for input in surface.take_input() {
            match rubber.feed(input) {
                Step::Idle => {}
                Step::Moved => draw_selection(&overlay, &rubber, kind),
                Step::Drawn(rect) => return Some(Selection::Drawn(rect)),
                Step::Cancelled => return Some(Selection::Cancelled),
            }
        }
        let (width, height) = surface.size();
        let changed = sheet.update_within(width, height, picture, None);
        let dirty = if repaint { vec![super::Rect { x: 0, y: 0, width, height }] } else { changed };
        if !dirty.is_empty() {
            match surface.present(&sheet, &dirty) {
                Ok(shown) => repaint = !shown,
                Err(reason) => return Some(Selection::Failed(reason)),
            }
        }
        if started.elapsed() >= SELECT_TIMEOUT {
            return Some(Selection::Cancelled);
        }
        match stop.recv_timeout(super::TICK) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            _ => return None,
        }
    }
}

/// Whether this desktop can show the on-screen mask selector and border so that capture is sure
/// to leave them out: an X11 desktop with a compositing manager, or a wlroots compositor with
/// wlr-layer-shell. GNOME and KDE Wayland are refused.
pub fn probe_screen_mask_tools(display: Option<&DisplayInfo>) -> AnnotationCapability {
    super::probe_screen(display, Instant::now() + super::PROBE_TIMEOUT)
}

/// One line of the border, and the area its guard covers, as fractions of the display.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Line {
    drawn: NormalizedRect,
    guarded: NormalizedRect,
    color: &'static str,
}

/// The lines that outline `outlines` on a `width` x `height` display. An exclusion's border runs
/// just inside it and a spotlight's just outside, so both lie where capture masks anyway, and the
/// curtain's runs around the display's edge.
pub(super) fn border_lines(outlines: &[Outline], (width, height): (f64, f64)) -> Vec<Line> {
    if width <= 0.0 || height <= 0.0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    for outline in outlines {
        let (rect, inside, color) = match *outline {
            Outline::Exclude(rect) => (rect, true, EXCLUDE_INK),
            Outline::Spotlight(rect) => (rect, false, SPOTLIGHT_INK),
            Outline::Curtain => (whole(), true, CURTAIN_INK),
        };
        let (x0, y0) = (rect.x() * width, rect.y() * height);
        let (x1, y1) = ((rect.x() + rect.width()) * width, (rect.y() + rect.height()) * height);
        let reach = GAP + BORDER;
        let (outer, inner) = if inside {
            ((x0 + GAP, y0 + GAP, x1 - GAP, y1 - GAP), (x0 + reach, y0 + reach, x1 - reach, y1 - reach))
        } else {
            ((x0 - reach, y0 - reach, x1 + reach, y1 + reach), (x0 - GAP, y0 - GAP, x1 + GAP, y1 + GAP))
        };
        let (ox0, oy0, ox1, oy1) = outer;
        let (ix0, iy0, ix1, iy1) = inner;
        if ix0 >= ix1 || iy0 >= iy1 {
            continue;
        }
        let strips = [(ox0, oy0, ox1, iy0), (ox0, iy1, ox1, oy1), (ox0, iy0, ix0, iy1), (ix1, iy0, ox1, iy1)];
        for (sx0, sy0, sx1, sy1) in strips {
            let unit = |(a, b, c, d): (f64, f64, f64, f64)| {
                let (a, b) = (a.clamp(0.0, width), b.clamp(0.0, height));
                let (c, d) = (c.clamp(0.0, width), d.clamp(0.0, height));
                NormalizedRect::new(a / width, b / height, (c - a) / width, (d - b) / height)
                    .ok()
                    .filter(|rect| rect.width() > 0.0 && rect.height() > 0.0)
            };
            let Some(drawn) = unit((sx0, sy0, sx1, sy1)) else { continue };
            let Some(guarded) = unit((sx0 - SPILL, sy0 - SPILL, sx1 + SPILL, sy1 + SPILL)) else { continue };
            lines.push(Line { drawn, guarded, color });
        }
    }
    lines
}

fn draw_border(overlay: &OverlayState, lines: &[Line]) {
    overlay.clear();
    for line in lines {
        let rect = line.drawn;
        let to = (rect.x() + rect.width(), rect.y() + rect.height());
        overlay.apply_command(&fill((rect.x(), rect.y()), to, format!("{}{BORDER_ALPHA}", line.color)));
    }
}

/// A click-through window over one display that outlines the mask zones, spotlights and curtain
/// for the user. Every line is guarded before it is drawn and stays guarded until it is off the
/// screen, so capture never shows it and no input lands on it.
pub struct ZoneBorder {
    stop: mpsc::Sender<()>,
    finished: mpsc::Receiver<()>,
}

impl ZoneBorder {
    /// Opens the border over `display`, following `policy`. `lost` runs if the window closes
    /// before the border is dropped.
    pub fn start(
        display: &DisplayInfo,
        policy: &PrivacyPolicyHandle,
        lost: impl FnOnce(&'static str) + Send + 'static,
    ) -> Result<Self, &'static str> {
        let (stop, stopped) = mpsc::channel();
        let (ready_tx, ready) = mpsc::sync_channel(1);
        let (done, finished) = mpsc::sync_channel(1);
        let display = display.clone();
        let policy = policy.clone();
        thread::Builder::new()
            .name("opendyv-zone-border".into())
            .spawn(move || {
                if let Some(reason) = outline(&display, &policy, &stopped, &ready_tx) {
                    lost(reason);
                }
                let _ = done.send(());
            })
            .map_err(|_| NO_THREAD)?;
        match ready.recv_timeout(START_TIMEOUT) {
            Ok(Ok(())) => Ok(Self { stop, finished }),
            Ok(Err(reason)) => Err(reason),
            Err(_) => {
                let _ = stop.send(());
                Err(NO_ANSWER)
            }
        }
    }
}

impl Drop for ZoneBorder {
    fn drop(&mut self) {
        let _ = self.stop.send(());
        if self.finished.recv_timeout(STOP_TIMEOUT).is_err() {
            tracing::warn!("Mask zone border window did not close in time");
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn outline(_: &DisplayInfo, _: &PrivacyPolicyHandle, _: &mpsc::Receiver<()>, ready: &Ready) -> Option<&'static str> {
    let _ = ready.send(Err(NOT_LINUX));
    None
}

/// The guards held for the border's lines, each with the line it covers.
#[derive(Default)]
pub(super) struct Guarded(Vec<(Line, ScreenGuard)>);

impl Guarded {
    /// Guards every line in `lines` that is not guarded yet, and fails when one cannot be.
    pub(super) fn cover(
        &mut self,
        lines: &[Line],
        display: &DisplayInfo,
        policy: &PrivacyPolicyHandle,
    ) -> Result<(), &'static str> {
        for line in lines {
            if !self.0.iter().any(|(held, _)| held == line) {
                self.0.push((*line, policy.guard(display, line.guarded, "")?));
            }
        }
        Ok(())
    }

    /// Ends the guards of lines not in `shown`, which were on the screen until `shown_until`.
    pub(super) fn keep(&mut self, shown: &[Line], shown_until: Instant) {
        let (kept, gone): (Vec<_>, Vec<_>) =
            std::mem::take(&mut self.0).into_iter().partition(|(line, _)| shown.contains(line));
        self.0 = kept;
        for (_, guard) in gone {
            guard.release_at(shown_until);
        }
    }

    #[cfg(test)]
    pub(super) fn lines(&self) -> Vec<Line> {
        self.0.iter().map(|(line, _)| *line).collect()
    }
}

/// Keeps the border in step with the policy until `stop`, and returns why it closed when that
/// came first.
#[cfg(target_os = "linux")]
fn outline(
    display: &DisplayInfo,
    policy: &PrivacyPolicyHandle,
    stop: &mpsc::Receiver<()>,
    ready: &Ready,
) -> Option<&'static str> {
    use super::Sheet;

    let mut surface = match super::open_screen(display, false) {
        Ok(surface) => surface,
        Err(reason) => {
            let _ = ready.send(Err(reason));
            return None;
        }
    };
    if ready.send(Ok(())).is_err() {
        return None;
    }
    let overlay = Arc::new(OverlayState::unbounded());
    let mut sheet = Sheet::new(Arc::clone(&overlay));
    let picture = (display.width as usize, display.height as usize);
    let size = (f64::from(display.width), f64::from(display.height));
    let mut guarded = Guarded::default();
    let mut wanted: Option<Vec<Line>> = None;
    let mut pending: Option<Vec<Line>> = None;
    let mut repaint = true;
    let reason = loop {
        repaint |= match surface.pump() {
            Ok(repaint) => repaint,
            Err(reason) => break Some(reason),
        };
        let lines = border_lines(&policy.load().outlines(display, Instant::now()), size);
        if wanted.as_ref() != Some(&lines) {
            if let Err(reason) = guarded.cover(&lines, display, policy) {
                break Some(reason);
            }
            draw_border(&overlay, &lines);
            pending = Some(lines.clone());
            wanted = Some(lines);
        }
        let (width, height) = surface.size();
        let changed = sheet.update_within(width, height, picture, None);
        let dirty = if repaint { vec![super::Rect { x: 0, y: 0, width, height }] } else { changed };
        if !dirty.is_empty() {
            match surface.present(&sheet, &dirty) {
                Ok(true) => {
                    repaint = false;
                    if let Some(shown) = pending.take() {
                        guarded.keep(&shown, Instant::now());
                    }
                }
                Ok(false) => repaint = true,
                Err(reason) => break Some(reason),
            }
        }
        match stop.recv_timeout(super::TICK) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            _ => break None,
        }
    };
    drop(surface);
    guarded.keep(&[], Instant::now());
    reason
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::{GUARD_LINGER, PrivacyPolicy, PrivacyProfile};

    fn unit(x: f64, y: f64, w: f64, h: f64) -> NormalizedRect {
        NormalizedRect::new(x, y, w, h).unwrap()
    }

    #[test]
    fn drags_project_onto_the_display_at_any_scale() {
        for (size, scale) in [((1920, 1080), 1.0), ((3840, 2160), 2.0), ((1280, 1024), 1.0), ((2560, 1600), 1.5)] {
            let (w, h) = (size.0 as f64, size.1 as f64);
            let mut rubber = Rubber::new(size, scale);
            assert_eq!(rubber.feed(Pointer::Press(0.75 * w, 0.5 * h)), Step::Moved);
            assert_eq!(rubber.feed(Pointer::Motion(0.6 * w, 0.4 * h)), Step::Moved);
            let Step::Drawn(rect) = rubber.feed(Pointer::Release(0.25 * w, 0.25 * h)) else {
                panic!("a drag across a quarter of the display draws a zone at {size:?}");
            };
            for (got, want) in
                [rect.x(), rect.y(), rect.width(), rect.height()].into_iter().zip([0.25, 0.25, 0.5, 0.25])
            {
                assert!((got - want).abs() < 1e-12, "{size:?}: {got} != {want}");
            }
        }
    }

    #[test]
    fn drags_past_the_window_stop_at_its_edges() {
        let mut rubber = Rubber::new((1000, 500), 1.0);
        rubber.feed(Pointer::Press(-40.0, 250.0));
        assert_eq!(rubber.feed(Pointer::Release(1200.0, 900.0)), Step::Drawn(unit(0.0, 0.5, 1.0, 0.5)));
    }

    #[test]
    fn short_drags_draw_nothing_and_keep_the_selector_open() {
        for scale in [1.0, 2.0] {
            let least = MIN_SCREEN_DRAG * scale;
            let mut rubber = Rubber::new((1920, 1080), scale);
            rubber.feed(Pointer::Press(100.0, 100.0));
            assert_eq!(rubber.feed(Pointer::Release(100.0 + least - 0.5, 400.0)), Step::Moved, "too narrow");
            rubber.feed(Pointer::Press(100.0, 100.0));
            assert_eq!(rubber.feed(Pointer::Release(400.0, 100.0 + least - 0.5)), Step::Moved, "too short");
            rubber.feed(Pointer::Press(100.0, 100.0));
            assert!(matches!(rubber.feed(Pointer::Release(100.0 + least, 100.0 + least)), Step::Drawn(_)));
        }
    }

    #[test]
    fn escape_cancels_and_stray_input_is_ignored() {
        let mut rubber = Rubber::new((800, 600), 1.0);
        assert_eq!(rubber.feed(Pointer::Motion(10.0, 10.0)), Step::Idle);
        assert_eq!(rubber.feed(Pointer::Release(10.0, 10.0)), Step::Idle, "a release with no press draws nothing");
        rubber.feed(Pointer::Press(10.0, 10.0));
        assert_eq!(rubber.feed(Pointer::Cancel), Step::Cancelled, "Esc cancels a drag under way");
    }

    #[test]
    fn a_resize_drops_the_drag_under_way() {
        let mut rubber = Rubber::new((800, 600), 1.0);
        rubber.feed(Pointer::Press(10.0, 10.0));
        rubber.resize((1600, 1200), 2.0);
        assert_eq!(rubber.feed(Pointer::Release(500.0, 500.0)), Step::Idle);
    }

    #[test]
    fn the_band_follows_the_pointer() {
        let overlay = OverlayState::new();
        let mut rubber = Rubber::new((1000, 1000), 1.0);
        draw_selection(&overlay, &rubber, RegionKind::Exclude);
        assert_eq!(overlay.snapshot().len(), 2, "tint and hint");
        rubber.feed(Pointer::Press(100.0, 100.0));
        rubber.feed(Pointer::Motion(500.0, 300.0));
        draw_selection(&overlay, &rubber, RegionKind::Spotlight);
        let drawn = overlay.snapshot();
        assert_eq!(drawn.len(), 3);
        let crate::overlay::OverlayDrawable::Rect { origin, width, height, style, .. } = &drawn[2] else {
            panic!("the band is a rectangle");
        };
        for (got, want) in [origin.x, origin.y, *width, *height].into_iter().zip([0.1, 0.1, 0.4, 0.2]) {
            assert!((got - want).abs() < 1e-12, "{got} != {want}");
        }
        assert_eq!(style.stroke.as_deref(), Some(SPOTLIGHT_INK));
    }

    fn inside(rect: &NormalizedRect, outer: &NormalizedRect) -> bool {
        rect.x() >= outer.x() - 1e-12
            && rect.y() >= outer.y() - 1e-12
            && rect.x() + rect.width() <= outer.x() + outer.width() + 1e-12
            && rect.y() + rect.height() <= outer.y() + outer.height() + 1e-12
    }

    fn overlaps(a: &NormalizedRect, b: &NormalizedRect) -> bool {
        a.x() < b.x() + b.width()
            && b.x() < a.x() + a.width()
            && a.y() < b.y() + b.height()
            && b.y() < a.y() + a.height()
    }

    #[test]
    fn exclusion_borders_stay_inside_and_spotlight_borders_outside() {
        let size = (1000.0, 500.0);
        let zone = unit(0.2, 0.2, 0.4, 0.4);
        let lines = border_lines(&[Outline::Exclude(zone)], size);
        assert_eq!(lines.len(), 4);
        for line in &lines {
            assert!(inside(&line.guarded, &zone), "{line:?} leaves the zone it outlines");
            assert!(inside(&line.drawn, &line.guarded));
        }
        let lines = border_lines(&[Outline::Spotlight(zone)], size);
        assert_eq!(lines.len(), 4);
        let shown = unit(0.2 + 1.0 / 1000.0, 0.2 + 1.0 / 500.0, 0.4 - 2.0 / 1000.0, 0.4 - 2.0 / 500.0);
        for line in &lines {
            assert!(!overlaps(&line.drawn, &zone), "{line:?} draws inside the spotlight");
            assert!(!overlaps(&line.guarded, &shown), "{line:?} masks inside the spotlight");
        }
    }

    #[test]
    fn borders_stay_on_the_display() {
        let lines = border_lines(&[Outline::Curtain, Outline::Spotlight(unit(0.0, 0.0, 1.0, 1.0))], (640.0, 480.0));
        assert_eq!(lines.len(), 4, "a spotlight over the whole display has no outside to outline");
        for line in &lines {
            assert!(inside(&line.guarded, &whole()));
            assert_eq!(line.color, CURTAIN_INK);
        }
        assert!(border_lines(&[Outline::Exclude(unit(0.5, 0.5, 0.001, 0.001))], (640.0, 480.0)).is_empty());
    }

    #[test]
    fn the_border_draws_every_line_of_many_zones() {
        let zones: Vec<_> = (0..100)
            .map(|n| Outline::Exclude(unit(f64::from(n % 10) * 0.1, f64::from(n / 10) * 0.1, 0.08, 0.08)))
            .collect();
        let lines = border_lines(&zones, (1000.0, 1000.0));
        assert_eq!(lines.len(), 400);
        let overlay = OverlayState::unbounded();
        draw_border(&overlay, &lines);
        assert_eq!(overlay.snapshot().len(), lines.len(), "no zone may lose its outline");
    }

    #[test]
    fn border_guards_outlive_the_lines_they_cover() {
        let display = DisplayInfo {
            id: 1,
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width: 1000,
            height: 500,
            scale_factor: 1.0,
            is_primary: true,
        };
        let policy = PrivacyPolicyHandle::new(PrivacyProfile::Default, PrivacyPolicy::default()).unwrap();
        let first = border_lines(&[Outline::Exclude(unit(0.1, 0.1, 0.3, 0.3))], (1000.0, 500.0));
        let second = border_lines(&[Outline::Spotlight(unit(0.5, 0.5, 0.3, 0.3))], (1000.0, 500.0));
        let mut guarded = Guarded::default();
        let before = Instant::now();
        guarded.cover(&first, &display, &policy).unwrap();
        assert_eq!(policy.guards(&display, before, Instant::now()).len(), 4, "lines are guarded before drawing");
        guarded.cover(&second, &display, &policy).unwrap();
        assert_eq!(guarded.lines().len(), 8, "old lines stay guarded until the window drops them");
        let shown_until = Instant::now();
        guarded.keep(&second, shown_until);
        assert_eq!(guarded.lines(), second);
        assert_eq!(policy.guards(&display, shown_until, shown_until).len(), 8, "frames from then can show them");
        let later = shown_until + GUARD_LINGER;
        assert_eq!(policy.guards(&display, later, later).len(), 4);
        guarded.keep(&[], later);
        let gone = later + GUARD_LINGER;
        assert!(policy.guards(&display, gone, gone).is_empty());
    }
}
