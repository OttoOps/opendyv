use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use arc_swap::ArcSwapOption;

use super::{DesktopRect, MaskGeometry, PixelRect, Segment, Unavailable};
use crate::PlatformError;
use crate::window_tracking::{ProtectedSet, WindowId, WindowRect};

/// Runtime privacy state that capture, the send path and the input gate share.
///
/// `protect_epoch` never goes down. Whoever adds protection publishes the new state first and
/// then raises the epoch with release ordering; readers load the epoch with acquire ordering
/// before the state, so a frame stamped with an epoch enforced at least that epoch's state.
#[derive(Debug, Default)]
pub struct PrivacyHealth {
    protect_epoch: AtomicU64,
    keyframe_epoch: AtomicU64,
    fail_closed: AtomicU8,
    frame_mask: ArcSwapOption<FrameMask>,
}

impl PrivacyHealth {
    pub fn protect_epoch(&self) -> u64 {
        self.protect_epoch.load(Ordering::Acquire)
    }

    /// The epoch of the newest keyframe the send path has written.
    pub fn keyframe_epoch(&self) -> u64 {
        self.keyframe_epoch.load(Ordering::Acquire)
    }

    pub fn record_keyframe_written(&self, epoch: u64) {
        self.keyframe_epoch.fetch_max(epoch, Ordering::AcqRel);
    }

    /// Set while capture streams fail-closed frames; the input gate refuses every command then.
    pub fn fail_closed(&self) -> Option<Unavailable> {
        Unavailable::from_code(self.fail_closed.load(Ordering::Acquire))
    }

    /// The mask of the last encoded frame. A frame whose mask equals the one before keeps the
    /// same `Arc`; `None` until the first masked capturer encodes a frame.
    pub fn frame_mask(&self) -> Option<Arc<FrameMask>> {
        self.frame_mask.load_full()
    }

    pub(crate) fn raise_protect_epoch(&self) {
        let mut epoch = self.protect_epoch.load(Ordering::Acquire);
        while let Some(next) = epoch.checked_add(1) {
            match self.protect_epoch.compare_exchange_weak(epoch, next, Ordering::AcqRel, Ordering::Acquire) {
                Ok(_) => return,
                Err(actual) => epoch = actual,
            }
        }
    }

    /// Raises the epoch from `seen`, or returns `None` when another writer raised it first.
    pub(crate) fn raise_protect_epoch_from(&self, seen: u64) -> Result<Option<u64>, PlatformError> {
        let next = seen
            .checked_add(1)
            .ok_or_else(|| PlatformError::Capture("privacy protection epoch is exhausted".into()))?;
        Ok(self.protect_epoch.compare_exchange(seen, next, Ordering::AcqRel, Ordering::Acquire).ok().map(|_| next))
    }

    pub(crate) fn set_fail_closed(&self, reason: Option<Unavailable>) {
        self.fail_closed.store(reason.map_or(0, Unavailable::code), Ordering::Release);
    }

    pub(crate) fn publish_frame_mask(&self, mask: Arc<FrameMask>) {
        self.frame_mask.store(Some(mask));
    }
}

/// The mask one encoded frame carried, with the state it enforced.
#[derive(Debug, Clone, PartialEq)]
pub struct FrameMask {
    pub revision: u64,
    pub protect_epoch: u64,
    pub snapshot_serial: Option<u64>,
    /// The revision of the App Lens the frame was cropped to, if one showed it.
    pub lens_revision: Option<u64>,
    /// The captured area in desktop coordinates, which the encoded frame spans.
    pub area: DesktopRect,
    pub mask: EncodedMask,
}

impl FrameMask {
    /// Whether the desktop point lies in the footprint of an encoded pixel this frame masked.
    pub fn masks_point(&self, x: f64, y: f64) -> bool {
        let (width, height) = self.mask.size();
        let pixel = |value: f64, start: f64, end: f64, pixels: u32| {
            let offset = (value - start) * f64::from(pixels) / (end - start);
            (0.0..f64::from(pixels)).contains(&offset).then_some(offset as u32)
        };
        match (pixel(x, self.area.x0, self.area.x1, width), pixel(y, self.area.y0, self.area.y1, height)) {
            (Some(x), Some(y)) => self.mask.masks(x, y),
            _ => false,
        }
    }

