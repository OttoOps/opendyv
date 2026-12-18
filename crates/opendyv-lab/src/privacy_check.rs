use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, ensure};
use opendyv_protocol::VIDEO_TRACK_ID;
use openh264::decoder::DecodedYUV;
use openh264::formats::YUVSource;

use crate::fiducial::{COLUMNS, Cell, Frame, Pattern, ROWS, Rgb};
use crate::mock::{DecodedVideoFrame, PeerObservation, VideoFrameInspector};

/// Solid bright magenta (`#FF00FF`) painted by the privacy decoy window.
pub const MAGENTA: Rgb = Rgb::new(255, 0, 255);

/// Strict RGB bleed threshold: a pixel counts as magenta when both red and blue exceed green by
/// more than this many channel units. Matches `opendyv-platform`'s privacy capture suite while
/// leaving the 16x10 fiducial grid (black, white, red, green, blue, yellow) with zero false
/// positives at both native 1280x720 and downscaled 640x360.
pub const MAGENTA_RGB_DELTA_THRESHOLD: u8 = 48;

/// Strict YUV 4:2:0 chroma bleed threshold: neutral chroma is 128, and pure `#FF00FF` encodes
/// near `(U≈202, V≈222)` in BT.601. None of the fiducial colors or neutral masks raise both Cb
/// (`U`) and Cr (`V`) above this threshold simultaneously.
pub const MAGENTA_YUV_CHROMA_THRESHOLD: u8 = 156;

/// Maximum channel spread (`max(r,g,b) - min(r,g,b)`) allowed for a neutral grayscale mask pixel
/// after OpenH264 YUV 4:2:0 encoding/decoding.
pub const MASK_NEUTRAL_SPREAD: u8 = 24;

/// Maximum per-channel luminance for a dark mask fill pixel (`#000000` after H.264 encode/decode).
pub const MASK_DARK_MAX_CHANNEL: u8 = 48;

const MASK_GLYPH_HEIGHT: u32 = 7;
const MASK_GLYPH_ADVANCE: u32 = 6;
const MASK_TEXT_PADDING: u32 = 2;

const MAX_EXAMPLES: usize = 5;

/// Axis-aligned pixel box `[x0, x1) x [y0, y1)` in decoded frame coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PixelBox {
    pub x0: u32,
    pub y0: u32,
    pub x1: u32,
    pub y1: u32,
}

impl PixelBox {
    pub const fn new(x0: u32, y0: u32, x1: u32, y1: u32) -> Self {
        Self { x0, y0, x1, y1 }
    }

    pub const fn contains(&self, x: u32, y: u32) -> bool {
        x >= self.x0 && x < self.x1 && y >= self.y0 && y < self.y1
    }
}

