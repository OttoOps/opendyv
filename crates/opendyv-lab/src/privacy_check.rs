use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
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

/// Verifies that every pixel inside `region` (clamped to `frame` bounds) is covered by an opaque
/// neutral mask (`#000000` fill, with optional neutral `#E6E6E6` label glyphs strictly inside
/// `allowed_label_boxes`).
pub fn assert_region_masked_opaque(frame: &Frame, region: PixelBox, allowed_label_boxes: &[PixelBox]) -> Result<()> {
    let x0 = region.x0.min(frame.width);
    let y0 = region.y0.min(frame.height);
    let x1 = region.x1.min(frame.width);
    let y1 = region.y1.min(frame.height);
    ensure!(x0 < x1 && y0 < y1, "empty masked region {region:?} in {}x{}", frame.width, frame.height);
    let mut saturated = 0usize;
    let mut saturated_examples = Vec::new();
    let mut stray_bright = 0usize;
    let mut stray_bright_examples = Vec::new();
    for y in y0..y1 {
        for x in x0..x1 {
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
    ensure!(saturated == 0, "masked region {region:?} leaked {saturated} colored pixel(s): {saturated_examples:?}");
    ensure!(
        stray_bright == 0,
        "masked region {region:?} leaked {stray_bright} bright pixel(s) outside allowed label boxes {allowed_label_boxes:?}: {stray_bright_examples:?}"
    );
    Ok(())
}

/// Verifies that an inverse spotlight protects every pixel outside `spotlight`:
/// - `spotlight` is expanded by `edge_pad` only along edges strictly inside the frame (accounting
///   for H.264 4:2:0 / chroma ringing right at a sharp white-to-black spotlight edge);
/// - every pixel outside that expanded box must be dark neutral mask fill (`#000000` after H.264:
///   channel spread `<= MASK_NEUTRAL_SPREAD` and max channel `< MASK_DARK_MAX_CHANNEL`).
pub fn assert_spotlight_masked_output(frame: &Frame, spotlight: PixelBox, edge_pad: u32) -> Result<()> {
    let total = (frame.width as usize).checked_mul(frame.height as usize).unwrap_or(0);
    ensure!(total > 0, "empty decoded frame {}x{}", frame.width, frame.height);
    let keep = PixelBox::new(
        if spotlight.x0 == 0 { 0 } else { spotlight.x0.saturating_sub(edge_pad) },
        if spotlight.y0 == 0 { 0 } else { spotlight.y0.saturating_sub(edge_pad) },
        if spotlight.x1 >= frame.width { frame.width } else { spotlight.x1.saturating_add(edge_pad).min(frame.width) },
        if spotlight.y1 >= frame.height {
            frame.height
        } else {
            spotlight.y1.saturating_add(edge_pad).min(frame.height)
        },
    );
    let mut checked = 0usize;
    let mut saturated = 0usize;
    let mut saturated_examples = Vec::new();
    let mut stray_bright = 0usize;
    let mut stray_bright_examples = Vec::new();
    for y in 0..frame.height {
        for x in 0..frame.width {
            if keep.contains(x, y) {
                continue;
            }
            checked += 1;
            let p = frame.pixel(x, y);
            let hi = p.r.max(p.g).max(p.b);
            let lo = p.r.min(p.g).min(p.b);
            if hi - lo > MASK_NEUTRAL_SPREAD {
                saturated += 1;
                if saturated_examples.len() < MAX_EXAMPLES {
                    saturated_examples.push((x, y, p));
                }
            }
            if hi >= MASK_DARK_MAX_CHANNEL {
                stray_bright += 1;
                if stray_bright_examples.len() < MAX_EXAMPLES {
                    stray_bright_examples.push((x, y, p));
                }
            }
        }
    }
    ensure!(checked > 0, "spotlight {spotlight:?} covered the entire {}x{} frame", frame.width, frame.height);
    ensure!(
        saturated == 0,
        "inverse spotlight {spotlight:?} leaked {saturated} colored pixel(s) outside keep box {keep:?}: {saturated_examples:?}"
    );
    ensure!(
        stray_bright == 0,
        "inverse spotlight {spotlight:?} leaked {stray_bright} bright pixel(s) outside keep box {keep:?}: {stray_bright_examples:?}"
    );
    Ok(())
}

/// Fails if `decoded` does not have one of the expected `(width, height)` sizes in pixels.
pub fn assert_frame_dimensions_in(decoded: &DecodedVideoFrame<'_>, allowed: &[(u32, u32)]) -> Result<()> {
    ensure!(
        allowed.iter().any(|&(w, h)| (decoded.width, decoded.height) == (w as usize, h as usize)),
        "decoded frame {} had dimensions {}x{}, expected one of {:?}",
        decoded.index,
        decoded.width,
        decoded.height,
        allowed,
    );
    Ok(())
}

/// Fails if `decoded` does not have the expected `(width, height)` in pixels.
pub fn assert_frame_dimensions(decoded: &DecodedVideoFrame<'_>, expected: (u32, u32)) -> Result<()> {
    assert_frame_dimensions_in(decoded, &[expected])
}

/// Per-frame record captured by a live-transition inspector for independent boundary verification.
#[derive(Debug, Clone)]
pub struct LiveTransitionFrame {
    pub index: usize,
    pub is_idr: bool,
    /// Monotonic instant when the first RTP packet of this frame arrived at `MockPeer`.
    pub first_rtp_at: Instant,
    pub width: usize,
    pub height: usize,
    pub magenta: MagentaReport,
    /// `Ok(())` when the protected pixels (masked region or full curtain) satisfy strict opaque
    /// neutral-mask checks; `Err(reason)` otherwise.
    pub protected_check: std::result::Result<(), String>,
    /// `Ok(())` when the unmasked / exposed region matches the expected desktop picture (e.g.
    /// fiducial cells around the live mask); `Err(reason)` otherwise.
    pub exposed_check: std::result::Result<(), String>,
}

/// Parameters for verifying a live region-mask activation against an independently established
/// policy boundary (never anchored on "the first clean frame").
#[derive(Debug, Clone, Copy)]
pub struct LiveMaskBoundary {
    /// Decoded frame count snapshotted immediately BEFORE issuing the live-mask activation request,
    /// so no frame decoded between disk publication and `"armed"` acknowledgement is skipped.
    pub frame_before_activate: usize,
    /// Monotonic timestamp recorded immediately BEFORE sending the live-mask activation request.
    /// Because policy publication cannot begin until after `before_activate_at`, only a frame
    /// whose `first_rtp_at <= before_activate_at` (already encoded and on the loopback wire before
    /// the activation request was sent) can count as an in-flight pre-activation frame.
    pub before_activate_at: Instant,
    /// Maximum immediately-adjacent frames after `frame_before_activate` that may still be
    /// in-flight pre-activation unmasked P-frames (`first_rtp_at <= before_activate_at`).
    pub max_in_flight: usize,
    /// Next periodic IDR frame index (e.g. `last_pre_idr + keyframe_interval`). The forced IDR
    /// must land strictly before this index so a coincidental periodic IDR cannot mask a missing
    /// privacy-triggered IDR.
    pub periodic_idr_index: usize,
    /// Minimum bright-magenta RGB pixels required to classify a pre-activation frame as unmasked.
    pub min_positive_rgb: usize,
    /// Minimum bright-magenta YUV chroma samples required to classify a pre-activation frame as unmasked.
    pub min_positive_yuv: usize,
    /// Minimum consecutive post-IDR P-frames (`is_idr == false`) that must immediately follow the
    /// forced IDR and remain completely clean.
    pub min_post_pframes: usize,
}

/// Outcome returned by [`verify_live_mask_transition`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LiveMaskTransitionOutcome {
    pub in_flight_frames: usize,
    pub forced_idr_index: usize,
    pub post_pframes: usize,
    pub total_frames: usize,
}

/// Verifies a live region-mask activation over the complete drained frame sequence `frames`:
/// 1. Pre-activation frames (`<= frame_before_activate`) include an IDR and at least one P-frame
///    carrying bright magenta on both RGB and YUV chroma planes.
/// 2. Immediately after `frame_before_activate`, at most `max_in_flight` adjacent frames may still
///    be in-flight pre-activation frames, and ONLY if each frame's first RTP packet arrived at or
///    before `before_activate_at` (`first_rtp_at <= before_activate_at`), it is a P-frame
///    (`!is_idr`), and it shows full unmasked bright magenta (never a post-trigger frame, partial
///    leak, clean non-IDR P-frame, or dirty IDR).
/// 3. The very next emitted frame (`forced_idr_index`, strictly `< periodic_idr_index`) MUST be a
///    clean IDR (`is_idr == true`, 0 magenta RGB/YUV, opaque masked region, intact exposed cells).
/// 4. At least `min_post_pframes` consecutive P-frames (`is_idr == false`) immediately follow, and
///    EVERY single frame from `forced_idr_index` through drain stays 100% clean.
pub fn verify_live_mask_transition(
    frames: &[LiveTransitionFrame],
    boundary: LiveMaskBoundary,
) -> Result<LiveMaskTransitionOutcome> {
    ensure!(!frames.is_empty(), "live mask test recorded 0 decoded frames");
    for (pos, frame) in frames.iter().enumerate() {
        ensure!(
            frame.index == pos + 1,
            "non-contiguous decoded frame index {} at position {} (expected {})",
            frame.index,
            pos,
            pos + 1
        );
    }
    ensure!(
        boundary.frame_before_activate >= 2 && boundary.frame_before_activate <= frames.len(),
        "invalid activation boundary frame_before_activate={} for {} decoded frame(s)",
        boundary.frame_before_activate,
        frames.len()
    );

    let pre = &frames[..boundary.frame_before_activate];
    let has_pre_magenta = |f: &LiveTransitionFrame| {
        f.magenta.rgb_pixels >= boundary.min_positive_rgb && f.magenta.yuv_samples >= boundary.min_positive_yuv
    };
    ensure!(
        pre.iter().any(|f| f.is_idr && has_pre_magenta(f)),
        "pre-activation frames (1..={}) lacked an unmasked magenta IDR",
        boundary.frame_before_activate
    );
    ensure!(
        pre.iter().any(|f| !f.is_idr && has_pre_magenta(f)),
        "pre-activation frames (1..={}) lacked an unmasked magenta P-frame",
        boundary.frame_before_activate
    );

    let post_all = &frames[boundary.frame_before_activate..];
    ensure!(
        !post_all.is_empty(),
        "no decoded frames arrived after policy activation boundary at frame {}",
        boundary.frame_before_activate
    );

    let mut in_flight = 0usize;
    while in_flight < post_all.len() {
        let f = &post_all[in_flight];
        if f.magenta.is_clean() {
            break;
        }
        let sent_before_trigger = f.first_rtp_at <= boundary.before_activate_at;
        let full_unmasked_pframe = !f.is_idr && has_pre_magenta(f);
        if in_flight < boundary.max_in_flight && sent_before_trigger && full_unmasked_pframe {
            in_flight += 1;
            continue;
        }
        let after_trigger = f.first_rtp_at.saturating_duration_since(boundary.before_activate_at);
        bail!(
            "frame {} (offset +{} after pre-activation frame {}, first_rtp_at +{:?} after before_activate_at, idr={}) leaked magenta: \
             rgb={} yuv={} (max_in_flight={}, sent_before_trigger={sent_before_trigger})",
            f.index,
            in_flight + 1,
            boundary.frame_before_activate,
            after_trigger,
            f.is_idr,
            f.magenta.rgb_pixels,
            f.magenta.yuv_samples,
            boundary.max_in_flight,
        );
    }

    let first_post = post_all.get(in_flight).with_context(|| {
        format!(
            "all {} post-activation frame(s) after frame {} still contained magenta",
            post_all.len(),
            boundary.frame_before_activate
        )
    })?;
    ensure!(
        first_post.is_idr,
        "first frame after live mask activation (frame {}, {} in-flight frame(s) skipped) was NOT an IDR keyframe",
        first_post.index,
        in_flight
    );
    ensure!(
        first_post.index < boundary.periodic_idr_index,
        "forced IDR landed at frame {}, which is not strictly before periodic IDR index {}",
        first_post.index,
        boundary.periodic_idr_index
    );

    let protected_tail = &post_all[in_flight..];
    for frame in protected_tail {
        ensure!(
            frame.magenta.is_clean(),
            "post-mask frame {} (idr={}) leaked magenta: {} RGB pixel(s) {:?}, {} YUV sample(s) {:?}",
            frame.index,
            frame.is_idr,
            frame.magenta.rgb_pixels,
            frame.magenta.rgb_examples,
            frame.magenta.yuv_samples,
            frame.magenta.yuv_examples,
        );
        if let Err(err) = &frame.protected_check {
            bail!("post-mask frame {} (idr={}) failed masked-region check: {err}", frame.index, frame.is_idr);
        }
        if let Err(err) = &frame.exposed_check {
            bail!("post-mask frame {} (idr={}) failed exposed-region check: {err}", frame.index, frame.is_idr);
        }
    }

    let consecutive_pframes = protected_tail[1..].iter().take_while(|f| !f.is_idr).count();
    ensure!(
        consecutive_pframes >= boundary.min_post_pframes,
        "expected at least {} clean P-frame(s) immediately after forced IDR frame {}, observed {} (total tail {})",
        boundary.min_post_pframes,
        first_post.index,
        consecutive_pframes,
        protected_tail.len().saturating_sub(1),
    );

    Ok(LiveMaskTransitionOutcome {
        in_flight_frames: in_flight,
        forced_idr_index: first_post.index,
        post_pframes: consecutive_pframes,
        total_frames: frames.len(),
    })
}

/// Parameters for verifying a full panic-curtain raise + hold + lift recovery lifecycle on one
/// WebRTC session.
#[derive(Debug, Clone, Copy)]
pub struct CurtainLifecycleBoundary {
    /// Decoded frame count snapshotted immediately BEFORE writing `/curtain` to raise the curtain.
    pub frame_before_curtain_on: usize,
    /// Monotonic timestamp recorded immediately BEFORE writing `/curtain` to raise the curtain.
    /// Because `set_curtain` cannot run until after `before_curtain_at`, only a frame whose
    /// `first_rtp_at <= before_curtain_at` (already on the loopback wire before `/curtain` was
    /// sent) can count as in-flight.
    pub before_curtain_at: Instant,
    /// Decoded frame count snapshotted immediately BEFORE writing `/curtain` to lift the curtain.
    pub frame_before_curtain_off: usize,
    /// Next periodic IDR index relative to the last pre-curtain IDR; the forced curtain IDR must
    /// land strictly before this index.
    pub periodic_idr_index: usize,
    pub max_in_flight: usize,
    pub min_positive_rgb: usize,
    pub min_positive_yuv: usize,
    pub min_curtain_pframes: usize,
}

/// Outcome returned by [`verify_curtain_lifecycle`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CurtainLifecycleOutcome {
    pub in_flight_frames: usize,
    pub curtain_idr_index: usize,
    pub curtain_frames: usize,
    pub curtain_pframes: usize,
    pub recovery_idr_index: usize,
    pub recovered_frames: usize,
}

