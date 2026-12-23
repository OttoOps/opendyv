use std::sync::{Arc, OnceLock};
use std::time::Instant;

use ab_glyph::{Font, FontRef, GlyphId, OutlinedGlyph, PxScale, PxScaleFont, ScaleFont, point};
use opendyv_protocol::CommandPoint;

use super::{DEFAULT_RGBA, OverlayDrawable, OverlayNotice, OverlayState, OverlayStyle, drawing_color, normalized};

const LABEL_SIZE: f64 = 20.0;
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
const NOTICE_ROWS: f64 = 60.0;
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
const NOTICE_BACKDROP: Rgba = [15, 23, 42, 224];
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
const NOTICE_TEXT: [Rgba; 2] = [[255, 255, 255, 255], [203, 213, 225, 255]];
const MAX_LABEL_BYTES: usize = 1024;
const MAX_RASTER_WORK: usize = 1 << 25;
const HALO_ALPHA: u8 = 160;
const SHOWN_TOLERANCE: u8 = 8;
const TRANSPARENT: Rgba = [0; 4];
const TILE_SHIFT: usize = 6;
pub(crate) const TILE_SIZE: usize = 1 << TILE_SHIFT;

type Rgba = [u8; 4];
type Point = (f64, f64);
type Scaled<'a> = PxScaleFont<&'a FontRef<'static>>;

pub(crate) struct Annotations {
    overlay: Arc<OverlayState>,
    revision: u64,
    updated_at: Option<Instant>,
    drawables: Vec<OverlayDrawable>,
    layer: Option<Layer>,
    appended_from: Option<usize>,
}

impl Annotations {
    pub(crate) fn new(overlay: Arc<OverlayState>) -> Self {
        Self { overlay, revision: 0, updated_at: None, drawables: Vec::new(), layer: None, appended_from: None }
    }

    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    pub(crate) fn updated_at(&self) -> Option<Instant> {
        self.updated_at
    }

    pub(crate) fn has_drawables(&mut self) -> bool {
        self.refresh();
        !self.drawables.is_empty()
    }

    pub(crate) fn paint(&mut self, rgba: &mut [u8], width: usize, height: usize, picture: (usize, usize)) {
        self.refresh();
        if self.drawables.is_empty() || width.checked_mul(height).and_then(|n| n.checked_mul(4)) != Some(rgba.len()) {
            return;
        }
        self.layer(Space::new(width, height, picture)).blend(rgba);
    }

    /// Whether `rgba` already shows every opaque pixel these annotations paint, as a frame taken
    /// with the desktop window on screen does; `None` when no opaque pixel can tell.
    pub(crate) fn shown_in(
        &mut self,
        rgba: &[u8],
        width: usize,
        height: usize,
        picture: (usize, usize),
    ) -> Option<bool> {
        self.refresh();
        if self.drawables.is_empty() || width.checked_mul(height).and_then(|n| n.checked_mul(4)) != Some(rgba.len()) {
            return None;
        }
        self.layer(Space::new(width, height, picture)).shown_in(rgba)
    }

    fn refresh(&mut self) -> bool {
        let Some((revision, updated_at, drawables)) = self.overlay.snapshot_since_with_timestamp(self.revision) else {
            return false;
        };
        let is_append = self.layer.is_some()
            && drawables.len() > self.drawables.len()
            && drawables[..self.drawables.len()] == self.drawables[..];
        if is_append {
            self.appended_from.get_or_insert(self.drawables.len());
        } else {
            self.layer = None;
            self.appended_from = None;
        }
        self.revision = revision;
        self.updated_at = updated_at;
        self.drawables = drawables;
        true
    }

    /// Updates the cached `Layer` for `space`. Returns `Some(touched_bounds)` when the layer was
    /// updated incrementally (or unchanged), or `None` when a full rebuild occurred.
    fn sync_layer(&mut self, space: Space) -> Option<Vec<Bounds>> {
        if let Some(layer) = self.layer.as_mut().filter(|layer| layer.space == space) {
            let Some(from) = self.appended_from.take() else {
                return Some(Vec::new());
            };
            if let Some(touched) = layer.try_append(&self.drawables[from..]) {
                return Some(touched);
            }
        }
        self.appended_from = None;
        self.layer = Some(Layer::render(&self.drawables, space));
        None
    }

    fn layer(&mut self, space: Space) -> &Layer {
        let _ = self.sync_layer(space);
        self.layer.as_ref().expect("sync_layer initializes layer")
    }
}

#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
    pub(crate) x: usize,
    pub(crate) y: usize,
    pub(crate) width: usize,
    pub(crate) height: usize,
}

impl From<Bounds> for Rect {
    fn from(bounds: Bounds) -> Self {
        Self { x: bounds.x0, y: bounds.y0, width: bounds.width(), height: bounds.height() }
    }
}

/// Where a window over the display shows the picture, as fractions of the window's width and
/// height, such as the desktop rectangle an App Lens streams.
#[derive(Clone, Copy, Debug, PartialEq)]
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
pub(crate) struct OverlayArea {
    pub(crate) x: f64,
    pub(crate) y: f64,
    pub(crate) width: f64,
    pub(crate) height: f64,
}

#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
impl OverlayArea {
    /// Holds no window pixel, so no drawing shows.
    pub(crate) const NOWHERE: Self = Self { x: 0.0, y: 0.0, width: 0.0, height: 0.0 };

    /// The window pixels a `width` x `height` window gives the area, or `None` when it covers none.
    fn bounds(&self, width: usize, height: usize) -> Option<Bounds> {
        let edge = |at: f64, extent: usize| (at * extent as f64).round().clamp(0.0, extent as f64) as usize;
        let bounds = Bounds {
            x0: edge(self.x, width),
            y0: edge(self.y, height),
            x1: edge(self.x + self.width, width),
            y1: edge(self.y + self.height, height),
        };
        (bounds.x0 < bounds.x1 && bounds.y0 < bounds.y1).then_some(bounds)
    }
}

#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
struct Notice {
    overlay: Arc<OverlayState>,
    revision: u64,
    notice: Option<OverlayNotice>,
    layer: Option<Layer>,
}

#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
impl Notice {
    fn refresh(&mut self) -> bool {
        let Some((revision, notice)) = self.overlay.notice_since(self.revision) else { return false };
        self.revision = revision;
        self.notice = notice;
        self.layer = None;
        true
    }

    fn layer(&mut self, space: Space) -> &Layer {
        let layer = self.layer.take().filter(|layer| layer.space == space);
        self.layer.insert(layer.unwrap_or_else(|| Layer::notice(self.notice.as_ref(), space)))
    }
}

/// Coalesces a `tiles_x` x `tiles_y` boolean tile mask into minimal non-overlapping pixel `Rect`s
/// clamped to `width` x `height`.
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
pub(crate) fn coalesce_tile_mask(
    mask: &[bool],
    tiles_x: usize,
    tiles_y: usize,
    width: usize,
    height: usize,
) -> Vec<Rect> {
    if tiles_x == 0 || tiles_y == 0 || width == 0 || height == 0 {
        return Vec::new();
    }
    let mut rects = Vec::new();
    // Active vertical runs: (tx0, tx1, ty0, ty1)
    let mut active: Vec<(usize, usize, usize, usize)> = Vec::new();
    let mut next_active: Vec<(usize, usize, usize, usize)> = Vec::new();

    for ty in 0..tiles_y {
        let row = &mask[ty * tiles_x..(ty + 1) * tiles_x];
        let mut row_runs: Vec<(usize, usize)> = Vec::new();
        let mut tx = 0;
        while tx < tiles_x {
            if !row[tx] {
                tx += 1;
                continue;
            }
            let start = tx;
            while tx < tiles_x && row[tx] {
                tx += 1;
            }
            row_runs.push((start, tx));
        }

        let mut ai = 0;
        let mut ri = 0;
        next_active.clear();
        while ai < active.len() && ri < row_runs.len() {
            let (ax0, ax1, ay0, ay1) = active[ai];
            let (rx0, rx1) = row_runs[ri];
            if (ax0, ax1) == (rx0, rx1) {
                next_active.push((ax0, ax1, ay0, ty + 1));
                ai += 1;
                ri += 1;
            } else if ax0 < rx0 || (ax0 == rx0 && ax1 < rx1) {
                rects.push(tile_rect(ax0, ay0, ax1, ay1, width, height));
                ai += 1;
            } else {
                next_active.push((rx0, rx1, ty, ty + 1));
                ri += 1;
            }
        }
        while ai < active.len() {
            let (ax0, ax1, ay0, ay1) = active[ai];
            rects.push(tile_rect(ax0, ay0, ax1, ay1, width, height));
            ai += 1;
        }
        while ri < row_runs.len() {
            let (rx0, rx1) = row_runs[ri];
            next_active.push((rx0, rx1, ty, ty + 1));
            ri += 1;
        }
        std::mem::swap(&mut active, &mut next_active);
    }
    for (ax0, ax1, ay0, ay1) in active {
        rects.push(tile_rect(ax0, ay0, ax1, ay1, width, height));
    }
    rects
}

#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
fn tile_rect(tx0: usize, ty0: usize, tx1: usize, ty1: usize, width: usize, height: usize) -> Rect {
    let x = tx0 * TILE_SIZE;
    let y = ty0 * TILE_SIZE;
    let x1 = (tx1 * TILE_SIZE).min(width);
    let y1 = (ty1 * TILE_SIZE).min(height);
    Rect { x, y, width: x1.saturating_sub(x), height: y1.saturating_sub(y) }
}

/// Marks every tile overlapping `rect` in a `tiles_x` x `tiles_y` mask.
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
pub(crate) fn mark_rect_tiles(mask: &mut [bool], tiles_x: usize, tiles_y: usize, rect: Rect) {
    if rect.width == 0 || rect.height == 0 || tiles_x == 0 || tiles_y == 0 {
        return;
    }
    let tx0 = (rect.x >> TILE_SHIFT).min(tiles_x);
    let tx1 = (rect.x + rect.width).div_ceil(TILE_SIZE).min(tiles_x);
    let ty0 = (rect.y >> TILE_SHIFT).min(tiles_y);
    let ty1 = (rect.y + rect.height).div_ceil(TILE_SIZE).min(tiles_y);
    for ty in ty0..ty1 {
        let row = &mut mask[ty * tiles_x + tx0..ty * tiles_x + tx1];
        row.fill(true);
    }
}

/// The drawings, and the notice over them, as a transparent, premultiplied RGBA picture for a
/// window over the display.
#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
pub(crate) struct Sheet {
    annotations: Annotations,
    notice: Notice,
    window: (usize, usize),
    tiles_x: usize,
    tiles_y: usize,
    occupied: Vec<bool>,
    space: Option<Space>,
    area: Option<Bounds>,
    bounds: Option<Bounds>,
    drawings: bool,
    rgba: Vec<u8>,
}

#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
impl Sheet {
    pub(crate) fn new(overlay: Arc<OverlayState>) -> Self {
        let notice = Notice { overlay: Arc::clone(&overlay), revision: 0, notice: None, layer: None };
        Self {
            annotations: Annotations::new(overlay),
            notice,
            window: (0, 0),
            tiles_x: 0,
            tiles_y: 0,
            occupied: Vec::new(),
            space: None,
            area: None,
            bounds: None,
            drawings: false,
            rgba: Vec::new(),
        }
    }

    pub(crate) fn width(&self) -> usize {
        self.window.0
    }

    pub(crate) fn height(&self) -> usize {
        self.window.1
    }

    pub(crate) fn rgba(&self) -> &[u8] {
        &self.rgba
    }

    pub(crate) fn revision(&self) -> u64 {
        self.annotations.revision()
    }

    pub(crate) fn updated_at(&self) -> Option<Instant> {
        self.annotations.updated_at()
    }