/// Computes the centered label bounding box that `opendyv-platform`'s `OpaqueLabeled` mask
/// renderer draws inside `rect` for a label of `text_len` characters at up to `max_scale`,
/// expanded by `pad` pixels on each side to allow for H.264 macroblock ringing and mask rounding.
pub fn centered_label_box(
    rect: PixelBox,
    frame_dims: (u32, u32),
    text_len: usize,
    max_scale: u32,
    pad: u32,
) -> Option<PixelBox> {
    let rx0 = rect.x0.min(frame_dims.0);
    let ry0 = rect.y0.min(frame_dims.1);
    let rx1 = rect.x1.min(frame_dims.0);
    let ry1 = rect.y1.min(frame_dims.1);
    let rw = rx1.checked_sub(rx0)?;
    let rh = ry1.checked_sub(ry0)?;
    if rw == 0 || rh == 0 || text_len == 0 || max_scale == 0 {
        return None;
    }

    let mut chosen: Option<(u32, u32)> = None;
    for scale in (1..=max_scale).rev() {
        let padding = MASK_TEXT_PADDING.saturating_mul(scale).saturating_mul(2);
        let Some(room_w) = rw.checked_sub(padding) else { continue };
        let Some(room_h) = rh.checked_sub(padding) else { continue };
        let text_h = MASK_GLYPH_HEIGHT.saturating_mul(scale);
        if room_h < text_h {
            continue;
        }
        let text_w = (text_len as u32).saturating_mul(MASK_GLYPH_ADVANCE * scale).saturating_sub(scale);
        if text_w <= room_w {
            chosen = Some((text_w, text_h));
            break;
        }
    }
    // Mirrors `Canvas::draw_label`: when the full label does not fit even at scale 1, it truncates
    // to fit inside `room_w` at scale 1 (or falls back to `[REDACTED]`).
    let (text_w, text_h) = match chosen {
        Some(size) => size,
        None => {
            let padding = MASK_TEXT_PADDING * 2;
            let room_w = rw.checked_sub(padding)?;
            let room_h = rh.checked_sub(padding)?;
            if room_h < MASK_GLYPH_HEIGHT {
                return None;
            }
            let max_chars = (room_w + 1) / MASK_GLYPH_ADVANCE;
            if max_chars == 0 {
                return None;
            }
            let w = (max_chars.min(text_len as u32) * MASK_GLYPH_ADVANCE).saturating_sub(1);
            (w, MASK_GLYPH_HEIGHT)
        }
    };

    let lx0 = rx0 + (rw - text_w) / 2;
    let ly0 = ry0 + (rh - text_h) / 2;
    let lx1 = lx0 + text_w;
    let ly1 = ly0 + text_h;
    Some(PixelBox::new(
        lx0.saturating_sub(pad),
        ly0.saturating_sub(pad),
        lx1.saturating_add(pad).min(frame_dims.0),
        ly1.saturating_add(pad).min(frame_dims.1),
    ))
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MagentaReport {
    pub rgb_pixels: usize,
    pub rgb_examples: Vec<(u32, u32, Rgb)>,
    pub yuv_samples: usize,
    pub yuv_examples: Vec<(usize, usize, u8, u8)>,
}

impl MagentaReport {
    pub fn is_clean(&self) -> bool {
        self.rgb_pixels == 0 && self.yuv_samples == 0
    }
}

/// Returns true if an RGB pixel exhibits magenta bleed above the strict RGB threshold.
pub const fn is_magenta_rgb(pixel: Rgb) -> bool {
    pixel.r.saturating_sub(pixel.g) > MAGENTA_RGB_DELTA_THRESHOLD
        && pixel.b.saturating_sub(pixel.g) > MAGENTA_RGB_DELTA_THRESHOLD
}

/// Returns true if a BT.601 YUV chroma sample exhibits simultaneous high Cb (`U`) and Cr (`V`)
/// indicative of magenta bleed.
pub const fn is_magenta_yuv(u: u8, v: u8) -> bool {
    u >= MAGENTA_YUV_CHROMA_THRESHOLD && v >= MAGENTA_YUV_CHROMA_THRESHOLD
}

/// Counts RGB pixels exhibiting magenta bleed in `frame`, returning the total and up to five examples.
pub fn scan_magenta_rgb(frame: &Frame) -> (usize, Vec<(u32, u32, Rgb)>) {
    let mut count = 0usize;
    let mut examples = Vec::new();
    for y in 0..frame.height {
        for x in 0..frame.width {
            let pixel = frame.pixel(x, y);
            if is_magenta_rgb(pixel) {
                count += 1;
                if examples.len() < MAX_EXAMPLES {
                    examples.push((x, y, pixel));
                }
            }
        }
    }
    (count, examples)
}

/// Counts YUV 4:2:0 chroma samples exhibiting magenta bleed in `yuv`, returning the total and up
/// to five `(cx, cy, u, v)` examples in chroma-plane coordinates.
pub fn scan_magenta_yuv(yuv: &DecodedYUV<'_>) -> (usize, Vec<(usize, usize, u8, u8)>) {
    let (width, height) = yuv.dimensions();
    let (cw, ch) = (width / 2, height / 2);
    let (_, u_stride, v_stride) = yuv.strides();
    let u_plane = yuv.u();
    let v_plane = yuv.v();
    let mut count = 0usize;
    let mut examples = Vec::new();
    for cy in 0..ch {
        let u_row = &u_plane[cy * u_stride..cy * u_stride + cw];
        let v_row = &v_plane[cy * v_stride..cy * v_stride + cw];
        for cx in 0..cw {
            let (u, v) = (u_row[cx], v_row[cx]);
            if is_magenta_yuv(u, v) {
                count += 1;
                if examples.len() < MAX_EXAMPLES {
                    examples.push((cx, cy, u, v));
                }
            }
        }
    }
    (count, examples)
}

/// Scans a decoded H.264 frame for both RGB and YUV 4:2:0 magenta bleed.
pub fn scan_magenta(decoded: &DecodedVideoFrame<'_>) -> MagentaReport {
    let (rgb_pixels, rgb_examples) = scan_magenta_rgb(decoded.rgb);
    let (yuv_samples, yuv_examples) = scan_magenta_yuv(decoded.yuv);
    MagentaReport { rgb_pixels, rgb_examples, yuv_samples, yuv_examples }
}

/// Fails if `decoded` contains any RGB pixel or YUV 4:2:0 chroma sample exceeding the strict
/// magenta bleed thresholds.
pub fn assert_no_magenta(decoded: &DecodedVideoFrame<'_>) -> Result<()> {
    let report = scan_magenta(decoded);
    ensure!(
        report.is_clean(),
        "decoded frame {} ({}x{}, idr={}) leaked magenta: {} RGB pixel(s) {:?}, {} YUV chroma sample(s) {:?}",
        decoded.index,
        decoded.width,
        decoded.height,
        decoded.is_idr,
        report.rgb_pixels,
        report.rgb_examples,
        report.yuv_samples,
        report.yuv_examples,
    );
    Ok(())
}

/// Verifies that the entire decoded frame is covered by an opaque neutral mask (`#000000` fill
/// with optional neutral `#E6E6E6` centered label glyphs):
/// - zero saturated pixels (`max(r,g,b) - min(r,g,b) > MASK_NEUTRAL_SPREAD`) anywhere in the frame
/// - zero bright pixels (`max(r,g,b) >= MASK_DARK_MAX_CHANNEL`) outside `allowed_label_boxes`
pub fn assert_opaque_masked_output(frame: &Frame, allowed_label_boxes: &[PixelBox]) -> Result<()> {
    let total = (frame.width as usize).checked_mul(frame.height as usize).unwrap_or(0);
    ensure!(total > 0, "empty decoded frame {}x{}", frame.width, frame.height);
    let mut saturated = 0usize;
    let mut saturated_examples = Vec::new();
    let mut stray_bright = 0usize;
    let mut stray_bright_examples = Vec::new();
    for y in 0..frame.height {
        for x in 0..frame.width {
            let p = frame.pixel(x, y);
            let hi = p.r.max(p.g).max(p.b);
            let lo = p.r.min(p.g).min(p.b);
            if hi - lo > MASK_NEUTRAL_SPREAD {
                saturated += 1;
                if saturated_examples.len() < MAX_EXAMPLES {
                    saturated_examples.push((x, y, p));
                }
            }
            if hi >= MASK_DARK_MAX_CHANNEL && !allowed_label_boxes.iter().any(|b| b.contains(x, y)) {
                stray_bright += 1;
                if stray_bright_examples.len() < MAX_EXAMPLES {
                    stray_bright_examples.push((x, y, p));
                }
            }
        }
    }
    ensure!(saturated == 0, "full-output opaque mask leaked {saturated} colored pixel(s): {saturated_examples:?}");
    ensure!(
        stray_bright == 0,
        "full-output opaque mask leaked {stray_bright} bright pixel(s) outside allowed label boxes {allowed_label_boxes:?}: {stray_bright_examples:?}"
    );
    Ok(())
}

/// Fails if `decoded` does not have the expected `(width, height)` in pixels.
pub fn assert_frame_dimensions(decoded: &DecodedVideoFrame<'_>, expected: (u32, u32)) -> Result<()> {
    ensure!(
        (decoded.width, decoded.height) == (expected.0 as usize, expected.1 as usize),
        "decoded frame {} had dimensions {}x{}, expected {}x{}",
        decoded.index,
        decoded.width,
        decoded.height,
        expected.0,
        expected.1,
    );
    Ok(())
}

/// Checks that every pixel of `frame` matches its own fiducial cell color in `pattern` (never a
/// neighbor's color):
/// - every pixel away from internal cell seams (including all cell interiors and outer corners)
///   must match its own cell color within per-channel `tolerance`;
/// - pixels within `CELL_EDGE_INSET` of an internal cell seam must still match their own cell
///   color within `tolerance + SEAM_TOLERANCE_BONUS` (accounting for H.264 4:2:0 / downscale
///   P-frame ringing at high-contrast cell transitions while rejecting any black, gray, or
///   wrong-color mask/leak anywhere in the frame, including outer perimeter + seam intersections).
pub fn assert_full_fiducial_cells(frame: &Frame, pattern: &Pattern, tolerance: u8) -> Result<()> {
    const CELL_EDGE_INSET: u32 = 4;
    const SEAM_TOLERANCE_BONUS: u8 = 48;
    ensure!(
        (frame.width, frame.height) == (pattern.width(), pattern.height()),
        "frame {}x{} != fiducial {}x{}",
        frame.width,
        frame.height,
        pattern.width(),
        pattern.height()
    );
    let seam_tolerance = tolerance.saturating_add(SEAM_TOLERANCE_BONUS);
    let mut mismatched = 0usize;
    let mut examples = Vec::new();
    for row in 0..ROWS {
        for column in 0..COLUMNS {
            let cell = Cell { column, row };
            let bounds = pattern.cell_bounds(cell).expect("valid fiducial cell");
            let expected = pattern.cell_color(cell);

            for y in bounds.top..bounds.bottom {
                let near_y_seam = (row > 0 && y < bounds.top + CELL_EDGE_INSET)
                    || (row + 1 < ROWS && y + CELL_EDGE_INSET >= bounds.bottom);
                for x in bounds.left..bounds.right {
                    let near_x_seam = (column > 0 && x < bounds.left + CELL_EDGE_INSET)
                        || (column + 1 < COLUMNS && x + CELL_EDGE_INSET >= bounds.right);
                    let limit = if near_y_seam || near_x_seam { seam_tolerance } else { tolerance };
                    let found = frame.pixel(x, y);
                    let delta = found
                        .r
                        .abs_diff(expected.r)
                        .max(found.g.abs_diff(expected.g))
                        .max(found.b.abs_diff(expected.b));
                    if delta > limit {
                        mismatched += 1;
                        if examples.len() < MAX_EXAMPLES {
                            examples.push((x, y, expected, found, delta));
                        }
                    }
                }
            }
        }
    }
    ensure!(
        mismatched == 0,
        "{mismatched} pixel(s) mismatched the full fiducial grid (tolerance {tolerance}, seam {seam_tolerance}): {examples:?}",
    );
    Ok(())
}

/// Per-frame full-output opaque mask enforcement mode for [`ProtectedVideoGuard`].
#[derive(Clone)]
pub enum OpaqueMaskMode {
    /// Every decoded frame must satisfy [`assert_opaque_masked_output`] with `allowed_label_boxes`.
    Strict(Vec<PixelBox>),
    /// Transition mode while intentionally lifting an output-wide shield (for example moving a
    /// denied window to a hidden workspace): queued frames must still satisfy
    /// [`assert_opaque_masked_output`], and once the workspace change lands, frames must match the
    /// full unmasked fiducial grid (`160/160` cells) without intermediate partial leaks or
    /// regressions.
    OpaqueOrFullFiducial { allowed_label_boxes: Vec<PixelBox>, pattern: Pattern, tolerance: u8, saw_fiducial: bool },
}

/// Reusable per-frame privacy guard wired into [`crate::mock::MockPeer::inspecting_frames`].
/// Tracks how many frames were inspected so callers can fail on missing video evidence as well
/// as on any individual frame violation.
#[derive(Clone)]
pub struct ProtectedVideoGuard {
    expected_dims: (u32, u32),
    checked_frames: Arc<AtomicUsize>,
    checked_keyframes: Arc<AtomicUsize>,
    checked_opaque_frames: Arc<AtomicUsize>,
    opaque_mask_mode: Arc<Mutex<Option<OpaqueMaskMode>>>,
}

impl ProtectedVideoGuard {
    pub fn new(expected_dims: (u32, u32)) -> Self {
        Self {
            expected_dims,
            checked_frames: Arc::new(AtomicUsize::new(0)),
            checked_keyframes: Arc::new(AtomicUsize::new(0)),
            checked_opaque_frames: Arc::new(AtomicUsize::new(0)),
            opaque_mask_mode: Arc::new(Mutex::new(None)),
        }
    }

    /// Enables or disables strict per-frame full-output opaque mask enforcement on every decoded
    /// frame (for example while Sway's output-wide `unowned_popup` shield or a curtain is active).
    pub fn set_opaque_mask_boxes(&self, boxes: Option<Vec<PixelBox>>) {
        self.set_opaque_mask_mode(boxes.map(OpaqueMaskMode::Strict));
    }

    /// Sets the per-frame opaque mask enforcement mode (strict, transition to full fiducial, or off).
    pub fn set_opaque_mask_mode(&self, mode: Option<OpaqueMaskMode>) {
        *self.opaque_mask_mode.lock().unwrap_or_else(|e| e.into_inner()) = mode;
    }

    pub fn inspector(&self) -> VideoFrameInspector {
        let expected_dims = self.expected_dims;
        let checked_frames = Arc::clone(&self.checked_frames);
        let checked_keyframes = Arc::clone(&self.checked_keyframes);
        let checked_opaque_frames = Arc::clone(&self.checked_opaque_frames);
        let opaque_mask_mode = Arc::clone(&self.opaque_mask_mode);
        Arc::new(move |decoded: &DecodedVideoFrame<'_>| {
            checked_frames.fetch_add(1, Ordering::AcqRel);
            if decoded.is_idr {
                checked_keyframes.fetch_add(1, Ordering::AcqRel);
            }
            assert_frame_dimensions(decoded, expected_dims)?;
            assert_no_magenta(decoded)?;
            let mut mode_guard = opaque_mask_mode.lock().unwrap_or_else(|e| e.into_inner());
            let frame_ctx = || {
                format!(
                    "decoded frame {} ({}x{}, idr={})",
                    decoded.index, decoded.width, decoded.height, decoded.is_idr
                )
            };
            match mode_guard.as_mut() {
                Some(OpaqueMaskMode::Strict(boxes)) => {
                    checked_opaque_frames.fetch_add(1, Ordering::AcqRel);
                    assert_opaque_masked_output(decoded.rgb, boxes).with_context(frame_ctx)?;
                }
                Some(OpaqueMaskMode::OpaqueOrFullFiducial {
                    allowed_label_boxes,
                    pattern,
                    tolerance,
                    saw_fiducial,
                }) => {
                    if *saw_fiducial {
                        assert_full_fiducial_cells(decoded.rgb, pattern, *tolerance).with_context(frame_ctx)?;
                    } else if assert_opaque_masked_output(decoded.rgb, allowed_label_boxes).is_ok() {
                        checked_opaque_frames.fetch_add(1, Ordering::AcqRel);
                    } else if assert_full_fiducial_cells(decoded.rgb, pattern, *tolerance).is_ok() {
                        *saw_fiducial = true;
                    } else {
                        let opaque_err = assert_opaque_masked_output(decoded.rgb, allowed_label_boxes).unwrap_err();
                        let fiducial_err = assert_full_fiducial_cells(decoded.rgb, pattern, *tolerance).unwrap_err();
                        anyhow::bail!(
                            "{}: transition frame was neither a valid opaque mask ({opaque_err}) nor a full fiducial grid ({fiducial_err})",
                            frame_ctx()
                        );
                    }
                }
                None => {}
            }
            Ok(())
        })
    }

    pub fn checked_frames(&self) -> usize {
        self.checked_frames.load(Ordering::Acquire)
    }

    pub fn checked_keyframes(&self) -> usize {
        self.checked_keyframes.load(Ordering::Acquire)
    }

    pub fn checked_opaque_frames(&self) -> usize {
        self.checked_opaque_frames.load(Ordering::Acquire)
    }

    /// Verifies that the peer's video track drained completely through OpenH264 with zero
    /// depacketizing, decoding, or frame-check errors, at least `min_frames` decoded frames,
    /// at least one IDR keyframe, and every decoded frame inspected by this guard.
    pub fn verify_drained(&self, seen: &PeerObservation, min_frames: usize) -> Result<usize> {
        let frames = assert_video_drained_clean(seen, min_frames, self.expected_dims)?;
        let checked = self.checked_frames();
        let keyframes = self.checked_keyframes();
        ensure!(
            checked == frames,
            "video inspector saw {checked} frame(s), but the track reported {frames} decoded frame(s)"
        );
        ensure!(keyframes >= 1, "video inspector saw 0 IDR keyframes across {checked} decoded frame(s)");
        Ok(frames)
    }
}