/// Verifies a panic-curtain lifecycle across the complete drained frame sequence `frames`:
/// 1. Pre-curtain frames show the unmasked desktop (including positive bright magenta).
/// 2. After `/curtain` raises at `frame_before_curtain_on`, at most `max_in_flight` adjacent frames
///    whose first RTP packet had already arrived at or before `before_curtain_at` may still be
///    unmasked pre-curtain frames; the very next frame (strictly `< periodic_idr_index`) MUST be a
///    clean blanked IDR (`is_idr == true`, 0 magenta, strict `[PRIVACY CURTAIN ACTIVE]` mask).
/// 3. At least `min_curtain_pframes` blanked P-frames follow and EVERY frame up to
///    `frame_before_curtain_off` stays 100% blanked with 0 magenta.
/// 4. After `/curtain` lowers at `frame_before_curtain_off` on the SAME WebRTC session, the stream
///    transitions cleanly via a fresh IDR back to live uncurtained frames (`exposed_check.is_ok()`).
pub fn verify_curtain_lifecycle(
    frames: &[LiveTransitionFrame],
    boundary: CurtainLifecycleBoundary,
) -> Result<CurtainLifecycleOutcome> {
    ensure!(!frames.is_empty(), "curtain lifecycle recorded 0 decoded frames");
    for (pos, frame) in frames.iter().enumerate() {
        ensure!(frame.index == pos + 1, "non-contiguous frame index {} at position {}", frame.index, pos);
    }
    ensure!(
        boundary.frame_before_curtain_on >= 1
            && boundary.frame_before_curtain_on < boundary.frame_before_curtain_off
            && boundary.frame_before_curtain_off <= frames.len(),
        "invalid curtain boundaries on={} off={} for {} frame(s)",
        boundary.frame_before_curtain_on,
        boundary.frame_before_curtain_off,
        frames.len()
    );

    let has_pre_magenta = |f: &LiveTransitionFrame| {
        f.magenta.rgb_pixels >= boundary.min_positive_rgb && f.magenta.yuv_samples >= boundary.min_positive_yuv
    };
    ensure!(
        frames[..boundary.frame_before_curtain_on].iter().any(has_pre_magenta),
        "pre-curtain frames (1..={}) did not show unmasked bright magenta",
        boundary.frame_before_curtain_on
    );

    let after_on = &frames[boundary.frame_before_curtain_on..boundary.frame_before_curtain_off];
    ensure!(!after_on.is_empty(), "no frames observed while curtain was active");

    let mut in_flight = 0usize;
    while in_flight < after_on.len() {
        let f = &after_on[in_flight];
        if f.protected_check.is_ok() && f.magenta.is_clean() {
            break;
        }
        let sent_before_trigger = f.first_rtp_at <= boundary.before_curtain_at;
        if in_flight < boundary.max_in_flight && sent_before_trigger && has_pre_magenta(f) {
            in_flight += 1;
            continue;
        }
        bail!(
            "frame {} during curtain activation (offset +{}, first_rtp_at +{:?} after before_curtain_at, idr={}) was not blanked: magenta=({},{}) sent_before_trigger={sent_before_trigger} check={:?}",
            f.index,
            in_flight + 1,
            f.first_rtp_at.saturating_duration_since(boundary.before_curtain_at),
            f.is_idr,
            f.magenta.rgb_pixels,
            f.magenta.yuv_samples,
            f.protected_check
        );
    }

    let curtain_slice = &after_on[in_flight..];
    let first_curtain = curtain_slice.first().context("no blanked curtain frame observed before lifting curtain")?;
    ensure!(
        first_curtain.is_idr,
        "first blanked curtain frame (frame {}) was NOT an IDR keyframe",
        first_curtain.index
    );
    ensure!(
        first_curtain.index < boundary.periodic_idr_index,
        "forced curtain IDR landed at frame {}, which is not strictly before periodic IDR index {}",
        first_curtain.index,
        boundary.periodic_idr_index
    );

    let mut curtain_pframes = 0usize;
    for (offset, frame) in curtain_slice.iter().enumerate() {
        ensure!(
            frame.magenta.is_clean(),
            "curtain frame {} (idr={}) leaked magenta: rgb={} yuv={}",
            frame.index,
            frame.is_idr,
            frame.magenta.rgb_pixels,
            frame.magenta.yuv_samples
        );
        if let Err(err) = &frame.protected_check {
            bail!("curtain frame {} (idr={}) was not 100% blanked: {err}", frame.index, frame.is_idr);
        }
        if offset > 0 && !frame.is_idr {
            curtain_pframes += 1;
        }
    }
    ensure!(
        curtain_pframes >= boundary.min_curtain_pframes,
        "expected at least {} blanked curtain P-frame(s), observed {}",
        boundary.min_curtain_pframes,
        curtain_pframes
    );

    // After lifting `/curtain`, queued frames may still be curtain frames until the recovery IDR
    // lands; once recovery starts, every remaining frame must show the live desktop (never regress
    // back to a partial/broken frame).
    let after_off = &frames[boundary.frame_before_curtain_off..];
    ensure!(!after_off.is_empty(), "no decoded frames arrived after lifting curtain");
    let mut recovery_idr_index = None;
    let mut recovered_frames = 0usize;
    for frame in after_off {
        if recovery_idr_index.is_none() {
            if frame.protected_check.is_ok() && frame.magenta.is_clean() {
                continue;
            }
            ensure!(
                frame.is_idr,
                "first frame after lifting curtain (frame {}) was NOT a recovery IDR keyframe",
                frame.index
            );
            if let Err(err) = &frame.exposed_check {
                bail!("recovery IDR frame {} did not restore live desktop: {err}", frame.index);
            }
            recovery_idr_index = Some(frame.index);
            recovered_frames += 1;
        } else {
            if let Err(err) = &frame.exposed_check {
                bail!("post-recovery frame {} regressed from live desktop: {err}", frame.index);
            }
            recovered_frames += 1;
        }
    }
    let recovery_idr_index = recovery_idr_index.context("stream never recovered from curtain after lifting it")?;

    Ok(CurtainLifecycleOutcome {
        in_flight_frames: in_flight,
        curtain_idr_index: first_curtain.index,
        curtain_frames: curtain_slice.len(),
        curtain_pframes,
        recovery_idr_index,
        recovered_frames,
    })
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
    /// Every decoded frame must satisfy [`assert_spotlight_masked_output`] for `spotlight`.
    Spotlight { spotlight: PixelBox, edge_pad: u32 },
    /// Transition mode while intentionally lifting an output-wide shield (for example moving a
    /// denied window to a hidden workspace): queued frames must still satisfy
    /// [`assert_opaque_masked_output`], and once the workspace change lands, frames must match the
    /// full unmasked fiducial grid (`160/160` cells) without intermediate partial leaks or
    /// regressions.
    OpaqueOrFullFiducial { allowed_label_boxes: Vec<PixelBox>, pattern: Pattern, tolerance: u8, saw_fiducial: bool },
    /// Reverse transition mode while re-engaging an output-wide shield (for example bringing an
    /// unowned decoy back onto a Sway workspace under App Lens): pre-move frames must match the
    /// full unmasked fiducial grid (`160/160` cells) and are only accepted while
    /// `fiducial_cutoff_at` is unset or `decoded.first_rtp_at <= cutoff`; once the shield engages
    /// (or once `first_rtp_at > cutoff`), every frame must strictly satisfy
    /// [`assert_opaque_masked_output`] without partial leaks, delayed shielding, or regressions.
    FullFiducialToOpaque {
        allowed_label_boxes: Vec<PixelBox>,
        pattern: Pattern,
        tolerance: u8,
        saw_opaque: bool,
        fiducial_cutoff_at: Option<Instant>,
    },
}

