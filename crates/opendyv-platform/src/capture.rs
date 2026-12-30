use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use bytes::Bytes;
use openh264::encoder::{
    BitRate, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, Level, Profile, RateControlMode,
    SpsPpsStrategy, UsageType, VuiConfig,
};
use openh264::formats::{RgbaSliceU8, YUVBuffer};

use std::sync::Arc;

use crate::PlatformError;
use crate::desktop::{DesktopAccess, SessionDesktop};
use crate::display::{DisplayCoordinateSpace, DisplayDiscovery, DisplayInfo, PictureSize};
use crate::ghost::GhostPreview;
use crate::lens::{Lens, LensError, LensPause, LensSlot, LensStep, LensTarget, LensTransform};
use crate::overlay::{Annotations, OverlayArea, OverlayLink, OverlayState};
use crate::privacy::{
    DesktopRect, FrameDecision, FramePlan, LensFrame, MaskStage, PrivacyMaskProvider, Unavailable, staleness_limit,
};
use crate::window_tracking::{CaptureSpan, WindowRect};

#[cfg(target_os = "linux")]
pub(crate) mod screencopy;
#[cfg(target_os = "linux")]
mod wayland_pipewire;

const MIN_ENCODED_DIM: u32 = 16;
const OPENH264_MAX_LONG_EDGE: u32 = 3840;
const OPENH264_MAX_SHORT_EDGE: u32 = 2160;
/// ITU-T H.264 Table A-1 / Annex A.3.1 Level 3.1 limits, matching Skydive's SDP `profile-level-id=42e01f`.
const H264_LEVEL_3_1_MAX_MACROBLOCKS: u64 = 3_600;
const H264_LEVEL_3_1_MAX_MBPS: u64 = 108_000;
/// `PicWidthInMbs^2 <= MaxFS * 8` and `PicHeightInMbs^2 <= MaxFS * 8` (`floor(sqrt(3600 * 8)) = 169` MBs = 2704 px).
const H264_LEVEL_3_1_MAX_AXIS_PX: u32 = 169 * 16;
const MIN_TARGET_BITRATE_BPS: u32 = 250_000;
const MAX_TARGET_BITRATE_BPS: u32 = 8_000_000;
const CLOSED_WINDOW_CHECKS: Duration = Duration::from_secs(1);

#[derive(Debug, Clone)]
pub struct EncodedVideoFrame {
    pub annex_b: Bytes,
    pub width: u32,
    pub height: u32,
    pub is_keyframe: bool,
    pub captured_at: Instant,
    pub duration: Duration,
    /// The privacy protection epoch this frame enforced, 0 without a mask provider.
    pub protect_epoch: u64,
    /// The failed mask source this frame was curtained for, `None` when every source it needed held.
    pub fail_closed: Option<Unavailable>,
}

/// Selects which display `H264ScreenCapturer` captures.
#[derive(Debug, Clone, Default, PartialEq)]
pub enum CaptureTarget {
    /// Capture the primary display reported by display discovery.
    #[default]
    Primary,
    /// Capture the 0-based index in `list_displays_detailed().displays`.
    Index(usize),
    /// Capture the display with the given backend `DisplayInfo::id`.
    Id(u32),
    /// Capture the display matching a previously discovered `DisplayInfo` by stable identity.
    Display(DisplayInfo),
}

/// What `H264ScreenCapturer` streams of its display: the whole monitor, or one window the user
/// picks in the XDG Desktop Portal's chooser on a Wayland session whose portal can capture windows.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CaptureSource {
    #[default]
    Monitor,
    PortalWindow,
}

/// Source and encoded pixel dimensions for an active `H264ScreenCapturer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CaptureGeometry {
    pub source_width: u32,
    pub source_height: u32,
    pub encoded_width: u32,
    pub encoded_height: u32,
}

/// Basic profile and level header fields parsed from an H.264 SPS NAL unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct H264SpsInfo {
    pub profile_idc: u8,
    pub constraint_flags: u8,
    pub level_idc: u8,
}

impl H264SpsInfo {
    /// Returns `true` when this SPS matches Constrained Baseline profile (`profile_idc == 66`,
    /// `constraint_set1_flag == 1`) at or below Level 3.1 (`level_idc <= 31`), compatible with
    /// Skydive's advertised SDP `profile-level-id=42e01f`.
    pub const fn is_compatible_with_42e01f(&self) -> bool {
        self.profile_idc == 66 && (self.constraint_flags & 0x40) != 0 && self.level_idc <= 31
    }
}

/// Summary of NAL unit types observed in one Annex-B H.264 access unit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AnnexBFrameInfo {
    pub has_sps: bool,
    pub has_pps: bool,
    pub has_idr: bool,
    pub sps: Option<H264SpsInfo>,
}

/// PipeWire stream producer/consumer identifiers observed by the Wayland capture backend for
/// integration verification (`opendyv-lab-smoke`).
#[doc(hidden)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PipeWireStreamIdentity {
    pub producer_node_id: u32,
    pub producer_serial: Option<String>,
    pub consumer_node_id: Option<u32>,
}

#[derive(Debug)]
struct CapturedFrame {
    width: usize,
    height: usize,
    rgba: Vec<u8>,
    updated_display: Option<DisplayInfo>,
    generation: u64,
}

#[cfg(not(target_os = "windows"))]
trait CaptureBackend: Send {
    fn backend_name(&self) -> &'static str;
    fn capture_rgba(&mut self, _cancel: Option<&AtomicBool>) -> Result<CapturedFrame, PlatformError>;
    fn stop(&mut self);
    fn set_desktop(&mut self, _desktop: SessionDesktop) {}
    fn source_frames_received(&self) -> Option<u64> {
        None
    }
    /// When the source delivered the pixels of the last capture, for sources that hand back a
    /// retained frame; `None` means the pixels were read during the capture.
    fn frame_received_at(&self) -> Option<Instant> {
        None
    }
    /// Whether the retained frame of the last capture was still the newest buffer the source had
    /// delivered when the capture read it: false when a newer buffer was dropped or is still being
    /// decoded.
    fn retained_frame_is_newest(&self) -> bool {
        false
    }
    fn teardown_verified(&self) -> Option<bool> {
        None
    }
    fn pipewire_stream_identity(&self) -> Option<PipeWireStreamIdentity> {
        None
    }
}

#[cfg(target_os = "windows")]
trait CaptureBackend {
    fn backend_name(&self) -> &'static str;
    fn capture_rgba(&mut self, _cancel: Option<&AtomicBool>) -> Result<CapturedFrame, PlatformError>;
    fn stop(&mut self);
    fn set_desktop(&mut self, _desktop: SessionDesktop) {}
    /// Whether the next captures have to hold layered windows, such as the desktop overlay.
    fn include_layered_windows(&mut self, _include: bool) {}
    fn source_frames_received(&self) -> Option<u64> {
        None
    }
    /// When the source delivered the pixels of the last capture, for sources that hand back a
    /// retained frame; `None` means the pixels were read during the capture.
    fn frame_received_at(&self) -> Option<Instant> {
        None
    }
    /// Whether the retained frame of the last capture was still the newest buffer the source had
    /// delivered when the capture read it: false when a newer buffer was dropped or is still being
    /// decoded.
    fn retained_frame_is_newest(&self) -> bool {
        false
    }
    fn teardown_verified(&self) -> Option<bool> {
        None
    }
    fn pipewire_stream_identity(&self) -> Option<PipeWireStreamIdentity> {
        None
    }
}

/// The source pixels an App Lens shows: a `width` by `height` block at `(x, y)` in the source
/// frame, which may run past its edges, and the desktop `area` those pixels cover. The lens
/// rectangle rounds inward to whole source pixels, so `area` lies inside it.
#[derive(Debug, Clone, Copy, PartialEq)]
struct LensCrop {
    x: i64,
    y: i64,
    width: usize,
    height: usize,
    area: DesktopRect,
}

impl LensCrop {
    /// The crop of desktop `rect` from a `source`-sized frame of `display`, or `None` when it
    /// holds no whole source pixel.
    fn new(rect: WindowRect, display: &DisplayInfo, (source_w, source_h): (u32, u32)) -> Option<Self> {
        if display.width == 0 || display.height == 0 || rect.is_empty() {
            return None;
        }
        let scale_x = f64::from(source_w) / f64::from(display.width);
        let scale_y = f64::from(source_h) / f64::from(display.height);
        let source = |at: i64, origin: i32, scale: f64| (at - i64::from(origin)) as f64 * scale;
        let (left, right) = (i64::from(rect.x), i64::from(rect.x) + i64::from(rect.width));
        let (top, bottom) = (i64::from(rect.y), i64::from(rect.y) + i64::from(rect.height));
        let (x0, x1) = (source(left, display.x, scale_x).ceil(), source(right, display.x, scale_x).floor());
        let (y0, y1) = (source(top, display.y, scale_y).ceil(), source(bottom, display.y, scale_y).floor());
        if x1 <= x0 || y1 <= y0 {
            return None;
        }
        let desktop = |at: f64, origin: i32, scale: f64| f64::from(origin) + at / scale;
        Some(Self {
            x: x0 as i64,
            y: y0 as i64,
            width: (x1 - x0) as usize,
            height: (y1 - y0) as usize,
            area: DesktopRect::from_edges(
                desktop(x0, display.x, scale_x),
                desktop(y0, display.y, scale_y),
                desktop(x1, display.x, scale_x),
                desktop(y1, display.y, scale_y),
            ),
        })
    }

    /// Where the crop lies in a `source`-sized frame, as fractions of its size, which is where
    /// the desktop overlay window over the same display draws the lens's annotations.
    fn overlay_area(&self, (source_w, source_h): (u32, u32)) -> OverlayArea {
        let fraction = |at: f64, extent: u32| at / f64::from(extent.max(1));
        OverlayArea {
            x: fraction(self.x as f64, source_w),
            y: fraction(self.y as f64, source_h),
            width: fraction(self.width as f64, source_w),
            height: fraction(self.height as f64, source_h),
        }
    }

    /// Copies the crop out of a `width` by `height` RGBA frame. Where it runs past the frame's
    /// edges it is black.
    fn cut(&self, rgba: &[u8], width: usize, height: usize) -> Vec<u8> {
        let mut out = [0, 0, 0, 255].repeat(self.width * self.height);
        let left = self.x.clamp(0, width as i64);
        let right = (self.x + self.width as i64).clamp(0, width as i64);
        if left >= right {
            return out;
        }
        let (from, to) = (left as usize, right as usize);
        let column = (left - self.x) as usize;
        for row in 0..self.height {
            let Some(source_row) = usize::try_from(self.y + row as i64).ok().filter(|&y| y < height) else { continue };
            let source = (source_row * width + from) * 4..(source_row * width + to) * 4;
            let start = (row * self.width + column) * 4;
            out[start..start + source.len()].copy_from_slice(&rgba[source]);
        }
        out
    }

    fn geometry(&self, (encoded_w, encoded_h): (usize, usize)) -> CaptureGeometry {
        CaptureGeometry {
            source_width: self.width as u32,
            source_height: self.height as u32,
            encoded_width: encoded_w as u32,
            encoded_height: encoded_h as u32,
        }
    }
}

/// What one frame shows: the display, a lens and its crop, a portal window stream through its
/// unanchored lens, or a lens that shows nothing.
enum LensView<'a> {
    Off,
    Paused(Option<LensPause>),
    Shown(&'a Lens, LensTransform, LensCrop),
    Unanchored(&'a Lens),
}

struct OpenedBackend {
    backend: Box<dyn CaptureBackend>,
    display: DisplayInfo,
    coordinate_space: DisplayCoordinateSpace,
    initial_source_size: (u32, u32),
}

/// Cross-platform screen capturer + OpenH264 Annex-B encoder.
///
/// Captures frames through a platform-specific backend (XDG Desktop Portal `ScreenCast` + PipeWire
/// on Linux Wayland, direct bounded X11 XShm/GetImage on Linux X11, `xcap` on Windows/macOS),
/// resamples RGBA with a separable bilinear/triangle filter, converts to I420 YUV, and encodes
/// Constrained-Baseline-compatible Level 3.1 H.264 Annex-B for Skydive's `"screen"` WebRTC track.
pub struct H264ScreenCapturer {
    backend: Option<Box<dyn CaptureBackend>>,
    backend_name: &'static str,
    display: DisplayInfo,
    coordinate_space: DisplayCoordinateSpace,
    encoder: Encoder,
    yuv_buf: YUVBuffer,
    max_width: u32,
    source_width: u32,
    source_height: u32,
    target_width: usize,
    target_height: usize,
    fps: u32,
    frame_index: u64,
    frames_since_reinit: u64,
    encoded_generation: Option<u64>,
    session_desktop: SessionDesktop,
    desktop_paused: bool,
    encoded_desktop_generation: Option<u64>,
    keyframe_interval: u64,
    last_source_frames_received: Option<u64>,
    teardown_verified: Option<bool>,
    pipewire_identity: Option<PipeWireStreamIdentity>,
    annotations: Option<Annotations>,
    composited_revision: u64,
    desktop: Option<OverlayLink>,
    desktop_showed: bool,
    closed_window_left: bool,
    closed_window_checks: Option<Instant>,
    closed_window_until: Option<Instant>,
    privacy: Option<MaskStage>,
    preview: Option<GhostPreview>,
    lens: Option<Arc<LensSlot>>,
    encoded_lens: Option<u64>,
    source: CaptureSource,
}

impl H264ScreenCapturer {
    /// Opens capture on the primary display with the given maximum encoded width and frame rate.
    pub fn open_primary(max_width: u32, fps: u32) -> Result<Self, PlatformError> {
        Self::open_primary_cancellable(max_width, fps, None)
    }

    /// Opens capture on the primary display, observing `cancel` so interactive portal prompts
    /// (such as the Wayland ScreenCast chooser) can be interrupted promptly on shutdown.
    pub fn open_primary_cancellable(
        max_width: u32,
        fps: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Self, PlatformError> {
        let opened = open_platform_backend_cancellable(&CaptureTarget::Primary, cancel)?;
        Self::from_opened(opened, max_width, fps)
    }

    /// Opens capture on the display selected by `target`.
    pub fn open_monitor(target: CaptureTarget, max_width: u32, fps: u32) -> Result<Self, PlatformError> {
        let opened = open_platform_backend_cancellable(&target, None)?;
        Self::from_opened(opened, max_width, fps)
    }

    /// Opens capture bound strictly to a previously discovered `DisplayInfo`, requiring both
    /// stable identity and exact geometry and scale agreement so capture stays 1:1 aligned
    /// with an already-initialized input executor.
    pub fn open_display(display: &DisplayInfo, max_width: u32, fps: u32) -> Result<Self, PlatformError> {
        Self::open_display_cancellable(display, max_width, fps, None)
    }

    /// Opens capture bound strictly to `display`, observing `cancel` so interactive portal
    /// prompts can be interrupted promptly on shutdown.
    pub fn open_display_cancellable(
        display: &DisplayInfo,
        max_width: u32,
        fps: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Self, PlatformError> {
        let opened = open_platform_backend_cancellable(&CaptureTarget::Display(display.clone()), cancel)?;
        if !crate::same_session_display(display, &opened.display) {
            let mut backend = opened.backend;
            backend.stop();
            return Err(PlatformError::Capture("display layout changed before capture opened".into()));
        }
        Self::from_opened(opened, max_width, fps)
    }

    /// Opens capture of one window the user picks in the XDG Desktop Portal's chooser, on a
    /// Wayland session whose portal advertises window capture, as GNOME and KDE do. `target` is
    /// the display the session binds input to. A portal without window capture fails here, before
    /// any chooser shows. The portal never says where the window lies on the desktop, so the
    /// stream goes out only through an unanchored App Lens: [`Self::set_lens`] must hand the
    /// capturer the lens slot of the session's input executor, which refuses every input command
    /// but `release` with `lens_unanchored`, and capture fails until it does.
    pub fn open_portal_window_cancellable(
        target: CaptureTarget,
        max_width: u32,
        fps: u32,
        cancel: Option<&AtomicBool>,
    ) -> Result<Self, PlatformError> {
        let opened = open_portal_window_backend(&target, cancel)?;
        let mut capturer = Self::from_opened(opened, max_width, fps)?;
        capturer.source = CaptureSource::PortalWindow;
        Ok(capturer)
    }

    #[cfg(target_os = "linux")]
    #[doc(hidden)]
    pub fn open_primary_without_shm(max_width: u32, fps: u32) -> Result<Self, PlatformError> {
        let opened = linux::open_linux_backend_with_shm(&CaptureTarget::Primary, false, None)?;
        Self::from_opened(opened, max_width, fps)
    }

    fn from_opened(opened: OpenedBackend, max_width: u32, fps: u32) -> Result<Self, PlatformError> {
        let fps = fps.max(1);
        let keyframe_interval = u64::from(fps) * 2;
        let (src_w, src_h) = opened.initial_source_size;
        let (target_width, target_height) = compute_encoded_dimensions(src_w, src_h, max_width, fps)?;
        let encoder = build_encoder(target_width as u32, target_height as u32, fps, keyframe_interval)?;
        let yuv_buf = YUVBuffer::new(target_width, target_height);
        let backend_name = opened.backend.backend_name();
        let pipewire_identity = opened.backend.pipewire_stream_identity();

        Ok(Self {
            backend: Some(opened.backend),
            backend_name,
            display: opened.display,
            coordinate_space: opened.coordinate_space,
            encoder,
            yuv_buf,
            max_width,
            source_width: src_w,
            source_height: src_h,
            target_width,
            target_height,
            fps,
            frame_index: 0,
            frames_since_reinit: 0,
            encoded_generation: None,
            session_desktop: SessionDesktop::for_current_session(),
            desktop_paused: false,
            encoded_desktop_generation: None,
            keyframe_interval,
            last_source_frames_received: None,
            teardown_verified: None,
            pipewire_identity,
            annotations: None,
            composited_revision: 0,
            desktop: None,
            desktop_showed: false,
            closed_window_left: false,
            closed_window_checks: None,
            closed_window_until: None,
            privacy: None,
            preview: None,
            lens: None,
            encoded_lens: None,
            source: CaptureSource::Monitor,
        })
    }

    /// Draws the drawings in `overlay` into every frame this capturer encodes from now on.
    pub fn set_annotations(&mut self, overlay: Arc<OverlayState>) {
        self.annotations = Some(Annotations::new(overlay));
        self.composited_revision = 0;
    }

    /// Leaves the drawings out of encoded frames while `link`'s window shows them on the
    /// captured display, so they reach the video once, and tells it the picture size.
    /// A portal window capture keeps no link: the window stream never holds the overlay window,
    /// so its frames always carry the drawings.
    pub fn set_desktop_overlay(&mut self, link: OverlayLink) {
        if self.source == CaptureSource::PortalWindow {
            tracing::info!("A portal window capture draws the annotations into its frames, never on the desktop");
            return;
        }
        if let Some(stage) = &self.privacy {
            stage.set_desktop_overlay(Some(link.clone()));
        }
        self.desktop = Some(link);
        self.closed_window_left = false;
        self.closed_window_checks = None;
    }

    /// After the desktop window closed or hid with drawings on screen, frames can hold them until
    /// the source delivers one taken after the window went: the first frame without their opaque
    /// pixels. The checks end after `CLOSED_WINDOW_CHECKS` even so, because a desktop that happens
    /// to match those pixels would otherwise keep every drawing out of the video.
    fn shows_closed_window(&mut self, rgba: &[u8], width: usize, height: usize) -> bool {
        let until = self.desktop.as_ref().and_then(OverlayLink::shown_until);
        if until != self.closed_window_until {
            self.closed_window_until = until;
            self.closed_window_left = false;
            self.closed_window_checks = None;
        }
        if self.closed_window_left || until.is_none() {
            return false;
        }
        if self.closed_window_checks.get_or_insert_with(Instant::now).elapsed() > CLOSED_WINDOW_CHECKS {
            self.closed_window_left = true;
            return false;
        }
        let Some(annotations) = &mut self.annotations else { return false };
        let picture = (self.target_width, self.target_height);
        match annotations.shown_in(rgba, width, height, picture) {
            Some(true) => true,
            Some(false) => {
                self.closed_window_left = true;
                false
            }
            None => false,
        }
    }

    /// Masks every frame this capturer encodes from now on with `provider`'s policy and sources.
    pub fn set_privacy(&mut self, provider: Arc<PrivacyMaskProvider>) {
        provider.mark_video_enabled();
        self.set_desktop(provider.desktop().clone());
        if let Some(link) = &self.desktop {
            provider.set_desktop_overlay(Some(link.clone()));
        }
        self.privacy = Some(MaskStage::new(provider));
    }

    /// Binds this capturer (and its active backend) to `desktop` so desktop switches pause capture
    /// and discard uncertain frames consistently across capture, input, and privacy.
    pub fn set_desktop(&mut self, desktop: SessionDesktop) {
        if let Some(backend) = self.backend.as_mut() {
            backend.set_desktop(desktop.clone());
        }
        self.session_desktop = desktop;
    }

    /// Returns the shared session desktop monitor used by this capturer.
    pub fn desktop(&self) -> &SessionDesktop {
        &self.session_desktop
    }

    /// Publishes post-redaction RGBA frames to `preview` (after App Lens cropping and privacy
    /// masking or curtain painting, and before local annotation compositing so launcher previews
    /// never leak masked pixels or double-draw annotations).
    pub fn set_preview(&mut self, preview: GhostPreview) {
        self.preview = Some(preview);
    }

    /// Streams the App Lens in `lens` from now on: while it shows its target, each frame is the
    /// lens rectangle cropped from the source, encoded at the lens's encoded size, with every
    /// window the lens does not show masked. A paused lens, or one whose window snapshot is
    /// missing, stale or without positions, streams curtain frames and never the whole display.
    /// Before each capture the lens follows its target in the window tracker's latest snapshot:
    /// it reshapes when the target moves or resizes, pauses when the target hides, closes or
    /// leaves the display, and shows it again once it is back, each change with a new revision
    /// and an IDR frame. A lens needs [`Self::set_privacy`]: without a mask stage, capture fails
    /// while one is set.
    ///
    /// A portal window capture instead points the lens at its window at once, unanchored, and
    /// keeps it there: each frame is the whole window stream, and the lens never shows the
    /// display. Its frames carry no placed mask, so while a rule masks a place on the desktop, as
    /// a window rule, region, spotlight, password or secret shield, or an excluded workspace or
    /// display does, they are curtain frames.
    pub fn set_lens(&mut self, lens: Arc<LensSlot>) {
        if self.source == CaptureSource::PortalWindow {
            let encoded = PictureSize { width: self.target_width as u32, height: self.target_height as u32 };
            if let Err(err) = lens.show_portal_window(encoded) {
                tracing::warn!("Portal window lens could not be shown: {err}");
            }
        }
        self.lens = Some(lens);
    }

    /// What this capturer streams of its display.
    pub fn source(&self) -> CaptureSource {
        self.source
    }

    /// Keeps the lens of a portal window capture on its window at `encoded`, unanchored, unless
    /// another caller paused it.
    fn hold_portal_lens(&self, encoded: PictureSize) -> Result<(), PlatformError> {
        let slot = self.lens.as_ref().ok_or_else(|| {
            PlatformError::Capture("a portal window capture needs an App Lens, which refuses its input".into())
        })?;
        if self.privacy.is_none() {
            return Err(PlatformError::Capture("an App Lens needs a privacy mask stage".into()));
        }
        let current = slot.load();
        let held = current.as_deref().is_some_and(|lens| {
            *lens.target() == LensTarget::PortalWindow
                && (lens.is_paused() || (lens.is_unanchored() && lens.encoded() == Some(encoded)))
        });
        if held {
            return Ok(());
        }
        match slot.unanchored_from(current.as_deref().map(Lens::revision), encoded) {
            Ok(lens) => {
                tracing::info!(
                    "Portal window lens streams {}x{}, watch-only (revision {})",
                    encoded.width,
                    encoded.height,
                    lens.revision()
                );
                Ok(())
            }
            Err(LensError::Superseded) => Ok(()),
            Err(err) => Err(PlatformError::Capture(format!("portal window lens could not follow its window: {err}"))),
        }
    }

    /// The encoded size for a lens on desktop `rect`: [`compute_encoded_dimensions`] on its crop of
    /// the latest source frame, which [`LensSlot::show`] and [`LensSlot::reshape`] take.
    pub fn lens_frame_size(&self, rect: WindowRect) -> Result<PictureSize, PlatformError> {
        self.lens_size(rect, (self.source_width, self.source_height))
    }

    /// Computes an encodable lens frame size for desktop `rect` on `display` at `max_width` and
    /// `fps` when activating an App Lens from the launcher.
    pub fn lens_encoded_dimensions(
        rect: WindowRect,
        display: &DisplayInfo,
        max_width: u32,
        fps: u32,
    ) -> Result<PictureSize, PlatformError> {
        let source = (display.width.max(2), display.height.max(2));
        let crop = LensCrop::new(rect, display, source)
            .ok_or_else(|| PlatformError::Capture(format!("App Lens rectangle {rect:?} holds no source pixel")))?;
        let (width, height) = compute_encoded_dimensions(crop.width as u32, crop.height as u32, max_width, fps)?;
        Ok(PictureSize { width: width as u32, height: height as u32 })
    }

    fn lens_size(&self, rect: WindowRect, source: (u32, u32)) -> Result<PictureSize, PlatformError> {
        let crop = LensCrop::new(rect, &self.display, source)
            .ok_or_else(|| PlatformError::Capture(format!("App Lens rectangle {rect:?} holds no source pixel")))?;
        let (width, height) =
            compute_encoded_dimensions(crop.width as u32, crop.height as u32, self.max_width, self.fps)?;
        Ok(PictureSize { width: width as u32, height: height as u32 })
    }

    /// Moves the lens to where the window tracker's latest snapshot shows its target on the
    /// display, for `source`-sized frames, or pauses it when the target cannot be shown. A lens
    /// another caller changes meanwhile keeps that change.
    fn follow_lens(&self, source: (u32, u32)) {
        if self.source == CaptureSource::PortalWindow {
            return;
        }
        let (Some(slot), Some(stage)) = (&self.lens, &self.privacy) else { return };
        if slot.in_transition() {
            return;
        }
        let (Some(lens), Some(windows)) = (slot.load(), stage.windows()) else { return };
        let display = WindowRect::from(&self.display);
        let wanted = match lens.follow(&windows.load(), display, Instant::now(), staleness_limit(self.fps)) {
            LensStep::Keep => return,
            LensStep::Pause(reason) => Err(reason),
            LensStep::Show(rect) => self.lens_size(rect, source).map(|encoded| (rect, encoded)).map_err(|err| {
                tracing::warn!("App Lens target {rect:?} cannot be streamed ({err}); pausing the lens");
                LensPause::OffDisplay
            }),
        };
        let seen = Some(lens.revision());
        let changed = match wanted {
            Ok((rect, encoded)) if lens.transform().is_some_and(|t| (t.rect(), t.encoded()) == (rect, encoded)) => {
                return;
            }
            Ok((rect, encoded)) => slot.reshape_from(seen, rect, encoded),
            Err(reason) if lens.pause_reason() == Some(reason) => return,
            Err(reason) => slot.pause_from(seen, reason),
        };
        match changed {
            Ok(next) => match next.transform() {
                Some(transform) => tracing::info!(
                    "App Lens follows its target to {:?}, encoded {}x{} (revision {})",
                    transform.rect(),
                    transform.encoded().width,
                    transform.encoded().height,
                    next.revision()
                ),
                None => tracing::info!(
                    "App Lens paused: {} (revision {})",
                    next.pause_reason().map_or("no reason", LensPause::caption),
                    next.revision()
                ),
            },
            Err(LensError::Superseded) => {}
            Err(err) => tracing::warn!("App Lens could not follow its target: {err}"),
        }
    }

    /// The crop a shown lens takes from a `source`-sized frame, or `None` when the lens rectangle
    /// holds no source pixel or its encoded size is not one this encoder can stream.
    fn lens_crop(&self, transform: &LensTransform, source: (u32, u32)) -> Option<LensCrop> {
        let encoded = transform.encoded();
        let encodable = compute_encoded_dimensions(encoded.width, encoded.height, self.max_width, self.fps).ok()
            == Some((encoded.width as usize, encoded.height as usize));
        if !encodable {
            tracing::warn!(
                "App Lens frame {}x{} is not an encodable H.264 size; streaming curtain frames",
                encoded.width,
                encoded.height
            );
            return None;
        }
        LensCrop::new(transform.rect(), &self.display, source)
    }

    /// Returns the name of the active capture backend (e.g. `"wayland-pipewire"`, `"x11-shm"`,
    /// `"x11-getimage"`, `"xcap"`).
    pub fn backend_name(&self) -> &'static str {
        self.backend.as_deref().map_or(self.backend_name, CaptureBackend::backend_name)
    }

    /// Returns the currently configured encoded H.264 `(width, height)`.
    pub fn dimensions(&self) -> (u32, u32) {
        (self.target_width as u32, self.target_height as u32)
    }

    /// Returns metadata for the effective display rectangle being captured.
    pub fn display(&self) -> &DisplayInfo {
        &self.display
    }

    /// Returns the coordinate space of `self.display()`.
    pub fn coordinate_space(&self) -> DisplayCoordinateSpace {
        self.coordinate_space
    }

    /// Returns the latest source pixel geometry alongside the encoded H.264 dimensions.
    pub fn geometry(&self) -> CaptureGeometry {
        CaptureGeometry {
            source_width: self.source_width,
            source_height: self.source_height,
            encoded_width: self.target_width as u32,
            encoded_height: self.target_height as u32,
        }
    }

    /// Maps pixel coordinates from an encoded frame produced by this capturer into absolute
    /// desktop coordinates matching `self.display()`'s native coordinate space. While an App Lens
    /// shows its target, the frame is the lens's and the point maps through its transform.
    pub fn resolve_encoded_point(&self, frame_x: f64, frame_y: f64) -> (i32, i32) {
        let lens = self.lens.as_ref().and_then(|slot| slot.load());
        if let Some(transform) = lens.as_deref().and_then(Lens::transform) {
            let encoded = transform.encoded();
            let x = frame_x.clamp(0.0, f64::from(encoded.width));
            let y = frame_y.clamp(0.0, f64::from(encoded.height));
            if let Some(point) = transform.desktop_pixel(x, y) {
                return point;
            }
        }
        self.display.resolve_frame_point(frame_x, frame_y, self.target_width as u32, self.target_height as u32)
    }

    /// Returns `true` after `stop()` has released the underlying capture backend.
    pub fn is_stopped(&self) -> bool {
        self.backend.is_none()
    }

    /// Deterministically stops and releases the underlying capture backend. Safe to call repeatedly.
    pub fn stop(&mut self) {
        if let Some(mut backend) = self.backend.take() {
            self.backend_name = backend.backend_name();
            self.last_source_frames_received = backend.source_frames_received();
            self.pipewire_identity = backend.pipewire_stream_identity().or_else(|| self.pipewire_identity.take());
            backend.stop();
            self.teardown_verified = backend.teardown_verified();
        }
    }

    #[doc(hidden)]
    pub fn source_frames_received(&self) -> Option<u64> {
        self.backend.as_deref().and_then(CaptureBackend::source_frames_received).or(self.last_source_frames_received)
    }

    #[doc(hidden)]
    pub fn teardown_verified(&self) -> Option<bool> {
        self.backend.as_deref().and_then(CaptureBackend::teardown_verified).or(self.teardown_verified)
    }

    #[doc(hidden)]
    pub fn pipewire_stream_identity(&self) -> Option<PipeWireStreamIdentity> {
        self.backend
            .as_deref()
            .and_then(CaptureBackend::pipewire_stream_identity)
            .or_else(|| self.pipewire_identity.clone())
    }

    /// Captures one frame from the active backend, reconciles geometry/scaling, and encodes it to
    /// H.264 Annex-B.
    pub fn capture_and_encode(&mut self) -> Result<EncodedVideoFrame, PlatformError> {
        self.capture_and_encode_cancellable(None)
    }

    pub fn request_keyframe(&mut self) {
        self.encoder.force_intra_frame();
        self.frames_since_reinit = 0;
    }

    pub fn capture_and_encode_cancellable(
        &mut self,
        cancel: Option<&AtomicBool>,
    ) -> Result<EncodedVideoFrame, PlatformError> {
        let before_desktop = self.session_desktop.poll();
        if before_desktop.access == DesktopAccess::SwitchedAway {
            self.desktop_paused = true;
            return Err(PlatformError::DesktopPaused);
        }
        self.follow_lens((self.source_width, self.source_height));
        if let Some(stage) = &mut self.privacy {
            stage.before_capture(&self.display, self.fps);
        }
        let captured_at = Instant::now();
        let showed_before = self.desktop.as_ref().is_some_and(OverlayLink::shows_annotations);
        let capture_res = {
            let backend = self
                .backend
                .as_mut()
                .ok_or_else(|| PlatformError::Capture("screen capture has been stopped".into()))?;
            #[cfg(target_os = "windows")]
            backend.include_layered_windows(self.desktop.as_ref().is_some_and(OverlayLink::needs_capture));
            let frame = backend.capture_rgba(cancel);
            let returned = Instant::now();
            self.backend_name = backend.backend_name();
            frame.map(|frame| (frame, backend.frame_received_at(), backend.retained_frame_is_newest(), returned))
        };
        let after_capture_desktop = self.session_desktop.poll();
        if after_capture_desktop.access == DesktopAccess::SwitchedAway
            || after_capture_desktop.generation != before_desktop.generation
            || matches!(capture_res, Err(PlatformError::DesktopPaused))
        {
            self.desktop_paused = true;
            return Err(PlatformError::DesktopPaused);
        }
        let (mut frame, received, newest, returned) = capture_res?;
        if received.zip(before_desktop.resumed_at).is_some_and(|(at, resumed)| at < resumed) {
            self.desktop_paused = true;
            return Err(PlatformError::DesktopPaused);
        }
        let span = received.map_or(CaptureSpan { from: captured_at, until: returned }, CaptureSpan::at);

        validate_rgba_frame(frame.width, frame.height, &frame.rgba)?;
        let src_w = u32::try_from(frame.width)
            .map_err(|_| PlatformError::Capture(format!("frame width {} exceeds u32::MAX", frame.width)))?;
        let src_h = u32::try_from(frame.height)
            .map_err(|_| PlatformError::Capture(format!("frame height {} exceeds u32::MAX", frame.height)))?;

        if let Some(updated_display) = frame.updated_display.take() {
            self.display = updated_display;
        }

        let window_size = match self.source {
            CaptureSource::Monitor => None,
            CaptureSource::PortalWindow => {
                let (width, height) = compute_encoded_dimensions(src_w, src_h, self.max_width, self.fps)?;
                let encoded = PictureSize { width: width as u32, height: height as u32 };
                self.hold_portal_lens(encoded)?;
                Some(encoded)
            }
        };
        let in_transition = self.lens.as_ref().is_some_and(|slot| slot.in_transition());
        let lens = self.lens.as_ref().and_then(|slot| slot.load());
        if (lens.is_some() || in_transition) && self.privacy.is_none() {
            return Err(PlatformError::Capture("an App Lens needs a privacy mask stage".into()));
        }
        let view = if in_transition {
            LensView::Paused(None)
        } else {
            match (lens.as_deref(), window_size) {
                (Some(lens), Some(encoded))
                    if *lens.target() == LensTarget::PortalWindow
                        && lens.is_unanchored()
                        && lens.encoded() == Some(encoded) =>
                {
                    LensView::Unanchored(lens)
                }
                (lens, Some(_)) => LensView::Paused(lens.and_then(Lens::pause_reason)),
                (None, None) => LensView::Off,
                (Some(lens), None) if lens.is_unanchored() => LensView::Paused(None),
                (Some(lens), None) => match lens
                    .transform()
                    .and_then(|&transform| self.lens_crop(&transform, (src_w, src_h)).map(|crop| (transform, crop)))
                {
                    Some((transform, crop)) => LensView::Shown(lens, transform, crop),
                    None => LensView::Paused(lens.pause_reason()),
                },
            }
        };
        let (new_target_w, new_target_h) = match &view {
            LensView::Off | LensView::Unanchored(_) => {
                compute_encoded_dimensions(src_w, src_h, self.max_width, self.fps)?
            }
            LensView::Paused(_) => (self.target_width, self.target_height),
            LensView::Shown(_, transform, _) => {
                let encoded = transform.encoded();
                (encoded.width as usize, encoded.height as usize)
            }
        };
        self.source_width = src_w;
        self.source_height = src_h;
        if let LensView::Shown(_, _, crop) = &view {
            frame.rgba = crop.cut(&frame.rgba, frame.width, frame.height);
            (frame.width, frame.height) = (crop.width, crop.height);
        }

        if (new_target_w, new_target_h) != (self.target_width, self.target_height) {
            tracing::info!(
                "Capture target dimensions changed from {}x{} to {}x{} (source {}x{}); reconfiguring H.264 encoder",
                self.target_width,
                self.target_height,
                new_target_w,
                new_target_h,
                src_w,
                src_h,
            );
            self.encoder = build_encoder(new_target_w as u32, new_target_h as u32, self.fps, self.keyframe_interval)?;
            self.yuv_buf = YUVBuffer::new(new_target_w, new_target_h);
            self.target_width = new_target_w;
            self.target_height = new_target_h;
            self.frames_since_reinit = 0;
        } else if self.encoded_generation.is_some_and(|previous| previous != frame.generation) {
            self.request_keyframe();
        }
        if self.desktop_paused
            || self.encoded_desktop_generation.is_some_and(|previous| previous != before_desktop.generation)
        {
            self.request_keyframe();
        }
        let lens_revision = lens.as_deref().map(Lens::revision);
        if self.frame_index > 0 && lens_revision != self.encoded_lens {
            self.request_keyframe();
        }

        let desktop = self.desktop.as_ref().is_some_and(|link| {
            link.set_picture(PictureSize { width: self.target_width as u32, height: self.target_height as u32 });
            match &view {
                LensView::Off => link.set_area(None),
                LensView::Shown(_, _, crop) => link.set_area(Some(crop.overlay_area((src_w, src_h)))),
                LensView::Paused(_) if cfg!(windows) => link.set_area(Some(OverlayArea::NOWHERE)),
                LensView::Paused(_) | LensView::Unanchored(_) => {}
            }
            let stale = received.zip(link.shown_until()).is_some_and(|(received, until)| received <= until);
            link.shows_annotations() || showed_before || stale
        }) || self.shows_closed_window(&frame.rgba, frame.width, frame.height);
        if desktop != self.desktop_showed {
            self.desktop_showed = desktop;
            if desktop {
                tracing::info!("The desktop overlay window drew the annotations, so frames are encoded as captured");
            } else {
                tracing::info!("Drawing the annotations into encoded frames");
            }
        }

        let target = (self.target_width, self.target_height);
        let (area, geometry, lens_frame) = match &view {
            LensView::Off => (DesktopRect::from(&self.display), self.geometry(), LensFrame::Off),
            LensView::Paused(reason) => (DesktopRect::from(&self.display), self.geometry(), LensFrame::Paused(*reason)),
            LensView::Unanchored(lens) => {
                (DesktopRect::from(&self.display), self.geometry(), LensFrame::Unanchored(lens))
            }
            LensView::Shown(lens, transform, crop) => {
                (crop.area, crop.geometry(target), LensFrame::Shown(lens, transform.rect()))
            }
        };
        let decision = match self.privacy.as_mut() {
            Some(stage) => match stage.prepare(
                &self.display,
                area,
                geometry,
                lens_frame,
                self.lens.as_deref(),
                self.fps,
                span,
                received.filter(|_| newest).map(|_| captured_at),
                cancel,
            ) {
                Ok(decision) => decision,
                Err(PlatformError::DesktopPaused) => {
                    self.desktop_paused = true;
                    return Err(PlatformError::DesktopPaused);
                }
                Err(err) => return Err(err),
            },
            None => FrameDecision::UNMASKED,
        };
        let before_emit_desktop = self.session_desktop.poll();
        if before_emit_desktop.access == DesktopAccess::SwitchedAway
            || before_emit_desktop.generation != before_desktop.generation
        {
            self.desktop_paused = true;
            return Err(PlatformError::DesktopPaused);
        }
        if decision.keyframe {
            self.request_keyframe();
        }

        let observe_preview = self.preview.as_ref().is_some_and(GhostPreview::is_observed);
        let paint_annotations = !desktop && self.annotations.as_mut().is_some_and(Annotations::has_drawables);
        let mut scaled;
        let mut composited_revision: Option<(u64, Option<Instant>, u64)> = None;
        let rgba_slice: &[u8] = match (self.privacy.as_mut(), decision.plan) {
            (Some(stage), FramePlan::Curtain) => {
                let curtain = stage.curtain_frame()?;
                if observe_preview && let Some(preview) = &self.preview {
                    preview.publish(self.target_width as u32, self.target_height as u32, curtain);
                }
                curtain
            }
            (mut stage, FramePlan::Clear) | (mut stage @ Some(_), FramePlan::Mask) => {
                if observe_preview && let Some(preview) = &self.preview {
                    match (stage.as_mut(), decision.plan) {
                        (_, FramePlan::Clear) => {
                            preview.publish(frame.width as u32, frame.height as u32, &frame.rgba);
                        }
                        (Some(stage), FramePlan::Mask) if paint_annotations => {
                            let mut preview_rgba =
                                if frame.width == self.target_width && frame.height == self.target_height {
                                    frame.rgba.clone()
                                } else {
                                    resample_rgba_triangle(
                                        &frame.rgba,
                                        frame.width,
                                        frame.height,
                                        self.target_width,
                                        self.target_height,
                                    )?
                                };
                            stage.paint(&mut preview_rgba)?;
                            preview.publish(self.target_width as u32, self.target_height as u32, &preview_rgba);
                        }
                        _ => {}
                    }
                }
                if paint_annotations && let Some(annotations) = &mut self.annotations {
                    let paint_start = Instant::now();
                    annotations.paint(
                        &mut frame.rgba,
                        frame.width,
                        frame.height,
                        (self.target_width, self.target_height),
                    );
                    let revision = annotations.revision();
                    if revision > self.composited_revision {
                        composited_revision =
                            Some((revision, annotations.updated_at(), paint_start.elapsed().as_millis() as u64));
                    }
                }
                let rgba = if frame.width == self.target_width && frame.height == self.target_height {
                    &mut frame.rgba
                } else {
                    scaled = resample_rgba_triangle(
                        &frame.rgba,
                        frame.width,
                        frame.height,
                        self.target_width,
                        self.target_height,
                    )?;
                    &mut scaled
                };
                if let (Some(stage), FramePlan::Mask) = (stage, decision.plan) {
                    stage.paint(rgba)?;
                    if observe_preview
                        && !paint_annotations
                        && let Some(preview) = &self.preview
                    {
                        preview.publish(self.target_width as u32, self.target_height as u32, rgba);
                    }
                }
                rgba.as_slice()
            }
            (None, _) => return Err(PlatformError::Capture("privacy mask plan has no mask stage".into())),
        };

        self.yuv_buf.read_rgba8(RgbaSliceU8::new(rgba_slice, (self.target_width, self.target_height)));

        // Frame 0 after encoder creation/reinit naturally initializes the encoder as an IDR with
        // SPS/PPS. Force subsequent IDR keyframes on the exact keyframe_interval cadence.
        if self.frames_since_reinit > 0 && self.frames_since_reinit.is_multiple_of(self.keyframe_interval) {
            self.encoder.force_intra_frame();
        }

        let bitstream = self.encoder.encode(&self.yuv_buf).map_err(|e| PlatformError::Encode(e.to_string()))?;
        let frame_type = bitstream.frame_type();
        let bytes = bitstream.to_vec();
        if bytes.is_empty() || matches!(frame_type, FrameType::Invalid | FrameType::Skip) {
            return Err(PlatformError::Encode(format!(
                "OpenH264 produced no decodable frame (type={frame_type:?}, bytes={})",
                bytes.len()
            )));
        }

        let is_keyframe = matches!(frame_type, FrameType::IDR | FrameType::I);
        let final_desktop = self.session_desktop.poll();
        if final_desktop.access == DesktopAccess::SwitchedAway || final_desktop.generation != before_desktop.generation
        {
            self.desktop_paused = true;
            return Err(PlatformError::DesktopPaused);
        }
        if let Some((revision, updated_at, paint_ms)) = composited_revision {
            self.composited_revision = revision;
            let revision_to_encode_ms = updated_at.map(|at| at.elapsed().as_millis() as u64);
            tracing::debug!(
                target: "opendyv_platform::overlay",
                event = "overlay_composited",
                revision,
                revision_to_encode_ms,
                paint_ms,
                "Composited overlay revision into encoded video frame (local encode; does not prove remote receipt)"
            );
        }
        if let Some(stage) = self.privacy.as_mut() {
            stage.commit(decision.epoch);
        }
        self.desktop_paused = false;
        self.encoded_desktop_generation = Some(before_desktop.generation);
        self.encoded_generation = Some(frame.generation);
        self.encoded_lens = (decision.plan != FramePlan::Curtain).then_some(lens_revision).flatten();
        self.frame_index += 1;
        self.frames_since_reinit += 1;

        Ok(EncodedVideoFrame {
            annex_b: Bytes::from(bytes),
            width: self.target_width as u32,
            height: self.target_height as u32,
            is_keyframe,
            captured_at,
            duration: Duration::from_secs_f64(1.0 / f64::from(self.fps)),
            protect_epoch: decision.epoch,
            fail_closed: self.privacy.as_ref().and_then(MaskStage::fail_closed),
        })
    }
}

impl Drop for H264ScreenCapturer {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(any(test, feature = "test-support"))]
struct ScriptedFrames {
    frames: std::collections::VecDeque<Vec<u8>>,
    size: (usize, usize),
}

#[cfg(any(test, feature = "test-support"))]
impl CaptureBackend for ScriptedFrames {
    fn backend_name(&self) -> &'static str {
        "scripted"
    }

    fn capture_rgba(&mut self, _cancel: Option<&AtomicBool>) -> Result<CapturedFrame, PlatformError> {
        let rgba = self.frames.pop_front().ok_or_else(|| PlatformError::Capture("no scripted frame is left".into()))?;
        let (width, height) = self.size;
        Ok(CapturedFrame { width, height, rgba, updated_display: None, generation: 0 })
    }

    fn stop(&mut self) {
        self.frames.clear();
    }
}

#[cfg(any(test, feature = "test-support"))]
struct ScriptedSource {
    source: Box<dyn FnMut() -> Result<Vec<u8>, PlatformError> + Send>,
    size: (usize, usize),
}

#[cfg(any(test, feature = "test-support"))]
impl CaptureBackend for ScriptedSource {
    fn backend_name(&self) -> &'static str {
        "scripted"
    }

    fn capture_rgba(&mut self, _cancel: Option<&AtomicBool>) -> Result<CapturedFrame, PlatformError> {
        let rgba = (self.source)()?;
        let (width, height) = self.size;
        Ok(CapturedFrame { width, height, rgba, updated_display: None, generation: 0 })
    }

    fn stop(&mut self) {}
}