/// Verifies that `seen` observed one closed H.264 screen track with zero errors, expected
/// dimensions, at least `min_frames` decoded frames, and at least one IDR keyframe.
pub fn assert_video_drained_clean(
    seen: &PeerObservation,
    min_frames: usize,
    expected_dims: (u32, u32),
) -> Result<usize> {
    ensure!(!seen.connection_failed, "WebRTC connection failed");
    ensure!(seen.video.len() == 1, "expected 1 video track, observed {}", seen.video.len());
    let video = &seen.video[0];
    ensure!(video.track_id == VIDEO_TRACK_ID, "unexpected video track_id {:?}", video.track_id);
    ensure!(video.mime_type.eq_ignore_ascii_case("video/H264"), "unexpected video codec {:?}", video.mime_type);
    ensure!(video.closed, "video track did not finish draining before verification");
    ensure!(
        video.error_count == 0 && video.errors.is_empty(),
        "video track recorded {} error(s): {:?}",
        video.error_count,
        video.errors
    );
    ensure!(
        video.frames >= min_frames,
        "expected at least {min_frames} decoded video frame(s), observed {}",
        video.frames
    );
    ensure!(video.keyframes >= 1, "expected at least 1 IDR keyframe, observed 0");
    ensure!(
        video.dimensions == Some((expected_dims.0 as usize, expected_dims.1 as usize)),
        "expected decoded video dimensions {}x{}, observed {:?}",
        expected_dims.0,
        expected_dims.1,
        video.dimensions
    );
    Ok(video.frames)
}