/// Reusable per-frame privacy guard wired into [`crate::mock::MockPeer::inspecting_frames`].
/// Tracks how many frames were inspected so callers can fail on missing video evidence as well
/// as on any individual frame violation.
#[derive(Clone)]
pub struct ProtectedVideoGuard {
    allowed_dims: Arc<Mutex<Vec<(u32, u32)>>>,
    checked_frames: Arc<AtomicUsize>,
    checked_keyframes: Arc<AtomicUsize>,
    checked_opaque_frames: Arc<AtomicUsize>,
    last_frame_rtp_at: Arc<Mutex<Option<Instant>>>,
    opaque_mask_mode: Arc<Mutex<Option<OpaqueMaskMode>>>,
}

impl ProtectedVideoGuard {
    pub fn new(expected_dims: (u32, u32)) -> Self {
        Self {
            allowed_dims: Arc::new(Mutex::new(vec![expected_dims])),
            checked_frames: Arc::new(AtomicUsize::new(0)),
            checked_keyframes: Arc::new(AtomicUsize::new(0)),
            checked_opaque_frames: Arc::new(AtomicUsize::new(0)),
            last_frame_rtp_at: Arc::new(Mutex::new(None)),
            opaque_mask_mode: Arc::new(Mutex::new(None)),
        }
    }