    /// Whether some encoded pixel whose footprint meets desktop rectangle `rect` is left unmasked.
    pub(crate) fn shows_some_of(&self, rect: WindowRect) -> bool {
        let (width, height) = self.mask.size();
        let (span_x, span_y) = (self.area.x1 - self.area.x0, self.area.y1 - self.area.y0);
        if self.mask.full || width == 0 || height == 0 || span_x <= 0.0 || span_y <= 0.0 {
            return false;
        }
        let pixels = |start: i32, extent: u32, origin: f64, span: f64, pixels: u32| {
            let scale = f64::from(pixels) / span;
            let from = ((f64::from(start) - origin) * scale).floor().clamp(0.0, f64::from(pixels));
            let to = ((f64::from(start) + f64::from(extent) - origin) * scale).ceil().clamp(0.0, f64::from(pixels));
            (from as u32, to as u32)
        };
        let (x0, x1) = pixels(rect.x, rect.width, self.area.x0, span_x, width);
        let (y0, y1) = pixels(rect.y, rect.height, self.area.y0, span_y, height);
        let as_rect = |r: &PixelRect| WindowRect::new(r.x0 as i32, r.y0 as i32, r.x1 - r.x0, r.y1 - r.y0);
        let footprint = as_rect(&PixelRect { x0, y0, x1: x1.max(x0), y1: y1.max(y0) });
        let exclusions: Vec<WindowRect> = self.mask.exclusions.iter().map(as_rect).collect();
        let Some(pieces) = footprint.uncovered_exactly(&exclusions) else { return false };
        let visible: Vec<WindowRect> = self.mask.visible.iter().map(as_rect).collect();
        pieces.iter().any(|piece| !self.mask.spotlight || visible.iter().any(|lit| piece.intersection(lit).is_some()))
    }

    /// Whether any encoded pixel whose footprint meets desktop rectangle `rect` is masked.
    pub(crate) fn masks_rect(&self, rect: WindowRect) -> bool {
        let (width, height) = self.mask.size();
        let (span_x, span_y) = (self.area.x1 - self.area.x0, self.area.y1 - self.area.y0);
        if width == 0 || height == 0 || span_x <= 0.0 || span_y <= 0.0 || rect.is_empty() {
            return false;
        }
        let pixels = |start: i32, extent: u32, origin: f64, span: f64, pixels: u32| {
            let scale = f64::from(pixels) / span;
            let from = ((f64::from(start) - origin) * scale).floor().clamp(0.0, f64::from(pixels));
            let to = ((f64::from(start) + f64::from(extent) - origin) * scale).ceil().clamp(0.0, f64::from(pixels));
            (from as u32, to as u32)
        };
        let (x0, x1) = pixels(rect.x, rect.width, self.area.x0, span_x, width);
        let (y0, y1) = pixels(rect.y, rect.height, self.area.y0, span_y, height);
        let as_rect = |r: &PixelRect| WindowRect::new(r.x0 as i32, r.y0 as i32, r.x1 - r.x0, r.y1 - r.y0);
        let footprint = as_rect(&PixelRect { x0, y0, x1: x1.max(x0), y1: y1.max(y0) });
        if footprint.is_empty() {
            return false;
        }
        if self.mask.full {
            return true;
        }
        if self.mask.exclusions.iter().any(|r| as_rect(r).intersection_area(&footprint) > 0) {
            return true;
        }
        if self.mask.spotlight {
            let visible: Vec<WindowRect> = self.mask.visible.iter().map(as_rect).collect();
            return footprint.uncovered_exactly(&visible).is_none_or(|uncovered| !uncovered.is_empty());
        }
        false
    }

    /// Whether a desktop path touches the closed footprint of an encoded pixel this frame masked.
    pub(crate) fn masks_path(&self, path: Segment) -> bool {
        let (width, height) = self.mask.size();
        let (span_x, span_y) = (self.area.x1 - self.area.x0, self.area.y1 - self.area.y0);
        if width == 0 || height == 0 || span_x <= 0.0 || span_y <= 0.0 {
            return false;
        }
        let (scale_x, scale_y) = (f64::from(width) / span_x, f64::from(height) / span_y);
        let encoded = path.map(|(x, y)| ((x - self.area.x0) * scale_x, (y - self.area.y0) * scale_y));
        let Some(inside) = encoded.clip([0.0, 0.0, f64::from(width), f64::from(height)]) else {
            return false;
        };
        let bounds = |rect: &PixelRect| [rect.x0, rect.y0, rect.x1, rect.y1].map(f64::from);
        self.mask.full
            || self.mask.exclusions.iter().any(|rect| encoded.clip(bounds(rect)).is_some())
            || (self.mask.spotlight && !encoded.covered_by(inside, self.mask.visible.iter().map(bounds)))
    }
}

