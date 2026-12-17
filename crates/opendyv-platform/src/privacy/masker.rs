use unicode_segmentation::UnicodeSegmentation;

use super::MaskStyle;
use crate::PlatformError;
use crate::capture::CaptureGeometry;
use crate::display::DisplayInfo;

pub const MASK_FILL: [u8; 4] = [0, 0, 0, 255];
pub const LABEL_INK: [u8; 4] = [0xE6, 0xE6, 0xE6, 255];
pub const CURTAIN_CAPTION: &str = "[PRIVACY CURTAIN ACTIVE]";

const GLYPH_WIDTH: usize = 5;
const GLYPH_HEIGHT: usize = 7;
const GLYPH_ADVANCE: usize = GLYPH_WIDTH + 1;
const TEXT_PADDING: usize = 2;
const LABEL_MAX_SCALE: usize = 2;
const CAPTION_MAX_SCALE: usize = 3;
const MAX_LABEL_CHARS: usize = 64;
const REDACTED_OPEN: &[u8] = b"[REDACTED: ";
const REDACTED_CLOSE: &[u8] = b"]";
const REDACTED_BARE: &[u8] = b"[REDACTED]";
const ELLIPSIS: &[u8] = b"...";
const TEXT_CAPACITY: usize = REDACTED_OPEN.len() + MAX_LABEL_CHARS + REDACTED_CLOSE.len();

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DesktopRect {
    pub x0: f64,
    pub y0: f64,
    pub x1: f64,
    pub y1: f64,
}

impl DesktopRect {
    pub const fn from_edges(x0: f64, y0: f64, x1: f64, y1: f64) -> Self {
        Self { x0, y0, x1, y1 }
    }

    pub fn from_origin_size(x: f64, y: f64, width: f64, height: f64) -> Self {
        Self::from_edges(x, y, x + width, y + height)
    }

    fn checked(self) -> Result<Self, PlatformError> {
        if [self.x0, self.y0, self.x1, self.y1].iter().all(|edge| edge.is_finite()) {
            Ok(self)
        } else {
            Err(PlatformError::Capture("privacy mask rectangle has a non-finite edge".into()))
        }
    }
}