    /// Updates the set of allowed decoded dimensions (for example during an App Lens resize).
    pub fn set_allowed_dims(&self, dims: Vec<(u32, u32)>) {
        *self.allowed_dims.lock().unwrap_or_else(|e| e.into_inner()) = dims;
    }

    /// Tightens the guard to a single expected decoded `(width, height)`.
    pub fn set_expected_dims(&self, dims: (u32, u32)) {
        self.set_allowed_dims(vec![dims]);
    }

    /// Enables or disables strict per-frame full-output opaque mask enforcement on every decoded
    /// frame (for example while Sway's output-wide `unowned_popup` shield or a curtain is active).
    pub fn set_opaque_mask_boxes(&self, boxes: Option<Vec<PixelBox>>) {
        self.set_opaque_mask_mode(boxes.map(OpaqueMaskMode::Strict));
    }

    /// Sets the per-frame opaque mask enforcement mode (strict, spotlight, transition to full fiducial, or off).
    pub fn set_opaque_mask_mode(&self, mode: Option<OpaqueMaskMode>) {
        *self.opaque_mask_mode.lock().unwrap_or_else(|e| e.into_inner()) = mode;
    }

    /// Sets the RTP arrival cutoff on an active [`OpaqueMaskMode::FullFiducialToOpaque`] transition
    /// (preserving `saw_opaque`). Any frame transmitted after `cutoff` (`first_rtp_at > cutoff`)
    /// must already be opaque-shielded and may not remain an unmasked fiducial frame.
    pub fn set_reshield_cutoff(&self, cutoff: Instant) {
        let mut guard = self.opaque_mask_mode.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(OpaqueMaskMode::FullFiducialToOpaque { fiducial_cutoff_at, .. }) = guard.as_mut() {
            *fiducial_cutoff_at = Some(cutoff);
        }
    }