/// The encoded pixels a frame masks: the whole frame, or the exclusions plus, when a spotlight is
/// active, everything outside its visible boxes.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EncodedMask {
    width: u32,
    height: u32,
    full: bool,
    exclusions: Vec<PixelRect>,
    windows: Vec<Option<WindowId>>,
    spotlight: bool,
    visible: Vec<PixelRect>,
}

impl EncodedMask {
    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    pub fn is_empty(&self) -> bool {
        !self.full && !self.spotlight && self.exclusions.is_empty()
    }

    pub fn is_full(&self) -> bool {
        self.full
    }

    pub fn exclusions(&self) -> &[PixelRect] {
        &self.exclusions
    }

    pub fn visible(&self) -> Option<&[PixelRect]> {
        self.spotlight.then_some(self.visible.as_slice())
    }

    #[cfg(test)]
    pub(crate) fn excluding(size: (u32, u32), exclusions: Vec<PixelRect>) -> Self {
        let windows = vec![None; exclusions.len()];
        Self { width: size.0, height: size.1, exclusions, windows, ..Self::default() }
    }

    pub fn masks(&self, x: u32, y: u32) -> bool {
        x < self.width
            && y < self.height
            && (self.full
                || self.exclusions.iter().any(|rect| rect.contains(x, y))
                || (self.spotlight && !self.visible.iter().any(|rect| rect.contains(x, y))))
    }

    pub(crate) fn clear(&mut self, (width, height): (u32, u32)) {
        (self.width, self.height) = (width, height);
        self.full = false;
        self.spotlight = false;
        self.exclusions.clear();
        self.windows.clear();
        self.visible.clear();
    }

    pub(crate) fn cover_frame(&mut self, size: (u32, u32)) {
        self.clear(size);
        self.full = true;
    }

    pub(crate) fn cover(&mut self, geometry: &MaskGeometry, set: &ProtectedSet) -> Result<(), PlatformError> {
        self.clear(geometry.encoded_size());
        for protected in set.rects() {
            if let Some(rect) = geometry.exclusion(protected.rect.into())? {
                self.exclusions.push(rect);
                self.windows.push(protected.window);
            }
        }
        self.spotlight = !set.spotlights().is_empty();
        for &spotlight in set.spotlights() {
            self.visible.extend(geometry.spotlight(spotlight.into())?);
        }
        Ok(())
    }

    /// Whether this mask hides an encoded pixel that `previous` showed, other than by moving or
    /// resizing a window `previous` already protected. A previous frame of another size, or none,
    /// showed everything.
    pub(crate) fn grows_from(&self, previous: Option<&Self>) -> bool {
        if self.is_empty() {
            return false;
        }
        let Some(previous) = previous.filter(|previous| previous.size() == self.size()) else {
            return true;
        };
        if previous.full || previous == self {
            return false;
        }
        let rects = || [self, previous].into_iter().flat_map(|mask| mask.exclusions.iter().chain(&mask.visible));
        let edges = |pick: fn(&PixelRect) -> [u32; 2], limit: u32| {
            let mut edges: Vec<u32> = rects().flat_map(pick).chain([0]).filter(|&edge| edge < limit).collect();
            edges.sort_unstable();
            edges.dedup();
            edges
        };
        let xs = edges(|rect| [rect.x0, rect.x1], self.width);
        let ys = edges(|rect| [rect.y0, rect.y1], self.height);
        ys.iter().any(|&y| xs.iter().any(|&x| self.grows_at(previous, x, y)))
    }