#[cfg(any(test, feature = "test-support"))]
impl H264ScreenCapturer {
    /// Encodes `frames`, RGBA images the size of `display`, one per capture.
    pub fn from_rgba_frames(
        display: DisplayInfo,
        frames: Vec<Vec<u8>>,
        max_width: u32,
        fps: u32,
    ) -> Result<Self, PlatformError> {
        let size = (display.width, display.height);
        let backend = ScriptedFrames { frames: frames.into(), size: (size.0 as usize, size.1 as usize) };
        let opened = OpenedBackend {
            backend: Box::new(backend),
            display,
            coordinate_space: DisplayCoordinateSpace::Physical,
            initial_source_size: size,
        };
        Self::from_opened(opened, max_width, fps)
    }

    /// Encodes frames produced on demand by `source` (an RGBA image the size of `display` or an
    /// injected capture error), for cross-platform tests covering desktop switches and failures.
    pub fn from_rgba_source(
        display: DisplayInfo,
        max_width: u32,
        fps: u32,
        source: impl FnMut() -> Result<Vec<u8>, PlatformError> + Send + 'static,
    ) -> Result<Self, PlatformError> {
        let size = (display.width, display.height);
        let backend = ScriptedSource { source: Box::new(source), size: (size.0 as usize, size.1 as usize) };
        let opened = OpenedBackend {
            backend: Box::new(backend),
            display,
            coordinate_space: DisplayCoordinateSpace::Physical,
            initial_source_size: size,
        };
        Self::from_opened(opened, max_width, fps)
    }
}

/// Parses the first SPS NAL unit from an Annex-B H.264 bitstream.
pub fn parse_annex_b_sps(annex_b: &[u8]) -> Option<H264SpsInfo> {
    inspect_annex_b_frame(annex_b).sps
}

/// Inspects an Annex-B H.264 access unit for SPS, PPS, and IDR NAL units.
pub fn inspect_annex_b_frame(annex_b: &[u8]) -> AnnexBFrameInfo {
    let mut info = AnnexBFrameInfo { has_sps: false, has_pps: false, has_idr: false, sps: None };
    for nal in iter_annex_b_nalus(annex_b) {
        match nal[0] & 0x1f {
            5 => info.has_idr = true,
            7 => {
                info.has_sps = true;
                if info.sps.is_none() && nal.len() >= 4 {
                    info.sps = Some(H264SpsInfo { profile_idc: nal[1], constraint_flags: nal[2], level_idc: nal[3] });
                }
            }
            8 => info.has_pps = true,
            _ => {}
        }
    }
    info
}

fn iter_annex_b_nalus(data: &[u8]) -> Vec<&[u8]> {
    let mut starts = Vec::new();
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 {
            if data[i + 2] == 1 {
                starts.push((i, i + 3));
                i += 3;
                continue;
            }
            if i + 3 < data.len() && data[i + 2] == 0 && data[i + 3] == 1 {
                starts.push((i, i + 4));
                i += 4;
                continue;
            }
        }
        i += 1;
    }

    let mut nalus = Vec::with_capacity(starts.len());
    for idx in 0..starts.len() {
        let payload_start = starts[idx].1;
        let payload_end = starts.get(idx + 1).map_or(data.len(), |&(next_start, _)| next_start);
        if payload_start < payload_end {
            nalus.push(&data[payload_start..payload_end]);
        }
    }
    nalus
}

fn resolve_capture_target(discovery: &DisplayDiscovery, target: &CaptureTarget) -> Result<DisplayInfo, PlatformError> {
    if discovery.displays.is_empty() {
        return Err(PlatformError::NoDisplay);
    }
    match target {
        CaptureTarget::Primary => discovery.primary_display(),
        CaptureTarget::Index(idx) => discovery.displays.get(*idx).cloned().ok_or_else(|| {
            PlatformError::Capture(format!(
                "monitor index {idx} out of range ({} display(s) available)",
                discovery.displays.len()
            ))
        }),
        CaptureTarget::Id(id) => {
            let matches: Vec<&DisplayInfo> = discovery.displays.iter().filter(|d| d.id == *id).collect();
            match matches.as_slice() {
                [only] => Ok((*only).clone()),
                [] => Err(PlatformError::Capture(format!("monitor id {id} not found"))),
                _ => Err(PlatformError::Capture(format!(
                    "ambiguous monitor id {id}: matched {} active displays",
                    matches.len()
                ))),
            }
        }
        CaptureTarget::Display(wanted) => discovery.bound_output(wanted).cloned().ok_or_else(|| {
            PlatformError::Capture(format!(
                "display {:?} (id={}) is missing or has ambiguous identity",
                wanted.name, wanted.id
            ))
        }),
    }
}

/// Computes even H.264 YUV420 target dimensions (`>= 16`) preserving source aspect ratio while
/// respecting `max_width` (0 disables width capping) and staying within H.264 Level 3.1
/// (`profile-level-id=42e01f`: MaxFS <= 3,600 macroblocks, MaxMBPS <= 108,000 macroblocks/s)
/// and OpenH264's encoder bounds.
fn compute_encoded_dimensions(
    src_w: u32,
    src_h: u32,
    max_width: u32,
    fps: u32,
) -> Result<(usize, usize), PlatformError> {
    if src_w == 0 || src_h == 0 {
        return Err(PlatformError::Capture(format!("invalid zero source frame dimensions {src_w}x{src_h}")));
    }

    let mut scale = 1.0_f64;
    let width_cap = if max_width > 0 {
        let cap = (max_width.max(MIN_ENCODED_DIM)) & !1;
        if src_w > cap {
            scale = scale.min(f64::from(cap) / f64::from(src_w));
        }
        Some(cap)
    } else {
        None
    };

    let (limit_w, limit_h) = if src_w >= src_h {
        (
            OPENH264_MAX_LONG_EDGE.min(H264_LEVEL_3_1_MAX_AXIS_PX),
            OPENH264_MAX_SHORT_EDGE.min(H264_LEVEL_3_1_MAX_AXIS_PX),
        )
    } else {
        (
            OPENH264_MAX_SHORT_EDGE.min(H264_LEVEL_3_1_MAX_AXIS_PX),
            OPENH264_MAX_LONG_EDGE.min(H264_LEVEL_3_1_MAX_AXIS_PX),
        )
    };
    if f64::from(src_w) * scale > f64::from(limit_w) {
        scale = scale.min(f64::from(limit_w) / f64::from(src_w));
    }
    if f64::from(src_h) * scale > f64::from(limit_h) {
        scale = scale.min(f64::from(limit_h) / f64::from(src_h));
    }

    let max_even_w = width_cap.map_or(limit_w, |cap| cap.min(limit_w));
    let mut target_w = round_even_clamped(f64::from(src_w) * scale, MIN_ENCODED_DIM, max_even_w);
    let mut target_h = round_even_clamped(f64::from(src_h) * scale, MIN_ENCODED_DIM, limit_h);

    // Enforce H.264 Level 3.1 macroblock and macroblocks-per-second budgets so the encoded stream
    // never exceeds Skydive's negotiated SDP `profile-level-id=42e01f`.
    let max_mbs = H264_LEVEL_3_1_MAX_MACROBLOCKS.min(H264_LEVEL_3_1_MAX_MBPS / u64::from(fps.max(1))).max(1);
    let macroblocks = |w: u32, h: u32| u64::from(w.div_ceil(16)).saturating_mul(u64::from(h.div_ceil(16)));

    if macroblocks(target_w, target_h) > max_mbs {
        let max_pixels = (max_mbs as f64) * 256.0;
        let cur_pixels = f64::from(target_w) * f64::from(target_h);
        let ratio = (max_pixels / cur_pixels).sqrt().min(1.0);
        scale *= ratio;
        target_w = round_even_clamped(f64::from(src_w) * scale, MIN_ENCODED_DIM, max_even_w);
        target_h = round_even_clamped(f64::from(src_h) * scale, MIN_ENCODED_DIM, limit_h);

        // Step down cleanly if macroblock ceiling rounding still exceeds the Level 3.1 budget.
        while macroblocks(target_w, target_h) > max_mbs && (target_w > MIN_ENCODED_DIM || target_h > MIN_ENCODED_DIM) {
            if target_w >= target_h && target_w > MIN_ENCODED_DIM {
                target_w = (target_w - 2).max(MIN_ENCODED_DIM);
                let proportional_h = f64::from(target_w) * f64::from(src_h) / f64::from(src_w);
                target_h = round_even_clamped(proportional_h, MIN_ENCODED_DIM, target_h);
            } else if target_h > MIN_ENCODED_DIM {
                target_h = (target_h - 2).max(MIN_ENCODED_DIM);
                let proportional_w = f64::from(target_h) * f64::from(src_w) / f64::from(src_h);
                target_w = round_even_clamped(proportional_w, MIN_ENCODED_DIM, target_w);
            } else {
                break;
            }
        }
    }

    Ok((target_w as usize, target_h as usize))
}

fn round_even_clamped(value: f64, min_even: u32, max_even: u32) -> u32 {
    let rounded_even = ((value / 2.0).round().max(0.0) as u64).saturating_mul(2);
    rounded_even.clamp(u64::from(min_even), u64::from(max_even & !1)) as u32
}

fn target_bitrate_bps(width: u32, height: u32, fps: u32) -> u32 {
    let pixels = f64::from(width) * f64::from(height);
    let fps_factor = f64::from(fps.max(1)).powf(0.6);
    let raw = (pixels * fps_factor * 0.85).round();
    if !raw.is_finite() {
        return MAX_TARGET_BITRATE_BPS;
    }
    raw.clamp(f64::from(MIN_TARGET_BITRATE_BPS), f64::from(MAX_TARGET_BITRATE_BPS)) as u32
}

fn build_encoder(width: u32, height: u32, fps: u32, keyframe_interval: u64) -> Result<Encoder, PlatformError> {
    let bitrate = target_bitrate_bps(width, height, fps);
    let intra_period = u32::try_from(keyframe_interval).unwrap_or(u32::MAX);

    // CameraVideoRealTime permits `scene_change_detect(false)` (OpenH264 forces scene-change IDRs
    // on in ScreenContentRealTime), giving a strictly deterministic IDR cadence (0, N, 2N, ...)
    // alongside Baseline profile + Level 3.1 compatible with Skydive's SDP `profile-level-id=42e01f`.
    let cfg = EncoderConfig::new()
        .bitrate(BitRate::from_bps(bitrate))
        .max_frame_rate(FrameRate::from_hz(fps.max(1) as f32))
        .skip_frames(false)
        .usage_type(UsageType::CameraVideoRealTime)
        .rate_control_mode(RateControlMode::Quality)
        .profile(Profile::Baseline)
        .level(Level::Level_3_1)
        .sps_pps_strategy(SpsPpsStrategy::ConstantId)
        .adaptive_quantization(false)
        .background_detection(false)
        .scene_change_detect(false)
        .intra_frame_period(IntraFramePeriod::from_num_frames(intra_period))
        .vui(VuiConfig::bt601());

    Encoder::with_api_config(openh264::OpenH264API::from_source(), cfg)
        .map_err(|e| PlatformError::Encode(e.to_string()))
}

fn validate_rgba_frame(width: usize, height: usize, rgba: &[u8]) -> Result<(), PlatformError> {
    if width == 0 || height == 0 {
        return Err(PlatformError::Capture(format!("captured frame has zero dimensions ({width}x{height})")));
    }
    let expected = width
        .checked_mul(height)
        .and_then(|px| px.checked_mul(4))
        .ok_or_else(|| PlatformError::Capture(format!("captured frame dimensions overflow ({width}x{height})")))?;
    if rgba.len() != expected {
        return Err(PlatformError::Capture(format!(
            "captured RGBA buffer size mismatch for {width}x{height}: expected {expected} bytes, got {}",
            rgba.len()
        )));
    }
    Ok(())
}

/// Resamples an RGBA8 buffer from `src_w x src_h` to `dst_w x dst_h` using a separable
/// bilinear/triangle filter. Returns `PlatformError::Capture` on invalid dimensions or buffer size.
pub(crate) fn resample_rgba_triangle(
    src: &[u8],
    src_w: usize,
    src_h: usize,
    dst_w: usize,
    dst_h: usize,
) -> Result<Vec<u8>, PlatformError> {
    validate_rgba_frame(src_w, src_h, src)?;
    if dst_w == 0 || dst_h == 0 {
        return Err(PlatformError::Capture(format!("invalid zero target dimensions ({dst_w}x{dst_h})")));
    }
    if src_w == dst_w && src_h == dst_h {
        return Ok(src.to_vec());
    }

    use fast_image_resize::{
        FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
        images::{Image, ImageRef},
    };

    let dimension = |n| u32::try_from(n).map_err(|_| PlatformError::Capture("image dimension overflow".into()));
    dst_w
        .checked_mul(dst_h)
        .and_then(|n| n.checked_mul(4))
        .ok_or_else(|| PlatformError::Capture("resampler output buffer overflow".into()))?;
    let src = ImageRef::new(dimension(src_w)?, dimension(src_h)?, src, PixelType::U8x4)
        .map_err(|err| PlatformError::Capture(err.to_string()))?;
    let mut dst = Image::new(dimension(dst_w)?, dimension(dst_h)?, PixelType::U8x4);
    // Desktop alpha can be undefined. Filter RGB independently before converting to I420.
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear)).use_alpha(false);
    Resizer::new().resize(&src, &mut dst, &options).map_err(|err| PlatformError::Capture(err.to_string()))?;
    Ok(dst.into_vec())
}

fn open_portal_window_backend(
    target: &CaptureTarget,
    cancel: Option<&AtomicBool>,
) -> Result<OpenedBackend, PlatformError> {
    #[cfg(target_os = "linux")]
    {
        linux::open_linux_portal_window(target, cancel)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (target, cancel);
        Err(PlatformError::Capture(
            "a portal window lens needs a Linux Wayland session whose XDG Desktop Portal captures windows".into(),
        ))
    }
}

/// One picture of a display for the user's own eyes, never sent to a session: the launcher draws
/// mask zones over it. Its width and height are even, so a [`crate::MaskGeometry`] can address it.
#[derive(Clone, PartialEq)]
pub struct DisplayStill {
    pub display: DisplayInfo,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl std::fmt::Debug for DisplayStill {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DisplayStill")
            .field("display", &self.display)
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

/// Captures one picture of `target`, scaled to fit `max_side`, and closes the capture. On Wayland
/// the desktop asks the user to share a screen first.
pub fn capture_still(
    target: &CaptureTarget,
    max_side: u32,
    cancel: Option<&AtomicBool>,
) -> Result<DisplayStill, PlatformError> {
    let opened = open_platform_backend_cancellable(target, cancel)?;
    let mut backend = opened.backend;
    let frame = backend.capture_rgba(cancel);
    backend.stop();
    let frame = frame?;
    let (width, height) = still_size(frame.width, frame.height, max_side)?;
    let rgba = resample_rgba_triangle(&frame.rgba, frame.width, frame.height, width as usize, height as usize)?;
    Ok(DisplayStill { display: frame.updated_display.unwrap_or(opened.display), width, height, rgba })
}

fn still_size(width: usize, height: usize, max_side: u32) -> Result<(u32, u32), PlatformError> {
    let long = width.max(height);
    if width == 0 || height == 0 || max_side < 2 {
        return Err(PlatformError::Capture(format!("cannot scale a {width}x{height} picture to {max_side} pixels")));
    }
    let scale = (f64::from(max_side) / long as f64).min(1.0);
    let side = |extent: usize| ((extent as f64 * scale).round() as u32).max(2) & !1;
    Ok((side(width), side(height)))
}

fn open_platform_backend_cancellable(
    target: &CaptureTarget,
    cancel: Option<&AtomicBool>,
) -> Result<OpenedBackend, PlatformError> {
    #[cfg(target_os = "linux")]
    {
        linux::open_linux_backend_with_shm(target, true, cancel)
    }
    #[cfg(not(target_os = "linux"))]
    {
        if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
            return Err(PlatformError::Capture("capture shutdown cancelled startup".into()));
        }
        xcap_backend::open_xcap_backend(target)
    }
}

/// Brackets a display capture (normal or Windows layered GDI capture) with [`SessionDesktop`]
/// checks so a desktop switch before or during the read pauses cleanly and discards any uncertain
/// pixels, while unrelated capture or geometry errors on an active desktop still surface.
#[cfg(any(not(target_os = "linux"), test))]
fn capture_display_frame<D, N, L>(
    desktop: &SessionDesktop,
    layered: bool,
    mut query_display: D,
    capture_normal: N,
    capture_layered: L,
) -> Result<CapturedFrame, PlatformError>
where
    D: FnMut() -> Result<DisplayInfo, PlatformError>,
    N: FnOnce(&DisplayInfo) -> Result<(usize, usize, Vec<u8>), PlatformError>,
    L: FnOnce(&DisplayInfo) -> Option<Result<Vec<u8>, PlatformError>>,
{
    let before_desktop = desktop.poll();
    if before_desktop.access == DesktopAccess::SwitchedAway {
        return Err(PlatformError::DesktopPaused);
    }
    let capture_result: Result<CapturedFrame, PlatformError> = (|| {
        let before = query_display()?;
        let (width, height, rgba) = if layered {
            match capture_layered(&before) {
                Some(rgba) => (before.width as usize, before.height as usize, rgba?),
                None => capture_normal(&before)?,
            }
        } else {
            capture_normal(&before)?
        };
        let after = query_display()?;
        if before != after {
            return Err(PlatformError::Capture(
                "display geometry changed during capture; discarding uncertain frame".into(),
            ));
        }
        Ok(CapturedFrame { width, height, rgba, updated_display: Some(after), generation: 0 })
    })();
    let after_desktop = desktop.poll();
    if after_desktop.access == DesktopAccess::SwitchedAway || after_desktop.generation != before_desktop.generation {
        return Err(PlatformError::DesktopPaused);
    }
    capture_result
}

#[cfg(not(target_os = "linux"))]
mod xcap_backend {
    use std::sync::atomic::AtomicBool;

    use xcap::Monitor;

    use super::{
        CaptureBackend, CaptureTarget, CapturedFrame, OpenedBackend, capture_display_frame, resolve_capture_target,
    };
    use crate::PlatformError;
    use crate::desktop::SessionDesktop;
    use crate::display::{DisplayCoordinateSpace, DisplayDiscovery, DisplayInfo};

    struct XcapMonitorBackend {
        monitor: Option<Monitor>,
        desktop: SessionDesktop,
        #[cfg(target_os = "windows")]
        layered: bool,
    }

    impl XcapMonitorBackend {
        #[cfg(target_os = "windows")]
        fn capture_layered(&self, display: &DisplayInfo) -> Option<Result<Vec<u8>, PlatformError>> {
            self.layered.then(|| crate::gdi::capture_layered(display))
        }

        #[cfg(not(target_os = "windows"))]
        fn capture_layered(&self, _: &DisplayInfo) -> Option<Result<Vec<u8>, PlatformError>> {
            None
        }
    }

    impl CaptureBackend for XcapMonitorBackend {
        fn backend_name(&self) -> &'static str {
            "xcap"
        }

