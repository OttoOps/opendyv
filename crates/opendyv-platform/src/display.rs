use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
#[cfg(not(target_os = "linux"))]
use xcap::Monitor;

use crate::{DisplayServer, PlatformError};

/// Coordinate space represented by `DisplayInfo::{x, y, width, height}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayCoordinateSpace {
    /// `width`/`height` are logical desktop coordinates; physical pixels are `logical * scale_factor`.
    /// Used on Linux Wayland (`xdg-output`) and macOS (`CGDisplayBounds`).
    Logical,
    /// `width`/`height` are physical root-window pixels; logical coordinates are `physical / scale_factor`.
    /// Used on Linux X11 (XRandR / XTest / XShm) and Windows (`EnumDisplaySettingsW`).
    Physical,
}

impl DisplayCoordinateSpace {
    /// Returns the coordinate space populated by `list_displays()` for a given display server.
    pub const fn for_display_server(server: DisplayServer) -> Self {
        match server {
            DisplayServer::X11 | DisplayServer::Windows => Self::Physical,
            DisplayServer::Wayland | DisplayServer::MacOS | DisplayServer::Headless => Self::Logical,
        }
    }

    /// Returns the coordinate space expected for the active OS/session environment.
    ///
    /// Prefer `DisplayDiscovery::coordinate_space` when available, since a Wayland session that
    /// falls back to X11 produces `DisplayCoordinateSpace::Physical` dimensions even while the
    /// environment reports `DisplayServer::Wayland`.
    pub fn current_platform() -> Self {
        Self::for_display_server(crate::detect_display_server())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DisplayInfo {
    pub id: u32,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub scale_factor: f32,
    pub is_primary: bool,
}

/// Pixel size of the encoded picture of a display that Skydive sees and addresses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PictureSize {
    pub width: u32,
    pub height: u32,
}

/// Where an output lies in one coordinate space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputRect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl OutputRect {
    /// Maps pixel `(x, y)` of `picture` onto the pixel under it in this rectangle, clamped inside it.
    pub fn picture_pixel(&self, x: f64, y: f64, picture: PictureSize) -> (i32, i32) {
        let dx = resolve_frame_axis_offset(x, picture.width, self.width);
        let dy = resolve_frame_axis_offset(y, picture.height, self.height);
        (add_origin_clamped(self.x, dx), add_origin_clamped(self.y, dy))
    }
}

/// A Wayland output matched to the XWayland RandR output that shows the same monitor, with where
/// it lies in each coordinate space. A fractional scale makes XWayland pixels neither logical nor
/// screen pixels, so each space maps the picture by its own extent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct XwaylandOutput {
    /// The connector name the compositor and XWayland both give the output.
    pub name: String,
    /// The RandR output XWayland made for it.
    pub randr_output: u32,
    /// The output in the compositor's logical layout, where portal input lands.
    pub logical: OutputRect,
    /// The output's own pixels in its current mode, from its top-left corner.
    pub screen: OutputRect,
    /// The output on XWayland's root window, in X pixels.
    pub xwayland: OutputRect,
}

/// Why a Wayland output has no XWayland output to draw on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NoXwaylandOutput {
    NotXwayland,
    Unrelated,
    InheritedConnection,
    IncompleteLayout,
    Unnamed,
    Changed,
    Missing,
    Ambiguous,
    Mismatch,
    Query(String),
}

impl NoXwaylandOutput {
    /// The reason as a fixed string, which never quotes the environment or a server's error text.
    pub(crate) fn fixed(&self) -> &'static str {
        match self {
            Self::NotXwayland => "the X server on $DISPLAY is not XWayland",
            Self::Unrelated => "the XWayland on $DISPLAY does not belong to this Wayland compositor",
            Self::InheritedConnection => "the inherited Wayland connection cannot be tied to the XWayland on $DISPLAY",
            Self::IncompleteLayout => "the compositor reported an incomplete output layout",
            Self::Unnamed => "the compositor gives its outputs no connector names to match",
            Self::Changed => "the shared output or XWayland's outputs changed",
            Self::Missing => "XWayland has no output named like the shared output",
            Self::Ambiguous => "XWayland or the compositor names its outputs ambiguously",
            Self::Mismatch => "XWayland's outputs do not line up with the compositor's",
            Self::Query(_) => "cannot read XWayland's outputs",
        }
    }
}

impl std::fmt::Display for NoXwaylandOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Query(reason) => reason,
            reason => reason.fixed(),
        })
    }
}

/// A session stays bound to the same output and coordinate mapping, regardless of enumeration order.
pub fn same_session_display(bound: &DisplayInfo, live: &DisplayInfo) -> bool {
    bound.id == live.id
        && bound.name == live.name
        && bound.x == live.x
        && bound.y == live.y
        && bound.width == live.width
        && bound.height == live.height
        && bound.scale_factor == live.scale_factor
}

/// Result of display discovery, including coordinate space, exact physical pixel modes when
/// reported by the compositor, and whether layout geometry is authoritative for live input.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayDiscovery {
    pub displays: Vec<DisplayInfo>,
    /// Coordinate unit populated in `displays[*].{x, y, width, height}` by the backend that
    /// actually supplied the geometry.
    pub coordinate_space: DisplayCoordinateSpace,
    /// Exact transformed physical `(width, height)` reported by the compositor per `display.id`
    /// when known (e.g. Wayland `wl_output.mode`), avoiding rounding drift on fractional scales.
    pub physical_sizes: BTreeMap<u32, (u32, u32)>,
    /// `true` when the discovered layout is complete, verified against the active capture
    /// coordinate space, and authoritative for absolute input targeting.
    pub geometry_authoritative: bool,
    /// Native Wayland geometry verified despite a scaled XWayland primary.
    pub(crate) wayland_hidpi_geometry_authoritative: bool,
}

impl DisplayDiscovery {
    /// Creates an empty, non-authoritative discovery snapshot for the given coordinate space.
    pub fn empty(coordinate_space: DisplayCoordinateSpace) -> Self {
        Self {
            displays: Vec::new(),
            coordinate_space,
            physical_sizes: BTreeMap::new(),
            geometry_authoritative: false,
            wayland_hidpi_geometry_authoritative: false,
        }
    }

    /// Creates a discovery snapshot with explicit display geometry authority (useful for tests
    /// and readiness evaluation).
    pub fn with_authority(
        displays: Vec<DisplayInfo>,
        coordinate_space: DisplayCoordinateSpace,
        geometry_authoritative: bool,
    ) -> Self {
        Self {
            displays,
            coordinate_space,
            physical_sizes: BTreeMap::new(),
            geometry_authoritative,
            wayland_hidpi_geometry_authoritative: false,
        }
    }

    /// Returns `true` when the discovered layout is safe for absolute input targeting.
    pub fn has_authoritative_layout(&self) -> bool {
        self.geometry_authoritative
    }

    /// Returns the primary display only when the discovered layout is complete and authoritative
    /// for the given `backend`.
    ///
    /// Portal/EIS uses native logical coordinates. Only integer HiDPI layouts can
    /// also use the physical-coordinate fallback when XWayland disagrees.
    pub fn primary_for_input_backend(&self, backend: crate::InputBackendKind) -> Result<DisplayInfo, PlatformError> {
        let primary = self.primary_display()?;
        self.check_input_authority(&primary, backend)?;
        Ok(primary)
    }

    fn check_input_authority(
        &self,
        display: &DisplayInfo,
        backend: crate::InputBackendKind,
    ) -> Result<(), PlatformError> {
        if backend == crate::InputBackendKind::LinuxWaylandPortal {
            if !self.has_portal_layout() {
                return Err(PlatformError::Capture(
                    "Wayland display layout is not authoritative for portal input".into(),
                ));
            }
            return Ok(());
        }
        if backend == crate::InputBackendKind::LinuxYdotool
            && self.wayland_hidpi_geometry_authoritative
            && self.has_portal_layout()
            && display.scale_factor.fract() == 0.0
        {
            return Ok(());
        }
        self.require_authoritative_layout()
    }

    pub(crate) fn bound_output(&self, bound: &DisplayInfo) -> Option<&DisplayInfo> {
        if bound.name.trim().is_empty() {
            return None;
        }
        let index = unique_match(&self.displays, |d| d.id == bound.id && d.name == bound.name)?;
        Some(&self.displays[index])
    }

    pub(crate) fn check_input_display(
        &self,
        bound: &DisplayInfo,
        backend: crate::InputBackendKind,
        space: DisplayCoordinateSpace,
    ) -> Result<(), PlatformError> {
        self.check_input_authority(bound, backend)?;
        if self.coordinate_space != space
            || !self.bound_output(bound).is_some_and(|live| same_session_display(bound, live))
        {
            return Err(PlatformError::Input("display layout changed, restart the session".into()));
        }
        Ok(())
    }

    pub(crate) fn has_portal_layout(&self) -> bool {
        self.coordinate_space == DisplayCoordinateSpace::Logical
            && (self.geometry_authoritative || self.wayland_hidpi_geometry_authoritative)
            && self.displays.iter().filter(|d| d.is_primary).count() == 1
    }

    /// Returns logical `(width, height)` for a display discovered in this snapshot.
    pub fn logical_size(&self, display: &DisplayInfo) -> (u32, u32) {
        display.logical_size_in(self.coordinate_space)
    }

    /// Returns exact physical `(width, height)` in pixels when reported by the backend, falling
    /// back to `display.physical_size_in(self.coordinate_space)`.
    pub fn physical_size(&self, display: &DisplayInfo) -> (u32, u32) {
        self.physical_sizes.get(&display.id).copied().unwrap_or_else(|| display.physical_size_in(self.coordinate_space))
    }

    /// Maps display-local logical pixel coordinates `(logical_x, logical_y)` into absolute desktop
    /// coordinates in this discovery's native coordinate space.
    pub fn resolve_logical_point(&self, display: &DisplayInfo, logical_x: f64, logical_y: f64) -> (i32, i32) {
        display.resolve_logical_point_in(logical_x, logical_y, self.coordinate_space)
    }

    /// Returns the selected primary display (or first display) for inventory/diagnostic purposes.
    pub fn primary_display(&self) -> Result<DisplayInfo, PlatformError> {
        self.displays
            .iter()
            .find(|d| d.is_primary)
            .cloned()
            .or_else(|| self.displays.first().cloned())
            .ok_or(PlatformError::NoDisplay)
    }

    /// Returns the primary display only when the discovered layout is complete and authoritative
    /// for absolute input targeting.
    pub fn primary_for_input(&self) -> Result<DisplayInfo, PlatformError> {
        self.require_authoritative_layout()?;
        self.primary_display()
    }

    fn require_authoritative_layout(&self) -> Result<(), PlatformError> {
        if !self.has_authoritative_layout() {
            return Err(PlatformError::Capture(
                "display layout geometry is not authoritative for absolute input (missing xdg-output-unstable-v1 \
                 or current mode, incomplete hotplug snapshot, Wayland-to-X11 fallback, unverified XWayland \
                 alignment/scaling, missing or output-less X11 RandR geometry, or nonzero X11 screen)"
                    .into(),
            ));
        }
        Ok(())
    }
}

impl DisplayInfo {
    /// Returns a validated positive, finite HiDPI scale factor, falling back to `1.0`.
    pub fn effective_scale_factor(&self) -> f64 {
        f64::from(sanitize_scale_factor(self.scale_factor))
    }

    /// Returns the display's logical `(width, height)` interpreting `self.width`/`self.height`
    /// in the given coordinate space.
    pub fn logical_size_in(&self, space: DisplayCoordinateSpace) -> (u32, u32) {
        match space {
            DisplayCoordinateSpace::Logical => (self.width, self.height),
            DisplayCoordinateSpace::Physical => {
                let scale = self.effective_scale_factor();
                (unscale_dimension(self.width, scale), unscale_dimension(self.height, scale))
            }
        }
    }

    /// Returns the display's physical `(width, height)` in pixels interpreting
    /// `self.width`/`self.height` in the given coordinate space.
    pub fn physical_size_in(&self, space: DisplayCoordinateSpace) -> (u32, u32) {
        match space {
            DisplayCoordinateSpace::Logical => {
                let scale = self.effective_scale_factor();
                (scale_dimension(self.width, scale), scale_dimension(self.height, scale))
            }
            DisplayCoordinateSpace::Physical => (self.width, self.height),
        }
    }

    /// Returns the display's logical `(width, height)` for the active platform environment.
    /// Prefer `DisplayDiscovery::logical_size` when fallback backends may apply.
    pub fn logical_size(&self) -> (u32, u32) {
        self.logical_size_in(DisplayCoordinateSpace::current_platform())
    }

    /// Returns the display's estimated physical `(width, height)` in pixels for the active
    /// platform environment. Prefer `DisplayDiscovery::physical_size` when exact compositor modes
    /// or fallback backends may apply.
    pub fn physical_size(&self) -> (u32, u32) {
        self.physical_size_in(DisplayCoordinateSpace::current_platform())
    }

    /// Returns the `(scale_x, scale_y)` ratio of a captured or encoded frame relative
    /// to this display's `(width, height)` coordinate space, falling back to `(1.0, 1.0)`
    /// if any dimension is zero.
    pub fn scale_for_frame(&self, frame_width: u32, frame_height: u32) -> (f64, f64) {
        if self.width == 0 || self.height == 0 || frame_width == 0 || frame_height == 0 {
            return (1.0, 1.0);
        }
        (f64::from(frame_width) / f64::from(self.width), f64::from(frame_height) / f64::from(self.height))
    }

    /// Maps a Skydive coordinate into absolute desktop coordinates matching this display's
    /// native `(x, y, width, height)` space.
    ///
    /// Supports both normalized `[0.0, 1.0]` coordinates and display-local coordinates in the
    /// display's native unit (`DisplayCoordinateSpace`). Local offsets are clamped within
    /// `[0, extent.saturating_sub(1)]`, added to `(self.x, self.y)` in `i64`, and clamped to
    /// `[i32::MIN, i32::MAX]`.
    pub fn resolve_point(&self, raw_x: f64, raw_y: f64, normalized_hint: Option<bool>) -> (i32, i32) {
        let is_norm = normalized_hint.unwrap_or_else(|| is_normalized(raw_x, raw_y));
        let dx = resolve_axis_offset(raw_x, self.width, is_norm);
        let dy = resolve_axis_offset(raw_y, self.height, is_norm);
        (add_origin_clamped(self.x, dx), add_origin_clamped(self.y, dy))
    }

    /// Scales an offset in pixels of `picture` into this display's native `(width, height)` units.
    pub fn picture_offset(&self, dx: f64, dy: f64, picture: PictureSize) -> (f64, f64) {
        let (scale_x, scale_y) = self.scale_for_frame(picture.width, picture.height);
        (dx / scale_x, dy / scale_y)
    }

    /// Maps a pixel of `picture` onto this display for `resolve_point`. A pixel inside the picture
    /// becomes the normalized position under it. A pixel outside it becomes native units beyond
    /// the display's edge, so each input backend applies its own bounds. Normalized, non-finite,
    /// and zero-size input passes through unchanged.
    pub fn picture_point(&self, x: f64, y: f64, picture: PictureSize) -> (f64, f64) {
        let (width, height) = (f64::from(picture.width), f64::from(picture.height));
        if width == 0.0 || height == 0.0 || !x.is_finite() || !y.is_finite() || is_normalized(x, y) {
            return (x, y);
        }
        if (0.0..=width).contains(&x) && (0.0..=height).contains(&y) {
            return (x / width, y / height);
        }
        self.picture_offset(x, y, picture)
    }

    /// Maps display-local logical coordinates `(logical_x, logical_y)` into absolute desktop
    /// coordinates in this display's native space (scaling by `scale_factor` when `space` is
    /// `DisplayCoordinateSpace::Physical`, e.g. X11/XTest or Windows HiDPI).
    pub fn resolve_logical_point_in(
        &self,
        logical_x: f64,
        logical_y: f64,
        space: DisplayCoordinateSpace,
    ) -> (i32, i32) {
        match space {
            DisplayCoordinateSpace::Logical => self.resolve_point(logical_x, logical_y, Some(false)),
            DisplayCoordinateSpace::Physical => {
                let scale = self.effective_scale_factor();
                self.resolve_point(logical_x * scale, logical_y * scale, Some(false))
            }
        }
    }

    /// Maps a pixel coordinate from a captured or encoded frame of `(frame_width, frame_height)`
    /// into absolute desktop coordinates on this display, reconciling HiDPI scaling and
    /// frame downscaling.
    pub fn resolve_frame_point(&self, frame_x: f64, frame_y: f64, frame_width: u32, frame_height: u32) -> (i32, i32) {
        let dx = resolve_frame_axis_offset(frame_x, frame_width, self.width);
        let dy = resolve_frame_axis_offset(frame_y, frame_height, self.height);
        (add_origin_clamped(self.x, dx), add_origin_clamped(self.y, dy))
    }
}

fn is_normalized(x: f64, y: f64) -> bool {
    (0.0..=1.0).contains(&x) && (0.0..=1.0).contains(&y)
}

fn sanitize_scale_factor(raw: f32) -> f32 {
    if raw.is_finite() && raw > 0.0 { raw } else { 1.0 }
}

fn scale_dimension(dim: u32, scale: f64) -> u32 {
    if dim == 0 {
        return 0;
    }
    let scaled = (f64::from(dim) * scale).round();
    if !scaled.is_finite() {
        return dim;
    }
    scaled.clamp(1.0, f64::from(u32::MAX)) as u32
}

fn unscale_dimension(dim: u32, scale: f64) -> u32 {
    if dim == 0 {
        return 0;
    }
    let unscaled = (f64::from(dim) / scale).round();
    if !unscaled.is_finite() {
        return dim;
    }
    unscaled.clamp(1.0, f64::from(u32::MAX)) as u32
}

fn resolve_axis_offset(raw: f64, extent: u32, normalized: bool) -> i64 {
    if extent == 0 || raw.is_nan() {
        return 0;
    }
    let max_offset = f64::from(extent.saturating_sub(1));
    let scaled = if normalized { raw.clamp(0.0, 1.0) * f64::from(extent) } else { raw };
    scaled.round().clamp(0.0, max_offset) as i64
}

fn resolve_frame_axis_offset(frame_coord: f64, frame_extent: u32, display_extent: u32) -> i64 {
    if display_extent == 0 || frame_extent == 0 || frame_coord.is_nan() {
        return 0;
    }
    let max_offset = f64::from(display_extent.saturating_sub(1));
    let local = if frame_coord.is_infinite() {
        frame_coord
    } else {
        (frame_coord / f64::from(frame_extent)) * f64::from(display_extent)
    };
    local.round().clamp(0.0, max_offset) as i64
}

fn add_origin_clamped(origin: i32, offset: i64) -> i32 {
    (i64::from(origin) + offset).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq, Eq)]