    pub(crate) fn tile_grid(&self) -> (usize, usize) {
        (self.tiles_x, self.tiles_y)
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn occupied_tiles(&self) -> &[bool] {
        &self.occupied
    }

    /// Whether the sheet holds drawings, which the capturer would otherwise paint; the notice
    /// does not count.
    pub(crate) fn has_drawings(&self) -> bool {
        self.drawings
    }

    /// The area outside which every pixel is transparent, or `None` when nothing is drawn.
    #[cfg(test)]
    pub(crate) fn drawn_area(&self) -> Option<Rect> {
        self.bounds.map(Rect::from)
    }

    /// Redraws for a `width` x `height` window showing `picture`, returning the disjoint areas that
    /// changed.
    #[cfg(test)]
    pub(crate) fn update(&mut self, width: usize, height: usize, picture: (usize, usize)) -> Vec<Rect> {
        self.update_within(width, height, picture, None)
    }

    /// Redraws for a `width` x `height` window that shows `picture` over `area`, or over the
    /// whole window without one, returning the disjoint areas that changed. No drawing lies
    /// outside `area`, and none at all when it covers no window pixel. The notice keeps to the
    /// window's top-right corner.
    pub(crate) fn update_within(
        &mut self,
        width: usize,
        height: usize,
        picture: (usize, usize),
        area: Option<OverlayArea>,
    ) -> Vec<Rect> {
        let ann_changed = self.annotations.refresh();
        let notice_changed = self.notice.refresh();
        let whole = Bounds { x0: 0, y0: 0, x1: width, y1: height };
        let place = match area {
            Some(area) => area.bounds(width, height),
            None => (width > 0 && height > 0).then_some(whole),
        };
        let space = place.map(|place| Space::new(place.width(), place.height(), picture));
        let same_layout = self.window == (width, height) && self.space == space && self.area == place;
        if !ann_changed && !notice_changed && same_layout {
            return Vec::new();
        }

        let tiles_x = width.div_ceil(TILE_SIZE);
        let tiles_y = height.div_ceil(TILE_SIZE);

        // Fast path: incremental annotation append on unchanged window/layout/notice.
        if same_layout
            && ann_changed
            && !notice_changed
            && let (Some(space), Some(place)) = (space, place)
            && let Some(touched) = self.annotations.sync_layer(space)
        {
            if touched.is_empty() {
                return Vec::new();
            }
            let ann_layer = self.annotations.layer.as_ref().expect("synced");
            let notice_layer = self.notice.layer(Space::new(width, height, (width, height)));
            let mut dirty_mask = vec![false; tiles_x * tiles_y];
            for bounds in touched {
                let shifted = bounds.shifted(place.x0, place.y0);
                if let Some(clipped) = shifted.intersect(place) {
                    mark_rect_tiles(&mut dirty_mask, tiles_x, tiles_y, Rect::from(clipped));
                }
            }
            for ty in 0..tiles_y {
                for tx in 0..tiles_x {
                    let idx = ty * tiles_x + tx;
                    if !dirty_mask[idx] {
                        continue;
                    }
                    let tile_bounds = Bounds {
                        x0: tx * TILE_SIZE,
                        y0: ty * TILE_SIZE,
                        x1: ((tx + 1) * TILE_SIZE).min(width),
                        y1: ((ty + 1) * TILE_SIZE).min(height),
                    };
                    zero_bounds(&mut self.rgba, width, tile_bounds);
                    let mut has_pixels =
                        ann_layer.write_clipped(&mut self.rgba, width, (place.x0, place.y0), tile_bounds);
                    has_pixels |= notice_layer.over_clipped(&mut self.rgba, width, tile_bounds);
                    self.occupied[idx] = has_pixels;
                }
            }
            let ann_bounds = ann_layer.bounds.map(|drawn| drawn.shifted(place.x0, place.y0));
            self.drawings = ann_bounds.is_some();
            self.bounds = [ann_bounds, notice_layer.bounds].into_iter().flatten().reduce(Bounds::union);
            return coalesce_tile_mask(&dirty_mask, tiles_x, tiles_y, width, height);
        }

        let resized = self.window != (width, height);
        let mut dirty_mask = if resized {
            let Some(bytes) = width.checked_mul(height).and_then(|n| n.checked_mul(4)) else {
                return Vec::new();
            };
            self.rgba = vec![0; bytes];
            self.tiles_x = tiles_x;
            self.tiles_y = tiles_y;
            self.occupied = vec![false; tiles_x * tiles_y];
            vec![true; tiles_x * tiles_y]
        } else {
            let prev = std::mem::replace(&mut self.occupied, vec![false; tiles_x * tiles_y]);
            for ty in 0..tiles_y {
                for tx in 0..tiles_x {
                    if prev[ty * tiles_x + tx] {
                        let tile_bounds = Bounds {
                            x0: tx * TILE_SIZE,
                            y0: ty * TILE_SIZE,
                            x1: ((tx + 1) * TILE_SIZE).min(width),
                            y1: ((ty + 1) * TILE_SIZE).min(height),
                        };
                        zero_bounds(&mut self.rgba, width, tile_bounds);
                    }
                }
            }
            prev
        };

        (self.window, self.space, self.area) = ((width, height), space, place);
        let mut bounds = None;
        if let (Some(space), Some(place)) = (space, place) {
            let layer = self.annotations.layer(space);
            layer.write_at_marking(&mut self.rgba, width, (place.x0, place.y0), &mut self.occupied, tiles_x);
            bounds = layer.bounds.map(|drawn| drawn.shifted(place.x0, place.y0));
        }
        self.drawings = bounds.is_some();
        let notice = self.notice.layer(Space::new(width, height, (width, height)));
        notice.over_marking(&mut self.rgba, width, &mut self.occupied, tiles_x);
        self.bounds = [bounds, notice.bounds].into_iter().flatten().reduce(Bounds::union);

        if resized {
            return if width > 0 && height > 0 { vec![Rect::from(whole)] } else { Vec::new() };
        }
        for (dirty, &occ) in dirty_mask.iter_mut().zip(&self.occupied) {
            *dirty |= occ;
        }
        coalesce_tile_mask(&dirty_mask, tiles_x, tiles_y, width, height)
    }
}

#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
fn zero_bounds(rgba: &mut [u8], stride: usize, bounds: Bounds) {
    let row_bytes = stride * 4;
    let x_start = bounds.x0 * 4;
    let x_end = bounds.x1 * 4;
    for row in rgba.chunks_exact_mut(row_bytes).take(bounds.y1).skip(bounds.y0) {
        row[x_start..x_end].fill(0);
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Space {
    width: usize,
    height: usize,
    sx: f64,
    sy: f64,
}

impl Space {
    fn new(width: usize, height: usize, (picture_width, picture_height): (usize, usize)) -> Self {
        let ratio = |frame: usize, picture: usize| if picture == 0 { 1.0 } else { frame as f64 / picture as f64 };
        Self { width, height, sx: ratio(width, picture_width), sy: ratio(height, picture_height) }
    }

    fn scale(&self) -> f64 {
        self.sx.min(self.sy)
    }

    fn extent(&self) -> Point {
        (self.width as f64, self.height as f64)
    }

    fn point(&self, p: &CommandPoint, unit: bool) -> Point {
        if unit {
            (p.x * self.width as f64, p.y * self.height as f64)
        } else {
            ((p.x + 0.5) * self.sx, (p.y + 0.5) * self.sy)
        }
    }

    fn half_stroke(&self, width: f64) -> f64 {
        (width * self.scale()).clamp(1.0, self.width.max(self.height) as f64) / 2.0
    }

    fn clip(&self, (x0, y0): Point, (x1, y1): Point) -> Option<Bounds> {
        let x = |v: f64| v.clamp(0.0, self.width as f64) as usize;
        let y = |v: f64| v.clamp(0.0, self.height as f64) as usize;
        let bounds = Bounds { x0: x(x0.floor()), y0: y(y0.floor()), x1: x(x1.ceil()), y1: y(y1.ceil()) };
        (bounds.x0 < bounds.x1 && bounds.y0 < bounds.y1).then_some(bounds)
    }

    fn around(&self, (x, y): Point, pad: f64) -> Option<Bounds> {
        self.clip((x - pad, y - pad), (x + pad, y + pad))
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Bounds {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

impl Bounds {
    fn width(&self) -> usize {
        self.x1 - self.x0
    }

    fn height(&self) -> usize {
        self.y1 - self.y0
    }

    fn union(self, other: Self) -> Self {
        Self {
            x0: self.x0.min(other.x0),
            y0: self.y0.min(other.y0),
            x1: self.x1.max(other.x1),
            y1: self.y1.max(other.y1),
        }
    }

    fn shifted(self, x: usize, y: usize) -> Self {
        Self { x0: self.x0 + x, y0: self.y0 + y, x1: self.x1 + x, y1: self.y1 + y }
    }

    fn intersect(self, other: Self) -> Option<Self> {
        let bounds = Self {
            x0: self.x0.max(other.x0),
            y0: self.y0.max(other.y0),
            x1: self.x1.min(other.x1),
            y1: self.y1.min(other.y1),
        };
        (bounds.x0 < bounds.x1 && bounds.y0 < bounds.y1).then_some(bounds)
    }

    fn contains(&self, x: i64, y: i64) -> bool {
        (self.x0 as i64..self.x1 as i64).contains(&x) && (self.y0 as i64..self.y1 as i64).contains(&y)
    }

    fn pixels(self) -> impl Iterator<Item = (usize, usize)> {
        (self.y0..self.y1).flat_map(move |y| (self.x0..self.x1).map(move |x| (x, y)))
    }

    fn index(&self, x: usize, y: usize) -> usize {
        (y - self.y0) * self.width() + x - self.x0
    }
}

struct Mask {
    bounds: Bounds,
    coverage: Vec<u8>,
}

impl Mask {
    fn new(bounds: Bounds) -> Self {
        Self { bounds, coverage: vec![0; bounds.width() * bounds.height()] }
    }

    fn from_fn(bounds: Bounds, coverage: impl Fn(f64, f64) -> f64) -> Self {
        let mut mask = Self::new(bounds);
        for (x, y) in bounds.pixels() {
            mask.raise(x, y, coverage(x as f64 + 0.5, y as f64 + 0.5));
        }
        mask
    }

    fn raise(&mut self, x: usize, y: usize, coverage: f64) {
        let value = (coverage.clamp(0.0, 1.0) * 255.0).round() as u8;
        let index = self.bounds.index(x, y);
        self.coverage[index] = self.coverage[index].max(value);
    }

    fn dilate(&self, radius: usize) -> Self {
        let w = self.bounds.width();
        let h = self.bounds.height();
        if radius == 0 || w == 0 || h == 0 {
            return Self { bounds: self.bounds, coverage: self.coverage.clone() };
        }
        let mut horiz = vec![0u8; w * h];
        for y in 0..h {
            let src = &self.coverage[y * w..(y + 1) * w];
            let dst = &mut horiz[y * w..(y + 1) * w];
            for (x, slot) in dst.iter_mut().enumerate() {
                let x0 = x.saturating_sub(radius);
                let x1 = (x + radius + 1).min(w);
                let mut peak = 0u8;
                for &v in &src[x0..x1] {
                    peak = peak.max(v);
                }
                *slot = peak;
            }
        }
        let mut coverage = vec![0u8; w * h];
        for y in 0..h {
            let y0 = y.saturating_sub(radius);
            let y1 = (y + radius + 1).min(h);
            let dst = &mut coverage[y * w..(y + 1) * w];
            for yy in y0..y1 {
                let src = &horiz[yy * w..(yy + 1) * w];
                for (d, &s) in dst.iter_mut().zip(src) {
                    *d = (*d).max(s);
                }
            }
        }
        Self { bounds: self.bounds, coverage }
    }
}

fn mul(a: u8, b: u8) -> u8 {
    let product = u32::from(a) * u32::from(b) + 128;
    ((product + (product >> 8)) >> 8) as u8
}

struct TileSpan {
    row: u8,
    col: u8,
    len: u8,
    offset: u16,
}

struct Tile {
    pixels: Box<[Rgba; TILE_SIZE * TILE_SIZE]>,
    spans: Vec<TileSpan>,
    span_pixels: Vec<Rgba>,
    bounds: Option<Bounds>,
}

impl Tile {
    fn new() -> Self {
        Self {
            pixels: Box::new([TRANSPARENT; TILE_SIZE * TILE_SIZE]),
            spans: Vec::new(),
            span_pixels: Vec::new(),
            bounds: None,
        }
    }

    fn rebuild_spans(&mut self, tx: usize, ty: usize, space_w: usize, space_h: usize) {
        self.spans.clear();
        self.span_pixels.clear();
        let ox = tx * TILE_SIZE;
        let oy = ty * TILE_SIZE;
        let tile_w = TILE_SIZE.min(space_w.saturating_sub(ox));
        let tile_h = TILE_SIZE.min(space_h.saturating_sub(oy));
        let mut bounds: Option<Bounds> = None;
        for ly in 0..tile_h {
            let line = &self.pixels[ly * TILE_SIZE..ly * TILE_SIZE + tile_w];
            let mut lx = 0;
            while lx < tile_w {
                let start = lx;
                while lx < tile_w && line[lx][3] != 0 {
                    lx += 1;
                }
                if lx > start {
                    let offset = self.span_pixels.len() as u16;
                    self.span_pixels.extend_from_slice(&line[start..lx]);
                    self.spans.push(TileSpan { row: ly as u8, col: start as u8, len: (lx - start) as u8, offset });
                    let span_bounds = Bounds { x0: ox + start, y0: oy + ly, x1: ox + lx, y1: oy + ly + 1 };
                    bounds = Some(bounds.map_or(span_bounds, |b| b.union(span_bounds)));
                }
                lx += 1;
            }
        }
        self.bounds = bounds;
    }
}

struct Canvas<'a> {
    space: Space,
    tiles_x: usize,
    tiles: &'a mut Vec<Option<Tile>>,
    active: &'a mut Vec<usize>,
    touched: Vec<usize>,
}

impl<'a> Canvas<'a> {
    fn new(space: Space, tiles_x: usize, tiles: &'a mut Vec<Option<Tile>>, active: &'a mut Vec<usize>) -> Self {
        Self { space, tiles_x, tiles, active, touched: Vec::new() }
    }

    fn paint(&mut self, mask: &Mask, color: Rgba) {
        if color[3] == 0 {
            return;
        }
        let Some(clipped) = mask.bounds.intersect(Bounds { x0: 0, y0: 0, x1: self.space.width, y1: self.space.height })
        else {
            return;
        };
        let tx0 = clipped.x0 >> TILE_SHIFT;
        let tx1 = clipped.x1.div_ceil(TILE_SIZE);
        let ty0 = clipped.y0 >> TILE_SHIFT;
        let ty1 = clipped.y1.div_ceil(TILE_SIZE);
        let mask_w = mask.bounds.width();

        for ty in ty0..ty1 {
            let y0 = clipped.y0.max(ty * TILE_SIZE);
            let y1 = clipped.y1.min((ty + 1) * TILE_SIZE);
            for tx in tx0..tx1 {
                let x0 = clipped.x0.max(tx * TILE_SIZE);
                let x1 = clipped.x1.min((tx + 1) * TILE_SIZE);
                let idx = ty * self.tiles_x + tx;
                let mut wrote = false;
                if self.tiles[idx].is_none() {
                    let any_opaque = (y0..y1).any(|y| {
                        let row = &mask.coverage[(y - mask.bounds.y0) * mask_w..];
                        row[x0 - mask.bounds.x0..x1 - mask.bounds.x0].iter().any(|&c| mul(color[3], c) != 0)
                    });
                    if !any_opaque {
                        continue;
                    }
                    self.tiles[idx] = Some(Tile::new());
                    self.active.push(idx);
                }
                let tile = self.tiles[idx].as_mut().expect("tile initialized above");
                for y in y0..y1 {
                    let ly = y - ty * TILE_SIZE;
                    let mask_row = &mask.coverage[(y - mask.bounds.y0) * mask_w..];
                    let tile_row = &mut tile.pixels[ly * TILE_SIZE..];
                    for x in x0..x1 {
                        let alpha = mul(color[3], mask_row[x - mask.bounds.x0]);
                        if alpha == 0 {
                            continue;
                        }
                        wrote = true;
                        let keep = 255 - alpha;
                        let pixel = &mut tile_row[x - tx * TILE_SIZE];
                        let paint = [mul(color[0], alpha), mul(color[1], alpha), mul(color[2], alpha), alpha];
                        for (target, value) in pixel.iter_mut().zip(paint) {
                            *target = value.saturating_add(mul(*target, keep));
                        }
                    }
                }
                if wrote {
                    self.touched.push(idx);
                }
            }
        }
    }

    fn paint_pixel(&mut self, x: usize, y: usize, color: Rgba, coverage: f64) {
        if color[3] == 0 || x >= self.space.width || y >= self.space.height {
            return;
        }
        let cov = (coverage.clamp(0.0, 1.0) * 255.0).round() as u8;
        let alpha = mul(color[3], cov);
        if alpha == 0 {
            return;
        }
        let tx = x >> TILE_SHIFT;
        let ty = y >> TILE_SHIFT;
        let idx = ty * self.tiles_x + tx;
        if self.tiles[idx].is_none() {
            self.tiles[idx] = Some(Tile::new());
            self.active.push(idx);
        }
        let tile = self.tiles[idx].as_mut().expect("tile initialized above");
        let lx = x & (TILE_SIZE - 1);
        let ly = y & (TILE_SIZE - 1);
        let keep = 255 - alpha;
        let pixel = &mut tile.pixels[ly * TILE_SIZE + lx];
        let paint = [mul(color[0], alpha), mul(color[1], alpha), mul(color[2], alpha), alpha];
        for (target, value) in pixel.iter_mut().zip(paint) {
            *target = value.saturating_add(mul(*target, keep));
        }
        if self.touched.last() != Some(&idx) {
            self.touched.push(idx);
        }
    }

    fn finish(mut self) -> Vec<Bounds> {
        self.touched.sort_unstable();
        self.touched.dedup();
        self.active.sort_unstable();
        self.active.dedup();
        let mut bounds = Vec::with_capacity(self.touched.len());
        for idx in self.touched {
            let tx = idx % self.tiles_x;
            let ty = idx / self.tiles_x;
            if let Some(tile) = self.tiles[idx].as_mut() {
                tile.rebuild_spans(tx, ty, self.space.width, self.space.height);
                if let Some(tile_bounds) = tile.bounds {
                    bounds.push(tile_bounds);
                }
            }
        }
        bounds
    }
}

struct Layer {
    space: Space,
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    bounds: Option<Bounds>,
    tiles_x: usize,
    tiles: Vec<Option<Tile>>,
    active: Vec<usize>,
    budget_left: usize,
    has_skipped: bool,
}

impl Layer {
    fn empty_with_budget(space: Space, budget_left: usize, has_skipped: bool) -> Self {
        let tiles_x = space.width.div_ceil(TILE_SIZE);
        let tiles_y = space.height.div_ceil(TILE_SIZE);
        Self {
            space,
            bounds: None,
            tiles_x,
            tiles: (0..tiles_x * tiles_y).map(|_| None).collect(),
            active: Vec::new(),
            budget_left,
            has_skipped,
        }
    }

    fn empty(space: Space) -> Self {
        Self::empty_with_budget(space, MAX_RASTER_WORK, false)
    }

    fn render(drawables: &[OverlayDrawable], space: Space) -> Self {
        let fonts = Fonts::cached();
        let (mut budget, mut skipped) = (MAX_RASTER_WORK, 0);
        let mut shapes: Vec<_> = drawables
            .iter()
            .rev()
            .filter_map(|item| Shape::new(item, &space, fonts))
            .filter_map(|shape| Some((shape.bounds(&space)?, shape)))
            .filter(|(bounds, shape)| match budget.checked_sub(shape.cost(&space, *bounds)) {
                Some(left) => {
                    budget = left;
                    true
                }
                None => {
                    skipped += 1;
                    false
                }
            })
            .collect();
        shapes.reverse();
        if skipped > 0 {
            tracing::warn!(skipped, "left drawings out of the video that would take too long to draw");
        }
        let mut layer = Self::empty_with_budget(space, budget, skipped > 0);
        if shapes.is_empty() {
            return layer;
        }
        let mut canvas = Canvas::new(space, layer.tiles_x, &mut layer.tiles, &mut layer.active);
        for (bounds, shape) in &shapes {
            shape.draw(&mut canvas, &space, *bounds);
        }
        let touched = canvas.finish();
        layer.bounds = touched.into_iter().reduce(Bounds::union);
        layer
    }

    /// Incrementally draws appended `extra` drawables on top of this layer when the remaining
    /// budget covers all of them (preserving newest-first budget priority). Returns `None` when
    /// a full rebuild is required.
    fn try_append(&mut self, extra: &[OverlayDrawable]) -> Option<Vec<Bounds>> {
        if self.has_skipped {
            return None;
        }
        let fonts = Fonts::cached();
        let mut budget = self.budget_left;
        let mut shapes = Vec::with_capacity(extra.len());
        for item in extra {
            let Some(shape) = Shape::new(item, &self.space, fonts) else { continue };
            let Some(bounds) = shape.bounds(&self.space) else { continue };
            budget = budget.checked_sub(shape.cost(&self.space, bounds))?;
            shapes.push((bounds, shape));
        }
        self.budget_left = budget;
        if shapes.is_empty() {
            return Some(Vec::new());
        }
        let mut canvas = Canvas::new(self.space, self.tiles_x, &mut self.tiles, &mut self.active);
        for (bounds, shape) in &shapes {
            shape.draw(&mut canvas, &self.space, *bounds);
        }
        let touched = canvas.finish();
        for &b in &touched {
            self.bounds = Some(self.bounds.map_or(b, |old| old.union(b)));
        }
        Some(touched)
    }

    /// Draws `notice` as a card in the top-right corner, sized from the window's height rather
    /// than the picture's, so it reads the same whatever the video size.
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    fn notice(notice: Option<&OverlayNotice>, space: Space) -> Self {
        let (Some(notice), Some(fonts)) = (notice, Fonts::cached()) else { return Self::empty(space) };
        let size = (space.height as f64 / NOTICE_ROWS).clamp(12.0, 96.0);
        let (detail_size, pad, accent) = (size * 0.8, size * 0.6, (size * 0.2).max(2.0));
        let title = fonts.extent(&notice.title, size);
        let detail = fonts.extent(&notice.detail, detail_size);
        let (right, top) = (space.width as f64 - size, size);
        let left = (right - title.0.max(detail.0) - 2.0 * pad - accent).max(0.0);
        let card = [left, top, right, top + title.1 + detail.1 + 2.0 * pad];
        let Some(bounds) = space.clip((card[0], card[1]), (card[2], card[3])) else { return Self::empty(space) };
        let mut layer = Self::empty(space);
        let mut canvas = Canvas::new(space, layer.tiles_x, &mut layer.tiles, &mut layer.active);
        let rounded = |x, y| rounded_coverage((x, y), card, pad * 0.6);
        canvas.paint(&Mask::from_fn(bounds, rounded), NOTICE_BACKDROP);
        let stripe = [left, card[1], left + accent, card[3]];
        canvas.paint(&Mask::from_fn(bounds, |x, y| rounded(x, y) * rect_coverage((x, y), stripe)), DEFAULT_RGBA);
        let text = left + accent + pad;
        for (line, at, size, color) in [
            (&notice.title, top + pad, size, NOTICE_TEXT[0]),
            (&notice.detail, top + pad + title.1, detail_size, NOTICE_TEXT[1]),
        ] {
            canvas.paint(&glyph_mask(&fonts.layout(line, (text, at), size, &space), bounds), color);
        }
        let touched = canvas.finish();
        layer.bounds = touched.into_iter().reduce(Bounds::union);
        layer
    }

    /// Copies the drawn pixels into an RGBA buffer `stride` pixels wide with the layer's top-left
    /// corner at `(ox, oy)`, marking every touched window tile in `occupied`.
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    fn write_at_marking(
        &self,
        rgba: &mut [u8],
        stride: usize,
        (ox, oy): (usize, usize),
        occupied: &mut [bool],
        win_tiles_x: usize,
    ) {
        let frame = rgba.as_chunks_mut::<4>().0;
        for &idx in &self.active {
            let Some(tile) = self.tiles[idx].as_ref() else { continue };
            let tx = idx % self.tiles_x;
            let ty = idx / self.tiles_x;
            let base_x = tx * TILE_SIZE + ox;
            let base_y = ty * TILE_SIZE + oy;
            for span in &tile.spans {
                let y = base_y + usize::from(span.row);
                let x0 = base_x + usize::from(span.col);
                let len = usize::from(span.len);
                let start = y * stride + x0;
                let off = usize::from(span.offset);
                frame[start..start + len].copy_from_slice(&tile.span_pixels[off..off + len]);
                let wty = y >> TILE_SHIFT;
                let wtx0 = x0 >> TILE_SHIFT;
                let wtx1 = (x0 + len - 1) >> TILE_SHIFT;
                for wtx in wtx0..=wtx1 {
                    occupied[wty * win_tiles_x + wtx] = true;
                }
            }
        }
    }

    /// Copies the drawn pixels that fall inside `clip` (in window coordinates) into `rgba`,
    /// returning `true` if any pixel was written.
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    fn write_clipped(&self, rgba: &mut [u8], stride: usize, (ox, oy): (usize, usize), clip: Bounds) -> bool {
        let Some(local_clip) = Bounds {
            x0: clip.x0.saturating_sub(ox),
            y0: clip.y0.saturating_sub(oy),
            x1: clip.x1.saturating_sub(ox).min(self.space.width),
            y1: clip.y1.saturating_sub(oy).min(self.space.height),
        }
        .intersect(Bounds { x0: 0, y0: 0, x1: self.space.width, y1: self.space.height }) else {
            return false;
        };
        let frame = rgba.as_chunks_mut::<4>().0;
        let tx0 = local_clip.x0 >> TILE_SHIFT;
        let tx1 = local_clip.x1.div_ceil(TILE_SIZE);
        let ty0 = local_clip.y0 >> TILE_SHIFT;
        let ty1 = local_clip.y1.div_ceil(TILE_SIZE);
        let mut wrote = false;
        for ty in ty0..ty1 {
            for tx in tx0..tx1 {
                let Some(tile) = self.tiles[ty * self.tiles_x + tx].as_ref() else { continue };
                let base_x = tx * TILE_SIZE + ox;
                let base_y = ty * TILE_SIZE + oy;
                for span in &tile.spans {
                    let y = base_y + usize::from(span.row);
                    if y < clip.y0 || y >= clip.y1 {
                        continue;
                    }
                    let sx0 = base_x + usize::from(span.col);
                    let sx1 = sx0 + usize::from(span.len);
                    let cx0 = sx0.max(clip.x0);
                    let cx1 = sx1.min(clip.x1);
                    if cx0 >= cx1 {
                        continue;
                    }
                    let skip = cx0 - sx0;
                    let off = usize::from(span.offset) + skip;
                    let len = cx1 - cx0;
                    let start = y * stride + cx0;
                    frame[start..start + len].copy_from_slice(&tile.span_pixels[off..off + len]);
                    wrote = true;
                }
            }
        }
        wrote
    }

    /// Composites drawn pixels inside `clip` over `rgba`, returning `true` if any pixel was written.
    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    fn over_clipped(&self, rgba: &mut [u8], stride: usize, clip: Bounds) -> bool {
        let Some(local_clip) = clip.intersect(Bounds { x0: 0, y0: 0, x1: self.space.width, y1: self.space.height })
        else {
            return false;
        };
        let frame = rgba.as_chunks_mut::<4>().0;
        let tx0 = local_clip.x0 >> TILE_SHIFT;
        let tx1 = local_clip.x1.div_ceil(TILE_SIZE);
        let ty0 = local_clip.y0 >> TILE_SHIFT;
        let ty1 = local_clip.y1.div_ceil(TILE_SIZE);
        let mut wrote = false;
        for ty in ty0..ty1 {
            for tx in tx0..tx1 {
                let Some(tile) = self.tiles[ty * self.tiles_x + tx].as_ref() else { continue };
                let base_x = tx * TILE_SIZE;
                let base_y = ty * TILE_SIZE;
                for span in &tile.spans {
                    let y = base_y + usize::from(span.row);
                    if y < local_clip.y0 || y >= local_clip.y1 {
                        continue;
                    }
                    let sx0 = base_x + usize::from(span.col);
                    let sx1 = sx0 + usize::from(span.len);
                    let cx0 = sx0.max(local_clip.x0);
                    let cx1 = sx1.min(local_clip.x1);
                    if cx0 >= cx1 {
                        continue;
                    }
                    let skip = cx0 - sx0;
                    let off = usize::from(span.offset) + skip;
                    let len = cx1 - cx0;
                    let start = y * stride + cx0;
                    for (pixel, paint) in frame[start..start + len].iter_mut().zip(&tile.span_pixels[off..off + len]) {
                        let keep = 255 - paint[3];
                        for (target, value) in pixel.iter_mut().zip(paint) {
                            *target = value.saturating_add(mul(*target, keep));
                        }
                    }
                    wrote = true;
                }
            }
        }
        wrote
    }

    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    fn over_marking(&self, rgba: &mut [u8], stride: usize, occupied: &mut [bool], win_tiles_x: usize) {
        let frame = rgba.as_chunks_mut::<4>().0;
        for &idx in &self.active {
            let Some(tile) = self.tiles[idx].as_ref() else { continue };
            let tx = idx % self.tiles_x;
            let ty = idx / self.tiles_x;
            let base_x = tx * TILE_SIZE;
            let base_y = ty * TILE_SIZE;
            for span in &tile.spans {
                let y = base_y + usize::from(span.row);
                let x0 = base_x + usize::from(span.col);
                let len = usize::from(span.len);
                let start = y * stride + x0;
                let off = usize::from(span.offset);
                for (pixel, paint) in frame[start..start + len].iter_mut().zip(&tile.span_pixels[off..off + len]) {
                    let keep = 255 - paint[3];
                    for (target, value) in pixel.iter_mut().zip(paint) {
                        *target = value.saturating_add(mul(*target, keep));
                    }
                }
                let wty = y >> TILE_SHIFT;
                let wtx0 = x0 >> TILE_SHIFT;
                let wtx1 = (x0 + len - 1) >> TILE_SHIFT;
                for wtx in wtx0..=wtx1 {
                    occupied[wty * win_tiles_x + wtx] = true;
                }
            }
        }
    }

    fn shown_in(&self, rgba: &[u8]) -> Option<bool> {
        let frame = rgba.as_chunks::<4>().0;
        let mut opaque = false;
        for &idx in &self.active {
            let Some(tile) = self.tiles[idx].as_ref() else { continue };
            let tx = idx % self.tiles_x;
            let ty = idx / self.tiles_x;
            let base_x = tx * TILE_SIZE;
            let base_y = ty * TILE_SIZE;
            for span in &tile.spans {
                let start = (base_y + usize::from(span.row)) * self.space.width + base_x + usize::from(span.col);
                let len = usize::from(span.len);
                let off = usize::from(span.offset);
                let source = &tile.span_pixels[off..off + len];
                for (pixel, paint) in frame[start..start + len].iter().zip(source) {
                    if paint[3] == u8::MAX {
                        if pixel.iter().zip(paint).take(3).any(|(a, b)| a.abs_diff(*b) > SHOWN_TOLERANCE) {
                            return Some(false);
                        }
                        opaque = true;
                    }
                }
            }
        }
        opaque.then_some(true)
    }

    fn blend(&self, rgba: &mut [u8]) {
        let frame = rgba.as_chunks_mut::<4>().0;
        for &idx in &self.active {
            let Some(tile) = self.tiles[idx].as_ref() else { continue };
            let tx = idx % self.tiles_x;
            let ty = idx / self.tiles_x;
            let base_x = tx * TILE_SIZE;
            let base_y = ty * TILE_SIZE;
            for span in &tile.spans {
                let start = (base_y + usize::from(span.row)) * self.space.width + base_x + usize::from(span.col);
                let len = usize::from(span.len);
                let off = usize::from(span.offset);
                let source = &tile.span_pixels[off..off + len];
                for (pixel, paint) in frame[start..start + len].iter_mut().zip(source) {
                    let keep = 255 - paint[3];
                    for (target, value) in pixel.iter_mut().zip(paint).take(3) {
                        *target = value.saturating_add(mul(*target, keep));
                    }
                }
            }
        }
    }
}

struct Fonts {
    primary: FontRef<'static>,
    fallback: FontRef<'static>,
}

impl Fonts {
    fn cached() -> Option<&'static Self> {
        static FONTS: OnceLock<Option<Fonts>> = OnceLock::new();
        FONTS.get_or_init(Self::load).as_ref()
    }

    fn load() -> Option<Self> {
        Some(Self {
            primary: FontRef::try_from_slice(epaint_default_fonts::UBUNTU_LIGHT).ok()?,
            fallback: FontRef::try_from_slice(epaint_default_fonts::HACK_REGULAR).ok()?,
        })
    }

    fn scaled(&self, size: f64) -> [Scaled<'_>; 2] {
        let scale = PxScale::from(size as f32);
        [self.primary.as_scaled(scale), self.fallback.as_scaled(scale)]
    }

    fn layout(&self, text: &str, (left, top): Point, size: f64, space: &Space) -> Vec<OutlinedGlyph> {
        let fonts = self.scaled(size);
        let ascent = f64::from(fonts[0].ascent());
        let line_height = f64::from(fonts[0].height() + fonts[0].line_gap());
        let (width, height) = space.extent();
        let mut glyphs = Vec::new();
        for (row, line) in lines(text).enumerate() {
            let baseline = top + ascent + row as f64 * line_height;
            if baseline - ascent >= height {
                break;
            }
            if baseline + line_height <= 0.0 {
                continue;
            }
            for (font, id, offset, advance) in run(&fonts, line) {
                let caret = left + offset;
                if caret >= width {
                    break;
                }
                if caret + advance > 0.0
                    && let Some(glyph) = fonts[font].outline_glyph(
                        id.with_scale_and_position(fonts[font].scale, point(caret as f32, baseline as f32)),
                    )
                {
                    glyphs.push(glyph);
                }
            }
        }
        glyphs
    }

    fn extent(&self, text: &str, size: f64) -> Point {
        let fonts = self.scaled(size);
        let line_height = f64::from(fonts[0].height() + fonts[0].line_gap());
        let (rows, width) = lines(text).fold((0, 0.0_f64), |(rows, width), line| {
            let end = run(&fonts, line).last().map_or(0.0, |(_, _, offset, advance)| offset + advance);
            (rows + 1, width.max(end))
        });
        (width, rows as f64 * line_height)
    }
}

fn lines(text: &str) -> std::str::Split<'_, char> {
    text[..text.floor_char_boundary(MAX_LABEL_BYTES)].split('\n')
}

fn run<'a>(fonts: &'a [Scaled<'a>; 2], line: &'a str) -> impl Iterator<Item = (usize, GlyphId, f64, f64)> + 'a {
    let mut caret = 0.0;
    let mut previous: Option<(usize, GlyphId)> = None;
    line.chars().filter(|c| !c.is_control()).map(move |c| {
        let font = usize::from(fonts[0].glyph_id(c).0 == 0 && fonts[1].glyph_id(c).0 != 0);
        let id = fonts[font].glyph_id(c);
        if let Some((last, before)) = previous.filter(|(last, _)| *last == font) {
            caret += f64::from(fonts[last].kern(before, id));
        }
        let advance = f64::from(fonts[font].h_advance(id));
        let offset = caret;
        caret += advance;
        previous = Some((font, id));
        (font, id, offset, advance)
    })
}

pub(super) fn label_extent(text: &str) -> Point {
    Fonts::cached().map_or((0.0, 0.0), |fonts| fonts.extent(text, LABEL_SIZE))
}

fn span(center: f64, low: f64, high: f64) -> f64 {
    ((center + 0.5).min(high) - (center - 0.5).max(low)).clamp(0.0, 1.0)
}

fn rect_coverage((x, y): Point, [x0, y0, x1, y1]: [f64; 4]) -> f64 {
    span(x, x0, x1) * span(y, y0, y1)
}

#[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
fn rounded_coverage((x, y): Point, [x0, y0, x1, y1]: [f64; 4], radius: f64) -> f64 {
    let radius = radius.min((x1 - x0) / 2.0).min((y1 - y0) / 2.0).max(0.0);
    let dx = (x - (x0 + x1) / 2.0).abs() - ((x1 - x0) / 2.0 - radius);
    let dy = (y - (y0 + y1) / 2.0).abs() - ((y1 - y0) / 2.0 - radius);
    let distance = dx.max(0.0).hypot(dy.max(0.0)) + dx.max(dy).min(0.0) - radius;
    (0.5 - distance).clamp(0.0, 1.0)
}

fn glyph_mask(glyphs: &[OutlinedGlyph], bounds: Bounds) -> Mask {
    let mut mask = Mask::new(bounds);
    for glyph in glyphs {
        let origin = glyph.px_bounds().min;
        let (left, top) = (origin.x as i64, origin.y as i64);
        glyph.draw(|dx, dy, coverage| {
            let (x, y) = (left + i64::from(dx), top + i64::from(dy));
            if bounds.contains(x, y) {
                mask.raise(x as usize, y as usize, f64::from(coverage));
            }
        });
    }
    mask
}

fn segments<'a>(
    points: &'a [Point],
    reach: f64,
    space: &'a Space,
    bounds: Bounds,
) -> impl Iterator<Item = (Point, Point, Bounds)> + 'a {
    let single = (points.len() == 1).then(|| (points[0], points[0]));
    points.windows(2).map(|w| (w[0], w[1])).chain(single).filter_map(move |(a, b)| {
        let low = (a.0.min(b.0) - reach, a.1.min(b.1) - reach);
        let high = (a.0.max(b.0) + reach, a.1.max(b.1) + reach);
        Some((a, b, space.clip(low, high)?.intersect(bounds)?))
    })
}