    pub fn inspector(&self) -> VideoFrameInspector {
        let allowed_dims = Arc::clone(&self.allowed_dims);
        let checked_frames = Arc::clone(&self.checked_frames);
        let checked_keyframes = Arc::clone(&self.checked_keyframes);
        let checked_opaque_frames = Arc::clone(&self.checked_opaque_frames);
        let last_frame_rtp_at = Arc::clone(&self.last_frame_rtp_at);
        let opaque_mask_mode = Arc::clone(&self.opaque_mask_mode);
        Arc::new(move |decoded: &DecodedVideoFrame<'_>| {
            checked_frames.fetch_add(1, Ordering::AcqRel);
            *last_frame_rtp_at.lock().unwrap_or_else(|e| e.into_inner()) = Some(decoded.first_rtp_at);
            if decoded.is_idr {
                checked_keyframes.fetch_add(1, Ordering::AcqRel);
            }
            let dims = allowed_dims.lock().unwrap_or_else(|e| e.into_inner()).clone();
            assert_frame_dimensions_in(decoded, &dims)?;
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
                Some(OpaqueMaskMode::Spotlight { spotlight, edge_pad }) => {
                    checked_opaque_frames.fetch_add(1, Ordering::AcqRel);
                    assert_spotlight_masked_output(decoded.rgb, *spotlight, *edge_pad).with_context(frame_ctx)?;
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
                Some(OpaqueMaskMode::FullFiducialToOpaque {
                    allowed_label_boxes,
                    pattern,
                    tolerance,
                    saw_opaque,
                    fiducial_cutoff_at,
                }) => {
                    if *saw_opaque {
                        checked_opaque_frames.fetch_add(1, Ordering::AcqRel);
                        assert_opaque_masked_output(decoded.rgb, allowed_label_boxes).with_context(frame_ctx)?;
                    } else if assert_opaque_masked_output(decoded.rgb, allowed_label_boxes).is_ok() {
                        *saw_opaque = true;
                        checked_opaque_frames.fetch_add(1, Ordering::AcqRel);
                    } else if fiducial_cutoff_at.is_none_or(|cutoff| decoded.first_rtp_at <= cutoff)
                        && assert_full_fiducial_cells(decoded.rgb, pattern, *tolerance).is_ok()
                    {
                        // Frame transmitted before the unowned window became visible on the workspace.
                    } else if let Some(cutoff) = *fiducial_cutoff_at
                        && decoded.first_rtp_at > cutoff
                    {
                        let opaque_err = assert_opaque_masked_output(decoded.rgb, allowed_label_boxes).unwrap_err();
                        anyhow::bail!(
                            "{}: frame transmitted +{:?} after decoy became visible was not opaque-shielded ({opaque_err})",
                            frame_ctx(),
                            decoded.first_rtp_at.saturating_duration_since(cutoff),
                        );
                    } else {
                        let fiducial_err = assert_full_fiducial_cells(decoded.rgb, pattern, *tolerance).unwrap_err();
                        let opaque_err = assert_opaque_masked_output(decoded.rgb, allowed_label_boxes).unwrap_err();
                        anyhow::bail!(
                            "{}: reshield transition frame was neither a full fiducial grid ({fiducial_err}) nor a valid opaque mask ({opaque_err})",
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

    /// Monotonic `first_rtp_at` timestamp of the most recently inspected decoded frame, if any.
    pub fn last_frame_rtp_at(&self) -> Option<Instant> {
        *self.last_frame_rtp_at.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Verifies that the peer's video track drained completely through OpenH264 with zero
    /// depacketizing, decoding, or frame-check errors, at least `min_frames` decoded frames,
    /// at least one IDR keyframe, and every decoded frame inspected by this guard.
    pub fn verify_drained(&self, seen: &PeerObservation, min_frames: usize) -> Result<usize> {
        let final_dims = {
            let dims = self.allowed_dims.lock().unwrap_or_else(|e| e.into_inner());
            ensure!(dims.len() == 1, "verify_drained expects a single expected dimension, found {:?}", *dims);
            dims[0]
        };
        self.verify_drained_final_dims(seen, min_frames, final_dims)
    }

    /// Like [`Self::verify_drained`], verifying the final decoded dimensions after dynamic
    /// dimension changes (such as an App Lens resize).
    pub fn verify_drained_final_dims(
        &self,
        seen: &PeerObservation,
        min_frames: usize,
        final_dims: (u32, u32),
    ) -> Result<usize> {
        let frames = assert_video_drained_clean(seen, min_frames, final_dims)?;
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
        let view = DecodedVideoFrame {
            index: 1,
            is_idr: true,
            first_rtp_at: Instant::now(),
            width,
            height,
            mean_luma: 0.0,
            rgb: &rgb,
            yuv: &picture,
        };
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
                first_rtp_at: Instant::now(),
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

        let check_rgba_at = |rgba: &[u8], first_rtp_at: Instant| -> Result<()> {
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
                first_rtp_at,
                width: w,
                height: h,
                mean_luma: 0.0,
                rgb: &rgb,
                yuv: &picture,
            };
            inspector(&view)
        };
        let check_rgba = |rgba: &[u8]| -> Result<()> { check_rgba_at(rgba, Instant::now()) };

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

        // Reverse transition (`FullFiducialToOpaque`) must accept clean fiducial before cutoff,
        // reject any partial non-magenta frame during transition, reject a full-fiducial frame
        // transmitted AFTER `fiducial_cutoff_at`, and reject regressing back to unshielded
        // fiducial once opaque.
        let cutoff = Instant::now();
        guard.set_opaque_mask_mode(Some(OpaqueMaskMode::FullFiducialToOpaque {
            allowed_label_boxes: vec![label_box],
            pattern: Pattern::new(w as u32, h as u32).unwrap(),
            tolerance: 32,
            saw_opaque: false,
            fiducial_cutoff_at: None,
        }));
        check_rgba_at(&fiducial, cutoff).unwrap();
        assert!(check_rgba_at(&partial_leak, cutoff).is_err());
        assert!(check_rgba_at(&off_center_partial, cutoff).is_err());
        guard.set_reshield_cutoff(cutoff);
        // Pre-cutoff fiducial frame is still accepted; post-cutoff fiducial frame fails!
        check_rgba_at(&fiducial, cutoff).unwrap();
        assert!(check_rgba_at(&fiducial, cutoff + std::time::Duration::from_millis(1)).is_err());
        check_rgba_at(&black, cutoff + std::time::Duration::from_millis(2)).unwrap();
        check_rgba_at(&black, cutoff + std::time::Duration::from_millis(3)).unwrap();
        assert!(check_rgba_at(&fiducial, cutoff).is_err());
        assert!(check_rgba_at(&partial_leak, cutoff + std::time::Duration::from_millis(4)).is_err());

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

    #[test]
    fn spotlight_masked_output_passes_clean_quadrant_and_rejects_exterior_leaks() {
        for (fw, fh) in [(1280u32, 720u32), (640u32, 360u32)] {
            let mut rgba = fiducial_rgba(fw, fh);
            // Mirror `MaskGeometry::spotlight` inward rounding by masking everything outside
            // `[0..fw/2 - 2, 0..fh/2 - 2]`.
            let (sx1, sy1) = (fw / 2 - 2, fh / 2 - 2);
            for y in 0..fh {
                for x in 0..fw {
                    if x >= sx1 || y >= sy1 {
                        let i = (y * fw + x) as usize * 4;
                        rgba[i..i + 4].copy_from_slice(&[0, 0, 0, 255]);
                    }
                }
            }
            let spotlight = PixelBox::new(0, 0, fw / 2, fh / 2);
            let encode_decode = |buf: &[u8]| -> Frame {
                let mut encoder =
                    Encoder::with_api_config(OpenH264API::from_source(), EncoderConfig::new().skip_frames(false))
                        .unwrap();
                let mut yuv = YUVBuffer::new(fw as usize, fh as usize);
                yuv.read_rgb(RgbaSliceU8::new(buf, (fw as usize, fh as usize)));
                let bitstream = encoder.encode(&yuv).unwrap().to_vec();
                let mut decoder = Decoder::new().unwrap();
                let picture = decoder.decode(&bitstream).unwrap().expect("decoded picture");
                Frame::from_yuv(&picture)
            };

            let clean = encode_decode(&rgba);
            assert_spotlight_masked_output(&clean, spotlight, 2).unwrap();

            // A small bright white patch outside the quadrant must fail immediately.
            let mut leaked_bright = rgba.clone();
            for y in (fh / 2 + 20)..(fh / 2 + 28) {
                for x in (fw / 2 + 20)..(fw / 2 + 28) {
                    let i = (y * fw + x) as usize * 4;
                    leaked_bright[i..i + 4].copy_from_slice(&[220, 220, 220, 255]);
                }
            }
            assert!(assert_spotlight_masked_output(&encode_decode(&leaked_bright), spotlight, 2).is_err());

            // A small colored patch outside the quadrant must also fail.
            let mut leaked_color = rgba;
            for y in 16..24 {
                for x in (fw / 2 + 30)..(fw / 2 + 38) {
                    let i = (y * fw + x) as usize * 4;
                    leaked_color[i..i + 4].copy_from_slice(&[0, 180, 0, 255]);
                }
            }
            assert!(assert_spotlight_masked_output(&encode_decode(&leaked_color), spotlight, 2).is_err());
        }
    }

    #[test]
    fn region_masked_opaque_enforces_neutral_dark_fill_inside_box() {
        let (w, h) = (320u32, 180u32);
        let region = PixelBox::new(40, 30, 180, 120);
        let mut pixels = vec![Rgb::WHITE; (w * h) as usize];
        for y in region.y0..region.y1 {
            for x in region.x0..region.x1 {
                pixels[(y * w + x) as usize] = Rgb::BLACK;
            }
        }
        let label_box = centered_label_box(region, (w, h), "[REDACTED]".len(), 2, 4).unwrap();
        for y in label_box.y0 + 4..label_box.y1 - 4 {
            for x in label_box.x0 + 4..label_box.x1 - 4 {
                pixels[(y * w + x) as usize] = Rgb::new(0xE6, 0xE6, 0xE6);
            }
        }
        assert_region_masked_opaque(&Frame::new(w, h, pixels.clone()).unwrap(), region, &[label_box]).unwrap();

        let mut leaked = pixels;
        leaked[((region.y0 + 2) * w + region.x0 + 2) as usize] = Rgb::new(200, 200, 200);
        assert!(assert_region_masked_opaque(&Frame::new(w, h, leaked).unwrap(), region, &[label_box]).is_err());
    }

    #[test]
    fn verify_live_mask_transition_enforces_independent_boundary_idr_and_inflight_limits() {
        use std::time::Duration;

        let t0 = Instant::now();
        let make_frame = |index: usize, is_idr: bool, ms: u64, rgb: usize, yuv: usize| LiveTransitionFrame {
            index,
            is_idr,
            first_rtp_at: t0 + Duration::from_millis(ms),
            width: 1280,
            height: 720,
            magenta: MagentaReport { rgb_pixels: rgb, yuv_samples: yuv, ..MagentaReport::default() },
            protected_check: Ok(()),
            exposed_check: Ok(()),
        };
        let boundary = LiveMaskBoundary {
            frame_before_activate: 2,
            before_activate_at: t0 + Duration::from_millis(260),
            max_in_flight: 1,
            periodic_idr_index: 9,
            min_positive_rgb: 5_000,
            min_positive_yuv: 1_000,
            min_post_pframes: 4,
        };

        // 0 in-flight frames: frame 3 is forced clean IDR, frames 4..=7 are clean P-frames.
        let clean_0 = vec![
            make_frame(1, true, 0, 50_000, 12_000),
            make_frame(2, false, 250, 50_000, 12_000),
            make_frame(3, true, 500, 0, 0),
            make_frame(4, false, 750, 0, 0),
            make_frame(5, false, 1000, 0, 0),
            make_frame(6, false, 1250, 0, 0),
            make_frame(7, false, 1500, 0, 0),
        ];
        let out = verify_live_mask_transition(&clean_0, boundary).unwrap();
        assert_eq!(
            out,
            LiveMaskTransitionOutcome { in_flight_frames: 0, forced_idr_index: 3, post_pframes: 4, total_frames: 7 }
        );

        // 1 legitimate in-flight pre-mask P-frame whose first RTP packet ALREADY arrived before
        // `armed_at` (258ms <= 260ms), then frame 4 is forced clean IDR.
        let clean_1 = vec![
            make_frame(1, true, 0, 50_000, 12_000),
            make_frame(2, false, 250, 50_000, 12_000),
            make_frame(3, false, 258, 50_000, 12_000),
            make_frame(4, true, 508, 0, 0),
            make_frame(5, false, 758, 0, 0),
            make_frame(6, false, 1008, 0, 0),
            make_frame(7, false, 1258, 0, 0),
            make_frame(8, false, 1508, 0, 0),
        ];
        let out1 = verify_live_mask_transition(&clean_1, boundary).unwrap();
        assert_eq!(out1.in_flight_frames, 1);
        assert_eq!(out1.forced_idr_index, 4);

        // Bug: unmasked P-frame whose first RTP packet arrives AFTER `before_activate_at` (even by 1 ms!)
        // MUST fail immediately (cannot masquerade as in-flight).
        let mut post_trigger_leak = clean_1.clone();
        post_trigger_leak[2].first_rtp_at = boundary.before_activate_at + Duration::from_millis(1);
        assert!(verify_live_mask_transition(&post_trigger_leak, boundary).is_err());

        // Bug: 2 dirty frames after pre-activation boundary exceeds max_in_flight=1 -> must fail!
        let too_many_dirty = vec![
            make_frame(1, true, 0, 50_000, 12_000),
            make_frame(2, false, 250, 50_000, 12_000),
            make_frame(3, false, 255, 50_000, 12_000),
            make_frame(4, false, 258, 50_000, 12_000),
            make_frame(5, true, 508, 0, 0),
            make_frame(6, false, 758, 0, 0),
            make_frame(7, false, 1008, 0, 0),
            make_frame(8, false, 1258, 0, 0),
            make_frame(9, false, 1508, 0, 0),
        ];
        assert!(verify_live_mask_transition(&too_many_dirty, boundary).is_err());

        // Bug: missing forced IDR (frame 3 is clean P-frame instead of IDR) -> must fail!
        let mut missing_idr = clean_0.clone();
        missing_idr[2].is_idr = false;
        assert!(verify_live_mask_transition(&missing_idr, boundary).is_err());

        // Bug: partial chroma bleed on frame 3 (not full unmasked magenta) -> must NOT be skipped as in-flight!
        let mut partial_bleed = clean_1.clone();
        partial_bleed[2].magenta.rgb_pixels = 0;
        partial_bleed[2].magenta.yuv_samples = 12;
        assert!(verify_live_mask_transition(&partial_bleed, boundary).is_err());

        // Bug: P-frame after forced IDR leaks 1 YUV chroma sample -> must fail!
        let mut pframe_bleed = clean_0.clone();
        pframe_bleed[4].magenta.yuv_samples = 1;
        assert!(verify_live_mask_transition(&pframe_bleed, boundary).is_err());

        // Bug: forced IDR coincides with periodic IDR index -> must fail!
        let periodic_boundary = LiveMaskBoundary { periodic_idr_index: 3, ..boundary };
        assert!(verify_live_mask_transition(&clean_0, periodic_boundary).is_err());
    }

    #[test]
    fn verify_curtain_lifecycle_enforces_blanking_idr_and_recovery() {
        use std::time::Duration;

        let t0 = Instant::now();
        let make = |index: usize, is_idr: bool, ms: u64, rgb: usize, yuv: usize, curtained: bool, live: bool| {
            LiveTransitionFrame {
                index,
                is_idr,
                first_rtp_at: t0 + Duration::from_millis(ms),
                width: 1280,
                height: 720,
                magenta: MagentaReport { rgb_pixels: rgb, yuv_samples: yuv, ..MagentaReport::default() },
                protected_check: if curtained { Ok(()) } else { Err("not blanked".into()) },
                exposed_check: if live { Ok(()) } else { Err("not live".into()) },
            }
        };
        let boundary = CurtainLifecycleBoundary {
            frame_before_curtain_on: 2,
            before_curtain_at: t0 + Duration::from_millis(260),
            frame_before_curtain_off: 7,
            periodic_idr_index: 9,
            max_in_flight: 1,
            min_positive_rgb: 5_000,
            min_positive_yuv: 1_000,
            min_curtain_pframes: 3,
        };

        let good = vec![
            make(1, true, 0, 50_000, 12_000, false, true),
            make(2, false, 250, 50_000, 12_000, false, true),
            make(3, true, 500, 0, 0, true, false),
            make(4, false, 750, 0, 0, true, false),
            make(5, false, 1000, 0, 0, true, false),
            make(6, false, 1250, 0, 0, true, false),
            make(7, false, 1500, 0, 0, true, false),
            make(8, true, 1750, 50_000, 12_000, false, true),
            make(9, false, 2000, 50_000, 12_000, false, true),
        ];
        let out = verify_curtain_lifecycle(&good, boundary).unwrap();
        assert_eq!(out.curtain_idr_index, 3);
        assert_eq!(out.curtain_pframes, 4);
        assert_eq!(out.recovery_idr_index, 8);
        assert_eq!(out.recovered_frames, 2);

        // Post-trigger unblanked frame (first_rtp_at > before_curtain_at) must fail!
        let mut post_trigger_leak = vec![
            make(1, true, 0, 50_000, 12_000, false, true),
            make(2, false, 250, 50_000, 12_000, false, true),
            make(3, false, 261, 50_000, 12_000, false, true),
            make(4, true, 511, 0, 0, true, false),
            make(5, false, 761, 0, 0, true, false),
            make(6, false, 1011, 0, 0, true, false),
            make(7, false, 1261, 0, 0, true, false),
            make(8, true, 1511, 50_000, 12_000, false, true),
            make(9, false, 1761, 50_000, 12_000, false, true),
        ];
        let off_boundary = CurtainLifecycleBoundary { frame_before_curtain_off: 7, ..boundary };
        assert!(verify_curtain_lifecycle(&post_trigger_leak, off_boundary).is_err());

        // In-flight unblanked frame whose first RTP arrived <= before_curtain_at passes.
        post_trigger_leak[2].first_rtp_at = boundary.before_curtain_at;
        let out_inflight = verify_curtain_lifecycle(&post_trigger_leak, off_boundary).unwrap();
        assert_eq!(out_inflight.in_flight_frames, 1);
        assert_eq!(out_inflight.curtain_idr_index, 4);

        // Forced curtain IDR coinciding with periodic IDR index must fail.
        let periodic_curtain = CurtainLifecycleBoundary { periodic_idr_index: 3, ..boundary };
        assert!(verify_curtain_lifecycle(&good, periodic_curtain).is_err());

        // Non-IDR curtain frame must fail.
        let mut bad_curtain_idr = good.clone();
        bad_curtain_idr[2].is_idr = false;
        assert!(verify_curtain_lifecycle(&bad_curtain_idr, boundary).is_err());

        // Leaked frame during curtain must fail.
        let mut leaked_mid_curtain = good.clone();
        leaked_mid_curtain[4].protected_check = Err("leaked white".into());
        assert!(verify_curtain_lifecycle(&leaked_mid_curtain, boundary).is_err());

        // Non-IDR recovery frame must fail.
        let mut bad_recovery_idr = good;
        bad_recovery_idr[7].is_idr = false;
        assert!(verify_curtain_lifecycle(&bad_recovery_idr, boundary).is_err());
    }
}