struct PrimaryHint {
    name: String,
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[cfg(any(target_os = "linux", test))]
impl From<&DisplayInfo> for PrimaryHint {
    fn from(display: &DisplayInfo) -> Self {
        Self { name: display.name.clone(), x: display.x, y: display.y, width: display.width, height: display.height }
    }
}

fn unique_match(displays: &[DisplayInfo], predicate: impl Fn(&DisplayInfo) -> bool) -> Option<usize> {
    let mut matches = displays.iter().enumerate().filter(|(_, d)| predicate(d));
    let first = matches.next().map(|(idx, _)| idx);
    if matches.next().is_none() { first } else { None }
}

#[cfg(any(target_os = "linux", test))]
fn apply_primary_hint(
    displays: &mut [DisplayInfo],
    physical_sizes: &BTreeMap<u32, (u32, u32)>,
    hint: &PrimaryHint,
) -> Option<usize> {
    let matched_idx = if displays.iter().any(|d| d.name == hint.name) {
        unique_match(displays, |d| d.name == hint.name)
    } else if hint.name.starts_with("XWAYLAND") || hint.name.is_empty() {
        unique_match(displays, |d| (d.x, d.y, d.width, d.height) == (hint.x, hint.y, hint.width, hint.height)).or_else(
            || {
                // XWayland may expose physical pixel rectangles while Wayland reports logical dimensions.
                unique_match(displays, |d| {
                    let (pw, ph) = physical_sizes
                        .get(&d.id)
                        .copied()
                        .unwrap_or_else(|| d.physical_size_in(DisplayCoordinateSpace::Logical));
                    if (pw, ph) != (hint.width, hint.height) {
                        return false;
                    }
                    let scale = d.effective_scale_factor();
                    let sx = (f64::from(d.x) * scale).round() as i32;
                    let sy = (f64::from(d.y) * scale).round() as i32;
                    (d.x, d.y) == (hint.x, hint.y) || (sx, sy) == (hint.x, hint.y)
                })
            },
        )
    } else {
        None
    }?;

    for (idx, display) in displays.iter_mut().enumerate() {
        display.is_primary = idx == matched_idx;
    }
    Some(matched_idx)
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, PartialEq)]
enum AlignmentWarning {
    InvalidLayout(DisplayDiscovery),
    QueryFailed(String),
    NoUniquePrimary(DisplayDiscovery),
    Unmatched(PrimaryHint),
    Mismatch { index: usize, hint: PrimaryHint },
}

#[cfg(target_os = "linux")]
#[derive(PartialEq)]
enum LayoutWarning {
    WaylandFallback { error: String, x11: Result<DisplayDiscovery, String> },
    InheritedSocket { wayland: DisplayDiscovery, single_output_scale: Option<u32> },
    Alignment { reason: AlignmentWarning, wayland: DisplayDiscovery, complete: bool, single_output_scale: Option<u32> },
}

#[cfg(target_os = "linux")]
impl LayoutWarning {
    fn warn(&self) {
        match self {
            Self::WaylandFallback { error, .. } => {
                tracing::warn!("Wayland display enumeration failed ({error}); falling back to X11 via $DISPLAY");
            }
            Self::InheritedSocket { .. } => {
                tracing::warn!("Inherited WAYLAND_SOCKET active alongside $DISPLAY; marking layout non-authoritative");
            }
            Self::Alignment { reason, wayland, complete, single_output_scale } => match reason {
                AlignmentWarning::InvalidLayout(_) => {
                    tracing::warn!("XWayland RandR layout is non-authoritative or empty")
                }
                AlignmentWarning::QueryFailed(err) => tracing::warn!("Could not verify XWayland RandR primary ({err})"),
                AlignmentWarning::NoUniquePrimary(_) => tracing::warn!("XWayland RandR has no unique primary"),
                AlignmentWarning::Unmatched(hint) => {
                    tracing::warn!("Could not match XWayland RandR primary {hint:?} to a unique Wayland output")
                }
                AlignmentWarning::Mismatch { index, hint } => {
                    let matched = &wayland.displays[*index];
                    tracing::warn!(
                        output_id = matched.id,
                        scale = matched.scale_factor,
                        ?single_output_scale,
                        complete,
                        "Wayland output {:?} logical rect ({},{} {}x{}), mode {:?} differs from XWayland {hint:?}; XWayland input disabled (native HiDPI match={})",
                        matched.name,
                        matched.x,
                        matched.y,
                        matched.width,
                        matched.height,
                        wayland.physical_size(matched),
                        wayland.wayland_hidpi_geometry_authoritative,
                    );
                }
            },
        }
    }
}

#[cfg(target_os = "linux")]
#[derive(Default)]
pub(crate) struct DisplayWarnings {
    layout: Option<LayoutWarning>,
    randr: Option<x11::RandrFallback>,
}

#[cfg(target_os = "linux")]
impl DisplayWarnings {
    pub(crate) fn discover(&mut self) -> Result<DisplayDiscovery, PlatformError> {
        self.observe(list_linux_displays)
    }

    fn observe(
        &mut self,
        query: impl FnOnce(&mut Self) -> Result<DisplayDiscovery, PlatformError>,
    ) -> Result<DisplayDiscovery, PlatformError> {
        let mut current = Self::default();
        let result = query(&mut current);
        if let Some(fallback) = &current.randr
            && current.randr != self.randr
        {
            fallback.warn();
        }
        if let Some(warning) = &current.layout
            && current.layout != self.layout
        {
            warning.warn();
        }
        *self = current;
        result
    }
}

#[cfg(any(target_os = "linux", test))]
fn reconcile_xwayland_alignment(
    discovery: &mut DisplayDiscovery,
    x11_result: Result<DisplayDiscovery, PlatformError>,
    single_output_scale: Option<u32>,
) -> Option<AlignmentWarning> {
    let complete = std::mem::take(&mut discovery.geometry_authoritative);
    discovery.wayland_hidpi_geometry_authoritative = false;
    let x11 = match x11_result {
        Ok(x11) if x11.geometry_authoritative && !x11.displays.is_empty() => x11,
        Ok(x11) => return Some(AlignmentWarning::InvalidLayout(x11)),
        Err(err) => return Some(AlignmentWarning::QueryFailed(err.to_string())),
    };
    let Some(primary) = unique_match(&x11.displays, |d| d.is_primary) else {
        return Some(AlignmentWarning::NoUniquePrimary(x11));
    };
    let hint = PrimaryHint::from(&x11.displays[primary]);
    let Some(idx) = apply_primary_hint(&mut discovery.displays, &discovery.physical_sizes, &hint) else {
        return Some(AlignmentWarning::Unmatched(hint));
    };
    let matched = &discovery.displays[idx];
    let same_origin = (matched.x, matched.y) == (hint.x, hint.y);
    let size = (hint.width, hint.height);
    if same_origin && (matched.width, matched.height) == size {
        discovery.geometry_authoritative = complete;
        return None;
    }

    let scale = matched.effective_scale_factor();
    let scaled_origin = ((f64::from(matched.x) * scale).round() as i32, (f64::from(matched.y) * scale).round() as i32);
    let physical = discovery.physical_size(matched);
    let physical_match = physical == size && (same_origin || scaled_origin == (hint.x, hint.y));
    let fractional_match = discovery.displays.len() == 1
        && x11.displays.len() == 1
        && matched.name == hint.name
        && same_origin
        && scale.fract() != 0.0
        && single_output_scale.is_some_and(|integer| {
            f64::from(integer) == scale.ceil()
                && matched.width.checked_mul(integer) == Some(hint.width)
                && matched.height.checked_mul(integer) == Some(hint.height)
        });
    discovery.wayland_hidpi_geometry_authoritative = complete && (physical_match || fractional_match);
    Some(AlignmentWarning::Mismatch { index: idx, hint })
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone)]
struct XwaylandCrtc {
    outputs: Vec<(u32, String)>,
    rect: OutputRect,
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone)]
struct XwaylandLayout {
    xwayland: bool,
    crtcs: Vec<XwaylandCrtc>,
}

impl From<&DisplayInfo> for OutputRect {
    fn from(display: &DisplayInfo) -> Self {
        Self { x: display.x, y: display.y, width: display.width, height: display.height }
    }
}

/// Matches `bound` to its XWayland output by connector name, once the X server is XWayland, `bound`
/// is still the live output it was, every compositor output has a connector name and exactly one
/// XWayland output of that name and the reverse, and one scale takes every logical rectangle onto
/// its XWayland rectangle.
#[cfg(any(target_os = "linux", test))]
fn match_xwayland_output(
    bound: &DisplayInfo,
    outputs: WaylandOutputs,
    x11: &XwaylandLayout,
) -> Result<XwaylandOutput, NoXwaylandOutput> {
    if !x11.xwayland {
        return Err(NoXwaylandOutput::NotXwayland);
    }
    let named: std::collections::BTreeSet<u32> =
        outputs.raw.iter().filter(|raw| raw.protocol_name().is_some()).map(|raw| raw.id).collect();
    let (wayland, _) = outputs.assemble();
    if !wayland.geometry_authoritative {
        return Err(NoXwaylandOutput::IncompleteLayout);
    }
    let live = wayland
        .bound_output(bound)
        .filter(|live| same_session_display(bound, live))
        .ok_or(NoXwaylandOutput::Changed)?;
    if wayland.displays.iter().any(|display| !named.contains(&display.id)) {
        return Err(NoXwaylandOutput::Unnamed);
    }
    let mut outputs = BTreeMap::new();
    for display in &wayland.displays {
        if outputs.insert(display.name.as_str(), OutputRect::from(display)).is_some() {
            return Err(NoXwaylandOutput::Ambiguous);
        }
    }
    let mut monitors = BTreeMap::new();
    for crtc in &x11.crtcs {
        let [(id, name)] = crtc.outputs.as_slice() else { return Err(NoXwaylandOutput::Ambiguous) };
        if monitors.insert(name.as_str(), (*id, crtc.rect)).is_some() {
            return Err(NoXwaylandOutput::Ambiguous);
        }
    }
    let &(randr_output, xwayland) = monitors.get(live.name.as_str()).ok_or(NoXwaylandOutput::Missing)?;
    let logical = OutputRect::from(live);
    let lined_up = monitors.keys().eq(outputs.keys())
        && outputs.iter().all(|(name, &output)| same_scale((logical, xwayland), (output, monitors[name].1)));
    if !lined_up {
        return Err(NoXwaylandOutput::Mismatch);
    }
    let (width, height) = wayland.physical_sizes.get(&live.id).copied().ok_or(NoXwaylandOutput::IncompleteLayout)?;
    Ok(XwaylandOutput {
        name: live.name.clone(),
        randr_output,
        logical,
        screen: OutputRect { x: 0, y: 0, width, height },
        xwayland,
    })
}

#[cfg(any(target_os = "linux", test))]
fn same_scale(reference: (OutputRect, OutputRect), (logical, xwayland): (OutputRect, OutputRect)) -> bool {
    let (from, to) = (i128::from(reference.0.width), i128::from(reference.1.width));
    let scales = |logical: i128, xwayland: i128| xwayland * from == logical * to;
    from > 0
        && to > 0
        && scales(logical.x.into(), xwayland.x.into())
        && scales(logical.y.into(), xwayland.y.into())
        && scales(logical.width.into(), xwayland.width.into())
        && scales(logical.height.into(), xwayland.height.into())
}

fn has_distinct_origins(displays: &[DisplayInfo]) -> bool {
    for (i, left) in displays.iter().enumerate() {
        if displays[i + 1..].iter().any(|right| (left.x, left.y) == (right.x, right.y)) {
            return false;
        }
    }
    true
}

fn ensure_primary_display(displays: &mut [DisplayInfo], trust_origin_hint: bool) {
    if displays.is_empty() {
        return;
    }
    let primary_idx = displays
        .iter()
        .position(|d| d.is_primary)
        .or_else(|| {
            (trust_origin_hint && has_distinct_origins(displays))
                .then(|| displays.iter().position(|d| d.x == 0 && d.y == 0))
                .flatten()
        })
        .unwrap_or(0);
    for (idx, display) in displays.iter_mut().enumerate() {
        display.is_primary = idx == primary_idx;
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn has_inherited_wayland_connection() -> bool {
    wayland::has_inherited_connection()
}

#[cfg(target_os = "linux")]
pub(crate) fn inherited_wayland_connection() -> Option<wayland_client::Connection> {
    wayland::inherited_connection()
}

/// The interfaces the Wayland compositor advertises, read by one registry roundtrip that binds none
/// of them, so nothing on screen changes.
#[cfg(target_os = "linux")]
pub(crate) fn advertised_wayland_interfaces(
    deadline: std::time::Instant,
) -> Result<std::collections::BTreeSet<String>, PlatformError> {
    wayland::advertised_interfaces(deadline)
}

#[cfg(all(target_os = "linux", test))]
pub(crate) fn advertised_wayland_interfaces_on(
    conn: wayland_client::Connection,
    deadline: std::time::Instant,
) -> Result<std::collections::BTreeSet<String>, PlatformError> {
    wayland::advertised_interfaces_on(conn, deadline)
}

/// Discovers active displays along with coordinate space and layout authority metadata.
pub fn list_displays_detailed() -> Result<DisplayDiscovery, PlatformError> {
    #[cfg(target_os = "linux")]
    {
        DisplayWarnings::default().discover()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(DisplayDiscovery {
            displays: list_xcap_displays()?,
            coordinate_space: DisplayCoordinateSpace::current_platform(),
            physical_sizes: BTreeMap::new(),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        })
    }
}

pub fn list_displays() -> Result<Vec<DisplayInfo>, PlatformError> {
    Ok(list_displays_detailed()?.displays)
}

pub fn primary_display() -> Result<DisplayInfo, PlatformError> {
    list_displays_detailed()?.primary_display()
}

/// Matches `bound`, a Wayland output from display discovery, to the XWayland output that shows the
/// same monitor, for drawing only. Input and capture stay on Wayland.
#[cfg(target_os = "linux")]
pub fn xwayland_output(bound: &DisplayInfo) -> Result<XwaylandOutput, NoXwaylandOutput> {
    xwayland_session()?;
    let deadline = std::time::Instant::now() + DISCOVERY_TIMEOUT;
    let wayland = connect_wayland_display(deadline).map_err(|err| NoXwaylandOutput::Query(err.to_string()))?;
    let (conn, screen_num) = connect_xwayland(&wayland, deadline)?;
    xwayland_output_on(bound, &conn, screen_num, deadline)
}

/// Connects to the X server on `$DISPLAY` only when it is `wayland`'s compositor or a process the
/// compositor started, so no Xauthority entry reaches another server.
#[cfg(target_os = "linux")]
pub(crate) fn connect_xwayland(
    wayland: &wayland_client::Connection,
    deadline: std::time::Instant,
) -> Result<(x11rb::rust_connection::RustConnection<x11::DeadlineStream>, usize), NoXwaylandOutput> {
    use std::os::fd::AsFd;
    let compositor = socket_peer(wayland.as_fd());
    x11::connect_x11_admitted(deadline, &|server| same_display_server(compositor, server))
}

/// `xwayland_output` on an X connection the caller keeps, so that what it draws there goes to the
/// XWayland server this checked.
#[cfg(target_os = "linux")]
pub(crate) fn xwayland_output_on(
    bound: &DisplayInfo,
    conn: &x11rb::rust_connection::RustConnection<x11::DeadlineStream>,
    screen_num: usize,
    deadline: std::time::Instant,
) -> Result<XwaylandOutput, NoXwaylandOutput> {
    xwayland_session()?;
    conn.stream().set_deadline(deadline);
    let (outputs, compositor) =
        wayland::list_compositor_outputs(deadline).map_err(|err| NoXwaylandOutput::Query(err.to_string()))?;
    let x11 = x11::query_xwayland_layout(conn, screen_num)?;
    if !x11.xwayland {
        return Err(NoXwaylandOutput::NotXwayland);
    }
    if !same_display_server(compositor, conn.stream().server_pid()) {
        return Err(NoXwaylandOutput::Unrelated);
    }
    let again = wayland::list_compositor_outputs(deadline).map_err(|err| NoXwaylandOutput::Query(err.to_string()))?;
    let outputs = unchanged_outputs((outputs, compositor), again)?;
    match_xwayland_output(bound, outputs, &x11)
}

/// Whether this process may look for XWayland beside its Wayland session at all.
#[cfg(target_os = "linux")]
pub(crate) fn xwayland_session() -> Result<(), NoXwaylandOutput> {
    if crate::detect_display_server() != DisplayServer::Wayland {
        return Err(NoXwaylandOutput::Query("the session is not on Wayland".into()));
    }
    if !has_nonempty_env("DISPLAY") {
        return Err(NoXwaylandOutput::Query("$DISPLAY is not set".into()));
    }
    if has_nonempty_env("WAYLAND_SOCKET") || wayland::has_inherited_connection() {
        return Err(NoXwaylandOutput::InheritedConnection);
    }
    Ok(())
}

/// A connection to the compositor `$WAYLAND_DISPLAY` names, never an inherited one.
#[cfg(target_os = "linux")]
pub(crate) fn connect_wayland_display(
    deadline: std::time::Instant,
) -> Result<wayland_client::Connection, PlatformError> {
    wayland::connect_wayland_display_with_deadline(deadline)
}

/// The compositor's outputs, read again after XWayland's, must be the ones read before them.
#[cfg(any(target_os = "linux", test))]
fn unchanged_outputs<Peer: PartialEq>(
    first: (WaylandOutputs, Peer),
    again: (WaylandOutputs, Peer),
) -> Result<WaylandOutputs, NoXwaylandOutput> {
    if first == again { Ok(first.0) } else { Err(NoXwaylandOutput::Changed) }
}

#[cfg(target_os = "linux")]
fn socket_peer(socket: std::os::fd::BorrowedFd<'_>) -> Option<libc::pid_t> {
    use std::os::fd::AsRawFd;
    let mut peer = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of::<libc::ucred>() as libc::socklen_t;
    // SAFETY: peer and len are valid writable pointers for getsockopt(SO_PEERCRED).
    let rc = unsafe {
        libc::getsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut peer).cast(), &raw mut len)
    };
    // SAFETY: geteuid has no preconditions.
    let uid = unsafe { libc::geteuid() };
    let complete = len as usize == std::mem::size_of::<libc::ucred>();
    (rc == 0 && complete && peer.pid > 0 && peer.uid == uid).then_some(peer.pid)
}

#[cfg(target_os = "linux")]
fn parent_process(pid: libc::pid_t) -> Option<libc::pid_t> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit_once(')')?.1.split_whitespace().nth(1)?.parse().ok()
}

/// XWayland belongs to the compositor that opened its socket or started it.
#[cfg(target_os = "linux")]
fn same_display_server(compositor: Option<libc::pid_t>, x11: Option<libc::pid_t>) -> bool {
    match (compositor, x11) {
        (Some(compositor), Some(x11)) => x11 == compositor || parent_process(x11) == Some(compositor),
        _ => false,
    }
}