fn row_span((ax, ay): Point, (bx, by): Point, y: f64, reach: f64) -> Option<(f64, f64)> {
    let dy = by - ay;
    let (t0, t1) = if dy == 0.0 {
        ((y - ay).abs() <= reach).then_some((0.0, 1.0))?
    } else {
        let (u, v) = ((y - reach - ay) / dy, (y + reach - ay) / dy);
        (u.min(v).max(0.0), u.max(v).min(1.0))
    };
    let (x0, x1) = (ax + t0 * (bx - ax), ax + t1 * (bx - ax));
    (t0 <= t1).then(|| (x0.min(x1) - reach, x0.max(x1) + reach))
}

fn row_reach((ax, ay): Point, (bx, by): Point, reach: f64) -> f64 {
    (bx - ax).abs() * (2.0 * reach / (by - ay).abs()).min(1.0) + 2.0 * reach + 2.0
}

pub(super) fn segment_distance((px, py): Point, (ax, ay): Point, (bx, by): Point) -> f64 {
    let (dx, dy) = (bx - ax, by - ay);
    let length = dx * dx + dy * dy;
    let t = if length > 0.0 { (((px - ax) * dx + (py - ay) * dy) / length).clamp(0.0, 1.0) } else { 0.0 };
    (px - ax - t * dx).hypot(py - ay - t * dy)
}