impl From<&DisplayInfo> for DesktopRect {
    fn from(display: &DisplayInfo) -> Self {
        Self::from_origin_size(
            f64::from(display.x),
            f64::from(display.y),
            f64::from(display.width),
            f64::from(display.height),
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PixelRect {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

impl PixelRect {
    pub fn width(&self) -> u32 {
        self.x1.saturating_sub(self.x0)
    }

    pub fn height(&self) -> u32 {
        self.y1.saturating_sub(self.y0)
    }

    pub fn contains(&self, x: u32, y: u32) -> bool {
        (self.x0..self.x1).contains(&x) && (self.y0..self.y1).contains(&y)
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ExclusionRect<'a> {
    pub rect: DesktopRect,
    pub label: &'a str,
}

/// One frame's masks. `curtain` paints the whole frame, with its caption under `OpaqueLabeled`, and
/// ignores the rectangles.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaskPlan<'a> {
    pub style: MaskStyle,
    pub curtain: Option<&'a str>,
    pub exclusions: &'a [ExclusionRect<'a>],
    pub spotlights: &'a [DesktopRect],
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Axis {
    origin: f64,
    extent: f64,
    source: u32,
    encoded: u32,
}

impl Axis {
    fn source_span(&self, start: f64, end: f64) -> Option<(f64, f64)> {
        let (start, end) = (start.max(self.origin), end.min(self.origin + self.extent));
        let scale = |edge: f64| (edge - self.origin) * f64::from(self.source) / self.extent;
        (end > start).then(|| (scale(start), scale(end)))
    }

    fn ratio(&self) -> (f64, f64) {
        let k = f64::from(self.source) / f64::from(self.encoded);
        (k, k.max(1.0))
    }

    fn clamp(&self, edge: f64) -> u32 {
        edge.clamp(0.0, f64::from(self.encoded)) as u32
    }

    fn outward(&self, start: f64, end: f64) -> Option<(u32, u32)> {
        let (start, end) = self.source_span(start, end)?;
        let (start, end) = (start.floor().max(0.0), end.ceil().min(f64::from(self.source)));
        if end <= start {
            return None;
        }
        let (k, r) = self.ratio();
        let lo = self.clamp(((start - r) / k - 0.5).floor() - 1.0) & !1;
        let hi = even_up(self.clamp(((end + r) / k - 0.5).ceil() + 1.0)).min(self.encoded);
        (lo < hi).then_some((lo, hi))
    }

    fn inward(&self, start: f64, end: f64) -> Option<(u32, u32)> {
        let (start, end) = self.source_span(start, end)?;
        let source = f64::from(self.source);
        let (start, end) = (start.ceil().max(0.0), end.floor().min(source));
        if end <= start {
            return None;
        }
        let (k, r) = self.ratio();
        let lo = if start <= 0.0 { 0 } else { even_up(self.clamp(((start + r) / k - 0.5).ceil() + 1.0)) };
        let hi = if end >= source { self.encoded } else { self.clamp(((end - r) / k - 0.5).floor()) } & !1;
        (lo < hi).then_some((lo, hi))
    }
}

fn even_up(edge: u32) -> u32 {
    edge.saturating_add(1) & !1
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MaskGeometry {
    x: Axis,
    y: Axis,
}

impl MaskGeometry {
    pub fn new(area: DesktopRect, capture: CaptureGeometry) -> Result<Self, PlatformError> {
        let area = area.checked()?;
        let (width, height) = (area.x1 - area.x0, area.y1 - area.y0);
        let sizes = [capture.source_width, capture.source_height, capture.encoded_width, capture.encoded_height];
        let odd = !(capture.encoded_width.is_multiple_of(2) && capture.encoded_height.is_multiple_of(2));
        if !(width.is_finite() && height.is_finite() && width > 0.0 && height > 0.0) || sizes.contains(&0) || odd {
            return Err(PlatformError::Capture(format!(
                "privacy mask geometry needs a non-empty captured area, non-zero frame sizes and an even encoded \
                 size, got {area:?} and {capture:?}"
            )));
        }
        Ok(Self {
            x: Axis { origin: area.x0, extent: width, source: capture.source_width, encoded: capture.encoded_width },
            y: Axis { origin: area.y0, extent: height, source: capture.source_height, encoded: capture.encoded_height },
        })
    }

    pub fn encoded_size(&self) -> (u32, u32) {
        (self.x.encoded, self.y.encoded)
    }

    pub fn exclusion(&self, rect: DesktopRect) -> Result<Option<PixelRect>, PlatformError> {
        let rect = rect.checked()?;
        Ok(pixel_rect(self.x.outward(rect.x0, rect.x1), self.y.outward(rect.y0, rect.y1)))
    }

    pub fn spotlight(&self, rect: DesktopRect) -> Result<Option<PixelRect>, PlatformError> {
        let rect = rect.checked()?;
        Ok(pixel_rect(self.x.inward(rect.x0, rect.x1), self.y.inward(rect.y0, rect.y1)))
    }
}

fn pixel_rect(x: Option<(u32, u32)>, y: Option<(u32, u32)>) -> Option<PixelRect> {
    x.zip(y).map(|((x0, x1), (y0, y1))| PixelRect { x0, y0, x1, y1 })
}

#[derive(Debug, Default)]
pub struct Masker {
    exclusions: Vec<(PixelRect, usize)>,
    visible: Vec<PixelRect>,
}

impl Masker {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn paint(
        &mut self,
        rgba: &mut [u8],
        geometry: &MaskGeometry,
        plan: &MaskPlan<'_>,
    ) -> Result<(), PlatformError> {
        let mut canvas = Canvas::new(rgba, geometry.encoded_size())?;
        self.exclusions.clear();
        self.visible.clear();
        if let Some(caption) = plan.curtain {
            let frame = canvas.bounds();
            canvas.fill(frame);
            if plan.style == MaskStyle::OpaqueLabeled {
                canvas.draw_fitted(frame, caption.as_bytes(), CAPTION_MAX_SCALE);
            }
            return Ok(());
        }
        for (index, exclusion) in plan.exclusions.iter().enumerate() {
            if let Some(rect) = geometry.exclusion(exclusion.rect)? {
                self.exclusions.push((rect, index));
            }
        }
        for spotlight in plan.spotlights {
            if let Some(rect) = geometry.spotlight(*spotlight)? {
                self.visible.push(rect);
            }
        }
        if !plan.spotlights.is_empty() {
            self.visible.sort_unstable_by_key(|rect| rect.x0);
            canvas.fill_outside(&self.visible);
        }
        for &(rect, _) in &self.exclusions {
            canvas.fill(rect);
        }
        if plan.style == MaskStyle::OpaqueLabeled {
            for &(rect, index) in &self.exclusions {
                canvas.draw_label(rect, plan.exclusions[index].label);
            }
        }
        Ok(())
    }
}

struct Canvas<'a> {
    rgba: &'a mut [u8],
    width: usize,
    height: usize,
}

struct Layout {
    scale: usize,
    x: usize,
    y: usize,
}

impl<'a> Canvas<'a> {
    fn new(rgba: &'a mut [u8], (width, height): (u32, u32)) -> Result<Self, PlatformError> {
        let size = usize::try_from(width).ok().zip(usize::try_from(height).ok());
        match size {
            Some((w, h)) if w.checked_mul(h).and_then(|n| n.checked_mul(4)) == Some(rgba.len()) => {
                Ok(Self { rgba, width: w, height: h })
            }
            _ => Err(PlatformError::Capture(format!(
                "privacy mask buffer of {} bytes does not hold a {width}x{height} RGBA frame",
                rgba.len()
            ))),
        }
    }

    fn bounds(&self) -> PixelRect {
        let edge = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        PixelRect { x0: 0, y0: 0, x1: edge(self.width), y1: edge(self.height) }
    }

    fn span(&mut self, y: usize, x0: usize, x1: usize, color: [u8; 4]) {
        let x1 = x1.min(self.width);
        if y >= self.height || x0 >= x1 {
            return;
        }
        let row = y * self.width * 4;
        self.rgba[row + x0 * 4..row + x1 * 4].as_chunks_mut::<4>().0.iter_mut().for_each(|pixel| *pixel = color);
    }

    fn fill(&mut self, rect: PixelRect) {
        for y in rect.y0 as usize..(rect.y1 as usize).min(self.height) {
            self.span(y, rect.x0 as usize, rect.x1 as usize, MASK_FILL);
        }
    }

    fn fill_outside(&mut self, visible: &[PixelRect]) {
        for y in 0..self.height {
            let mut cursor = 0;
            for rect in visible.iter().filter(|rect| (rect.y0 as usize..rect.y1 as usize).contains(&y)) {
                self.span(y, cursor, rect.x0 as usize, MASK_FILL);
                cursor = cursor.max(rect.x1 as usize);
            }
            self.span(y, cursor, self.width, MASK_FILL);
        }
    }

    fn draw_label(&mut self, rect: PixelRect, label: &str) {
        let mut name = [0; MAX_LABEL_CHARS];
        let name = sanitize(label, &mut name);
        if name.is_empty() {
            self.draw_fitted(rect, REDACTED_BARE, LABEL_MAX_SCALE);
            return;
        }
        let mut text = Text::default();
        text.extend(&[REDACTED_OPEN, name, REDACTED_CLOSE]);
        if self.draw_fitted(rect, text.as_bytes(), LABEL_MAX_SCALE) {
            return;
        }
        let kept = max_chars(rect, 1).saturating_sub(REDACTED_OPEN.len() + ELLIPSIS.len() + REDACTED_CLOSE.len());
        let kept = name[..kept.min(name.len())].trim_ascii_end();
        if !kept.is_empty() {
            text.clear();
            text.extend(&[REDACTED_OPEN, kept, ELLIPSIS, REDACTED_CLOSE]);
            if self.draw_fitted(rect, text.as_bytes(), 1) {
                return;
            }
        }
        self.draw_fitted(rect, REDACTED_BARE, 1);
    }

    fn draw_fitted(&mut self, rect: PixelRect, text: &[u8], max_scale: usize) -> bool {
        let Some(Layout { scale, x, y }) = fit(rect, text.len(), max_scale) else {
            return false;
        };
        let (left, right) = (rect.x0 as usize, rect.x1 as usize);
        let (top, bottom) = (rect.y0 as usize, rect.y1 as usize);
        for (index, &byte) in text.iter().enumerate() {
            let x = x + index * GLYPH_ADVANCE * scale;
            for (row, bits) in glyph(byte).iter().enumerate() {
                let y = y + row * scale;
                for column in (0..GLYPH_WIDTH).filter(|column| bits & (0x10 >> column) != 0) {
                    let x = x + column * scale;
                    for y in (y..y + scale).filter(|y| (top..bottom).contains(y)) {
                        self.span(y, x.max(left), (x + scale).min(right), LABEL_INK);
                    }
                }
            }
        }
        true
    }
}

fn text_room(rect: PixelRect, scale: usize) -> Option<usize> {
    let padding = TEXT_PADDING * scale * 2;
    let width = (rect.width() as usize).checked_sub(padding)?;
    let height = (rect.height() as usize).checked_sub(padding)?;
    (height >= GLYPH_HEIGHT * scale).then_some(width)
}

fn max_chars(rect: PixelRect, scale: usize) -> usize {
    text_room(rect, scale).map_or(0, |width| (width + scale) / (GLYPH_ADVANCE * scale))
}

fn fit(rect: PixelRect, len: usize, max_scale: usize) -> Option<Layout> {
    (1..=max_scale).rev().find_map(|scale| {
        let room_width = text_room(rect, scale)?;
        let width = len.checked_mul(GLYPH_ADVANCE * scale)?.checked_sub(scale)?;
        let height = GLYPH_HEIGHT * scale;
        (width <= room_width).then(|| Layout {
            scale,
            x: rect.x0 as usize + (rect.width() as usize - width) / 2,
            y: rect.y0 as usize + (rect.height() as usize - height) / 2,
        })
    })
}

#[derive(Debug)]
struct Text {
    bytes: [u8; TEXT_CAPACITY],
    len: usize,
}

impl Default for Text {
    fn default() -> Self {
        Self { bytes: [0; TEXT_CAPACITY], len: 0 }
    }
}

impl Text {
    fn extend(&mut self, parts: &[&[u8]]) {
        for part in parts {
            let end = (self.len + part.len()).min(TEXT_CAPACITY);
            self.bytes[self.len..end].copy_from_slice(&part[..end - self.len]);
            self.len = end;
        }
    }

    fn clear(&mut self) {
        self.len = 0;
    }

    fn as_bytes(&self) -> &[u8] {
        &self.bytes[..self.len]
    }
}

fn sanitize<'b>(label: &str, out: &'b mut [u8; MAX_LABEL_CHARS]) -> &'b [u8] {
    let mut len = 0;
    let mut gap = false;
    for grapheme in label.graphemes(true) {
        if grapheme.chars().all(char::is_whitespace) {
            gap = len > 0;
            continue;
        }
        if len + usize::from(gap) >= MAX_LABEL_CHARS {
            break;
        }
        if gap {
            out[len] = b' ';
            len += 1;
            gap = false;
        }
        out[len] = match grapheme.as_bytes() {
            [byte] if byte.is_ascii_graphic() => *byte,
            _ => b'?',
        };
        len += 1;
    }
    &out[..len]
}

fn glyph(byte: u8) -> &'static [u8; GLYPH_HEIGHT] {
    let index = match byte {
        b' '..=b'`' => byte - b' ',
        b'a'..=b'z' => byte - b'a' + (b'A' - b' '),
        b'{'..=b'~' => byte - b'{' + (b'`' - b' ' + 1),
        _ => b'?' - b' ',
    };
    &FONT[usize::from(index)]
}

const FONT: [[u8; GLYPH_HEIGHT]; 69] = [
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00],
    [0x04, 0x04, 0x04, 0x04, 0x04, 0x00, 0x04],
    [0x0A, 0x0A, 0x0A, 0x00, 0x00, 0x00, 0x00],
    [0x0A, 0x0A, 0x1F, 0x0A, 0x1F, 0x0A, 0x0A],
    [0x04, 0x0F, 0x14, 0x0E, 0x05, 0x1E, 0x04],
    [0x18, 0x19, 0x02, 0x04, 0x08, 0x13, 0x03],
    [0x0C, 0x12, 0x14, 0x08, 0x15, 0x12, 0x0D],
    [0x04, 0x04, 0x08, 0x00, 0x00, 0x00, 0x00],
    [0x02, 0x04, 0x08, 0x08, 0x08, 0x04, 0x02],
    [0x08, 0x04, 0x02, 0x02, 0x02, 0x04, 0x08],
    [0x00, 0x04, 0x15, 0x0E, 0x15, 0x04, 0x00],
    [0x00, 0x04, 0x04, 0x1F, 0x04, 0x04, 0x00],
    [0x00, 0x00, 0x00, 0x00, 0x0C, 0x04, 0x08],
    [0x00, 0x00, 0x00, 0x1F, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x0C, 0x0C],
    [0x00, 0x01, 0x02, 0x04, 0x08, 0x10, 0x00],
    [0x0E, 0x11, 0x13, 0x15, 0x19, 0x11, 0x0E],
    [0x04, 0x0C, 0x04, 0x04, 0x04, 0x04, 0x0E],
    [0x0E, 0x11, 0x01, 0x02, 0x04, 0x08, 0x1F],
    [0x1F, 0x02, 0x04, 0x02, 0x01, 0x11, 0x0E],
    [0x02, 0x06, 0x0A, 0x12, 0x1F, 0x02, 0x02],
    [0x1F, 0x10, 0x1E, 0x01, 0x01, 0x11, 0x0E],
    [0x06, 0x08, 0x10, 0x1E, 0x11, 0x11, 0x0E],
    [0x1F, 0x01, 0x02, 0x04, 0x08, 0x08, 0x08],
    [0x0E, 0x11, 0x11, 0x0E, 0x11, 0x11, 0x0E],
    [0x0E, 0x11, 0x11, 0x0F, 0x01, 0x02, 0x0C],
    [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x0C, 0x00],
    [0x00, 0x0C, 0x0C, 0x00, 0x0C, 0x04, 0x08],
    [0x02, 0x04, 0x08, 0x10, 0x08, 0x04, 0x02],
    [0x00, 0x00, 0x1F, 0x00, 0x1F, 0x00, 0x00],
    [0x08, 0x04, 0x02, 0x01, 0x02, 0x04, 0x08],
    [0x0E, 0x11, 0x01, 0x02, 0x04, 0x00, 0x04],
    [0x0E, 0x11, 0x01, 0x0D, 0x15, 0x15, 0x0E],
    [0x0E, 0x11, 0x11, 0x11, 0x1F, 0x11, 0x11],
    [0x1E, 0x11, 0x11, 0x1E, 0x11, 0x11, 0x1E],
    [0x0E, 0x11, 0x10, 0x10, 0x10, 0x11, 0x0E],
    [0x1C, 0x12, 0x11, 0x11, 0x11, 0x12, 0x1C],
    [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x1F],
    [0x1F, 0x10, 0x10, 0x1E, 0x10, 0x10, 0x10],
    [0x0E, 0x11, 0x10, 0x17, 0x11, 0x11, 0x0F],
    [0x11, 0x11, 0x11, 0x1F, 0x11, 0x11, 0x11],
    [0x0E, 0x04, 0x04, 0x04, 0x04, 0x04, 0x0E],
    [0x07, 0x02, 0x02, 0x02, 0x02, 0x12, 0x0C],
    [0x11, 0x12, 0x14, 0x18, 0x14, 0x12, 0x11],
    [0x10, 0x10, 0x10, 0x10, 0x10, 0x10, 0x1F],
    [0x11, 0x1B, 0x15, 0x15, 0x11, 0x11, 0x11],
    [0x11, 0x11, 0x19, 0x15, 0x13, 0x11, 0x11],
    [0x0E, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
    [0x1E, 0x11, 0x11, 0x1E, 0x10, 0x10, 0x10],
    [0x0E, 0x11, 0x11, 0x11, 0x15, 0x12, 0x0D],
    [0x1E, 0x11, 0x11, 0x1E, 0x14, 0x12, 0x11],
    [0x0F, 0x10, 0x10, 0x0E, 0x01, 0x01, 0x1E],
    [0x1F, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
    [0x11, 0x11, 0x11, 0x11, 0x11, 0x11, 0x0E],
    [0x11, 0x11, 0x11, 0x11, 0x11, 0x0A, 0x04],
    [0x11, 0x11, 0x11, 0x15, 0x15, 0x15, 0x0A],
    [0x11, 0x11, 0x0A, 0x04, 0x0A, 0x11, 0x11],
    [0x11, 0x11, 0x11, 0x0A, 0x04, 0x04, 0x04],
    [0x1F, 0x01, 0x02, 0x04, 0x08, 0x10, 0x1F],
    [0x0E, 0x08, 0x08, 0x08, 0x08, 0x08, 0x0E],
    [0x00, 0x10, 0x08, 0x04, 0x02, 0x01, 0x00],
    [0x0E, 0x02, 0x02, 0x02, 0x02, 0x02, 0x0E],
    [0x04, 0x0A, 0x11, 0x00, 0x00, 0x00, 0x00],
    [0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x1F],
    [0x08, 0x04, 0x02, 0x00, 0x00, 0x00, 0x00],
    [0x02, 0x04, 0x04, 0x08, 0x04, 0x04, 0x02],
    [0x04, 0x04, 0x04, 0x04, 0x04, 0x04, 0x04],
    [0x08, 0x04, 0x04, 0x02, 0x04, 0x04, 0x08],
    [0x00, 0x00, 0x08, 0x15, 0x02, 0x00, 0x00],
];

#[cfg(test)]
mod tests {
    use std::alloc::{GlobalAlloc, Layout as AllocLayout, System};
    use std::cell::Cell;

    use super::*;
    use crate::capture::resample_rgba_triangle;

    struct CountingAllocator;

    thread_local! {
        static ALLOCATIONS: Cell<usize> = const { Cell::new(0) };
    }

    fn count_allocation() {
        let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
    }

    unsafe impl GlobalAlloc for CountingAllocator {
        unsafe fn alloc(&self, layout: AllocLayout) -> *mut u8 {
            count_allocation();
            unsafe { System.alloc(layout) }
        }

        unsafe fn alloc_zeroed(&self, layout: AllocLayout) -> *mut u8 {
            count_allocation();
            unsafe { System.alloc_zeroed(layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: AllocLayout, new_size: usize) -> *mut u8 {
            count_allocation();
            unsafe { System.realloc(ptr, layout, new_size) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: AllocLayout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: CountingAllocator = CountingAllocator;

    const BACKGROUND: [u8; 4] = [10, 200, 30, 255];
    const SCALES: [(u32, u32); 7] =
        [(1920, 1280), (2560, 960), (1280, 640), (1280, 1280), (1366, 1280), (1080, 720), (10, 16)];
    const FRAME_SCALES: [((u32, u32), (u32, u32)); 4] = [
        ((1920, 1080), (1280, 720)),
        ((2560, 1440), (960, 540)),
        ((1280, 720), (640, 360)),
        ((1280, 720), (1280, 720)),
    ];

    fn capture(
        (source_width, source_height): (u32, u32),
        (encoded_width, encoded_height): (u32, u32),
    ) -> CaptureGeometry {
        CaptureGeometry { source_width, source_height, encoded_width, encoded_height }
    }

    fn geometry(source: (u32, u32), encoded: (u32, u32)) -> MaskGeometry {
        let area = DesktopRect::from_origin_size(0.0, 0.0, f64::from(source.0), f64::from(source.1));
        MaskGeometry::new(area, capture(source, encoded)).unwrap()
    }

    fn rect(x0: f64, y0: f64, x1: f64, y1: f64) -> DesktopRect {
        DesktopRect::from_edges(x0, y0, x1, y1)
    }

    fn pixels(x0: u32, y0: u32, x1: u32, y1: u32) -> PixelRect {
        PixelRect { x0, y0, x1, y1 }
    }

    fn excluded(rect: DesktopRect, label: &str) -> ExclusionRect<'_> {
        ExclusionRect { rect, label }
    }

    fn plan<'a>(style: MaskStyle, exclusions: &'a [ExclusionRect<'a>], spotlights: &'a [DesktopRect]) -> MaskPlan<'a> {
        MaskPlan { style, curtain: None, exclusions, spotlights }
    }

    fn frame((width, height): (u32, u32), color: [u8; 4]) -> Vec<u8> {
        color.repeat(width as usize * height as usize)
    }

    fn paint(geometry: &MaskGeometry, plan: &MaskPlan<'_>) -> Vec<u8> {
        let mut rgba = frame(geometry.encoded_size(), BACKGROUND);
        Masker::new().paint(&mut rgba, geometry, plan).unwrap();
        rgba
    }

    fn pixel(rgba: &[u8], width: u32, x: u32, y: u32) -> [u8; 4] {
        let index = (y as usize * width as usize + x as usize) * 4;
        rgba[index..index + 4].try_into().unwrap()
    }

    fn count(rgba: &[u8], color: [u8; 4]) -> usize {
        rgba.as_chunks::<4>().0.iter().filter(|&&pixel| pixel == color).count()
    }

    fn assert_frame(rgba: &[u8], (width, height): (u32, u32), inside: impl Fn(u32, u32) -> bool, allowed: &[[u8; 4]]) {
        for y in 0..height {
            for x in 0..width {
                let found = pixel(rgba, width, x, y);
                if inside(x, y) {
                    assert!(allowed.contains(&found), "pixel ({x}, {y}) inside the mask is {found:?}");
                } else {
                    assert_eq!(found, BACKGROUND, "pixel ({x}, {y}) outside the mask");
                }
            }
        }
    }

    fn reference(size: (u32, u32), rect: PixelRect, text: &[u8], max_scale: usize) -> Vec<u8> {
        let mut rgba = frame(size, BACKGROUND);
        let mut canvas = Canvas::new(&mut rgba, size).unwrap();
        canvas.fill(rect);
        assert!(canvas.draw_fitted(rect, text, max_scale), "{} does not fit {rect:?}", String::from_utf8_lossy(text));
        rgba
    }

    fn axis(source: u32, encoded: u32) -> Axis {
        Axis { origin: 0.0, extent: f64::from(source), source, encoded }
    }

    fn window(output: u32, source: u32, encoded: u32) -> (u32, u32) {
        let k = f64::from(source) / f64::from(encoded);
        let (center, radius) = ((f64::from(output) + 0.5) * k, k.max(1.0));
        ((center - radius).floor().max(0.0) as u32, (center + radius).ceil().min(f64::from(source)) as u32)
    }

    fn intervals(source: u32) -> impl Iterator<Item = (u32, u32)> {
        let step = (source / 150).max(1) as usize;
        (0..source).step_by(step).flat_map(move |start| [1, 2, 3, 5, 64].map(|len| (start, (start + len).min(source))))
    }

    fn even_edges(lo: u32, hi: u32) -> bool {
        lo.is_multiple_of(2) && hi.is_multiple_of(2)
    }

    #[test]
    fn exclusion_maps_odd_edges_with_the_resampler_margin_at_each_scale() {
        let desktop = rect(101.0, 77.0, 333.0, 201.0);
        let expected =
            [pixels(64, 48, 224, 136), pixels(34, 26, 128, 78), pixels(48, 36, 168, 102), pixels(98, 74, 336, 204)];
        for ((source, encoded), expected) in FRAME_SCALES.into_iter().zip(expected) {
            assert_eq!(
                geometry(source, encoded).exclusion(desktop).unwrap(),
                Some(expected),
                "{source:?} -> {encoded:?}"
            );
        }
    }

    #[test]
    fn exclusion_subtracts_the_area_origin_and_scales_by_the_frame() {
        let second = DesktopRect::from_origin_size(1920.0, -200.0, 1920.0, 1080.0);
        let second = MaskGeometry::new(second, capture((1920, 1080), (1280, 720))).unwrap();
        assert_eq!(second.exclusion(rect(2021.0, -123.0, 2253.0, 1.0)).unwrap(), Some(pixels(64, 48, 224, 136)));

        let hidpi = DesktopRect::from_origin_size(0.0, 0.0, 1536.0, 864.0);
        let hidpi = MaskGeometry::new(hidpi, capture((1920, 1080), (1280, 720))).unwrap();
        assert_eq!(hidpi.exclusion(rect(80.5, 61.7, 266.3, 160.9)).unwrap(), Some(pixels(64, 48, 224, 138)));

        let display = DisplayInfo {
            id: 1,
            name: "DP-1".into(),
            x: -1280,
            y: 0,
            width: 1280,
            height: 720,
            scale_factor: 1.0,
            is_primary: false,
        };
        let left = MaskGeometry::new(DesktopRect::from(&display), capture((1280, 720), (640, 360))).unwrap();
        assert_eq!(left.exclusion(rect(-1179.0, 77.0, -947.0, 201.0)).unwrap(), Some(pixels(48, 36, 168, 102)));
    }

    #[test]
    fn spotlight_maps_odd_edges_inward_at_each_scale() {
        let desktop = rect(101.0, 77.0, 333.0, 201.0);
        assert_eq!(geometry((1920, 1080), (1280, 720)).spotlight(desktop).unwrap(), Some(pixels(70, 54, 220, 132)));
        assert_eq!(geometry((1280, 720), (1280, 720)).spotlight(desktop).unwrap(), Some(pixels(104, 80, 330, 198)));
        for (source, encoded) in FRAME_SCALES {
            let visible = geometry(source, encoded).spotlight(desktop).unwrap().unwrap();
            let masked = geometry(source, encoded).exclusion(desktop).unwrap().unwrap();
            assert!(masked.x0 < visible.x0 && visible.x1 < masked.x1, "{source:?} -> {encoded:?}");
            assert!(masked.y0 < visible.y0 && visible.y1 < masked.y1, "{source:?} -> {encoded:?}");
        }
    }

    #[test]
    fn spotlight_reaching_the_area_edge_keeps_the_frame_edge_visible() {
        let geometry = geometry((1920, 1080), (1280, 720));
        assert_eq!(geometry.spotlight(rect(0.0, 0.0, 1920.0, 1080.0)).unwrap(), Some(pixels(0, 0, 1280, 720)));
        assert_eq!(geometry.spotlight(rect(-50.0, -50.0, 960.0, 5000.0)).unwrap(), Some(pixels(0, 0, 638, 720)));
    }

    #[test]
    fn exclusion_covers_every_encoded_pixel_whose_resampler_window_touches_it() {
        for (source, encoded) in SCALES {
            let axis = axis(source, encoded);
            let k = f64::from(source) / f64::from(encoded);
            for (start, end) in intervals(source) {
                let (lo, hi) = axis.outward(f64::from(start), f64::from(end)).unwrap();
                assert!(even_edges(lo, hi), "{source} -> {encoded}: [{start}, {end}) gave [{lo}, {hi})");
                for output in 0..encoded {
                    let (first, last) = window(output, source, encoded);
                    if first < end && last > start {
                        assert!((lo..hi).contains(&output), "{source} -> {encoded}: [{start}, {end}) misses {output}");
                    }
                }
                if k >= 1.0 {
                    assert!(f64::from(lo) >= (f64::from(start) / k).floor() - 4.0, "{source} -> {encoded}: {lo}");
                    assert!(f64::from(hi) <= (f64::from(end) / k).ceil() + 3.0, "{source} -> {encoded}: {hi}");
                }
            }
        }
    }

    #[test]
    fn spotlight_keeps_only_encoded_pixels_whose_resampler_window_lies_inside() {
        for (source, encoded) in SCALES {
            let axis = axis(source, encoded);
            let mut visible = 0;
            for (start, end) in intervals(source) {
                let Some((lo, hi)) = axis.inward(f64::from(start), f64::from(end)) else { continue };
                assert!(even_edges(lo, hi), "{source} -> {encoded}: [{start}, {end}) gave [{lo}, {hi})");
                for output in lo..hi {
                    let (first, last) = window(output, source, encoded);
                    assert!(start <= first && last <= end, "{source} -> {encoded}: [{start}, {end}) shows {output}");
                }
                visible += 1;
            }
            assert!(visible > 0, "{source} -> {encoded} never shows a spotlight");
            assert_eq!(axis.inward(0.0, f64::from(source)), Some((0, encoded)));
        }
    }

    #[test]
    fn masking_a_resampled_frame_removes_every_trace_of_the_decoy() {
        let decoys = [
            rect(101.0, 77.0, 333.0, 201.0),
            rect(0.0, 0.0, 1.0, 1.0),
            rect(517.0, 389.0, 518.0, 390.0),
            rect(250.0, 150.0, 400.0, 300.0),
            rect(1101.0, 601.0, 1280.0, 720.0),
        ];
        let exclusions = decoys.map(|rect| excluded(rect, ""));
        for (source, encoded) in FRAME_SCALES {
            let mut rgba = frame(source, [0; 4]);
            for decoy in &decoys {
                for y in decoy.y0 as usize..decoy.y1 as usize {
                    let row = y * source.0 as usize * 4;
                    rgba[row + decoy.x0 as usize * 4..row + decoy.x1 as usize * 4].fill(255);
                }
            }
            let (width, height) = (source.0 as usize, source.1 as usize);
            let mut scaled =
                resample_rgba_triangle(&rgba, width, height, encoded.0 as usize, encoded.1 as usize).unwrap();
            assert!(scaled.iter().any(|&byte| byte != 0), "{source:?} -> {encoded:?} lost the decoy before masking");
            let geometry = geometry(source, encoded);
            Masker::new().paint(&mut scaled, &geometry, &plan(MaskStyle::SolidBlack, &exclusions, &[])).unwrap();
            let leaked = scaled.as_chunks::<4>().0.iter().position(|&pixel| pixel != [0; 4] && pixel != MASK_FILL);
            assert_eq!(leaked, None, "{source:?} -> {encoded:?} shows the decoy after masking");
        }
    }

    #[test]
    fn spotlight_on_a_resampled_frame_shows_nothing_from_outside() {
        let spotlights =
            [rect(101.0, 77.0, 333.0, 201.0), rect(300.0, 150.0, 701.0, 499.0), rect(-10.0, -10.0, 64.0, 5000.0)];
        for (source, encoded) in FRAME_SCALES {
            let mut rgba = frame(source, [255; 4]);
            for spotlight in &spotlights {
                let (x0, x1) = (spotlight.x0.max(0.0) as usize, spotlight.x1.min(f64::from(source.0)) as usize);
                for y in spotlight.y0.max(0.0) as usize..spotlight.y1.min(f64::from(source.1)) as usize {
                    let row = y * source.0 as usize * 4;
                    rgba[row + x0 * 4..row + x1 * 4].fill(0);
                }
            }
            let (width, height) = (source.0 as usize, source.1 as usize);
            let mut scaled =
                resample_rgba_triangle(&rgba, width, height, encoded.0 as usize, encoded.1 as usize).unwrap();
            let geometry = geometry(source, encoded);
            Masker::new().paint(&mut scaled, &geometry, &plan(MaskStyle::SolidBlack, &[], &spotlights)).unwrap();
            let leaked = scaled.as_chunks::<4>().0.iter().position(|&pixel| pixel != [0; 4] && pixel != MASK_FILL);
            assert_eq!(leaked, None, "{source:?} -> {encoded:?} shows a pixel from outside the spotlight");
            assert!(count(&scaled, [0; 4]) > 0, "{source:?} -> {encoded:?} hides every spotlight");
            assert_eq!(pixel(&scaled, encoded.0, 0, encoded.1 - 1), [0; 4], "{source:?} -> {encoded:?} edge");
        }
    }

    #[test]
    fn solid_black_fills_every_pixel_of_an_exclusion_and_nothing_else() {
        for (source, encoded) in FRAME_SCALES {
            let geometry = geometry(source, encoded);
            let desktop = rect(101.0, 77.0, 333.0, 201.0);
            let masked = geometry.exclusion(desktop).unwrap().unwrap();
            let rgba = paint(&geometry, &plan(MaskStyle::SolidBlack, &[excluded(desktop, "Vault")], &[]));
            assert_frame(&rgba, encoded, |x, y| masked.contains(x, y), &[MASK_FILL]);
        }
    }

    #[test]
    fn overlapping_exclusions_paint_their_union() {
        let geometry = geometry((1920, 1080), (1280, 720));
        let (a, b) = (rect(101.0, 77.0, 333.0, 201.0), rect(301.0, 151.0, 611.0, 433.0));
        let union = [geometry.exclusion(a).unwrap().unwrap(), geometry.exclusion(b).unwrap().unwrap()];
        let rgba = paint(&geometry, &plan(MaskStyle::SolidBlack, &[excluded(a, "A"), excluded(b, "B")], &[]));
        assert_frame(&rgba, (1280, 720), |x, y| union.iter().any(|rect| rect.contains(x, y)), &[MASK_FILL]);
    }

    #[test]
    fn spotlight_paints_the_complement_of_the_union_of_its_boxes() {
        let geometry = geometry((1920, 1080), (1280, 720));
        let spotlights =
            [rect(101.0, 77.0, 333.0, 201.0), rect(301.0, 151.0, 611.0, 433.0), rect(1501.0, 9.0, 1777.0, 99.0)];
        let visible = spotlights.map(|spotlight| geometry.spotlight(spotlight).unwrap().unwrap());
        let inside_exclusion = rect(401.0, 201.0, 451.0, 251.0);
        let masked = geometry.exclusion(inside_exclusion).unwrap().unwrap();
        let exclusions = [excluded(inside_exclusion, "")];
        let rgba = paint(&geometry, &plan(MaskStyle::SolidBlack, &exclusions, &spotlights));
        let shown = |x, y| visible.iter().any(|rect: &PixelRect| rect.contains(x, y)) && !masked.contains(x, y);
        assert_frame(&rgba, (1280, 720), |x, y| !shown(x, y), &[MASK_FILL]);
    }

    #[test]
    fn spotlight_with_nothing_visible_masks_the_whole_frame() {
        let geometry = geometry((1920, 1080), (1280, 720));
        for spotlight in
            [rect(500.0, 500.0, 500.0, 600.0), rect(3000.0, 0.0, 4000.0, 1080.0), rect(500.0, 500.0, 501.0, 501.0)]
        {
            let rgba = paint(&geometry, &plan(MaskStyle::OpaqueLabeled, &[], &[spotlight]));
            assert_eq!(count(&rgba, MASK_FILL), 1280 * 720, "{spotlight:?}");
        }
    }

    #[test]
    fn curtain_fills_the_whole_frame_with_an_optional_centered_caption() {
        let geometry = geometry((1920, 1080), (1280, 720));
        let exclusions = [excluded(rect(f64::NAN, 0.0, 1.0, 1.0), "ignored")];
        let curtain =
            |style| MaskPlan { style, curtain: Some(CURTAIN_CAPTION), exclusions: &exclusions, spotlights: &[] };

        let rgba = paint(&geometry, &curtain(MaskStyle::SolidBlack));
        assert_eq!(count(&rgba, MASK_FILL), 1280 * 720);

        let rgba = paint(&geometry, &curtain(MaskStyle::OpaqueLabeled));
        assert_eq!(count(&rgba, MASK_FILL) + count(&rgba, LABEL_INK), 1280 * 720);
        assert_eq!(
            rgba,
            reference((1280, 720), pixels(0, 0, 1280, 720), CURTAIN_CAPTION.as_bytes(), CAPTION_MAX_SCALE)
        );
        let ink: Vec<(u32, u32)> = (0..720)
            .flat_map(|y| (0..1280).map(move |x| (x, y)))
            .filter(|&(x, y)| pixel(&rgba, 1280, x, y) == LABEL_INK)
            .collect();
        let (left, right) = (ink.iter().map(|p| p.0).min().unwrap(), ink.iter().map(|p| p.0).max().unwrap());
        let (top, bottom) = (ink.iter().map(|p| p.1).min().unwrap(), ink.iter().map(|p| p.1).max().unwrap());
        assert!((left + right).abs_diff(1280) <= 6 * 3 && (top + bottom).abs_diff(720) <= 7 * 3);

        let tiny = MaskGeometry::new(rect(0.0, 0.0, 16.0, 16.0), capture((16, 16), (16, 16))).unwrap();
        assert_eq!(count(&paint(&tiny, &curtain(MaskStyle::OpaqueLabeled)), MASK_FILL), 16 * 16);
    }

    #[test]
    fn labeled_exclusion_draws_the_redaction_inside_its_rect() {
        let geometry = geometry((1920, 1080), (1280, 720));
        let desktop = rect(101.0, 77.0, 733.0, 401.0);
        let masked = geometry.exclusion(desktop).unwrap().unwrap();
        let rgba = paint(&geometry, &plan(MaskStyle::OpaqueLabeled, &[excluded(desktop, "Vault")], &[]));
        assert_frame(&rgba, (1280, 720), |x, y| masked.contains(x, y), &[MASK_FILL, LABEL_INK]);
        assert!(count(&rgba, LABEL_INK) > 0);
        assert_eq!(rgba, reference((1280, 720), masked, b"[REDACTED: VAULT]", LABEL_MAX_SCALE));
        assert_eq!(rgba, reference((1280, 720), masked, b"[REDACTED: Vault]", 2));
    }

    #[test]
    fn label_too_big_for_a_tiny_rect_is_left_out() {
        let geometry = geometry((1920, 1080), (1280, 720));
        for desktop in
            [rect(500.0, 500.0, 503.0, 502.0), rect(500.0, 500.0, 1500.0, 505.0), rect(500.0, 500.0, 581.0, 900.0)]
        {
            let masked = geometry.exclusion(desktop).unwrap().unwrap();
            let rgba = paint(&geometry, &plan(MaskStyle::OpaqueLabeled, &[excluded(desktop, "Vault")], &[]));
            assert_frame(&rgba, (1280, 720), |x, y| masked.contains(x, y), &[MASK_FILL]);
        }
    }

    #[test]
    fn long_label_is_shortened_to_fit_or_falls_back_to_a_bare_redaction() {
        let geometry = geometry((1280, 720), (1280, 720));
        let label = "Quarterly payroll spreadsheet for the finance team";

        let desktop = rect(103.0, 103.0, 225.0, 133.0);
        let masked = geometry.exclusion(desktop).unwrap().unwrap();
        assert_eq!(masked, pixels(100, 100, 228, 136));
        let rgba = paint(&geometry, &plan(MaskStyle::OpaqueLabeled, &[excluded(desktop, label)], &[]));
        assert_eq!(rgba, reference((1280, 720), masked, b"[REDACTED: Quart...]", 1));

        let desktop = rect(103.0, 103.0, 179.0, 133.0);
        let masked = geometry.exclusion(desktop).unwrap().unwrap();
        let rgba = paint(&geometry, &plan(MaskStyle::OpaqueLabeled, &[excluded(desktop, label)], &[]));
        assert_eq!(rgba, reference((1280, 720), masked, REDACTED_BARE, 1));

        let rgba = paint(&geometry, &plan(MaskStyle::OpaqueLabeled, &[excluded(desktop, " \t ")], &[]));
        assert_eq!(rgba, reference((1280, 720), masked, REDACTED_BARE, 2));
    }

    #[test]
    fn non_ascii_label_is_drawn_sanitized() {
        let geometry = geometry((1280, 720), (1280, 720));
        let desktop = rect(103.0, 103.0, 703.0, 303.0);
        let masked = geometry.exclusion(desktop).unwrap().unwrap();
        let rgba = paint(&geometry, &plan(MaskStyle::OpaqueLabeled, &[excluded(desktop, "Пароль\u{202E}1")], &[]));
        assert_eq!(rgba, reference((1280, 720), masked, b"[REDACTED: ???????1]", LABEL_MAX_SCALE));
    }

    #[test]
    fn labels_sanitize_to_bounded_ascii() {
        let mut out = [0; MAX_LABEL_CHARS];
        let cases: [(&str, &[u8]); 6] = [
            ("  Caf\u{e9}\tna\u{ef}ve \u{1F512} pass\u{7}word \r\n", b"Caf? na?ve ? pass?word"),
            ("Zoe\u{308} &amp; <b>", b"Zo? &amp; <b>"),
            ("\u{200B}\u{FEFF}", b"??"),
            (" \t\n ", b""),
            ("", b""),
            ("a  b", b"a b"),
        ];
        for (label, expected) in cases {
            assert_eq!(sanitize(label, &mut out), expected, "{label:?}");
        }
        assert_eq!(sanitize(&"x".repeat(10_000), &mut out), [b'x'; MAX_LABEL_CHARS]);
        let spaced = format!("{} y", "x".repeat(MAX_LABEL_CHARS - 1));
        assert_eq!(sanitize(&spaced, &mut out), &spaced.as_bytes()[..MAX_LABEL_CHARS - 1]);
    }

    #[test]
    fn degenerate_rects_mask_nothing_without_panicking() {
        let geometry = geometry((1920, 1080), (1280, 720));
        let degenerate = [
            rect(400.0, 300.0, 200.0, 500.0),
            rect(400.0, 300.0, 500.0, 100.0),
            rect(400.0, 300.0, 400.0, 500.0),
            rect(400.0, 300.0, 500.0, 300.0),
            rect(-500.0, -500.0, -1.0, -1.0),
            rect(1920.0, 0.0, 4000.0, 1080.0),
            rect(0.0, 1080.0, 1920.0, 1080.5),
            rect(f64::MAX, f64::MAX, -f64::MAX, -f64::MAX),
        ];
        for desktop in degenerate {
            assert_eq!(geometry.exclusion(desktop).unwrap(), None, "{desktop:?}");
            assert_eq!(geometry.spotlight(desktop).unwrap(), None, "{desktop:?}");
        }
        let exclusions = degenerate.map(|desktop| excluded(desktop, "Vault"));
        let rgba = paint(&geometry, &plan(MaskStyle::OpaqueLabeled, &exclusions, &[]));
        assert_eq!(count(&rgba, BACKGROUND), 1280 * 720);

        let everything = rect(-f64::MAX, -f64::MAX, f64::MAX, f64::MAX);
        assert_eq!(geometry.exclusion(everything).unwrap(), Some(pixels(0, 0, 1280, 720)));
        assert_eq!(geometry.spotlight(everything).unwrap(), Some(pixels(0, 0, 1280, 720)));
        assert_eq!(
            geometry.exclusion(rect(1900.0, 1070.0, 5000.0, 5000.0)).unwrap(),
            Some(pixels(1264, 710, 1280, 720))
        );
        assert_eq!(geometry.exclusion(rect(0.0, 0.0, 1e-9, 1e-9)).unwrap(), Some(pixels(0, 0, 4, 4)));

        let odd = MaskGeometry::new(rect(0.0, 0.0, 17.0, 17.0), capture((17, 17), (16, 16))).unwrap();
        assert_eq!(odd.exclusion(rect(15.0, 15.0, 17.0, 17.0)).unwrap(), Some(pixels(10, 10, 16, 16)));
        assert_eq!(odd.spotlight(rect(0.0, 0.0, 17.0, 17.0)).unwrap(), Some(pixels(0, 0, 16, 16)));
    }

    #[test]
    fn non_finite_input_fails_closed_without_touching_the_frame() {
        let geometry = geometry((1920, 1080), (1280, 720));
        for bad in [
            rect(f64::NAN, 0.0, 10.0, 10.0),
            rect(0.0, 0.0, f64::INFINITY, 10.0),
            rect(0.0, f64::NEG_INFINITY, 1.0, 1.0),
        ] {
            assert!(matches!(geometry.exclusion(bad), Err(PlatformError::Capture(_))), "{bad:?}");
            assert!(matches!(geometry.spotlight(bad), Err(PlatformError::Capture(_))), "{bad:?}");
            let fine = excluded(rect(0.0, 0.0, 100.0, 100.0), "");
            let mut rgba = frame((1280, 720), BACKGROUND);
            let exclusions = [fine, excluded(bad, "")];
            let result = Masker::new().paint(&mut rgba, &geometry, &plan(MaskStyle::SolidBlack, &exclusions, &[]));
            assert!(result.is_err() && count(&rgba, BACKGROUND) == 1280 * 720, "{bad:?}");
            let result = Masker::new().paint(&mut rgba, &geometry, &plan(MaskStyle::SolidBlack, &[fine], &[bad]));
            assert!(result.is_err() && count(&rgba, BACKGROUND) == 1280 * 720, "{bad:?}");
        }
    }

    #[test]
    fn invalid_geometry_and_buffers_are_errors() {
        let size = capture((1920, 1080), (1280, 720));
        for area in [
            rect(0.0, 0.0, 0.0, 1080.0),
            rect(10.0, 0.0, 0.0, 1080.0),
            rect(-f64::MAX, 0.0, f64::MAX, 1.0),
            rect(f64::NAN, 0.0, 1.0, 1.0),
        ] {
            assert!(MaskGeometry::new(area, size).is_err(), "{area:?}");
        }
        let area = rect(0.0, 0.0, 1920.0, 1080.0);
        for bad in [
            capture((0, 1080), (1280, 720)),
            capture((1920, 1080), (1280, 0)),
            capture((1920, 1080), (1279, 720)),
            capture((1920, 1080), (1280, 719)),
        ] {
            assert!(MaskGeometry::new(area, bad).is_err(), "{bad:?}");
        }
        let geometry = MaskGeometry::new(area, size).unwrap();
        let mut short = vec![0; 1280 * 720 * 4 - 1];
        let mut long = vec![0; 1280 * 720 * 4 + 4];
        for rgba in [&mut short, &mut long] {
            let curtain =
                MaskPlan { style: MaskStyle::SolidBlack, curtain: Some(""), exclusions: &[], spotlights: &[] };
            assert!(Masker::new().paint(rgba, &geometry, &curtain).is_err());
            assert!(rgba.iter().all(|&byte| byte == 0));
        }
    }

    #[test]
    fn repeated_paints_allocate_nothing() {
        let geometry = geometry((1920, 1080), (1280, 720));
        let exclusions = [
            excluded(rect(101.0, 77.0, 333.0, 201.0), "Vault"),
            excluded(rect(900.0, 500.0, 1500.0, 900.0), "Квартальный отчёт with a very long trailing description"),
            excluded(rect(1000.0, 10.0, 1100.0, 20.0), ""),
        ];
        let spotlights = [rect(0.0, 0.0, 1200.0, 800.0), rect(1000.0, 100.0, 1900.0, 1000.0)];
        let plans = [
            plan(MaskStyle::OpaqueLabeled, &exclusions, &spotlights),
            plan(MaskStyle::SolidBlack, &exclusions, &[]),
            MaskPlan {
                style: MaskStyle::OpaqueLabeled,
                curtain: Some(CURTAIN_CAPTION),
                exclusions: &[],
                spotlights: &[],
            },
        ];
        let mut rgba = frame((1280, 720), BACKGROUND);
        let mut masker = Masker::new();
        for plan in &plans {
            masker.paint(&mut rgba, &geometry, plan).unwrap();
        }
        let before = ALLOCATIONS.with(Cell::get);
        for _ in 0..3 {
            for plan in &plans {
                masker.paint(&mut rgba, &geometry, plan).unwrap();
            }
        }
        assert_eq!(ALLOCATIONS.with(Cell::get) - before, 0);
        drop(std::hint::black_box(vec![0_u8; 16]));
        assert!(ALLOCATIONS.with(Cell::get) > before, "the allocation counter saw nothing");
    }

    #[test]
    fn glyphs_cover_printable_ascii_in_five_columns() {
        assert!(FONT.iter().flatten().all(|row| row & !0x1F == 0));
        for byte in b' '..=b'~' {
            assert_eq!(glyph(byte), glyph(byte.to_ascii_uppercase()));
        }
        assert_eq!(glyph(b'?'), glyph(0x7F));
        assert_eq!(glyph(b'?'), glyph(0xFF));
        assert_ne!(glyph(b'{'), glyph(b'?'));
        assert_ne!(glyph(b'~'), glyph(b'|'));
    }
}