#[cfg(not(target_os = "linux"))]
fn list_xcap_displays() -> Result<Vec<DisplayInfo>, PlatformError> {
    let monitors = Monitor::all().map_err(|e| PlatformError::Capture(e.to_string()))?;
    xcap_displays(&monitors)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn xcap_displays(monitors: &[Monitor]) -> Result<Vec<DisplayInfo>, PlatformError> {
    let mut displays = monitors.iter().map(xcap_display).collect::<Result<Vec<_>, _>>()?;
    ensure_primary_display(&mut displays, true);
    Ok(displays)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn xcap_display(monitor: &Monitor) -> Result<DisplayInfo, PlatformError> {
    let capture_error = |err: xcap::XCapError| PlatformError::Capture(err.to_string());
    let id = monitor.id().map_err(capture_error)?;
    // xcap's macOS name lookup requires main-thread AppKit. CoreGraphics IDs work on both workers.
    #[cfg(target_os = "macos")]
    let name = format!("Display {id}");
    #[cfg(not(target_os = "macos"))]
    let name = monitor.name().map_err(capture_error)?;
    let width = monitor.width().map_err(capture_error)?;
    let height = monitor.height().map_err(capture_error)?;
    let scale_factor = monitor.scale_factor().map_err(capture_error)?;
    if width == 0 || height == 0 || !scale_factor.is_finite() || scale_factor <= 0.0 {
        return Err(PlatformError::Capture("monitor reported invalid dimensions or scale".into()));
    }
    Ok(DisplayInfo {
        id,
        name,
        x: monitor.x().map_err(capture_error)?,
        y: monitor.y().map_err(capture_error)?,
        width,
        height,
        scale_factor,
        is_primary: monitor.is_primary().map_err(capture_error)?,
    })
}

#[cfg(target_os = "linux")]
pub(crate) const DISCOVERY_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

#[cfg(target_os = "linux")]
pub(crate) fn has_nonempty_env(name: &str) -> bool {
    std::env::var_os(name).is_some_and(|value| !value.is_empty())
}

#[cfg(target_os = "linux")]
fn list_linux_displays(warnings: &mut DisplayWarnings) -> Result<DisplayDiscovery, PlatformError> {
    let deadline = std::time::Instant::now() + DISCOVERY_TIMEOUT;
    match crate::detect_display_server() {
        DisplayServer::Wayland => discover_wayland(
            wayland::list_wayland_displays(deadline),
            has_nonempty_env("DISPLAY"),
            |randr| x11::list_x11_displays(std::time::Instant::now() + DISCOVERY_TIMEOUT, randr),
            warnings,
        ),
        DisplayServer::X11 => {
            if !has_nonempty_env("DISPLAY") {
                return Err(PlatformError::Capture("X11 session detected but $DISPLAY is not set".into()));
            }
            x11::list_x11_displays(deadline, &mut warnings.randr)
        }
        DisplayServer::Headless | DisplayServer::Windows | DisplayServer::MacOS => Ok(DisplayDiscovery {
            displays: Vec::new(),
            coordinate_space: DisplayCoordinateSpace::Logical,
            physical_sizes: BTreeMap::new(),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        }),
    }
}

#[cfg(target_os = "linux")]
fn discover_wayland(
    outputs: Result<(WaylandOutputs, bool), PlatformError>,
    has_display: bool,
    query_x11: impl FnOnce(&mut Option<x11::RandrFallback>) -> Result<DisplayDiscovery, PlatformError>,
    warnings: &mut DisplayWarnings,
) -> Result<DisplayDiscovery, PlatformError> {
    let (outputs, inherited) = match outputs {
        Ok(outputs) => outputs,
        Err(err) if has_display => {
            let fallback = query_x11(&mut warnings.randr);
            warnings.layout = Some(LayoutWarning::WaylandFallback {
                error: err.to_string(),
                x11: fallback.as_ref().cloned().map_err(ToString::to_string),
            });
            let mut fallback = fallback?;
            // Input may still route via Wayland while $DISPLAY points elsewhere.
            fallback.geometry_authoritative = false;
            return Ok(fallback);
        }
        Err(err) => return Err(err),
    };
    let (mut discovery, single_output_scale) = outputs.assemble();
    if discovery.displays.is_empty() || !has_display {
        return Ok(discovery);
    }
    let complete = discovery.geometry_authoritative;
    if inherited {
        warnings.layout = Some(LayoutWarning::InheritedSocket { wayland: discovery.clone(), single_output_scale });
        discovery.geometry_authoritative = false;
    } else {
        let x11 = query_x11(&mut warnings.randr);
        if let Some(reason) = reconcile_xwayland_alignment(&mut discovery, x11, single_output_scale) {
            warnings.layout =
                Some(LayoutWarning::Alignment { reason, wayland: discovery.clone(), complete, single_output_scale });
        }
    }
    Ok(discovery)
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Default, Clone, PartialEq)]
struct RawWaylandOutput {
    id: u32,
    wl_x: i32,
    wl_y: i32,
    current_mode: Option<(u32, u32)>,
    fallback_mode: Option<(u32, u32)>,
    transform_swaps_axes: bool,
    wl_scale: Option<i32>,
    make: String,
    model: String,
    wl_name: Option<String>,
    wl_description: Option<String>,
    xdg_position: Option<(i32, i32)>,
    xdg_size: Option<(u32, u32)>,
    xdg_name: Option<String>,
    xdg_description: Option<String>,
}

#[cfg(any(target_os = "linux", test))]
impl RawWaylandOutput {
    fn new(id: u32) -> Self {
        Self { id, ..Self::default() }
    }

    fn protocol_name(&self) -> Option<&str> {
        non_empty(self.wl_name.as_deref()).or_else(|| non_empty(self.xdg_name.as_deref()))
    }

    fn transformed_physical_size(&self) -> Option<(u32, u32)> {
        self.current_mode.or(self.fallback_mode).map(|(w, h)| if self.transform_swaps_axes { (h, w) } else { (w, h) })
    }

    fn has_authoritative_geometry(&self) -> bool {
        self.xdg_position.is_some()
            && matches!(self.xdg_size, Some((w, h)) if w > 0 && h > 0)
            && matches!(self.current_mode, Some((w, h)) if w > 0 && h > 0)
    }

    fn to_display_info(&self) -> Option<(DisplayInfo, Option<(u32, u32)>)> {
        let physical = self.transformed_physical_size();
        let int_scale = self.wl_scale.filter(|&s| s > 0).map(|s| s as f32).unwrap_or(1.0);

        let (width, height, scale_factor) = match (self.xdg_size, physical) {
            (Some((lw, lh)), Some((pw, ph))) if lw > 0 && lh > 0 => {
                let sx = f64::from(pw) / f64::from(lw);
                let sy = f64::from(ph) / f64::from(lh);
                let inferred =
                    if sx.is_finite() && sy.is_finite() && sx > 0.0 && sy > 0.0 && (sx - sy).abs() <= 0.05 * sx.max(sy)
                    {
                        ((sx + sy) * 0.5) as f32
                    } else {
                        int_scale
                    };
                (lw, lh, sanitize_scale_factor(inferred))
            }
            (Some((lw, lh)), None) if lw > 0 && lh > 0 => (lw, lh, sanitize_scale_factor(int_scale)),
            (_, Some((pw, ph))) if pw > 0 && ph > 0 => {
                let scale = f64::from(sanitize_scale_factor(int_scale));
                let lw = (f64::from(pw) / scale).round().clamp(1.0, f64::from(u32::MAX)) as u32;
                let lh = (f64::from(ph) / scale).round().clamp(1.0, f64::from(u32::MAX)) as u32;
                (lw, lh, sanitize_scale_factor(int_scale))
            }
            _ => return None,
        };

        let (x, y) = self.xdg_position.unwrap_or((self.wl_x, self.wl_y));
        let name = self
            .protocol_name()
            .or_else(|| non_empty(self.wl_description.as_deref()))
            .or_else(|| non_empty(self.xdg_description.as_deref()))
            .map(str::to_owned)
            .or_else(|| {
                let combined = format!("{} {}", self.make.trim(), self.model.trim());
                let trimmed = combined.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            })
            .unwrap_or_else(|| format!("Wayland-{}", self.id));

        Some((DisplayInfo { id: self.id, name, x, y, width, height, scale_factor, is_primary: false }, physical))
    }
}

#[cfg(any(target_os = "linux", test))]
fn non_empty(value: Option<&str>) -> Option<&str> {
    value.map(str::trim).filter(|s| !s.is_empty())
}

#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, PartialEq)]
struct WaylandOutputs {
    raw: Vec<RawWaylandOutput>,
    has_unbound_live_outputs: bool,
}

#[cfg(any(target_os = "linux", test))]
impl WaylandOutputs {
    fn assemble(self) -> (DisplayDiscovery, Option<u32>) {
        let scale = match self.raw.as_slice() {
            [output] if output.protocol_name().is_some() => output.wl_scale.and_then(|s| u32::try_from(s).ok()),
            _ => None,
        };
        (assemble_wayland_displays(self.raw, self.has_unbound_live_outputs), scale)
    }
}

#[cfg(any(target_os = "linux", test))]
struct AssembledWaylandOutput {
    display: DisplayInfo,
    authoritative: bool,
    physical: Option<(u32, u32)>,
}

#[cfg(any(target_os = "linux", test))]
fn assemble_wayland_displays(
    raw_outputs: impl IntoIterator<Item = RawWaylandOutput>,
    has_unbound_live_outputs: bool,
) -> DisplayDiscovery {
    let mut total_live_bound = 0usize;
    let mut assembled = Vec::new();
    for raw in raw_outputs {
        total_live_bound += 1;
        let authoritative = raw.has_authoritative_geometry();
        if let Some((display, physical)) = raw.to_display_info() {
            assembled.push(AssembledWaylandOutput { display, authoritative, physical });
        }
    }
    assembled.sort_by_key(|entry| entry.display.id);

    let all_converted = assembled.len() == total_live_bound;
    let all_authoritative = assembled.iter().all(|entry| entry.authoritative);
    let mut physical_sizes = BTreeMap::new();
    let mut displays = Vec::with_capacity(assembled.len());
    for entry in assembled {
        if let Some(size) = entry.physical {
            physical_sizes.insert(entry.display.id, size);
        }
        displays.push(entry.display);
    }

    let geometry_authoritative = !has_unbound_live_outputs
        && all_converted
        && all_authoritative
        && (displays.len() == 1 || displays.iter().any(|d| (d.x, d.y) == (0, 0)))
        && displays.iter().enumerate().all(|(i, a)| {
            displays[i + 1..].iter().all(|b| {
                i64::from(a.x) + i64::from(a.width) <= i64::from(b.x)
                    || i64::from(b.x) + i64::from(b.width) <= i64::from(a.x)
                    || i64::from(a.y) + i64::from(a.height) <= i64::from(b.y)
                    || i64::from(b.y) + i64::from(b.height) <= i64::from(a.y)
            })
        });
    ensure_primary_display(&mut displays, geometry_authoritative);

    DisplayDiscovery {
        displays,
        coordinate_space: DisplayCoordinateSpace::Logical,
        physical_sizes,
        geometry_authoritative,
        wayland_hidpi_geometry_authoritative: false,
    }
}

#[cfg(target_os = "linux")]
pub(crate) use net_deadline::poll_fd_io_cancellable;

#[cfg(target_os = "linux")]
pub(crate) fn ghost_displays(path: &std::path::Path) -> Result<DisplayDiscovery, PlatformError> {
    let timeout = std::time::Duration::from_secs(2);
    let deadline = std::time::Instant::now() + timeout;
    let stream = crate::wayland_portal::connect_unix_stream_with_timeout(path, timeout)
        .map_err(|err| PlatformError::Capture(format!("ghost display connection failed: {err}")))?;
    let conn = wayland_client::Connection::from_socket(stream)
        .map_err(|err| PlatformError::Capture(format!("ghost Wayland connection failed: {err}")))?;
    let (discovery, scale) = wayland::list_wayland_displays_from_connection(conn, deadline)?.assemble();
    let display = discovery.primary_display()?;
    if !discovery.geometry_authoritative
        || discovery.displays.len() != 1
        || scale != Some(1)
        || display.name != "HEADLESS-1"
        || (display.x, display.y, display.scale_factor) != (0, 0, 1.0)
    {
        return Err(PlatformError::Capture("expected only HEADLESS-1 at origin, scale 1".into()));
    }
    Ok(discovery)
}

#[cfg(target_os = "linux")]
pub(crate) mod net_deadline {
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    const MAX_IN_FLIGHT_BLOCKING_WORKERS: usize = 4;
    static IN_FLIGHT_BLOCKING_WORKERS: AtomicUsize = AtomicUsize::new(0);

    struct WorkerSlotGuard;

    impl Drop for WorkerSlotGuard {
        fn drop(&mut self) {
            IN_FLIGHT_BLOCKING_WORKERS.fetch_sub(1, Ordering::AcqRel);
        }
    }

    fn acquire_worker_slot() -> Option<WorkerSlotGuard> {
        let mut current = IN_FLIGHT_BLOCKING_WORKERS.load(Ordering::Acquire);
        loop {
            if current >= MAX_IN_FLIGHT_BLOCKING_WORKERS {
                return None;
            }
            match IN_FLIGHT_BLOCKING_WORKERS.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(WorkerSlotGuard),
                Err(actual) => current = actual,
            }
        }
    }

    pub(crate) enum UnixTarget<'a> {
        Path(&'a [u8]),
        Abstract(&'a [u8]),
    }

    pub(super) fn run_with_deadline<T: Send + 'static>(
        deadline: Instant,
        stage: &'static str,
        work: impl FnOnce() -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(io::Error::new(io::ErrorKind::TimedOut, format!("timed out before {stage}")));
        }
        let Some(slot) = acquire_worker_slot() else {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                format!("too many stalled blocking {stage} workers already in flight"),
            ));
        };
        let (tx, rx) = mpsc::channel();
        std::thread::Builder::new()
            .name(format!("display-{stage}"))
            .spawn(move || {
                let _slot = slot;
                let _ = tx.send(work());
            })
            .map_err(|e| io::Error::other(format!("failed to spawn {stage} helper thread: {e}")))?;

        match rx.recv_timeout(remaining) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                Err(io::Error::new(io::ErrorKind::TimedOut, format!("timed out during {stage}")))
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(io::Error::other(format!("{stage} helper thread exited unexpectedly")))
            }
        }
    }

    pub(super) fn poll_fd_io(raw_fd: i32, events: i16, deadline: Instant) -> io::Result<()> {
        poll_fd_io_cancellable(raw_fd, events, deadline, None)
    }

    pub(crate) fn poll_fd_io_cancellable(
        raw_fd: i32,
        events: i16,
        deadline: Instant,
        cancelled: Option<&AtomicBool>,
    ) -> io::Result<()> {
        const CANCEL_POLL_SLICE: Duration = Duration::from_millis(10);
        loop {
            if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "operation cancelled"));
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline expired"));
            }
            let wait = if cancelled.is_some() { remaining.min(CANCEL_POLL_SLICE) } else { remaining };
            let timeout_ms = wait.as_millis().clamp(1, i32::MAX as u128) as i32;
            let mut pfd = libc::pollfd { fd: raw_fd, events, revents: 0 };
            // SAFETY: pfd points to a single initialized pollfd struct for the duration of poll.
            let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
            if rc > 0 {
                if cancelled.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                    return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "operation cancelled"));
                }
                return Ok(());
            }
            if rc == 0 {
                if cancelled.is_some() && Instant::now() < deadline {
                    continue;
                }
                return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline expired"));
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
    }

    pub(crate) fn connect_unix_with_deadline(target: UnixTarget<'_>, deadline: Instant) -> io::Result<UnixStream> {
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline expired before connect"));
        }
        // SAFETY: socket returns a new fd or -1 on error; wrapped immediately in OwnedFd.
        let raw_fd =
            unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0) };
        if raw_fd < 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: raw_fd was just created by socket() and is owned exclusively here.
        let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };

        // SAFETY: sockaddr_un is a plain C struct safe to zero-initialize.
        let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
        addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
        let max_len = addr.sun_path.len();
        let path_offset = std::mem::offset_of!(libc::sockaddr_un, sun_path);

        let addr_len = match target {
            UnixTarget::Path(bytes) => {
                if bytes.is_empty() || bytes.len() >= max_len || bytes.contains(&0) {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid Unix socket path"));
                }
                for (dst, &src) in addr.sun_path.iter_mut().zip(bytes.iter()) {
                    *dst = src as libc::c_char;
                }
                (path_offset + bytes.len() + 1) as libc::socklen_t
            }
            UnixTarget::Abstract(bytes) => {
                if bytes.is_empty() || bytes.len() + 1 > max_len {
                    return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid abstract Unix socket name"));
                }
                addr.sun_path[0] = 0;
                for (dst, &src) in addr.sun_path[1..].iter_mut().zip(bytes.iter()) {
                    *dst = src as libc::c_char;
                }
                (path_offset + 1 + bytes.len()) as libc::socklen_t
            }
        };

        // SAFETY: addr is initialized for addr_len bytes and fd is a valid AF_UNIX socket.
        let rc = unsafe { libc::connect(fd.as_raw_fd(), (&raw const addr).cast::<libc::sockaddr>(), addr_len) };
        if rc != 0 {
            let err = io::Error::last_os_error();
            let raw = err.raw_os_error();
            if raw == Some(libc::EINPROGRESS) || raw == Some(libc::EAGAIN) {
                poll_fd_io(fd.as_raw_fd(), libc::POLLOUT, deadline)?;
                let mut so_error: libc::c_int = 0;
                let mut opt_len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
                // SAFETY: so_error and opt_len are valid writable pointers for getsockopt(SO_ERROR).
                let gsc = unsafe {
                    libc::getsockopt(
                        fd.as_raw_fd(),
                        libc::SOL_SOCKET,
                        libc::SO_ERROR,
                        (&raw mut so_error).cast(),
                        &raw mut opt_len,
                    )
                };
                if gsc != 0 {
                    return Err(io::Error::last_os_error());
                }
                if so_error != 0 {
                    return Err(io::Error::from_raw_os_error(so_error));
                }
            } else {
                return Err(err);
            }
        }

        Ok(UnixStream::from(fd))
    }
}