struct Paints {
    fill: Rgba,
    stroke: Rgba,
    half: f64,
}

impl Paints {
    fn new(style: &OverlayStyle, space: &Space) -> Self {
        Self {
            fill: style.fill.as_deref().map_or(TRANSPARENT, drawing_color),
            stroke: style.stroke.as_deref().map_or(TRANSPARENT, drawing_color),
            half: space.half_stroke(style.width),
        }
    }

    fn pad(&self) -> f64 {
        if self.stroke[3] == 0 { 0.0 } else { self.half }
    }

    fn visible(&self) -> bool {
        self.layers() > 0
    }

    fn layers(&self) -> usize {
        usize::from(self.fill[3] != 0) + usize::from(self.stroke[3] != 0)
    }
}

enum Shape {
    Rect { rect: [f64; 4], paints: Paints },
    Circle { center: Point, radius: f64, paints: Paints },
    Path { points: Vec<Point>, color: Rgba, half: f64 },
    Text { glyphs: Vec<OutlinedGlyph>, color: Rgba, halo: usize },
}

impl Shape {
    fn new(item: &OverlayDrawable, space: &Space, fonts: Option<&Fonts>) -> Option<Self> {
        let (width, height) = space.extent();
        Some(match item {
            OverlayDrawable::Rect { origin, normalized_origin, width: w, height: h, style, .. } => {
                let unit_size = *normalized_origin && *w <= 1.0 && *h <= 1.0;
                let (x, y) = space.point(origin, *normalized_origin);
                let (w, h) = if unit_size { (w * width, h * height) } else { (w * space.sx, h * space.sy) };
                Self::Rect { rect: [x, y, x + w, y + h], paints: Paints::new(style, space) }
            }
            OverlayDrawable::Circle { center, radius, style, .. } => {
                let unit = normalized(center);
                let scale = if unit && *radius <= 1.0 { width.min(height) } else { space.scale() };
                Self::Circle {
                    center: space.point(center, unit),
                    radius: radius * scale,
                    paints: Paints::new(style, space),
                }
            }
            OverlayDrawable::Polyline { points, color: value, width, .. } => {
                let unit = points.iter().all(normalized);
                Self::Path {
                    points: points.iter().map(|p| space.point(p, unit)).collect(),
                    color: drawing_color(value),
                    half: space.half_stroke(*width),
                }
            }
            OverlayDrawable::Label { at, text, color: value, .. } => {
                let anchor =
                    if normalized(at) { (at.x * width, at.y * height) } else { (at.x * space.sx, at.y * space.sy) };
                Self::Text {
                    glyphs: fonts?.layout(text, anchor, LABEL_SIZE * space.scale(), space),
                    color: drawing_color(value),
                    halo: space.scale().round().max(1.0) as usize,
                }
            }
        })
    }