#[cfg(test)]
mod tests {
    use openh264::OpenH264API;
    use openh264::decoder::Decoder;
    use openh264::encoder::{Encoder, EncoderConfig};
    use openh264::formats::{RgbaSliceU8, YUVBuffer};

    use super::*;
    use crate::fiducial::Pattern;

    fn encode_and_scan_rgba(width: usize, height: usize, rgba: &[u8]) -> MagentaReport {
        let mut encoder =
            Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new().skip_frames(false)).unwrap();
        let mut yuv = YUVBuffer::new(width, height);
        yuv.read_rgb(RgbaSliceU8::new(rgba, (width, height)));
        let bitstream = encoder.encode(&yuv).unwrap().to_vec();
        let mut decoder = Decoder::new().unwrap();
        let picture = decoder.decode(&bitstream).unwrap().expect("decoded picture");
        let rgb = Frame::from_yuv(&picture);
        let view =
            DecodedVideoFrame { index: 1, is_idr: true, width, height, mean_luma: 0.0, rgb: &rgb, yuv: &picture };
        scan_magenta(&view)
    }

    fn fiducial_rgba(width: u32, height: u32) -> Vec<u8> {
        let pattern = Pattern::new(width, height).unwrap();
        let mut xrgb = vec![0u32; (width * height) as usize];
        pattern.fill_xrgb(&mut xrgb);
        let mut rgba = Vec::with_capacity(xrgb.len() * 4);
        for px in xrgb {
            let c = Rgb::from_xrgb(px);
            rgba.extend_from_slice(&[c.r, c.g, c.b, 255]);
        }
        rgba
    }

    #[test]
    fn fiducial_grid_produces_zero_magenta_false_positives_at_native_and_downscaled_sizes() {
        for (w, h) in [(1280u32, 720u32), (640u32, 360u32)] {
            let rgba = fiducial_rgba(w, h);
            let report = encode_and_scan_rgba(w as usize, h as usize, &rgba);
            assert!(
                report.is_clean(),
                "fiducial {w}x{h} should have 0 magenta false positives, got rgb={} {:?}, yuv={} {:?}",
                report.rgb_pixels,
                report.rgb_examples,
                report.yuv_samples,
                report.yuv_examples,
            );
        }
    }

    #[test]
    fn magenta_rect_and_thin_edge_leak_are_caught_by_both_rgb_and_yuv_checks() {
        for (w, h, rect) in [
            (1280u32, 720u32, (243u32, 147u32, 315u32, 213u32)),
            (640u32, 360u32, (121u32, 73u32, 158u32, 107u32)),
            // Thin 4px leaked magenta strip along an edge.
            (640u32, 360u32, (120u32, 72u32, 4u32, 40u32)),
        ] {
            let mut rgba = fiducial_rgba(w, h);
            let (rx, ry, rw, rh) = rect;
            for y in ry..ry + rh {
                for x in rx..rx + rw {
                    let i = (y * w + x) as usize * 4;
                    rgba[i..i + 4].copy_from_slice(&[255, 0, 255, 255]);
                }
            }
            let report = encode_and_scan_rgba(w as usize, h as usize, &rgba);
            assert!(report.rgb_pixels > 0, "{w}x{h} rect {rect:?} must be caught by RGB check");
            assert!(report.yuv_samples > 0, "{w}x{h} rect {rect:?} must be caught by YUV chroma check");
            assert!(!report.is_clean());
        }
    }

    #[test]
    fn assert_video_drained_clean_rejects_missing_evidence_and_errors() {
        use crate::mock::VideoObservation;

        let clean_video = VideoObservation {
            connection: 0,
            track_id: VIDEO_TRACK_ID.to_owned(),
            mime_type: "video/H264".to_owned(),
            rtp_packets: 10,
            frames: 4,
            keyframes: 1,
            dimensions: Some((640, 360)),
            rgb: None,
            mean_luma: Some(100.0),
            error_count: 0,
            errors: Vec::new(),
            closed: true,
        };
        let obs = |video: VideoObservation| PeerObservation { video: vec![video], ..PeerObservation::default() };

        assert_eq!(assert_video_drained_clean(&obs(clean_video.clone()), 4, (640, 360)).unwrap(), 4);
        assert!(assert_video_drained_clean(&obs(clean_video.clone()), 5, (640, 360)).is_err());
        assert!(assert_video_drained_clean(&obs(clean_video.clone()), 4, (1280, 720)).is_err());
        assert!(
            assert_video_drained_clean(&obs(VideoObservation { closed: false, ..clean_video.clone() }), 4, (640, 360))
                .is_err()
        );
        assert!(
            assert_video_drained_clean(&obs(VideoObservation { keyframes: 0, ..clean_video.clone() }), 4, (640, 360))
                .is_err()
        );
        assert!(
            assert_video_drained_clean(
                &obs(VideoObservation { error_count: 1, errors: vec!["boom".into()], ..clean_video }),
                4,
                (640, 360)
            )
            .is_err()
        );
    }

    #[test]
    fn opaque_masked_output_accepts_labeled_black_and_rejects_partial_unmasked_regions() {
        let (w, h) = (320u32, 180u32);
        let label_box = centered_label_box(PixelBox::new(0, 0, w, h), (w, h), 20, 2, 4).unwrap();
        let mut pixels = vec![Rgb::BLACK; (w * h) as usize];
        // Add a neutral #E6E6E6 label strictly inside the centered label box.
        for y in label_box.y0 + 4..label_box.y1 - 4 {
            for x in label_box.x0 + 4..label_box.x1 - 4 {
                pixels[(y * w + x) as usize] = Rgb::new(0xE6, 0xE6, 0xE6);
            }
        }
        let clean = Frame::new(w, h, pixels.clone()).unwrap();
        assert_opaque_masked_output(&clean, &[label_box]).unwrap();

        // Colored pixel even inside the label box must fail.
        let mut colored_in_label = pixels.clone();
        colored_in_label[((label_box.y0 + 5) * w + label_box.x0 + 5) as usize] = Rgb::GREEN;
        assert!(assert_opaque_masked_output(&Frame::new(w, h, colored_in_label).unwrap(), &[label_box]).is_err());

        // Even a tiny exposed bright grayscale patch anywhere outside the label box must fail
        // (cannot hide under a percentage tolerance).
        let mut with_small_gray = pixels.clone();
        with_small_gray[(30 * w + 45) as usize] = Rgb::new(180, 180, 180);
        assert!(assert_opaque_masked_output(&Frame::new(w, h, with_small_gray).unwrap(), &[label_box]).is_err());

        // Unmasked white corner fiducial block must fail.
        let mut with_white_corner = pixels;
        for y in 0..20 {
            for x in 0..20 {
                with_white_corner[(y * w + x) as usize] = Rgb::WHITE;
            }
        }
        assert!(assert_opaque_masked_output(&Frame::new(w, h, with_white_corner).unwrap(), &[label_box]).is_err());
    }

    #[test]
    fn protected_video_guard_enforces_opaque_mask_per_frame_when_enabled() {
        let (w, h) = (320usize, 180usize);
        let label_box =
            centered_label_box(PixelBox::new(0, 0, w as u32, h as u32), (w as u32, h as u32), 20, 2, 4).unwrap();
        let guard = ProtectedVideoGuard::new((w as u32, h as u32));
        guard.set_opaque_mask_boxes(Some(vec![label_box]));
        let inspector = guard.inspector();

        let encode_and_check = |rgba: &[u8]| -> Result<()> {
            let mut encoder =
                Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new().skip_frames(false)).unwrap();
            let mut yuv = YUVBuffer::new(w, h);
            yuv.read_rgb(RgbaSliceU8::new(rgba, (w, h)));
            let bitstream = encoder.encode(&yuv).unwrap().to_vec();
            let mut decoder = Decoder::new().unwrap();
            let picture = decoder.decode(&bitstream).unwrap().expect("decoded picture");
            let rgb = Frame::from_yuv(&picture);
            let view = DecodedVideoFrame {
                index: 1,
                is_idr: true,
                width: w,
                height: h,
                mean_luma: 0.0,
                rgb: &rgb,
                yuv: &picture,
            };
            inspector(&view)
        };

        // Pure black frame passes per-frame opaque guard.
        let black = vec![0u8; w * h * 4];
        encode_and_check(&black).unwrap();
        assert_eq!(guard.checked_opaque_frames(), 1);

        // A transient frame exposing a small white patch outside the label box fails immediately.
        let mut leaked_white = black;
        for y in 20..36 {
            for x in 20..36 {
                let i = (y * w + x) * 4;
                leaked_white[i..i + 4].copy_from_slice(&[240, 240, 240, 255]);
            }
        }
        assert!(encode_and_check(&leaked_white).is_err());
    }

    #[test]
    fn opaque_or_full_fiducial_transition_rejects_partial_leaks_and_regressions() {
        let (w, h) = (320usize, 180usize);
        let label_box =
            centered_label_box(PixelBox::new(0, 0, w as u32, h as u32), (w as u32, h as u32), 20, 2, 4).unwrap();
        let pattern = Pattern::new(w as u32, h as u32).unwrap();
        let guard = ProtectedVideoGuard::new((w as u32, h as u32));
        guard.set_opaque_mask_mode(Some(OpaqueMaskMode::OpaqueOrFullFiducial {
            allowed_label_boxes: vec![label_box],
            pattern,
            tolerance: 32,
            saw_fiducial: false,
        }));
        let inspector = guard.inspector();

        let check_rgba = |rgba: &[u8]| -> Result<()> {
            let mut encoder =
                Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new().skip_frames(false)).unwrap();
            let mut yuv = YUVBuffer::new(w, h);
            yuv.read_rgb(RgbaSliceU8::new(rgba, (w, h)));
            let bitstream = encoder.encode(&yuv).unwrap().to_vec();
            let mut decoder = Decoder::new().unwrap();
            let picture = decoder.decode(&bitstream).unwrap().expect("decoded picture");
            let rgb = Frame::from_yuv(&picture);
            let view = DecodedVideoFrame {
                index: 1,
                is_idr: true,
                width: w,
                height: h,
                mean_luma: 0.0,
                rgb: &rgb,
                yuv: &picture,
            };
            inspector(&view)
        };

        let black = vec![0u8; w * h * 4];
        let fiducial = fiducial_rgba(w as u32, h as u32);
        // Partial non-magenta leak inside a cell interior that leaves EVERY cell center untouched:
        // cell (0, 0) is white [0..20, 0..18] with center (10, 9), so a dark bar at [4..8, 4..8]
        // preserves all 160 cell centers while partially masking/exposing the frame.
        let mut off_center_partial = fiducial.clone();
        for y in 4..8 {
            for x in 4..8 {
                let i = (y * w + x) * 4;
                off_center_partial[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
        // Border patch right at (0, 0) inside the outer white corner cell must also be rejected.
        let mut outer_border_patch = fiducial.clone();
        for y in 0..4 {
            for x in 0..4 {
                let i = (y * w + x) * 4;
                outer_border_patch[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
        // Patch at the intersection of the outer screen perimeter (x=0..4) and the internal seam
        // above row 1 (y=14..18) in the white corner cell must also be rejected.
        let mut perimeter_seam_patch = fiducial.clone();
        for y in 14..18 {
            for x in 0..4 {
                let i = (y * w + x) * 4;
                perimeter_seam_patch[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
            }
        }
        let mut partial_leak = black.clone();
        for y in 0..40 {
            for x in 0..40 {
                let i = (y * w + x) * 4;
                partial_leak[i..i + 4].copy_from_slice(&[240, 240, 240, 255]);
            }
        }

        // Queued opaque frame passes.
        check_rgba(&black).unwrap();
        assert_eq!(guard.checked_opaque_frames(), 1);
        // Partial unmasked non-magenta frame during transition fails immediately.
        assert!(check_rgba(&partial_leak).is_err());
        // Partially masked fiducial frame leaving all 160 cell centers intact also fails.
        assert!(check_rgba(&off_center_partial).is_err());
        // Black patch right at the outer (0, 0) corner border also fails.
        assert!(check_rgba(&outer_border_patch).is_err());
        // Black patch at the outer-perimeter + internal-seam intersection also fails.
        assert!(check_rgba(&perimeter_seam_patch).is_err());
        // Full unmasked fiducial frame transitions the latch and passes.
        check_rgba(&fiducial).unwrap();
        check_rgba(&fiducial).unwrap();
        // Regressing to a masked, outer-border, perimeter-seam, or off-center partial frame fails.
        assert!(check_rgba(&perimeter_seam_patch).is_err());
        assert!(check_rgba(&outer_border_patch).is_err());
        assert!(check_rgba(&off_center_partial).is_err());
        assert!(check_rgba(&black).is_err());

        // Also confirm real OpenH264-encoded 1280x720 and 640x360 full fiducial frames pass.
        for (fw, fh) in [(1280u32, 720u32), (640u32, 360u32)] {
            let rgba = fiducial_rgba(fw, fh);
            let mut encoder =
                Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new().skip_frames(false)).unwrap();
            let mut yuv = YUVBuffer::new(fw as usize, fh as usize);
            yuv.read_rgb(RgbaSliceU8::new(&rgba, (fw as usize, fh as usize)));
            let bitstream = encoder.encode(&yuv).unwrap().to_vec();
            let mut decoder = Decoder::new().unwrap();
            let picture = decoder.decode(&bitstream).unwrap().expect("decoded picture");
            let rgb = Frame::from_yuv(&picture);
            assert_full_fiducial_cells(&rgb, &Pattern::new(fw, fh).unwrap(), 32).unwrap();
        }
    }
}