#[cfg(target_os = "linux")]
pub(crate) mod x11 {
    use std::collections::BTreeMap;
    use std::io::{self, IoSlice};
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, ToSocketAddrs};
    use std::os::fd::{AsFd, AsRawFd};
    #[cfg(test)]
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};
    use std::time::Instant;

    use x11rb::connection::Connection;
    use x11rb::errors::{ConnectError, ConnectionError, DisplayParsingError, ReplyError};
    use x11rb::protocol::randr;
    use x11rb::protocol::xproto;
    use x11rb::reexports::x11rb_protocol::parse_display::{ConnectAddress, parse_display};
    use x11rb::reexports::x11rb_protocol::xauth::{Family, get_auth};
    use x11rb::resource_manager;
    use x11rb::rust_connection::{DefaultStream, PollMode, RustConnection, Stream};
    use x11rb::utils::RawFdContainer;

    use super::net_deadline::{UnixTarget, connect_unix_with_deadline, poll_fd_io_cancellable, run_with_deadline};
    use super::{
        DisplayCoordinateSpace, DisplayDiscovery, DisplayInfo, NoXwaylandOutput, OutputRect, XwaylandCrtc,
        XwaylandLayout, ensure_primary_display, has_distinct_origins, sanitize_scale_factor,
    };
    use crate::PlatformError;
    use crate::window_tracking::io_error_class;

    #[derive(Clone)]
    pub(crate) struct SharedDeadline {
        deadline: Arc<Mutex<Instant>>,
    }

    impl SharedDeadline {
        pub(crate) fn new(deadline: Instant) -> Self {
            Self { deadline: Arc::new(Mutex::new(deadline)) }
        }

        pub(crate) fn set(&self, deadline: Instant) {
            *self.deadline.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = deadline;
        }

        pub(crate) fn get(&self) -> Instant {
            *self.deadline.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
        }
    }

    pub(crate) struct DeadlineStream {
        inner: DefaultStream,
        deadline: SharedDeadline,
        cancelled: Option<Arc<AtomicBool>>,
        bytes_written: AtomicU64,
    }

    impl DeadlineStream {
        #[cfg(test)]
        pub(crate) fn new(inner: DefaultStream, deadline: SharedDeadline) -> Self {
            Self { inner, deadline, cancelled: None, bytes_written: AtomicU64::new(0) }
        }

        pub(crate) fn bytes_written(&self) -> u64 {
            self.bytes_written.load(Ordering::Acquire)
        }

        pub(crate) fn set_deadline(&self, deadline: Instant) {
            self.deadline.set(deadline);
        }

        pub(crate) fn raw_fd(&self) -> std::os::fd::RawFd {
            self.inner.as_fd().as_raw_fd()
        }

        /// The process at the other end of a local socket, when it runs as this user.
        pub(crate) fn server_pid(&self) -> Option<libc::pid_t> {
            super::socket_peer(self.inner.as_fd())
        }

        fn check_active(&self) -> io::Result<()> {
            if self.cancelled.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(io::Error::new(io::ErrorKind::ConnectionAborted, "operation cancelled"));
            }
            if Instant::now() >= self.deadline.get() {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "deadline expired"));
            }
            Ok(())
        }
    }

    impl Stream for DeadlineStream {
        fn poll(&self, mode: PollMode) -> io::Result<()> {
            let mut events: i16 = 0;
            if mode.readable() {
                events |= libc::POLLIN;
            }
            if mode.writable() {
                events |= libc::POLLOUT;
            }
            poll_fd_io_cancellable(self.inner.as_raw_fd(), events, self.deadline.get(), self.cancelled.as_deref())
        }

        fn read(&self, buf: &mut [u8], fd_storage: &mut Vec<RawFdContainer>) -> io::Result<usize> {
            self.check_active()?;
            self.inner.read(buf, fd_storage)
        }

        fn write(&self, buf: &[u8], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
            self.check_active()?;
            let written = self.inner.write(buf, fds)?;
            if written > 0 {
                self.bytes_written.fetch_add(written as u64, Ordering::Release);
            }
            Ok(written)
        }

        fn write_vectored(&self, bufs: &[IoSlice<'_>], fds: &mut Vec<RawFdContainer>) -> io::Result<usize> {
            self.check_active()?;
            let written = self.inner.write_vectored(bufs, fds)?;
            if written > 0 {
                self.bytes_written.fetch_add(written as u64, Ordering::Release);
            }
            Ok(written)
        }
    }

    fn resolve_tcp_addrs_with_deadline(host: &str, port: u16, deadline: Instant) -> io::Result<Vec<SocketAddr>> {
        if let Ok(ip) = host.parse::<IpAddr>() {
            return Ok(vec![SocketAddr::new(ip, port)]);
        }
        if host.eq_ignore_ascii_case("localhost") {
            return Ok(vec![
                SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
                SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), port),
            ]);
        }
        let host_owned = host.to_owned();
        run_with_deadline(deadline, "x11-dns", move || {
            (host_owned.as_str(), port).to_socket_addrs().map(|iter| iter.collect())
        })
    }

    fn get_auth_with_deadline(
        family: Family,
        address: Vec<u8>,
        display: u16,
        deadline: Instant,
    ) -> io::Result<(Vec<u8>, Vec<u8>)> {
        run_with_deadline(deadline, "x11-xauth", move || {
            Ok(get_auth(family, &address, display).unwrap_or(None).unwrap_or_default())
        })
    }

    fn connect_default_stream_with_deadline(
        addr: &ConnectAddress<'_>,
        deadline: Instant,
    ) -> io::Result<(DefaultStream, (Family, Vec<u8>))> {
        match addr {
            ConnectAddress::Socket(path) => {
                let bytes = path.as_bytes();
                match connect_unix_with_deadline(UnixTarget::Abstract(bytes), deadline) {
                    Ok(stream) => return DefaultStream::from_unix_stream(stream),
                    Err(err) if err.kind() == io::ErrorKind::TimedOut => return Err(err),
                    Err(_) => {}
                }
                let stream = connect_unix_with_deadline(UnixTarget::Path(bytes), deadline)?;
                DefaultStream::from_unix_stream(stream)
            }
            ConnectAddress::Hostname(host, port) => {
                let addrs = resolve_tcp_addrs_with_deadline(host, *port, deadline)?;
                let mut last_err = None;
                for sock_addr in addrs {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err(io::Error::new(io::ErrorKind::TimedOut, "X11 TCP connect timed out"));
                    }
                    match TcpStream::connect_timeout(&sock_addr, remaining) {
                        Ok(stream) => return DefaultStream::from_tcp_stream(stream),
                        Err(err) => last_err = Some(err),
                    }
                }
                Err(last_err.unwrap_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no X11 host address")))
            }
            _ => Err(io::Error::new(io::ErrorKind::Unsupported, "unsupported X11 connect address")),
        }
    }

    /// Typed X11 connection failure whose formatted messages never quote `$DISPLAY` or other
    /// environment values.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum X11ConnectError {
        Cancelled,
        DisplayNotSet,
        DisplayNotUnicode,
        DisplayMalformed,
        TimedOut,
        Connect(io::ErrorKind),
        NoAddress,
        AuthTimedOut,
        AuthFailed,
        HandshakeTimedOut,
        HandshakeIo(io::ErrorKind),
        HandshakeRefused,
        InvalidScreen,
        HandshakeFailed,
    }

    impl X11ConnectError {
        fn into_platform_error(self, explicit_display: bool) -> PlatformError {
            match self {
                Self::Cancelled => PlatformError::Input("pf command cancelled".into()),
                Self::DisplayNotSet => {
                    PlatformError::Capture("failed to parse $DISPLAY for X11 discovery: $DISPLAY is not set".into())
                }
                Self::DisplayNotUnicode => PlatformError::Capture(
                    if explicit_display {
                        "failed to parse X11 display: not valid UTF-8"
                    } else {
                        "failed to parse $DISPLAY for X11 discovery: not valid UTF-8"
                    }
                    .into(),
                ),
                Self::DisplayMalformed => PlatformError::Capture(
                    if explicit_display {
                        "failed to parse X11 display: malformed value"
                    } else {
                        "failed to parse $DISPLAY for X11 discovery: malformed value"
                    }
                    .into(),
                ),
                Self::TimedOut => PlatformError::Capture("timed out connecting to X11 server".into()),
                Self::Connect(kind) => {
                    PlatformError::Capture(format!("failed to connect to X11 server: {}", io_error_class(kind)))
                }
                Self::NoAddress => {
                    PlatformError::Capture("failed to connect to X11 server: no valid display address".into())
                }
                Self::AuthTimedOut => PlatformError::Capture("X11 Xauthority lookup failed: timed out".into()),
                Self::AuthFailed => PlatformError::Capture("X11 Xauthority lookup failed".into()),
                Self::HandshakeTimedOut => PlatformError::Capture("X11 connection handshake failed: timed out".into()),
                Self::HandshakeIo(kind) => {
                    PlatformError::Capture(format!("X11 connection handshake failed: {}", io_error_class(kind)))
                }
                Self::HandshakeRefused => {
                    PlatformError::Capture("X11 connection handshake failed: server refused connection".into())
                }
                Self::InvalidScreen => PlatformError::Capture("X11 connection handshake failed: invalid screen".into()),
                Self::HandshakeFailed => PlatformError::Capture("X11 connection handshake failed".into()),
            }
        }

        pub(crate) fn window_tracking_reason(self, explicit_display: bool) -> String {
            match self {
                Self::Cancelled => "X11 connection cancelled".into(),
                Self::DisplayNotSet => "X11 $DISPLAY is not set".into(),
                Self::DisplayNotUnicode => if explicit_display {
                    "X11 display name is not valid UTF-8"
                } else {
                    "X11 $DISPLAY is not valid UTF-8"
                }
                .into(),
                Self::DisplayMalformed => {
                    if explicit_display { "X11 display name is malformed" } else { "X11 $DISPLAY is malformed" }.into()
                }
                Self::TimedOut => "timed out connecting to X11 server".into(),
                Self::Connect(kind) => format!("cannot connect to X11 server: {}", io_error_class(kind)),
                Self::NoAddress => "cannot connect to X11 server: no valid display address".into(),
                Self::AuthTimedOut => "timed out reading X11 authorization".into(),
                Self::AuthFailed => "X11 authorization lookup failed".into(),
                Self::HandshakeTimedOut => "timed out during X11 connection handshake".into(),
                Self::HandshakeIo(kind) => format!("X11 connection handshake failed: {}", io_error_class(kind)),
                Self::HandshakeRefused => "X11 server refused connection".into(),
                Self::InvalidScreen => "X11 screen does not exist".into(),
                Self::HandshakeFailed => "X11 connection handshake failed".into(),
            }
        }
    }

    fn classify_display_parse(display: Option<&str>, err: &DisplayParsingError) -> X11ConnectError {
        if display.is_none() {
            match std::env::var_os("DISPLAY") {
                None => return X11ConnectError::DisplayNotSet,
                Some(value) if value.is_empty() => return X11ConnectError::DisplayNotSet,
                Some(value) if value.to_str().is_none() => return X11ConnectError::DisplayNotUnicode,
                Some(_) => {}
            }
        }
        match err {
            DisplayParsingError::NotUnicode => X11ConnectError::DisplayNotUnicode,
            _ => X11ConnectError::DisplayMalformed,
        }
    }

    fn classify_handshake_error(err: &ConnectError) -> X11ConnectError {
        match err {
            ConnectError::IoError(io_err) if io_err.kind() == io::ErrorKind::TimedOut => {
                X11ConnectError::HandshakeTimedOut
            }
            ConnectError::IoError(io_err) => X11ConnectError::HandshakeIo(io_err.kind()),
            ConnectError::SetupFailed(_) | ConnectError::SetupAuthenticate(_) => X11ConnectError::HandshakeRefused,
            ConnectError::InvalidScreen => X11ConnectError::InvalidScreen,
            _ => X11ConnectError::HandshakeFailed,
        }
    }

    pub(crate) fn connect_x11_with_deadline(
        deadline: Instant,
    ) -> Result<(RustConnection<DeadlineStream>, usize, SharedDeadline), PlatformError> {
        connect_x11_to(None, deadline)
    }

    pub(crate) fn connect_x11_to(
        display: Option<&str>,
        deadline: Instant,
    ) -> Result<(RustConnection<DeadlineStream>, usize, SharedDeadline), PlatformError> {
        connect_x11_to_cancellable(display, deadline, None)
    }

    pub(crate) fn connect_x11_typed(
        display: Option<&str>,
        deadline: Instant,
    ) -> Result<(RustConnection<DeadlineStream>, usize, SharedDeadline), X11ConnectError> {
        connect_x11_typed_cancellable(display, deadline, None)
    }

    pub(crate) fn connect_x11_to_cancellable(
        display: Option<&str>,
        deadline: Instant,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Result<(RustConnection<DeadlineStream>, usize, SharedDeadline), PlatformError> {
        connect_x11_typed_cancellable(display, deadline, cancelled)
            .map_err(|err| err.into_platform_error(display.is_some()))
    }

    fn connect_x11_typed_cancellable(
        display: Option<&str>,
        deadline: Instant,
        cancelled: Option<Arc<AtomicBool>>,
    ) -> Result<(RustConnection<DeadlineStream>, usize, SharedDeadline), X11ConnectError> {
        if cancelled.as_ref().is_some_and(|flag| flag.load(Ordering::Acquire)) {
            return Err(X11ConnectError::Cancelled);
        }
        let parsed = parse_display(display).map_err(|e| classify_display_parse(display, &e))?;
        let screen = usize::from(parsed.screen);

        let mut last_err = None;
        for addr in parsed.connect_instruction() {
            match connect_default_stream_with_deadline(&addr, deadline) {
                Ok((inner, peer)) => {
                    let handshake =
                        Handshake { display: parsed.display, screen, deadline, cancelled: cancelled.clone() };
                    let (conn, shared_deadline) = handshake.run_typed(inner, peer)?;
                    return Ok((conn, screen, shared_deadline));
                }
                Err(err) if err.kind() == io::ErrorKind::TimedOut => {
                    return Err(X11ConnectError::TimedOut);
                }
                Err(err) => last_err = Some(err.kind()),
            }
        }

        Err(last_err.map_or(X11ConnectError::NoAddress, X11ConnectError::Connect))
    }

    /// Connects to `$DISPLAY`'s server only through a socket whose other end `admit` accepts, and
    /// checks that before it sends any Xauthority entry.
    pub(crate) fn connect_x11_admitted(
        deadline: Instant,
        admit: &dyn Fn(Option<libc::pid_t>) -> bool,
    ) -> Result<(RustConnection<DeadlineStream>, usize), NoXwaylandOutput> {
        let failed =
            |e: &dyn std::fmt::Display| NoXwaylandOutput::Query(format!("failed to connect to X11 server: {e}"));
        let parsed = parse_display(None)
            .map_err(|e| NoXwaylandOutput::Query(classify_display_parse(None, &e).window_tracking_reason(false)))?;
        let screen = usize::from(parsed.screen);
        let mut refused = false;
        let mut last_err = None;
        for addr in parsed.connect_instruction() {
            match connect_default_stream_with_deadline(&addr, deadline) {
                Ok((inner, peer)) => {
                    let handshake = Handshake { display: parsed.display, screen, deadline, cancelled: None };
                    match admitted(inner, peer, handshake, admit).map_err(|e| failed(&e))? {
                        Some(conn) => return Ok((conn, screen)),
                        None => refused = true,
                    }
                }
                Err(err) if err.kind() == io::ErrorKind::TimedOut => return Err(failed(&err)),
                Err(err) => last_err = Some(err),
            }
        }
        if refused {
            return Err(NoXwaylandOutput::Unrelated);
        }
        Err(failed(&last_err.map_or_else(|| "no valid display address".to_owned(), |e| e.to_string())))
    }

    /// Sends the setup request on `inner` only once `admit` accepts the process at its other end.
    fn admitted(
        inner: DefaultStream,
        peer: (Family, Vec<u8>),
        handshake: Handshake,
        admit: &dyn Fn(Option<libc::pid_t>) -> bool,
    ) -> Result<Option<RustConnection<DeadlineStream>>, PlatformError> {
        if !admit(super::socket_peer(inner.as_fd())) {
            return Ok(None);
        }
        handshake.run_typed(inner, peer).map(|(conn, _)| Some(conn)).map_err(|err| err.into_platform_error(false))
    }

    #[cfg(test)]
    pub(crate) fn refuses_unix_stream(stream: UnixStream, admit: &dyn Fn(Option<libc::pid_t>) -> bool) -> bool {
        let (inner, peer) = DefaultStream::from_unix_stream(stream).unwrap();
        let handshake = Handshake { display: 0, screen: 0, deadline: Instant::now(), cancelled: None };
        matches!(admitted(inner, peer, handshake, admit), Ok(None))
    }

    struct Handshake {
        display: u16,
        screen: usize,
        deadline: Instant,
        cancelled: Option<Arc<AtomicBool>>,
    }

    impl Handshake {
        /// Sends the setup request with the Xauthority entry for `peer`.
        fn run_typed(
            self,
            inner: DefaultStream,
            (family, address): (Family, Vec<u8>),
        ) -> Result<(RustConnection<DeadlineStream>, SharedDeadline), X11ConnectError> {
            let (auth_name, auth_data) =
                get_auth_with_deadline(family, address, self.display, self.deadline).map_err(|e| {
                    if e.kind() == io::ErrorKind::TimedOut {
                        X11ConnectError::AuthTimedOut
                    } else {
                        X11ConnectError::AuthFailed
                    }
                })?;
            let shared_deadline = SharedDeadline::new(self.deadline);
            let stream = DeadlineStream {
                inner,
                deadline: shared_deadline.clone(),
                cancelled: self.cancelled,
                bytes_written: AtomicU64::new(0),
            };
            let conn = RustConnection::connect_to_stream_with_auth_info(stream, self.screen, auth_name, auth_data)
                .map_err(|e| classify_handshake_error(&e))?;
            Ok((conn, shared_deadline))
        }
    }

    pub(super) fn list_x11_displays(
        deadline: Instant,
        fallback: &mut Option<RandrFallback>,
    ) -> Result<DisplayDiscovery, PlatformError> {
        let (conn, screen_num, _) = connect_x11_with_deadline(deadline)?;
        query_displays(&conn, screen_num, fallback)
    }

    #[cfg(test)]
    pub(crate) fn connect_x11_unix_stream(
        stream: UnixStream,
        screen_num: usize,
        deadline: Instant,
    ) -> Result<(RustConnection<DeadlineStream>, SharedDeadline), PlatformError> {
        let (inner, _) = DefaultStream::from_unix_stream(stream)
            .map_err(|e| PlatformError::Capture(format!("X11 stream setup failed: {e}")))?;
        let shared_deadline = SharedDeadline::new(deadline);
        let conn = RustConnection::connect_to_stream_with_auth_info(
            DeadlineStream::new(inner, shared_deadline.clone()),
            screen_num,
            Vec::new(),
            Vec::new(),
        )
        .map_err(|e| PlatformError::Capture(format!("X11 connection handshake failed: {e}")))?;
        Ok((conn, shared_deadline))
    }

    #[cfg(test)]
    pub(super) fn list_x11_displays_from_unix_stream(
        stream: UnixStream,
        screen_num: usize,
        deadline: Instant,
    ) -> Result<DisplayDiscovery, PlatformError> {
        let (conn, _) = connect_x11_unix_stream(stream, screen_num, deadline)?;
        list_x11_displays_on_connection(&conn, screen_num)
    }

    fn read_xft_scale_factor<C: Connection>(conn: &C) -> f32 {
        let Ok(Some(db)) = resource_manager::new_from_resource_manager(conn) else {
            return 1.0;
        };
        let Ok(Some(dpi)) = db.get_value::<f32>("Xft.dpi", "") else {
            return 1.0;
        };
        sanitize_scale_factor(dpi / 96.0)
    }

    fn resolve_x11_monitor_name<C: Connection>(conn: &C, output: Option<u32>, name_atom: u32, idx: usize) -> String {
        if let Some(output_id) = output
            && let Ok(cookie) = randr::get_output_info(conn, output_id, x11rb::CURRENT_TIME)
            && let Ok(reply) = cookie.reply()
            && let Ok(name) = String::from_utf8(reply.name)
            && !name.trim().is_empty()
        {
            return name;
        }
        if name_atom != 0
            && let Ok(cookie) = xproto::get_atom_name(conn, name_atom)
            && let Ok(reply) = cookie.reply()
            && let Ok(name) = String::from_utf8(reply.name)
            && !name.trim().is_empty()
        {
            return name;
        }
        format!("Display {idx}")
    }

    pub(super) struct X11RandrMonitor {
        pub(super) display: DisplayInfo,
        pub(super) output_count: usize,
    }

    pub(super) fn assemble_x11_discovery(
        randr_monitors: Option<Vec<X11RandrMonitor>>,
        root_fallback: Option<(u32, u32)>,
        screen_num: usize,
        scale_factor: f32,
    ) -> DisplayDiscovery {
        let (mut out, has_output_mismatch) = match randr_monitors {
            Some(monitors) => {
                // xcap 0.4.1 enumerates one ImplMonitor per attached RandR output and skips
                // monitors with no attached outputs; any monitor with output_count != 1 can
                // diverge between discovery and capture.
                let mismatch = monitors.iter().any(|m| m.output_count != 1);
                let displays: Vec<DisplayInfo> = monitors.into_iter().map(|m| m.display).collect();
                (displays, mismatch)
            }
            None => (Vec::new(), false),
        };
        let randr_authoritative = !out.is_empty() && !has_output_mismatch;
        if out.is_empty()
            && let Some((w, h)) = root_fallback
            && w > 0
            && h > 0
        {
            out.push(DisplayInfo {
                id: 0,
                name: format!("Screen {screen_num}"),
                x: 0,
                y: 0,
                width: w,
                height: h,
                scale_factor,
                is_primary: true,
            });
        }
        ensure_primary_display(&mut out, true);
        let physical_sizes = out.iter().map(|d| (d.id, (d.width, d.height))).collect::<BTreeMap<_, _>>();
        // Enigo's X11 xdo backend hardcodes screen 0 for absolute pointer movement, so nonzero
        // X11 screens ($DISPLAY=:N.1), synthetic root fallbacks, overlapping-origin layouts, and
        // output-mismatched virtual RandR monitors are kept for inventory only.
        let geometry_authoritative = randr_authoritative && screen_num == 0 && has_distinct_origins(&out);
        DisplayDiscovery {
            displays: out,
            coordinate_space: DisplayCoordinateSpace::Physical,
            physical_sizes,
            geometry_authoritative,
            wayland_hidpi_geometry_authoritative: false,
        }
    }

    pub(crate) enum RandrFallback {
        MissingExtension,
        GetMonitors(x11rb::x11_utils::X11Error),
    }

    impl PartialEq for RandrFallback {
        fn eq(&self, other: &Self) -> bool {
            match (self, other) {
                (Self::MissingExtension, Self::MissingExtension) => true,
                (Self::GetMonitors(a), Self::GetMonitors(b)) => a.error_code == b.error_code,
                _ => false,
            }
        }
    }

    impl RandrFallback {
        pub(crate) fn warn(&self) {
            match self {
                Self::MissingExtension => {
                    tracing::warn!("X11 server does not advertise the RANDR extension; using root screen fallback")
                }
                Self::GetMonitors(err) => {
                    tracing::warn!("X11 RandR GetMonitors unsupported or errored ({err:?}); using root screen fallback")
                }
            }
        }
    }

    pub(crate) fn list_x11_displays_on_connection<C: Connection>(
        conn: &C,
        screen_num: usize,
    ) -> Result<DisplayDiscovery, PlatformError> {
        let mut fallback = None;
        let result = query_displays(conn, screen_num, &mut fallback);
        if let Some(reason) = fallback {
            reason.warn();
        }
        result
    }

    pub(crate) enum X11DisplayQueryError {
        NoScreen,
        Connection(ConnectionError),
    }

    pub(crate) fn query_displays<C: Connection>(
        conn: &C,
        screen_num: usize,
        fallback: &mut Option<RandrFallback>,
    ) -> Result<DisplayDiscovery, PlatformError> {
        query_displays_typed(conn, screen_num, fallback).map_err(|err| match err {
            X11DisplayQueryError::NoScreen => PlatformError::NoDisplay,
            X11DisplayQueryError::Connection(err) => {
                PlatformError::Capture(format!("X11 RandR GetMonitors failed: {err}"))
            }
        })
    }

    pub(crate) fn query_displays_typed<C: Connection>(
        conn: &C,
        screen_num: usize,
        fallback: &mut Option<RandrFallback>,
    ) -> Result<DisplayDiscovery, X11DisplayQueryError> {
        let screen = conn
            .setup()
            .roots
            .get(screen_num)
            .or_else(|| conn.setup().roots.first())
            .ok_or(X11DisplayQueryError::NoScreen)?;
        let root = screen.root;
        let scale_factor = read_xft_scale_factor(conn);

        let randr_monitors = match randr::get_monitors(conn, root, true) {
            Ok(cookie) => match cookie.reply() {
                Ok(reply) => {
                    let mut monitors = Vec::new();
                    for (idx, monitor) in reply.monitors.into_iter().enumerate() {
                        let width = u32::from(monitor.width);
                        let height = u32::from(monitor.height);
                        if width == 0 || height == 0 {
                            continue;
                        }
                        let output_count = monitor.outputs.len();
                        let output = monitor.outputs.first().copied();
                        let id = output.unwrap_or(monitor.name);
                        let name = resolve_x11_monitor_name(conn, output, monitor.name, idx);
                        monitors.push(X11RandrMonitor {
                            display: DisplayInfo {
                                id,
                                name,
                                x: i32::from(monitor.x),
                                y: i32::from(monitor.y),
                                width,
                                height,
                                scale_factor,
                                is_primary: monitor.primary,
                            },
                            output_count,
                        });
                    }
                    Some(monitors)
                }
                Err(ReplyError::ConnectionError(err)) => {
                    return Err(X11DisplayQueryError::Connection(err));
                }
                Err(ReplyError::X11Error(err)) => {
                    *fallback = Some(RandrFallback::GetMonitors(err));
                    None
                }
            },
            Err(ConnectionError::UnsupportedExtension) => {
                *fallback = Some(RandrFallback::MissingExtension);
                None
            }
            Err(err) => {
                return Err(X11DisplayQueryError::Connection(err));
            }
        };

        let root_fallback = Some((u32::from(screen.width_in_pixels), u32::from(screen.height_in_pixels)));
        Ok(assemble_x11_discovery(randr_monitors, root_fallback, screen_num, scale_factor))
    }

    pub(super) fn query_xwayland_layout<C: Connection>(
        conn: &C,
        screen_num: usize,
    ) -> Result<XwaylandLayout, NoXwaylandOutput> {
        fn failed(what: &str, err: impl std::fmt::Display) -> NoXwaylandOutput {
            NoXwaylandOutput::Query(format!("X11 {what} failed: {err}"))
        }
        let resources = |root| {
            randr::get_screen_resources_current(conn, root)
                .map_err(|e| failed("RandR GetScreenResourcesCurrent", e))?
                .reply()
                .map_err(|e| failed("RandR GetScreenResourcesCurrent", e))
        };
        if conn.extension_information("XWAYLAND").map_err(|e| failed("QueryExtension", e))?.is_none() {
            return Ok(XwaylandLayout { xwayland: false, crtcs: Vec::new() });
        }
        let root = conn.setup().roots.get(screen_num).ok_or(NoXwaylandOutput::Query("no such X11 screen".into()))?.root;
        let before = resources(root)?;
        let config = before.config_timestamp;
        let mut cookies = Vec::with_capacity(before.outputs.len());
        for &output in &before.outputs {
            let cookie = randr::get_output_info(conn, output, config).map_err(|e| failed("RandR GetOutputInfo", e))?;
            cookies.push((output, cookie));
        }
        let replies: Vec<_> = cookies.into_iter().map(|(output, cookie)| (output, cookie.reply())).collect();
        let mut names = BTreeMap::new();
        let mut active = std::collections::BTreeSet::new();
        for (output, info) in replies {
            let info = info.map_err(|e| failed("RandR GetOutputInfo", e))?;
            if info.status != randr::SetConfig::SUCCESS {
                return Err(NoXwaylandOutput::Changed);
            }
            if info.crtc != 0 && info.connection == randr::Connection::CONNECTED {
                active.insert(info.crtc);
            }
            names.insert(output, String::from_utf8_lossy(&info.name).into_owned());
        }
        let mut cookies = Vec::with_capacity(active.len());
        for &crtc in &active {
            cookies.push(randr::get_crtc_info(conn, crtc, config).map_err(|e| failed("RandR GetCrtcInfo", e))?);
        }
        let replies: Vec<_> = cookies.into_iter().map(|cookie| cookie.reply()).collect();
        let mut crtcs = Vec::with_capacity(replies.len());
        for info in replies {
            let info = info.map_err(|e| failed("RandR GetCrtcInfo", e))?;
            if info.status != randr::SetConfig::SUCCESS {
                return Err(NoXwaylandOutput::Changed);
            }
            if info.width == 0 || info.height == 0 {
                continue;
            }
            let outputs = info.outputs.iter().map(|id| (*id, names.get(id).cloned().unwrap_or_default())).collect();
            let rect = OutputRect {
                x: i32::from(info.x),
                y: i32::from(info.y),
                width: u32::from(info.width),
                height: u32::from(info.height),
            };
            crtcs.push(XwaylandCrtc { outputs, rect });
        }
        let after = resources(root)?;
        if (after.timestamp, after.config_timestamp) != (before.timestamp, before.config_timestamp) {
            return Err(NoXwaylandOutput::Changed);
        }
        Ok(XwaylandLayout { xwayland: true, crtcs })
    }
}