    fn bounds(&self, space: &Space) -> Option<Bounds> {
        match self {
            Self::Rect { rect: [x0, y0, x1, y1], paints } if paints.visible() => {
                let pad = paints.pad();
                space.clip((x0 - pad, y0 - pad), (x1 + pad, y1 + pad))
            }
            Self::Circle { center, radius, paints } if paints.visible() => {
                space.around(*center, radius + paints.pad() + 1.0)
            }
            Self::Path { points, color, half } if color[3] != 0 && !points.is_empty() => {
                let pad = half + 1.0;
                let low = points.iter().fold((f64::INFINITY, f64::INFINITY), |(x, y), p| (x.min(p.0), y.min(p.1)));
                let high =
                    points.iter().fold((f64::NEG_INFINITY, f64::NEG_INFINITY), |(x, y), p| (x.max(p.0), y.max(p.1)));
                space.clip((low.0 - pad, low.1 - pad), (high.0 + pad, high.1 + pad))
            }
            Self::Text { glyphs, color, halo } if color[3] != 0 => glyphs
                .iter()
                .map(OutlinedGlyph::px_bounds)
                .filter_map(|b| {
                    let pad = *halo as f64;
                    space.clip(
                        (f64::from(b.min.x) - pad, f64::from(b.min.y) - pad),
                        (f64::from(b.max.x) + pad, f64::from(b.max.y) + pad),
                    )
                })
                .reduce(Bounds::union),
            _ => None,
        }
    }

    fn cost(&self, space: &Space, bounds: Bounds) -> usize {
        let area = bounds.width() * bounds.height();
        match self {
            Self::Rect { rect, paints } => {
                let fill_cost = if paints.fill[3] != 0 { 3 * area } else { 0 };
                let stroke_cost = if paints.stroke[3] != 0 {
                    let border = rect_stroke_strips(*rect, paints.half, bounds)
                        .into_iter()
                        .flatten()
                        .map(|strip| strip.width() * strip.height())
                        .sum::<usize>();
                    3 * border
                } else {
                    0
                };
                fill_cost.saturating_add(stroke_cost)
            }
            Self::Circle { radius, paints, .. } => {
                let fill_cost = if paints.fill[3] != 0 { 3 * area } else { 0 };
                let stroke_cost = if paints.stroke[3] != 0 {
                    let r_out = *radius + paints.half + 1.0;
                    let r_in = (*radius - paints.half - 1.0).max(0.0);
                    let ring_area = (std::f64::consts::PI * (r_out * r_out - r_in * r_in)).ceil().max(1.0) as usize;
                    3 * ring_area.min(area)
                } else {
                    0
                };
                fill_cost.saturating_add(stroke_cost)
            }
            Self::Path { points, half, .. } => {
                segments(points, half + 1.0, space, bounds).fold(2 * area, |cost, (a, b, rows)| {
                    let columns = (row_reach(a, b, half + 1.0).ceil() as usize).min(rows.width());
                    cost.saturating_add(rows.height() * columns)
                })
            }
            Self::Text { glyphs, halo, .. } => glyphs
                .iter()
                .map(OutlinedGlyph::px_bounds)
                .fold(area.saturating_mul((2 * halo + 1).saturating_mul(2) + 4), |cost, b| {
                    cost.saturating_add((b.width() * b.height()) as usize)
                }),
        }
    }

    fn draw(&self, canvas: &mut Canvas<'_>, space: &Space, bounds: Bounds) {
        match self {
            Self::Rect { rect, paints } => {
                let [x0, y0, x1, y1] = *rect;
                if let Some(fill) = space.clip((x0, y0), (x1, y1)).filter(|_| paints.fill[3] != 0) {
                    canvas.paint(&Mask::from_fn(fill, |x, y| rect_coverage((x, y), *rect)), paints.fill);
                }
                if paints.stroke[3] != 0 {
                    let half = paints.half;
                    let outer = [x0 - half, y0 - half, x1 + half, y1 + half];
                    let inner = [x0 + half, y0 + half, x1 - half, y1 - half];
                    let ring = |x, y| rect_coverage((x, y), outer) - rect_coverage((x, y), inner);
                    for strip in rect_stroke_strips(*rect, half, bounds).into_iter().flatten() {
                        canvas.paint(&Mask::from_fn(strip, ring), paints.stroke);
                    }
                }
            }
            Self::Circle { center, radius, paints } => {
                let distance = |x: f64, y: f64| (x - center.0).hypot(y - center.1);
                if let Some(fill) = space.around(*center, radius + 1.0).filter(|_| paints.fill[3] != 0) {
                    canvas.paint(&Mask::from_fn(fill, |x, y| radius + 0.5 - distance(x, y)), paints.fill);
                }
                if paints.stroke[3] != 0 {
                    let r_out = *radius + paints.half + 0.5;
                    let r_in = (*radius - paints.half - 0.5).max(0.0);
                    for y in bounds.y0..bounds.y1 {
                        let cy = y as f64 + 0.5;
                        let dy = cy - center.1;
                        if dy.abs() > r_out {
                            continue;
                        }
                        let dx_out = (r_out * r_out - dy * dy).max(0.0).sqrt();
                        let x_left = ((center.0 - dx_out).floor() as isize).max(bounds.x0 as isize) as usize;
                        let x_right = ((center.0 + dx_out).ceil() as usize + 1).min(bounds.x1);
                        if r_in > 0.0 && dy.abs() < r_in {
                            let dx_in = (r_in * r_in - dy * dy).max(0.0).sqrt();
                            let hole_l = ((center.0 - dx_in).ceil() as usize).clamp(x_left, x_right);
                            let hole_r = ((center.0 + dx_in).floor() as usize).clamp(hole_l, x_right);
                            for x in (x_left..hole_l).chain(hole_r..x_right) {
                                let cov = paints.half + 0.5 - (distance(x as f64 + 0.5, cy) - radius).abs();
                                canvas.paint_pixel(x, y, paints.stroke, cov);
                            }
                        } else {
                            for x in x_left..x_right {
                                let cov = paints.half + 0.5 - (distance(x as f64 + 0.5, cy) - radius).abs();
                                canvas.paint_pixel(x, y, paints.stroke, cov);
                            }
                        }
                    }
                }
            }
            Self::Path { points, color, half } => {
                let reach = half + 1.0;
                let mut mask = Mask::new(bounds);
                for (a, b, area) in segments(points, reach, space, bounds) {
                    for y in area.y0..area.y1 {
                        let center = y as f64 + 0.5;
                        let Some((left, right)) = row_span(a, b, center, reach) else { continue };
                        for x in (left.floor() as usize).max(area.x0)..((right.ceil() + 1.0) as usize).min(area.x1) {
                            mask.raise(x, y, half + 0.5 - segment_distance((x as f64 + 0.5, center), a, b));
                        }
                    }
                }
                canvas.paint(&mask, *color);
            }
            Self::Text { glyphs, color, halo } => {
                let mask = glyph_mask(glyphs, bounds);
                canvas.paint(&mask.dilate(*halo), [0, 0, 0, mul(HALO_ALPHA, color[3])]);
                canvas.paint(&mask, *color);
            }
        }
    }
}