    fn grows_at(&self, previous: &Self, x: u32, y: u32) -> bool {
        if !self.masks(x, y) || previous.masks(x, y) {
            return false;
        }
        if self.full || (self.spotlight && !self.visible.iter().any(|rect| rect.contains(x, y))) {
            return true;
        }
        let protected_before = |window: &Option<WindowId>| window.is_some() && previous.windows.contains(window);
        self.exclusions.iter().zip(&self.windows).any(|(rect, window)| rect.contains(x, y) && !protected_before(window))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::{MaskSource, SourceFault};

    const SIZE: (u32, u32) = (640, 360);

    fn rect(x0: u32, y0: u32, x1: u32, y1: u32) -> PixelRect {
        PixelRect { x0, y0, x1, y1 }
    }

    fn excluding(rects: &[PixelRect]) -> EncodedMask {
        windows(&rects.iter().map(|&rect| (rect, None)).collect::<Vec<_>>())
    }

    fn windows(rects: &[(PixelRect, Option<u64>)]) -> EncodedMask {
        let mut mask = EncodedMask::default();
        mask.clear(SIZE);
        for &(rect, window) in rects {
            mask.exclusions.push(rect);
            mask.windows.push(window.map(WindowId));
        }
        mask
    }

    fn spotlight(visible: &[PixelRect]) -> EncodedMask {
        let mut mask = excluding(&[]);
        mask.spotlight = true;
        mask.visible.extend_from_slice(visible);
        mask
    }

    #[test]
    fn a_rectangle_shows_only_where_an_encoded_pixel_it_meets_is_unmasked() {
        let frame = |mask| FrameMask {
            revision: 0,
            protect_epoch: 0,
            snapshot_serial: None,
            lens_revision: None,
            area: DesktopRect::from_origin_size(100.0, 50.0, 1280.0, 720.0),
            mask,
        };
        let strip = WindowRect::new(1378, 50, 2, 720);
        assert!(frame(excluding(&[])).shows_some_of(strip));
        assert!(frame(excluding(&[rect(0, 0, 639, 360)])).shows_some_of(strip));
        assert!(!frame(excluding(&[rect(0, 0, 640, 360)])).shows_some_of(strip), "an exclusion grown to the edge");
        let window = WindowRect::new(300, 250, 100, 100);
        assert!(!frame(spotlight(&[rect(300, 0, 400, 360)])).shows_some_of(window), "a spotlight elsewhere");
        assert!(frame(spotlight(&[rect(140, 0, 400, 360)])).shows_some_of(window));
        assert!(!frame(spotlight(&[])).shows_some_of(window));
        let mut full = EncodedMask::default();
        full.cover_frame(SIZE);
        assert!(!frame(full).shows_some_of(window));
        assert!(!frame(excluding(&[])).shows_some_of(WindowRect::new(2000, 50, 100, 100)), "outside the frame");

        // `masks_rect` reports whether ANY encoded pixel meeting the rectangle is masked.
        let excluded = frame(excluding(&[rect(100, 50, 200, 150)]));
        assert!(excluded.masks_rect(WindowRect::new(300, 150, 40, 40)), "inside exclusion");
        assert!(excluded.masks_rect(WindowRect::new(280, 150, 40, 40)), "partially overlaps exclusion");
        assert!(!excluded.masks_rect(WindowRect::new(100, 50, 100, 50)), "clear of exclusion");
        assert!(!excluded.masks_rect(WindowRect::new(2000, 50, 100, 100)), "outside captured area");
        assert!(!excluded.masks_rect(WindowRect::new(300, 150, 0, 10)), "empty rect");
        let spot = frame(spotlight(&[rect(100, 50, 300, 200)]));
        assert!(!spot.masks_rect(WindowRect::new(300, 150, 100, 100)), "fully inside spotlight");
        assert!(spot.masks_rect(WindowRect::new(250, 150, 100, 100)), "partially outside spotlight");
        assert!(frame(self::full()).masks_rect(WindowRect::new(100, 50, 10, 10)), "full frame curtain");
    }

    fn full() -> EncodedMask {
        let mut mask = EncodedMask::default();
        mask.cover_frame(SIZE);
        mask
    }

    #[test]
    fn growth_is_any_pixel_masked_now_that_the_previous_frame_showed() {
        let a = rect(100, 100, 200, 200);
        let empty = excluding(&[]);
        let growing = [
            (excluding(&[a]), None),
            (excluding(&[a]), Some(&empty)),
            (excluding(&[rect(100, 100, 202, 200)]), Some(&excluding(&[a]))),
            (excluding(&[rect(110, 100, 210, 200)]), Some(&excluding(&[a]))),
            (excluding(&[a, rect(300, 0, 302, 2)]), Some(&excluding(&[a]))),
            (spotlight(&[rect(0, 0, 100, 100)]), Some(&spotlight(&[rect(0, 0, 102, 100)]))),
            (spotlight(&[]), Some(&spotlight(&[a]))),
            (full(), Some(&excluding(&[rect(0, 0, 640, 358)]))),
            (excluding(&[a]), Some(&EncodedMask { width: 320, ..full() })),
        ];
        for (mask, previous) in &growing {
            assert!(mask.grows_from(*previous), "{mask:?} from {previous:?}");
        }
        let union = excluding(&[rect(100, 100, 150, 200), rect(150, 100, 200, 200)]);
        let steady = [
            (empty.clone(), None),
            (excluding(&[a]), Some(excluding(&[a]))),
            (union, Some(excluding(&[a]))),
            (excluding(&[rect(120, 120, 180, 180)]), Some(excluding(&[a]))),
            (excluding(&[a]), Some(full())),
            (spotlight(&[rect(0, 0, 102, 100)]), Some(spotlight(&[rect(0, 0, 100, 100)]))),
            (excluding(&[rect(300, 300, 400, 340)]), Some(spotlight(&[a]))),
            (spotlight(&[a]), Some(spotlight(&[a]))),
            (full(), Some(spotlight(&[]))),
        ];
        for (mask, previous) in &steady {
            assert!(!mask.grows_from(previous.as_ref()), "{mask:?} from {previous:?}");
        }
    }

    #[test]
    fn moving_or_resizing_a_protected_window_is_no_growth() {
        let a = rect(100, 100, 200, 200);
        let moved = rect(150, 120, 250, 220);
        let before = windows(&[(a, Some(7))]);
        let steady = [
            windows(&[(moved, Some(7))]),
            windows(&[(rect(100, 100, 300, 260), Some(7))]),
            windows(&[(moved, Some(7)), (a, None)]),
        ];
        for mask in &steady {
            assert!(!mask.grows_from(Some(&before)), "{mask:?}");
        }
        let growing = [
            windows(&[(moved, Some(8))]),
            windows(&[(moved, None)]),
            windows(&[(moved, Some(7)), (rect(240, 200, 260, 230), None)]),
            windows(&[(a, Some(7)), (rect(300, 300, 340, 340), Some(8))]),
        ];
        for mask in &growing {
            assert!(mask.grows_from(Some(&before)), "{mask:?}");
        }
        let mut spot = windows(&[(moved, Some(7))]);
        spot.spotlight = true;
        spot.visible.push(rect(0, 0, 640, 300));
        let mut wider = windows(&[(a, Some(7))]);
        wider.spotlight = true;
        wider.visible.push(rect(0, 0, 640, 360));
        assert!(!windows(&[(moved, Some(7))]).grows_from(Some(&wider)));
        assert!(spot.grows_from(Some(&wider)), "the spotlight shrank");
        assert!(windows(&[(moved, Some(7))]).grows_from(Some(&excluding(&[a]))), "a region is no window");
    }

    #[test]
    fn masks_follows_full_frames_exclusions_and_spotlights() {
        let spot = spotlight(&[rect(10, 10, 20, 20)]);
        assert!(spot.masks(0, 0) && !spot.masks(10, 10) && !spot.masks(19, 19) && spot.masks(20, 19));
        assert!(!spot.masks(SIZE.0, 0), "outside the frame");
        let excluded = excluding(&[rect(10, 10, 20, 20)]);
        assert!(!excluded.masks(9, 10) && excluded.masks(10, 10) && !excluded.masks(20, 10));
        assert!(full().masks(639, 359) && !full().masks(640, 0));
        assert!(excluding(&[]).is_empty() && !spotlight(&[]).is_empty() && full().is_full());
        assert_eq!(spot.visible(), Some(&[rect(10, 10, 20, 20)][..]));
        assert_eq!(excluded.visible(), None);
    }

    #[test]
    fn frame_mask_footprint_maps_desktop_points_through_the_captured_area() {
        let mask = FrameMask {
            revision: 3,
            protect_epoch: 2,
            snapshot_serial: None,
            lens_revision: None,
            area: DesktopRect::from_origin_size(-1280.0, 0.0, 1280.0, 720.0),
            mask: excluding(&[rect(64, 36, 128, 72)]),
        };
        assert!(mask.masks_point(-1280.0 + 128.0, 72.0));
        assert!(mask.masks_point(-1280.0 + 255.9, 143.9));
        assert!(!mask.masks_point(-1280.0 + 256.0, 72.0));
        assert!(!mask.masks_point(-1280.0 + 127.9, 72.0));
        assert!(!mask.masks_point(5.0, 72.0) && !mask.masks_point(f64::NAN, 72.0));
    }

    #[test]
    fn a_desktop_path_is_masked_where_it_touches_a_masked_encoded_pixel() {
        let frame = |mask| FrameMask {
            revision: 0,
            protect_epoch: 0,
            snapshot_serial: None,
            lens_revision: None,
            area: DesktopRect::from_origin_size(-1280.0, 0.0, 1280.0, 720.0),
            mask,
        };
        let point = |x: f64, y: f64| Segment::new((x, y), (x, y));
        let path = |from, to| Segment::new(from, to);
        let excluded = frame(excluding(&[rect(64, 36, 128, 72)]));
        assert!(excluded.masks_path(point(-1280.0 + 128.5, 72.5)));
        assert!(!excluded.masks_path(point(-1280.0 + 300.5, 72.5)));
        assert!(excluded.masks_path(path((-1280.0 + 10.5, 100.5), (-1280.0 + 300.5, 100.5))));
        assert!(!excluded.masks_path(path((-1280.0 + 10.5, 10.5), (-1280.0 + 300.5, 10.5))));
        assert!(!excluded.masks_path(path((10.5, 100.5), (300.5, 100.5))), "outside the captured area");
        let spot = frame(spotlight(&[rect(0, 0, 320, 180)]));
        assert!(!spot.masks_path(path((-1280.0 + 0.5, 0.5), (-1280.0 + 639.5, 359.5))));
        assert!(spot.masks_path(path((-1280.0 + 0.5, 0.5), (-1280.0 + 700.5, 0.5))));
        assert!(spot.masks_path(path((-1280.0 + 0.5, 0.5), (300.5, 0.5))));
        let top = frame(spotlight(&[rect(0, 0, 640, 180)]));
        assert!(!top.masks_path(path((-1280.0 + 0.5, 0.5), (300.5, 0.5))), "leaves the frame from a visible pixel");
        assert!(frame(full()).masks_path(point(-0.5, 719.5)) && !frame(full()).masks_path(point(0.5, 0.5)));
        assert!(!frame(excluding(&[])).masks_path(point(-1000.5, 10.5)));
    }

    #[test]
    fn frame_mask_footprint_starts_on_the_leading_edge_of_each_pixel() {
        for width in [1920, 1280] {
            for x in 0..width {
                let mut mask = EncodedMask::default();
                mask.clear((width, 4));
                mask.exclusions.push(rect(x, 0, x + 1, 4));
                mask.windows.push(None);
                let frame = FrameMask {
                    revision: 0,
                    protect_epoch: 0,
                    snapshot_serial: None,
                    lens_revision: None,
                    area: DesktopRect::from_origin_size(0.0, 0.0, 1920.0, 4.0),
                    mask,
                };
                let edge = f64::from(x) * 1920.0 / f64::from(width);
                assert!(frame.masks_point(edge, 0.0), "pixel {x} of {width}");
            }
        }
    }

    #[test]
    fn epoch_raises_monotonically_and_compare_exchange_detects_a_racing_writer() {
        let health = PrivacyHealth::default();
        assert_eq!(health.protect_epoch(), 0);
        health.raise_protect_epoch();
        assert_eq!(health.protect_epoch(), 1);
        assert_eq!(health.raise_protect_epoch_from(0).unwrap(), None);
        assert_eq!(health.raise_protect_epoch_from(1).unwrap(), Some(2));
        assert_eq!(health.protect_epoch(), 2);
        health.protect_epoch.store(u64::MAX, Ordering::Release);
        health.raise_protect_epoch();
        assert_eq!(health.protect_epoch(), u64::MAX);
        assert!(health.raise_protect_epoch_from(u64::MAX).is_err());

        health.record_keyframe_written(5);
        health.record_keyframe_written(3);
        assert_eq!(health.keyframe_epoch(), 5);

        let reason = Unavailable { source: MaskSource::LockState, fault: SourceFault::Stale };
        health.set_fail_closed(Some(reason));
        assert_eq!(health.fail_closed(), Some(reason));
        health.set_fail_closed(None);
        assert_eq!(health.fail_closed(), None);
    }
}