#[cfg(target_os = "linux")]
mod wayland {
    use std::collections::{BTreeMap, BTreeSet};
    use std::io;
    use std::os::fd::{AsFd, AsRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::PathBuf;
    use std::sync::Mutex;
    use std::time::Instant;

    use wayland_client::backend::WaylandError;
    use wayland_client::protocol::wl_callback::{self, WlCallback};
    use wayland_client::protocol::wl_output::{self, WlOutput};
    use wayland_client::protocol::wl_registry::{self, WlRegistry};
    use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
    use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_manager_v1::ZxdgOutputManagerV1;
    use wayland_protocols::xdg::xdg_output::zv1::client::zxdg_output_v1::{self, ZxdgOutputV1};

    use super::net_deadline::{UnixTarget, connect_unix_with_deadline, poll_fd_io};
    use super::{RawWaylandOutput, WaylandOutputs};
    use crate::PlatformError;

    const MAX_TOPOLOGY_RETRIES: usize = 2;

    struct InheritedWaylandSession {
        conn: Connection,
        queue: EventQueue<WaylandState>,
        registry: WlRegistry,
        state: WaylandState,
        next_sync_seq: u64,
    }

    /// Retains a single adopted `WAYLAND_SOCKET` session (connection + registry) under a mutex so
    /// concurrent probes cannot race on FD ownership and repeated probes reuse one `wl_registry`
    /// without accumulating compositor objects.
    static INHERITED_WAYLAND_SESSION: Mutex<Option<InheritedWaylandSession>> = Mutex::new(None);

    pub(super) fn has_inherited_connection() -> bool {
        INHERITED_WAYLAND_SESSION.lock().ok().is_some_and(|guard| guard.is_some())
    }

    pub(super) fn inherited_connection() -> Option<Connection> {
        INHERITED_WAYLAND_SESSION.lock().ok()?.as_ref().map(|session| session.conn.clone())
    }

    #[derive(Default)]
    pub(super) struct WaylandState {
        pub(super) live_outputs: BTreeMap<u32, u32>,
        pub(super) xdg_manager_global: Option<(u32, u32)>,
        pub(super) outputs: BTreeMap<u32, RawWaylandOutput>,
        globals: BTreeMap<u32, String>,
        completed_sync: Option<u64>,
    }

    impl WaylandState {
        pub(super) fn remove_global(&mut self, name: u32) {
            self.globals.remove(&name);
            self.live_outputs.remove(&name);
            self.outputs.remove(&name);
            if self.xdg_manager_global.is_some_and(|(id, _)| id == name) {
                self.xdg_manager_global = None;
            }
        }

        pub(super) fn has_unbound_live_outputs(&self, bound_ids: &BTreeSet<u32>) -> bool {
            self.live_outputs.keys().any(|id| !bound_ids.contains(id))
        }

        pub(super) fn take_active_outputs(&mut self) -> Vec<RawWaylandOutput> {
            let live = &self.live_outputs;
            std::mem::take(&mut self.outputs)
                .into_iter()
                .filter(|(id, _)| live.contains_key(id))
                .map(|(_, raw)| raw)
                .collect()
        }
    }

    impl Dispatch<WlRegistry, ()> for WaylandState {
        fn event(
            state: &mut Self,
            _: &WlRegistry,
            event: wl_registry::Event,
            _: &(),
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            match event {
                wl_registry::Event::Global { name, interface, version } => {
                    if version == 0 {
                        return;
                    }
                    state.globals.insert(name, interface.clone());
                    if interface == WlOutput::interface().name {
                        state.live_outputs.insert(name, version.min(4));
                    } else if interface == ZxdgOutputManagerV1::interface().name {
                        state.xdg_manager_global = Some((name, version.min(3)));
                    }
                }
                wl_registry::Event::GlobalRemove { name } => {
                    state.remove_global(name);
                }
                _ => {}
            }
        }
    }

    impl Dispatch<WlCallback, u64> for WaylandState {
        fn event(
            state: &mut Self,
            _: &WlCallback,
            event: wl_callback::Event,
            seq: &u64,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if matches!(event, wl_callback::Event::Done { .. }) {
                state.completed_sync = Some(*seq);
            }
        }
    }

    delegate_noop!(WaylandState: ZxdgOutputManagerV1);

    impl Dispatch<WlOutput, u32> for WaylandState {
        fn event(
            state: &mut Self,
            _: &WlOutput,
            event: wl_output::Event,
            global_id: &u32,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if !state.live_outputs.contains_key(global_id) {
                return;
            }
            let entry = state.outputs.entry(*global_id).or_insert_with(|| RawWaylandOutput::new(*global_id));
            match event {
                wl_output::Event::Geometry { x, y, make, model, transform, .. } => {
                    entry.wl_x = x;
                    entry.wl_y = y;
                    entry.make = make;
                    entry.model = model;
                    entry.transform_swaps_axes = matches!(
                        transform,
                        WEnum::Value(
                            wl_output::Transform::_90
                                | wl_output::Transform::_270
                                | wl_output::Transform::Flipped90
                                | wl_output::Transform::Flipped270
                        )
                    );
                }
                wl_output::Event::Mode { flags, width, height, .. } => {
                    if width > 0 && height > 0 {
                        let dims = (width as u32, height as u32);
                        if matches!(flags, WEnum::Value(mode) if mode.contains(wl_output::Mode::Current)) {
                            entry.current_mode = Some(dims);
                        } else if entry.fallback_mode.is_none() {
                            entry.fallback_mode = Some(dims);
                        }
                    }
                }
                wl_output::Event::Scale { factor } => {
                    if factor > 0 {
                        entry.wl_scale = Some(factor);
                    }
                }
                wl_output::Event::Name { name } => {
                    entry.wl_name = Some(name);
                }
                wl_output::Event::Description { description } => {
                    entry.wl_description = Some(description);
                }
                wl_output::Event::Done => {}
                _ => {}
            }
        }
    }

    impl Dispatch<ZxdgOutputV1, u32> for WaylandState {
        fn event(
            state: &mut Self,
            _: &ZxdgOutputV1,
            event: zxdg_output_v1::Event,
            global_id: &u32,
            _: &Connection,
            _: &QueueHandle<Self>,
        ) {
            if !state.live_outputs.contains_key(global_id) {
                return;
            }
            let entry = state.outputs.entry(*global_id).or_insert_with(|| RawWaylandOutput::new(*global_id));
            match event {
                zxdg_output_v1::Event::LogicalPosition { x, y } => {
                    entry.xdg_position = Some((x, y));
                }
                zxdg_output_v1::Event::LogicalSize { width, height } => {
                    if width > 0 && height > 0 {
                        entry.xdg_size = Some((width as u32, height as u32));
                    }
                }
                zxdg_output_v1::Event::Name { name } => {
                    entry.xdg_name = Some(name);
                }
                zxdg_output_v1::Event::Description { description } => {
                    entry.xdg_description = Some(description);
                }
                zxdg_output_v1::Event::Done => {}
                _ => {}
            }
        }
    }

    fn poll_wayland_fd(raw_fd: i32, events: i16, deadline: Instant, stage: &str) -> Result<(), PlatformError> {
        poll_fd_io(raw_fd, events, deadline).map_err(|err| {
            if err.kind() == io::ErrorKind::TimedOut {
                PlatformError::Capture(format!("timed out waiting for Wayland compositor during {stage}"))
            } else {
                PlatformError::Capture(format!("Wayland poll failed during {stage}: {err}"))
            }
        })
    }

    fn flush_with_deadline(
        conn: &Connection,
        queue: &EventQueue<WaylandState>,
        deadline: Instant,
        stage: &str,
    ) -> Result<(), PlatformError> {
        loop {
            match queue.flush() {
                Ok(()) => return Ok(()),
                Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {
                    poll_wayland_fd(conn.as_fd().as_raw_fd(), libc::POLLOUT, deadline, stage)?;
                }
                Err(err) => {
                    return Err(PlatformError::Capture(format!("Wayland flush failed during {stage}: {err}")));
                }
            }
        }
    }

    fn roundtrip_with_deadline(
        conn: &Connection,
        queue: &mut EventQueue<WaylandState>,
        state: &mut WaylandState,
        seq: u64,
        deadline: Instant,
        stage: &str,
    ) -> Result<(), PlatformError> {
        let qh = queue.handle();
        let _callback = conn.display().sync(&qh, seq);
        state.completed_sync = None;

        while state.completed_sync != Some(seq) {
            queue
                .dispatch_pending(state)
                .map_err(|e| PlatformError::Capture(format!("Wayland dispatch failed during {stage}: {e}")))?;
            if state.completed_sync == Some(seq) {
                break;
            }
            flush_with_deadline(conn, queue, deadline, stage)?;

            if let Some(guard) = queue.prepare_read() {
                let fd = guard.connection_fd().as_raw_fd();
                if let Err(err) = poll_wayland_fd(fd, libc::POLLIN, deadline, stage) {
                    drop(guard);
                    return Err(err);
                }
                match guard.read() {
                    Ok(_) => {}
                    Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {}
                    Err(err) => {
                        return Err(PlatformError::Capture(format!("Wayland read failed during {stage}: {err}")));
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn connect_wayland_display_with_deadline(deadline: Instant) -> Result<Connection, PlatformError> {
        let display_name =
            std::env::var_os("WAYLAND_DISPLAY").filter(|v| !v.is_empty()).unwrap_or_else(|| "wayland-0".into());
        let display_path = PathBuf::from(&display_name);
        let socket_path = if display_path.is_absolute() {
            display_path
        } else {
            let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
                .filter(|v| !v.is_empty())
                .ok_or_else(|| PlatformError::Capture("XDG_RUNTIME_DIR is not set for Wayland connection".into()))?;
            PathBuf::from(runtime_dir).join(display_path)
        };

        let stream = connect_unix_with_deadline(UnixTarget::Path(socket_path.as_os_str().as_bytes()), deadline)
            .map_err(|e| {
                if e.kind() == io::ErrorKind::TimedOut {
                    PlatformError::Capture("timed out connecting to Wayland display socket".into())
                } else {
                    PlatformError::Capture(format!("failed to connect to Wayland display: {e}"))
                }
            })?;
        Connection::from_socket(stream)
            .map_err(|e| PlatformError::Capture(format!("failed to initialize Wayland connection: {e}")))
    }

    fn probe_registry_with_deadline(
        conn: &Connection,
        queue: &mut EventQueue<WaylandState>,
        registry: &WlRegistry,
        state: &mut WaylandState,
        sync_seq: &mut u64,
        deadline: Instant,
    ) -> Result<WaylandOutputs, PlatformError> {
        let qh = queue.handle();
        state.outputs.clear();

        *sync_seq += 1;
        roundtrip_with_deadline(conn, queue, state, *sync_seq, deadline, "registry synchronization")?;

        let mut bound_ids = BTreeSet::new();
        let mut bound_outputs: Vec<(u32, WlOutput)> = Vec::new();
        let mut xdg_manager: Option<ZxdgOutputManagerV1> = None;
        let mut xdg_outputs: Vec<ZxdgOutputV1> = Vec::new();

        for _attempt in 0..=MAX_TOPOLOGY_RETRIES {
            if xdg_manager.is_none()
                && let Some((name, version)) = state.xdg_manager_global
            {
                xdg_manager = Some(registry.bind::<ZxdgOutputManagerV1, _, _>(name, version, &qh, ()));
            }

            let pending: Vec<(u32, u32)> = state
                .live_outputs
                .iter()
                .filter(|&(id, _)| !bound_ids.contains(id))
                .map(|(&id, &version)| (id, version))
                .collect();

            if pending.is_empty() {
                break;
            }

            for (global_id, version) in pending {
                let output: WlOutput = registry.bind(global_id, version, &qh, global_id);
                state.outputs.entry(global_id).or_insert_with(|| RawWaylandOutput::new(global_id));
                if let Some(manager) = &xdg_manager {
                    xdg_outputs.push(manager.get_xdg_output(&output, &qh, global_id));
                }
                bound_ids.insert(global_id);
                bound_outputs.push((global_id, output));
            }

            *sync_seq += 1;
            roundtrip_with_deadline(conn, queue, state, *sync_seq, deadline, "output enumeration")?;
        }

        let has_unbound_live_outputs = state.has_unbound_live_outputs(&bound_ids);
        let active_raw = state.take_active_outputs();

        for xdg in xdg_outputs {
            xdg.destroy();
        }
        if let Some(manager) = xdg_manager {
            manager.destroy();
        }
        for (_, output) in bound_outputs {
            if output.version() >= 3 {
                output.release();
            }
        }
        let _ = conn.flush();

        Ok(WaylandOutputs { raw: active_raw, has_unbound_live_outputs })
    }

    /// Match wayland-client's precedence: WAYLAND_SOCKET (or an already-adopted inherited
    /// session) takes precedence over WAYLAND_DISPLAY, serialized under one mutex so concurrent
    /// callers never double-adopt the raw FD and repeated probes reuse one wl_registry.
    fn inherited_session() -> Result<std::sync::MutexGuard<'static, Option<InheritedWaylandSession>>, PlatformError> {
        let mut guard = INHERITED_WAYLAND_SESSION
            .lock()
            .map_err(|_| PlatformError::Capture("inherited Wayland session lock poisoned".into()))?;
        if guard.is_none() && std::env::var_os("WAYLAND_SOCKET").is_some_and(|v| !v.is_empty()) {
            let conn = Connection::connect_to_env()
                .map_err(|e| PlatformError::Capture(format!("failed to connect via WAYLAND_SOCKET: {e}")))?;
            let queue = conn.new_event_queue::<WaylandState>();
            let registry = conn.display().get_registry(&queue.handle(), ());
            *guard = Some(InheritedWaylandSession {
                conn,
                queue,
                registry,
                state: WaylandState::default(),
                next_sync_seq: 0,
            });
        }
        Ok(guard)
    }

    /// The interfaces the compositor advertises, read without binding any of them.
    pub(super) fn advertised_interfaces(deadline: Instant) -> Result<BTreeSet<String>, PlatformError> {
        let mut guard = inherited_session()?;
        if let Some(session) = guard.as_mut() {
            session.next_sync_seq += 1;
            let seq = session.next_sync_seq;
            roundtrip_with_deadline(
                &session.conn,
                &mut session.queue,
                &mut session.state,
                seq,
                deadline,
                "registry read",
            )?;
            return Ok(session.state.globals.values().cloned().collect());
        }
        drop(guard);
        advertised_interfaces_on(connect_wayland_display_with_deadline(deadline)?, deadline)
    }

    pub(super) fn advertised_interfaces_on(
        conn: Connection,
        deadline: Instant,
    ) -> Result<BTreeSet<String>, PlatformError> {
        let mut queue = conn.new_event_queue::<WaylandState>();
        let _registry = conn.display().get_registry(&queue.handle(), ());
        let mut state = WaylandState::default();
        roundtrip_with_deadline(&conn, &mut queue, &mut state, 1, deadline, "registry read")?;
        Ok(state.globals.into_values().collect())
    }

    pub(super) fn list_wayland_displays(deadline: Instant) -> Result<(WaylandOutputs, bool), PlatformError> {
        let mut guard = inherited_session()?;
        if let Some(session) = guard.as_mut() {
            let discovery = probe_registry_with_deadline(
                &session.conn,
                &mut session.queue,
                &session.registry,
                &mut session.state,
                &mut session.next_sync_seq,
                deadline,
            )?;
            return Ok((discovery, true));
        }
        drop(guard);

        let conn = connect_wayland_display_with_deadline(deadline)?;
        let discovery = list_wayland_displays_from_connection(conn, deadline)?;
        Ok((discovery, false))
    }

    pub(super) fn list_compositor_outputs(
        deadline: Instant,
    ) -> Result<(WaylandOutputs, Option<libc::pid_t>), PlatformError> {
        let conn = connect_wayland_display_with_deadline(deadline)?;
        let compositor = super::socket_peer(conn.as_fd());
        Ok((list_wayland_displays_from_connection(conn, deadline)?, compositor))
    }

    pub(super) fn list_wayland_displays_from_connection(
        conn: Connection,
        deadline: Instant,
    ) -> Result<WaylandOutputs, PlatformError> {
        let mut queue = conn.new_event_queue::<WaylandState>();
        let registry = conn.display().get_registry(&queue.handle(), ());
        let mut state = WaylandState::default();
        let mut sync_seq = 0u64;
        probe_registry_with_deadline(&conn, &mut queue, &registry, &mut state, &mut sync_seq, deadline)
    }
}

#[cfg(test)]
fn gnome_output() -> RawWaylandOutput {
    RawWaylandOutput {
        id: 7,
        wl_name: Some("HDMI-2".into()),
        wl_scale: Some(2),
        xdg_position: Some((0, 0)),
        xdg_size: Some((3072, 1728)),
        current_mode: Some((3840, 2160)),
        ..Default::default()
    }
}

#[cfg(test)]
fn gnome_randr() -> DisplayDiscovery {
    DisplayDiscovery::with_authority(
        vec![DisplayInfo {
            id: 10,
            name: "HDMI-2".into(),
            x: 0,
            y: 0,
            width: 6144,
            height: 3456,
            scale_factor: 1.0,
            is_primary: true,
        }],
        DisplayCoordinateSpace::Physical,
        true,
    )
}

#[cfg(test)]
pub(crate) fn gnome_fractional_discovery() -> DisplayDiscovery {
    let outputs = WaylandOutputs { raw: vec![gnome_output()], has_unbound_live_outputs: false };
    let (mut discovery, scale) = outputs.assemble();
    reconcile_xwayland_alignment(&mut discovery, Ok(gnome_randr()), scale);
    discovery
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn count_display_warnings(test: impl FnOnce(&dyn Fn() -> usize)) {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tracing::{Event, Level, Metadata, Subscriber, span};

    #[derive(Default)]
    struct Counter(AtomicUsize);

    impl Subscriber for Counter {
        fn enabled(&self, meta: &Metadata<'_>) -> bool {
            *meta.level() == Level::WARN && meta.target().starts_with(module_path!())
        }
        fn event(&self, _: &Event<'_>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
        fn new_span(&self, _: &span::Attributes<'_>) -> span::Id {
            span::Id::from_u64(1)
        }
        fn record(&self, _: &span::Id, _: &span::Record<'_>) {}
        fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
        fn enter(&self, _: &span::Id) {}
        fn exit(&self, _: &span::Id) {}
    }

    let count = Arc::new(Counter::default());
    tracing::subscriber::with_default(count.clone(), || test(&|| count.0.load(Ordering::Relaxed)));
}

#[cfg(all(test, target_os = "linux"))]
pub(crate) fn discover_gnome(
    warnings: &mut DisplayWarnings,
    id: u32,
    complete: bool,
    x11_width: u32,
) -> Result<DisplayDiscovery, PlatformError> {
    let raw = vec![RawWaylandOutput { id, ..gnome_output() }];
    let outputs = WaylandOutputs { raw, has_unbound_live_outputs: !complete };
    let mut x11 = gnome_randr();
    x11.displays[0].width = x11_width;
    if x11_width == 3072 {
        x11.displays[0].height = 1728;
    }
    warnings.observe(|sample| discover_wayland(Ok((outputs, false)), true, |_| Ok(x11), sample))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_display(x: i32, y: i32, width: u32, height: u32, scale_factor: f32) -> DisplayInfo {
        DisplayInfo { id: 0, name: "Main".into(), x, y, width, height, scale_factor, is_primary: true }
    }

    #[test]
    fn resolves_pixel_and_normalized_coords() {
        let d = sample_display(100, 50, 1920, 1080, 1.0);
        assert_eq!(d.resolve_point(0.5, 0.5, Some(true)), (1060, 590));
        assert_eq!(d.resolve_point(200.0, 300.0, Some(false)), (300, 350));
    }

    #[test]
    fn clamps_normalized_upper_boundary_inside_display() {
        let primary = sample_display(0, 0, 1920, 1080, 1.0);
        assert_eq!(primary.resolve_point(0.0, 0.0, Some(true)), (0, 0));
        assert_eq!(primary.resolve_point(1.0, 1.0, Some(true)), (1919, 1079));
        assert_eq!(primary.resolve_point(1.5, 2.0, Some(true)), (1919, 1079));
        assert_eq!(primary.resolve_point(-0.5, -1.0, Some(true)), (0, 0));
    }

    #[test]
    fn resolves_negative_and_positive_multi_monitor_offsets() {
        let left = sample_display(-1920, 0, 1920, 1080, 1.0);
        assert_eq!(left.resolve_point(0.0, 0.0, Some(true)), (-1920, 0));
        assert_eq!(left.resolve_point(0.5, 0.5, Some(true)), (-960, 540));
        // 1.0 stays on the left monitor (-1) instead of spilling onto x=0 of the right monitor.
        assert_eq!(left.resolve_point(1.0, 1.0, Some(true)), (-1, 1079));
        assert_eq!(left.resolve_point(100.0, 200.0, Some(false)), (-1820, 200));
        assert_eq!(left.resolve_point(-25.0, -10.0, Some(false)), (-1920, 0));

        let right_above = sample_display(1280, -720, 1280, 720, 2.0);
        assert_eq!(right_above.resolve_point(0.5, 0.5, None), (1920, -360));
        assert_eq!(right_above.resolve_point(640.0, 360.0, None), (1920, -360));
        assert_eq!(right_above.resolve_point(1.0, 1.0, Some(true)), (2559, -1));
    }

    #[test]
    fn handles_zero_size_and_extreme_or_non_finite_coords_without_panic() {
        let zero = sample_display(-320, 240, 0, 0, 1.0);
        assert_eq!(zero.resolve_point(0.5, 0.5, Some(true)), (-320, 240));
        assert_eq!(zero.resolve_point(100.0, 100.0, Some(false)), (-320, 240));
        assert_eq!(zero.resolve_frame_point(50.0, 50.0, 1280, 720), (-320, 240));
        assert_eq!(zero.physical_size(), (0, 0));
        assert_eq!(zero.scale_for_frame(1280, 720), (1.0, 1.0));

        let d = sample_display(100, 50, 1280, 720, 2.0);
        assert_eq!(d.resolve_point(f64::NAN, f64::NAN, Some(true)), (100, 50));
        assert_eq!(d.resolve_point(f64::NAN, 0.5, Some(true)), (100, 410));
        assert_eq!(d.resolve_point(f64::INFINITY, f64::NEG_INFINITY, Some(true)), (1379, 50));
        assert_eq!(d.resolve_point(f64::INFINITY, f64::NEG_INFINITY, Some(false)), (1379, 50));
        assert_eq!(d.resolve_point(f64::NAN, f64::INFINITY, None), (100, 769));

        // Clamping happens in i64 after adding the origin, so negative origins + large extents stay exact.
        let full_span = sample_display(i32::MIN, i32::MIN, u32::MAX, u32::MAX, 1.0);
        assert_eq!(full_span.resolve_point(1.0, 1.0, Some(true)), (i32::MAX - 1, i32::MAX - 1));
        assert_eq!(
            full_span.resolve_frame_point(f64::from(u32::MAX), f64::from(u32::MAX), u32::MAX, u32::MAX),
            (i32::MAX - 1, i32::MAX - 1)
        );

        // Positive overflow clamps cleanly to i32::MAX.
        let far = sample_display(i32::MAX - 10, i32::MIN, 1920, 1080, 1.0);
        assert_eq!(far.resolve_point(1.0, 0.0, Some(true)), (i32::MAX, i32::MIN));
    }

    #[test]
    fn maps_picture_pixels_onto_the_display_under_them() {
        let picture = PictureSize { width: 1280, height: 720 };
        let gnome = sample_display(0, 0, 3072, 1728, 1.25);
        assert_eq!(gnome.picture_point(640.0, 360.0, picture), (0.5, 0.5));
        let (x, y) = gnome.picture_point(165.0, 77.0, picture);
        assert_eq!(gnome.resolve_point(x, y, None), (396, 185));
        assert_eq!(gnome.picture_point(1280.0, 720.0, picture), (1.0, 1.0));
        assert_eq!(gnome.picture_point(0.25, 1.0, picture), (0.25, 1.0));
        assert_eq!(gnome.picture_point(1300.0, -10.0, picture), (3120.0, -24.0));
        assert_eq!(gnome.picture_offset(10.0, -20.0, picture), (24.0, -48.0));
        assert_eq!(gnome.picture_point(f64::INFINITY, 5.0, picture), (f64::INFINITY, 5.0));
        assert!(gnome.picture_point(f64::NAN, 5.0, picture).0.is_nan());
        assert_eq!(gnome.picture_point(100.0, 200.0, PictureSize { width: 0, height: 720 }), (100.0, 200.0));
    }

    #[test]
    fn reconciles_hidpi_integer_fractional_and_downscaled_frame_coords() {
        assert_eq!(DisplayCoordinateSpace::for_display_server(DisplayServer::Wayland), DisplayCoordinateSpace::Logical);
        assert_eq!(DisplayCoordinateSpace::for_display_server(DisplayServer::MacOS), DisplayCoordinateSpace::Logical);
        assert_eq!(DisplayCoordinateSpace::for_display_server(DisplayServer::X11), DisplayCoordinateSpace::Physical);
        assert_eq!(
            DisplayCoordinateSpace::for_display_server(DisplayServer::Windows),
            DisplayCoordinateSpace::Physical
        );

        let hidpi_2x = sample_display(1280, 0, 1280, 720, 2.0);
        assert_eq!(hidpi_2x.logical_size_in(DisplayCoordinateSpace::Logical), (1280, 720));
        assert_eq!(hidpi_2x.physical_size_in(DisplayCoordinateSpace::Logical), (2560, 1440));
        assert_eq!(hidpi_2x.scale_for_frame(2560, 1440), (2.0, 2.0));
        assert_eq!(hidpi_2x.resolve_frame_point(1280.0, 720.0, 2560, 1440), (1920, 360));
        assert_eq!(hidpi_2x.resolve_frame_point(400.0, 300.0, 2560, 1440), (1480, 150));
        assert_eq!(hidpi_2x.resolve_frame_point(2559.0, 1439.0, 2560, 1440), (2559, 719));
        assert_eq!(hidpi_2x.resolve_frame_point(f64::NAN, f64::INFINITY, 2560, 1440), (1280, 719));
        assert_eq!(hidpi_2x.resolve_frame_point(100.0, 100.0, 0, 0), (1280, 0));

        // X11 (XRandR/XTest) and Windows populate physical root pixels directly: 3840x2160 @ 2x
        // maps normalized center (0.5, 0.5) AND logical center (960, 540) to (1920, 1080).
        let x11_hidpi = sample_display(0, 0, 3840, 2160, 2.0);
        assert_eq!(x11_hidpi.resolve_point(0.5, 0.5, Some(true)), (1920, 1080));
        let x11_discovery = DisplayDiscovery {
            displays: vec![x11_hidpi.clone()],
            coordinate_space: DisplayCoordinateSpace::Physical,
            physical_sizes: BTreeMap::from([(0, (3840, 2160))]),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        };
        assert_eq!(x11_discovery.physical_size(&x11_hidpi), (3840, 2160));
        assert_eq!(x11_discovery.logical_size(&x11_hidpi), (1920, 1080));
        assert_eq!(x11_discovery.resolve_logical_point(&x11_hidpi, 960.0, 540.0), (1920, 1080));

        let win_hidpi = sample_display(0, 0, 2560, 1440, 1.5);
        assert_eq!(win_hidpi.physical_size_in(DisplayCoordinateSpace::Physical), (2560, 1440));
        assert_eq!(win_hidpi.logical_size_in(DisplayCoordinateSpace::Physical), (1707, 960));

        // Fractional 1.5x display (physical 3840x2160, logical 2560x1440) downscaled to 1280x720.
        let hidpi_frac = sample_display(-2560, 0, 2560, 1440, 1.5);
        assert_eq!(hidpi_frac.physical_size_in(DisplayCoordinateSpace::Logical), (3840, 2160));
        assert_eq!(hidpi_frac.scale_for_frame(1280, 720), (0.5, 0.5));
        assert_eq!(hidpi_frac.resolve_frame_point(640.0, 360.0, 1280, 720), (-1280, 720));
        assert_eq!(hidpi_frac.resolve_point(0.5, 0.5, Some(true)), (-1280, 720));

        // Invalid scale factors sanitize to 1.0.
        for bad in [0.0, -2.0, f32::NAN, f32::INFINITY] {
            let d = sample_display(0, 0, 1280, 720, bad);
            assert_eq!(d.effective_scale_factor(), 1.0);
            assert_eq!(d.physical_size_in(DisplayCoordinateSpace::Logical), (1280, 720));
            assert_eq!(d.logical_size_in(DisplayCoordinateSpace::Physical), (1280, 720));
        }
    }

    #[test]
    fn assembles_wayland_outputs_preserving_exact_physical_modes_and_rotation() {
        let mut right_hidpi = RawWaylandOutput::new(7);
        right_hidpi.wl_name = Some("HEADLESS-2".into());
        right_hidpi.current_mode = Some((2560, 1440));
        right_hidpi.wl_scale = Some(2);
        right_hidpi.xdg_position = Some((1280, 0));
        right_hidpi.xdg_size = Some((1280, 720));

        // Fractional mode where averaged scale reconstruction would round 1093 * 1.250... to 1367.
        let mut fractional_exact = RawWaylandOutput::new(3);
        fractional_exact.xdg_name = Some("HEADLESS-1".into());
        fractional_exact.current_mode = Some((1366, 768));
        fractional_exact.wl_scale = Some(2);
        fractional_exact.xdg_position = Some((0, 0));
        fractional_exact.xdg_size = Some((1093, 614));

        let mut rotated = RawWaylandOutput::new(9);
        rotated.wl_name = Some("DP-3".into());
        rotated.current_mode = Some((2560, 1440));
        rotated.transform_swaps_axes = true;
        rotated.wl_scale = Some(2);
        rotated.xdg_position = Some((-720, 0));
        rotated.xdg_size = Some((720, 1280));

        let discovery = assemble_wayland_displays([right_hidpi, rotated, fractional_exact], false);
        assert_eq!(discovery.coordinate_space, DisplayCoordinateSpace::Logical);
        assert!(discovery.geometry_authoritative);
        assert!(discovery.has_authoritative_layout());
        assert_eq!(discovery.primary_for_input().unwrap().name, "HEADLESS-1");

        let displays = &discovery.displays;
        assert_eq!(displays.len(), 3);

        // Exact mode 1366x768 is preserved without fractional rounding drift.
        assert_eq!(displays[0].id, 3);
        assert_eq!(displays[0].name, "HEADLESS-1");
        assert_eq!((displays[0].width, displays[0].height), (1093, 614));
        assert_eq!(discovery.physical_size(&displays[0]), (1366, 768));
        assert!(displays[0].is_primary);

        assert_eq!(displays[1].id, 7);
        assert_eq!(displays[1].name, "HEADLESS-2");
        assert_eq!((displays[1].x, displays[1].y), (1280, 0));
        assert_eq!((displays[1].width, displays[1].height), (1280, 720));
        assert_eq!(discovery.physical_size(&displays[1]), (2560, 1440));
        assert_eq!(displays[1].scale_factor, 2.0);
        assert!(!displays[1].is_primary);

        assert_eq!(displays[2].id, 9);
        assert_eq!(displays[2].name, "DP-3");
        assert_eq!((displays[2].x, displays[2].y), (-720, 0));
        assert_eq!((displays[2].width, displays[2].height), (720, 1280));
        assert_eq!(discovery.physical_size(&displays[2]), (1440, 2560));
        assert_eq!(displays[2].scale_factor, 2.0);
        assert!(!displays[2].is_primary);
    }

    #[test]
    fn falls_back_for_inventory_while_refusing_incomplete_or_estimated_wayland_geometry_for_input() {
        let mut rotated = RawWaylandOutput::new(4);
        rotated.wl_x = 1280;
        rotated.wl_y = 0;
        rotated.current_mode = Some((2560, 1440));
        rotated.transform_swaps_axes = true;
        rotated.wl_scale = Some(2);
        rotated.make = "Acme".into();
        rotated.model = "Panel 4K".into();

        let mut fallback_only_mode = RawWaylandOutput::new(2);
        fallback_only_mode.wl_x = 0;
        fallback_only_mode.wl_y = 0;
        fallback_only_mode.fallback_mode = Some((1920, 1080));

        let inactive = RawWaylandOutput::new(10);

        let discovery = assemble_wayland_displays([rotated, inactive.clone(), fallback_only_mode.clone()], false);
        assert!(!discovery.geometry_authoritative);
        assert!(!discovery.has_authoritative_layout());
        assert!(discovery.primary_for_input().is_err());

        let displays = &discovery.displays;
        assert_eq!(displays.len(), 2);
        assert_eq!(displays[0].id, 2);
        assert_eq!(displays[0].name, "Wayland-2");
        assert_eq!((displays[0].x, displays[0].y), (0, 0));
        assert_eq!((displays[0].width, displays[0].height), (1920, 1080));
        assert_eq!(displays[0].scale_factor, 1.0);
        assert!(displays[0].is_primary);

        assert_eq!(displays[1].id, 4);
        assert_eq!(displays[1].name, "Acme Panel 4K");
        assert_eq!((displays[1].x, displays[1].y), (1280, 0));
        assert_eq!((displays[1].width, displays[1].height), (720, 1280));
        assert_eq!(displays[1].scale_factor, 2.0);
        assert!(!displays[1].is_primary);

        // Even a lone output built from fallback_mode or without xdg-output is inventory-only.
        let lone_estimated = assemble_wayland_displays([fallback_only_mode], false);
        assert_eq!(lone_estimated.displays.len(), 1);
        assert!(!lone_estimated.geometry_authoritative);
        assert!(lone_estimated.primary_for_input().is_err());

        // One valid output + one unconvertible live bound output collapses to 1 display but is NOT authoritative.
        let mut valid_lone = RawWaylandOutput::new(1);
        valid_lone.wl_name = Some("HEADLESS-1".into());
        valid_lone.current_mode = Some((1280, 720));
        valid_lone.xdg_position = Some((0, 0));
        valid_lone.xdg_size = Some((1280, 720));
        let collapsed = assemble_wayland_displays([valid_lone.clone(), inactive], false);
        assert_eq!(collapsed.displays.len(), 1);
        assert!(!collapsed.geometry_authoritative);
        assert!(collapsed.primary_for_input().is_err());

        // Single complete output with current_mode + xdg-output IS authoritative unless unbound outputs remain.
        let complete = assemble_wayland_displays([valid_lone.clone()], false);
        assert!(complete.geometry_authoritative);
        assert_eq!(complete.primary_for_input().unwrap().name, "HEADLESS-1");

        let incomplete = assemble_wayland_displays([valid_lone], true);
        assert!(!incomplete.geometry_authoritative);
        assert!(incomplete.primary_for_input().is_err());
    }

    #[test]
    fn fractional_xwayland_allows_only_native_portal_input() {
        use crate::InputBackendKind::*;
        let discovery = gnome_fractional_discovery();
        let primary = discovery.primary_for_input_backend(LinuxWaylandPortal).unwrap();
        assert_eq!(primary.name, "HDMI-2");
        assert_eq!(discovery.logical_size(&primary), (3072, 1728));
        assert_eq!(discovery.physical_size(&primary), (3840, 2160));
        assert_eq!(primary.scale_factor, 1.25);
        assert!(discovery.primary_for_input().is_err());
        for backend in [Enigo, LinuxPerfuncted, LinuxYdotool] {
            assert!(discovery.primary_for_input_backend(backend).is_err());
        }

        let mut unscaled = gnome_output();
        unscaled.xdg_size = unscaled.current_mode;
        unscaled.wl_scale = Some(1);
        let mut x11 = gnome_randr();
        x11.displays[0].width = 3840;
        x11.displays[0].height = 2160;
        let mut discovery = assemble_wayland_displays([unscaled], false);
        assert_eq!(reconcile_xwayland_alignment(&mut discovery, Ok(x11), Some(1)), None);
        let primary = discovery.primary_for_input().unwrap();
        for backend in [LinuxWaylandPortal, Enigo, LinuxPerfuncted, LinuxYdotool] {
            assert_eq!(discovery.primary_for_input_backend(backend).unwrap(), primary);
        }
    }

    #[test]
    fn fractional_alignment_rejects_incomplete_ambiguous_and_unrelated_outputs() {
        let reject = |raw, has_unbound_live_outputs, x11| {
            let (mut discovery, scale) = WaylandOutputs { raw, has_unbound_live_outputs }.assemble();
            reconcile_xwayland_alignment(&mut discovery, Ok(x11), scale);
            assert!(discovery.primary_for_input_backend(crate::InputBackendKind::LinuxWaylandPortal).is_err());
        };
        for output in [
            RawWaylandOutput { xdg_position: None, ..gnome_output() },
            RawWaylandOutput { xdg_size: None, ..gnome_output() },
            RawWaylandOutput { current_mode: None, fallback_mode: Some((3840, 2160)), ..gnome_output() },
            RawWaylandOutput { wl_scale: Some(1), ..gnome_output() },
        ] {
            reject(vec![output], false, gnome_randr());
        }
        reject(vec![gnome_output()], true, gnome_randr());
        let mirror = RawWaylandOutput { id: 8, wl_name: Some("DP-1".into()), ..gnome_output() };
        let mut logical = gnome_randr();
        logical.displays[0].width = 3072;
        logical.displays[0].height = 1728;
        reject(vec![gnome_output(), mirror], false, logical.clone());
        let duplicate = RawWaylandOutput { id: 8, xdg_position: Some((3072, 0)), ..gnome_output() };
        reject(vec![gnome_output(), duplicate], false, logical);
        let mut extra = gnome_randr();
        extra.displays.push(DisplayInfo {
            id: 11,
            name: "DP-1".into(),
            x: 6144,
            is_primary: false,
            ..extra.displays[0].clone()
        });
        reject(vec![gnome_output()], false, extra);
        for (name, x, width) in [("HDMI-1", 0, 6144), ("HDMI-2", 1, 6144), ("HDMI-2", 0, 6000)] {
            let mut x11 = gnome_randr();
            x11.displays[0].name = name.into();
            x11.displays[0].x = x;
            x11.displays[0].width = width;
            reject(vec![gnome_output()], false, x11);
        }
    }

    fn rect(x: i32, y: i32, width: u32, height: u32) -> OutputRect {
        OutputRect { x, y, width, height }
    }

    fn crtc(id: u32, names: &[&str], rect: OutputRect) -> XwaylandCrtc {
        XwaylandCrtc { outputs: names.iter().map(|name| (id, (*name).to_owned())).collect(), rect }
    }

    fn gnome_xwayland() -> XwaylandLayout {
        XwaylandLayout { xwayland: true, crtcs: vec![crtc(10, &["HDMI-2"], rect(0, 0, 6144, 3456))] }
    }

    fn outputs(raw: Vec<RawWaylandOutput>) -> WaylandOutputs {
        WaylandOutputs { raw, has_unbound_live_outputs: false }
    }

    fn bound_to(name: &str, raw: Vec<RawWaylandOutput>) -> DisplayInfo {
        outputs(raw).assemble().0.displays.into_iter().find(|d| d.name == name).unwrap()
    }

    fn side_output() -> RawWaylandOutput {
        RawWaylandOutput {
            id: 8,
            wl_name: Some("DP-1".into()),
            wl_scale: Some(1),
            xdg_position: Some((3072, 0)),
            xdg_size: Some((1920, 1080)),
            current_mode: Some((1920, 1080)),
            ..Default::default()
        }
    }

    #[test]
    fn maps_picture_pixels_into_logical_screen_and_xwayland_pixels_of_the_bound_output() {
        let bound = bound_to("HDMI-2", vec![gnome_output()]);
        let output = match_xwayland_output(&bound, outputs(vec![gnome_output()]), &gnome_xwayland()).unwrap();
        assert_eq!(
            output,
            XwaylandOutput {
                name: "HDMI-2".into(),
                randr_output: 10,
                logical: rect(0, 0, 3072, 1728),
                screen: rect(0, 0, 3840, 2160),
                xwayland: rect(0, 0, 6144, 3456),
            }
        );
        let picture = PictureSize { width: 1280, height: 720 };
        assert_eq!(output.logical.picture_pixel(885.0, 700.0, picture), (2124, 1680));
        assert_eq!(output.screen.picture_pixel(885.0, 700.0, picture), (2655, 2100));
        assert_eq!(output.xwayland.picture_pixel(885.0, 700.0, picture), (4248, 3360));
        let (x, y) = bound.picture_point(885.0, 700.0, picture);
        assert_eq!(bound.resolve_point(x, y, None), (2124, 1680));
        assert_eq!(output.xwayland.picture_pixel(1280.0, 720.0, picture), (6143, 3455));
        assert_eq!(output.xwayland.picture_pixel(-5.0, f64::NAN, picture), (0, 0));
        assert_eq!(output.xwayland.picture_pixel(1.0, 1.0, picture), (5, 5));

        let xdg_named = RawWaylandOutput { wl_name: None, xdg_name: Some("HDMI-2".into()), ..gnome_output() };
        assert_eq!(match_xwayland_output(&bound, outputs(vec![xdg_named]), &gnome_xwayland()), Ok(output.clone()));

        for (xwayland, same_as) in [(rect(0, 0, 3072, 1728), output.logical), (rect(0, 0, 3840, 2160), output.screen)] {
            let x11 = XwaylandLayout { crtcs: vec![crtc(10, &["HDMI-2"], xwayland)], ..gnome_xwayland() };
            let rescaled = match_xwayland_output(&bound, outputs(vec![gnome_output()]), &x11).unwrap();
            assert_eq!(rescaled.xwayland, same_as);
            assert_ne!(rescaled, output);
        }

        let two = || outputs(vec![gnome_output(), side_output()]);
        let mut x11 = gnome_xwayland();
        x11.crtcs.push(crtc(11, &["DP-1"], rect(6144, 0, 3840, 2160)));
        let side = bound_to("DP-1", two().raw);
        let output = match_xwayland_output(&side, two(), &x11).unwrap();
        assert_eq!(output.randr_output, 11);
        assert_eq!(
            (output.logical, output.screen, output.xwayland),
            (rect(3072, 0, 1920, 1080), rect(0, 0, 1920, 1080), rect(6144, 0, 3840, 2160))
        );
        assert_eq!(output.logical.picture_pixel(640.0, 360.0, picture), (4032, 540));
        assert_eq!(output.xwayland.picture_pixel(640.0, 360.0, picture), (8064, 1080));
    }

    #[test]
    fn xwayland_output_needs_xwayland_named_complete_outputs_and_the_bound_output_unchanged() {
        let bound = bound_to("HDMI-2", vec![gnome_output()]);
        let miss = |outputs: WaylandOutputs, bound: &DisplayInfo, x11: &XwaylandLayout| {
            match_xwayland_output(bound, outputs, x11).unwrap_err()
        };
        let not_xwayland = XwaylandLayout { xwayland: false, ..gnome_xwayland() };
        assert_eq!(miss(outputs(vec![gnome_output()]), &bound, &not_xwayland), NoXwaylandOutput::NotXwayland);

        let unbound = WaylandOutputs { raw: vec![gnome_output()], has_unbound_live_outputs: true };
        let estimated = outputs(vec![RawWaylandOutput { xdg_position: None, ..gnome_output() }]);
        for incomplete in [unbound, estimated] {
            assert_eq!(miss(incomplete, &bound, &gnome_xwayland()), NoXwaylandOutput::IncompleteLayout);
        }

        for label in [
            RawWaylandOutput { wl_name: None, wl_description: Some("HDMI-2".into()), ..gnome_output() },
            RawWaylandOutput { wl_name: None, xdg_description: Some("HDMI-2".into()), ..gnome_output() },
            RawWaylandOutput { wl_name: Some(" ".into()), make: "HDMI-2".into(), ..gnome_output() },
        ] {
            let bound = bound_to("HDMI-2", vec![label.clone()]);
            assert_eq!(miss(outputs(vec![label]), &bound, &gnome_xwayland()), NoXwaylandOutput::Unnamed);
        }
        let unnamed_side = RawWaylandOutput { wl_name: None, ..side_output() };
        let mut x11 = gnome_xwayland();
        x11.crtcs.push(crtc(11, &["Wayland-8"], rect(6144, 0, 3840, 2160)));
        assert_eq!(miss(outputs(vec![gnome_output(), unnamed_side]), &bound, &x11), NoXwaylandOutput::Unnamed);

        for changed in [
            DisplayInfo { id: 8, ..bound.clone() },
            DisplayInfo { name: "DP-1".into(), ..bound.clone() },
            DisplayInfo { x: 1, ..bound.clone() },
            DisplayInfo { width: 3071, ..bound.clone() },
            DisplayInfo { scale_factor: 2.0, ..bound.clone() },
        ] {
            assert_eq!(miss(outputs(vec![gnome_output()]), &changed, &gnome_xwayland()), NoXwaylandOutput::Changed);
        }
        let rescaled = RawWaylandOutput { xdg_size: Some((2560, 1440)), ..gnome_output() };
        assert_eq!(miss(outputs(vec![rescaled]), &bound, &gnome_xwayland()), NoXwaylandOutput::Changed);
        assert_eq!(miss(outputs(vec![side_output()]), &bound, &gnome_xwayland()), NoXwaylandOutput::Changed);

        let first = || (outputs(vec![gnome_output()]), Some(5344));
        assert_eq!(unchanged_outputs(first(), first()), Ok(first().0));
        let unscaled = RawWaylandOutput { wl_scale: Some(1), xdg_size: Some((3840, 2160)), ..gnome_output() };
        let unscaled_xwayland =
            XwaylandLayout { crtcs: vec![crtc(10, &["HDMI-2"], rect(0, 0, 3840, 2160))], ..gnome_xwayland() };
        assert!(match_xwayland_output(&bound, outputs(vec![gnome_output()]), &unscaled_xwayland).is_ok());
        for again in [
            (outputs(vec![unscaled]), Some(5344)),
            (outputs(vec![gnome_output(), side_output()]), Some(5344)),
            (WaylandOutputs { raw: vec![gnome_output()], has_unbound_live_outputs: true }, Some(5344)),
            (outputs(vec![RawWaylandOutput { id: 9, ..gnome_output() }]), Some(5344)),
            (outputs(vec![gnome_output()]), Some(5345)),
            (outputs(vec![gnome_output()]), None),
        ] {
            assert_eq!(unchanged_outputs(first(), again), Err(NoXwaylandOutput::Changed));
        }
    }

    #[test]
    fn xwayland_output_refuses_missing_ambiguous_and_mismatched_outputs() {
        let bound = bound_to("HDMI-2", vec![gnome_output()]);
        let miss = |raw: Vec<RawWaylandOutput>, crtcs: Vec<XwaylandCrtc>| {
            match_xwayland_output(&bound, outputs(raw), &XwaylandLayout { xwayland: true, crtcs }).unwrap_err()
        };
        let gnome = || gnome_xwayland().crtcs.remove(0);
        let side = || crtc(11, &["DP-1"], rect(6144, 0, 3840, 2160));
        let one = || vec![gnome_output()];
        let two = || vec![gnome_output(), side_output()];

        assert_eq!(miss(one(), vec![]), NoXwaylandOutput::Missing);
        assert_eq!(miss(one(), vec![crtc(10, &["XWAYLAND0"], gnome().rect)]), NoXwaylandOutput::Missing);

        for crtcs in [
            vec![gnome(), crtc(11, &["HDMI-2"], side().rect)],
            vec![crtc(10, &["HDMI-2", "DP-1"], gnome().rect)],
            vec![crtc(10, &[], gnome().rect)],
            vec![gnome(), crtc(11, &[], side().rect)],
        ] {
            assert_eq!(miss(one(), crtcs), NoXwaylandOutput::Ambiguous);
        }
        let twin = RawWaylandOutput { wl_name: Some("HDMI-2".into()), ..side_output() };
        assert_eq!(miss(vec![gnome_output(), twin], vec![gnome(), side()]), NoXwaylandOutput::Ambiguous);

        for (raw, crtcs) in [
            (one(), vec![gnome(), side()]),
            (two(), vec![gnome()]),
            (two(), vec![gnome(), crtc(11, &["DP-2"], side().rect)]),
            (two(), vec![gnome(), crtc(11, &["DP-1"], rect(6144, 0, 1920, 1080))]),
            (two(), vec![gnome(), crtc(11, &["DP-1"], rect(3072, 0, 3840, 2160))]),
            (one(), vec![crtc(10, &["HDMI-2"], rect(0, 0, 6144, 3455))]),
            (one(), vec![crtc(10, &["HDMI-2"], rect(1, 0, 6144, 3456))]),
        ] {
            assert_eq!(miss(raw, crtcs), NoXwaylandOutput::Mismatch);
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn xwayland_belongs_to_the_compositor_that_owns_its_socket_or_started_it() {
        use std::os::fd::AsFd;
        let (ours, theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let pid = libc::pid_t::try_from(std::process::id()).unwrap();
        assert_eq!(socket_peer(ours.as_fd()), Some(pid));
        assert_eq!(socket_peer(theirs.as_fd()), Some(pid));
        let parent = parent_process(pid).unwrap();
        // SAFETY: getppid has no preconditions.
        assert_eq!(parent, unsafe { libc::getppid() });
        assert!(same_display_server(Some(pid), Some(pid)));
        assert!(same_display_server(Some(parent), Some(pid)));
        assert!(!same_display_server(Some(pid), Some(parent)));
        assert!(!same_display_server(None, Some(pid)));
        assert!(!same_display_server(Some(pid), None));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        assert_eq!(socket_peer(tcp.as_fd()), None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x_servers_are_admitted_before_any_xauthority_entry_reaches_them() {
        use std::io::Read;
        let (client, mut server) = std::os::unix::net::UnixStream::pair().unwrap();
        let seen = std::cell::Cell::new(None);
        let refuse = |peer| {
            seen.set(Some(peer));
            false
        };
        assert!(x11::refuses_unix_stream(client, &refuse));
        assert_eq!(seen.get(), Some(Some(libc::pid_t::try_from(std::process::id()).unwrap())));
        let mut sent = Vec::new();
        server.read_to_end(&mut sent).unwrap();
        assert!(sent.is_empty(), "sent {} bytes to a server it did not admit", sent.len());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn layout_warnings_track_geometry_identity_and_completeness() {
        count_display_warnings(|count| {
            let mut warnings = DisplayWarnings::default();
            for _ in 0..2 {
                let mut one_off = DisplayWarnings::default();
                assert_eq!(discover_gnome(&mut one_off, 7, true, 6144).unwrap(), gnome_fractional_discovery());
            }
            assert_eq!(count(), 2);
            let mut output = gnome_output();
            let mut x11 = gnome_randr();
            x11.displays[0].width = 6143;
            let mut check = |output: &RawWaylandOutput, x11: &DisplayDiscovery, incomplete| {
                let before = count();
                for _ in 0..2 {
                    let outputs = WaylandOutputs { raw: vec![output.clone()], has_unbound_live_outputs: incomplete };
                    let discovery = warnings
                        .observe(|sample| discover_wayland(Ok((outputs, false)), true, |_| Ok(x11.clone()), sample))
                        .unwrap();
                    assert!(!discovery.has_portal_layout());
                    assert!(discovery.primary_for_input().is_err());
                    assert_eq!(count(), before + 1);
                }
            };
            check(&output, &x11, false);
            check(&output, &x11, true);
            output.id += 1;
            check(&output, &x11, true);
            output.wl_scale = Some(3);
            check(&output, &x11, true);
            output.xdg_size = Some((3000, 1700));
            check(&output, &x11, true);
            output.current_mode = Some((3600, 2040));
            check(&output, &x11, true);
            output.xdg_position = Some((-32, 0));
            check(&output, &x11, true);
            x11.displays[0].y += 1;
            check(&output, &x11, true);
            output.wl_name = Some("DP-1".into());
            check(&output, &x11, true);
            x11.geometry_authoritative = false;
            check(&output, &x11, true);
        });
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn discovery_failures_and_randr_fallbacks_reset_independently() {
        use x11::RandrFallback;
        count_display_warnings(|count| {
            let mut warnings = DisplayWarnings::default();
            let outputs = || WaylandOutputs { raw: vec![gnome_output()], has_unbound_live_outputs: false };
            let error = || PlatformError::Capture("timeout".into());
            let get_monitors = |sequence| {
                Some(RandrFallback::GetMonitors(x11rb::x11_utils::X11Error {
                    error_kind: x11rb::protocol::ErrorKind::Request,
                    error_code: 1,
                    sequence,
                    bad_value: 0,
                    minor_opcode: 42,
                    major_opcode: 140,
                    extension_name: None,
                    request_name: None,
                }))
            };
            let mut probe = |wayland, has_display, reason, fail_x11: bool| {
                warnings.observe(|sample| {
                    discover_wayland(
                        wayland,
                        has_display,
                        |fallback| {
                            *fallback = reason;
                            if fail_x11 {
                                return Err(error());
                            }
                            Ok(x11::assemble_x11_discovery(None, Some((6144, 3456)), 0, 1.0))
                        },
                        sample,
                    )
                })
            };
            for _ in 0..2 {
                let d = probe(Ok((outputs(), false)), true, Some(RandrFallback::MissingExtension), false).unwrap();
                assert!(!d.has_portal_layout());
                assert_eq!(count(), 2);
            }
            probe(Ok((outputs(), false)), true, get_monitors(1), false).unwrap();
            assert_eq!(count(), 3);
            for sequence in 2..4 {
                let d = probe(Err(error()), true, get_monitors(sequence), false).unwrap();
                assert!(!d.geometry_authoritative);
                assert_eq!(count(), 4);
                assert_eq!(d.coordinate_space, DisplayCoordinateSpace::Physical);
            }
            for _ in 0..2 {
                assert!(probe(Err(error()), true, None, true).is_err());
                assert_eq!(count(), 5);
            }
            assert!(probe(Err(error()), false, None, true).is_err());
            assert!(probe(Err(error()), true, None, true).is_err());
            assert_eq!(count(), 6);
            for _ in 0..2 {
                assert!(!probe(Ok((outputs(), true)), true, None, true).unwrap().has_portal_layout());
                assert_eq!(count(), 7);
            }
            for _ in 0..2 {
                assert!(!probe(Ok((outputs(), false)), true, None, true).unwrap().has_portal_layout());
                assert_eq!(count(), 8);
            }
            probe(Ok((outputs(), false)), true, get_monitors(1), false).unwrap();
            assert_eq!(count(), 10);
        });
    }

    #[test]
    fn reconciles_xwayland_alignment_and_rejects_scaled_or_failed_xwayland() {
        let mut origin = RawWaylandOutput::new(1);
        origin.wl_name = Some("DP-1".into());
        origin.current_mode = Some((1920, 1080));
        origin.xdg_position = Some((0, 0));
        origin.xdg_size = Some((1920, 1080));

        let mut right = RawWaylandOutput::new(2);
        right.wl_name = Some("DP-2".into());
        right.current_mode = Some((2560, 1440));
        right.wl_scale = Some(2);
        right.xdg_position = Some((1920, 0));
        right.xdg_size = Some((1280, 720));

        // 1:1 matching RandR rect stays authoritative and selects DP-2.
        let mut disc = assemble_wayland_displays([origin.clone(), right.clone()], false);
        let x11_same_rect = DisplayDiscovery {
            displays: vec![DisplayInfo {
                id: 10,
                name: "XWAYLAND1".into(),
                x: 1920,
                y: 0,
                width: 1280,
                height: 720,
                scale_factor: 1.0,
                is_primary: true,
            }],
            coordinate_space: DisplayCoordinateSpace::Physical,
            physical_sizes: BTreeMap::from([(10, (1280, 720))]),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        };
        reconcile_xwayland_alignment(&mut disc, Ok(x11_same_rect), None);
        assert!(disc.geometry_authoritative);
        assert_eq!(disc.primary_for_input().unwrap().name, "DP-2");

        // 2x physical XWayland rect (2560x1440) vs Wayland logical rect (1280x720) selects DP-2
        // for inventory but clears authority unconditionally until native Wayland capture/input match.
        let mut disc_scaled = assemble_wayland_displays([origin.clone(), right.clone()], false);
        let x11_phys_rect = DisplayDiscovery {
            displays: vec![DisplayInfo {
                id: 10,
                name: "XWAYLAND1".into(),
                x: 1920,
                y: 0,
                width: 2560,
                height: 1440,
                scale_factor: 2.0,
                is_primary: true,
            }],
            coordinate_space: DisplayCoordinateSpace::Physical,
            physical_sizes: BTreeMap::from([(10, (2560, 1440))]),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        };
        reconcile_xwayland_alignment(&mut disc_scaled, Ok(x11_phys_rect), None);
        assert_eq!(disc_scaled.primary_display().unwrap().name, "DP-2");
        assert!(!disc_scaled.geometry_authoritative);
        assert!(disc_scaled.primary_for_input().is_err());
        assert!(disc_scaled.primary_for_input_backend(crate::InputBackendKind::Enigo).is_err());
        assert!(disc_scaled.primary_for_input_backend(crate::InputBackendKind::LinuxPerfuncted).is_err());
        assert_eq!(
            disc_scaled.primary_for_input_backend(crate::InputBackendKind::LinuxWaylandPortal).unwrap().name,
            "DP-2"
        );
        assert_eq!(disc_scaled.primary_for_input_backend(crate::InputBackendKind::LinuxYdotool).unwrap().name, "DP-2");

        // Failed XWayland discovery must clear authority rather than leaving an unverified guess.
        let mut disc_err = assemble_wayland_displays([origin.clone(), right.clone()], false);
        reconcile_xwayland_alignment(&mut disc_err, Err(PlatformError::Capture("XWayland timed out".into())), None);
        assert!(!disc_err.geometry_authoritative);
        assert!(disc_err.primary_for_input().is_err());

        // Same connector name (`DP-2`) on an unrelated X server rectangle (800x600 != physical 2560x1440)
        // must NOT receive native Wayland HiDPI authority.
        let mut disc_fake_name = assemble_wayland_displays([origin.clone(), right.clone()], false);
        let x11_same_name_wrong_rect = DisplayDiscovery {
            displays: vec![DisplayInfo {
                id: 10,
                name: "DP-2".into(),
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                scale_factor: 1.0,
                is_primary: true,
            }],
            coordinate_space: DisplayCoordinateSpace::Physical,
            physical_sizes: BTreeMap::from([(10, (800, 600))]),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        };
        reconcile_xwayland_alignment(&mut disc_fake_name, Ok(x11_same_name_wrong_rect), None);
        assert!(!disc_fake_name.geometry_authoritative);
        assert!(disc_fake_name.primary_for_input_backend(crate::InputBackendKind::LinuxWaylandPortal).is_err());

        // Unmatched synthetic XWayland hint also clears authority.
        let mut disc_unmatched = assemble_wayland_displays([origin, right], false);
        let x11_unmatched = DisplayDiscovery {
            displays: vec![DisplayInfo {
                id: 10,
                name: "XWAYLAND9".into(),
                x: 9999,
                y: 0,
                width: 800,
                height: 600,
                scale_factor: 1.0,
                is_primary: true,
            }],
            coordinate_space: DisplayCoordinateSpace::Physical,
            physical_sizes: BTreeMap::from([(10, (800, 600))]),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        };
        reconcile_xwayland_alignment(&mut disc_unmatched, Ok(x11_unmatched), None);
        assert!(!disc_unmatched.geometry_authoritative);
        assert!(disc_unmatched.primary_for_input_backend(crate::InputBackendKind::LinuxWaylandPortal).is_err());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn x11_rejects_nonzero_screen_root_fallback_and_outputless_monitors_for_live_input() {
        let monitor = sample_display(0, 0, 1280, 720, 1.0);

        // Screen 0 with single-output RandR monitor is authoritative.
        let ok = x11::assemble_x11_discovery(
            Some(vec![x11::X11RandrMonitor { display: monitor.clone(), output_count: 1 }]),
            Some((1280, 720)),
            0,
            1.0,
        );
        assert_eq!(ok.coordinate_space, DisplayCoordinateSpace::Physical);
        assert!(ok.geometry_authoritative);
        assert!(ok.primary_for_input().is_ok());

        // Screen 1 ($DISPLAY=:0.1) is preserved for inventory but refused for Enigo screen-0 input.
        let screen_1 = x11::assemble_x11_discovery(
            Some(vec![x11::X11RandrMonitor { display: monitor.clone(), output_count: 1 }]),
            Some((1280, 720)),
            1,
            1.0,
        );
        assert_eq!(screen_1.displays.len(), 1);
        assert!(!screen_1.geometry_authoritative);
        assert!(screen_1.primary_for_input().is_err());

        // Virtual output-less RandR monitor (output_count == 0) cannot match xcap enumeration.
        let outputless = x11::assemble_x11_discovery(
            Some(vec![x11::X11RandrMonitor { display: monitor, output_count: 0 }]),
            Some((1280, 720)),
            0,
            1.0,
        );
        assert_eq!(outputless.displays.len(), 1);
        assert!(!outputless.geometry_authoritative);
        assert!(outputless.primary_for_input().is_err());

        // Missing RandR falls back to root screen for inventory only, never authoritative for input.
        let no_randr = x11::assemble_x11_discovery(None, Some((1280, 720)), 0, 1.0);
        assert_eq!(no_randr.displays.len(), 1);
        assert_eq!(no_randr.displays[0].name, "Screen 0");
        assert!(!no_randr.geometry_authoritative);
        assert!(no_randr.primary_for_input().is_err());
    }

    #[test]
    fn ensure_primary_selects_origin_or_first_and_deduplicates() {
        let mut origin_second = vec![
            DisplayInfo {
                id: 1,
                name: "Left".into(),
                x: -1920,
                y: 0,
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
                is_primary: false,
            },
            DisplayInfo {
                id: 2,
                name: "Origin".into(),
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
                scale_factor: 1.0,
                is_primary: false,
            },
        ];
        ensure_primary_display(&mut origin_second, true);
        assert!(!origin_second[0].is_primary);
        assert!(origin_second[1].is_primary);

        let mut untrusted = origin_second.clone();
        for d in &mut untrusted {
            d.is_primary = false;
        }
        ensure_primary_display(&mut untrusted, false);
        assert!(untrusted[0].is_primary);
        assert!(!untrusted[1].is_primary);

        let mut dup_primary = vec![
            DisplayInfo {
                id: 1,
                name: "First".into(),
                x: 0,
                y: 0,
                width: 1280,
                height: 720,
                scale_factor: 1.0,
                is_primary: true,
            },
            DisplayInfo {
                id: 2,
                name: "Second".into(),
                x: 1280,
                y: 0,
                width: 1280,
                height: 720,
                scale_factor: 1.0,
                is_primary: true,
            },
        ];
        ensure_primary_display(&mut dup_primary, true);
        assert!(dup_primary[0].is_primary);
        assert!(!dup_primary[1].is_primary);
    }

    #[cfg(target_os = "linux")]
    fn make_test_socket_dir() -> std::path::PathBuf {
        let mut template = *b"/tmp/odv-disp-test-XXXXXX\0";
        // SAFETY: mkdtemp mutates the trailing six Xs in this writable NUL-terminated buffer.
        let ptr = unsafe { libc::mkdtemp(template.as_mut_ptr().cast()) };
        assert!(!ptr.is_null(), "mkdtemp failed: {}", std::io::Error::last_os_error());
        std::path::PathBuf::from(std::str::from_utf8(&template[..template.len() - 1]).unwrap())
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn silent_wayland_compositor_times_out_instead_of_hanging() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::net::UnixListener;
        use std::time::{Duration, Instant};

        let dir = make_test_socket_dir();
        let socket_path = dir.join("wayland-silent");

        let listener = UnixListener::bind(&socket_path).unwrap();
        let deadline = Instant::now() + Duration::from_millis(120);
        let stream = net_deadline::connect_unix_with_deadline(
            net_deadline::UnixTarget::Path(socket_path.as_os_str().as_bytes()),
            deadline,
        )
        .unwrap();
        let _server_side = listener.accept().unwrap();

        let conn = wayland_client::Connection::from_socket(stream).unwrap();
        let started = Instant::now();
        let err = wayland::list_wayland_displays_from_connection(conn, deadline).unwrap_err();
        let elapsed = started.elapsed();

        let _ = std::fs::remove_dir_all(&dir);
        assert!(err.to_string().contains("timed out"), "expected timeout error, got: {err}");
        assert!(elapsed < Duration::from_secs(2), "timeout took too long: {elapsed:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn malformed_x11_display_errors_never_echo_the_display_value() {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        let secret = "synthetic-private-display";

        let platform_err = x11::connect_x11_to(Some(secret), deadline).err().unwrap().to_string();
        assert!(!platform_err.contains(secret), "PlatformError echoed display value: {platform_err}");
        assert!(platform_err.contains("malformed"), "expected malformed reason, got: {platform_err}");

        let typed_err = x11::connect_x11_typed(Some(secret), deadline).err().unwrap();
        assert_eq!(typed_err, x11::X11ConnectError::DisplayMalformed);
        let reason = typed_err.window_tracking_reason(false);
        assert!(!reason.contains(secret), "window tracking reason echoed display value: {reason}");
        assert_eq!(reason, "X11 $DISPLAY is malformed");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn silent_x11_server_times_out_instead_of_hanging() {
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::net::UnixListener;
        use std::time::{Duration, Instant};

        let dir = make_test_socket_dir();
        let socket_path = dir.join("x11-silent");

        let listener = UnixListener::bind(&socket_path).unwrap();
        let deadline = Instant::now() + Duration::from_millis(120);
        let stream = net_deadline::connect_unix_with_deadline(
            net_deadline::UnixTarget::Path(socket_path.as_os_str().as_bytes()),
            deadline,
        )
        .unwrap();
        let _server_side = listener.accept().unwrap();

        let started = Instant::now();
        let err = x11::list_x11_displays_from_unix_stream(stream, 0, deadline).unwrap_err();
        let elapsed = started.elapsed();

        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            err.to_string().to_lowercase().contains("timed out") || err.to_string().contains("deadline"),
            "expected timeout error, got: {err}"
        );
        assert!(elapsed < Duration::from_secs(2), "timeout took too long: {elapsed:?}");
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn removed_and_unbound_wayland_globals_are_handled_safely() {
        use std::collections::BTreeSet;

        let mut state = wayland::WaylandState::default();
        state.live_outputs.insert(1, 4);
        state.live_outputs.insert(2, 4);

        let mut removed = RawWaylandOutput::new(1);
        removed.wl_name = Some("DP-1".into());
        removed.current_mode = Some((1920, 1080));
        removed.xdg_position = Some((0, 0));
        removed.xdg_size = Some((1920, 1080));

        let mut remaining = RawWaylandOutput::new(2);
        remaining.wl_name = Some("DP-2".into());
        remaining.current_mode = Some((2560, 1440));
        remaining.xdg_position = Some((1920, 0));
        remaining.xdg_size = Some((1280, 720));

        state.outputs.insert(1, removed);
        state.outputs.insert(2, remaining);

        // Simulate global_remove arriving for output 1 during enumeration.
        state.remove_global(1);
        let bound_ids = BTreeSet::from([1, 2]);
        assert!(!state.has_unbound_live_outputs(&bound_ids));

        // Adding a new live output 3 without binding it marks the snapshot incomplete.
        state.live_outputs.insert(3, 4);
        assert!(state.has_unbound_live_outputs(&bound_ids));

        let discovery = assemble_wayland_displays(state.take_active_outputs(), true);
        assert_eq!(discovery.displays.len(), 1);
        assert_eq!(discovery.primary_display().unwrap().name, "DP-2");
        assert!(!discovery.geometry_authoritative);
        assert!(discovery.primary_for_input().is_err());
    }
}