fn rect_stroke_strips([x0, y0, x1, y1]: [f64; 4], half: f64, bounds: Bounds) -> [Option<Bounds>; 4] {
    let inner = [x0 + half, y0 + half, x1 - half, y1 - half];
    if inner[2] <= inner[0] || inner[3] <= inner[1] {
        return [Some(bounds), None, None, None];
    }
    let hx0 = (inner[0].ceil().max(0.0) as usize).clamp(bounds.x0, bounds.x1);
    let hx1 = (inner[2].floor().max(0.0) as usize).clamp(hx0, bounds.x1);
    let hy0 = (inner[1].ceil().max(0.0) as usize).clamp(bounds.y0, bounds.y1);
    let hy1 = (inner[3].floor().max(0.0) as usize).clamp(hy0, bounds.y1);
    if hx0 >= hx1 || hy0 >= hy1 {
        return [Some(bounds), None, None, None];
    }
    let non_empty = |b: Bounds| (b.x0 < b.x1 && b.y0 < b.y1).then_some(b);
    [
        non_empty(Bounds { x0: bounds.x0, y0: bounds.y0, x1: bounds.x1, y1: hy0 }),
        non_empty(Bounds { x0: bounds.x0, y0: hy1, x1: bounds.x1, y1: bounds.y1 }),
        non_empty(Bounds { x0: bounds.x0, y0: hy0, x1: hx0, y1: hy1 }),
        non_empty(Bounds { x0: hx1, y0: hy0, x1: bounds.x1, y1: hy1 }),
    ]
}

#[cfg(test)]
mod tests {
    use opendyv_protocol::{CommandBody, CommandKind, CommandStyle, InkCommand, InkGesture, InkTool};

    use super::*;

    const BLUE: Rgba = [0, 0, 255, 255];
    const BLACK: Rgba = [0, 0, 0, 255];

    fn picture(width: usize, height: usize) -> (usize, usize) {
        (width, height)
    }

    fn ink(tool: InkTool, points: &[(f64, f64)], text: Option<&str>, color: Option<&str>) -> CommandBody {
        let mut cmd = CommandBody::empty(CommandKind::Ink);
        cmd.ink = Some(InkCommand {
            tool,
            gesture: InkGesture::Stroke,
            color: color.map(Into::into),
            size: None,
            speed: None,
            points: points.iter().map(|&(x, y)| CommandPoint { x, y }).collect(),
            text: text.map(Into::into),
        });
        cmd
    }

    fn issue_annotations() -> Arc<OverlayState> {
        let overlay = Arc::new(OverlayState::new());
        overlay.apply_command(&ink(InkTool::Text1, &[(850.0, 660.0)], Some("Click here"), None));
        overlay.apply_command(&ink(InkTool::Pen, &[(850.0, 700.0), (920.0, 700.0)], None, Some("#0000ff")));
        overlay
    }

    struct Frame {
        width: usize,
        rgba: Vec<u8>,
    }

    impl Frame {
        fn new(width: usize, height: usize, color: Rgba) -> Self {
            Self { width, rgba: color.repeat(width * height) }
        }

        fn height(&self) -> usize {
            self.rgba.len() / 4 / self.width
        }

        fn at(&self, x: usize, y: usize) -> Rgba {
            let i = (y * self.width + x) * 4;
            self.rgba[i..i + 4].try_into().unwrap()
        }

        fn paint(&mut self, annotations: &mut Annotations, picture: (usize, usize)) {
            let height = self.height();
            annotations.paint(&mut self.rgba, self.width, height, picture);
        }

        fn changed(&self, background: Rgba) -> Vec<(usize, usize)> {
            let width = self.width;
            (0..self.height())
                .flat_map(|y| (0..width).map(move |x| (x, y)))
                .filter(|&(x, y)| self.at(x, y) != background)
                .collect()
        }
    }

    fn inside((x, y): (usize, usize), [x0, y0, x1, y1]: [usize; 4]) -> bool {
        (x0..x1).contains(&x) && (y0..y1).contains(&y)
    }

    #[test]
    fn issue_callout_and_pen_stroke_land_on_their_picture_pixels() {
        let mut annotations = Annotations::new(issue_annotations());
        let mut frame = Frame::new(1280, 720, BLACK);
        frame.paint(&mut annotations, picture(1280, 720));

        for x in 851..=919 {
            for y in 699..=701 {
                assert_eq!(frame.at(x, y), BLUE, "stroke pixel ({x}, {y})");
            }
            assert_eq!(frame.at(x, 698), BLACK, "above the stroke at x={x}");
            assert_eq!(frame.at(x, 702), BLACK, "below the stroke at x={x}");
        }
        let stroke = [848, 698, 923, 703];
        let callout = [849, 659, 1000, 690];
        let changed = frame.changed(BLACK);
        assert!(changed.iter().all(|&p| inside(p, stroke) || inside(p, callout)), "stray pixels: {changed:?}");
        let text: Vec<_> = changed.iter().filter(|&&p| inside(p, callout) && !inside(p, stroke)).collect();
        assert!(text.len() > 150, "callout painted only {} pixels", text.len());
        assert!(text.iter().any(|&&(x, y)| x < 860 && y < 670), "callout does not start at its anchor");
        assert!(text.iter().all(|&&(x, y)| {
            let [r, g, b, _] = frame.at(x, y);
            b >= g && g >= r
        }));
    }

    fn covers_rect(rects: &[Rect], target: Rect) -> bool {
        (target.y..target.y + target.height).all(|y| {
            (target.x..target.x + target.width)
                .all(|x| rects.iter().any(|r| (r.x..r.x + r.width).contains(&x) && (r.y..r.y + r.height).contains(&y)))
        })
    }

    #[test]
    fn sheets_hold_the_video_drawings_and_report_what_changed() {
        let overlay = issue_annotations();
        let mut sheet = Sheet::new(Arc::clone(&overlay));
        let whole = Rect { x: 0, y: 0, width: 1280, height: 720 };
        assert_eq!(sheet.update(1280, 720, picture(1280, 720)), vec![whole]);
        assert!(sheet.update(1280, 720, picture(1280, 720)).is_empty());

        let mut frame = Frame::new(1280, 720, BLACK);
        frame.paint(&mut Annotations::new(Arc::clone(&overlay)), picture(1280, 720));
        let over_black: Vec<u8> =
            sheet.rgba().as_chunks::<4>().0.iter().flat_map(|&[r, g, b, _]| [r, g, b, 255]).collect();
        assert!(over_black == frame.rgba, "the window and the video disagree");
        let drawn = sheet.drawn_area().unwrap();
        let (right, bottom) = (drawn.x + drawn.width, drawn.y + drawn.height);
        assert!((840..=850).contains(&drawn.x) && (650..=670).contains(&drawn.y), "{drawn:?}");
        assert!((920..1010).contains(&right) && (702..710).contains(&bottom), "{drawn:?}");

        overlay.apply_command(&CommandBody::empty(CommandKind::ClearAnnotations));
        let cleared = sheet.update(1280, 720, picture(1280, 720));
        assert!(covers_rect(&cleared, drawn), "{cleared:?} did not cover {drawn:?}");
        assert!(sheet.rgba().iter().all(|&byte| byte == 0));
        assert_eq!(sheet.drawn_area(), None);
        assert_eq!(sheet.update(640, 360, picture(1280, 720)), vec![Rect { x: 0, y: 0, width: 640, height: 360 }]);
        assert_eq!(sheet.width(), 640);
    }

    fn notice() -> OverlayNotice {
        OverlayNotice { title: "opendyv 9.9.9 is available".into(), detail: "Ask your agent to update".into() }
    }

    #[test]
    fn the_notice_sits_in_the_top_right_corner_of_the_window_only() {
        let overlay = issue_annotations();
        let mut plain = Sheet::new(Arc::clone(&overlay));
        plain.update(1920, 1080, picture(1280, 720));
        overlay.set_notice(Some(notice()));
        let mut sheet = Sheet::new(Arc::clone(&overlay));
        sheet.update(1920, 1080, picture(1280, 720));
        assert!(sheet.has_drawings());
        let (with, without) = (sheet.rgba().as_chunks::<4>().0, plain.rgba().as_chunks::<4>().0);
        let differs: Vec<_> =
            (0..with.len()).filter(|&i| with[i] != without[i]).map(|i| (i % 1920, i / 1920)).collect();
        assert!(!differs.is_empty() && differs.iter().all(|&(x, y)| x > 1200 && y < 120), "{:?}", differs.first());
        let mut video = Frame::new(1920, 1080, BLACK);
        video.paint(&mut Annotations::new(Arc::clone(&overlay)), picture(1280, 720));
        let mut drawings = Frame::new(1920, 1080, BLACK);
        drawings.paint(&mut Annotations::new(issue_annotations()), picture(1280, 720));
        assert!(video.rgba == drawings.rgba, "the capturer painted the notice");

        overlay.apply_command(&CommandBody::empty(CommandKind::ClearAnnotations));
        let dirty = sheet.update(1920, 1080, picture(1280, 720));
        assert!(!sheet.has_drawings());
        let card = sheet.drawn_area().unwrap();
        assert!(dirty.iter().any(|r| r.x < card.x && r.y + r.height > 1000), "{dirty:?} {card:?}");
        assert!(card.x > 1200 && card.x + card.width == 1902 && card.y == 18 && card.height < 100, "{card:?}");
        let pixels = sheet.rgba().as_chunks::<4>().0;
        let on_card = |x, y| inside((x, y), [card.x, card.y, card.x + card.width, card.y + card.height]);
        assert!((0..1080).all(|y| (0..1920).all(|x| on_card(x, y) || pixels[y * 1920 + x] == [0; 4])));
        let centre = pixels[(card.y + card.height / 2) * 1920 + card.x + card.width / 2];
        assert!(centre[3] >= NOTICE_BACKDROP[3], "{centre:?}");
        assert!(pixels.iter().any(|&[r, g, b, a]| a == 255 && r == g && g == b && r > 200), "no title text");

        overlay.set_notice(None);
        let cleared = sheet.update(1920, 1080, picture(1280, 720));
        assert!(covers_rect(&cleared, card), "{cleared:?} did not cover {card:?}");
        assert!(sheet.rgba().iter().all(|&byte| byte == 0));
        assert!(sheet.update(1920, 1080, picture(1280, 720)).is_empty());
    }