        fn capture_rgba(&mut self, _cancel: Option<&AtomicBool>) -> Result<CapturedFrame, PlatformError> {
            let monitor = self
                .monitor
                .as_ref()
                .ok_or_else(|| PlatformError::Capture("xcap capture backend has been stopped".into()))?;
            #[cfg(target_os = "windows")]
            let layered = self.layered;
            #[cfg(not(target_os = "windows"))]
            let layered = false;
            capture_display_frame(
                &self.desktop,
                layered,
                || crate::display::xcap_display(monitor),
                |_| {
                    let img = monitor.capture_image().map_err(|e| PlatformError::Capture(e.to_string()))?;
                    Ok((img.width() as usize, img.height() as usize, img.into_raw()))
                },
                |display| self.capture_layered(display),
            )
        }

        fn stop(&mut self) {
            self.monitor = None;
        }

        fn set_desktop(&mut self, desktop: SessionDesktop) {
            self.desktop = desktop;
        }

        #[cfg(target_os = "windows")]
        fn include_layered_windows(&mut self, include: bool) {
            self.layered = include;
        }
    }

    pub(super) fn open_xcap_backend(target: &CaptureTarget) -> Result<OpenedBackend, PlatformError> {
        let monitors = Monitor::all().map_err(|e| PlatformError::Capture(e.to_string()))?;
        if monitors.is_empty() {
            return Err(PlatformError::NoDisplay);
        }

        let displays = crate::display::xcap_displays(&monitors)?;
        let coordinate_space = DisplayCoordinateSpace::current_platform();
        let discovery = DisplayDiscovery::with_authority(displays, coordinate_space, true);
        let selected = resolve_capture_target(&discovery, target)?;
        let monitor = monitors
            .into_iter()
            .zip(&discovery.displays)
            .find(|(_, info)| **info == selected)
            .map(|(monitor, _)| monitor)
            .ok_or_else(|| PlatformError::Capture(format!("failed to bind xcap monitor {:?}", selected.name)))?;

        let (phys_w, phys_h) = discovery.physical_size(&selected);
        let initial_source_size = (phys_w.max(16), phys_h.max(16));

        Ok(OpenedBackend {
            backend: Box::new(XcapMonitorBackend {
                monitor: Some(monitor),
                desktop: SessionDesktop::for_current_session(),
                #[cfg(target_os = "windows")]
                layered: false,
            }),
            display: selected,
            coordinate_space,
            initial_source_size,
        })
    }
}

#[cfg(all(target_os = "linux", test))]
pub(crate) use linux::x11_dispatch_pointer_on_connection;
#[cfg(target_os = "linux")]
pub(crate) use linux::{
    X11DispatchError, X11InputSnapshot, X11VerifiedPointerAction, release_x11_button, x11_dispatch_pointer,
};

#[cfg(target_os = "linux")]
mod linux {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::{Duration, Instant};

    use x11rb::connection::Connection;
    use x11rb::cookie::VoidCookie;
    use x11rb::errors::{ConnectionError, ReplyError};
    use x11rb::protocol::Event;
    use x11rb::protocol::randr;
    use x11rb::protocol::render;
    use x11rb::protocol::shm;
    use x11rb::protocol::xproto::{
        self, AtomEnum, ChangeWindowAttributesAux, EventMask, ImageFormat, ImageOrder, VisualClass, Window,
    };
    use x11rb::protocol::xtest;
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    use super::{CaptureBackend, CaptureTarget, CapturedFrame, OpenedBackend, resolve_capture_target};
    use crate::display::x11::{
        DeadlineStream, SharedDeadline, connect_x11_to, connect_x11_to_cancellable, connect_x11_with_deadline,
        list_x11_displays_on_connection,
    };
    use crate::display::{DISCOVERY_TIMEOUT, DisplayDiscovery, DisplayInfo, has_nonempty_env};
    use crate::perfuncted::X11_LAYOUT_TIMEOUT;
    use crate::window_tracking::WindowQuery;
    use crate::window_tracking::x11::X11WindowReader;
    use crate::{DisplayServer, PlatformError};

    const SCROLL_TICKS_PER_GRAB: usize = 16;
    const SCROLL_YIELD_AFTER: Duration = Duration::from_millis(250);
    const X11_CAPTURE_TIMEOUT: Duration = Duration::from_secs(3);
    const X11_DETACH_TIMEOUT: Duration = Duration::from_millis(250);
    const X11_RELEASE_CLEANUP_TIMEOUT: Duration = Duration::from_millis(150);