    #[test]
    fn the_notice_scales_with_the_window_ignores_the_lens_and_keeps_its_revision() {
        let overlay = Arc::new(OverlayState::new());
        overlay.set_notice(Some(notice()));
        let (revision, _) = overlay.notice_since(0).unwrap();
        overlay.set_notice(Some(notice()));
        assert!(overlay.notice_since(revision).is_none());
        let mut small = Sheet::new(Arc::clone(&overlay));
        small.update(1920, 1080, picture(1280, 720));
        let mut large = Sheet::new(Arc::clone(&overlay));
        large.update(3840, 2160, picture(1280, 720));
        let (small, large) = (small.drawn_area().unwrap(), large.drawn_area().unwrap());
        assert!(large.height.abs_diff(2 * small.height) <= 2, "{small:?} {large:?}");
        let mut lens = Sheet::new(Arc::clone(&overlay));
        let area = OverlayArea { x: 0.0, y: 0.5, width: 0.25, height: 0.25 };
        lens.update_within(1920, 1080, picture(1280, 720), Some(area));
        assert_eq!(lens.drawn_area(), Some(small));
        assert_eq!(overlay.notice(), Some(notice()));
    }

    #[test]
    fn a_sheet_draws_the_picture_only_inside_its_area() {
        let overlay = issue_annotations();
        let mut lens = Sheet::new(Arc::clone(&overlay));
        assert!(!lens.update(320, 180, picture(1280, 720)).is_empty());
        let mut sheet = Sheet::new(Arc::clone(&overlay));
        let area = OverlayArea { x: 0.5, y: 0.5, width: 0.25, height: 0.25 };
        assert_eq!(
            sheet.update_within(1280, 720, picture(1280, 720), Some(area)),
            vec![Rect { x: 0, y: 0, width: 1280, height: 720 }]
        );
        assert!(sheet.update_within(1280, 720, picture(1280, 720), Some(area)).is_empty());
        let pixel = |sheet: &Sheet, x: usize, y: usize| sheet.rgba().as_chunks::<4>().0[y * sheet.width() + x];
        let drawn = sheet.drawn_area().unwrap();
        let inside = lens.drawn_area().unwrap();
        assert_eq!(
            (drawn.x, drawn.y, drawn.width, drawn.height),
            (inside.x + 640, inside.y + 360, inside.width, inside.height)
        );
        for y in 0..720 {
            for x in 0..1280 {
                let expected = if (640..960).contains(&x) && (360..540).contains(&y) {
                    pixel(&lens, x - 640, y - 360)
                } else {
                    TRANSPARENT
                };
                assert_eq!(pixel(&sheet, x, y), expected, "({x}, {y})");
            }
        }

        let moved = OverlayArea { x: 0.0, y: 0.0, width: 0.25, height: 0.25 };
        let changed = sheet.update_within(1280, 720, picture(1280, 720), Some(moved));
        assert!(covers_rect(&changed, drawn), "{changed:?} did not cover {drawn:?}");
        assert_eq!(sheet.drawn_area().map(|area| (area.x, area.y)), Some((inside.x, inside.y)));
        let off = OverlayArea { x: 1.0, y: 0.0, width: 0.25, height: 0.25 };
        sheet.update_within(1280, 720, picture(1280, 720), Some(off));
        assert!(!sheet.has_drawings() && sheet.rgba().iter().all(|&byte| byte == 0));
    }

    #[test]
    fn frames_tell_whether_they_already_show_the_solid_drawings() {
        let mut annotations = Annotations::new(issue_annotations());
        let black = Frame::new(1280, 720, BLACK);
        let mut shown = Frame::new(1280, 720, BLACK);
        shown.paint(&mut Annotations::new(issue_annotations()), picture(1280, 720));
        assert_eq!(annotations.shown_in(&shown.rgba, 1280, 720, picture(1280, 720)), Some(true));
        assert_eq!(annotations.shown_in(&black.rgba, 1280, 720, picture(1280, 720)), Some(false));
        let mut partly = Frame::new(1280, 720, BLACK);
        partly.paint(&mut Annotations::new(issue_annotations()), picture(1280, 720));
        let i = (700 * 1280 + 885) * 4;
        partly.rgba[i..i + 4].copy_from_slice(&BLACK);
        assert_eq!(
            annotations.shown_in(&partly.rgba, 1280, 720, picture(1280, 720)),
            Some(false),
            "one solid pixel missing"
        );

        let veil = Arc::new(OverlayState::new());
        let mut fill = CommandBody::empty(CommandKind::Fill);
        fill.from = Some(CommandPoint { x: 0.25, y: 0.25 });
        fill.to = Some(CommandPoint { x: 0.75, y: 0.75 });
        fill.style = Some(CommandStyle { color: Some("#00ff0080".into()), ..Default::default() });
        veil.apply_command(&fill);
        assert_eq!(Annotations::new(veil).shown_in(&black.rgba, 1280, 720, picture(1280, 720)), None);
        assert_eq!(
            Annotations::new(Arc::new(OverlayState::new())).shown_in(&black.rgba, 1280, 720, picture(1280, 720)),
            None
        );
    }

    #[test]
    fn downscaled_pictures_scale_drawings_to_source_pixels() {
        let mut annotations = Annotations::new(issue_annotations());
        let mut frame = Frame::new(2560, 1440, BLACK);
        frame.paint(&mut annotations, picture(1280, 720));
        for x in [1704, 1770, 1836] {
            for y in 1398..=1403 {
                assert_eq!(frame.at(x, y), BLUE, "stroke pixel ({x}, {y})");
            }
            assert_eq!(frame.at(x, 1396), BLACK);
            assert_eq!(frame.at(x, 1405), BLACK);
        }
        assert!(frame.changed(BLACK).iter().all(|&(x, y)| x >= 1696 && y >= 1316));
    }

    #[test]
    fn normalized_points_scale_with_the_frame() {
        let overlay = Arc::new(OverlayState::new());
        overlay.apply_command(&ink(InkTool::Pen, &[(0.25, 0.5), (0.75, 0.5)], None, Some("#00f")));
        let mut frame = Frame::new(1000, 400, BLACK);
        frame.paint(&mut Annotations::new(overlay), picture(500, 200));
        assert_eq!(frame.at(500, 200), BLUE);
        assert_eq!(frame.at(260, 200), BLUE);
        assert_eq!(frame.at(500, 195), BLACK);
        assert_eq!(frame.at(240, 200), BLACK);
    }

    #[test]
    fn clearing_or_drawing_nothing_leaves_frames_untouched() {
        let overlay = issue_annotations();
        let mut annotations = Annotations::new(Arc::clone(&overlay));
        let mut frame = Frame::new(1280, 720, BLACK);
        frame.paint(&mut annotations, picture(1280, 720));
        assert!(!frame.changed(BLACK).is_empty());
        assert!(annotations.layer.is_some());

        overlay.apply_command(&CommandBody::empty(CommandKind::ClearAnnotations));
        let mut frame = Frame::new(1280, 720, BLACK);
        frame.paint(&mut annotations, picture(1280, 720));
        assert!(frame.changed(BLACK).is_empty());
        assert!(annotations.layer.is_none() && annotations.drawables.is_empty());

        let mut idle = Annotations::new(Arc::new(OverlayState::new()));
        frame.paint(&mut idle, picture(1280, 720));
        assert!(frame.changed(BLACK).is_empty());
    }

    #[test]
    fn erased_stroke_leaves_the_video_and_the_callout_stays() {
        let overlay = issue_annotations();
        let mut annotations = Annotations::new(Arc::clone(&overlay));
        let mut frame = Frame::new(1280, 720, BLACK);
        frame.paint(&mut annotations, picture(1280, 720));
        assert_eq!(frame.at(885, 700), BLUE);

        let eraser = ink(InkTool::Eraser, &[(840.0, 700.0), (930.0, 700.0)], None, None);
        assert_eq!(overlay.apply_command(&eraser), super::super::OverlayOutcome::Erased(1));
        let mut frame = Frame::new(1280, 720, BLACK);
        frame.paint(&mut annotations, picture(1280, 720));
        let changed = frame.changed(BLACK);
        assert!(changed.iter().all(|&p| inside(p, [849, 659, 1000, 690])), "stray pixels: {changed:?}");
        assert!(changed.len() > 150, "callout painted only {} pixels", changed.len());
    }

    #[test]
    fn layers_follow_revisions_and_frame_sizes() {
        let overlay = Arc::new(OverlayState::new());
        let mut annotations = Annotations::new(Arc::clone(&overlay));
        let mut frame = Frame::new(320, 180, BLACK);
        frame.paint(&mut annotations, picture(320, 180));
        assert!(annotations.layer.is_none());

        overlay.apply_command(&ink(InkTool::Pen, &[(10.0, 10.0)], None, Some("#00f")));
        frame.paint(&mut annotations, picture(320, 180));
        assert_eq!(frame.at(10, 10), BLUE);

        overlay.apply_command(&ink(InkTool::Pen, &[(100.0, 100.0)], None, Some("#00f")));
        let mut frame = Frame::new(640, 360, BLACK);
        frame.paint(&mut annotations, picture(320, 180));
        assert_eq!(frame.at(21, 21), BLUE);
        assert_eq!(frame.at(201, 201), BLUE);
        assert_eq!(annotations.layer.as_ref().map(|layer| layer.space.width), Some(640));
    }

    #[test]
    fn shapes_match_the_preview_styles() {
        let overlay = Arc::new(OverlayState::new());
        let mut boxed = CommandBody::empty(CommandKind::Box);
        boxed.from = Some(CommandPoint { x: 10.0, y: 20.0 });
        boxed.to = Some(CommandPoint { x: 110.0, y: 60.0 });
        boxed.style = Some(CommandStyle { color: Some("#ff0000".into()), ..Default::default() });
        overlay.apply_command(&boxed);
        let mut fill = CommandBody::empty(CommandKind::Fill);
        fill.from = Some(CommandPoint { x: 200.0, y: 20.0 });
        fill.to = Some(CommandPoint { x: 240.0, y: 60.0 });
        fill.style = Some(CommandStyle { color: Some("#00ff0080".into()), ..Default::default() });
        overlay.apply_command(&fill);
        let mut hidden = CommandBody::empty(CommandKind::Circle);
        hidden.center = Some(CommandPoint { x: 160.0, y: 120.0 });
        hidden.style = Some(CommandStyle { color: Some("none".into()), ..Default::default() });
        overlay.apply_command(&hidden);
        let mut ring = CommandBody::empty(CommandKind::Circle);
        ring.center = Some(CommandPoint { x: 280.0, y: 140.0 });
        ring.radius = Some(20.0);
        overlay.apply_command(&ring);

        let mut frame = Frame::new(320, 180, BLACK);
        frame.paint(&mut Annotations::new(overlay), picture(320, 180));
        let red = [255, 0, 0, 255];
        for y in [30, 40, 50] {
            assert_eq!(frame.at(10, y), red);
            assert_eq!(frame.at(110, y), red);
            assert_eq!(frame.at(60, y), BLACK);
        }
        assert_eq!(frame.at(60, 20), red);
        assert_eq!(frame.at(60, 60), red);
        assert_eq!(frame.at(220, 40), [0, 128, 0, 255]);
        assert_eq!(frame.at(160, 120), BLACK);
        assert_eq!(frame.at(280, 140), BLACK);
        assert_eq!(frame.at(300, 140), [56, 189, 248, 255]);
        assert_eq!(frame.at(280, 120), [56, 189, 248, 255]);
    }