    pub(super) fn open_linux_backend_with_shm(
        target: &CaptureTarget,
        allow_shm: bool,
        cancel: Option<&AtomicBool>,
    ) -> Result<OpenedBackend, PlatformError> {
        if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
            return Err(PlatformError::Capture("capture shutdown cancelled startup".into()));
        }
        match crate::detect_display_server() {
            DisplayServer::X11 => {
                if !has_nonempty_env("DISPLAY") {
                    return Err(PlatformError::Capture("X11 session detected but $DISPLAY is not set".into()));
                }
                open_x11_backend(target, allow_shm)
            }
            DisplayServer::Wayland => {
                super::wayland_pipewire::open_wayland_backend(target, super::CaptureSource::Monitor, cancel)
            }
            DisplayServer::Headless | DisplayServer::Windows | DisplayServer::MacOS => Err(PlatformError::Capture(
                "no active graphical session detected ($WAYLAND_DISPLAY and $DISPLAY are unset)".into(),
            )),
        }
    }

    pub(super) fn open_linux_portal_window(
        target: &CaptureTarget,
        cancel: Option<&AtomicBool>,
    ) -> Result<OpenedBackend, PlatformError> {
        if cancel.is_some_and(|flag| flag.load(std::sync::atomic::Ordering::Acquire)) {
            return Err(PlatformError::Capture("capture shutdown cancelled startup".into()));
        }
        match crate::detect_display_server() {
            DisplayServer::Wayland => {
                super::wayland_pipewire::open_wayland_backend(target, super::CaptureSource::PortalWindow, cancel)
            }
            _ => Err(PlatformError::Capture(
                "a portal window lens needs a Wayland session whose XDG Desktop Portal captures windows".into(),
            )),
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct ChannelMask {
        shift: u32,
        max: u32,
    }

    impl ChannelMask {
        pub(super) fn new(mask: u32) -> Result<Self, PlatformError> {
            if mask == 0 {
                return Err(PlatformError::Capture("X11 visual color mask is empty".into()));
            }
            let shift = mask.trailing_zeros();
            let max = mask >> shift;
            if max & (max + 1) != 0 {
                return Err(PlatformError::Capture(format!("X11 visual color mask {mask:#x} is not contiguous")));
            }
            Ok(Self { shift, max })
        }

        #[inline]
        fn extract(self, pixel: u32) -> u8 {
            let value = (pixel >> self.shift) & self.max;
            if self.max == 0xff { value as u8 } else { ((value * 255 + self.max / 2) / self.max) as u8 }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct X11PixelLayout {
        pub(super) bits_per_pixel: u8,
        pub(super) scanline_pad: u8,
        pub(super) msb_first: bool,
        pub(super) red: ChannelMask,
        pub(super) green: ChannelMask,
        pub(super) blue: ChannelMask,
    }

    impl X11PixelLayout {
        pub(super) fn row_stride(&self, width: usize) -> Result<usize, PlatformError> {
            let bpp = usize::from(self.bits_per_pixel);
            if !matches!(bpp, 16 | 24 | 32) {
                return Err(PlatformError::Capture(format!("unsupported X11 bits_per_pixel: {bpp}")));
            }
            let pad_bits = usize::from(self.scanline_pad).max(8);
            let row_bits = width
                .checked_mul(bpp)
                .ok_or_else(|| PlatformError::Capture(format!("X11 row width overflow for {width}")))?;
            let padded_units = row_bits.div_ceil(pad_bits);
            padded_units
                .checked_mul(pad_bits / 8)
                .ok_or_else(|| PlatformError::Capture(format!("X11 scanline stride overflow for {width}")))
        }

        fn is_bgrx32_lsb(&self) -> bool {
            !self.msb_first
                && self.bits_per_pixel == 32
                && self.red == ChannelMask { shift: 16, max: 0xff }
                && self.green == ChannelMask { shift: 8, max: 0xff }
                && self.blue == ChannelMask { shift: 0, max: 0xff }
        }
    }

    pub(super) fn decode_x11_zpixmap_to_rgba(
        data: &[u8],
        width: usize,
        height: usize,
        layout: &X11PixelLayout,
    ) -> Result<Vec<u8>, PlatformError> {
        if width == 0 || height == 0 {
            return Err(PlatformError::Capture(format!("X11 image has zero dimensions ({width}x{height})")));
        }
        let stride = layout.row_stride(width)?;
        let needed = stride
            .checked_mul(height)
            .ok_or_else(|| PlatformError::Capture(format!("X11 image buffer size overflow ({width}x{height})")))?;
        if data.len() < needed {
            return Err(PlatformError::Capture(format!(
                "X11 image buffer truncated for {width}x{height}: need {needed} bytes, got {}",
                data.len()
            )));
        }

        let rgba_len = width
            .checked_mul(height)
            .and_then(|px| px.checked_mul(4))
            .ok_or_else(|| PlatformError::Capture(format!("RGBA buffer size overflow ({width}x{height})")))?;
        let mut rgba = vec![0u8; rgba_len];

        if layout.is_bgrx32_lsb() {
            for (y, row) in data[..needed].chunks_exact(stride).enumerate() {
                let dst_row = &mut rgba[y * width * 4..(y + 1) * width * 4];
                let (src_pixels, _) = row[..width * 4].as_chunks::<4>();
                let (dst_pixels, _) = dst_row.as_chunks_mut::<4>();
                for (src_px, dst_px) in src_pixels.iter().zip(dst_pixels.iter_mut()) {
                    dst_px[0] = src_px[2];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[0];
                    dst_px[3] = 0xff;
                }
            }
            return Ok(rgba);
        }

        let bytes_per_pixel = usize::from(layout.bits_per_pixel) / 8;
        for (y, row) in data[..needed].chunks_exact(stride).enumerate() {
            let dst_row = &mut rgba[y * width * 4..(y + 1) * width * 4];
            let (dst_pixels, _) = dst_row.as_chunks_mut::<4>();
            for (src_px, dst_px) in
                row[..width * bytes_per_pixel].chunks_exact(bytes_per_pixel).zip(dst_pixels.iter_mut())
            {
                let pixel = if layout.msb_first {
                    src_px.iter().fold(0u32, |acc, &b| (acc << 8) | u32::from(b))
                } else {
                    src_px.iter().rev().fold(0u32, |acc, &b| (acc << 8) | u32::from(b))
                };
                dst_px[0] = layout.red.extract(pixel);
                dst_px[1] = layout.green.extract(pixel);
                dst_px[2] = layout.blue.extract(pixel);
                dst_px[3] = 0xff;
            }
        }
        Ok(rgba)
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct CaptureRect {
        pub(super) x: i16,
        pub(super) y: i16,
        pub(super) width: u16,
        pub(super) height: u16,
    }

    /// Validates that a display rectangle lies completely inside the X11 root window without
    /// clipping, so captured frames remain 1:1 aligned with desktop input coordinates.
    pub(super) fn verify_unclipped_capture_rect(
        x: i32,
        y: i32,
        width: u32,
        height: u32,
        root_width: u32,
        root_height: u32,
    ) -> Result<CaptureRect, PlatformError> {
        if width == 0 || height == 0 {
            return Err(PlatformError::Capture(format!("display rect ({x},{y} {width}x{height}) has zero extent")));
        }
        let x0 = i64::from(x);
        let y0 = i64::from(y);
        let x1 = x0 + i64::from(width);
        let y1 = y0 + i64::from(height);
        if x0 < 0 || y0 < 0 || x1 > i64::from(root_width) || y1 > i64::from(root_height) {
            return Err(PlatformError::Capture(format!(
                "display rect ({x},{y} {width}x{height}) extends outside X11 root window ({root_width}x{root_height}); \
                 refusing clipped capture to preserve coordinate alignment"
            )));
        }
        let cx =
            i16::try_from(x0).map_err(|_| PlatformError::Capture(format!("X11 capture origin x={x0} exceeds i16")))?;
        let cy =
            i16::try_from(y0).map_err(|_| PlatformError::Capture(format!("X11 capture origin y={y0} exceeds i16")))?;
        let cw = u16::try_from(width)
            .map_err(|_| PlatformError::Capture(format!("X11 capture width {width} exceeds u16")))?;
        let ch = u16::try_from(height)
            .map_err(|_| PlatformError::Capture(format!("X11 capture height {height} exceeds u16")))?;
        Ok(CaptureRect { x: cx, y: cy, width: cw, height: ch })
    }

    /// Validates that an X11 discovery snapshot is authoritative (single-output RandR monitors,
    /// screen 0, distinct origins - never a merged multi-output group or synthetic full-root
    /// fallback), contains the bound display with identical `(id, name, x, y, width, height)`, and
    /// fits unclipped inside the live root window.
    pub(super) fn verify_x11_layout_unchanged(
        discovery: &DisplayDiscovery,
        bound_display: &DisplayInfo,
        root_width: u32,
        root_height: u32,
    ) -> Result<(CaptureRect, DisplayInfo), PlatformError> {
        if !discovery.geometry_authoritative || discovery.coordinate_space != crate::DisplayCoordinateSpace::Physical {
            return Err(PlatformError::Capture(
                "X11 display layout is not authoritative (missing single-output RandR geometry, \
                 multi-output monitor group, overlapping origins, or nonzero screen); refusing \
                 ambiguous X11 capture"
                    .into(),
            ));
        }
        let matched = discovery
            .bound_output(bound_display)
            .cloned()
            .ok_or_else(|| PlatformError::Capture("X11 display is missing or ambiguous".into()))?;
        if !crate::same_session_display(bound_display, &matched) {
            return Err(PlatformError::Capture(format!(
                "X11 display {:?} (id={}) geometry changed from ({},{} {}x{}) to ({},{} {}x{}); \
                 reopen capture to stay aligned with input coordinates",
                matched.name,
                matched.id,
                bound_display.x,
                bound_display.y,
                bound_display.width,
                bound_display.height,
                matched.x,
                matched.y,
                matched.width,
                matched.height,
            )));
        }
        let rect = verify_unclipped_capture_rect(
            matched.x,
            matched.y,
            matched.width,
            matched.height,
            root_width,
            root_height,
        )?;
        Ok((rect, matched))
    }

    #[derive(Clone)]
    pub(crate) struct X11InputSnapshot {
        pub(crate) layout: DisplayDiscovery,
        pub(crate) crtc: Option<(i32, i32, u32, u32)>,
        pub(crate) active_outputs: Vec<u32>,
        pub(crate) root_size: Option<(u32, u32)>,
        /// The window stack read under the same grab, when the dispatch asked for it.
        pub(crate) windows: Option<Result<WindowQuery, String>>,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum X11VerifiedPointerAction {
        Move { x: i16, y: i16, verify_destination: bool },
        Click { position: Option<(i16, i16)>, bounds: (i32, i32, i32, i32), button: u8, repeat: u8 },
        Drag { from_x: i16, from_y: i16, to_x: i16, to_y: i16, button: u8 },
        Scroll { bounds: (i32, i32, i32, i32), dy: i32, dx: i32 },
    }

    struct X11ServerGrab<'a> {
        conn: &'a RustConnection<DeadlineStream>,
        active: bool,
    }

    impl<'a> X11ServerGrab<'a> {
        fn acquire(conn: &'a RustConnection<DeadlineStream>) -> Result<Self, PlatformError> {
            let cookie = xproto::grab_server(conn)
                .map_err(|e| PlatformError::Input(format!("X11 GrabServer send failed: {e}")))?;
            cookie.check().map_err(|e| PlatformError::Input(format!("X11 GrabServer rejected: {e}")))?;
            Ok(Self { conn, active: true })
        }

        /// Cleanly releases the server grab on a healthy connection with an empty write buffer.
        /// Never called on timeout/transport errors so unsent buffered XTest requests are discarded
        /// when the connection closes instead of being flushed ahead of UngrabServer.
        fn release(mut self) -> Result<(), PlatformError> {
            if self.active {
                self.active = false;
                xproto::ungrab_server(self.conn)
                    .map_err(|e| PlatformError::Input(format!("X11 UngrabServer send failed: {e}")))?;
                self.conn.flush().map_err(|e| PlatformError::Input(format!("X11 UngrabServer flush failed: {e}")))?;
            }
            Ok(())
        }
    }

    fn fake_pointer_motion(
        conn: &RustConnection<DeadlineStream>,
        root: Window,
        x: i16,
        y: i16,
    ) -> Result<VoidCookie<'_, RustConnection<DeadlineStream>>, PlatformError> {
        xtest::fake_input(conn, xproto::MOTION_NOTIFY_EVENT, 0, x11rb::CURRENT_TIME, root, x, y, 0)
            .map_err(|e| PlatformError::Input(format!("X11 XTest motion send failed: {e}")))
    }

    fn fake_pointer_button(
        conn: &RustConnection<DeadlineStream>,
        pressed: bool,
        button: u8,
    ) -> Result<VoidCookie<'_, RustConnection<DeadlineStream>>, PlatformError> {
        let event_type = if pressed { xproto::BUTTON_PRESS_EVENT } else { xproto::BUTTON_RELEASE_EVENT };
        xtest::fake_input(conn, event_type, button, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
            .map_err(|e| PlatformError::Input(format!("X11 XTest button send failed: {e}")))
    }

    enum CheckError {
        Protocol(PlatformError),
        Transport(PlatformError),
    }

    impl CheckError {
        fn into_error(self) -> PlatformError {
            match self {
                Self::Protocol(err) | Self::Transport(err) => err,
            }
        }
    }

    fn check_xtest_cookies(
        conn: &RustConnection<DeadlineStream>,
        cookies: Vec<VoidCookie<'_, RustConnection<DeadlineStream>>>,
    ) -> Result<(), CheckError> {
        conn.sync().map_err(|e| CheckError::Transport(PlatformError::Input(format!("X11 XTest sync failed: {e}"))))?;
        for cookie in cookies {
            match cookie.check() {
                Ok(()) => {}
                Err(ReplyError::X11Error(err)) => {
                    return Err(CheckError::Protocol(PlatformError::Input(format!(
                        "X11 XTest pointer injection failed: {err:?}"
                    ))));
                }
                Err(ReplyError::ConnectionError(err)) => {
                    return Err(CheckError::Transport(PlatformError::Input(format!(
                        "X11 XTest pointer injection failed: {err}"
                    ))));
                }
            }
        }
        Ok(())
    }

    fn verify_pointer_position(
        conn: &RustConnection<DeadlineStream>,
        root: Window,
        expected_x: i16,
        expected_y: i16,
        mismatch_message: &str,
    ) -> Result<(), CheckError> {
        let observed = xproto::query_pointer(conn, root)
            .map_err(|e| CheckError::Transport(PlatformError::Input(format!("X11 QueryPointer send failed: {e}"))))?
            .reply()
            .map_err(|e| match e {
                ReplyError::X11Error(err) => {
                    CheckError::Protocol(PlatformError::Input(format!("X11 QueryPointer reply failed: {err:?}")))
                }
                ReplyError::ConnectionError(err) => {
                    CheckError::Transport(PlatformError::Input(format!("X11 QueryPointer reply failed: {err}")))
                }
            })?;
        if !observed.same_screen
            || observed.root != root
            || (observed.root_x, observed.root_y) != (expected_x, expected_y)
        {
            return Err(CheckError::Protocol(PlatformError::Input(mismatch_message.into())));
        }
        Ok(())
    }

    fn verify_pointer_in_bounds(
        conn: &RustConnection<DeadlineStream>,
        root: Window,
        bounds: (i32, i32, i32, i32),
    ) -> Result<(), CheckError> {
        let observed = xproto::query_pointer(conn, root)
            .map_err(|e| CheckError::Transport(PlatformError::Input(format!("X11 QueryPointer send failed: {e}"))))?
            .reply()
            .map_err(|e| match e {
                ReplyError::X11Error(err) => {
                    CheckError::Protocol(PlatformError::Input(format!("X11 QueryPointer reply failed: {err:?}")))
                }
                ReplyError::ConnectionError(err) => {
                    CheckError::Transport(PlatformError::Input(format!("X11 QueryPointer reply failed: {err}")))
                }
            })?;
        let (left, top, right, bottom) = bounds;
        let px = i32::from(observed.root_x);
        let py = i32::from(observed.root_y);
        if !observed.same_screen
            || observed.root != root
            || !(left..=right).contains(&px)
            || !(top..=bottom).contains(&py)
        {
            return Err(CheckError::Protocol(PlatformError::Input(
                "X11 pointer is outside the selected display".into(),
            )));
        }
        Ok(())
    }

    pub(super) fn grab_pointer_for_probe(
        conn: &RustConnection<DeadlineStream>,
        root: Window,
    ) -> Result<xproto::GrabPointerReply, ReplyError> {
        xproto::grab_pointer(
            conn,
            false,
            root,
            EventMask::NO_EVENT,
            xproto::GrabMode::SYNC,
            xproto::GrabMode::ASYNC,
            x11rb::NONE,
            x11rb::NONE,
            x11rb::CURRENT_TIME,
        )?
        .reply()
    }

    fn pointer_leaf_window(conn: &RustConnection<DeadlineStream>, root: Window) -> Result<Window, CheckError> {
        let mut current = root;
        for _ in 0..64 {
            let reply = xproto::query_pointer(conn, current)
                .map_err(|e| CheckError::Transport(PlatformError::Input(format!("X11 QueryPointer send failed: {e}"))))?
                .reply()
                .map_err(|e| match e {
                    ReplyError::X11Error(err) => {
                        CheckError::Protocol(PlatformError::Input(format!("X11 QueryPointer reply failed: {err:?}")))
                    }
                    ReplyError::ConnectionError(err) => {
                        CheckError::Transport(PlatformError::Input(format!("X11 QueryPointer reply failed: {err}")))
                    }
                })?;
            if !reply.same_screen || reply.child == x11rb::NONE || reply.child == current {
                break;
            }
            current = reply.child;
        }
        Ok(current)
    }

    fn check_pointer_ungrabbed(conn: &RustConnection<DeadlineStream>, root: Window) -> Result<(), CheckError> {
        let target = pointer_leaf_window(conn, root)?;
        let probe_err = |e: ReplyError| match e {
            ReplyError::X11Error(err) => {
                CheckError::Protocol(PlatformError::Input(format!("X11 GrabPointer reply failed: {err:?}")))
            }
            ReplyError::ConnectionError(err) => {
                CheckError::Transport(PlatformError::Input(format!("X11 GrabPointer reply failed: {err}")))
            }
        };
        let mut grab = grab_pointer_for_probe(conn, target).map_err(&probe_err)?;
        if grab.status == xproto::GrabStatus::NOT_VIEWABLE && target != root {
            grab = grab_pointer_for_probe(conn, root).map_err(&probe_err)?;
        }
        match grab.status {
            xproto::GrabStatus::SUCCESS => {
                xproto::ungrab_pointer(conn, x11rb::CURRENT_TIME)
                    .map_err(|e| {
                        CheckError::Transport(PlatformError::Input(format!("X11 UngrabPointer send failed: {e}")))
                    })?
                    .check()
                    .map_err(|e| match e {
                        ReplyError::X11Error(err) => {
                            CheckError::Protocol(PlatformError::Input(format!("X11 UngrabPointer failed: {err:?}")))
                        }
                        ReplyError::ConnectionError(err) => {
                            CheckError::Transport(PlatformError::Input(format!("X11 UngrabPointer failed: {err}")))
                        }
                    })?;
                Ok(())
            }
            xproto::GrabStatus::FROZEN => Err(CheckError::Protocol(PlatformError::Input(
                "X11 pointer is frozen by a synchronous grab; refusing delayed pointer input".into(),
            ))),
            status => Err(CheckError::Protocol(PlatformError::Input(format!(
                "X11 pointer is grabbed by another client ({status:?}); refusing redirected or delayed pointer input"
            )))),
        }
    }

    fn check_pointer_cancelled(cancelled: &AtomicBool) -> Result<(), CheckError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(CheckError::Protocol(PlatformError::Input("pf command cancelled".into())));
        }
        Ok(())
    }

    fn verify_topology_unchanged_before_press(
        conn: &RustConnection<DeadlineStream>,
        root: Window,
        expected: RandrTimestamps,
        cancelled: &AtomicBool,
    ) -> Result<(), CheckError> {
        check_pointer_cancelled(cancelled)?;
        let current = query_randr_timestamps(conn, root).map_err(CheckError::Transport)?;
        let saw_event = drain_topology_change_events(conn, root).map_err(CheckError::Transport)?;
        if current != expected || saw_event {
            return Err(CheckError::Protocol(PlatformError::Capture(
                "X11 RandR configuration changed during the input check".into(),
            )));
        }
        Ok(())
    }

    #[derive(Debug)]
    pub(crate) struct X11DispatchError {
        pub(crate) error: PlatformError,
        pub(crate) unreleased_button: Option<u8>,
    }

    fn send_checked_button_press_release(
        conn: &RustConnection<DeadlineStream>,
        button: u8,
        button_may_be_down: &mut Option<u8>,
    ) -> Result<(), CheckError> {
        let written_before = conn.stream().bytes_written();
        let press = match fake_pointer_button(conn, true, button) {
            Ok(cookie) => cookie,
            Err(err) => {
                if conn.stream().bytes_written() > written_before {
                    *button_may_be_down = Some(button);
                }
                return Err(CheckError::Transport(err));
            }
        };
        let release = match fake_pointer_button(conn, false, button) {
            Ok(cookie) => cookie,
            Err(err) => {
                if conn.stream().bytes_written() > written_before {
                    *button_may_be_down = Some(button);
                }
                return Err(CheckError::Transport(err));
            }
        };
        if let Err(err) = conn.sync() {
            if conn.stream().bytes_written() > written_before {
                *button_may_be_down = Some(button);
            }
            return Err(CheckError::Transport(PlatformError::Input(format!("X11 XTest sync failed: {err}"))));
        }
        let press_err = match press.check() {
            Ok(()) => None,
            Err(ReplyError::X11Error(err)) => {
                Some(CheckError::Protocol(PlatformError::Input(format!("X11 XTest pointer injection failed: {err:?}"))))
            }
            Err(ReplyError::ConnectionError(err)) => {
                if conn.stream().bytes_written() > written_before {
                    *button_may_be_down = Some(button);
                }
                return Err(CheckError::Transport(PlatformError::Input(format!(
                    "X11 XTest pointer injection failed: {err}"
                ))));
            }
        };
        let press_ok = press_err.is_none();
        match release.check() {
            Ok(()) => {
                if press_ok {
                    *button_may_be_down = None;
                }
                if let Some(err) = press_err {
                    return Err(err);
                }
                Ok(())
            }
            Err(ReplyError::X11Error(err)) => {
                if press_ok {
                    *button_may_be_down = Some(button);
                }
                Err(press_err.unwrap_or_else(|| {
                    CheckError::Protocol(PlatformError::Input(format!("X11 XTest pointer injection failed: {err:?}")))
                }))
            }
            Err(ReplyError::ConnectionError(err)) => {
                if press_ok || conn.stream().bytes_written() > written_before {
                    *button_may_be_down = Some(button);
                }
                Err(press_err.unwrap_or_else(|| {
                    CheckError::Transport(PlatformError::Input(format!("X11 XTest pointer injection failed: {err}")))
                }))
            }
        }
    }

    fn inject_x11_pointer_action(
        conn: &RustConnection<DeadlineStream>,
        root: Window,
        expected_ts: RandrTimestamps,
        cancelled: &AtomicBool,
        action: X11VerifiedPointerAction,
        scroll_offset: usize,
        button_may_be_down: &mut Option<u8>,
    ) -> Result<Option<usize>, CheckError> {
        match action {
            X11VerifiedPointerAction::Move { x, y, verify_destination } => {
                let cookie = fake_pointer_motion(conn, root, x, y).map_err(CheckError::Transport)?;
                check_xtest_cookies(conn, vec![cookie])?;
                if verify_destination {
                    verify_pointer_position(conn, root, x, y, "pf could not verify the X11 pointer destination")?;
                }
            }
            X11VerifiedPointerAction::Click { position, bounds, button, repeat } => {
                if let Some((x, y)) = position {
                    let motion = fake_pointer_motion(conn, root, x, y).map_err(CheckError::Transport)?;
                    check_xtest_cookies(conn, vec![motion])?;
                }
                for idx in 0..repeat {
                    if let Some((x, y)) = position {
                        // Re-check RandR topology BEFORE QueryPointer so QueryPointer runs
                        // immediately before BUTTON_PRESS with no intervening round-trip.
                        verify_topology_unchanged_before_press(conn, root, expected_ts, cancelled)?;
                        verify_pointer_position(
                            conn,
                            root,
                            x,
                            y,
                            "X11 pointer did not reach the requested click destination",
                        )?;
                        if drain_topology_change_events(conn, root).map_err(CheckError::Transport)? {
                            return Err(CheckError::Protocol(PlatformError::Capture(
                                "X11 RandR configuration changed during the input check".into(),
                            )));
                        }
                    } else if idx > 0 {
                        verify_topology_unchanged_before_press(conn, root, expected_ts, cancelled)?;
                        verify_pointer_in_bounds(conn, root, bounds)?;
                        if drain_topology_change_events(conn, root).map_err(CheckError::Transport)? {
                            return Err(CheckError::Protocol(PlatformError::Capture(
                                "X11 RandR configuration changed during the input check".into(),
                            )));
                        }
                    }
                    check_pointer_cancelled(cancelled)?;
                    send_checked_button_press_release(conn, button, button_may_be_down)?;
                }
            }
            X11VerifiedPointerAction::Drag { from_x, from_y, to_x, to_y, button } => {
                let start_motion = fake_pointer_motion(conn, root, from_x, from_y).map_err(CheckError::Transport)?;
                check_xtest_cookies(conn, vec![start_motion])?;
                verify_topology_unchanged_before_press(conn, root, expected_ts, cancelled)?;
                verify_pointer_position(
                    conn,
                    root,
                    from_x,
                    from_y,
                    "X11 pointer did not reach the requested drag start",
                )?;
                if drain_topology_change_events(conn, root).map_err(CheckError::Transport)? {
                    return Err(CheckError::Protocol(PlatformError::Capture(
                        "X11 RandR configuration changed during the input check".into(),
                    )));
                }
                check_pointer_cancelled(cancelled)?;
                let written_before_press = conn.stream().bytes_written();
                let press = match fake_pointer_button(conn, true, button) {
                    Ok(cookie) => cookie,
                    Err(err) => {
                        if conn.stream().bytes_written() > written_before_press {
                            *button_may_be_down = Some(button);
                        }
                        return Err(CheckError::Transport(err));
                    }
                };
                match press.check() {
                    Ok(()) => {
                        *button_may_be_down = Some(button);
                    }
                    Err(ReplyError::X11Error(err)) => {
                        return Err(CheckError::Protocol(PlatformError::Input(format!(
                            "X11 XTest pointer injection failed: {err:?}"
                        ))));
                    }
                    Err(ReplyError::ConnectionError(err)) => {
                        if conn.stream().bytes_written() > written_before_press {
                            *button_may_be_down = Some(button);
                        }
                        return Err(CheckError::Transport(PlatformError::Input(format!(
                            "X11 XTest pointer injection failed: {err}"
                        ))));
                    }
                }
                check_pointer_cancelled(cancelled)?;
                let move_to = fake_pointer_motion(conn, root, to_x, to_y).map_err(CheckError::Transport)?;
                let release = fake_pointer_button(conn, false, button).map_err(CheckError::Transport)?;
                conn.sync()
                    .map_err(|e| CheckError::Transport(PlatformError::Input(format!("X11 XTest sync failed: {e}"))))?;
                let move_err = match move_to.check() {
                    Ok(()) => None,
                    Err(ReplyError::X11Error(err)) => Some(CheckError::Protocol(PlatformError::Input(format!(
                        "X11 XTest pointer injection failed: {err:?}"
                    )))),
                    Err(ReplyError::ConnectionError(err)) => {
                        return Err(CheckError::Transport(PlatformError::Input(format!(
                            "X11 XTest pointer injection failed: {err}"
                        ))));
                    }
                };
                match release.check() {
                    Ok(()) => {
                        *button_may_be_down = None;
                        if let Some(err) = move_err {
                            return Err(err);
                        }
                    }
                    Err(ReplyError::X11Error(err)) => {
                        return Err(move_err.unwrap_or_else(|| {
                            CheckError::Protocol(PlatformError::Input(format!(
                                "X11 XTest pointer injection failed: {err:?}"
                            )))
                        }));
                    }
                    Err(ReplyError::ConnectionError(err)) => {
                        return Err(CheckError::Transport(PlatformError::Input(format!(
                            "X11 XTest pointer injection failed: {err}"
                        ))));
                    }
                }
            }
            X11VerifiedPointerAction::Scroll { bounds, dy, dx } => {
                let yield_at = Instant::now() + SCROLL_YIELD_AFTER;
                let buttons = std::iter::repeat_n(if dy > 0 { 5 } else { 4 }, dy.unsigned_abs() as usize)
                    .chain(std::iter::repeat_n(if dx > 0 { 7 } else { 6 }, dx.unsigned_abs() as usize));
                for (sent, button) in buttons.skip(scroll_offset).enumerate() {
                    if sent > 0 {
                        if sent == SCROLL_TICKS_PER_GRAB || Instant::now() >= yield_at {
                            return Ok(Some(scroll_offset + sent));
                        }
                        verify_topology_unchanged_before_press(conn, root, expected_ts, cancelled)?;
                        verify_pointer_in_bounds(conn, root, bounds)?;
                        if drain_topology_change_events(conn, root).map_err(CheckError::Transport)? {
                            return Err(CheckError::Protocol(PlatformError::Capture(
                                "X11 RandR configuration changed during the input check".into(),
                            )));
                        }
                    }
                    check_pointer_cancelled(cancelled)?;
                    send_checked_button_press_release(conn, button, button_may_be_down)?;
                }
            }
        }
        Ok(None)
    }

    pub(crate) fn release_x11_button(display: &str, button: u8) -> Result<(), PlatformError> {
        let deadline = Instant::now() + X11_RELEASE_CLEANUP_TIMEOUT;
        let (conn, _, _) = connect_x11_to(Some(display), deadline)?;
        let cookie = fake_pointer_button(&conn, false, button)?;
        cookie.check().map_err(|e| PlatformError::Input(format!("X11 XTest button release failed: {e}")))?;
        Ok(())
    }

    pub(crate) fn x11_dispatch_pointer<F>(
        display: &str,
        output: u32,
        query_pointer: bool,
        read_windows: bool,
        deadline: Instant,
        cancelled: Arc<AtomicBool>,
        validate: F,
    ) -> Result<(), X11DispatchError>
    where
        F: FnMut(&X11InputSnapshot, Option<(i32, i32)>) -> Result<X11VerifiedPointerAction, PlatformError>,
    {
        if cancelled.load(Ordering::Acquire) {
            return Err(X11DispatchError {
                error: PlatformError::Input("pf command cancelled".into()),
                unreleased_button: None,
            });
        }
        let initial_deadline = deadline.min(Instant::now() + X11_LAYOUT_TIMEOUT);
        let (conn, screen_num, _) =
            connect_x11_to_cancellable(Some(display), initial_deadline, Some(Arc::clone(&cancelled)))
                .map_err(|error| X11DispatchError { error, unreleased_button: None })?;
        let outcome = x11_dispatch_pointer_on_connection(
            &conn,
            screen_num,
            output,
            query_pointer,
            read_windows,
            &cancelled,
            deadline,
            validate,
        );
        // Drop the primary connection first so any unsent buffered requests are discarded and
        // GrabServer is unconditionally released before any button-release recovery connects.
        drop(conn);
        match outcome {
            Ok(()) => Ok(()),
            Err((err, maybe_button)) => {
                let Some(button) = maybe_button else {
                    return Err(X11DispatchError { error: err, unreleased_button: None });
                };
                match release_x11_button(display, button) {
                    Ok(()) => Err(X11DispatchError { error: err, unreleased_button: None }),
                    Err(release_err) => Err(X11DispatchError {
                        error: PlatformError::Input(format!(
                            "{err}; failed to confirm release of X11 button {button}: {release_err}"
                        )),
                        unreleased_button: Some(button),
                    }),
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn x11_dispatch_pointer_on_connection<F>(
        conn: &RustConnection<DeadlineStream>,
        screen_num: usize,
        output: u32,
        query_pointer: bool,
        read_windows: bool,
        cancelled: &AtomicBool,
        deadline: Instant,
        mut validate: F,
    ) -> Result<(), (PlatformError, Option<u8>)>
    where
        F: FnMut(&X11InputSnapshot, Option<(i32, i32)>) -> Result<X11VerifiedPointerAction, PlatformError>,
    {
        if cancelled.load(Ordering::Acquire) {
            return Err((PlatformError::Input("pf command cancelled".into()), None));
        }
        let root = conn.setup().roots.get(screen_num).ok_or((PlatformError::NoDisplay, None))?.root;
        let xtest_version = xtest::get_version(conn, 2, 2)
            .map_err(|e| (PlatformError::Input(format!("X11 XTest GetVersion send failed: {e}")), None))?
            .reply()
            .map_err(|e| (PlatformError::Input(format!("X11 XTest GetVersion reply failed: {e}")), None))?;
        if xtest_version.major_version < 2 {
            return Err((
                PlatformError::Input(format!(
                    "X11 XTest extension version {}.{} is unsupported for synchronized pointer input",
                    xtest_version.major_version, xtest_version.minor_version
                )),
                None,
            ));
        }
        subscribe_topology_events(conn, root, EventMask::PROPERTY_CHANGE).map_err(|e| (e, None))?;
        let reader = read_windows.then(|| X11WindowReader::new(conn, screen_num));
        let reads = X11Reads { output, pointer: query_pointer, windows: reader.as_ref() };
        let mut scroll_offset = 0;
        let mut previous_ts = None;
        loop {
            if cancelled.load(Ordering::Acquire) {
                return Err((PlatformError::Input("pf command cancelled".into()), None));
            }
            let (grab, expected_ts, verified) =
                verify_pointer_under_grab(conn, screen_num, root, &reads, previous_ts, &mut validate)
                    .map_err(|e| (e, None))?;
            if cancelled.load(Ordering::Acquire) {
                let _ = grab.release();
                return Err((PlatformError::Input("pf command cancelled".into()), None));
            }
            let mut button_may_be_down = None;
            match inject_x11_pointer_action(
                conn,
                root,
                expected_ts,
                cancelled,
                verified,
                scroll_offset,
                &mut button_may_be_down,
            ) {
                Ok(next_tick) => {
                    grab.release().map_err(|e| (e, None))?;
                    if cancelled.load(Ordering::Acquire) {
                        return Err((PlatformError::Input("pf command cancelled".into()), None));
                    }
                    let Some(offset) = next_tick else { return Ok(()) };
                    scroll_offset = offset;
                    previous_ts = Some(expected_ts);
                    conn.stream().set_deadline(deadline.min(Instant::now() + X11_LAYOUT_TIMEOUT));
                    conn.sync()
                        .map_err(|e| (PlatformError::Input(format!("X11 UngrabServer sync failed: {e}")), None))?;
                }
                Err(CheckError::Protocol(err)) => {
                    if let Some(button) = button_may_be_down
                        && fake_pointer_button(conn, false, button)
                            .and_then(|c| {
                                c.check().map_err(|e| PlatformError::Input(format!("X11 button release failed: {e}")))
                            })
                            .is_ok()
                    {
                        button_may_be_down = None;
                    }
                    let _ = grab.release();
                    return Err((err, button_may_be_down));
                }
                Err(CheckError::Transport(err)) => {
                    // Never flush buffered unsent input on a transport/timeout error; dropping the
                    // connection discards x11rb's write buffer and drops GrabServer on the server.
                    return Err((err, button_may_be_down));
                }
            }
        }
    }

    /// What a grab reads besides the output layout: the selected output, the pointer, and the
    /// window stack through a reader made on the same connection.
    struct X11Reads<'a> {
        output: u32,
        pointer: bool,
        windows: Option<&'a Result<X11WindowReader, String>>,
    }

    fn verify_pointer_under_grab<'c, F>(
        conn: &'c RustConnection<DeadlineStream>,
        screen_num: usize,
        root: Window,
        reads: &X11Reads<'_>,
        previous_ts: Option<RandrTimestamps>,
        validate: F,
    ) -> Result<(X11ServerGrab<'c>, RandrTimestamps, X11VerifiedPointerAction), PlatformError>
    where
        F: FnOnce(&X11InputSnapshot, Option<(i32, i32)>) -> Result<X11VerifiedPointerAction, PlatformError>,
    {
        let grab = X11ServerGrab::acquire(conn)?;
        let changed_between_grabs = drain_topology_change_events(conn, root)?;

        if let Err(err) = check_pointer_ungrabbed(conn, root) {
            if matches!(err, CheckError::Protocol(_)) {
                let _ = grab.release();
            }
            return Err(err.into_error());
        }

        let resources = randr::get_screen_resources_current(conn, root)
            .map_err(|e| PlatformError::Capture(format!("X11 RandR GetScreenResourcesCurrent send failed: {e}")))?
            .reply()
            .map_err(|e| PlatformError::Capture(format!("X11 RandR GetScreenResourcesCurrent reply failed: {e}")))?;
        let root_geom = xproto::get_geometry(conn, root)
            .map_err(|e| PlatformError::Capture(format!("X11 GetGeometry send failed: {e}")))?
            .reply()
            .map_err(|e| PlatformError::Capture(format!("X11 GetGeometry reply failed: {e}")))?;
        let layout = list_x11_displays_on_connection(conn, screen_num)?;
        let mut active_outputs = Vec::new();
        let mut selected_connected = false;
        for &id in &resources.outputs {
            let info = randr::get_output_info(conn, id, resources.config_timestamp)
                .map_err(|e| PlatformError::Capture(format!("X11 RandR GetOutputInfo send failed: {e}")))?
                .reply()
                .map_err(|e| PlatformError::Capture(format!("X11 RandR GetOutputInfo reply failed: {e}")))?;
            if info.status != randr::SetConfig::SUCCESS {
                let _ = grab.release();
                return Err(PlatformError::Capture("X11 RandR configuration changed during the input check".into()));
            }
            if info.crtc != 0 {
                active_outputs.push(id);
                selected_connected |= id == reads.output && info.connection == randr::Connection::CONNECTED;
            }
        }
        let crtc = if selected_connected && layout.displays.iter().any(|display| display.id == reads.output) {
            query_output_crtc_rect(conn, reads.output, resources.config_timestamp)?
        } else {
            None
        };
        let expected_ts =
            RandrTimestamps { timestamp: resources.timestamp, config_timestamp: resources.config_timestamp };
        let changed = previous_ts.is_some_and(|ts| changed_between_grabs || ts != expected_ts)
            || query_randr_timestamps(conn, root)? != expected_ts;
        if changed || drain_topology_change_events(conn, root)? {
            let _ = grab.release();
            return Err(PlatformError::Capture("X11 RandR configuration changed during the input check".into()));
        }
        let pointer = if reads.pointer {
            let reply = xproto::query_pointer(conn, root)
                .map_err(|e| PlatformError::Input(format!("X11 QueryPointer send failed: {e}")))?
                .reply()
                .map_err(|e| PlatformError::Input(format!("X11 QueryPointer reply failed: {e}")))?;
            if drain_topology_change_events(conn, root)? {
                let _ = grab.release();
                return Err(PlatformError::Capture("X11 RandR configuration changed during the input check".into()));
            }
            (reply.same_screen && reply.root == root).then_some((i32::from(reply.root_x), i32::from(reply.root_y)))
        } else {
            None
        };

        let windows = reads.windows.map(|reader| match reader {
            Ok(reader) => reader.read(conn, &layout.displays),
            Err(reason) => Err(reason.clone()),
        });
        let snapshot = X11InputSnapshot {
            layout,
            crtc,
            active_outputs,
            root_size: Some((u32::from(root_geom.width), u32::from(root_geom.height))),
            windows,
        };
        let verified = match validate(&snapshot, pointer) {
            Ok(action) => action,
            Err(err) => {
                let _ = grab.release();
                return Err(err);
            }
        };
        Ok((grab, expected_ts, verified))
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct RandrTimestamps {
        pub(super) timestamp: u32,
        pub(super) config_timestamp: u32,
    }

    fn query_randr_timestamps(
        conn: &RustConnection<DeadlineStream>,
        root: Window,
    ) -> Result<RandrTimestamps, PlatformError> {
        let reply = randr::get_screen_resources_current(conn, root)
            .map_err(|e| PlatformError::Capture(format!("X11 RandR GetScreenResourcesCurrent send failed: {e}")))?
            .reply()
            .map_err(|e| PlatformError::Capture(format!("X11 RandR GetScreenResourcesCurrent reply failed: {e}")))?;
        Ok(RandrTimestamps { timestamp: reply.timestamp, config_timestamp: reply.config_timestamp })
    }

    /// Validates that a RandR monitor's rectangle matches its bound output's active CRTC scanout
    /// bounds so a manually defined monitor (`xrandr --setmonitor`) cannot silently expose pixels
    /// from an adjacent output.
    pub(super) fn verify_output_crtc_bounds(
        display: &DisplayInfo,
        crtc_rect: Option<(i32, i32, u32, u32)>,
    ) -> Result<(), PlatformError> {
        let Some((cx, cy, cw, ch)) = crtc_rect else {
            return Err(PlatformError::Capture(format!(
                "X11 RandR output {:?} (id={}) has no active CRTC scanout",
                display.name, display.id
            )));
        };
        if (display.x, display.y, display.width, display.height) != (cx, cy, cw, ch) {
            return Err(PlatformError::Capture(format!(
                "X11 RandR monitor {:?} rect ({},{} {}x{}) does not match output CRTC scanout ({},{} {}x{}); \
                 refusing capture that may span another output",
                display.name, display.x, display.y, display.width, display.height, cx, cy, cw, ch
            )));
        }
        Ok(())
    }

    pub(super) fn is_identity_transform(t: &render::Transform) -> bool {
        t.matrix11 > 0
            && t.matrix11 == t.matrix22
            && t.matrix22 == t.matrix33
            && t.matrix12 == 0
            && t.matrix13 == 0
            && t.matrix21 == 0
            && t.matrix23 == 0
            && t.matrix31 == 0
            && t.matrix32 == 0
    }

    fn query_output_crtc_rect(
        conn: &RustConnection<DeadlineStream>,
        output: u32,
        config_timestamp: u32,
    ) -> Result<Option<(i32, i32, u32, u32)>, PlatformError> {
        let out_info = randr::get_output_info(conn, output, config_timestamp)
            .map_err(|e| PlatformError::Capture(format!("X11 RandR GetOutputInfo send failed: {e}")))?
            .reply()
            .map_err(|e| PlatformError::Capture(format!("X11 RandR GetOutputInfo reply failed: {e}")))?;
        if out_info.status != randr::SetConfig::SUCCESS {
            return Err(PlatformError::Capture("X11 RandR configuration changed during topology check".into()));
        }
        if out_info.crtc == 0 {
            return Ok(None);
        }
        let crtc_info = randr::get_crtc_info(conn, out_info.crtc, config_timestamp)
            .map_err(|e| PlatformError::Capture(format!("X11 RandR GetCrtcInfo send failed: {e}")))?
            .reply()
            .map_err(|e| PlatformError::Capture(format!("X11 RandR GetCrtcInfo reply failed: {e}")))?;
        if crtc_info.status != randr::SetConfig::SUCCESS {
            return Err(PlatformError::Capture("X11 RandR configuration changed during topology check".into()));
        }
        if !crtc_info.outputs.contains(&output) || crtc_info.width == 0 || crtc_info.height == 0 {
            return Ok(None);
        }
        let panning = randr::get_panning(conn, out_info.crtc)
            .map_err(|e| PlatformError::Capture(format!("X11 RandR GetPanning send failed: {e}")))?
            .reply()
            .map_err(|e| PlatformError::Capture(format!("X11 RandR GetPanning reply failed: {e}")))?;
        if panning.width != 0 || panning.height != 0 {
            return Err(PlatformError::Capture(format!(
                "X11 RandR CRTC {} has active panning ({}x{}); refusing capture outside verified viewport",
                out_info.crtc, panning.width, panning.height
            )));
        }
        let transform = randr::get_crtc_transform(conn, out_info.crtc)
            .map_err(|e| PlatformError::Capture(format!("X11 RandR GetCrtcTransform send failed: {e}")))?
            .reply()
            .map_err(|e| PlatformError::Capture(format!("X11 RandR GetCrtcTransform reply failed: {e}")))?;
        if transform.has_transforms && !is_identity_transform(&transform.current_transform) {
            return Err(PlatformError::Capture(format!(
                "X11 RandR CRTC {} has a non-identity transform; refusing capture with unverified framebuffer footprint",
                out_info.crtc
            )));
        }
        Ok(Some((
            i32::from(crtc_info.x),
            i32::from(crtc_info.y),
            u32::from(crtc_info.width),
            u32::from(crtc_info.height),
        )))
    }

    fn drain_topology_change_events(
        conn: &RustConnection<DeadlineStream>,
        root: Window,
    ) -> Result<bool, PlatformError> {
        let mut saw_change = false;
        while let Some(event) =
            conn.poll_for_event().map_err(|e| PlatformError::Capture(format!("X11 event poll failed: {e}")))?
        {
            match event {
                Event::RandrScreenChangeNotify(_) | Event::RandrNotify(_) => saw_change = true,
                Event::ConfigureNotify(ev) if ev.window == root => saw_change = true,
                Event::PropertyNotify(ev) if ev.window == root && ev.atom == u32::from(AtomEnum::RESOURCE_MANAGER) => {
                    saw_change = true
                }
                _ => {}
            }
        }
        Ok(saw_change)
    }

    struct XShmSegment {
        seg: shm::Seg,
        ptr: *mut libc::c_void,
        len: usize,
        attached: bool,
    }

    // SAFETY: XShmSegment exclusively owns its SysV shared memory mapping and is only read or
    // detached through `&self`/`&mut self`.
    unsafe impl Send for XShmSegment {}

    impl XShmSegment {
        fn try_create(conn: &RustConnection<DeadlineStream>, byte_len: usize) -> Option<Self> {
            let version = match shm::query_version(conn) {
                Ok(cookie) => cookie.reply().ok()?,
                Err(_) => return None,
            };
            if version.major_version == 0 || byte_len == 0 {
                return None;
            }

            // SAFETY: shmget allocates a private SysV shared-memory segment owned by this user.
            let shm_id = unsafe { libc::shmget(libc::IPC_PRIVATE, byte_len, libc::IPC_CREAT | 0o600) };
            if shm_id < 0 {
                tracing::debug!(
                    "XShm shmget({byte_len}) failed: {}; falling back to GetImage",
                    std::io::Error::last_os_error()
                );
                return None;
            }

            // SAFETY: shmat attaches the segment we just created with read/write permissions.
            let ptr = unsafe { libc::shmat(shm_id, std::ptr::null(), 0) };
            if ptr == (-1isize as *mut libc::c_void) {
                tracing::debug!("XShm shmat failed: {}; falling back to GetImage", std::io::Error::last_os_error());
                // SAFETY: shm_id was allocated above and is unused after shmat failure.
                unsafe {
                    libc::shmctl(shm_id, libc::IPC_RMID, std::ptr::null_mut());
                }
                return None;
            }

            // On Linux, marking IPC_RMID immediately after local `shmat` (before the X server
            // round-trip) lets the X server attach while our process holds the mapping and
            // guarantees kernel cleanup even if SIGKILL arrives during `shm::attach`.
            // SAFETY: shm_id is valid and mapped locally above.
            let rmid_rc = unsafe { libc::shmctl(shm_id, libc::IPC_RMID, std::ptr::null_mut()) };
            if rmid_rc != 0 {
                tracing::debug!(
                    "XShm shmctl(IPC_RMID) failed: {}; falling back to GetImage",
                    std::io::Error::last_os_error()
                );
                // SAFETY: ptr was returned by shmat above.
                unsafe {
                    libc::shmdt(ptr);
                }
                return None;
            }

            let seg = match conn.generate_id() {
                Ok(id) => id,
                Err(_) => {
                    // SAFETY: ptr was returned by shmat above.
                    unsafe {
                        libc::shmdt(ptr);
                    }
                    return None;
                }
            };

            let Ok(shmid_u32) = u32::try_from(shm_id) else {
                // SAFETY: ptr was returned by shmat above.
                unsafe {
                    libc::shmdt(ptr);
                }
                return None;
            };

            let attach_ok = shm::attach(conn, seg, shmid_u32, false).is_ok_and(|cookie| cookie.check().is_ok());
            if !attach_ok {
                tracing::debug!("XShm attach rejected by X server; falling back to GetImage");
                // SAFETY: ptr was returned by shmat above.
                unsafe {
                    libc::shmdt(ptr);
                }
                return None;
            }

            Some(Self { seg, ptr, len: byte_len, attached: true })
        }

        fn detach(&mut self, conn: &RustConnection<DeadlineStream>, deadline: &SharedDeadline) {
            if self.attached {
                deadline.set(Instant::now() + X11_DETACH_TIMEOUT);
                let _ = shm::detach(conn, self.seg);
                let _ = conn.flush();
                self.attached = false;
            }
        }

        fn as_slice(&self) -> &[u8] {
            // SAFETY: ptr points to a valid attached shared memory mapping of self.len bytes
            // that remains mapped until Drop.
            unsafe { std::slice::from_raw_parts(self.ptr.cast::<u8>(), self.len) }
        }
    }

    impl Drop for XShmSegment {
        fn drop(&mut self) {
            if !self.ptr.is_null() {
                // SAFETY: ptr was returned by shmat and is detached exactly once here.
                unsafe {
                    libc::shmdt(self.ptr);
                }
                self.ptr = std::ptr::null_mut();
            }
        }
    }

    struct X11CaptureBackend {
        conn: Option<RustConnection<DeadlineStream>>,
        deadline: SharedDeadline,
        screen_num: usize,
        root: Window,
        bound_display: DisplayInfo,
        rect: CaptureRect,
        layout: X11PixelLayout,
        shm: Option<XShmSegment>,
    }

    impl X11CaptureBackend {
        fn verify_live_topology(
            &self,
            conn: &RustConnection<DeadlineStream>,
        ) -> Result<(RandrTimestamps, DisplayInfo), PlatformError> {
            let timestamps = query_randr_timestamps(conn, self.root)?;
            let root_geom = xproto::get_geometry(conn, self.root)
                .map_err(|e| PlatformError::Capture(format!("X11 GetGeometry send failed: {e}")))?
                .reply()
                .map_err(|e| PlatformError::Capture(format!("X11 GetGeometry reply failed: {e}")))?;
            let discovery = list_x11_displays_on_connection(conn, self.screen_num)?;
            let (_, verified_display) = verify_x11_layout_unchanged(
                &discovery,
                &self.bound_display,
                u32::from(root_geom.width),
                u32::from(root_geom.height),
            )?;
            let crtc_rect = query_output_crtc_rect(conn, verified_display.id, timestamps.config_timestamp)?;
            verify_output_crtc_bounds(&verified_display, crtc_rect)?;
            Ok((timestamps, verified_display))
        }

        fn capture_via_get_image(
            conn: &RustConnection<DeadlineStream>,
            root: Window,
            rect: CaptureRect,
            layout: &X11PixelLayout,
        ) -> Result<Vec<u8>, PlatformError> {
            let reply =
                xproto::get_image(conn, ImageFormat::Z_PIXMAP, root, rect.x, rect.y, rect.width, rect.height, u32::MAX)
                    .map_err(|e| PlatformError::Capture(format!("X11 GetImage send failed: {e}")))?
                    .reply()
                    .map_err(|e| PlatformError::Capture(format!("X11 GetImage reply failed: {e}")))?;
            decode_x11_zpixmap_to_rgba(&reply.data, usize::from(rect.width), usize::from(rect.height), layout)
        }
    }

    impl CaptureBackend for X11CaptureBackend {
        fn backend_name(&self) -> &'static str {
            if self.shm.is_some() { "x11-shm" } else { "x11-getimage" }
        }

        fn capture_rgba(&mut self, _cancel: Option<&AtomicBool>) -> Result<CapturedFrame, PlatformError> {
            self.deadline.set(Instant::now() + X11_CAPTURE_TIMEOUT);

            let (ts_before, _) = {
                let conn = self
                    .conn
                    .as_ref()
                    .ok_or_else(|| PlatformError::Capture("X11 capture backend has been stopped".into()))?;
                // Clear notifications from earlier idle intervals before bracketing this capture;
                // `verify_live_topology` below checks whether our bound display still matches.
                let _ = drain_topology_change_events(conn, self.root)?;
                let snapshot = self.verify_live_topology(conn)?;
                if drain_topology_change_events(conn, self.root)? {
                    return Err(PlatformError::Capture(
                        "X11 display topology changed during pre-capture verification; discarding frame".into(),
                    ));
                }
                snapshot
            };

            let rgba = {
                let conn = self
                    .conn
                    .as_ref()
                    .ok_or_else(|| PlatformError::Capture("X11 capture backend has been stopped".into()))?;
                let mut captured = None;
                if let Some(shm_seg) = self.shm.as_mut() {
                    match shm::get_image(
                        conn,
                        self.root,
                        self.rect.x,
                        self.rect.y,
                        self.rect.width,
                        self.rect.height,
                        u32::MAX,
                        u8::from(ImageFormat::Z_PIXMAP),
                        shm_seg.seg,
                        0,
                    ) {
                        Ok(cookie) => match cookie.reply() {
                            Ok(_) => {
                                captured = Some(decode_x11_zpixmap_to_rgba(
                                    shm_seg.as_slice(),
                                    usize::from(self.rect.width),
                                    usize::from(self.rect.height),
                                    &self.layout,
                                )?);
                            }
                            Err(ReplyError::ConnectionError(err)) => {
                                return Err(PlatformError::Capture(format!(
                                    "X11 ShmGetImage connection failed: {err}"
                                )));
                            }
                            Err(ReplyError::X11Error(err)) => {
                                tracing::warn!(
                                    "X11 ShmGetImage returned X11 error ({err:?}); detaching SHM and falling back to GetImage"
                                );
                                shm_seg.detach(conn, &self.deadline);
                                self.shm = None;
                            }
                        },
                        Err(ConnectionError::UnsupportedExtension) => {
                            shm_seg.detach(conn, &self.deadline);
                            self.shm = None;
                        }
                        Err(err) => {
                            return Err(PlatformError::Capture(format!("X11 ShmGetImage request failed: {err}")));
                        }
                    }
                }
                match captured {
                    Some(rgba) => rgba,
                    None => Self::capture_via_get_image(conn, self.root, self.rect, &self.layout)?,
                }
            };

            // Re-verify topology AFTER pixel acquisition so a concurrent monitor swap/reconfigure
            // during GetImage/ShmGetImage discards the uncertain frame instead of forwarding pixels
            // from the wrong monitor.
            let (ts_after, verified_display) = {
                let conn = self
                    .conn
                    .as_ref()
                    .ok_or_else(|| PlatformError::Capture("X11 capture backend has been stopped".into()))?;
                let snapshot = self.verify_live_topology(conn)?;
                if drain_topology_change_events(conn, self.root)? {
                    return Err(PlatformError::Capture(
                        "X11 display topology notification observed during pixel acquisition; discarding uncertain frame"
                            .into(),
                    ));
                }
                snapshot
            };
            if ts_after != ts_before {
                return Err(PlatformError::Capture(
                    "X11 RandR topology changed during pixel acquisition; discarding uncertain frame".into(),
                ));
            }

            Ok(CapturedFrame {
                width: usize::from(self.rect.width),
                height: usize::from(self.rect.height),
                rgba,
                updated_display: Some(verified_display),
                generation: 0,
            })
        }

        fn stop(&mut self) {
            if let Some(conn) = self.conn.take() {
                if let Some(mut shm_seg) = self.shm.take() {
                    shm_seg.detach(&conn, &self.deadline);
                }
                drop(conn);
            } else {
                self.shm = None;
            }
        }
    }

    impl Drop for X11CaptureBackend {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn resolve_x11_pixel_layout(
        conn: &RustConnection<DeadlineStream>,
        screen_num: usize,
    ) -> Result<(Window, u32, u32, X11PixelLayout), PlatformError> {
        let setup = conn.setup();
        let screen = setup.roots.get(screen_num).or_else(|| setup.roots.first()).ok_or(PlatformError::NoDisplay)?;
        let root = screen.root;
        let root_geom = xproto::get_geometry(conn, root)
            .map_err(|e| PlatformError::Capture(format!("X11 GetGeometry send failed: {e}")))?
            .reply()
            .map_err(|e| PlatformError::Capture(format!("X11 GetGeometry reply failed: {e}")))?;
        let root_w = u32::from(root_geom.width);
        let root_h = u32::from(root_geom.height);
        let depth = screen.root_depth;
        let root_visual_id = screen.root_visual;

        let visual = screen
            .allowed_depths
            .iter()
            .filter(|d| d.depth == depth)
            .flat_map(|d| d.visuals.iter())
            .find(|v| v.visual_id == root_visual_id)
            .ok_or_else(|| PlatformError::Capture(format!("X11 root visual {root_visual_id:#x} not found")))?;

        if visual.class != VisualClass::TRUE_COLOR {
            return Err(PlatformError::Capture(format!(
                "unsupported X11 visual class: {:?} (only TrueColor is supported)",
                visual.class
            )));
        }

        let format = setup
            .pixmap_formats
            .iter()
            .find(|f| f.depth == depth)
            .ok_or_else(|| PlatformError::Capture(format!("X11 pixmap format for depth {depth} not found")))?;

        let layout = X11PixelLayout {
            bits_per_pixel: format.bits_per_pixel,
            scanline_pad: format.scanline_pad,
            msb_first: setup.image_byte_order == ImageOrder::MSB_FIRST,
            red: ChannelMask::new(visual.red_mask)?,
            green: ChannelMask::new(visual.green_mask)?,
            blue: ChannelMask::new(visual.blue_mask)?,
        };
        Ok((root, root_w, root_h, layout))
    }

    // SetMonitor and DeleteMonitor emit root ConfigureNotify without advancing RandR timestamps.
    fn subscribe_topology_events(
        conn: &RustConnection<DeadlineStream>,
        root: Window,
        extra: EventMask,
    ) -> Result<(), PlatformError> {
        randr::select_input(
            conn,
            root,
            randr::NotifyMask::SCREEN_CHANGE | randr::NotifyMask::CRTC_CHANGE | randr::NotifyMask::OUTPUT_CHANGE,
        )
        .map_err(|e| PlatformError::Capture(format!("X11 RandR SelectInput send failed: {e}")))?
        .check()
        .map_err(|e| PlatformError::Capture(format!("X11 RandR SelectInput failed: {e}")))?;
        xproto::change_window_attributes(
            conn,
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY | extra),
        )
        .map_err(|e| PlatformError::Capture(format!("X11 root StructureNotify subscribe send failed: {e}")))?
        .check()
        .map_err(|e| PlatformError::Capture(format!("X11 root StructureNotify subscribe failed: {e}")))?;
        Ok(())
    }

    fn open_x11_backend(target: &CaptureTarget, allow_shm: bool) -> Result<OpenedBackend, PlatformError> {
        let deadline_instant = Instant::now() + DISCOVERY_TIMEOUT;
        let (conn, screen_num, shared_deadline) = connect_x11_with_deadline(deadline_instant)?;
        let (root, root_w, root_h, layout) = resolve_x11_pixel_layout(&conn, screen_num)?;
        subscribe_topology_events(&conn, root, EventMask::NO_EVENT)?;
        let bound_timestamps = query_randr_timestamps(&conn, root)?;
        let discovery = list_x11_displays_on_connection(&conn, screen_num)?;
        if !discovery.geometry_authoritative || discovery.coordinate_space != crate::DisplayCoordinateSpace::Physical {
            return Err(PlatformError::Capture(
                "X11 display layout is not authoritative (missing single-output RandR geometry, \
                 multi-output monitor group, overlapping origins, or nonzero screen); refusing \
                 ambiguous X11 capture"
                    .into(),
            ));
        }
        let selected = resolve_capture_target(&discovery, target)?;
        let (rect, verified_display) = verify_x11_layout_unchanged(&discovery, &selected, root_w, root_h)?;
        let crtc_rect = query_output_crtc_rect(&conn, verified_display.id, bound_timestamps.config_timestamp)?;
        verify_output_crtc_bounds(&verified_display, crtc_rect)?;
        // Drain any initial notifications queued before our baseline snapshot.
        let _ = drain_topology_change_events(&conn, root)?;

        let shm = if allow_shm {
            let stride = layout.row_stride(usize::from(rect.width))?;
            let shm_bytes = stride
                .checked_mul(usize::from(rect.height))
                .ok_or_else(|| PlatformError::Capture("X11 SHM buffer size overflow".into()))?;
            XShmSegment::try_create(&conn, shm_bytes)
        } else {
            None
        };
        if shm.is_some() {
            tracing::debug!(
                "Opened X11 MIT-SHM capture for {} ({}x{} @ {},{})",
                verified_display.name,
                rect.width,
                rect.height,
                rect.x,
                rect.y
            );
        } else {
            tracing::debug!(
                "Opened X11 GetImage capture for {} ({}x{} @ {},{})",
                verified_display.name,
                rect.width,
                rect.height,
                rect.x,
                rect.y
            );
        }

        let coordinate_space = discovery.coordinate_space;
        let initial_source_size = (u32::from(rect.width), u32::from(rect.height));
        let backend = X11CaptureBackend {
            conn: Some(conn),
            deadline: shared_deadline,
            screen_num,
            root,
            bound_display: verified_display.clone(),
            rect,
            layout,
            shm,
        };

        Ok(OpenedBackend {
            backend: Box::new(backend),
            display: verified_display,
            coordinate_space,
            initial_source_size,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, VecDeque};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use openh264::decoder::Decoder;
    use openh264::formats::YUVSource;

    use super::*;

    mod privacy;

    type ReceivedAt = Arc<std::sync::Mutex<Option<Instant>>>;

    struct MockBackend {
        frames: VecDeque<Result<CapturedFrame, PlatformError>>,
        stopped: Arc<AtomicBool>,
        received: ReceivedAt,
        newest: Arc<AtomicBool>,
    }

    impl MockBackend {
        fn new(frames: Vec<Result<CapturedFrame, PlatformError>>, stopped: Arc<AtomicBool>) -> Self {
            Self { frames: frames.into(), stopped, received: ReceivedAt::default(), newest: Arc::default() }
        }

        fn receiving(mut self, received: &ReceivedAt, newest: &Arc<AtomicBool>) -> Self {
            self.received = Arc::clone(received);
            self.newest = Arc::clone(newest);
            self
        }
    }

    impl CaptureBackend for MockBackend {
        fn backend_name(&self) -> &'static str {
            "mock"
        }

        fn capture_rgba(&mut self, _cancel: Option<&AtomicBool>) -> Result<CapturedFrame, PlatformError> {
            self.frames.pop_front().unwrap_or_else(|| Err(PlatformError::Capture("mock backend exhausted".into())))
        }

        fn stop(&mut self) {
            self.stopped.store(true, Ordering::SeqCst);
        }

        fn frame_received_at(&self) -> Option<Instant> {
            *self.received.lock().unwrap()
        }

        fn retained_frame_is_newest(&self) -> bool {
            self.newest.load(Ordering::SeqCst)
        }
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn capturer_is_send_on_unix() {
        fn assert_send<T: Send>() {}
        assert_send::<H264ScreenCapturer>();
    }

    fn make_solid_rgba(width: usize, height: usize, r: u8, g: u8, b: u8) -> Vec<u8> {
        let mut buf = vec![0u8; width * height * 4];
        for px in buf.as_chunks_mut::<4>().0 {
            px[0] = r;
            px[1] = g;
            px[2] = b;
            px[3] = 255;
        }
        buf
    }

    fn make_test_pattern_rgba(width: usize, height: usize) -> Vec<u8> {
        let mut buf = vec![0u8; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let idx = (y * width + x) * 4;
                let left = x < width / 2;
                let top = y < height / 2;
                let (r, g, b) = match (left, top) {
                    (true, true) => (240, 20, 20),
                    (false, true) => (20, 230, 20),
                    (true, false) => (20, 30, 240),
                    (false, false) => (240, 240, 20),
                };
                buf[idx] = r;
                buf[idx + 1] = g;
                buf[idx + 2] = b;
                buf[idx + 3] = 255;
            }
        }
        buf
    }

    fn sample_discovery() -> DisplayDiscovery {
        let mut physical_sizes = BTreeMap::new();
        physical_sizes.insert(10, (1920, 1080));
        physical_sizes.insert(20, (2560, 1440));
        DisplayDiscovery {
            displays: vec![
                DisplayInfo {
                    id: 10,
                    name: "DP-1".into(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_factor: 1.0,
                    is_primary: false,
                },
                DisplayInfo {
                    id: 20,
                    name: "HDMI-1".into(),
                    x: 1920,
                    y: 0,
                    width: 1280,
                    height: 720,
                    scale_factor: 2.0,
                    is_primary: true,
                },
            ],
            coordinate_space: DisplayCoordinateSpace::Logical,
            physical_sizes,
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        }
    }

    #[test]
    fn encoded_dimensions_enforce_even_bounds_aspect_ratio_and_level_3_1() {
        assert_eq!(compute_encoded_dimensions(1280, 720, 1280, 4).unwrap(), (1280, 720));
        assert_eq!(compute_encoded_dimensions(1920, 1080, 1280, 4).unwrap(), (1280, 720));
        assert_eq!(compute_encoded_dimensions(2560, 1440, 1280, 4).unwrap(), (1280, 720));
        assert_eq!(compute_encoded_dimensions(1366, 768, 1280, 4).unwrap(), (1280, 720));

        // 16:10 1280x800 @ 4fps exceeds Level 3.1's 3,600 MB limit (80x50=4,000), so it scales
        // down cleanly to fit within 3,600 MBs while preserving aspect ratio.
        let (w1610, h1610) = compute_encoded_dimensions(1280, 800, 1280, 4).unwrap();
        assert_eq!(w1610 % 2, 0);
        assert_eq!(h1610 % 2, 0);
        assert!(w1610.div_ceil(16) * h1610.div_ceil(16) <= H264_LEVEL_3_1_MAX_MACROBLOCKS as usize);
        assert!(((w1610 as f64 / h1610 as f64) - (1280.0 / 800.0)).abs() < 0.02);

        // High fps (60 fps) respects Level 3.1's 108,000 MB/s budget (<= 1,800 MB/frame).
        let (w60, h60) = compute_encoded_dimensions(1280, 720, 1280, 60).unwrap();
        assert!(w60.div_ceil(16) * h60.div_ceil(16) * 60 <= H264_LEVEL_3_1_MAX_MBPS as usize);

        // Extreme aspect ratios respect Level 3.1's per-axis limit (<= 169 MBs = 2704 px).
        let (w_ultra, h_ultra) = compute_encoded_dimensions(3840, 240, 3840, 4).unwrap();
        assert!(w_ultra <= H264_LEVEL_3_1_MAX_AXIS_PX as usize);
        assert!(w_ultra.div_ceil(16) <= 169);
        assert!(w_ultra.div_ceil(16) * h_ultra.div_ceil(16) <= H264_LEVEL_3_1_MAX_MACROBLOCKS as usize);
        let (w_tall, h_tall) = compute_encoded_dimensions(240, 3840, 3840, 4).unwrap();
        assert!(h_tall <= H264_LEVEL_3_1_MAX_AXIS_PX as usize);
        assert!(h_tall.div_ceil(16) <= 169);
        assert!(w_tall.div_ceil(16) * h_tall.div_ceil(16) <= H264_LEVEL_3_1_MAX_MACROBLOCKS as usize);

        // Odd source smaller than max_width still yields even dimensions >= 16.
        let (w, h) = compute_encoded_dimensions(101, 57, 1280, 4).unwrap();
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);
        assert!(w >= 16 && h >= 16);

        // Very small max_width clamps cleanly to >= 16 even dimensions.
        assert_eq!(compute_encoded_dimensions(1280, 720, 32, 4).unwrap(), (32, 18));
        assert_eq!(compute_encoded_dimensions(1280, 720, 12, 4).unwrap(), (16, 16));
        assert_eq!(compute_encoded_dimensions(10, 10, 1280, 4).unwrap(), (16, 16));

        // Large 5K HiDPI source with large or 0 max_width is still capped to Level 3.1 (3,600 MBs).
        let (w5k, h5k) = compute_encoded_dimensions(5120, 2880, 5120, 4).unwrap();
        assert_eq!((w5k, h5k), (1280, 720));
        let (wp, hp) = compute_encoded_dimensions(2880, 5120, 5000, 4).unwrap();
        assert!(wp.div_ceil(16) * hp.div_ceil(16) <= H264_LEVEL_3_1_MAX_MACROBLOCKS as usize);
        let (w0, h0) = compute_encoded_dimensions(1920, 1080, 0, 4).unwrap();
        assert_eq!((w0, h0), (1280, 720));

        // Zero source dimensions error instead of panicking.
        assert!(compute_encoded_dimensions(0, 720, 1280, 4).is_err());
        assert!(compute_encoded_dimensions(1280, 0, 1280, 4).is_err());
    }

    #[test]
    fn triangle_resampler_preserves_uniform_gradients_edges_and_rejects_bad_buffers() {
        let solid = make_solid_rgba(101, 57, 173, 42, 219);
        let out = resample_rgba_triangle(&solid, 101, 57, 64, 36).unwrap();
        assert_eq!(out.len(), 64 * 36 * 4);
        for px in out.as_chunks::<4>().0 {
            assert_eq!(px, &[173, 42, 219, 255]);
        }

        let (sw, sh) = (256, 32);
        let mut grad = vec![0u8; sw * sh * 4];
        for y in 0..sh {
            for x in 0..sw {
                let idx = (y * sw + x) * 4;
                grad[idx] = x as u8;
                grad[idx + 1] = 255 - x as u8;
                grad[idx + 2] = 128;
                grad[idx + 3] = 255;
            }
        }
        let down = resample_rgba_triangle(&grad, sw, sh, 64, 16).unwrap();
        for x in 1..64 {
            let prev = down[(8 * 64 + (x - 1)) * 4];
            let curr = down[(8 * 64 + x) * 4];
            assert!(curr >= prev, "gradient not monotonic at x={x}: {prev} -> {curr}");
        }
        assert!((i32::from(down[(8 * 64 + 32) * 4]) - 128).abs() <= 4);

        let mut split = vec![0u8; 4 * 4 * 4];
        for y in 0..4 {
            for x in 0..4 {
                let v = if x < 2 { 255 } else { 0 };
                let idx = (y * 4 + x) * 4;
                split[idx..idx + 4].copy_from_slice(&[v, v, v, 255]);
            }
        }
        let half = resample_rgba_triangle(&split, 4, 4, 2, 2).unwrap();
        assert!(half[0] >= 200, "left pixel should stay bright, got {}", half[0]);
        assert!(half[4] <= 55, "right pixel should stay dark, got {}", half[4]);

        // 4x HiDPI downscaling of a 1px vertical text stroke must remain visible.
        let (tw, th) = (64, 16);
        let mut stroke = make_solid_rgba(tw, th, 0, 0, 0);
        for y in 0..th {
            let idx = (y * tw + 17) * 4;
            stroke[idx..idx + 4].copy_from_slice(&[255, 255, 255, 255]);
        }
        let down_4x = resample_rgba_triangle(&stroke, tw, th, 16, 16).unwrap();
        let max_luma = (0..16).map(|x| down_4x[(8 * 16 + x) * 4]).max().unwrap();
        assert!(max_luma >= 30, "1px stroke vanished during 4x downscale: max_luma={max_luma}");

        assert!(resample_rgba_triangle(&[0u8; 10], 4, 4, 2, 2).is_err());
        assert!(resample_rgba_triangle(&[], 0, 4, 2, 2).is_err());
        assert!(resample_rgba_triangle(&solid, 101, 57, 0, 36).is_err());
    }

    #[test]
    fn monitor_target_selection_enforces_stable_identity_without_silent_fallback() {
        let discovery = sample_discovery();

        assert_eq!(resolve_capture_target(&discovery, &CaptureTarget::Primary).unwrap().id, 20);
        assert_eq!(resolve_capture_target(&discovery, &CaptureTarget::Index(0)).unwrap().id, 10);
        assert_eq!(resolve_capture_target(&discovery, &CaptureTarget::Index(1)).unwrap().id, 20);
        assert!(resolve_capture_target(&discovery, &CaptureTarget::Index(2)).is_err());

        assert_eq!(resolve_capture_target(&discovery, &CaptureTarget::Id(10)).unwrap().name, "DP-1");
        assert!(resolve_capture_target(&discovery, &CaptureTarget::Id(999)).is_err());

        // Exact (id, name) match succeeds even if geometry moved since discovery.
        let moved_dp1 = DisplayInfo {
            id: 10,
            name: "DP-1".into(),
            x: 500,
            y: 500,
            width: 800,
            height: 600,
            scale_factor: 1.0,
            is_primary: false,
        };
        assert_eq!(resolve_capture_target(&discovery, &CaptureTarget::Display(moved_dp1)).unwrap().id, 10);

        // Reused id with conflicting name is rejected instead of silently binding another monitor.
        let conflicting_name = DisplayInfo {
            id: 10,
            name: "eDP-1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: false,
        };
        assert!(resolve_capture_target(&discovery, &CaptureTarget::Display(conflicting_name)).is_err());

        // Same rectangle with different id and name is rejected (no silent rectangle fallback).
        let stale_rect_only = DisplayInfo {
            id: 99,
            name: "OLD-MON".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: false,
        };
        assert!(resolve_capture_target(&discovery, &CaptureTarget::Display(stale_rect_only)).is_err());

        // Blank name is rejected when strict verified identity matching is required.
        let blank_name = DisplayInfo {
            id: 10,
            name: "   ".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: false,
        };
        assert!(resolve_capture_target(&discovery, &CaptureTarget::Display(blank_name)).is_err());

        let mut ambiguous = discovery.clone();
        let duplicate = discovery.displays[0].clone();
        ambiguous.displays.push(duplicate.clone());
        assert!(resolve_capture_target(&ambiguous, &CaptureTarget::Display(duplicate)).is_err());

        let empty = DisplayDiscovery {
            displays: vec![],
            coordinate_space: DisplayCoordinateSpace::Physical,
            physical_sizes: BTreeMap::new(),
            geometry_authoritative: false,
            wayland_hidpi_geometry_authoritative: false,
        };
        assert!(matches!(resolve_capture_target(&empty, &CaptureTarget::Primary), Err(PlatformError::NoDisplay)));
    }

    fn capturer_for_generations(generations: impl IntoIterator<Item = u64>) -> H264ScreenCapturer {
        let frames = generations
            .into_iter()
            .map(|generation| {
                Ok(CapturedFrame {
                    width: 320,
                    height: 180,
                    rgba: make_test_pattern_rgba(320, 180),
                    updated_display: None,
                    generation,
                })
            })
            .collect();
        let display = DisplayInfo {
            id: 1,
            name: "Test-1".into(),
            x: 0,
            y: 0,
            width: 320,
            height: 180,
            scale_factor: 1.0,
            is_primary: true,
        };
        H264ScreenCapturer::from_opened(
            OpenedBackend {
                backend: Box::new(MockBackend::new(frames, Arc::new(AtomicBool::new(false)))),
                display,
                coordinate_space: DisplayCoordinateSpace::Physical,
                initial_source_size: (320, 180),
            },
            320,
            4,
        )
        .unwrap()
    }

    #[test]
    fn request_keyframe_emits_independently_decodable_idr_after_probe_frame() {
        let mut capturer = capturer_for_generations([0; 10]);
        let probe = capturer.capture_and_encode().unwrap();
        assert!(probe.is_keyframe);
        drop(probe);

        capturer.request_keyframe();
        assert_independent_idr_and_cadence(&mut capturer);
    }

    #[test]
    fn new_generation_at_same_size_restarts_with_independently_decodable_idr() {
        let mut capturer = capturer_for_generations([1, 1].into_iter().chain([3; 9]));
        assert!(capturer.capture_and_encode().unwrap().is_keyframe);
        assert!(!capturer.capture_and_encode().unwrap().is_keyframe);
        assert_independent_idr_and_cadence(&mut capturer);
    }

    #[test]
    fn annotations_reach_the_decoded_stream_until_cleared() {
        use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, InkCommand, InkGesture, InkTool};

        let ink = |tool, points: &[(f64, f64)], text: Option<&str>, color: Option<&str>| {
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
        };
        let pixel = |rgb: &[u8], x: usize, y: usize| {
            let i = (y * 1280 + x) * 3;
            [rgb[i], rgb[i + 1], rgb[i + 2]]
        };
        let background = |[r, g, b]: [u8; 3]| [r, g, b].iter().all(|c| c.abs_diff(40) <= 20);
        for (width, height) in [(1280, 720), (2560, 1440)] {
            let frames = (0..2)
                .map(|_| {
                    Ok(CapturedFrame {
                        width,
                        height,
                        rgba: make_solid_rgba(width, height, 40, 40, 40),
                        updated_display: None,
                        generation: 0,
                    })
                })
                .collect();
            let display = DisplayInfo {
                id: 1,
                name: "Test-1".into(),
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
                scale_factor: width as f32 / 1280.0,
                is_primary: true,
            };
            let mut capturer = H264ScreenCapturer::from_opened(
                OpenedBackend {
                    backend: Box::new(MockBackend::new(frames, Arc::new(AtomicBool::new(false)))),
                    display,
                    coordinate_space: DisplayCoordinateSpace::Logical,
                    initial_source_size: (width as u32, height as u32),
                },
                1280,
                4,
            )
            .unwrap();
            let overlay = Arc::new(OverlayState::new());
            capturer.set_annotations(Arc::clone(&overlay));
            overlay.apply_command(&ink(InkTool::Text1, &[(850.0, 660.0)], Some("Click here"), None));
            overlay.apply_command(&ink(InkTool::Pen, &[(850.0, 700.0), (920.0, 700.0)], None, Some("#0000ff")));

            let mut decoder = Decoder::new().unwrap();
            let mut decode = |capturer: &mut H264ScreenCapturer| {
                let frame = capturer.capture_and_encode().unwrap();
                assert_eq!((frame.width, frame.height), (1280, 720));
                let yuv = decoder.decode(&frame.annex_b).unwrap().expect("decodable frame");
                let mut rgb = vec![0; 1280 * 720 * 3];
                yuv.write_rgb8(&mut rgb);
                rgb
            };

            let drawn = decode(&mut capturer);
            for x in (856..=914).step_by(6) {
                let [r, g, b] = pixel(&drawn, x, 700);
                assert!(
                    b > 180 && r < 90 && g < 90,
                    "{width}x{height}: stroke at ({x}, 700) decoded as ({r}, {g}, {b})"
                );
                assert!(background(pixel(&drawn, x, 690)), "{width}x{height}: ({x}, 690) changed");
            }
            let callout = (660..684)
                .flat_map(|y| (850..940).map(move |x| (x, y)))
                .filter(|&(x, y)| {
                    let [r, _, b] = pixel(&drawn, x, y);
                    b > 120 && b > r.saturating_add(50)
                })
                .count();
            assert!(callout > 60, "{width}x{height}: {callout} callout pixels decoded");
            for (x, y) in [(845, 655), (840, 670), (800, 700), (885, 640)] {
                assert!(background(pixel(&drawn, x, y)), "{width}x{height}: ({x}, {y}) changed");
            }

            overlay.apply_command(&CommandBody::empty(CommandKind::ClearAnnotations));
            let cleared = decode(&mut capturer);
            for (x, y) in [(856, 700), (885, 700), (914, 700), (860, 670), (880, 672)] {
                assert!(background(pixel(&cleared, x, y)), "{width}x{height}: ({x}, {y}) kept an annotation");
            }
        }
    }

    #[test]
    fn a_showing_desktop_overlay_keeps_annotations_out_of_the_frames() {
        use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, CommandStyle};

        struct ClosingMidCapture {
            inner: MockBackend,
            link: OverlayLink,
            captures: usize,
            before_close: Instant,
        }

        impl CaptureBackend for ClosingMidCapture {
            fn backend_name(&self) -> &'static str {
                "mock"
            }

            fn capture_rgba(&mut self, cancel: Option<&AtomicBool>) -> Result<CapturedFrame, PlatformError> {
                self.captures += 1;
                if self.captures == 3 {
                    self.link.show(false);
                }
                self.inner.capture_rgba(cancel)
            }

            fn stop(&mut self) {
                self.inner.stop();
            }

            fn frame_received_at(&self) -> Option<Instant> {
                match self.captures {
                    5 => Some(self.before_close),
                    6.. => Some(Instant::now()),
                    _ => None,
                }
            }
        }

        let overlay = Arc::new(OverlayState::new());
        let mut fill = CommandBody::empty(CommandKind::Fill);
        fill.from = Some(CommandPoint { x: 0.25, y: 0.25 });
        fill.to = Some(CommandPoint { x: 0.75, y: 0.75 });
        fill.style = Some(CommandStyle { color: Some("#0000ff".into()), ..Default::default() });
        overlay.apply_command(&fill);
        let mut with_window = make_solid_rgba(320, 180, 40, 40, 40);
        Annotations::new(Arc::clone(&overlay)).paint(&mut with_window, 320, 180, (320, 180));
        let frames = (0..12)
            .map(|index| {
                Ok(CapturedFrame {
                    width: 320,
                    height: 180,
                    rgba: if [5, 7, 8, 9, 10].contains(&index) {
                        with_window.clone()
                    } else {
                        make_solid_rgba(320, 180, 40, 40, 40)
                    },
                    updated_display: None,
                    generation: 0,
                })
            })
            .collect();
        let display = DisplayInfo {
            id: 1,
            name: "Test-1".into(),
            x: 0,
            y: 0,
            width: 320,
            height: 180,
            scale_factor: 1.0,
            is_primary: true,
        };
        let link = OverlayLink::new(PictureSize { width: 1, height: 1 });
        let backend = ClosingMidCapture {
            inner: MockBackend::new(frames, Arc::new(AtomicBool::new(false))),
            link: link.clone(),
            captures: 0,
            before_close: Instant::now(),
        };
        let mut capturer = H264ScreenCapturer::from_opened(
            OpenedBackend {
                backend: Box::new(backend),
                display,
                coordinate_space: DisplayCoordinateSpace::Physical,
                initial_source_size: (320, 180),
            },
            320,
            4,
        )
        .unwrap();
        capturer.set_annotations(Arc::clone(&overlay));
        capturer.set_desktop_overlay(link.clone());

        let mut decoder = Decoder::new().unwrap();
        let mut center = |capturer: &mut H264ScreenCapturer| {
            let frame = capturer.capture_and_encode().unwrap();
            let yuv = decoder.decode(&frame.annex_b).unwrap().expect("decodable frame");
            let mut rgb = vec![0; 320 * 180 * 3];
            yuv.write_rgb8(&mut rgb);
            let i = (90 * 320 + 160) * 3;
            [rgb[i], rgb[i + 1], rgb[i + 2]]
        };
        let painted = |[r, g, b]: [u8; 3]| b > 180 && r < 90 && g < 90;

        assert!(painted(center(&mut capturer)), "the capturer paints while no window shows the drawings");
        assert_eq!(link.picture(), (320, 180));
        link.show(true);
        let captured = center(&mut capturer);
        assert!(captured.iter().all(|c| c.abs_diff(40) <= 20), "drawn twice: {captured:?}");
        let closing = center(&mut capturer);
        assert!(closing.iter().all(|c| c.abs_diff(40) <= 20), "drawn over a frame the window was in: {closing:?}");
        assert!(painted(center(&mut capturer)), "the capturer paints again once the window closes");
        link.closed(Instant::now());
        let retained = center(&mut capturer);
        assert!(
            retained.iter().all(|c| c.abs_diff(40) <= 20),
            "drawn over a frame delivered while the window showed the drawings: {retained:?}"
        );
        center(&mut capturer);
        assert!(capturer.desktop_showed, "drew over a frame that still shows the closed window");
        assert!(painted(center(&mut capturer)), "the capturer paints a frame taken after the window went");
        assert!(!capturer.desktop_showed);
        center(&mut capturer);
        assert!(!capturer.desktop_showed, "frames stopped showing the window, so the capturer paints them all");

        capturer.set_desktop_overlay(link.clone());
        center(&mut capturer);
        assert!(capturer.desktop_showed, "drew over a frame that still shows the closed window");
        std::thread::sleep(CLOSED_WINDOW_CHECKS);
        center(&mut capturer);
        assert!(!capturer.desktop_showed, "a desktop matching the drawings kept them out of the video");

        link.closed(Instant::now());
        center(&mut capturer);
        assert!(capturer.desktop_showed, "drew over a frame that still shows the window after it hid again");
        assert!(painted(center(&mut capturer)), "the capturer paints a frame taken after the window hid");
    }

    #[test]
    fn video_composited_overlay_logs_privacy_safe_revision_only_when_not_on_desktop() {
        use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, InkCommand, InkGesture, InkTool};

        #[derive(Clone, Default)]
        struct LogSink(Arc<std::sync::Mutex<Vec<u8>>>);
        impl std::io::Write for LogSink {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogSink {
            type Writer = LogSink;
            fn make_writer(&'a self) -> Self::Writer {
                self.clone()
            }
        }

        let display = DisplayInfo {
            id: 1,
            name: "Test-1".into(),
            x: 0,
            y: 0,
            width: 320,
            height: 180,
            scale_factor: 1.0,
            is_primary: true,
        };
        let frames = vec![make_solid_rgba(320, 180, 40, 40, 40); 3];
        let mut capturer = H264ScreenCapturer::from_rgba_frames(display, frames, 320, 4).unwrap();
        let overlay = Arc::new(OverlayState::new());
        let link = OverlayLink::new(PictureSize { width: 320, height: 180 });
        capturer.set_annotations(Arc::clone(&overlay));
        capturer.set_desktop_overlay(link.clone());

        let secret = "SECRET_VIDEO_CALLOUT_77441";
        let mut label = CommandBody::empty(CommandKind::Ink);
        label.ink = Some(InkCommand {
            tool: InkTool::Text1,
            gesture: InkGesture::Stroke,
            color: Some("#38bdf8".into()),
            size: None,
            speed: None,
            points: vec![CommandPoint { x: 123.0, y: 145.0 }],
            text: Some(secret.into()),
        });
        overlay.apply_command(&label);

        let logs = LogSink::default();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_ansi(false)
            .without_time()
            .with_writer(logs.clone())
            .finish();
        tracing::subscriber::with_default(subscriber, || {
            // Frame 0: desktop overlay is NOT showing -> video composites rev 1 and logs it.
            capturer.capture_and_encode().unwrap();
            // Frame 1: same revision -> must not emit duplicate event.
            capturer.capture_and_encode().unwrap();
            // Frame 2: desktop overlay IS showing -> new revision must not emit video-composited event.
            link.show(true);
            overlay.apply_command(&CommandBody::empty(CommandKind::ClearAnnotations));
            capturer.capture_and_encode().unwrap();
        });

        let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert_eq!(
            output.matches("overlay_composited").count(),
            1,
            "expected exactly one overlay_composited event, got: {output}"
        );
        assert!(output.contains("local encode"), "log must distinguish local encode from remote receipt");
        assert!(!output.contains(secret), "capture log must never leak annotation text");
        let sanitized: Vec<&str> = output
            .split_whitespace()
            .filter(|token| {
                !["revision_to_encode_ms=", "paint_ms="].iter().any(|prefix| {
                    token.strip_prefix(prefix).is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                })
            })
            .collect();
        let sanitized = sanitized.join(" ");
        assert!(
            !sanitized.contains("123") && !sanitized.contains("145"),
            "capture log must never leak coordinates: {sanitized}"
        );
    }

    fn assert_independent_idr_and_cadence(capturer: &mut H264ScreenCapturer) {
        let first = capturer.capture_and_encode().unwrap();
        assert!(first.is_keyframe);
        let nal = inspect_annex_b_frame(&first.annex_b);
        assert!(nal.has_idr && nal.sps.is_some() && nal.has_pps, "first transmitted frame must carry SPS/PPS/IDR");

        let mut fresh_decoder = Decoder::new().unwrap();
        let decoded = fresh_decoder.decode(&first.annex_b).unwrap().expect("IDR must decode independently");
        assert_eq!(decoded.dimensions(), (320, 180));

        for step in 1..=8 {
            let f = capturer.capture_and_encode().unwrap();
            assert_eq!(f.is_keyframe, step == 8, "unexpected keyframe flag at post-activation step {step}");
        }
    }

    #[test]
    fn h264_round_trip_matches_42e01f_sps_and_exact_idr_cadence_across_scene_cuts() {
        let stopped = Arc::new(AtomicBool::new(false));
        let fps = 2; // keyframe_interval = 4 -> strictly frames 0 and 4 are IDR, even across abrupt cuts.
        let scenes = [
            make_solid_rgba(320, 180, 0, 0, 0),
            make_solid_rgba(320, 180, 255, 255, 255),
            make_solid_rgba(320, 180, 255, 0, 0),
            make_test_pattern_rgba(320, 180),
            make_solid_rgba(320, 180, 0, 255, 0),
            make_solid_rgba(320, 180, 0, 0, 255),
        ];
        let frames: Vec<_> = scenes
            .into_iter()
            .map(|rgba| Ok(CapturedFrame { width: 320, height: 180, rgba, updated_display: None, generation: 0 }))
            .collect();

        let display = DisplayInfo {
            id: 1,
            name: "Test-1".into(),
            x: 0,
            y: 0,
            width: 320,
            height: 180,
            scale_factor: 1.0,
            is_primary: true,
        };
        let mut capturer = H264ScreenCapturer::from_opened(
            OpenedBackend {
                backend: Box::new(MockBackend::new(frames, Arc::clone(&stopped))),
                display,
                coordinate_space: DisplayCoordinateSpace::Physical,
                initial_source_size: (320, 180),
            },
            320,
            fps,
        )
        .unwrap();

        let mut stream_decoder = Decoder::new().unwrap();
        for idx in 0..6 {
            let encoded = capturer.capture_and_encode().unwrap();
            assert_eq!((encoded.width, encoded.height), (320, 180));
            let expected_keyframe = idx % 4 == 0;
            assert_eq!(encoded.is_keyframe, expected_keyframe, "frame {idx} keyframe mismatch");

            let nal_info = inspect_annex_b_frame(&encoded.annex_b);
            assert_eq!(nal_info.has_idr, expected_keyframe, "frame {idx} IDR NAL mismatch");

            if expected_keyframe {
                let sps = nal_info.sps.expect("IDR keyframe must carry SPS");
                assert!(
                    sps.is_compatible_with_42e01f(),
                    "SPS must match 42e01f (Constrained Baseline <= 3.1), got {sps:?}"
                );
                assert!(nal_info.has_pps, "IDR keyframe must carry PPS");
                // Prove every scheduled keyframe is independently decodable on a fresh decoder.
                let mut fresh_decoder = Decoder::new().unwrap();
                let fresh = fresh_decoder.decode(&encoded.annex_b).unwrap().expect("IDR must decode independently");
                assert_eq!(fresh.dimensions(), (320, 180));
            }

            let decoded = stream_decoder.decode(&encoded.annex_b).unwrap().expect("every frame must decode");
            assert_eq!(decoded.dimensions(), (320, 180));
        }

        capturer.stop();
        assert!(capturer.is_stopped());
        assert!(stopped.load(Ordering::SeqCst));
        assert!(capturer.capture_and_encode().is_err());

        // Verify 1280x800 @ 4fps (16:10) scales cleanly to Level 3.1 (42e01f) instead of Level 3.2.
        let widescreen_display = DisplayInfo {
            id: 2,
            name: "Widescreen-1".into(),
            x: 0,
            y: 0,
            width: 1280,
            height: 800,
            scale_factor: 1.0,
            is_primary: true,
        };
        let mut ws_capturer = H264ScreenCapturer::from_opened(
            OpenedBackend {
                backend: Box::new(MockBackend::new(
                    vec![Ok(CapturedFrame {
                        width: 1280,
                        height: 800,
                        rgba: make_test_pattern_rgba(1280, 800),
                        updated_display: None,
                        generation: 0,
                    })],
                    Arc::new(AtomicBool::new(false)),
                )),
                display: widescreen_display,
                coordinate_space: DisplayCoordinateSpace::Physical,
                initial_source_size: (1280, 800),
            },
            1280,
            4,
        )
        .unwrap();
        let ws_frame = ws_capturer.capture_and_encode().unwrap();
        assert!(ws_frame.is_keyframe);
        let ws_sps = parse_annex_b_sps(&ws_frame.annex_b).expect("16:10 IDR must carry SPS");
        assert!(ws_sps.is_compatible_with_42e01f(), "16:10 SPS must stay within 42e01f, got {ws_sps:?}");
        let mut ws_decoder = Decoder::new().unwrap();
        let ws_decoded = ws_decoder.decode(&ws_frame.annex_b).unwrap().expect("16:10 IDR must decode");
        assert_eq!(ws_decoded.dimensions(), (ws_frame.width as usize, ws_frame.height as usize));

        // Verify extreme aspect ratio (3840x240 @ 4fps) stays within Level 3.1 per-axis limit (<= 169 MBs).
        let ultrawide_display = DisplayInfo {
            id: 3,
            name: "Ultra-1".into(),
            x: 0,
            y: 0,
            width: 3840,
            height: 240,
            scale_factor: 1.0,
            is_primary: true,
        };
        let mut uw_capturer = H264ScreenCapturer::from_opened(
            OpenedBackend {
                backend: Box::new(MockBackend::new(
                    vec![Ok(CapturedFrame {
                        width: 3840,
                        height: 240,
                        rgba: make_test_pattern_rgba(3840, 240),
                        updated_display: None,
                        generation: 0,
                    })],
                    Arc::new(AtomicBool::new(false)),
                )),
                display: ultrawide_display,
                coordinate_space: DisplayCoordinateSpace::Physical,
                initial_source_size: (3840, 240),
            },
            3840,
            4,
        )
        .unwrap();
        let uw_frame = uw_capturer.capture_and_encode().unwrap();
        let uw_sps = parse_annex_b_sps(&uw_frame.annex_b).expect("ultrawide IDR must carry SPS");
        assert!(uw_sps.is_compatible_with_42e01f(), "ultrawide SPS must stay within 42e01f, got {uw_sps:?}");
    }

    #[test]
    fn hidpi_and_dynamic_frame_resizes_reconcile_cleanly_without_panicking() {
        let stopped = Arc::new(AtomicBool::new(false));
        let display = DisplayInfo {
            id: 2,
            name: "Retina-1".into(),
            x: 100,
            y: 50,
            width: 640,
            height: 360,
            scale_factor: 2.0,
            is_primary: true,
        };
        let resized_display = DisplayInfo {
            id: 2,
            name: "Retina-1".into(),
            x: 200,
            y: 100,
            width: 400,
            height: 300,
            scale_factor: 1.0,
            is_primary: true,
        };
        let frames = vec![
            Ok(CapturedFrame {
                width: 1280,
                height: 720,
                rgba: make_test_pattern_rgba(1280, 720),
                updated_display: None,
                generation: 0,
            }),
            Ok(CapturedFrame { width: 1280, height: 720, rgba: vec![0u8; 16], updated_display: None, generation: 0 }),
            Ok(CapturedFrame {
                width: 400,
                height: 300,
                rgba: make_test_pattern_rgba(400, 300),
                updated_display: Some(resized_display.clone()),
                generation: 0,
            }),
        ];

        let mut capturer = H264ScreenCapturer::from_opened(
            OpenedBackend {
                backend: Box::new(MockBackend::new(frames, Arc::clone(&stopped))),
                display,
                coordinate_space: DisplayCoordinateSpace::Logical,
                initial_source_size: (1280, 720),
            },
            640,
            4,
        )
        .unwrap();

        let f0 = capturer.capture_and_encode().unwrap();
        assert_eq!((f0.width, f0.height), (640, 360));
        assert!(f0.is_keyframe);
        assert_eq!(
            capturer.geometry(),
            CaptureGeometry { source_width: 1280, source_height: 720, encoded_width: 640, encoded_height: 360 }
        );
        assert_eq!(capturer.resolve_encoded_point(320.0, 180.0), (420, 230));

        assert!(capturer.capture_and_encode().is_err());

        let f2 = capturer.capture_and_encode().unwrap();
        assert_eq!((f2.width, f2.height), (400, 300));
        assert!(f2.is_keyframe, "resolution change must emit a fresh IDR keyframe");
        assert!(parse_annex_b_sps(&f2.annex_b).is_some_and(|s| s.is_compatible_with_42e01f()));
        assert_eq!(capturer.dimensions(), (400, 300));
        assert_eq!(capturer.display(), &resized_display);
        assert_eq!(capturer.resolve_encoded_point(0.0, 0.0), (200, 100));

        let mut decoder = Decoder::new().unwrap();
        let decoded = decoder.decode(&f2.annex_b).unwrap().expect("resized IDR must decode");
        assert_eq!(decoded.dimensions(), (400, 300));

        drop(capturer);
        assert!(stopped.load(Ordering::SeqCst), "Drop must stop capture backend");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_zpixmap_decoder_and_layout_verification_reject_clipping_moves_unplugs_and_non_authoritative() {
        use linux::{
            CaptureRect, ChannelMask, X11PixelLayout, decode_x11_zpixmap_to_rgba, is_identity_transform,
            verify_output_crtc_bounds, verify_unclipped_capture_rect, verify_x11_layout_unchanged,
        };
        use x11rb::protocol::render;

        let bgrx = X11PixelLayout {
            bits_per_pixel: 32,
            scanline_pad: 32,
            msb_first: false,
            red: ChannelMask::new(0x00ff_0000).unwrap(),
            green: ChannelMask::new(0x0000_ff00).unwrap(),
            blue: ChannelMask::new(0x0000_00ff).unwrap(),
        };
        let raw = [0x33, 0x22, 0x11, 0x00, 0xcc, 0xbb, 0xaa, 0x00];
        let rgba = decode_x11_zpixmap_to_rgba(&raw, 2, 1, &bgrx).unwrap();
        assert_eq!(rgba, vec![0x11, 0x22, 0x33, 0xff, 0xaa, 0xbb, 0xcc, 0xff]);

        let xrgb_msb = X11PixelLayout { msb_first: true, ..bgrx };
        let rgba_msb = decode_x11_zpixmap_to_rgba(&[0x00, 0x11, 0x22, 0x33], 1, 1, &xrgb_msb).unwrap();
        assert_eq!(rgba_msb, vec![0x11, 0x22, 0x33, 0xff]);

        let rgb565 = X11PixelLayout {
            bits_per_pixel: 16,
            scanline_pad: 32,
            msb_first: false,
            red: ChannelMask::new(0xf800).unwrap(),
            green: ChannelMask::new(0x07e0).unwrap(),
            blue: ChannelMask::new(0x001f).unwrap(),
        };
        assert_eq!(rgb565.row_stride(1).unwrap(), 4);
        let rgba_565 = decode_x11_zpixmap_to_rgba(&[0x00, 0xf8, 0xaa, 0xbb], 1, 1, &rgb565).unwrap();
        assert_eq!(rgba_565, vec![255, 0, 0, 255]);
        assert!(decode_x11_zpixmap_to_rgba(&[0u8; 3], 1, 1, &bgrx).is_err());

        // Unclipped rect succeeds; clipped or out-of-bounds rect is rejected so capture and input
        // coordinates never diverge.
        assert_eq!(
            verify_unclipped_capture_rect(0, 0, 1280, 720, 1280, 720).unwrap(),
            CaptureRect { x: 0, y: 0, width: 1280, height: 720 }
        );
        assert!(verify_unclipped_capture_rect(-200, 0, 1000, 500, 1280, 720).is_err());
        assert!(verify_unclipped_capture_rect(1000, 0, 500, 500, 1280, 720).is_err());
        assert!(verify_unclipped_capture_rect(2000, 0, 100, 100, 1280, 720).is_err());

        let original_dp1 = DisplayInfo {
            id: 10,
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            scale_factor: 1.0,
            is_primary: true,
        };
        let stable_discovery = DisplayDiscovery {
            displays: vec![original_dp1.clone()],
            coordinate_space: DisplayCoordinateSpace::Physical,
            physical_sizes: BTreeMap::from([(10, (1280, 720))]),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        };
        let (rect, verified) = verify_x11_layout_unchanged(&stable_discovery, &original_dp1, 1280, 720).unwrap();
        assert_eq!(rect, CaptureRect { x: 0, y: 0, width: 1280, height: 720 });
        assert_eq!(verified, original_dp1);
        let mut rescaled = stable_discovery.clone();
        rescaled.displays[0].scale_factor = 2.0;
        assert!(verify_x11_layout_unchanged(&rescaled, &original_dp1, 1280, 720).is_err());

        // Non-authoritative layout (e.g. merged multi-output RandR group or synthetic full-root
        // fallback) is rejected instead of silently broadening capture.
        let mut non_auth = stable_discovery.clone();
        non_auth.geometry_authoritative = false;
        assert!(verify_x11_layout_unchanged(&non_auth, &original_dp1, 1280, 720).is_err());

        // Monitor swap moves DP-1 from x=0 to x=1280; rejected so capture does not diverge from
        // the session's startup input mapping.
        let swapped_discovery = DisplayDiscovery {
            displays: vec![
                DisplayInfo {
                    id: 20,
                    name: "HDMI-1".into(),
                    x: 0,
                    y: 0,
                    width: 1280,
                    height: 720,
                    scale_factor: 1.0,
                    is_primary: true,
                },
                DisplayInfo {
                    id: 10,
                    name: "DP-1".into(),
                    x: 1280,
                    y: 0,
                    width: 1280,
                    height: 720,
                    scale_factor: 1.0,
                    is_primary: false,
                },
            ],
            coordinate_space: DisplayCoordinateSpace::Physical,
            physical_sizes: BTreeMap::from([(20, (1280, 720)), (10, (1280, 720))]),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        };
        assert!(verify_x11_layout_unchanged(&swapped_discovery, &original_dp1, 2560, 720).is_err());

        // Unplugging DP-1 fails verification even when HDMI-1 now occupies (0,0 1280x720).
        let unplugged_discovery = DisplayDiscovery {
            displays: vec![DisplayInfo {
                id: 20,
                name: "HDMI-1".into(),
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
                scale_factor: 1.0,
                is_primary: true,
            }],
            coordinate_space: DisplayCoordinateSpace::Physical,
            physical_sizes: BTreeMap::from([(20, (1280, 720))]),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        };
        assert!(verify_x11_layout_unchanged(&unplugged_discovery, &original_dp1, 1280, 720).is_err());

        // CRTC scanout bounds must match the monitor rectangle exactly; a custom monitor extending
        // beyond its output's CRTC into an adjacent output is rejected.
        assert!(verify_output_crtc_bounds(&original_dp1, Some((0, 0, 1280, 720))).is_ok());
        assert!(verify_output_crtc_bounds(&original_dp1, Some((0, 0, 640, 720))).is_err());
        assert!(verify_output_crtc_bounds(&original_dp1, None).is_err());

        // Identity CRTC transform passes; translated or scaled CRTC transform is rejected.
        let identity = render::Transform {
            matrix11: 0x1_0000,
            matrix12: 0,
            matrix13: 0,
            matrix21: 0,
            matrix22: 0x1_0000,
            matrix23: 0,
            matrix31: 0,
            matrix32: 0,
            matrix33: 0x1_0000,
        };
        assert!(is_identity_transform(&identity));
        let translated = render::Transform { matrix13: 0x64_0000, ..identity };
        assert!(!is_identity_transform(&translated));
        let scaled = render::Transform { matrix11: 0x2_0000, ..identity };
        assert!(!is_identity_transform(&scaled));
    }

    #[cfg(target_os = "linux")]
    mod x11_wire_tests {
        use std::io::{Read, Write};
        use std::net::{TcpListener, TcpStream};
        use std::os::unix::net::UnixStream;
        use std::sync::{Arc, Condvar, Mutex};
        use std::thread;
        use std::time::{Duration, Instant};

        use x11rb::connection::{Connection, RequestConnection};
        use x11rb::protocol::{Event, randr, render, xproto, xtest};
        use x11rb::rust_connection::{DefaultStream, RustConnection};
        use x11rb::wrapper::ConnectionExt;
        use x11rb::x11_utils::Serialize;

        use super::*;
        use crate::display::x11::{
            DeadlineStream, SharedDeadline, connect_x11_to, connect_x11_unix_stream, list_x11_displays_on_connection,
        };
        use crate::perfuncted::{X11_LAYOUT_TIMEOUT, X11PointerRequest, validate_x11_pointer_dispatch};

        const ROOT_WINDOW: u32 = 0x100;
        const RANDR_MAJOR: u8 = 140;
        const RANDR_FIRST_EVENT: u8 = 89;
        const XTEST_MAJOR: u8 = 132;

        #[derive(Clone)]
        struct MockOutput {
            id: u32,
            crtc: u32,
            name: String,
            x: i16,
            y: i16,
            width: u16,
            height: u16,
            primary: bool,
        }

        #[derive(Clone, Debug, PartialEq, Eq)]
        struct RecordedFakeInput {
            event_type: u8,
            detail: u8,
            root_x: i16,
            root_y: i16,
            while_grabbed: bool,
        }

        #[derive(Clone, Copy)]
        enum DispatchFault {
            None,
            DelayReplies(Duration),
            MoveOutputOnUngrab,
            AdvanceTimestampOnUngrab,
            MovePointerOnUngrab,
            RejectGrabServer,
            PointerGrabbed(xproto::GrabStatus),
            ConfinePointerTo(i16, i16),
            DriftPointerAfterFirstClick(i16, i16),
            FailFirstButtonReleaseWithX11Error,
            FailAllButtonReleasesWithX11Error,
            RejectButton(u8),
            CloseAfterButtonPress,
            AdvanceTimestampOnSecondResources,
            EmitRandrEventDuringVerify,
            EmitConfigureNotifyDuringVerify,
            EmitResourceManagerNotifyDuringVerify,
            InvalidConfigTimeOnOutputInfo,
            EmitPreGrabRandrEvent,
            IgnorePointerMotion,
        }

        struct MockX11Config {
            root_width: u16,
            root_height: u16,
            outputs: Arc<Mutex<Vec<MockOutput>>>,
            pointer: (i16, i16),
            fault: DispatchFault,
            grab_sync: Option<Arc<(Mutex<bool>, Condvar)>>,
            wait_for_ungrab: bool,
            on_first_resources: Option<Arc<dyn Fn() + Send + Sync>>,
            on_pointer_event: Option<Arc<dyn Fn(u8) + Send + Sync>>,
        }

        impl MockX11Config {
            fn simple(
                root_width: u16,
                root_height: u16,
                outputs: Vec<MockOutput>,
                pointer: (i16, i16),
                fault: DispatchFault,
            ) -> Self {
                Self {
                    root_width,
                    root_height,
                    outputs: Arc::new(Mutex::new(outputs)),
                    pointer,
                    fault,
                    grab_sync: None,
                    wait_for_ungrab: false,
                    on_first_resources: None,
                    on_pointer_event: None,
                }
            }
        }

        #[derive(Debug, Default)]
        struct MockX11Trace {
            grab_count: usize,
            ungrab_count: usize,
            currently_grabbed: bool,
            inputs_at_ungrab: Vec<usize>,
            fake_inputs: Vec<RecordedFakeInput>,
            fake_input_hdmi_x: Vec<i16>,
        }

        fn write_error<S: Write>(stream: &mut S, code: u8, seq: u16, minor: u16, major: u8) {
            let mut pkt = [0u8; 32];
            pkt[0] = 0; // Error
            pkt[1] = code;
            pkt[2..4].copy_from_slice(&seq.to_ne_bytes());
            pkt[8..10].copy_from_slice(&minor.to_ne_bytes());
            pkt[10] = major;
            let _ = stream.write_all(&pkt);
        }

        fn send_reply<S: Write>(stream: &mut S, mut bytes: Vec<u8>, seq: u16) {
            if bytes.len() < 32 {
                bytes.resize(32, 0);
            }
            while !bytes.len().is_multiple_of(4) {
                bytes.push(0);
            }
            bytes[2..4].copy_from_slice(&seq.to_ne_bytes());
            let extra_words = ((bytes.len() - 32) / 4) as u32;
            bytes[4..8].copy_from_slice(&extra_words.to_ne_bytes());
            let _ = stream.write_all(&bytes);
        }

        fn write_event<S: Write>(stream: &mut S, mut bytes: Vec<u8>) {
            bytes.resize(32, 0);
            let _ = stream.write_all(&bytes);
        }

        fn build_setup(root_width: u16, root_height: u16) -> Vec<u8> {
            let setup = xproto::Setup {
                status: 1,
                protocol_major_version: 11,
                protocol_minor_version: 0,
                length: 0,
                release_number: 1,
                resource_id_base: 0x0040_0000,
                resource_id_mask: 0x001f_ffff,
                motion_buffer_size: 0,
                maximum_request_length: u16::MAX,
                image_byte_order: xproto::ImageOrder::LSB_FIRST,
                bitmap_format_bit_order: xproto::ImageOrder::LSB_FIRST,
                bitmap_format_scanline_unit: 32,
                bitmap_format_scanline_pad: 32,
                min_keycode: 8,
                max_keycode: 255,
                vendor: b"mock".to_vec(),
                pixmap_formats: vec![xproto::Format { depth: 24, bits_per_pixel: 32, scanline_pad: 32 }],
                roots: vec![xproto::Screen {
                    root: ROOT_WINDOW,
                    default_colormap: 0x20,
                    white_pixel: 0x00ff_ffff,
                    black_pixel: 0,
                    current_input_masks: xproto::EventMask::NO_EVENT,
                    width_in_pixels: root_width,
                    height_in_pixels: root_height,
                    width_in_millimeters: 400,
                    height_in_millimeters: 300,
                    min_installed_maps: 1,
                    max_installed_maps: 1,
                    root_visual: 0x21,
                    backing_stores: xproto::BackingStore::NOT_USEFUL,
                    save_unders: false,
                    root_depth: 24,
                    allowed_depths: vec![xproto::Depth {
                        depth: 24,
                        visuals: vec![xproto::Visualtype {
                            visual_id: 0x21,
                            class: xproto::VisualClass::TRUE_COLOR,
                            bits_per_rgb_value: 8,
                            colormap_entries: 256,
                            red_mask: 0x00ff_0000,
                            green_mask: 0x0000_ff00,
                            blue_mask: 0x0000_00ff,
                        }],
                    }],
                }],
            };
            let mut buf = setup.serialize();
            let extra_words = ((buf.len() - 8) / 4) as u16;
            buf[6..8].copy_from_slice(&extra_words.to_ne_bytes());
            buf
        }

        fn spawn_mock_x11_server<S: Read + Write + Send + 'static>(
            mut stream: S,
            config: MockX11Config,
            trace: Arc<Mutex<MockX11Trace>>,
        ) -> thread::JoinHandle<()> {
            thread::spawn(move || {
                let mut hdr = [0u8; 12];
                if stream.read_exact(&mut hdr).is_err() {
                    return;
                }
                let auth_name_len = u16::from_ne_bytes([hdr[6], hdr[7]]) as usize;
                let auth_data_len = u16::from_ne_bytes([hdr[8], hdr[9]]) as usize;
                let pad = |n: usize| (4 - (n % 4)) % 4;
                let mut skip = vec![0u8; auth_name_len + pad(auth_name_len) + auth_data_len + pad(auth_data_len)];
                if !skip.is_empty() && stream.read_exact(&mut skip).is_err() {
                    return;
                }
                if stream.write_all(&build_setup(config.root_width, config.root_height)).is_err() {
                    return;
                }

                let write_reply = |stream: &mut S, bytes, seq| {
                    if let DispatchFault::DelayReplies(delay) = config.fault {
                        thread::sleep(delay);
                    }
                    send_reply(stream, bytes, seq);
                };
                let mut seq: u16 = 0;
                let mut pointer = config.pointer;
                let mut resources_calls = 0usize;
                let mut pre_grab_emitted = false;
                let mut verify_event_emitted = false;
                let mut failed_release_once = false;

                loop {
                    let mut req_hdr = [0u8; 4];
                    if stream.read_exact(&mut req_hdr).is_err() {
                        break;
                    }
                    let opcode = req_hdr[0];
                    let minor = req_hdr[1];
                    let length_words = u16::from_ne_bytes([req_hdr[2], req_hdr[3]]) as usize;
                    let body_len = length_words.saturating_sub(1) * 4;
                    let mut body = vec![0u8; body_len];
                    if !body.is_empty() && stream.read_exact(&mut body).is_err() {
                        break;
                    }
                    if config.wait_for_ungrab
                        && let Some(sync) = &config.grab_sync
                    {
                        let (lock, cv) = &**sync;
                        let mut grabbed = lock.lock().unwrap();
                        while *grabbed {
                            grabbed = cv.wait(grabbed).unwrap();
                        }
                    }
                    seq = seq.wrapping_add(1);
                    match opcode {
                        xproto::CHANGE_WINDOW_ATTRIBUTES_REQUEST => {
                            if matches!(config.fault, DispatchFault::EmitPreGrabRandrEvent) && !pre_grab_emitted {
                                pre_grab_emitted = true;
                                let ev = randr::ScreenChangeNotifyEvent {
                                    response_type: RANDR_FIRST_EVENT,
                                    rotation: randr::Rotation::ROTATE0,
                                    sequence: seq,
                                    timestamp: 100,
                                    config_timestamp: 100,
                                    root: ROOT_WINDOW,
                                    request_window: ROOT_WINDOW,
                                    size_id: 0,
                                    subpixel_order: render::SubPixel::UNKNOWN,
                                    width: config.root_width,
                                    height: config.root_height,
                                    mwidth: 400,
                                    mheight: 300,
                                };
                                write_event(&mut stream, ev.serialize().to_vec());
                            }
                        }
                        xproto::GET_GEOMETRY_REQUEST => {
                            let reply = xproto::GetGeometryReply {
                                depth: 24,
                                sequence: seq,
                                length: 0,
                                root: ROOT_WINDOW,
                                x: 0,
                                y: 0,
                                width: config.root_width,
                                height: config.root_height,
                                border_width: 0,
                            };
                            write_reply(&mut stream, reply.serialize().to_vec(), seq);
                        }
                        xproto::GET_PROPERTY_REQUEST => {
                            let reply = xproto::GetPropertyReply {
                                format: 0,
                                sequence: seq,
                                length: 0,
                                type_: 0,
                                bytes_after: 0,
                                value_len: 0,
                                value: Vec::new(),
                            };
                            write_reply(&mut stream, reply.serialize(), seq);
                        }
                        xproto::GRAB_POINTER_REQUEST => {
                            let status = match config.fault {
                                DispatchFault::PointerGrabbed(status) => status,
                                _ => xproto::GrabStatus::SUCCESS,
                            };
                            let reply = xproto::GrabPointerReply { status, sequence: seq, length: 0 };
                            write_reply(&mut stream, reply.serialize().to_vec(), seq);
                        }
                        xproto::UNGRAB_POINTER_REQUEST => {}
                        xproto::GRAB_SERVER_REQUEST => {
                            if matches!(config.fault, DispatchFault::RejectGrabServer) {
                                write_error(&mut stream, xproto::ACCESS_ERROR, seq, 0, opcode);
                            } else {
                                if let Some(sync) = &config.grab_sync {
                                    let (lock, cv) = &**sync;
                                    let mut grabbed = lock.lock().unwrap();
                                    *grabbed = true;
                                    cv.notify_all();
                                }
                                let mut t = trace.lock().unwrap();
                                t.grab_count += 1;
                                t.currently_grabbed = true;
                            }
                        }
                        xproto::UNGRAB_SERVER_REQUEST => {
                            {
                                let mut t = trace.lock().unwrap();
                                t.ungrab_count += 1;
                                t.currently_grabbed = false;
                                let count = t.fake_inputs.len();
                                t.inputs_at_ungrab.push(count);
                            }
                            if let Some(hook) = &config.on_pointer_event {
                                hook(xproto::UNGRAB_SERVER_REQUEST);
                            }
                            match config.fault {
                                DispatchFault::MoveOutputOnUngrab => config.outputs.lock().unwrap()[0].x = 1,
                                DispatchFault::MovePointerOnUngrab => pointer = (900, 100),
                                _ => {}
                            }
                            if let Some(sync) = &config.grab_sync {
                                let (lock, cv) = &**sync;
                                let mut grabbed = lock.lock().unwrap();
                                *grabbed = false;
                                cv.notify_all();
                            }
                        }
                        xproto::QUERY_POINTER_REQUEST => {
                            let reply = xproto::QueryPointerReply {
                                same_screen: true,
                                sequence: seq,
                                length: 0,
                                root: ROOT_WINDOW,
                                child: 0,
                                root_x: pointer.0,
                                root_y: pointer.1,
                                win_x: pointer.0,
                                win_y: pointer.1,
                                mask: xproto::KeyButMask::default(),
                            };
                            write_reply(&mut stream, reply.serialize().to_vec(), seq);
                        }
                        xproto::GET_INPUT_FOCUS_REQUEST => {
                            let reply = xproto::GetInputFocusReply {
                                revert_to: xproto::InputFocus::POINTER_ROOT,
                                sequence: seq,
                                length: 0,
                                focus: ROOT_WINDOW,
                            };
                            write_reply(&mut stream, reply.serialize().to_vec(), seq);
                        }
                        xproto::QUERY_EXTENSION_REQUEST => {
                            let name_len = u16::from_ne_bytes([body[0], body[1]]) as usize;
                            let name = &body[4..4 + name_len];
                            let reply = match name {
                                b"RANDR" => xproto::QueryExtensionReply {
                                    sequence: seq,
                                    length: 0,
                                    present: true,
                                    major_opcode: RANDR_MAJOR,
                                    first_event: RANDR_FIRST_EVENT,
                                    first_error: 147,
                                },
                                b"XTEST" => xproto::QueryExtensionReply {
                                    sequence: seq,
                                    length: 0,
                                    present: true,
                                    major_opcode: XTEST_MAJOR,
                                    first_event: 0,
                                    first_error: 0,
                                },
                                _ => xproto::QueryExtensionReply {
                                    sequence: seq,
                                    length: 0,
                                    present: false,
                                    major_opcode: 0,
                                    first_event: 0,
                                    first_error: 0,
                                },
                            };
                            write_reply(&mut stream, reply.serialize().to_vec(), seq);
                        }
                        RANDR_MAJOR => match minor {
                            randr::SELECT_INPUT_REQUEST => {}
                            randr::GET_OUTPUT_INFO_REQUEST => {
                                let output_id = u32::from_ne_bytes([body[0], body[1], body[2], body[3]]);
                                let outputs = config.outputs.lock().unwrap();
                                let found = outputs.iter().find(|o| o.id == output_id);
                                let status = if matches!(config.fault, DispatchFault::InvalidConfigTimeOnOutputInfo) {
                                    randr::SetConfig::INVALID_CONFIG_TIME
                                } else {
                                    randr::SetConfig::SUCCESS
                                };
                                let (crtc, name) =
                                    found.map(|o| (o.crtc, o.name.as_bytes().to_vec())).unwrap_or((0, Vec::new()));
                                drop(outputs);
                                let reply = randr::GetOutputInfoReply {
                                    status,
                                    sequence: seq,
                                    length: 0,
                                    timestamp: 100,
                                    crtc,
                                    mm_width: 400,
                                    mm_height: 300,
                                    connection: randr::Connection::CONNECTED,
                                    subpixel_order: render::SubPixel::UNKNOWN,
                                    crtcs: vec![crtc],
                                    modes: Vec::new(),
                                    num_preferred: 0,
                                    clones: Vec::new(),
                                    name,
                                };
                                write_reply(&mut stream, reply.serialize(), seq);
                            }
                            randr::GET_CRTC_INFO_REQUEST => {
                                let crtc_id = u32::from_ne_bytes([body[0], body[1], body[2], body[3]]);
                                let outputs = config.outputs.lock().unwrap();
                                let out = outputs.iter().find(|o| o.crtc == crtc_id).unwrap().clone();
                                drop(outputs);
                                let reply = randr::GetCrtcInfoReply {
                                    status: randr::SetConfig::SUCCESS,
                                    sequence: seq,
                                    length: 0,
                                    timestamp: 100,
                                    x: out.x,
                                    y: out.y,
                                    width: out.width,
                                    height: out.height,
                                    mode: 1,
                                    rotation: randr::Rotation::ROTATE0,
                                    rotations: randr::Rotation::ROTATE0,
                                    outputs: vec![out.id],
                                    possible: vec![out.id],
                                };
                                write_reply(&mut stream, reply.serialize(), seq);
                            }
                            randr::SET_CRTC_CONFIG_REQUEST => {
                                let crtc_id = u32::from_ne_bytes([body[0], body[1], body[2], body[3]]);
                                let new_x = i16::from_ne_bytes([body[12], body[13]]);
                                let new_y = i16::from_ne_bytes([body[14], body[15]]);
                                let mut outputs = config.outputs.lock().unwrap();
                                if let Some(out) = outputs.iter_mut().find(|o| o.crtc == crtc_id) {
                                    out.x = new_x;
                                    out.y = new_y;
                                }
                                drop(outputs);
                                let reply = randr::SetCrtcConfigReply {
                                    status: randr::SetConfig::SUCCESS,
                                    sequence: seq,
                                    length: 0,
                                    timestamp: 200,
                                };
                                write_reply(&mut stream, reply.serialize().to_vec(), seq);
                            }
                            randr::GET_SCREEN_RESOURCES_CURRENT_REQUEST => {
                                resources_calls += 1;
                                if resources_calls == 1
                                    && let Some(hook) = &config.on_first_resources
                                {
                                    hook();
                                }
                                let ts = match config.fault {
                                    DispatchFault::AdvanceTimestampOnSecondResources if resources_calls > 1 => 200,
                                    DispatchFault::AdvanceTimestampOnUngrab
                                        if trace.lock().unwrap().ungrab_count > 0 =>
                                    {
                                        200
                                    }
                                    _ => 100,
                                };
                                if resources_calls == 1 && !verify_event_emitted {
                                    verify_event_emitted = true;
                                    match config.fault {
                                        DispatchFault::EmitRandrEventDuringVerify => {
                                            let ev = randr::ScreenChangeNotifyEvent {
                                                response_type: RANDR_FIRST_EVENT,
                                                rotation: randr::Rotation::ROTATE0,
                                                sequence: seq,
                                                timestamp: 101,
                                                config_timestamp: 101,
                                                root: ROOT_WINDOW,
                                                request_window: ROOT_WINDOW,
                                                size_id: 0,
                                                subpixel_order: render::SubPixel::UNKNOWN,
                                                width: config.root_width,
                                                height: config.root_height,
                                                mwidth: 400,
                                                mheight: 300,
                                            };
                                            write_event(&mut stream, ev.serialize().to_vec());
                                        }
                                        DispatchFault::EmitConfigureNotifyDuringVerify => {
                                            let ev = xproto::ConfigureNotifyEvent {
                                                response_type: xproto::CONFIGURE_NOTIFY_EVENT,
                                                sequence: seq,
                                                event: ROOT_WINDOW,
                                                window: ROOT_WINDOW,
                                                above_sibling: 0,
                                                x: 0,
                                                y: 0,
                                                width: config.root_width,
                                                height: config.root_height,
                                                border_width: 0,
                                                override_redirect: false,
                                            };
                                            write_event(&mut stream, ev.serialize().to_vec());
                                        }
                                        DispatchFault::EmitResourceManagerNotifyDuringVerify => {
                                            let ev = xproto::PropertyNotifyEvent {
                                                response_type: xproto::PROPERTY_NOTIFY_EVENT,
                                                sequence: seq,
                                                window: ROOT_WINDOW,
                                                atom: u32::from(xproto::AtomEnum::RESOURCE_MANAGER),
                                                time: 101,
                                                state: xproto::Property::NEW_VALUE,
                                            };
                                            write_event(&mut stream, ev.serialize().to_vec());
                                        }
                                        _ => {}
                                    }
                                }
                                let outputs = config.outputs.lock().unwrap();
                                let reply = randr::GetScreenResourcesCurrentReply {
                                    sequence: seq,
                                    length: 0,
                                    timestamp: ts,
                                    config_timestamp: ts,
                                    crtcs: outputs.iter().map(|o| o.crtc).collect(),
                                    outputs: outputs.iter().map(|o| o.id).collect(),
                                    modes: Vec::new(),
                                    names: Vec::new(),
                                };
                                drop(outputs);
                                write_reply(&mut stream, reply.serialize(), seq);
                            }
                            randr::GET_CRTC_TRANSFORM_REQUEST => {
                                let identity = render::Transform {
                                    matrix11: 0x1_0000,
                                    matrix12: 0,
                                    matrix13: 0,
                                    matrix21: 0,
                                    matrix22: 0x1_0000,
                                    matrix23: 0,
                                    matrix31: 0,
                                    matrix32: 0,
                                    matrix33: 0x1_0000,
                                };
                                let reply = randr::GetCrtcTransformReply {
                                    sequence: seq,
                                    length: 0,
                                    pending_transform: identity,
                                    has_transforms: false,
                                    current_transform: identity,
                                    pending_filter_name: Vec::new(),
                                    pending_params: Vec::new(),
                                    current_filter_name: Vec::new(),
                                    current_params: Vec::new(),
                                };
                                write_reply(&mut stream, reply.serialize(), seq);
                            }
                            randr::GET_PANNING_REQUEST => {
                                let reply = randr::GetPanningReply {
                                    status: randr::SetConfig::SUCCESS,
                                    sequence: seq,
                                    length: 0,
                                    timestamp: 100,
                                    left: 0,
                                    top: 0,
                                    width: 0,
                                    height: 0,
                                    track_left: 0,
                                    track_top: 0,
                                    track_width: 0,
                                    track_height: 0,
                                    border_left: 0,
                                    border_top: 0,
                                    border_right: 0,
                                    border_bottom: 0,
                                };
                                write_reply(&mut stream, reply.serialize().to_vec(), seq);
                            }
                            randr::GET_MONITORS_REQUEST => {
                                let outputs = config.outputs.lock().unwrap();
                                let monitors = outputs
                                    .iter()
                                    .map(|o| randr::MonitorInfo {
                                        name: o.id,
                                        primary: o.primary,
                                        automatic: true,
                                        x: o.x,
                                        y: o.y,
                                        width: o.width,
                                        height: o.height,
                                        width_in_millimeters: 400,
                                        height_in_millimeters: 300,
                                        outputs: vec![o.id],
                                    })
                                    .collect();
                                let n_outputs = outputs.len() as u32;
                                drop(outputs);
                                let reply = randr::GetMonitorsReply {
                                    sequence: seq,
                                    length: 0,
                                    timestamp: 100,
                                    n_outputs,
                                    monitors,
                                };
                                write_reply(&mut stream, reply.serialize(), seq);
                            }
                            other => panic!("unexpected RANDR minor opcode {other}"),
                        },
                        XTEST_MAJOR => match minor {
                            xtest::GET_VERSION_REQUEST => {
                                let reply = xtest::GetVersionReply {
                                    major_version: 2,
                                    sequence: seq,
                                    length: 0,
                                    minor_version: 2,
                                };
                                write_reply(&mut stream, reply.serialize().to_vec(), seq);
                            }
                            xtest::FAKE_INPUT_REQUEST => {
                                let event_type = body[0];
                                let detail = body[1];
                                let root_x = i16::from_ne_bytes([body[20], body[21]]);
                                let root_y = i16::from_ne_bytes([body[22], body[23]]);
                                if matches!(config.fault, DispatchFault::RejectButton(rejected) if detail == rejected)
                                    && matches!(event_type, xproto::BUTTON_PRESS_EVENT | xproto::BUTTON_RELEASE_EVENT)
                                {
                                    write_error(&mut stream, xproto::VALUE_ERROR, seq, minor.into(), opcode);
                                    continue;
                                }
                                if event_type == xproto::BUTTON_RELEASE_EVENT
                                    && (matches!(config.fault, DispatchFault::FailAllButtonReleasesWithX11Error)
                                        || (matches!(config.fault, DispatchFault::FailFirstButtonReleaseWithX11Error)
                                            && !failed_release_once))
                                {
                                    failed_release_once = true;
                                    write_error(&mut stream, xproto::VALUE_ERROR, seq, minor.into(), opcode);
                                    continue;
                                }
                                let hdmi_x =
                                    config.outputs.lock().unwrap().iter().find(|o| o.id == 11).map_or(-1, |o| o.x);
                                let mut t = trace.lock().unwrap();
                                let while_grabbed = t.currently_grabbed;
                                t.fake_inputs.push(RecordedFakeInput {
                                    event_type,
                                    detail,
                                    root_x,
                                    root_y,
                                    while_grabbed,
                                });
                                t.fake_input_hdmi_x.push(hdmi_x);
                                drop(t);
                                if matches!(config.fault, DispatchFault::CloseAfterButtonPress)
                                    && event_type == xproto::BUTTON_PRESS_EVENT
                                {
                                    break;
                                }
                                if event_type == xproto::MOTION_NOTIFY_EVENT {
                                    match config.fault {
                                        DispatchFault::IgnorePointerMotion => {}
                                        DispatchFault::ConfinePointerTo(cx, cy) => pointer = (cx, cy),
                                        _ => pointer = (root_x, root_y),
                                    }
                                } else if event_type == xproto::BUTTON_RELEASE_EVENT
                                    && let DispatchFault::DriftPointerAfterFirstClick(dx, dy) = config.fault
                                {
                                    pointer = (dx, dy);
                                }
                                if let Some(hook) = &config.on_pointer_event {
                                    hook(event_type);
                                }
                            }
                            other => panic!("unexpected XTEST minor opcode {other}"),
                        },
                        other => panic!("unexpected X11 opcode {other}"),
                    }
                }
                if !config.wait_for_ungrab
                    && let Some(sync) = &config.grab_sync
                {
                    let (lock, cv) = &**sync;
                    let mut grabbed = lock.lock().unwrap();
                    if *grabbed {
                        *grabbed = false;
                        cv.notify_all();
                    }
                }
            })
        }

        fn dual_outputs() -> Vec<MockOutput> {
            vec![
                MockOutput {
                    id: 10,
                    crtc: 100,
                    name: "DP-1".into(),
                    x: 0,
                    y: 0,
                    width: 800,
                    height: 600,
                    primary: true,
                },
                MockOutput {
                    id: 11,
                    crtc: 101,
                    name: "HDMI-1".into(),
                    x: 800,
                    y: 0,
                    width: 1024,
                    height: 768,
                    primary: false,
                },
            ]
        }

        fn bind_mock_x11_tcp() -> (TcpListener, String) {
            loop {
                let listener = TcpListener::bind("127.0.0.1:0").unwrap();
                let port = listener.local_addr().unwrap().port();
                if port >= 6000 {
                    listener.set_nonblocking(true).unwrap();
                    return (listener, format!("127.0.0.1:{}", port - 6000));
                }
            }
        }

        fn accept_mock_client(listener: &TcpListener, timeout: Duration) -> Option<TcpStream> {
            let deadline = Instant::now() + timeout;
            loop {
                match listener.accept() {
                    Ok((stream, _)) => return Some(stream),
                    Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                        if Instant::now() >= deadline {
                            return None;
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                    Err(err) => panic!("mock X11 accept failed: {err}"),
                }
            }
        }

        #[track_caller]
        fn expect_mock_client(listener: &TcpListener) -> TcpStream {
            accept_mock_client(listener, Duration::from_secs(3)).expect("timed out waiting for a mock X11 connection")
        }

        fn run_wire_dispatch(
            config: MockX11Config,
            output_id: u32,
            query_pointer: bool,
            cancelled: &AtomicBool,
            mut validate: impl FnMut(
                &X11InputSnapshot,
                Option<(i32, i32)>,
                &SharedDeadline,
            ) -> Result<X11VerifiedPointerAction, PlatformError>,
        ) -> (Result<(), (PlatformError, Option<u8>)>, MockX11Trace) {
            let (client, server) = UnixStream::pair().unwrap();
            let trace = Arc::new(Mutex::new(MockX11Trace::default()));
            let handle = spawn_mock_x11_server(server, config, Arc::clone(&trace));
            let deadline = Instant::now() + Duration::from_secs(2);
            let (conn, shared_deadline) = connect_x11_unix_stream(client, 0, deadline).unwrap();
            let result = x11_dispatch_pointer_on_connection(
                &conn,
                0,
                output_id,
                query_pointer,
                false,
                cancelled,
                deadline,
                |snap, ptr| validate(snap, ptr, &shared_deadline),
            );
            drop(conn);
            handle.join().unwrap();
            let trace = Arc::try_unwrap(trace).unwrap().into_inner().unwrap();
            (result, trace)
        }

        fn selected_hdmi() -> DisplayInfo {
            DisplayInfo {
                id: 11,
                name: "HDMI-1".into(),
                x: 800,
                y: 0,
                width: 1024,
                height: 768,
                scale_factor: 1.0,
                is_primary: false,
            }
        }

        fn selected_dp1() -> DisplayInfo {
            DisplayInfo {
                id: 10,
                name: "DP-1".into(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                scale_factor: 1.0,
                is_primary: true,
            }
        }

        #[test]
        fn x11_short_scroll_completes_across_delayed_batches() {
            check_delayed_scroll(13, 0, Duration::from_millis(50));
        }

        #[test]
        fn x11_scroll_at_limit_completes_over_delayed_tcp() {
            check_delayed_scroll(120, 0, Duration::from_millis(20));
        }

        #[test]
        fn x11_two_axis_scroll_at_limit_completes_over_delayed_tcp() {
            check_delayed_scroll(120, -120, Duration::from_millis(10));
        }

        fn check_delayed_scroll(dy: i32, dx: i32, reply_delay: Duration) {
            let selected = selected_dp1();
            let request = X11PointerRequest::Scroll { dy, dx };
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (stream, _) = listener.accept().unwrap();
            stream.set_nodelay(true).unwrap();
            let trace = Arc::new(Mutex::new(MockX11Trace::default()));
            let config = MockX11Config::simple(
                800,
                600,
                vec![dual_outputs().remove(0)],
                (100, 100),
                DispatchFault::DelayReplies(reply_delay),
            );
            let server = spawn_mock_x11_server(stream, config, Arc::clone(&trace));
            let start = Instant::now();
            let (client, _) = DefaultStream::from_tcp_stream(client).unwrap();
            let io = DeadlineStream::new(client, SharedDeadline::new(start + X11_LAYOUT_TIMEOUT));
            let conn = RustConnection::connect_to_stream_with_auth_info(io, 0, Vec::new(), Vec::new()).unwrap();
            let result = x11_dispatch_pointer_on_connection(
                &conn,
                0,
                selected.id,
                request.needs_pointer(),
                false,
                &AtomicBool::new(false),
                start + request.dispatch_timeout(),
                |snap, ptr| validate_x11_pointer_dispatch(snap, ptr, &selected, request),
            );
            drop(conn);
            let server_result = server.join();
            let trace = trace.lock().unwrap();
            assert!(result.is_ok(), "{result:?} after {} ticks", trace.fake_inputs.len() / 2);
            server_result.unwrap();
            assert!(trace.grab_count > 1);
            assert_eq!(trace.grab_count, trace.ungrab_count);
            assert!(trace.fake_inputs.iter().all(|event| event.while_grabbed));
            let vertical_ticks = dy.unsigned_abs() as usize;
            assert_eq!(trace.fake_inputs.len(), 2 * (vertical_ticks + dx.unsigned_abs() as usize));
            let mut previous = 0;
            for &end in &trace.inputs_at_ungrab {
                assert!(end.is_multiple_of(2));
                assert!((2..=32).contains(&(end - previous)));
                previous = end;
            }
            for (i, pair) in trace.fake_inputs.as_chunks::<2>().0.iter().enumerate() {
                let button = if i < vertical_ticks { 5 } else { 6 };
                assert_eq!((pair[0].event_type, pair[0].detail), (xproto::BUTTON_PRESS_EVENT, button));
                assert_eq!((pair[1].event_type, pair[1].detail), (xproto::BUTTON_RELEASE_EVENT, button));
            }
        }

        #[test]
        fn x11_cancel_after_drag_press_releases_without_destination_motion() {
            let selected = selected_dp1();
            let mut config =
                MockX11Config::simple(800, 600, vec![dual_outputs().remove(0)], (100, 100), DispatchFault::None);
            let cancelled = cancel_on(&mut config, xproto::BUTTON_PRESS_EVENT);
            let request = X11PointerRequest::Drag { from_x: 10, from_y: 20, to_x: 300, to_y: 400, button: 3 };
            let (result, trace) = run_wire_dispatch(config, selected.id, false, &cancelled, |snap, ptr, _| {
                validate_x11_pointer_dispatch(snap, ptr, &selected, request)
            });
            let (err, held) = result.unwrap_err();
            assert!(err.to_string().contains("cancelled"), "{err}");
            assert_eq!(held, None);
            assert_eq!(
                trace.fake_inputs.iter().map(|ev| (ev.event_type, ev.detail)).collect::<Vec<_>>(),
                [(xproto::MOTION_NOTIFY_EVENT, 0), (xproto::BUTTON_PRESS_EVENT, 3), (xproto::BUTTON_RELEASE_EVENT, 3)]
            );
            assert_eq!((trace.fake_inputs[0].root_x, trace.fake_inputs[0].root_y), (10, 20));
            assert_eq!(trace.inputs_at_ungrab, [3]);
        }

        #[test]
        fn x11_cancelled_transport_recovers_drag_button_before_next_command() {
            let selected = selected_dp1();
            let config =
                || MockX11Config::simple(800, 600, vec![dual_outputs().remove(0)], (100, 100), DispatchFault::None);
            let mut drag = config();
            let cancelled = cancel_on(&mut drag, xproto::BUTTON_PRESS_EVENT);
            let (listener, display) = bind_mock_x11_tcp();
            let trace = Arc::new(Mutex::new(MockX11Trace::default()));
            let recorded = Arc::clone(&trace);
            let server = thread::spawn(move || {
                for connection in [drag, config(), config()] {
                    spawn_mock_x11_server(expect_mock_client(&listener), connection, Arc::clone(&recorded))
                        .join()
                        .unwrap();
                }
            });
            let dispatch = |request, flag| {
                x11_dispatch_pointer(
                    &display,
                    selected.id,
                    false,
                    false,
                    Instant::now() + Duration::from_secs(2),
                    flag,
                    |snap, ptr| validate_x11_pointer_dispatch(snap, ptr, &selected, request),
                )
            };
            let err = dispatch(
                X11PointerRequest::Drag { from_x: 10, from_y: 20, to_x: 300, to_y: 400, button: 3 },
                cancelled,
            )
            .unwrap_err();
            assert_eq!(err.unreleased_button, None, "{err:?}");
            dispatch(X11PointerRequest::MoveAbsolute { x: 40, y: 50 }, Arc::new(AtomicBool::new(false))).unwrap();
            server.join().unwrap();
            let trace = trace.lock().unwrap();
            assert_eq!(
                trace.fake_inputs.iter().map(|ev| (ev.event_type, ev.detail)).collect::<Vec<_>>(),
                [
                    (xproto::MOTION_NOTIFY_EVENT, 0),
                    (xproto::BUTTON_PRESS_EVENT, 3),
                    (xproto::BUTTON_RELEASE_EVENT, 3),
                    (xproto::MOTION_NOTIFY_EVENT, 0)
                ]
            );
            assert_eq!((trace.fake_inputs[3].root_x, trace.fake_inputs[3].root_y), (40, 50));
        }

        fn cancel_on(config: &mut MockX11Config, event: u8) -> Arc<AtomicBool> {
            let cancelled = Arc::new(AtomicBool::new(false));
            let flag = Arc::clone(&cancelled);
            config.on_pointer_event = Some(Arc::new(move |seen| {
                if seen == event {
                    flag.store(true, Ordering::SeqCst);
                }
            }));
            cancelled
        }

        #[test]
        fn x11_cancel_stops_repeats_and_scroll_across_grab_yields() {
            let selected = selected_dp1();
            for (request, event, button) in [
                (X11PointerRequest::ClickInPlace { button: 2, repeat: 3 }, xproto::BUTTON_RELEASE_EVENT, 2),
                (X11PointerRequest::Scroll { dy: 1, dx: -4 }, xproto::BUTTON_RELEASE_EVENT, 5),
                (X11PointerRequest::Scroll { dy: -120, dx: 4 }, xproto::UNGRAB_SERVER_REQUEST, 4),
            ] {
                let mut config =
                    MockX11Config::simple(800, 600, vec![dual_outputs().remove(0)], (100, 100), DispatchFault::None);
                let cancelled = cancel_on(&mut config, event);
                let (result, trace) = run_wire_dispatch(config, selected.id, true, &cancelled, |snap, ptr, _| {
                    validate_x11_pointer_dispatch(snap, ptr, &selected, request)
                });
                let (err, held) = result.unwrap_err();
                assert!(err.to_string().contains("cancelled"), "{err}");
                assert_eq!(held, None);
                assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));
                let count = trace.fake_inputs.len();
                if event == xproto::BUTTON_RELEASE_EVENT {
                    assert_eq!(count, 2);
                } else {
                    assert!((2..2 * 120).contains(&count));
                }
                assert_eq!(trace.inputs_at_ungrab, [count]);
                for pair in trace.fake_inputs.chunks(2) {
                    assert_eq!((pair[0].event_type, pair[0].detail), (xproto::BUTTON_PRESS_EVENT, button));
                    assert_eq!((pair[1].event_type, pair[1].detail), (xproto::BUTTON_RELEASE_EVENT, button));
                }
            }
        }

        #[test]
        fn x11_scroll_revalidates_after_yielding() {
            let selected = selected_dp1();
            for (fault, expected) in [
                (DispatchFault::MoveOutputOnUngrab, "moved or changed"),
                (DispatchFault::AdvanceTimestampOnUngrab, "RandR configuration changed"),
                (DispatchFault::MovePointerOnUngrab, "outside the selected display"),
            ] {
                let (result, trace) = run_wire_dispatch(
                    MockX11Config::simple(800, 600, vec![dual_outputs().remove(0)], (100, 100), fault),
                    selected.id,
                    true,
                    &AtomicBool::new(false),
                    |snap, ptr, _| {
                        validate_x11_pointer_dispatch(
                            snap,
                            ptr,
                            &selected,
                            X11PointerRequest::Scroll { dy: 120, dx: 0 },
                        )
                    },
                );
                let (err, held) = result.unwrap_err();
                assert!(err.to_string().contains(expected), "{err}");
                assert_eq!(held, None);
                assert_eq!((trace.grab_count, trace.ungrab_count), (2, 2));
                assert!(!trace.fake_inputs.is_empty());
                assert_eq!(trace.inputs_at_ungrab, [trace.fake_inputs.len(); 2]);
            }
        }

        #[test]
        fn x11_pointer_dispatch_synchronizes_all_gestures_inside_server_grab() {
            let cancelled = AtomicBool::new(false);
            let hdmi = selected_hdmi();
            let dp1 = selected_dp1();

            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(1824, 768, dual_outputs(), (810, 20), DispatchFault::None),
                hdmi.id,
                false,
                &cancelled,
                |snap, ptr, _| {
                    assert!(ptr.is_none());
                    validate_x11_pointer_dispatch(snap, ptr, &hdmi, X11PointerRequest::MoveAbsolute { x: 805, y: 5 })
                },
            );
            res.unwrap();
            assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));
            assert_eq!(
                trace.fake_inputs,
                vec![RecordedFakeInput {
                    event_type: xproto::MOTION_NOTIFY_EVENT,
                    detail: 0,
                    root_x: 805,
                    root_y: 5,
                    while_grabbed: true,
                }]
            );

            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(1824, 768, dual_outputs(), (810, 20), DispatchFault::None),
                hdmi.id,
                true,
                &cancelled,
                |snap, ptr, _| {
                    assert_eq!(ptr, Some((810, 20)));
                    validate_x11_pointer_dispatch(snap, ptr, &hdmi, X11PointerRequest::MoveRelative { dx: 5, dy: 10 })
                },
            );
            res.unwrap();
            assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));
            assert_eq!(
                trace.fake_inputs,
                vec![RecordedFakeInput {
                    event_type: xproto::MOTION_NOTIFY_EVENT,
                    detail: 0,
                    root_x: 815,
                    root_y: 30,
                    while_grabbed: true,
                }]
            );

            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(1824, 768, dual_outputs(), (100, 100), DispatchFault::None),
                hdmi.id,
                false,
                &cancelled,
                |snap, ptr, _| {
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &hdmi,
                        X11PointerRequest::ClickAt { x: 810, y: 20, button: 3, repeat: 2 },
                    )
                },
            );
            res.unwrap();
            assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));
            assert!(trace.fake_inputs.iter().all(|ev| ev.while_grabbed));
            assert_eq!(
                trace.fake_inputs.iter().map(|ev| (ev.event_type, ev.detail, ev.root_x, ev.root_y)).collect::<Vec<_>>(),
                vec![
                    (xproto::MOTION_NOTIFY_EVENT, 0, 810, 20),
                    (xproto::BUTTON_PRESS_EVENT, 3, 0, 0),
                    (xproto::BUTTON_RELEASE_EVENT, 3, 0, 0),
                    (xproto::BUTTON_PRESS_EVENT, 3, 0, 0),
                    (xproto::BUTTON_RELEASE_EVENT, 3, 0, 0),
                ]
            );

            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(1824, 768, dual_outputs(), (100, 100), DispatchFault::None),
                hdmi.id,
                false,
                &cancelled,
                |snap, ptr, _| {
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &hdmi,
                        X11PointerRequest::Drag { from_x: 810, from_y: 10, to_x: 820, to_y: 30, button: 1 },
                    )
                },
            );
            res.unwrap();
            assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));
            assert!(trace.fake_inputs.iter().all(|ev| ev.while_grabbed));
            assert_eq!(
                trace.fake_inputs.iter().map(|ev| (ev.event_type, ev.detail, ev.root_x, ev.root_y)).collect::<Vec<_>>(),
                vec![
                    (xproto::MOTION_NOTIFY_EVENT, 0, 810, 10),
                    (xproto::BUTTON_PRESS_EVENT, 1, 0, 0),
                    (xproto::MOTION_NOTIFY_EVENT, 0, 820, 30),
                    (xproto::BUTTON_RELEASE_EVENT, 1, 0, 0),
                ]
            );

            let single = vec![dual_outputs().remove(0)];
            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(800, 600, single, (100, 100), DispatchFault::None),
                dp1.id,
                true,
                &cancelled,
                |snap, ptr, _| {
                    assert_eq!(ptr, Some((100, 100)));
                    validate_x11_pointer_dispatch(snap, ptr, &dp1, X11PointerRequest::Scroll { dy: 1, dx: -2 })
                },
            );
            res.unwrap();
            assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));
            assert!(trace.fake_inputs.iter().all(|ev| ev.while_grabbed));
            assert_eq!(
                trace.fake_inputs.iter().map(|ev| (ev.event_type, ev.detail)).collect::<Vec<_>>(),
                vec![
                    (xproto::BUTTON_PRESS_EVENT, 5),
                    (xproto::BUTTON_RELEASE_EVENT, 5),
                    (xproto::BUTTON_PRESS_EVENT, 6),
                    (xproto::BUTTON_RELEASE_EVENT, 6),
                    (xproto::BUTTON_PRESS_EVENT, 6),
                    (xproto::BUTTON_RELEASE_EVENT, 6),
                ]
            );
        }

        #[test]
        fn x11_pointer_dispatch_rejects_dispatch_time_layout_changes_with_zero_xtest_input() {
            let cancelled = AtomicBool::new(false);
            let hdmi = selected_hdmi();

            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(1824, 768, dual_outputs(), (810, 20), DispatchFault::RejectGrabServer),
                hdmi.id,
                false,
                &cancelled,
                |snap, ptr, _| {
                    validate_x11_pointer_dispatch(snap, ptr, &hdmi, X11PointerRequest::MoveAbsolute { x: 805, y: 5 })
                },
            );
            let (err, maybe_button) = res.unwrap_err();
            assert!(err.to_string().contains("GrabServer rejected"), "{err}");
            assert!(maybe_button.is_none());
            assert!(trace.fake_inputs.is_empty());
            assert_eq!((trace.grab_count, trace.ungrab_count), (0, 0));

            for (label, status, expected_msg) in [
                ("frozen pointer grab", xproto::GrabStatus::FROZEN, "frozen"),
                ("active pointer grab", xproto::GrabStatus::ALREADY_GRABBED, "grabbed by another client"),
            ] {
                let (res, trace) = run_wire_dispatch(
                    MockX11Config::simple(1824, 768, dual_outputs(), (810, 20), DispatchFault::PointerGrabbed(status)),
                    hdmi.id,
                    false,
                    &cancelled,
                    |snap, ptr, _| {
                        validate_x11_pointer_dispatch(
                            snap,
                            ptr,
                            &hdmi,
                            X11PointerRequest::ClickAt { x: 810, y: 20, button: 1, repeat: 1 },
                        )
                    },
                );
                let (err, maybe_button) = res.unwrap_err();
                assert!(err.to_string().contains(expected_msg), "{label}: {err}");
                assert!(maybe_button.is_none());
                assert!(trace.fake_inputs.is_empty(), "{label}: sent {:?}", trace.fake_inputs);
                assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false), "{label}");
            }

            for (label, req, expected_msg) in [
                (
                    "confined click",
                    X11PointerRequest::ClickAt { x: 810, y: 20, button: 1, repeat: 1 },
                    "did not reach the requested click destination",
                ),
                (
                    "confined drag",
                    X11PointerRequest::Drag { from_x: 810, from_y: 10, to_x: 820, to_y: 30, button: 1 },
                    "did not reach the requested drag start",
                ),
            ] {
                let (res, trace) = run_wire_dispatch(
                    MockX11Config::simple(
                        1824,
                        768,
                        dual_outputs(),
                        (119, 100),
                        DispatchFault::ConfinePointerTo(119, 100),
                    ),
                    hdmi.id,
                    false,
                    &cancelled,
                    |snap, ptr, _| validate_x11_pointer_dispatch(snap, ptr, &hdmi, req),
                );
                let (err, maybe_button) = res.unwrap_err();
                assert!(err.to_string().contains(expected_msg), "{label}: {err}");
                assert!(maybe_button.is_none());
                assert!(
                    trace.fake_inputs.iter().all(|ev| ev.event_type == xproto::MOTION_NOTIFY_EVENT),
                    "{label}: button event sent despite confinement: {:?}",
                    trace.fake_inputs
                );
                assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false), "{label}");
            }

            for (label, fault) in [
                ("timestamp advanced mid-check", DispatchFault::AdvanceTimestampOnSecondResources),
                ("RandR ScreenChangeNotify during verify", DispatchFault::EmitRandrEventDuringVerify),
                ("root ConfigureNotify during verify", DispatchFault::EmitConfigureNotifyDuringVerify),
                ("RESOURCE_MANAGER PropertyNotify during verify", DispatchFault::EmitResourceManagerNotifyDuringVerify),
                ("INVALID_CONFIG_TIME on GetOutputInfo", DispatchFault::InvalidConfigTimeOnOutputInfo),
            ] {
                let (res, trace) = run_wire_dispatch(
                    MockX11Config::simple(1824, 768, dual_outputs(), (810, 20), fault),
                    hdmi.id,
                    false,
                    &cancelled,
                    |snap, ptr, _| {
                        validate_x11_pointer_dispatch(
                            snap,
                            ptr,
                            &hdmi,
                            X11PointerRequest::ClickAt { x: 810, y: 20, button: 1, repeat: 1 },
                        )
                    },
                );
                let (err, maybe_button) = res.expect_err(label);
                assert!(err.to_string().contains("RandR configuration changed"), "{label}: {err}");
                assert!(maybe_button.is_none());
                assert!(trace.fake_inputs.is_empty(), "{label}: sent {:?}", trace.fake_inputs);
                assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false), "{label}");
            }

            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(1824, 768, dual_outputs(), (810, 20), DispatchFault::EmitPreGrabRandrEvent),
                hdmi.id,
                false,
                &cancelled,
                |snap, ptr, _| {
                    validate_x11_pointer_dispatch(snap, ptr, &hdmi, X11PointerRequest::MoveAbsolute { x: 805, y: 5 })
                },
            );
            res.unwrap();
            assert_eq!(trace.fake_inputs.len(), 1);
            assert!(trace.fake_inputs[0].while_grabbed);
            assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));

            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(1824, 768, dual_outputs(), (810, 20), DispatchFault::None),
                hdmi.id,
                false,
                &cancelled,
                |snap, ptr, shared_deadline| {
                    let verified = validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &hdmi,
                        X11PointerRequest::MoveAbsolute { x: 805, y: 5 },
                    )?;
                    shared_deadline.set(Instant::now() - Duration::from_secs(1));
                    Ok(verified)
                },
            );
            assert!(res.is_err(), "expired deadline must fail dispatch");
            assert!(
                trace.fake_inputs.is_empty(),
                "unsent FakeInput was flushed after timeout: {:?}",
                trace.fake_inputs
            );
            assert_eq!(trace.ungrab_count, 0, "dirty timeout path must close socket instead of flushing UngrabServer");

            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(
                    1824,
                    768,
                    dual_outputs(),
                    (100, 100),
                    DispatchFault::FailFirstButtonReleaseWithX11Error,
                ),
                hdmi.id,
                false,
                &cancelled,
                |snap, ptr, _| {
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &hdmi,
                        X11PointerRequest::Drag { from_x: 810, from_y: 10, to_x: 820, to_y: 30, button: 1 },
                    )
                },
            );
            let (err, maybe_button) = res.unwrap_err();
            assert!(err.to_string().contains("X11 XTest pointer injection failed"), "{err}");
            assert!(maybe_button.is_none(), "inline release succeeded so no external recovery needed");
            assert_eq!(
                trace.fake_inputs.iter().map(|ev| (ev.event_type, ev.detail)).collect::<Vec<_>>(),
                vec![
                    (xproto::MOTION_NOTIFY_EVENT, 0),
                    (xproto::BUTTON_PRESS_EVENT, 1),
                    (xproto::MOTION_NOTIFY_EVENT, 0),
                    (xproto::BUTTON_RELEASE_EVENT, 1),
                ],
                "recovery must emit a checked BUTTON_RELEASE after failed release"
            );
            assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));

            let cancel_mid_dispatch = AtomicBool::new(false);
            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(1824, 768, dual_outputs(), (810, 20), DispatchFault::None),
                hdmi.id,
                false,
                &cancel_mid_dispatch,
                |snap, ptr, _| {
                    let verified = validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &hdmi,
                        X11PointerRequest::MoveAbsolute { x: 805, y: 5 },
                    )?;
                    cancel_mid_dispatch.store(true, Ordering::SeqCst);
                    Ok(verified)
                },
            );
            assert!(res.unwrap_err().0.to_string().contains("cancelled"));
            assert!(trace.fake_inputs.is_empty());
            assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));

            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(
                    1824,
                    768,
                    dual_outputs(),
                    (100, 100),
                    DispatchFault::DriftPointerAfterFirstClick(100, 100),
                ),
                hdmi.id,
                false,
                &cancelled,
                |snap, ptr, _| {
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &hdmi,
                        X11PointerRequest::ClickAt { x: 810, y: 20, button: 1, repeat: 2 },
                    )
                },
            );
            let (err, maybe_button) = res.unwrap_err();
            assert!(err.to_string().contains("did not reach the requested click destination"), "{err}");
            assert!(maybe_button.is_none());
            assert_eq!(
                trace.fake_inputs.iter().map(|ev| (ev.event_type, ev.detail)).collect::<Vec<_>>(),
                vec![
                    (xproto::MOTION_NOTIFY_EVENT, 0),
                    (xproto::BUTTON_PRESS_EVENT, 1),
                    (xproto::BUTTON_RELEASE_EVENT, 1),
                ],
                "second click must abort before BUTTON_PRESS after pointer drifted off target"
            );
            assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));

            let dp1 = selected_dp1();
            let single = vec![dual_outputs().remove(0)];
            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(
                    800,
                    600,
                    single.clone(),
                    (100, 100),
                    DispatchFault::DriftPointerAfterFirstClick(900, 100),
                ),
                dp1.id,
                true,
                &cancelled,
                |snap, ptr, _| {
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &dp1,
                        X11PointerRequest::ClickInPlace { button: 1, repeat: 2 },
                    )
                },
            );
            let (err, maybe_button) = res.unwrap_err();
            assert!(err.to_string().contains("outside the selected display"), "{err}");
            assert!(maybe_button.is_none());
            assert_eq!(
                trace.fake_inputs.iter().map(|ev| (ev.event_type, ev.detail)).collect::<Vec<_>>(),
                vec![(xproto::BUTTON_PRESS_EVENT, 1), (xproto::BUTTON_RELEASE_EVENT, 1)],
                "second in-place click must abort before BUTTON_PRESS after pointer left display"
            );
            assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));

            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(
                    800,
                    600,
                    single,
                    (100, 100),
                    DispatchFault::DriftPointerAfterFirstClick(900, 100),
                ),
                dp1.id,
                true,
                &cancelled,
                |snap, ptr, _| {
                    validate_x11_pointer_dispatch(snap, ptr, &dp1, X11PointerRequest::Scroll { dy: 1, dx: -2 })
                },
            );
            let (err, maybe_button) = res.unwrap_err();
            assert!(err.to_string().contains("outside the selected display"), "{err}");
            assert!(maybe_button.is_none());
            assert_eq!(
                trace.fake_inputs.iter().map(|ev| (ev.event_type, ev.detail)).collect::<Vec<_>>(),
                vec![(xproto::BUTTON_PRESS_EVENT, 5), (xproto::BUTTON_RELEASE_EVENT, 5)],
                "second scroll axis must abort before BUTTON_PRESS after pointer left display"
            );
            assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));

            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(1824, 768, dual_outputs(), (100, 100), DispatchFault::RejectButton(3)),
                hdmi.id,
                false,
                &cancelled,
                |snap, ptr, _| {
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &hdmi,
                        X11PointerRequest::Drag { from_x: 810, from_y: 10, to_x: 820, to_y: 30, button: 3 },
                    )
                },
            );
            let (err, maybe_button) = res.unwrap_err();
            assert!(err.to_string().contains("X11 XTest pointer injection failed"), "{err}");
            assert!(maybe_button.is_none(), "server-rejected drag press must not schedule button release");
            assert_eq!(
                trace.fake_inputs.iter().map(|ev| (ev.event_type, ev.root_x, ev.root_y)).collect::<Vec<_>>(),
                vec![(xproto::MOTION_NOTIFY_EVENT, 810, 10)],
                "rejected drag press must not move pointer to drop destination"
            );
            assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));

            let (res, trace) = run_wire_dispatch(
                MockX11Config::simple(1824, 768, dual_outputs(), (810, 20), DispatchFault::IgnorePointerMotion),
                hdmi.id,
                true,
                &cancelled,
                |snap, ptr, _| {
                    validate_x11_pointer_dispatch(snap, ptr, &hdmi, X11PointerRequest::MoveRelative { dx: 5, dy: 10 })
                },
            );
            assert!(res.unwrap_err().0.to_string().contains("verify the X11 pointer destination"));
            assert_eq!((trace.grab_count, trace.ungrab_count, trace.currently_grabbed), (1, 1, false));
        }

        #[test]
        fn x11_rejected_horizontal_wheel_button_does_not_wedge_subsequent_pointer_input() {
            let dp1 = selected_dp1();
            let single = vec![dual_outputs().remove(0)];
            let (listener, display) = bind_mock_x11_tcp();
            let trace1 = Arc::new(Mutex::new(MockX11Trace::default()));
            let trace2 = Arc::new(Mutex::new(MockX11Trace::default()));
            let t1 = Arc::clone(&trace1);
            let t2 = Arc::clone(&trace2);
            let single_c1 = single.clone();
            let server_thread = thread::spawn(move || {
                let s1 = expect_mock_client(&listener);
                let h1 = spawn_mock_x11_server(
                    s1,
                    MockX11Config::simple(800, 600, single_c1, (100, 100), DispatchFault::RejectButton(6)),
                    t1,
                );
                let s2 = expect_mock_client(&listener);
                let h2 = spawn_mock_x11_server(
                    s2,
                    MockX11Config::simple(800, 600, single, (100, 100), DispatchFault::RejectButton(6)),
                    t2,
                );
                h1.join().unwrap();
                h2.join().unwrap();
            });

            let scroll_err = x11_dispatch_pointer(
                &display,
                dp1.id,
                true,
                false,
                Instant::now() + Duration::from_secs(2),
                Arc::new(AtomicBool::new(false)),
                |snap, ptr| validate_x11_pointer_dispatch(snap, ptr, &dp1, X11PointerRequest::Scroll { dy: 0, dx: -2 }),
            )
            .unwrap_err();
            assert!(scroll_err.error.to_string().contains("X11 XTest pointer injection failed"), "{scroll_err:?}");
            assert!(
                scroll_err.unreleased_button.is_none(),
                "rejected XTest button must not leave an unreleased_button: {scroll_err:?}"
            );

            x11_dispatch_pointer(
                &display,
                dp1.id,
                false,
                false,
                Instant::now() + Duration::from_secs(2),
                Arc::new(AtomicBool::new(false)),
                |snap, ptr| {
                    validate_x11_pointer_dispatch(snap, ptr, &dp1, X11PointerRequest::MoveAbsolute { x: 200, y: 150 })
                },
            )
            .unwrap();
            server_thread.join().unwrap();

            assert!(trace1.lock().unwrap().fake_inputs.is_empty());
            assert_eq!(
                trace2.lock().unwrap().fake_inputs,
                vec![RecordedFakeInput {
                    event_type: xproto::MOTION_NOTIFY_EVENT,
                    detail: 0,
                    root_x: 200,
                    root_y: 150,
                    while_grabbed: true,
                }]
            );
        }

        #[test]
        fn x11_public_dispatch_recovery_only_runs_when_press_bytes_were_written() {
            let hdmi = selected_hdmi();

            let dp1 = selected_dp1();
            let single = vec![dual_outputs().remove(0)];
            let (listener, display) = bind_mock_x11_tcp();
            let trace = Arc::new(Mutex::new(MockX11Trace::default()));
            let trace_srv = Arc::clone(&trace);
            let server_thread = thread::spawn(move || {
                let stream = expect_mock_client(&listener);
                let h = spawn_mock_x11_server(
                    stream,
                    MockX11Config::simple(800, 600, single, (100, 100), DispatchFault::None),
                    trace_srv,
                );
                h.join().unwrap();
                assert!(
                    accept_mock_client(&listener, Duration::from_millis(80)).is_none(),
                    "must not open a recovery connection when no press bytes were sent"
                );
            });
            let deadline = Instant::now() + Duration::from_millis(80);
            let err = x11_dispatch_pointer(
                &display,
                dp1.id,
                true,
                false,
                deadline,
                Arc::new(AtomicBool::new(false)),
                |snap, ptr| {
                    let verified = validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &dp1,
                        X11PointerRequest::ClickInPlace { button: 1, repeat: 1 },
                    )?;
                    while Instant::now() < deadline {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Ok(verified)
                },
            )
            .unwrap_err();
            server_thread.join().unwrap();
            assert!(
                err.error.to_string().contains("X11 XTest button send failed")
                    && err.error.to_string().contains("deadline expired"),
                "expected pre-write transport timeout at XTest button send, got {err:?}"
            );
            assert!(err.unreleased_button.is_none());
            assert!(trace.lock().unwrap().fake_inputs.is_empty());

            let (listener, display) = bind_mock_x11_tcp();
            let trace1 = Arc::new(Mutex::new(MockX11Trace::default()));
            let trace2 = Arc::new(Mutex::new(MockX11Trace::default()));
            let t1 = Arc::clone(&trace1);
            let t2 = Arc::clone(&trace2);
            let server_thread = thread::spawn(move || {
                let s1 = expect_mock_client(&listener);
                let h1 = spawn_mock_x11_server(
                    s1,
                    MockX11Config::simple(1824, 768, dual_outputs(), (100, 100), DispatchFault::CloseAfterButtonPress),
                    t1,
                );
                let s2 = expect_mock_client(&listener);
                let h2 = spawn_mock_x11_server(
                    s2,
                    MockX11Config::simple(1824, 768, dual_outputs(), (810, 20), DispatchFault::None),
                    t2,
                );
                h1.join().unwrap();
                h2.join().unwrap();
            });
            let err = x11_dispatch_pointer(
                &display,
                hdmi.id,
                false,
                false,
                Instant::now() + Duration::from_secs(2),
                Arc::new(AtomicBool::new(false)),
                |snap, ptr| {
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &hdmi,
                        X11PointerRequest::ClickAt { x: 810, y: 20, button: 1, repeat: 1 },
                    )
                },
            )
            .unwrap_err();
            server_thread.join().unwrap();
            assert!(err.unreleased_button.is_none(), "recovery connection confirmed release: {err:?}");
            assert_eq!(
                trace2.lock().unwrap().fake_inputs.iter().map(|ev| (ev.event_type, ev.detail)).collect::<Vec<_>>(),
                vec![(xproto::BUTTON_RELEASE_EVENT, 1)],
                "recovery connection must send checked BUTTON_RELEASE"
            );

            let (listener, display) = bind_mock_x11_tcp();
            let trace1 = Arc::new(Mutex::new(MockX11Trace::default()));
            let trace2 = Arc::new(Mutex::new(MockX11Trace::default()));
            let t1 = Arc::clone(&trace1);
            let t2 = Arc::clone(&trace2);
            let server_thread = thread::spawn(move || {
                let s1 = expect_mock_client(&listener);
                let h1 = spawn_mock_x11_server(
                    s1,
                    MockX11Config::simple(1824, 768, dual_outputs(), (100, 100), DispatchFault::CloseAfterButtonPress),
                    t1,
                );
                let s2 = expect_mock_client(&listener);
                let h2 = spawn_mock_x11_server(
                    s2,
                    MockX11Config::simple(
                        1824,
                        768,
                        dual_outputs(),
                        (810, 20),
                        DispatchFault::FailAllButtonReleasesWithX11Error,
                    ),
                    t2,
                );
                h1.join().unwrap();
                h2.join().unwrap();
            });
            let err = x11_dispatch_pointer(
                &display,
                hdmi.id,
                false,
                false,
                Instant::now() + Duration::from_secs(2),
                Arc::new(AtomicBool::new(false)),
                |snap, ptr| {
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &hdmi,
                        X11PointerRequest::ClickAt { x: 810, y: 20, button: 1, repeat: 1 },
                    )
                },
            )
            .unwrap_err();
            server_thread.join().unwrap();
            assert_eq!(err.unreleased_button, Some(1));
            assert!(err.error.to_string().contains("failed to confirm release of X11 button 1"), "{err:?}");
        }

        #[test]
        fn x11_two_client_randr_swap_is_serialized_around_grab_server_boundary() {
            let hdmi = selected_hdmi();
            let outputs = Arc::new(Mutex::new(dual_outputs()));
            let grab_sync = Arc::new((Mutex::new(false), Condvar::new()));
            let (listener, display) = bind_mock_x11_tcp();

            let (c2_go_tx, c2_go_rx) = std::sync::mpsc::channel();
            let (c2_sent_tx, c2_sent_rx) = std::sync::mpsc::channel();
            let (c2_done_tx, c2_done_rx) = std::sync::mpsc::channel();
            let trace1 = Arc::new(Mutex::new(MockX11Trace::default()));
            let trace2 = Arc::new(Mutex::new(MockX11Trace::default()));
            let trace3 = Arc::new(Mutex::new(MockX11Trace::default()));

            let trigger_c2 = Arc::new(Mutex::new(Some(move || {
                let _ = c2_go_tx.send(());
                c2_sent_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            })));

            let outputs_srv = Arc::clone(&outputs);
            let grab_sync_srv = Arc::clone(&grab_sync);
            let t1 = Arc::clone(&trace1);
            let t2 = Arc::clone(&trace2);
            let t3 = Arc::clone(&trace3);
            let hook_holder = Arc::clone(&trigger_c2);
            let server_thread = thread::spawn(move || {
                let s2 = expect_mock_client(&listener);
                let h2 = spawn_mock_x11_server(
                    s2,
                    MockX11Config {
                        root_width: 1824,
                        root_height: 768,
                        outputs: Arc::clone(&outputs_srv),
                        pointer: (100, 100),
                        fault: DispatchFault::None,
                        grab_sync: Some(Arc::clone(&grab_sync_srv)),
                        wait_for_ungrab: true,
                        on_first_resources: None,
                        on_pointer_event: None,
                    },
                    t2,
                );
                let s1 = expect_mock_client(&listener);
                let h1 = spawn_mock_x11_server(
                    s1,
                    MockX11Config {
                        root_width: 1824,
                        root_height: 768,
                        outputs: Arc::clone(&outputs_srv),
                        pointer: (100, 100),
                        fault: DispatchFault::None,
                        grab_sync: Some(Arc::clone(&grab_sync_srv)),
                        wait_for_ungrab: false,
                        on_first_resources: Some(Arc::new(move || {
                            if let Some(trigger) = hook_holder.lock().unwrap().take() {
                                trigger();
                            }
                        })),
                        on_pointer_event: None,
                    },
                    t1,
                );
                let s3 = expect_mock_client(&listener);
                let h3 = spawn_mock_x11_server(
                    s3,
                    MockX11Config {
                        root_width: 1824,
                        root_height: 768,
                        outputs: outputs_srv,
                        pointer: (810, 20),
                        fault: DispatchFault::None,
                        grab_sync: None,
                        wait_for_ungrab: false,
                        on_first_resources: None,
                        on_pointer_event: None,
                    },
                    t3,
                );
                h1.join().unwrap();
                h2.join().unwrap();
                h3.join().unwrap();
            });

            let (conn2, _, _) = connect_x11_to(Some(&display), Instant::now() + Duration::from_secs(2)).unwrap();
            let _ = conn2.extension_information(randr::X11_EXTENSION_NAME).unwrap();
            let c2_thread = thread::spawn(move || {
                c2_go_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                let c_dp1 =
                    randr::set_crtc_config(&conn2, 100, 100, 100, 1024, 0, 1, randr::Rotation::ROTATE0, &[10]).unwrap();
                let c_hdmi =
                    randr::set_crtc_config(&conn2, 101, 100, 100, 0, 0, 1, randr::Rotation::ROTATE0, &[11]).unwrap();
                conn2.flush().unwrap();
                let _ = c2_sent_tx.send(());
                assert_eq!(c_dp1.reply().unwrap().status, randr::SetConfig::SUCCESS);
                assert_eq!(c_hdmi.reply().unwrap().status, randr::SetConfig::SUCCESS);
                let _ = c2_done_tx.send(());
            });

            x11_dispatch_pointer(
                &display,
                hdmi.id,
                false,
                false,
                Instant::now() + Duration::from_secs(2),
                Arc::new(AtomicBool::new(false)),
                |snap, ptr| {
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &hdmi,
                        X11PointerRequest::ClickAt { x: 810, y: 20, button: 1, repeat: 1 },
                    )
                },
            )
            .unwrap();
            c2_done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            c2_thread.join().unwrap();

            let err2 = x11_dispatch_pointer(
                &display,
                hdmi.id,
                false,
                false,
                Instant::now() + Duration::from_secs(2),
                Arc::new(AtomicBool::new(false)),
                |snap, ptr| {
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &hdmi,
                        X11PointerRequest::ClickAt { x: 810, y: 20, button: 1, repeat: 1 },
                    )
                },
            )
            .unwrap_err();
            server_thread.join().unwrap();

            let t1 = trace1.lock().unwrap();
            assert_eq!((t1.grab_count, t1.ungrab_count, t1.currently_grabbed), (1, 1, false));
            assert_eq!(t1.fake_inputs.len(), 3);
            assert!(t1.fake_inputs.iter().all(|ev| ev.while_grabbed));
            assert!(
                t1.fake_input_hdmi_x.iter().all(|&x| x == 800),
                "every XTest event in dispatch 1 must have run while HDMI-1 was still at x=800: {:?}",
                t1.fake_input_hdmi_x
            );

            assert!(err2.error.to_string().contains("moved or changed"), "{err2:?}");
            assert!(err2.unreleased_button.is_none());
            let t3 = trace3.lock().unwrap();
            assert!(t3.fake_inputs.is_empty());
            assert_eq!((t3.grab_count, t3.ungrab_count, t3.currently_grabbed), (1, 1, false));
        }

        #[test]
        #[ignore = "requires an isolated Xvfb display"]
        fn x11_xvfb_two_client_randr_and_grab_regression() {
            let display = std::env::var("OPENDYV_TEST_DISPLAY")
                .ok()
                .filter(|display| !display.trim().is_empty())
                .expect("set OPENDYV_TEST_DISPLAY to an isolated Xvfb");
            let deadline = Instant::now() + Duration::from_secs(5);
            let (conn2, screen_num, _) = connect_x11_to(Some(&display), deadline).unwrap();
            let root = conn2.setup().roots[screen_num].root;
            let layout = list_x11_displays_on_connection(&conn2, screen_num).unwrap();
            let selected = layout.displays[0].clone();

            let observer = conn2.generate_id().unwrap();
            xproto::create_window(
                &conn2,
                x11rb::COPY_DEPTH_FROM_PARENT,
                observer,
                root,
                0,
                0,
                selected.width as u16,
                selected.height as u16,
                0,
                xproto::WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &xproto::CreateWindowAux::new()
                    .event_mask(xproto::EventMask::BUTTON_PRESS | xproto::EventMask::BUTTON_RELEASE),
            )
            .unwrap();
            xproto::map_window(&conn2, observer).unwrap();

            let confine = conn2.generate_id().unwrap();
            xproto::create_window(
                &conn2,
                x11rb::COPY_DEPTH_FROM_PARENT,
                confine,
                observer,
                0,
                0,
                100,
                100,
                0,
                xproto::WindowClass::INPUT_OUTPUT,
                x11rb::COPY_FROM_PARENT,
                &xproto::CreateWindowAux::new()
                    .event_mask(xproto::EventMask::BUTTON_PRESS | xproto::EventMask::BUTTON_RELEASE),
            )
            .unwrap();
            xproto::map_window(&conn2, confine).unwrap();
            conn2.sync().unwrap();

            let drain_button_events = |conn: &x11rb::rust_connection::RustConnection<_>| {
                let mut count = 0usize;
                conn.sync().unwrap();
                while let Some(ev) = conn.poll_for_event().unwrap() {
                    if matches!(ev, Event::ButtonPress(_) | Event::ButtonRelease(_)) {
                        count += 1;
                    }
                }
                count
            };
            let _ = drain_button_events(&conn2);

            let (probe, _, _) = connect_x11_to(Some(&display), deadline).unwrap();
            xproto::warp_pointer(&conn2, x11rb::NONE, root, 0, 0, 0, 0, 250, 250).unwrap().check().unwrap();
            let grab = linux::grab_pointer_for_probe(&probe, root).unwrap();
            assert_eq!(grab.status, xproto::GrabStatus::SUCCESS);
            for event in [xproto::BUTTON_PRESS_EVENT, xproto::BUTTON_RELEASE_EVENT] {
                xtest::fake_input(&conn2, event, 1, x11rb::CURRENT_TIME, x11rb::NONE, 0, 0, 0)
                    .unwrap()
                    .check()
                    .unwrap();
            }
            assert_eq!(drain_button_events(&conn2), 0);
            xproto::ungrab_pointer(&probe, x11rb::CURRENT_TIME).unwrap().check().unwrap();
            assert_eq!(drain_button_events(&conn2), 2, "the probe must preserve a concurrent click");
            drop(probe);

            let grab = xproto::grab_pointer(
                &conn2,
                false,
                observer,
                xproto::EventMask::BUTTON_PRESS | xproto::EventMask::BUTTON_RELEASE,
                xproto::GrabMode::SYNC,
                xproto::GrabMode::ASYNC,
                x11rb::NONE,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .unwrap()
            .reply()
            .unwrap();
            assert_eq!(grab.status, xproto::GrabStatus::SUCCESS);
            let err = x11_dispatch_pointer(
                &display,
                selected.id,
                false,
                false,
                Instant::now() + Duration::from_secs(2),
                Arc::new(AtomicBool::new(false)),
                |snap, ptr| {
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &selected,
                        X11PointerRequest::ClickAt { x: 250, y: 250, button: 1, repeat: 1 },
                    )
                },
            )
            .unwrap_err();
            assert!(err.error.to_string().contains("grabbed") || err.error.to_string().contains("frozen"), "{err:?}");
            xproto::allow_events(&conn2, xproto::Allow::REPLAY_POINTER, x11rb::CURRENT_TIME).unwrap();
            xproto::ungrab_pointer(&conn2, x11rb::CURRENT_TIME).unwrap();
            assert_eq!(drain_button_events(&conn2), 0, "frozen pointer must not receive delayed click after thaw");

            let grab = xproto::grab_pointer(
                &conn2,
                false,
                confine,
                xproto::EventMask::BUTTON_PRESS | xproto::EventMask::BUTTON_RELEASE,
                xproto::GrabMode::ASYNC,
                xproto::GrabMode::ASYNC,
                confine,
                x11rb::NONE,
                x11rb::CURRENT_TIME,
            )
            .unwrap()
            .reply()
            .unwrap();
            assert_eq!(grab.status, xproto::GrabStatus::SUCCESS);
            let err = x11_dispatch_pointer(
                &display,
                selected.id,
                false,
                false,
                Instant::now() + Duration::from_secs(2),
                Arc::new(AtomicBool::new(false)),
                |snap, ptr| {
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &selected,
                        X11PointerRequest::ClickAt { x: 300, y: 300, button: 1, repeat: 1 },
                    )
                },
            )
            .unwrap_err();
            xproto::ungrab_pointer(&conn2, x11rb::CURRENT_TIME).unwrap();
            assert!(
                err.error.to_string().contains("grabbed") || err.error.to_string().contains("did not reach"),
                "{err:?}"
            );
            assert_eq!(drain_button_events(&conn2), 0, "confined click must deliver zero button events");

            let atom = xproto::intern_atom(&conn2, false, b"OPENDYV_SHIFTED").unwrap().reply().unwrap().atom;
            let (c2, c2_scr, _) = connect_x11_to(Some(&display), Instant::now() + Duration::from_secs(5)).unwrap();
            let c2_root = c2.setup().roots[c2_scr].root;
            let _ = c2.extension_information(randr::X11_EXTENSION_NAME).unwrap();
            let c2_selected = selected.clone();
            let (c1_ready_tx, c1_ready_rx) = std::sync::mpsc::channel();
            let (c2_flushed_tx, c2_flushed_rx) = std::sync::mpsc::channel();
            let c2_handle = thread::spawn(move || {
                c1_ready_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                let cookie = randr::set_monitor(
                    &c2,
                    c2_root,
                    randr::MonitorInfo {
                        name: atom,
                        primary: true,
                        automatic: false,
                        x: 100,
                        y: 0,
                        width: (c2_selected.width as u16).saturating_sub(100),
                        height: c2_selected.height as u16,
                        width_in_millimeters: 200,
                        height_in_millimeters: 150,
                        outputs: vec![c2_selected.id],
                    },
                )
                .unwrap();
                c2.flush().unwrap();
                let _ = c2_flushed_tx.send(());
                cookie.check().unwrap();
            });
            let first = x11_dispatch_pointer(
                &display,
                selected.id,
                false,
                false,
                Instant::now() + Duration::from_secs(2),
                Arc::new(AtomicBool::new(false)),
                |snap, ptr| {
                    let _ = c1_ready_tx.send(());
                    c2_flushed_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &selected,
                        X11PointerRequest::ClickAt { x: 250, y: 250, button: 1, repeat: 1 },
                    )
                },
            );
            c2_handle.join().unwrap();
            first.unwrap();
            assert_eq!(drain_button_events(&conn2), 2, "click inside GrabServer must deliver press + release");

            let err = x11_dispatch_pointer(
                &display,
                selected.id,
                false,
                false,
                Instant::now() + Duration::from_secs(2),
                Arc::new(AtomicBool::new(false)),
                |snap, ptr| {
                    validate_x11_pointer_dispatch(
                        snap,
                        ptr,
                        &selected,
                        X11PointerRequest::ClickAt { x: 250, y: 250, button: 1, repeat: 1 },
                    )
                },
            )
            .unwrap_err();
            assert!(
                err.error.to_string().contains("no longer present")
                    || err.error.to_string().contains("moved or changed"),
                "{err:?}"
            );
            assert_eq!(drain_button_events(&conn2), 0, "stale layout after RRSetMonitor must deliver zero input");

            if let Ok(c) = randr::delete_monitor(&conn2, root, atom) {
                let _ = c.check();
            }
            let _ = xproto::destroy_window(&conn2, confine);
            let _ = xproto::destroy_window(&conn2, observer);
            let _ = conn2.sync();
        }
    }

    #[test]
    fn capture_display_frame_brackets_normal_and_layered_capture_across_desktop_switches() {
        use std::sync::atomic::AtomicUsize;

        let display = DisplayInfo {
            id: 1,
            name: "Primary".into(),
            x: 0,
            y: 0,
            width: 32,
            height: 32,
            scale_factor: 1.0,
            is_primary: true,
        };
        let switched = Arc::new(AtomicBool::new(false));
        let desktop = {
            let flag = Arc::clone(&switched);
            SessionDesktop::with_probe(move || {
                if flag.load(Ordering::Acquire) { DesktopAccess::SwitchedAway } else { DesktopAccess::Active }
            })
        };
        let rgba = vec![120u8; 32 * 32 * 4];

        // 1. Pre-capture pause skips both display queries and capture calls (normal + layered).
        switched.store(true, Ordering::Release);
        for layered in [false, true] {
            let calls = AtomicUsize::new(0);
            let err = capture_display_frame(
                &desktop,
                layered,
                || {
                    calls.fetch_add(1, Ordering::AcqRel);
                    Ok(display.clone())
                },
                |_| {
                    calls.fetch_add(1, Ordering::AcqRel);
                    Ok((32, 32, rgba.clone()))
                },
                |_| {
                    calls.fetch_add(1, Ordering::AcqRel);
                    Some(Ok(rgba.clone()))
                },
            )
            .unwrap_err();
            assert!(matches!(err, PlatformError::DesktopPaused), "layered={layered}: {err}");
            assert_eq!(calls.load(Ordering::Acquire), 0, "layered={layered} must not touch capture while paused");
        }

        // 2. Mid-capture switch with BitBlt/xcap error maps cleanly to DesktopPaused (normal + layered).
        for layered in [false, true] {
            switched.store(false, Ordering::Release);
            let err = capture_display_frame(
                &desktop,
                layered,
                || Ok(display.clone()),
                |_| {
                    switched.store(true, Ordering::Release);
                    Err(PlatformError::Capture("BitBlt failed".into()))
                },
                |_| {
                    switched.store(true, Ordering::Release);
                    Some(Err(PlatformError::Capture("Windows refused a copy while capturing layered windows".into())))
                },
            )
            .unwrap_err();
            assert!(matches!(err, PlatformError::DesktopPaused), "layered={layered}: {err}");
        }

        // 3. Mid-capture switch with Ok pixels discards pixels and returns DesktopPaused (normal + layered).
        for layered in [false, true] {
            switched.store(false, Ordering::Release);
            let err = capture_display_frame(
                &desktop,
                layered,
                || Ok(display.clone()),
                |_| {
                    switched.store(true, Ordering::Release);
                    Ok((32, 32, rgba.clone()))
                },
                |_| {
                    switched.store(true, Ordering::Release);
                    Some(Ok(rgba.clone()))
                },
            )
            .unwrap_err();
            assert!(matches!(err, PlatformError::DesktopPaused), "layered={layered}: {err}");
        }

        // 4. Mid-capture switch-and-return bumps generation and discards uncertain pixels.
        switched.store(false, Ordering::Release);
        let err = capture_display_frame(
            &desktop,
            true,
            || Ok(display.clone()),
            |_| unreachable!(),
            |_| {
                switched.store(true, Ordering::Release);
                let _ = desktop.poll();
                switched.store(false, Ordering::Release);
                let _ = desktop.poll();
                Some(Ok(rgba.clone()))
            },
        )
        .unwrap_err();
        assert!(matches!(err, PlatformError::DesktopPaused), "{err}");

        // 5. Unrelated capture and display-change errors while active still surface unchanged.
        switched.store(false, Ordering::Release);
        for layered in [false, true] {
            let err = capture_display_frame(
                &desktop,
                layered,
                || Ok(display.clone()),
                |_| Err(PlatformError::Capture("monitor handle invalid".into())),
                |_| Some(Err(PlatformError::Capture("layered bitmap refused".into()))),
            )
            .unwrap_err();
            assert!(matches!(err, PlatformError::Capture(_)), "layered={layered}: {err}");
        }
        let mut query_count = 0usize;
        let geo_err = capture_display_frame(
            &desktop,
            false,
            || {
                query_count += 1;
                Ok(DisplayInfo { width: if query_count == 1 { 32 } else { 64 }, ..display.clone() })
            },
            |_| Ok((32, 32, rgba.clone())),
            |_| None,
        )
        .unwrap_err();
        assert!(matches!(geo_err, PlatformError::Capture(ref msg) if msg.contains("geometry changed")), "{geo_err}");

        // 6. Resuming back to Active captures fresh normal and layered frames cleanly.
        for layered in [false, true] {
            let frame = capture_display_frame(
                &desktop,
                layered,
                || Ok(display.clone()),
                |_| Ok((32, 32, vec![10u8; 32 * 32 * 4])),
                |_| Some(Ok(vec![20u8; 32 * 32 * 4])),
            )
            .unwrap();
            assert_eq!((frame.width, frame.height), (32, 32));
            assert_eq!(frame.rgba[0], if layered { 20 } else { 10 });
        }
    }

    #[test]
    fn h264_capturer_pauses_discards_mid_switch_frames_forces_idr_on_resume_and_preserves_privacy() {
        use std::sync::atomic::AtomicUsize;

        use crate::privacy::{
            NormalizedRect, PolicyEdit, PolicyOrigin, PrivacyPolicyHandle, RegionKind, RegionMask, RuleScope,
        };

        let display = DisplayInfo {
            id: 1,
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width: 160,
            height: 96,
            scale_factor: 1.0,
            is_primary: true,
        };
        let switched = Arc::new(AtomicBool::new(false));
        let desktop = {
            let flag = Arc::clone(&switched);
            SessionDesktop::with_probe(move || {
                if flag.load(Ordering::Acquire) { DesktopAccess::SwitchedAway } else { DesktopAccess::Active }
            })
        };
        let policy = PrivacyPolicyHandle::default();
        policy
            .update(
                PolicyEdit::AddRegion(RegionMask {
                    id: "zone".into(),
                    label: "Secret".into(),
                    kind: RegionKind::Exclude,
                    display: None,
                    rect: NormalizedRect::new(0.0, 0.0, 0.5, 1.0).unwrap(),
                    enabled: true,
                    scope: RuleScope::Session,
                }),
                PolicyOrigin::Session,
            )
            .unwrap();
        let provider = Arc::new(PrivacyMaskProvider::new(policy.clone()).with_desktop(desktop.clone()));
        let pixels = (display.width * display.height * 4) as usize;

        let calls = Arc::new(AtomicUsize::new(0));
        let fail_next = Arc::new(AtomicBool::new(false));
        let flip_during_next = Arc::new(AtomicBool::new(false));
        let calls_src = Arc::clone(&calls);
        let fail_src = Arc::clone(&fail_next);
        let flip_src = Arc::clone(&flip_during_next);
        let switched_src = Arc::clone(&switched);
        let mut capturer = H264ScreenCapturer::from_rgba_source(display.clone(), 160, 4, move || {
            let n = calls_src.fetch_add(1, Ordering::AcqRel);
            if flip_src.swap(false, Ordering::AcqRel) {
                switched_src.store(true, Ordering::Release);
            }
            if fail_src.swap(false, Ordering::AcqRel) {
                return Err(PlatformError::Capture("synthetic capture failure".into()));
            }
            let shade = if n < 2 { 40 } else { 200 };
            Ok(vec![shade; pixels])
        })
        .unwrap();
        capturer.set_privacy(Arc::clone(&provider));
        let preview = GhostPreview::default();
        capturer.set_preview(preview.clone());

        // Frame 0 (IDR) and Frame 1 (P-frame) encode cleanly while active.
        let f0 = capturer.capture_and_encode().unwrap();
        assert!(f0.is_keyframe && inspect_annex_b_frame(&f0.annex_b).has_idr);
        provider.health().record_keyframe_written(f0.protect_epoch);
        let f1 = capturer.capture_and_encode().unwrap();
        assert!(!f1.is_keyframe, "frame 1 is normally a P-frame");
        let preview_before_pause = preview.latest().expect("preview updated before pause");
        let calls_before_pause = calls.load(Ordering::Acquire);

        // Mid-capture switch with Ok pixels discards pixels, skips preview publish, and emits DesktopPaused.
        flip_during_next.store(true, Ordering::Release);
        assert!(matches!(capturer.capture_and_encode(), Err(PlatformError::DesktopPaused)));
        assert!(Arc::ptr_eq(&preview.latest().unwrap(), &preview_before_pause));
        assert_eq!(provider.check_screen(&display, 4), Err(crate::BlockReason::CurtainActive));

        // Subsequent capture calls while paused never invoke backend and leave manual curtain untouched.
        let calls_after_switch = calls.load(Ordering::Acquire);
        assert_eq!(calls_after_switch, calls_before_pause + 1);
        assert!(matches!(capturer.capture_and_encode(), Err(PlatformError::DesktopPaused)));
        assert_eq!(calls.load(Ordering::Acquire), calls_after_switch);
        assert!(!policy.load().curtain_active(), "desktop pause must not toggle manual /curtain");

        // Resume back to Active -> first resumed frame MUST be an IDR keyframe with raised protect_epoch.
        switched.store(false, Ordering::Release);
        let resumed = capturer.capture_and_encode().unwrap();
        assert!(resumed.is_keyframe && inspect_annex_b_frame(&resumed.annex_b).has_idr);
        assert!(resumed.protect_epoch > f1.protect_epoch);
        assert!(!policy.load().curtain_active());
        assert_eq!(provider.check_screen(&display, 4), Ok(()));
        assert!(
            provider.health().frame_mask().is_some_and(|m| !m.mask.is_empty()),
            "region mask remains active after desktop resume"
        );

        // Manual /curtain active before pause stays active after pause/resume.
        policy.update(PolicyEdit::SetCurtain(true), PolicyOrigin::Session).unwrap();
        switched.store(true, Ordering::Release);
        assert!(matches!(capturer.capture_and_encode(), Err(PlatformError::DesktopPaused)));
        switched.store(false, Ordering::Release);
        let curtained = capturer.capture_and_encode().unwrap();
        assert!(curtained.is_keyframe);
        assert!(policy.load().curtain_active(), "manual /curtain must survive UAC pause/resume");

        // Unrelated capture error while active still surfaces as PlatformError::Capture.
        fail_next.store(true, Ordering::Release);
        let err = capturer.capture_and_encode().unwrap_err();
        assert!(matches!(err, PlatformError::Capture(ref msg) if msg.contains("synthetic capture failure")), "{err}");
    }

    #[test]
    fn h264_capturer_rejects_retained_frame_captured_before_desktop_resume() {
        let display = DisplayInfo {
            id: 1,
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width: 160,
            height: 96,
            scale_factor: 1.0,
            is_primary: true,
        };
        let switched = Arc::new(AtomicBool::new(false));
        let desktop = {
            let flag = Arc::clone(&switched);
            SessionDesktop::with_probe(move || {
                if flag.load(Ordering::Acquire) { DesktopAccess::SwitchedAway } else { DesktopAccess::Active }
            })
        };
        let pre_pause_time = Instant::now();
        let received = ReceivedAt::default();
        *received.lock().unwrap() = Some(pre_pause_time);
        let newest = Arc::new(AtomicBool::new(true));
        let frame = || {
            Ok(CapturedFrame {
                width: 160,
                height: 96,
                rgba: vec![128u8; 160 * 96 * 4],
                updated_display: None,
                generation: 0,
            })
        };
        let backend = MockBackend::new(vec![frame(), frame()], Arc::default()).receiving(&received, &newest);
        let opened = OpenedBackend {
            backend: Box::new(backend),
            display,
            coordinate_space: DisplayCoordinateSpace::Physical,
            initial_source_size: (160, 96),
        };
        let mut capturer = H264ScreenCapturer::from_opened(opened, 160, 4).unwrap();
        capturer.set_desktop(desktop.clone());

        switched.store(true, Ordering::Release);
        let _ = desktop.poll();
        std::thread::sleep(Duration::from_millis(5));
        switched.store(false, Ordering::Release);
        let _ = desktop.poll();

        assert!(
            matches!(capturer.capture_and_encode(), Err(PlatformError::DesktopPaused)),
            "retained frame from before desktop resume must be discarded"
        );
        *received.lock().unwrap() = Some(Instant::now());
        let fresh = capturer.capture_and_encode().unwrap();
        assert!(fresh.is_keyframe, "fresh post-resume frame must encode as IDR");
    }
}