    #[test]
    fn far_and_huge_drawings_stay_bounded() {
        let overlay = Arc::new(OverlayState::new());
        let far = (u32::MAX - 1) as f64;
        overlay.apply_command(&ink(InkTool::Pen, &[(-far, -far), (-far, far)], None, None));
        overlay.apply_command(&ink(InkTool::Text1, &[(far, 10.0)], Some("away"), None));
        overlay.apply_command(&ink(InkTool::Text1, &[(-far, 10.0)], Some(&"x".repeat(4096)), None));
        let mut frame = Frame::new(320, 180, BLACK);
        let mut annotations = Annotations::new(Arc::clone(&overlay));
        frame.paint(&mut annotations, picture(320, 180));
        assert!(frame.changed(BLACK).is_empty());

        let mut circle = CommandBody::empty(CommandKind::Circle);
        circle.center = Some(CommandPoint { x: 160.0, y: 90.0 });
        circle.radius = Some(far);
        circle.style = Some(CommandStyle { fill: Some("#00f".into()), ..Default::default() });
        overlay.apply_command(&circle);
        frame.paint(&mut annotations, picture(320, 180));
        assert_eq!(frame.at(0, 0), BLUE);
        assert_eq!(frame.at(319, 179), BLUE);
    }

    #[test]
    fn costly_drawings_stay_out_of_the_video() {
        let overlay = Arc::new(OverlayState::new());
        let blue = Some("#0000ff");
        overlay.apply_command(&ink(InkTool::Pen, &[(20.0, 20.0), (60.0, 20.0)], None, blue));
        let zigzag: Vec<_> = (0..7690).map(|i| if i % 2 == 0 { (0.0, 0.0) } else { (1279.0, 719.0) }).collect();
        overlay.apply_command(&ink(InkTool::Pen, &zigzag, None, blue));
        overlay.apply_command(&ink(InkTool::Pen, &[(20.0, 700.0), (60.0, 700.0)], None, blue));
        let mut frame = Frame::new(1280, 720, BLACK);
        frame.paint(&mut Annotations::new(overlay), picture(1280, 720));
        assert_eq!(frame.at(40, 20), BLUE);
        assert_eq!(frame.at(40, 700), BLUE);
        assert_eq!(frame.at(640, 360), BLACK);
    }

    #[test]
    fn budget_counts_every_pass_over_a_fill() {
        let overlay = Arc::new(OverlayState::new());
        for fill in ["#f00", "#0000ff80"] {
            let mut rect = CommandBody::empty(CommandKind::Fill);
            rect.from = Some(CommandPoint { x: 0.0, y: 0.0 });
            rect.to = Some(CommandPoint { x: 1279.0, y: 719.0 });
            rect.style = Some(CommandStyle { fill: Some(fill.into()), ..Default::default() });
            overlay.apply_command(&rect);
        }
        let mut frame = Frame::new(3840, 2160, BLACK);
        frame.paint(&mut Annotations::new(overlay), picture(1280, 720));
        assert_eq!(frame.at(1920, 1080), [0, 0, 128, 255]);
    }

    #[test]
    fn multi_line_labels_stack_lines() {
        let overlay = Arc::new(OverlayState::new());
        overlay.apply_command(&ink(InkTool::Text1, &[(10.0, 10.0)], Some("Top\nBottom"), Some("#fff")));
        let mut frame = Frame::new(320, 180, BLACK);
        frame.paint(&mut Annotations::new(overlay), picture(320, 180));
        let changed = frame.changed(BLACK);
        assert!(changed.iter().any(|&(_, y)| y < 30));
        assert!(changed.iter().any(|&(_, y)| y > 35));
        assert!(changed.iter().all(|&(_, y)| (9..60).contains(&y)));
    }

    #[test]
    fn incremental_append_matches_full_render_including_area_notice_and_budget_fallback() {
        let overlay = Arc::new(OverlayState::new());
        overlay.set_notice(Some(OverlayNotice { title: "Update ready".into(), detail: "Restart to apply".into() }));
        let area = Some(OverlayArea { x: 0.05, y: 0.05, width: 0.7, height: 0.7 });
        let pic = (640, 360);
        let mut incremental = Sheet::new(Arc::clone(&overlay));
        incremental.update_within(640, 360, pic, area);

        let mut boxed = CommandBody::empty(CommandKind::Box);
        boxed.from = Some(CommandPoint { x: 20.0, y: 20.0 });
        boxed.to = Some(CommandPoint { x: 240.0, y: 140.0 });
        boxed.style = Some(CommandStyle { color: Some("#ff0000".into()), width: Some(3.0), ..Default::default() });

        let mut circle = CommandBody::empty(CommandKind::Circle);
        circle.center = Some(CommandPoint { x: 180.0, y: 120.0 });
        circle.radius = Some(45.0);
        circle.style = Some(CommandStyle {
            color: Some("#00ff00".into()),
            fill: Some("#0000ff40".into()),
            width: Some(4.0),
            ..Default::default()
        });

        let commands = [
            ink(InkTool::Text1, &[(40.0, 40.0)], Some("Step 1"), Some("#38bdf8")),
            ink(InkTool::Pen, &[(30.0, 60.0), (190.0, 95.0), (260.0, 70.0)], None, Some("#ff00ff")),
            ink(InkTool::Pen2, &[(80.0, 50.0), (220.0, 110.0)], None, Some("#ffff00")),
            boxed,
            circle,
            ink(InkTool::Text1, &[(150.0, 110.0)], Some("Overlap"), Some("#ffffff")),
        ];
        for cmd in &commands {
            overlay.apply_command(cmd);
            incremental.update_within(640, 360, pic, area);
        }

        let mut fresh = Sheet::new(Arc::clone(&overlay));
        fresh.update_within(640, 360, pic, area);
        assert_eq!(incremental.rgba(), fresh.rgba(), "incremental append diverged from fresh full render");

        // Budget overflow fallback: add an over-budget zigzag followed by a cheap stroke; both
        // incremental and fresh sheets must still agree byte-for-byte.
        let zigzag: Vec<_> = (0..7690).map(|i| if i % 2 == 0 { (0.0, 0.0) } else { (639.0, 359.0) }).collect();
        overlay.apply_command(&ink(InkTool::Pen, &zigzag, None, Some("#0000ff")));
        incremental.update_within(640, 360, pic, area);
        overlay.apply_command(&ink(InkTool::Pen, &[(20.0, 300.0), (100.0, 300.0)], None, Some("#00ff00")));
        incremental.update_within(640, 360, pic, area);

        let mut fresh_after_budget = Sheet::new(Arc::clone(&overlay));
        fresh_after_budget.update_within(640, 360, pic, area);
        assert_eq!(
            incremental.rgba(),
            fresh_after_budget.rgba(),
            "incremental append diverged after budget-skipped drawable"
        );
    }

    #[test]
    fn disjoint_annotations_and_notice_return_tight_dirty_rects() {
        let (w, h) = (3840, 2160);
        let pic = (1280, 720);
        let total_px = w * h;
        let dirty_px = |rects: &[Rect]| -> usize { rects.iter().map(|r| r.width * r.height).sum() };

        // Opposite-corner labels + small center stroke.
        let overlay = Arc::new(OverlayState::new());
        let mut sheet = Sheet::new(Arc::clone(&overlay));
        sheet.update_within(w, h, pic, None);
        overlay.apply_command(&ink(InkTool::Text1, &[(20.0, 20.0)], Some("Top left"), Some("#38bdf8")));
        overlay.apply_command(&ink(InkTool::Text1, &[(1150.0, 680.0)], Some("Bottom right"), Some("#38bdf8")));
        sheet.update_within(w, h, pic, None);

        overlay.apply_command(&ink(InkTool::Pen, &[(600.0, 360.0), (650.0, 360.0)], None, Some("#ff0000")));
        let stroke_dirty = sheet.update_within(w, h, pic, None);
        assert!(!stroke_dirty.is_empty());
        assert!(
            dirty_px(&stroke_dirty) * 100 < total_px,
            "small stroke dirtied too much of 4K sheet: {} px across {} rects",
            dirty_px(&stroke_dirty),
            stroke_dirty.len()
        );

        // Clear should dirty only the previously occupied tiles and leave all pixels transparent.
        overlay.apply_command(&CommandBody::empty(CommandKind::ClearAnnotations));
        let clear_dirty = sheet.update_within(w, h, pic, None);
        assert!(!clear_dirty.is_empty());
        assert!(
            dirty_px(&clear_dirty) * 50 < total_px,
            "clear dirtied too much of 4K sheet: {} px across {} rects",
            dirty_px(&clear_dirty),
            clear_dirty.len()
        );
        assert!(sheet.rgba().iter().all(|&b| b == 0), "sheet must be completely transparent after clear");

        // Top-right UpdateNotice + bottom-left stroke must not stretch dirty rect across screen.
        overlay
            .set_notice(Some(OverlayNotice { title: "Update available".into(), detail: "Run opendyv update".into() }));
        sheet.update_within(w, h, pic, None);
        overlay.apply_command(&ink(InkTool::Pen, &[(40.0, 680.0), (140.0, 680.0)], None, Some("#00ff00")));
        let notice_dirty = sheet.update_within(w, h, pic, None);
        assert!(!notice_dirty.is_empty());
        assert!(
            dirty_px(&notice_dirty) * 100 < total_px,
            "notice stretched bottom-left stroke dirty area: {} px across {} rects",
            dirty_px(&notice_dirty),
            notice_dirty.len()
        );
    }

    #[test]
    fn large_hollow_stroked_box_renders_at_6k_within_budget() {
        let (w, h) = (6144, 3456);
        let overlay = Arc::new(OverlayState::new());
        let mut sheet = Sheet::new(Arc::clone(&overlay));
        sheet.update_within(w, h, (1280, 720), None);

        let mut rect = CommandBody::empty(CommandKind::Box);
        rect.from = Some(CommandPoint { x: 0.05, y: 0.05 });
        rect.to = Some(CommandPoint { x: 0.95, y: 0.95 });
        rect.style = Some(CommandStyle { color: Some("#ff0000".into()), width: Some(4.0), ..Default::default() });
        overlay.apply_command(&rect);

        let dirty = sheet.update_within(w, h, (1280, 720), None);
        let dirty_px: usize = dirty.iter().map(|r| r.width * r.height).sum();
        assert!(!dirty.is_empty(), "large hollow stroked box at 6K must not be dropped by MAX_RASTER_WORK");
        assert!(dirty_px * 10 < w * h, "hollow stroked box should only dirty border tiles, got {dirty_px} px");
        // Top border center pixel must be red, center interior must be transparent.
        let top_y = (0.05 * h as f64).round() as usize;
        let mid_x = w / 2;
        let mid_y = h / 2;
        let px = |x: usize, y: usize| -> [u8; 4] {
            let i = (y * w + x) * 4;
            sheet.rgba()[i..i + 4].try_into().unwrap()
        };
        assert_eq!(px(mid_x, top_y), [255, 0, 0, 255]);
        assert_eq!(px(mid_x, mid_y), [0, 0, 0, 0]);
    }

    #[test]
    fn separable_mask_dilate_matches_naive_2d() {
        let bounds = Bounds { x0: 0, y0: 0, x1: 29, y1: 23 };
        let mut mask = Mask::new(bounds);
        for &(x, y, v) in &[(0, 0, 0.4), (3, 4, 0.8), (14, 11, 1.0), (15, 12, 0.6), (28, 22, 0.9), (20, 2, 0.3)] {
            mask.raise(x, y, v);
        }
        let w = bounds.width();
        let h = bounds.height();
        for radius in [0usize, 1, 2, 5] {
            let fast = mask.dilate(radius);
            let mut naive = vec![0u8; w * h];
            for y in 0..h {
                for x in 0..w {
                    let mut peak = 0u8;
                    for dy in y.saturating_sub(radius)..=(y + radius).min(h - 1) {
                        for dx in x.saturating_sub(radius)..=(x + radius).min(w - 1) {
                            peak = peak.max(mask.coverage[dy * w + dx]);
                        }
                    }
                    naive[y * w + x] = peak;
                }
            }
            assert_eq!(fast.coverage, naive, "dilate mismatch for radius={radius}");
        }
    }
}
