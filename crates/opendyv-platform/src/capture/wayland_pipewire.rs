use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::Cursor;
use std::os::fd::{FromRawFd, OwnedFd};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, Once, mpsc};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use dbus::arg::{self, ArgType, PropMap, RefArg, Variant};
use dbus::blocking::Connection as DbusConnection;
use dbus::message::MatchRule;
use pipewire as pw;
use pw::properties::properties;
use pw::spa::buffer::meta::{MetaHeader, MetaHeaderFlags, MetaVideoCrop};
use pw::spa::buffer::{ChunkFlags, DataFlags, DataType};
use pw::spa::param::ParamType;
use pw::spa::param::format::{FormatProperties, MediaSubtype, MediaType};
use pw::spa::param::format_utils::parse_format;
use pw::spa::param::video::{VideoFormat, VideoInfoRaw};
use pw::spa::pod::serialize::PodSerializer;
use pw::spa::pod::{ChoiceValue, Object, Pod, Property, PropertyFlags, Value};
use pw::spa::sys as spa_sys;
use pw::spa::utils::{Choice, ChoiceEnum, ChoiceFlags, Direction, Fraction, Id, Rectangle, SpaTypes};
use pw::stream::{StreamFlags, StreamRc, StreamState};

use pw::types::ObjectType;

use super::{
    CaptureBackend, CaptureSource, CaptureTarget, CapturedFrame, OpenedBackend, PipeWireStreamIdentity,
    resolve_capture_target,
};
use crate::PlatformError;
use crate::display::{DisplayCoordinateSpace, DisplayDiscovery, DisplayInfo, DisplayWarnings, has_nonempty_env};

const PORTAL_BUS_NAME: &str = "org.freedesktop.portal.Desktop";
const PORTAL_OBJECT_PATH: &str = "/org/freedesktop/portal/desktop";
const PORTAL_SCREENCAST_IFACE: &str = "org.freedesktop.portal.ScreenCast";
const PORTAL_REQUEST_IFACE: &str = "org.freedesktop.portal.Request";
const PORTAL_SESSION_IFACE: &str = "org.freedesktop.portal.Session";
const DBUS_BUS_NAME: &str = "org.freedesktop.DBus";
const DBUS_OBJECT_PATH: &str = "/org/freedesktop/DBus";
const DBUS_PROPERTIES_IFACE: &str = "org.freedesktop.DBus.Properties";

const PORTAL_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const PORTAL_RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// Interactive ScreenCast `Start` may display a user consent/monitor picker dialog on GNOME/KDE.
const PORTAL_START_TIMEOUT: Duration = Duration::from_secs(120);
const PORTAL_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);
const PIPEWIRE_READY_TIMEOUT: Duration = Duration::from_secs(5);
const PIPEWIRE_FRAME_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const PIPEWIRE_REGISTRY_SYNC_TIMEOUT: Duration = Duration::from_secs(2);
const PORTAL_SYNC_POLL_TIMEOUT: Duration = Duration::from_millis(500);
const DBUS_POLL_INTERVAL: Duration = Duration::from_millis(100);
const DBUS_WAIT_SLICE: Duration = Duration::from_millis(100);
const MAX_DBUS_DRAIN_MESSAGES: usize = 256;

const SOURCE_TYPE_MONITOR: u32 = 1;
const SOURCE_TYPE_WINDOW: u32 = 2;
const CURSOR_MODE_HIDDEN: u32 = 1;
const CURSOR_MODE_EMBEDDED: u32 = 2;

const MAX_IN_FLIGHT_DBUS_CONNECTORS: usize = 4;
static IN_FLIGHT_DBUS_CONNECTORS: AtomicUsize = AtomicUsize::new(0);
static TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);
static PIPEWIRE_INIT: Once = Once::new();

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SpaPixelFormat {
    Bgrx,
    Bgra,
    Rgbx,
    Rgba,
}

impl SpaPixelFormat {
    fn from_spa(format: VideoFormat) -> Option<Self> {
        match format {
            VideoFormat::BGRx => Some(Self::Bgrx),
            VideoFormat::BGRA => Some(Self::Bgra),
            VideoFormat::RGBx => Some(Self::Rgbx),
            VideoFormat::RGBA => Some(Self::Rgba),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct VideoCropRect {
    pub(super) x: i32,
    pub(super) y: i32,
    pub(super) width: u32,
    pub(super) height: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DecodedRgbaFrame {
    pub(super) width: usize,
    pub(super) height: usize,
    pub(super) rgba: Vec<u8>,
}

/// Converts a PipeWire SPA raw video buffer into tightly-packed RGBA8 pixels.
///
/// Validates chunk offsets, chunk sizes, scanline strides, and optional `SPA_META_VideoCrop`
/// bounds with checked arithmetic so malformed or truncated buffers never panic or read out of
/// bounds.
#[allow(clippy::too_many_arguments)]
pub(super) fn decode_spa_video_frame_to_rgba(
    data: &[u8],
    chunk_offset: u32,
    chunk_size: u32,
    chunk_stride: i32,
    width: u32,
    height: u32,
    format: SpaPixelFormat,
    crop: Option<VideoCropRect>,
) -> Result<DecodedRgbaFrame, PlatformError> {
    if width == 0 || height == 0 {
        return Err(PlatformError::Capture(format!("PipeWire video frame has zero dimensions ({width}x{height})")));
    }
    if chunk_stride < 0 {
        return Err(PlatformError::Capture(format!("PipeWire video frame has negative stride ({chunk_stride})")));
    }

    let frame_w = usize::try_from(width)
        .map_err(|_| PlatformError::Capture(format!("PipeWire frame width {width} exceeds usize")))?;
    let frame_h = usize::try_from(height)
        .map_err(|_| PlatformError::Capture(format!("PipeWire frame height {height} exceeds usize")))?;
    let row_bytes = frame_w
        .checked_mul(4)
        .ok_or_else(|| PlatformError::Capture(format!("PipeWire row byte length overflow for width {width}")))?;

    let stride = if chunk_stride == 0 {
        row_bytes
    } else {
        usize::try_from(chunk_stride)
            .map_err(|_| PlatformError::Capture(format!("PipeWire stride {chunk_stride} exceeds usize")))?
    };
    if stride < row_bytes {
        return Err(PlatformError::Capture(format!(
            "PipeWire scanline stride {stride} is smaller than row width {row_bytes} ({width}x{height})"
        )));
    }

    let offset = usize::try_from(chunk_offset)
        .map_err(|_| PlatformError::Capture(format!("PipeWire chunk offset {chunk_offset} exceeds usize")))?;
    let size = usize::try_from(chunk_size)
        .map_err(|_| PlatformError::Capture(format!("PipeWire chunk size {chunk_size} exceeds usize")))?;
    if size == 0 {
        return Err(PlatformError::Capture("PipeWire video chunk is empty".into()));
    }

    let chunk_end = offset.checked_add(size).ok_or_else(|| {
        PlatformError::Capture(format!("PipeWire chunk range overflow (offset={offset}, size={size})"))
    })?;
    if chunk_end > data.len() {
        return Err(PlatformError::Capture(format!(
            "PipeWire chunk range {offset}..{chunk_end} exceeds mapped buffer size {}",
            data.len()
        )));
    }

    let needed = stride
        .checked_mul(frame_h - 1)
        .and_then(|v| v.checked_add(row_bytes))
        .ok_or_else(|| PlatformError::Capture(format!("PipeWire image byte size overflow ({width}x{height})")))?;
    if size < needed {
        return Err(PlatformError::Capture(format!(
            "PipeWire video chunk truncated for {width}x{height} (stride={stride}): need {needed} bytes, got {size}"
        )));
    }

    let (crop_x, crop_y, out_w, out_h) = match crop {
        Some(rect) => {
            if rect.x < 0 || rect.y < 0 || rect.width == 0 || rect.height == 0 {
                return Err(PlatformError::Capture(format!(
                    "PipeWire VideoCrop rect ({},{} {}x{}) is invalid",
                    rect.x, rect.y, rect.width, rect.height
                )));
            }
            let cx = usize::try_from(rect.x)
                .map_err(|_| PlatformError::Capture(format!("PipeWire crop x {} exceeds usize", rect.x)))?;
            let cy = usize::try_from(rect.y)
                .map_err(|_| PlatformError::Capture(format!("PipeWire crop y {} exceeds usize", rect.y)))?;
            let cw = usize::try_from(rect.width)
                .map_err(|_| PlatformError::Capture(format!("PipeWire crop width {} exceeds usize", rect.width)))?;
            let ch = usize::try_from(rect.height)
                .map_err(|_| PlatformError::Capture(format!("PipeWire crop height {} exceeds usize", rect.height)))?;
            let x_end = cx
                .checked_add(cw)
                .ok_or_else(|| PlatformError::Capture("PipeWire crop horizontal extent overflow".into()))?;
            let y_end = cy
                .checked_add(ch)
                .ok_or_else(|| PlatformError::Capture("PipeWire crop vertical extent overflow".into()))?;
            if x_end > frame_w || y_end > frame_h {
                return Err(PlatformError::Capture(format!(
                    "PipeWire VideoCrop rect ({cx},{cy} {cw}x{ch}) exceeds frame dimensions {frame_w}x{frame_h}"
                )));
            }
            (cx, cy, cw, ch)
        }
        None => (0, 0, frame_w, frame_h),
    };

    let out_row_bytes = out_w
        .checked_mul(4)
        .ok_or_else(|| PlatformError::Capture(format!("RGBA output row overflow for width {out_w}")))?;
    let out_len = out_row_bytes
        .checked_mul(out_h)
        .ok_or_else(|| PlatformError::Capture(format!("RGBA output buffer overflow for {out_w}x{out_h}")))?;

    let payload = &data[offset..chunk_end];
    let crop_x_bytes = crop_x * 4;
    let mut rgba = vec![0u8; out_len];

    for dy in 0..out_h {
        let src_start = (crop_y + dy) * stride + crop_x_bytes;
        let src_row = &payload[src_start..src_start + out_row_bytes];
        let dst_row = &mut rgba[dy * out_row_bytes..(dy + 1) * out_row_bytes];

        match format {
            SpaPixelFormat::Rgba => {
                dst_row.copy_from_slice(src_row);
            }
            SpaPixelFormat::Rgbx => {
                let (src_pxs, _) = src_row.as_chunks::<4>();
                let (dst_pxs, _) = dst_row.as_chunks_mut::<4>();
                for (src_px, dst_px) in src_pxs.iter().zip(dst_pxs.iter_mut()) {
                    dst_px[0] = src_px[0];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[2];
                    dst_px[3] = 0xff;
                }
            }
            SpaPixelFormat::Bgra => {
                let (src_pxs, _) = src_row.as_chunks::<4>();
                let (dst_pxs, _) = dst_row.as_chunks_mut::<4>();
                for (src_px, dst_px) in src_pxs.iter().zip(dst_pxs.iter_mut()) {
                    dst_px[0] = src_px[2];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[0];
                    dst_px[3] = src_px[3];
                }
            }
            SpaPixelFormat::Bgrx => {
                let (src_pxs, _) = src_row.as_chunks::<4>();
                let (dst_pxs, _) = dst_row.as_chunks_mut::<4>();
                for (src_px, dst_px) in src_pxs.iter().zip(dst_pxs.iter_mut()) {
                    dst_px[0] = src_px[2];
                    dst_px[1] = src_px[1];
                    dst_px[2] = src_px[0];
                    dst_px[3] = 0xff;
                }
            }
        }
    }

    Ok(DecodedRgbaFrame { width: out_w, height: out_h, rgba })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PortalStreamInfo {
    pub(super) node_id: u32,
    pub(super) pipewire_serial: Option<String>,
    pub(super) position: Option<(i32, i32)>,
    pub(super) size: Option<(i32, i32)>,
    pub(super) source_type: Option<u32>,
    pub(super) mapping_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PortalResponse {
    pub(super) code: u32,
    pub(super) session_handle: Option<String>,
    pub(super) streams: Vec<PortalStreamInfo>,
}

pub(super) fn select_cursor_mode(available_cursor_modes: Option<u32>) -> Option<u32> {
    let bits = available_cursor_modes?;
    if (bits & CURSOR_MODE_EMBEDDED) != 0 {
        Some(CURSOR_MODE_EMBEDDED)
    } else if (bits & CURSOR_MODE_HIDDEN) != 0 {
        Some(CURSOR_MODE_HIDDEN)
    } else {
        None
    }
}

pub(super) fn select_persist_mode(portal_version: Option<u32>) -> Option<u32> {
    (portal_version.unwrap_or(0) >= 4).then_some(0)
}

/// The ScreenCast `types` to ask `SelectSources` for: monitors for full-monitor capture, and
/// windows only for a portal window lens. A portal that does not advertise the type, or a window
/// lens on a portal that advertises no types at all, fails before any chooser shows.
pub(super) fn select_source_types(
    available_source_types: Option<u32>,
    source: CaptureSource,
) -> Result<u32, PlatformError> {
    match (source, available_source_types) {
        (CaptureSource::Monitor, Some(types)) if types & SOURCE_TYPE_MONITOR == 0 => {
            Err(PlatformError::Capture(format!(
                "XDG Desktop Portal ScreenCast does not advertise monitor capture (AvailableSourceTypes={types:#x})"
            )))
        }
        (CaptureSource::Monitor, _) => Ok(SOURCE_TYPE_MONITOR),
        (CaptureSource::PortalWindow, Some(types)) if types & SOURCE_TYPE_WINDOW != 0 => Ok(SOURCE_TYPE_WINDOW),
        (CaptureSource::PortalWindow, types) => Err(PlatformError::Capture(format!(
            "XDG Desktop Portal ScreenCast does not advertise window capture (AvailableSourceTypes={}); \
             a portal window lens needs a compositor whose portal shares single windows, such as GNOME or KDE",
            types.map_or_else(|| "unreported".to_owned(), |types| format!("{types:#x}"))
        ))),
    }
}

/// The `SelectSources` options for one source of `source_types`.
pub(super) fn select_sources_options(
    handle_token: &str,
    source_types: u32,
    available_cursor_modes: Option<u32>,
    portal_version: Option<u32>,
) -> PropMap {
    let mut options: PropMap = HashMap::new();
    options.insert("handle_token".into(), Variant(Box::new(handle_token.to_owned())));
    options.insert("types".into(), Variant(Box::new(source_types)));
    options.insert("multiple".into(), Variant(Box::new(false)));
    if let Some(cursor_mode) = select_cursor_mode(available_cursor_modes) {
        options.insert("cursor_mode".into(), Variant(Box::new(cursor_mode)));
    }
    if let Some(persist_mode) = select_persist_mode(portal_version) {
        options.insert("persist_mode".into(), Variant(Box::new(persist_mode)));
    }
    options
}

fn portal_request_object_path(unique_name: &str, handle_token: &str) -> String {
    let sanitized = unique_name.trim_start_matches(':').replace('.', "_");
    format!("/org/freedesktop/portal/desktop/request/{sanitized}/{handle_token}")
}

fn next_handle_token(prefix: &str) -> String {
    let seq = TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("opendyv_{prefix}_{}_{}", std::process::id(), seq)
}

fn unwrap_refarg_variant(mut arg: &dyn RefArg) -> &dyn RefArg {
    while arg.arg_type() == ArgType::Variant {
        match arg.as_iter().and_then(|mut it| it.next()) {
            Some(inner) => arg = inner,
            None => break,
        }
    }
    arg
}

fn extract_i32_pair(arg: &dyn RefArg) -> Option<(i32, i32)> {
    let inner = unwrap_refarg_variant(arg);
    let mut it = inner.as_iter()?;
    let a = it.next().and_then(RefArg::as_i64).and_then(|v| i32::try_from(v).ok())?;
    let b = it.next().and_then(RefArg::as_i64).and_then(|v| i32::try_from(v).ok())?;
    if it.next().is_some() {
        return None;
    }
    Some((a, b))
}

fn extract_u32(arg: &dyn RefArg) -> Option<u32> {
    let inner = unwrap_refarg_variant(arg);
    inner.as_u64().and_then(|v| u32::try_from(v).ok()).or_else(|| inner.as_i64().and_then(|v| u32::try_from(v).ok()))
}

fn extract_nonempty_string(arg: &dyn RefArg) -> Option<String> {
    let inner = unwrap_refarg_variant(arg);
    inner.as_str().map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned)
}

fn extract_pipewire_serial(arg: &dyn RefArg) -> Option<String> {
    let inner = unwrap_refarg_variant(arg);
    if let Some(s) = inner.as_str().map(str::trim).filter(|s| !s.is_empty() && *s != "0") {
        return Some(s.to_owned());
    }
    if let Some(v) = inner.as_u64().filter(|&v| v > 0) {
        return Some(v.to_string());
    }
    if let Some(v) = inner.as_i64().filter(|&v| v > 0) {
        return Some(v.to_string());
    }
    None
}

pub(super) fn parse_portal_response(code: u32, results: &PropMap) -> PortalResponse {
    let session_handle = results.get("session_handle").and_then(|v| extract_nonempty_string(v));
    let mut streams = Vec::new();

    if let Some(streams_var) = results.get("streams") {
        let arr = unwrap_refarg_variant(streams_var);
        if let Some(entries) = arr.as_iter() {
            for entry in entries {
                let entry = unwrap_refarg_variant(entry);
                let Some(mut fields) = entry.as_iter() else {
                    continue;
                };
                let Some(node_id) = fields.next().and_then(extract_u32) else {
                    continue;
                };
                let mut info = PortalStreamInfo {
                    node_id,
                    pipewire_serial: None,
                    position: None,
                    size: None,
                    source_type: None,
                    mapping_id: None,
                };
                if let Some(props_arg) = fields.next() {
                    let props_arg = unwrap_refarg_variant(props_arg);
                    if let Some(mut kv) = props_arg.as_iter() {
                        while let (Some(k), Some(v)) = (kv.next(), kv.next()) {
                            let Some(key) = unwrap_refarg_variant(k).as_str() else {
                                continue;
                            };
                            match key {
                                "pipewire-serial" => info.pipewire_serial = extract_pipewire_serial(v),
                                "position" => info.position = extract_i32_pair(v),
                                "size" => info.size = extract_i32_pair(v),
                                "source_type" => info.source_type = extract_u32(v),
                                "mapping_id" => info.mapping_id = extract_nonempty_string(v),
                                "id" if info.mapping_id.is_none() => info.mapping_id = extract_nonempty_string(v),
                                _ => {}
                            }
                        }
                    }
                }
                streams.push(info);
            }
        }
    }

    PortalResponse { code, session_handle, streams }
}

fn unique_display_match(displays: &[DisplayInfo], predicate: impl Fn(&DisplayInfo) -> bool) -> Option<DisplayInfo> {
    let mut matches = displays.iter().filter(|d| predicate(d));
    let first = matches.next()?;
    if matches.next().is_none() { Some(first.clone()) } else { None }
}

fn display_scaled_position(display: &DisplayInfo) -> Option<(i32, i32)> {
    let scale = display.effective_scale_factor();
    let sx = (f64::from(display.x) * scale).round();
    let sy = (f64::from(display.y) * scale).round();
    if sx.is_finite()
        && sy.is_finite()
        && sx >= f64::from(i32::MIN)
        && sx <= f64::from(i32::MAX)
        && sy >= f64::from(i32::MIN)
        && sy <= f64::from(i32::MAX)
    {
        Some((sx as i32, sy as i32))
    } else {
        None
    }
}

fn display_matches_consistent_geometry(
    discovery: &DisplayDiscovery,
    display: &DisplayInfo,
    position: Option<(i32, i32)>,
    size: Option<(u32, u32)>,
) -> bool {
    let logical_pos = (display.x, display.y);
    let logical_size = (display.width, display.height);
    let physical_size = discovery.physical_size(display);
    let scaled_pos = display_scaled_position(display);

    match (position, size) {
        (Some(pos), Some(sz)) => {
            (pos == logical_pos && (sz == logical_size || sz == physical_size))
                || (scaled_pos == Some(pos) && sz == physical_size)
        }
        (Some(pos), None) => pos == logical_pos || scaled_pos == Some(pos),
        (None, Some(sz)) => sz == logical_size || sz == physical_size,
        (None, None) => true,
    }
}

/// Reconciles the monitor stream returned by `org.freedesktop.portal.ScreenCast::Start` against
/// Wayland `DisplayDiscovery` and the caller's requested `CaptureTarget`.
///
/// Every `CaptureTarget` (including `CaptureTarget::Primary`) requires the portal-selected monitor
/// to match the requested display identity so live input bound to `primary_for_input()` or an
/// explicit `DisplayInfo` never lands on a different monitor from the captured video stream.
pub(super) fn reconcile_portal_stream_display(
    discovery: &DisplayDiscovery,
    target: &CaptureTarget,
    stream: &PortalStreamInfo,
) -> Result<(DisplayInfo, (u32, u32)), PlatformError> {
    if discovery.displays.is_empty() {
        return Err(PlatformError::NoDisplay);
    }
    if discovery.coordinate_space != DisplayCoordinateSpace::Logical {
        return Err(PlatformError::Capture(
            "Wayland ScreenCast capture requires native Wayland display discovery (logical coordinates); \
             refusing to align PipeWire frames against X11/$DISPLAY fallback geometry"
                .into(),
        ));
    }
    if !discovery.has_portal_layout() {
        return Err(PlatformError::Capture("Cannot verify the native Wayland monitor layout".into()));
    }
    if let Some(source_type) = stream.source_type
        && source_type != SOURCE_TYPE_MONITOR
    {
        return Err(PlatformError::Capture(format!(
            "Wayland portal returned unsupported source_type={source_type} (only monitor capture is supported)"
        )));
    }
    let stream_size = match stream.size {
        Some((w, h)) if w > 0 && h > 0 => Some((w as u32, h as u32)),
        Some((w, h)) => {
            return Err(PlatformError::Capture(format!(
                "Wayland portal returned invalid stream size ({w}x{h}) for PipeWire node {}",
                stream.node_id
            )));
        }
        None => None,
    };

    if stream.mapping_id.is_none() && stream.position.is_none() && stream_size.is_some() && discovery.displays.len() > 1
    {
        return Err(PlatformError::Capture(format!(
            "Wayland portal stream (node={}, size={:?}) omitted both position and mapping_id on a \
             multi-monitor layout ({} outputs); refusing to accept an unlocated stream (e.g. KDE \
             region capture) as a specific monitor",
            stream.node_id,
            stream.size,
            discovery.displays.len()
        )));
    }

    let requested = resolve_capture_target(discovery, target)?;
    if let CaptureTarget::Display(expected) = target {
        verify_wayland_display_unchanged(expected, &requested)?;
    }

    // Match in strict precedence tiers without mixing logical and scaled-physical coordinate spaces
    // in the same pass, so mixed-DPI multi-monitor layouts never become falsely ambiguous.
    // If `mapping_id` names a known output whose geometry conflicts with the portal stream
    // metadata, fail immediately rather than falling through and binding a different output by
    // geometry.
    let matched_by_mapping = if let Some(mapping) = stream.mapping_id.as_deref() {
        let mut name_matches = discovery.displays.iter().filter(|d| d.name == mapping);
        match (name_matches.next(), name_matches.next()) {
            (Some(candidate), None) => {
                if display_matches_consistent_geometry(discovery, candidate, stream.position, stream_size) {
                    Some(candidate.clone())
                } else {
                    return Err(PlatformError::Capture(format!(
                        "Wayland portal stream (node={}, mapping_id={mapping:?}) identified output {:?} \
                         at ({}, {}) {}x{} (scale {}), which conflicts with portal stream metadata \
                         position={:?} size={:?}; refusing to fall back to geometry matching",
                        stream.node_id,
                        candidate.name,
                        candidate.x,
                        candidate.y,
                        candidate.width,
                        candidate.height,
                        candidate.effective_scale_factor(),
                        stream.position,
                        stream.size
                    )));
                }
            }
            (Some(_), Some(_)) => {
                return Err(PlatformError::Capture(format!(
                    "Wayland portal stream mapping_id={mapping:?} matched multiple discovered outputs; \
                     refusing ambiguous capture"
                )));
            }
            // Opaque non-connector mapping_id (for example Mutter's per-stream token): fall
            // through to geometry matching.
            (None, _) => None,
        }
    } else {
        None
    };

    let matched_by_pos_and_size = match (stream.position, stream_size) {
        (Some(pos), Some(size)) => {
            unique_display_match(&discovery.displays, |d| (d.x, d.y) == pos && (d.width, d.height) == size)
                .or_else(|| {
                    unique_display_match(&discovery.displays, |d| {
                        (d.x, d.y) == pos && discovery.physical_size(d) == size
                    })
                })
                .or_else(|| {
                    unique_display_match(&discovery.displays, |d| {
                        display_scaled_position(d) == Some(pos) && discovery.physical_size(d) == size
                    })
                })
        }
        _ => None,
    };

    let matched_by_pos = match (stream.position, stream_size) {
        (Some(pos), None) => unique_display_match(&discovery.displays, |d| (d.x, d.y) == pos)
            .or_else(|| unique_display_match(&discovery.displays, |d| display_scaled_position(d) == Some(pos))),
        _ => None,
    };

    let matched = matched_by_mapping
        .or(matched_by_pos_and_size)
        .or(matched_by_pos)
        .or_else(|| {
            if discovery.displays.len() == 1 && stream.mapping_id.is_none() && stream.position.is_none() {
                let only = &discovery.displays[0];
                match stream_size {
                    None => Some(only.clone()),
                    Some(sz) if sz == (only.width, only.height) || sz == discovery.physical_size(only) => {
                        Some(only.clone())
                    }
                    Some(_) => None,
                }
            } else {
                None
            }
        })
        .ok_or_else(|| {
            PlatformError::Capture(format!(
                "could not uniquely match Wayland portal stream (node={}, position={:?}, size={:?}, mapping_id={:?}) \
                 to any of {} discovered Wayland output(s); refusing ambiguous capture",
                stream.node_id,
                stream.position,
                stream.size,
                stream.mapping_id,
                discovery.displays.len()
            ))
        })?;

    if matched.id != requested.id || matched.name != requested.name {
        return Err(PlatformError::Capture(format!(
            "Wayland portal shared monitor {:?} (id={}), which does not match requested target {:?} (id={}); \
             select {:?} in the portal chooser so capture and input coordinates stay aligned",
            matched.name, matched.id, requested.name, requested.id, requested.name
        )));
    }

    let initial_source_size = discovery.physical_size(&matched);
    Ok((matched, initial_source_size))
}

/// Reconciles the stream a portal window lens gets from `org.freedesktop.portal.ScreenCast::Start`:
/// it must say it is a window (`source_type` 2), and the session stays bound to the display
/// `target` names, which input goes to. The portal reports a stream's `position` only for
/// monitors, and only once, so a window's is never trusted as where it lies on the desktop.
pub(super) fn reconcile_portal_window_stream(
    discovery: &DisplayDiscovery,
    target: &CaptureTarget,
    stream: &PortalStreamInfo,
) -> Result<DisplayInfo, PlatformError> {
    if discovery.displays.is_empty() {
        return Err(PlatformError::NoDisplay);
    }
    if discovery.coordinate_space != DisplayCoordinateSpace::Logical {
        return Err(PlatformError::Capture(
            "Wayland ScreenCast capture requires native Wayland display discovery (logical coordinates); \
             refusing to bind a portal window lens against X11/$DISPLAY fallback geometry"
                .into(),
        ));
    }
    if !discovery.has_portal_layout() {
        return Err(PlatformError::Capture("Cannot verify the native Wayland monitor layout".into()));
    }
    match stream.source_type {
        Some(SOURCE_TYPE_WINDOW) => {}
        Some(source_type) => {
            return Err(PlatformError::Capture(format!(
                "Wayland portal returned source_type={source_type} for a portal window lens (window capture is \
                 {SOURCE_TYPE_WINDOW}); refusing to stream a monitor or region as a window"
            )));
        }
        None => {
            return Err(PlatformError::Capture(format!(
                "Wayland portal stream (node={}) did not report its source_type, so it cannot be confirmed as \
                 a window; refusing it as a portal window lens",
                stream.node_id
            )));
        }
    }
    if let Some((w, h)) = stream.size
        && (w <= 0 || h <= 0)
    {
        return Err(PlatformError::Capture(format!(
            "Wayland portal returned invalid stream size ({w}x{h}) for PipeWire node {}",
            stream.node_id
        )));
    }
    let requested = resolve_capture_target(discovery, target)?;
    if let CaptureTarget::Display(expected) = target {
        verify_wayland_display_unchanged(expected, &requested)?;
    }
    Ok(requested)
}

/// Verifies that a monitor matched against live discovery still matches the bound display identity,
/// geometry, and scale factor so output moves, swaps, or HiDPI changes cannot silently diverge from
/// input coordinates.
pub(super) fn verify_wayland_display_unchanged(before: &DisplayInfo, after: &DisplayInfo) -> Result<(), PlatformError> {
    if !crate::same_session_display(before, after) {
        return Err(PlatformError::Capture(format!(
            "Wayland display layout changed while capturing: expected {:?} (id={}, {},{} {}x{} scale={}), \
             observed {:?} (id={}, {},{} {}x{} scale={}); reopen capture against the current layout",
            before.name,
            before.id,
            before.x,
            before.y,
            before.width,
            before.height,
            before.scale_factor,
            after.name,
            after.id,
            after.x,
            after.y,
            after.width,
            after.height,
            after.scale_factor,
        )));
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum PipeWireStreamPhase {
    Connecting,
    Paused,
    Streaming,
    Stopped,
    Failed(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum StreamStateEvent {
    Unconnected,
    Connecting,
    Paused,
    Streaming,
    Error,
}

#[derive(Debug)]
pub(super) struct SharedPipeWireState {
    pub(super) phase: PipeWireStreamPhase,
    pub(super) ever_connected: bool,
    pub(super) ever_streamed: bool,
    pub(super) latest_frame: Option<Arc<DecodedRgbaFrame>>,
    latest_at: Option<Instant>,
    newest_buffer_at: Option<Instant>,
    pub(super) frame_seq: u64,
    generation: u64,
    pub(super) portal_close_verified: bool,
    pub(super) producer_node_id: u32,
    pub(super) producer_serial: Option<String>,
    pub(super) consumer_node_id: Option<u32>,
}

impl SharedPipeWireState {
    pub(super) fn new() -> Self {
        Self {
            phase: PipeWireStreamPhase::Connecting,
            ever_connected: false,
            ever_streamed: false,
            latest_frame: None,
            latest_at: None,
            newest_buffer_at: None,
            frame_seq: 0,
            generation: 0,
            portal_close_verified: false,
            producer_node_id: 0,
            producer_serial: None,
            consumer_node_id: None,
        }
    }

    fn invalidate_frames(&mut self) {
        self.latest_frame = None;
        self.generation = self.generation.wrapping_add(1);
    }

    /// Applies a PipeWire stream state transition. Returns `true` when the PipeWire mainloop
    /// should quit immediately.
    pub(super) fn on_stream_state(&mut self, next: StreamStateEvent, error_detail: Option<&str>) -> bool {
        if matches!(self.phase, PipeWireStreamPhase::Stopped | PipeWireStreamPhase::Failed(_)) {
            return matches!(self.phase, PipeWireStreamPhase::Stopped | PipeWireStreamPhase::Failed(_));
        }
        match next {
            StreamStateEvent::Connecting => {
                self.invalidate_frames();
                self.ever_connected = true;
                self.phase = PipeWireStreamPhase::Connecting;
                false
            }
            StreamStateEvent::Paused => {
                self.invalidate_frames();
                self.ever_connected = true;
                self.phase = PipeWireStreamPhase::Paused;
                false
            }
            StreamStateEvent::Streaming => {
                self.ever_connected = true;
                self.ever_streamed = true;
                self.phase = PipeWireStreamPhase::Streaming;
                false
            }
            StreamStateEvent::Error => {
                let detail = error_detail.unwrap_or("unknown stream error");
                self.phase = PipeWireStreamPhase::Failed(format!("PipeWire stream error: {detail}"));
                self.latest_frame = None;
                true
            }
            StreamStateEvent::Unconnected => {
                if self.ever_connected || self.ever_streamed {
                    self.phase = PipeWireStreamPhase::Failed("PipeWire stream disconnected".into());
                    self.latest_frame = None;
                    true
                } else {
                    false
                }
            }
        }
    }

    /// Notes a buffer PipeWire delivered at `arrived`, before it is decoded.
    pub(super) fn on_buffer(&mut self, arrived: Instant) {
        self.newest_buffer_at = Some(arrived);
    }

    /// Whether the kept frame came from the newest buffer PipeWire delivered, so no later buffer
    /// was dropped or is still being decoded.
    fn latest_is_newest(&self) -> bool {
        self.latest_at.is_some() && self.latest_at == self.newest_buffer_at
    }

    /// Keeps `frame`, decoded from a buffer PipeWire delivered at `arrived`.
    pub(super) fn on_frame(&mut self, frame: DecodedRgbaFrame, arrived: Instant) {
        if self.phase != PipeWireStreamPhase::Streaming {
            return;
        }
        self.latest_frame = Some(Arc::new(frame));
        self.latest_at = Some(arrived);
        self.frame_seq = self.frame_seq.saturating_add(1);
    }

    pub(super) fn on_fatal_error(&mut self, message: String) -> bool {
        if matches!(self.phase, PipeWireStreamPhase::Stopped | PipeWireStreamPhase::Failed(_)) {
            return true;
        }
        self.phase = PipeWireStreamPhase::Failed(message);
        self.latest_frame = None;
        true
    }

    pub(super) fn on_stop(&mut self) {
        self.phase = PipeWireStreamPhase::Stopped;
        self.latest_frame = None;
    }
}

struct ConnectorSlotGuard;

impl Drop for ConnectorSlotGuard {
    fn drop(&mut self) {
        IN_FLIGHT_DBUS_CONNECTORS.fetch_sub(1, Ordering::AcqRel);
    }
}

fn acquire_connector_slot() -> Option<ConnectorSlotGuard> {
    let mut current = IN_FLIGHT_DBUS_CONNECTORS.load(Ordering::Acquire);
    loop {
        if current >= MAX_IN_FLIGHT_DBUS_CONNECTORS {
            return None;
        }
        match IN_FLIGHT_DBUS_CONNECTORS.compare_exchange_weak(current, current + 1, Ordering::AcqRel, Ordering::Acquire)
        {
            Ok(_) => return Some(ConnectorSlotGuard),
            Err(actual) => current = actual,
        }
    }
}

fn connect_session_bus_bounded(timeout: Duration) -> Result<DbusConnection, PlatformError> {
    let Some(slot) = acquire_connector_slot() else {
        return Err(PlatformError::Capture("too many stalled D-Bus session bus connection attempts in flight".into()));
    };
    let (tx, rx) = mpsc::channel();
    std::thread::Builder::new()
        .name("wayland-dbus-connect".into())
        .spawn(move || {
            let _slot = slot;
            let _ = tx.send(DbusConnection::new_session().map_err(|e| e.to_string()));
        })
        .map_err(|e| PlatformError::Capture(format!("failed to spawn D-Bus connect helper thread: {e}")))?;

    match rx.recv_timeout(timeout) {
        Ok(Ok(conn)) => Ok(conn),
        Ok(Err(err)) => Err(PlatformError::Capture(format!("failed to connect to D-Bus session bus: {err}"))),
        Err(mpsc::RecvTimeoutError::Timeout) => {
            Err(PlatformError::Capture("timed out connecting to D-Bus session bus".into()))
        }
        Err(mpsc::RecvTimeoutError::Disconnected) => {
            Err(PlatformError::Capture("D-Bus session bus connect helper exited unexpectedly".into()))
        }
    }
}

fn is_portal_owner_lost(expected_owner: &str, name: &str, old_owner: &str, new_owner: &str) -> bool {
    (name == PORTAL_BUS_NAME && old_owner == expected_owner && new_owner != expected_owner)
        || (name == expected_owner && new_owner.is_empty())
}

pub(super) fn is_dbus_object_absent_error(error_name: Option<&str>) -> bool {
    matches!(error_name, Some("org.freedesktop.DBus.Error.UnknownObject" | "org.freedesktop.DBus.Error.UnknownMethod"))
}

struct PortalOwnerWatch {
    portal_owner: String,
    portal_owner_lost: Arc<AtomicBool>,
    owner_match_token: Option<dbus::channel::Token>,
}

impl PortalOwnerWatch {
    fn start(conn: &DbusConnection, portal_owner: String) -> Result<Self, PlatformError> {
        let portal_owner_lost = Arc::new(AtomicBool::new(false));
        let lost_flag = Arc::clone(&portal_owner_lost);
        let expected_owner = portal_owner.clone();
        let owner_rule = MatchRule::new_signal(DBUS_BUS_NAME, "NameOwnerChanged")
            .with_sender(DBUS_BUS_NAME)
            .with_path(DBUS_OBJECT_PATH);
        let owner_token = conn
            .add_match(owner_rule, move |(name, old_owner, new_owner): (String, String, String), _, _| {
                if is_portal_owner_lost(&expected_owner, &name, &old_owner, &new_owner) {
                    lost_flag.store(true, Ordering::Release);
                }
                // Keep the match installed until teardown; returning `false` makes `dbus` perform
                // a synchronous 5-second `RemoveMatch` RPC inside `Connection::process()`.
                true
            })
            .map_err(|err| {
                PlatformError::Capture(format!(
                    "failed to subscribe to D-Bus NameOwnerChanged for portal owner monitoring: {err}"
                ))
            })?;
        Ok(Self { portal_owner, portal_owner_lost, owner_match_token: Some(owner_token) })
    }

    fn is_lost(&self) -> bool {
        self.portal_owner_lost.load(Ordering::Acquire)
    }

    fn remove(&mut self, conn: &DbusConnection) {
        if let Some(token) = self.owner_match_token.take() {
            let _ = conn.remove_match(token);
        }
    }
}

/// Drains all queued D-Bus messages up to `max_messages`, returning immediately as soon as a
/// terminal portal flag (`Session::Closed` / `NameOwnerChanged`) or bus error is observed.
/// Fails closed if `max_messages` are dispatched without emptying the queue so an unread
/// revocation cannot hide behind unrelated bus traffic.
pub(super) fn drain_dbus_until_empty(
    max_messages: usize,
    mut process_one: impl FnMut() -> Result<bool, String>,
    mut check_flags: impl FnMut() -> Option<String>,
) -> Option<String> {
    if let Some(reason) = check_flags() {
        return Some(reason);
    }
    for _ in 0..max_messages {
        match process_one() {
            Ok(true) => {
                if let Some(reason) = check_flags() {
                    return Some(reason);
                }
            }
            Ok(false) => return check_flags(),
            Err(err) => {
                return Some(format!("D-Bus session bus error while monitoring Wayland portal session: {err}"));
            }
        }
    }
    check_flags().or_else(|| {
        Some("D-Bus session bus exceeded pending message drain limit while checking portal session liveness".into())
    })
}

struct PortalSession {
    conn: DbusConnection,
    portal_owner: String,
    session_handle: dbus::Path<'static>,
    closed_by_portal: Arc<AtomicBool>,
    portal_owner_lost: Arc<AtomicBool>,
    closed_by_us: bool,
    close_verified: bool,
    closed_match_token: Option<dbus::channel::Token>,
    owner_match_token: Option<dbus::channel::Token>,
}

impl PortalSession {
    fn new(
        conn: DbusConnection,
        mut owner_watch: PortalOwnerWatch,
        session_handle: dbus::Path<'static>,
    ) -> Result<Self, PlatformError> {
        let closed_by_portal = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&closed_by_portal);
        let rule = MatchRule::new_signal(PORTAL_SESSION_IFACE, "Closed")
            .with_sender(owner_watch.portal_owner.clone())
            .with_path(session_handle.clone());
        let closed_token = match conn.add_match(rule, move |_: (), _, _| {
            flag.store(true, Ordering::Release);
            // Keep the match installed until teardown so `Connection::process(Duration::ZERO)`
            // never blocks on a synchronous `RemoveMatch` RPC during consent revocation.
            true
        }) {
            Ok(tok) => tok,
            Err(err) => {
                owner_watch.remove(&conn);
                return Err(PlatformError::Capture(format!("failed to subscribe to portal Session::Closed: {err}")));
            }
        };

        Ok(Self {
            conn,
            portal_owner: owner_watch.portal_owner,
            session_handle,
            closed_by_portal,
            portal_owner_lost: owner_watch.portal_owner_lost,
            closed_by_us: false,
            close_verified: false,
            closed_match_token: Some(closed_token),
            owner_match_token: owner_watch.owner_match_token.take(),
        })
    }

    fn check_terminal_flags(&self) -> Option<String> {
        if self.closed_by_portal.load(Ordering::Acquire) {
            return Some("Wayland portal ScreenCast session closed by compositor or user".into());
        }
        if self.portal_owner_lost.load(Ordering::Acquire) {
            return Some("XDG Desktop Portal service exited or lost ownership of the ScreenCast session".into());
        }
        None
    }

    fn poll_terminal_reason(&self) -> Option<String> {
        drain_dbus_until_empty(
            MAX_DBUS_DRAIN_MESSAGES,
            || self.conn.process(Duration::ZERO).map_err(|err| err.to_string()),
            || self.check_terminal_flags(),
        )
    }

    fn close(&mut self) -> bool {
        if self.closed_by_us {
            return self.close_verified;
        }
        self.closed_by_us = true;
        if let Some(token) = self.closed_match_token.take() {
            let _ = self.conn.remove_match(token);
        }
        if let Some(token) = self.owner_match_token.take() {
            let _ = self.conn.remove_match(token);
        }
        if self.closed_by_portal.load(Ordering::Acquire) {
            self.close_verified = true;
            return true;
        }
        if self.portal_owner_lost.load(Ordering::Acquire) {
            self.close_verified = false;
            return false;
        }
        // Target the original portal unique owner directly so a follow-up check cannot be answered
        // by a restarted portal instance and only an explicit object-absence reply verifies teardown.
        let proxy = self.conn.with_proxy(self.portal_owner.as_str(), self.session_handle.clone(), PORTAL_CLOSE_TIMEOUT);
        match proxy.method_call::<(), (), _, _>(PORTAL_SESSION_IFACE, "Close", ()) {
            Ok(()) => {
                self.close_verified = match proxy.method_call::<(), (), _, _>(PORTAL_SESSION_IFACE, "Close", ()) {
                    Err(err) => is_dbus_object_absent_error(err.name()),
                    Ok(()) => false,
                };
            }
            Err(err) => {
                tracing::debug!("XDG Desktop Portal Session::Close({}) returned: {err}", self.session_handle);
                self.close_verified = false;
            }
        }
        self.close_verified
    }
}

impl Drop for PortalSession {
    fn drop(&mut self) {
        let _ = self.close();
    }
}

fn close_portal_request(conn: &DbusConnection, portal_owner: &str, request_path: &dbus::Path<'static>) {
    let proxy = conn.with_proxy(portal_owner, request_path.clone(), PORTAL_CLOSE_TIMEOUT);
    let _ = proxy.method_call::<(), (), _, _>(PORTAL_REQUEST_IFACE, "Close", ());
}

#[allow(clippy::too_many_arguments)]
fn call_portal_request<A>(
    conn: &DbusConnection,
    portal_owner: &str,
    portal_owner_lost: &AtomicBool,
    session_closed: Option<&AtomicBool>,
    cancel: Option<&AtomicBool>,
    method: &'static str,
    handle_token: &str,
    rpc_timeout: Duration,
    response_timeout: Duration,
    args: A,
) -> Result<PortalResponse, PlatformError>
where
    A: arg::AppendAll,
{
    let expected_path = dbus::Path::new(portal_request_object_path(&conn.unique_name(), handle_token))
        .map_err(|e| PlatformError::Capture(format!("invalid portal request path: {e}")))?
        .into_static();

    let slot: Arc<Mutex<Option<PortalResponse>>> = Arc::new(Mutex::new(None));
    let slot_cb = Arc::clone(&slot);
    let rule = MatchRule::new_signal(PORTAL_REQUEST_IFACE, "Response")
        .with_sender(portal_owner.to_owned())
        .with_path(expected_path.clone());
    let primary_token = conn
        .add_match(rule, move |(code, results): (u32, PropMap), _, _| {
            let parsed = parse_portal_response(code, &results);
            if let Ok(mut guard) = slot_cb.lock() {
                *guard = Some(parsed);
            }
            false
        })
        .map_err(|e| {
            PlatformError::Capture(format!("failed to subscribe to portal Request::Response for {method}: {e}"))
        })?;

    let proxy = conn.with_proxy(portal_owner, PORTAL_OBJECT_PATH, rpc_timeout);
    let returned_path: dbus::Path<'static> = match proxy.method_call(PORTAL_SCREENCAST_IFACE, method, args) {
        Ok((path,)) => path,
        Err(err) => {
            let _ = conn.remove_match(primary_token);
            return Err(PlatformError::Capture(format!("XDG Desktop Portal ScreenCast.{method} failed: {err}")));
        }
    };

    let mut fallback_token = None;
    if returned_path != expected_path {
        let slot_fb = Arc::clone(&slot);
        let fb_rule = MatchRule::new_signal(PORTAL_REQUEST_IFACE, "Response")
            .with_sender(portal_owner.to_owned())
            .with_path(returned_path.clone());
        match conn.add_match(fb_rule, move |(code, results): (u32, PropMap), _, _| {
            let parsed = parse_portal_response(code, &results);
            if let Ok(mut guard) = slot_fb.lock() {
                *guard = Some(parsed);
            }
            false
        }) {
            Ok(tok) => fallback_token = Some(tok),
            Err(err) => {
                let _ = conn.remove_match(primary_token);
                close_portal_request(conn, portal_owner, &returned_path);
                return Err(PlatformError::Capture(format!(
                    "failed to subscribe to portal Request::Response on returned path {returned_path}: {err}"
                )));
            }
        }
    }

    let deadline = Instant::now() + response_timeout;
    let outcome = loop {
        if let Ok(mut guard) = slot.lock()
            && let Some(resp) = guard.take()
        {
            break Ok(resp);
        }
        if portal_owner_lost.load(Ordering::Acquire) {
            break Err(PlatformError::Capture(format!(
                "XDG Desktop Portal service exited while waiting for ScreenCast.{method} response"
            )));
        }
        if session_closed.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            break Err(PlatformError::Capture(format!(
                "Wayland portal ScreenCast session closed while waiting for ScreenCast.{method} response"
            )));
        }
        if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            close_portal_request(conn, portal_owner, &returned_path);
            break Err(PlatformError::Capture(format!(
                "capture shutdown interrupted XDG Desktop Portal ScreenCast.{method}"
            )));
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            close_portal_request(conn, portal_owner, &returned_path);
            break Err(PlatformError::Capture(format!(
                "timed out waiting for XDG Desktop Portal ScreenCast.{method} response"
            )));
        }
        if let Err(err) = conn.process(remaining.min(DBUS_WAIT_SLICE)) {
            close_portal_request(conn, portal_owner, &returned_path);
            break Err(PlatformError::Capture(format!(
                "D-Bus error while waiting for XDG Desktop Portal ScreenCast.{method} response: {err}"
            )));
        }
    };

    let _ = conn.remove_match(primary_token);
    if let Some(tok) = fallback_token {
        let _ = conn.remove_match(tok);
    }
    outcome
}

fn format_portal_failure_code(method: &str, code: u32) -> PlatformError {
    match code {
        1 => PlatformError::Capture(format!(
            "Wayland screen sharing was cancelled by the user during XDG Desktop Portal ScreenCast.{method}"
        )),
        2 => PlatformError::Capture(format!(
            "XDG Desktop Portal ScreenCast.{method} ended with a portal error (response=2); \
             verify xdg-desktop-portal and your compositor portal backend are running"
        )),
        other => PlatformError::Capture(format!(
            "XDG Desktop Portal ScreenCast.{method} failed with unexpected response code {other}"
        )),
    }
}

struct OpenedPortalStream {
    session: PortalSession,
    stream: PortalStreamInfo,
    pipewire_fd: OwnedFd,
}

pub(super) fn validate_portal_stream_for_version(
    portal_version: Option<u32>,
    stream: &PortalStreamInfo,
) -> Result<(), PlatformError> {
    if portal_version.unwrap_or(0) >= 6
        && stream.pipewire_serial.as_deref().filter(|s| !s.is_empty() && *s != "0").is_none()
    {
        return Err(PlatformError::Capture(format!(
            "XDG Desktop Portal ScreenCast v{} returned stream (node={}) without a valid pipewire-serial; \
             refusing to fall back to a recyclable numeric PipeWire node ID",
            portal_version.unwrap_or(6),
            stream.node_id
        )));
    }
    Ok(())
}

fn open_portal_screencast(
    source: CaptureSource,
    cancel: Option<&AtomicBool>,
) -> Result<OpenedPortalStream, PlatformError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(PlatformError::Capture("capture shutdown cancelled Wayland portal startup".into()));
    }
    let conn = connect_session_bus_bounded(PORTAL_CONNECT_TIMEOUT)?;

    let dbus_proxy = conn.with_proxy(DBUS_BUS_NAME, DBUS_OBJECT_PATH, PORTAL_RPC_TIMEOUT);
    // Activate `org.freedesktop.portal.Desktop` if it is bus-activated on demand, then resolve and
    // pin its unique owner BEFORE querying ScreenCast properties so `version` and capabilities
    // come from the exact portal instance that owns the session.
    let _ = dbus_proxy.method_call::<(u32,), _, _, _>(DBUS_BUS_NAME, "StartServiceByName", (PORTAL_BUS_NAME, 0u32));
    let (portal_owner,): (String,) =
        dbus_proxy.method_call(DBUS_BUS_NAME, "GetNameOwner", (PORTAL_BUS_NAME,)).map_err(|e| {
            PlatformError::Capture(format!(
                "XDG Desktop Portal ScreenCast interface is unavailable on the session bus ({e}); \
                 ensure xdg-desktop-portal and a compositor backend (gnome/kde/wlr) are running"
            ))
        })?;

    // Monitor portal owner loss from before `GetAll` and `CreateSession` so a portal exit during
    // any request (including the 120s interactive `Start` consent wait) fails promptly.
    let mut owner_watch = PortalOwnerWatch::start(&conn, portal_owner)?;

    let portal_proxy = conn.with_proxy(owner_watch.portal_owner.as_str(), PORTAL_OBJECT_PATH, PORTAL_RPC_TIMEOUT);
    let (props,): (PropMap,) =
        match portal_proxy.method_call(DBUS_PROPERTIES_IFACE, "GetAll", (PORTAL_SCREENCAST_IFACE,)) {
            Ok(props) => props,
            Err(e) => {
                owner_watch.remove(&conn);
                return Err(PlatformError::Capture(format!(
                    "XDG Desktop Portal ScreenCast interface is unavailable on the session bus ({e}); \
                     ensure xdg-desktop-portal and a compositor backend (gnome/kde/wlr) are running"
                )));
            }
        };

    let version = props.get("version").and_then(|v| extract_u32(v));
    let available_source_types = props.get("AvailableSourceTypes").and_then(|v| extract_u32(v));
    let available_cursor_modes = props.get("AvailableCursorModes").and_then(|v| extract_u32(v));
    let source_types = match select_source_types(available_source_types, source) {
        Ok(types) => types,
        Err(err) => {
            owner_watch.remove(&conn);
            return Err(err);
        }
    };

    // 1. CreateSession
    let create_token = next_handle_token("create");
    let session_token = next_handle_token("session");
    let mut create_opts: PropMap = HashMap::new();
    create_opts.insert("handle_token".into(), Variant(Box::new(create_token.clone())));
    create_opts.insert("session_handle_token".into(), Variant(Box::new(session_token)));

    let create_resp = match call_portal_request(
        &conn,
        &owner_watch.portal_owner,
        &owner_watch.portal_owner_lost,
        None,
        cancel,
        "CreateSession",
        &create_token,
        PORTAL_RPC_TIMEOUT,
        PORTAL_RPC_TIMEOUT,
        (create_opts,),
    ) {
        Ok(resp) => resp,
        Err(err) => {
            owner_watch.remove(&conn);
            return Err(err);
        }
    };
    if create_resp.code != 0 {
        owner_watch.remove(&conn);
        return Err(format_portal_failure_code("CreateSession", create_resp.code));
    }
    let session_handle_str = match create_resp.session_handle {
        Some(handle) => handle,
        None => {
            owner_watch.remove(&conn);
            return Err(PlatformError::Capture("XDG Desktop Portal CreateSession returned no session_handle".into()));
        }
    };
    let session_handle = match dbus::Path::new(session_handle_str) {
        Ok(path) => path.into_static(),
        Err(err) => {
            owner_watch.remove(&conn);
            return Err(PlatformError::Capture(format!("invalid portal session_handle path: {err}")));
        }
    };
    if owner_watch.is_lost() {
        owner_watch.remove(&conn);
        return Err(PlatformError::Capture("XDG Desktop Portal service exited after CreateSession".into()));
    }

    // Wrap the session immediately so every subsequent error calls Session::Close() on drop.
    let session = PortalSession::new(conn, owner_watch, session_handle)?;

    // 2. SelectSources
    let select_token = next_handle_token("select");
    let select_opts = select_sources_options(&select_token, source_types, available_cursor_modes, version);

    let select_resp = call_portal_request(
        &session.conn,
        &session.portal_owner,
        &session.portal_owner_lost,
        Some(&session.closed_by_portal),
        cancel,
        "SelectSources",
        &select_token,
        PORTAL_RPC_TIMEOUT,
        PORTAL_RPC_TIMEOUT,
        (session.session_handle.clone(), select_opts),
    )?;
    if select_resp.code != 0 {
        return Err(format_portal_failure_code("SelectSources", select_resp.code));
    }

    // 3. Start (may block awaiting user consent on GNOME/KDE)
    let start_token = next_handle_token("start");
    let mut start_opts: PropMap = HashMap::new();
    start_opts.insert("handle_token".into(), Variant(Box::new(start_token.clone())));
    let start_resp = call_portal_request(
        &session.conn,
        &session.portal_owner,
        &session.portal_owner_lost,
        Some(&session.closed_by_portal),
        cancel,
        "Start",
        &start_token,
        PORTAL_RPC_TIMEOUT,
        PORTAL_START_TIMEOUT,
        (session.session_handle.clone(), "", start_opts),
    )?;
    if start_resp.code != 0 {
        return Err(format_portal_failure_code("Start", start_resp.code));
    }
    let stream = start_resp.streams.into_iter().next().ok_or_else(|| {
        PlatformError::Capture("XDG Desktop Portal ScreenCast.Start returned no PipeWire streams".into())
    })?;
    validate_portal_stream_for_version(version, &stream)?;

    // 4. OpenPipeWireRemote
    let empty_opts: PropMap = HashMap::new();
    let open_proxy = session.conn.with_proxy(session.portal_owner.as_str(), PORTAL_OBJECT_PATH, PORTAL_RPC_TIMEOUT);
    let (dbus_fd,): (arg::OwnedFd,) = open_proxy
        .method_call(PORTAL_SCREENCAST_IFACE, "OpenPipeWireRemote", (session.session_handle.clone(), empty_opts))
        .map_err(|e| PlatformError::Capture(format!("XDG Desktop Portal OpenPipeWireRemote failed: {e}")))?;
    // SAFETY: `dbus::arg::OwnedFd::into_fd()` transfers unique ownership of the received PipeWire
    // remote fd without closing it, and we immediately take ownership in `std::os::fd::OwnedFd`.
    let pipewire_fd = unsafe { OwnedFd::from_raw_fd(dbus_fd.into_fd()) };

    Ok(OpenedPortalStream { session, stream, pipewire_fd })
}

fn serialize_pod_object(obj: &Object) -> Result<Vec<u8>, PlatformError> {
    PodSerializer::serialize(Cursor::new(Vec::new()), &Value::Object(obj.clone()))
        .map(|(cursor, _)| cursor.into_inner())
        .map_err(|e| PlatformError::Capture(format!("failed to serialize PipeWire SPA pod: {e}")))
}

fn build_enum_format_pod() -> Result<Vec<u8>, PlatformError> {
    let obj = Object {
        type_: SpaTypes::ObjectParamFormat.as_raw(),
        id: ParamType::EnumFormat.as_raw(),
        properties: vec![
            Property {
                key: FormatProperties::MediaType.as_raw(),
                flags: PropertyFlags::empty(),
                value: Value::Id(Id(MediaType::Video.as_raw())),
            },
            Property {
                key: FormatProperties::MediaSubtype.as_raw(),
                flags: PropertyFlags::empty(),
                value: Value::Id(Id(MediaSubtype::Raw.as_raw())),
            },
            Property {
                key: FormatProperties::VideoFormat.as_raw(),
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Id(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Enum {
                        default: Id(VideoFormat::BGRx.as_raw()),
                        alternatives: vec![
                            Id(VideoFormat::BGRx.as_raw()),
                            Id(VideoFormat::BGRA.as_raw()),
                            Id(VideoFormat::RGBx.as_raw()),
                            Id(VideoFormat::RGBA.as_raw()),
                        ],
                    },
                ))),
            },
            Property {
                key: FormatProperties::VideoSize.as_raw(),
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Rectangle(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Rectangle { width: 1280, height: 720 },
                        min: Rectangle { width: 1, height: 1 },
                        max: Rectangle { width: 8192, height: 8192 },
                    },
                ))),
            },
            Property {
                key: FormatProperties::VideoFramerate.as_raw(),
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Fraction(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range {
                        default: Fraction { num: 30, denom: 1 },
                        min: Fraction { num: 0, denom: 1 },
                        max: Fraction { num: 120, denom: 1 },
                    },
                ))),
            },
        ],
    };
    serialize_pod_object(&obj)
}

fn build_buffers_param_pod() -> Result<Vec<u8>, PlatformError> {
    let cpu_data_types = (1i32 << DataType::MemPtr.as_raw()) | (1i32 << DataType::MemFd.as_raw());
    let obj = Object {
        type_: SpaTypes::ObjectParamBuffers.as_raw(),
        id: ParamType::Buffers.as_raw(),
        properties: vec![
            Property {
                key: spa_sys::SPA_PARAM_BUFFERS_buffers,
                flags: PropertyFlags::empty(),
                value: Value::Choice(ChoiceValue::Int(Choice(
                    ChoiceFlags::empty(),
                    ChoiceEnum::Range { default: 4, min: 2, max: 8 },
                ))),
            },
            Property {
                key: spa_sys::SPA_PARAM_BUFFERS_dataType,
                flags: PropertyFlags::empty(),
                value: Value::Int(cpu_data_types),
            },
        ],
    };
    serialize_pod_object(&obj)
}

fn build_meta_crop_param_pod() -> Result<Vec<u8>, PlatformError> {
    let obj = Object {
        type_: SpaTypes::ObjectParamMeta.as_raw(),
        id: ParamType::Meta.as_raw(),
        properties: vec![
            Property {
                key: spa_sys::SPA_PARAM_META_type,
                flags: PropertyFlags::empty(),
                value: Value::Id(Id(spa_sys::SPA_META_VideoCrop)),
            },
            Property {
                key: spa_sys::SPA_PARAM_META_size,
                flags: PropertyFlags::empty(),
                value: Value::Int(std::mem::size_of::<spa_sys::spa_meta_region>() as i32),
            },
        ],
    };
    serialize_pod_object(&obj)
}

/// RAII read-only `mmap` view of a PipeWire `SPA_DATA_MemFd` plane.
///
/// PipeWire 1.4+ maps `MemFd` buffers under `PW_STREAM_FLAG_MAP_BUFFERS` using the producer's
/// `spa_data.flags`. Portals that leave `SPA_DATA_FLAG_READABLE` unset (including
/// `xdg-desktop-portal-wlr` 0.7/0.8) receive a `PROT_NONE` mapping from PipeWire whose raw pointer
/// is non-null and triggers `SIGSEGV` (`SEGV_ACCERR`) on read. When `READABLE` is not set (or no
/// mapping is attached), we validate the backing file size with `fstat` and map the fd `PROT_READ`
/// ourselves for the duration of frame decoding.
struct MappedMemFd {
    ptr: *mut libc::c_void,
    map_len: usize,
    offset_in_map: usize,
    data_len: usize,
}

impl MappedMemFd {
    fn map_readonly(fd: libc::c_int, map_offset: u32, max_size: u32) -> Result<Self, PlatformError> {
        if fd < 0 {
            return Err(PlatformError::Capture(format!("PipeWire MemFd plane has invalid fd {fd}")));
        }
        let data_len = usize::try_from(max_size)
            .map_err(|_| PlatformError::Capture(format!("PipeWire MemFd maxsize {max_size} exceeds usize")))?;
        if data_len == 0 {
            return Err(PlatformError::Capture("PipeWire MemFd plane has zero maxsize".into()));
        }
        let offset = u64::from(map_offset);
        let required_end = offset.checked_add(u64::from(max_size)).ok_or_else(|| {
            PlatformError::Capture(format!(
                "PipeWire MemFd range overflow (mapoffset={map_offset}, maxsize={max_size})"
            ))
        })?;

        let mut stat: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: `fstat` writes into our stack-allocated `libc::stat` for `fd`.
        if unsafe { libc::fstat(fd, &mut stat) } != 0 {
            let err = std::io::Error::last_os_error();
            return Err(PlatformError::Capture(format!("fstat failed on PipeWire MemFd {fd}: {err}")));
        }
        let file_size = u64::try_from(stat.st_size).unwrap_or(0);
        if file_size < required_end {
            return Err(PlatformError::Capture(format!(
                "PipeWire MemFd {fd} backing size {file_size} is smaller than required range {offset}..{required_end}"
            )));
        }

        // SAFETY: `sysconf(_SC_PAGESIZE)` is thread-safe and returns the system page size.
        let page_size_raw = unsafe { libc::sysconf(libc::_SC_PAGESIZE) };
        let page_size = u64::try_from(page_size_raw).ok().filter(|&p| p > 0).unwrap_or(4096);
        let offset_in_map_u64 = offset % page_size;
        let aligned_offset = offset - offset_in_map_u64;
        let offset_in_map = usize::try_from(offset_in_map_u64)
            .map_err(|_| PlatformError::Capture("PipeWire MemFd page offset exceeds usize".into()))?;
        let map_len = data_len
            .checked_add(offset_in_map)
            .ok_or_else(|| PlatformError::Capture("PipeWire MemFd mmap length overflow".into()))?;
        let off_t = libc::off_t::try_from(aligned_offset)
            .map_err(|_| PlatformError::Capture("PipeWire MemFd aligned offset exceeds off_t".into()))?;

        // SAFETY: `fd` is validated >= 0 with backing size >= `aligned_offset + map_len`, and
        // `aligned_offset` is page-aligned. The returned mapping is unmapped in `Drop`.
        let ptr = unsafe { libc::mmap(std::ptr::null_mut(), map_len, libc::PROT_READ, libc::MAP_SHARED, fd, off_t) };
        if ptr == libc::MAP_FAILED {
            let err = std::io::Error::last_os_error();
            return Err(PlatformError::Capture(format!("mmap(PROT_READ) failed on PipeWire MemFd {fd}: {err}")));
        }

        Ok(Self { ptr, map_len, offset_in_map, data_len })
    }

    fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.ptr` is a valid `PROT_READ` mapping of `self.map_len` bytes, and
        // `self.offset_in_map + self.data_len == self.map_len` with backing file size verified.
        unsafe { std::slice::from_raw_parts((self.ptr as *const u8).add(self.offset_in_map), self.data_len) }
    }
}

impl Drop for MappedMemFd {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.map_len` come directly from a successful `libc::mmap`.
        unsafe {
            let _ = libc::munmap(self.ptr, self.map_len);
        }
    }
}

#[derive(Default)]
struct StreamFormatState {
    format: Option<SpaPixelFormat>,
    width: u32,
    height: u32,
}

impl StreamFormatState {
    fn set_format(
        &mut self,
        shared: &(Mutex<SharedPipeWireState>, Condvar),
        param: Option<&Pod>,
    ) -> Result<(), String> {
        *self = Self::default();
        if let Ok(mut guard) = shared.0.lock() {
            guard.invalidate_frames();
        }
        shared.1.notify_all();

        let Some(pod) = param else {
            return Ok(());
        };
        if !matches!(parse_format(pod), Ok((MediaType::Video, MediaSubtype::Raw))) {
            return Ok(());
        }
        let mut info = VideoInfoRaw::new();
        if let Err(err) = info.parse(pod) {
            tracing::warn!("Failed to parse PipeWire VideoInfoRaw format: {err}");
            return Ok(());
        }
        let pix_fmt = SpaPixelFormat::from_spa(info.format())
            .ok_or_else(|| format!("unsupported PipeWire video pixel format: {:?}", info.format()))?;
        let rect = info.size();
        if rect.width == 0 || rect.height == 0 {
            tracing::warn!("Ignoring PipeWire VideoInfoRaw with zero size ({}x{})", rect.width, rect.height);
            return Ok(());
        }
        self.format = Some(pix_fmt);
        self.width = rect.width;
        self.height = rect.height;
        Ok(())
    }
}

enum PwCommand {
    Quit,
    /// Synchronously drains queued D-Bus portal signals (`Session::Closed`, `NameOwnerChanged`,
    /// bus errors) on the PipeWire worker thread before `capture_rgba()` returns a frame.
    PollPortal(mpsc::SyncSender<Option<String>>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct VerifiedPipeWireProducer {
    pub(super) node_id: u32,
    pub(super) serial: Option<String>,
}

/// Validates a PipeWire `Node` global discovered on the portal-provided remote before connecting.
///
/// Rejects non-video-source nodes and camera hardware (`v4l2`, `libcamera`, `media.role=Camera`)
/// so a recycled numeric node ID on ScreenCast v5 cannot silently bind a camera or audio node,
/// and promotes the node's immutable `object.serial` for `PW_KEY_TARGET_OBJECT` binding.
pub(super) fn validate_pipewire_producer_node(
    global_id: u32,
    media_class: Option<&str>,
    media_role: Option<&str>,
    device_api: Option<&str>,
    object_serial: Option<&str>,
    expected_serial: Option<&str>,
) -> Result<VerifiedPipeWireProducer, PlatformError> {
    let class = media_class.map(str::trim).unwrap_or("");
    let is_video_source =
        class == "Video/Source" || class.starts_with("Video/Source/") || class == "Stream/Output/Video";
    if !is_video_source {
        return Err(PlatformError::Capture(format!(
            "PipeWire node {global_id} has media.class={media_class:?}, expected a Video/Source or Stream/Output/Video screencast producer"
        )));
    }
    if media_role.is_some_and(|r| r.eq_ignore_ascii_case("Camera"))
        || device_api.is_some_and(|api| api.eq_ignore_ascii_case("v4l2") || api.eq_ignore_ascii_case("libcamera"))
    {
        return Err(PlatformError::Capture(format!(
            "PipeWire node {global_id} is a camera device (media.role={media_role:?}, device.api={device_api:?}); refusing to bind it as a ScreenCast monitor"
        )));
    }
    let normalized_serial = object_serial.map(str::trim).filter(|s| !s.is_empty() && *s != "0").map(str::to_owned);
    if let Some(expected) = expected_serial
        && normalized_serial.as_deref() != Some(expected)
    {
        return Err(PlatformError::Capture(format!(
            "PipeWire node {global_id} object.serial={normalized_serial:?} did not match portal pipewire-serial={expected:?}"
        )));
    }
    Ok(VerifiedPipeWireProducer { node_id: global_id, serial: normalized_serial })
}

/// Selects the PipeWire stream target arguments from portal stream metadata.
///
/// ScreenCast v6+ provides `pipewire-serial` (`object.serial`), which is monotonically increasing
/// and never reused; when present (or resolved from the verified PipeWire registry global) we bind
/// via `PW_KEY_TARGET_OBJECT` and pass `PW_ID_ANY` (`None`) instead of a recyclable numeric ID.
pub(super) fn select_pipewire_stream_target(stream: &PortalStreamInfo) -> (Option<u32>, Option<&str>) {
    match stream.pipewire_serial.as_deref().filter(|s| !s.is_empty() && *s != "0") {
        Some(serial) => (None, Some(serial)),
        None => (Some(stream.node_id), None),
    }
}

/// Discovers and validates the portal's PipeWire producer node in the registry before connecting.
///
/// ScreenCast v6+ portals supply an immutable `pipewire-serial` (`object.serial`), which gives
/// end-to-end producer identity from `Start` through `PW_KEY_TARGET_OBJECT`. ScreenCast v5 portals
/// (including Ubuntu 24.04's `xdg-desktop-portal` 1.18.4 and `xdg-desktop-portal-wlr` 0.7.1) do
/// not emit `pipewire-serial`; retaining v5 compatibility is required for those desktops and the
/// headless lab, so we verify node type/media.class, reject cameras, re-drain `Session::Closed`,
/// promote the discovered `object.serial` for `target.object`, and watch `global_remove`.
fn discover_and_verify_producer_node(
    mainloop: &pw::main_loop::MainLoopRc,
    core: &pw::core::CoreRc,
    registry: &pw::registry::RegistryRc,
    stream_info: &PortalStreamInfo,
    should_quit: &std::rc::Rc<std::cell::Cell<bool>>,
) -> Result<VerifiedPipeWireProducer, PlatformError> {
    let expected_id = stream_info.node_id;
    let expected_serial = stream_info.pipewire_serial.clone();
    let discovered: std::rc::Rc<std::cell::RefCell<Option<Result<VerifiedPipeWireProducer, PlatformError>>>> =
        std::rc::Rc::new(std::cell::RefCell::new(None));
    let discovered_global = std::rc::Rc::clone(&discovered);
    let expected_serial_global = expected_serial.clone();

    let sync_reg_listener = registry
        .add_listener_local()
        .global(move |global| {
            if global.type_ != ObjectType::Node {
                return;
            }
            let props = global.props;
            let object_serial = props.and_then(|p| p.get("object.serial"));
            let matches = match expected_serial_global.as_deref() {
                Some(serial) => object_serial.map(str::trim) == Some(serial),
                None => global.id == expected_id,
            };
            if !matches {
                return;
            }
            let media_class = props.and_then(|p| p.get("media.class"));
            let media_role = props.and_then(|p| p.get("media.role"));
            let device_api = props.and_then(|p| p.get("device.api"));
            let validated = validate_pipewire_producer_node(
                global.id,
                media_class,
                media_role,
                device_api,
                object_serial,
                expected_serial_global.as_deref(),
            );
            *discovered_global.borrow_mut() = Some(validated);
        })
        .register();

    let sync_seq = core
        .sync(0)
        .map_err(|e| PlatformError::Capture(format!("failed to sync PipeWire registry over portal fd: {e}")))?;
    let sync_done = std::rc::Rc::new(std::cell::Cell::new(false));
    let sync_done_cb = std::rc::Rc::clone(&sync_done);
    let mainloop_done = mainloop.clone();
    let sync_core_listener = core
        .add_listener_local()
        .done(move |id, seq| {
            if id == pw::core::PW_ID_CORE && seq == sync_seq {
                sync_done_cb.set(true);
                mainloop_done.quit();
            }
        })
        .register();

    let timed_out = std::rc::Rc::new(std::cell::Cell::new(false));
    let timed_out_cb = std::rc::Rc::clone(&timed_out);
    let mainloop_timeout = mainloop.clone();
    let sync_timer = mainloop.loop_().add_timer(move |_| {
        timed_out_cb.set(true);
        mainloop_timeout.quit();
    });
    let _ = sync_timer.update_timer(Some(PIPEWIRE_REGISTRY_SYNC_TIMEOUT), None);

    if !should_quit.get() {
        mainloop.run();
    }

    drop(sync_timer);
    drop(sync_core_listener);
    drop(sync_reg_listener);

    if should_quit.get() {
        return Err(PlatformError::Capture("Wayland PipeWire capture stopped during registry sync".into()));
    }
    if timed_out.get() && !sync_done.get() {
        return Err(PlatformError::Capture(format!(
            "timed out syncing PipeWire registry for portal node {expected_id} (serial={expected_serial:?})"
        )));
    }
    match discovered.borrow_mut().take() {
        Some(Ok(verified)) => Ok(verified),
        Some(Err(err)) => Err(err),
        None => Err(PlatformError::Capture(format!(
            "portal PipeWire producer node {expected_id} (serial={expected_serial:?}) was not found in the PipeWire registry"
        ))),
    }
}

fn run_pipewire_worker(
    stream_info: PortalStreamInfo,
    pipewire_fd: OwnedFd,
    session: PortalSession,
    shared: Arc<(Mutex<SharedPipeWireState>, Condvar)>,
    cmd_rx: pw::channel::Receiver<PwCommand>,
) {
    PIPEWIRE_INIT.call_once(pw::init);
    let session = std::rc::Rc::new(std::cell::RefCell::new(Some(session)));
    let session_for_run = std::rc::Rc::clone(&session);

    let result: Result<(), PlatformError> = (|| {
        if let Some(reason) = session_for_run.borrow().as_ref().and_then(PortalSession::poll_terminal_reason) {
            return Err(PlatformError::Capture(reason));
        }

        let mainloop = pw::main_loop::MainLoopRc::new(None)
            .map_err(|e| PlatformError::Capture(format!("failed to create PipeWire mainloop: {e}")))?;
        let context = pw::context::ContextRc::new(&mainloop, None)
            .map_err(|e| PlatformError::Capture(format!("failed to create PipeWire context: {e}")))?;
        let core = context
            .connect_fd_rc(pipewire_fd, None)
            .map_err(|e| PlatformError::Capture(format!("failed to connect PipeWire core over portal fd: {e}")))?;
        let registry = core
            .get_registry_rc()
            .map_err(|e| PlatformError::Capture(format!("failed to obtain PipeWire registry over portal fd: {e}")))?;

        let should_quit = std::rc::Rc::new(std::cell::Cell::new(false));
        let mainloop_cmd = mainloop.clone();
        let should_quit_cmd = std::rc::Rc::clone(&should_quit);
        let session_cmd = std::rc::Rc::clone(&session_for_run);
        let shared_cmd = Arc::clone(&shared);
        let _cmd_attached = cmd_rx.attach(mainloop.loop_(), move |cmd| match cmd {
            PwCommand::Quit => {
                should_quit_cmd.set(true);
                mainloop_cmd.quit();
            }
            PwCommand::PollPortal(reply_tx) => {
                let terminal_reason = session_cmd.borrow().as_ref().and_then(PortalSession::poll_terminal_reason);
                if let Some(reason) = terminal_reason {
                    let (lock, cvar) = &*shared_cmd;
                    let quit =
                        if let Ok(mut guard) = lock.lock() { guard.on_fatal_error(reason.clone()) } else { true };
                    cvar.notify_all();
                    if quit {
                        should_quit_cmd.set(true);
                        mainloop_cmd.quit();
                    }
                    let _ = reply_tx.send(Some(reason));
                } else {
                    let _ = reply_tx.send(None);
                }
            }
        });

        let shared_core = Arc::clone(&shared);
        let mainloop_core = mainloop.clone();
        let should_quit_core = std::rc::Rc::clone(&should_quit);
        let _core_listener = core
            .add_listener_local()
            .error(move |id, _seq, res, message| {
                tracing::warn!("PipeWire core error (id={id}, res={res}): {message}");
                if id == pw::core::PW_ID_CORE || res == -libc::EPIPE || res == -libc::ECONNRESET {
                    let (lock, cvar) = &*shared_core;
                    let quit = if let Ok(mut guard) = lock.lock() {
                        guard.on_fatal_error(format!("PipeWire core error ({res}): {message}"))
                    } else {
                        true
                    };
                    cvar.notify_all();
                    if quit {
                        should_quit_core.set(true);
                        mainloop_core.quit();
                    }
                }
            })
            .register();

        // Discover and validate the portal's PipeWire producer node BEFORE connecting our stream,
        // and re-poll the portal session so a dead/replaced producer cannot be attached.
        let verified_producer =
            discover_and_verify_producer_node(&mainloop, &core, &registry, &stream_info, &should_quit)?;
        if let Some(reason) = session_for_run.borrow().as_ref().and_then(PortalSession::poll_terminal_reason) {
            return Err(PlatformError::Capture(reason));
        }

        let effective_stream_info = PortalStreamInfo {
            node_id: verified_producer.node_id,
            pipewire_serial: verified_producer.serial.clone().or_else(|| stream_info.pipewire_serial.clone()),
            ..stream_info.clone()
        };
        if let Ok(mut guard) = shared.0.lock() {
            guard.producer_node_id = effective_stream_info.node_id;
            guard.producer_serial = effective_stream_info.pipewire_serial.clone();
        }

        let producer_id_watch = effective_stream_info.node_id;
        let shared_remove = Arc::clone(&shared);
        let mainloop_remove = mainloop.clone();
        let should_quit_remove = std::rc::Rc::clone(&should_quit);
        let registry_remove_listener = registry
            .add_listener_local()
            .global_remove(move |removed_id| {
                if removed_id == producer_id_watch {
                    let (lock, cvar) = &*shared_remove;
                    let quit = if let Ok(mut guard) = lock.lock() {
                        guard.on_fatal_error(format!(
                            "Wayland portal PipeWire producer node {producer_id_watch} disappeared"
                        ))
                    } else {
                        true
                    };
                    cvar.notify_all();
                    if quit {
                        should_quit_remove.set(true);
                        mainloop_remove.quit();
                    }
                }
            })
            .register();

        // Poll the D-Bus session inside the PipeWire mainloop so `Session::Closed`, portal service
        // disappearance (`NameOwnerChanged`), or a broken session bus wakes waiters and terminates
        // the stream promptly without spawning an extra thread.
        let session_timer = std::rc::Rc::clone(&session_for_run);
        let shared_timer = Arc::clone(&shared);
        let mainloop_timer = mainloop.clone();
        let should_quit_timer = std::rc::Rc::clone(&should_quit);
        let dbus_timer = mainloop.loop_().add_timer(move |_| {
            let terminal_reason = session_timer.borrow().as_ref().and_then(PortalSession::poll_terminal_reason);
            if let Some(reason) = terminal_reason {
                let (lock, cvar) = &*shared_timer;
                let quit = if let Ok(mut guard) = lock.lock() { guard.on_fatal_error(reason) } else { true };
                cvar.notify_all();
                if quit {
                    should_quit_timer.set(true);
                    mainloop_timer.quit();
                }
            }
        });
        let _ = dbus_timer.update_timer(Some(DBUS_POLL_INTERVAL), Some(DBUS_POLL_INTERVAL));

        let (connect_target_id, target_serial) = select_pipewire_stream_target(&effective_stream_info);
        let mut stream_props = properties! {
            *pw::keys::MEDIA_TYPE => "Video",
            *pw::keys::MEDIA_CATEGORY => "Capture",
            *pw::keys::MEDIA_ROLE => "Screen",
            *pw::keys::NODE_DONT_RECONNECT => "true",
            "node.dont-fallback" => "true",
        };
        if let Some(serial) = target_serial {
            // `PW_KEY_TARGET_OBJECT` ("target.object") binds directly to the immutable
            // `object.serial` reported by ScreenCast v6+ or verified in the PipeWire registry.
            stream_props.insert("target.object", serial);
        }
        let stream = StreamRc::new(core.clone(), "opendyv-screen-capture", stream_props)
            .map_err(|e| PlatformError::Capture(format!("failed to create PipeWire video stream: {e}")))?;

        let shared_state = Arc::clone(&shared);
        let mainloop_state = mainloop.clone();
        let should_quit_state = std::rc::Rc::clone(&should_quit);
        let shared_param = Arc::clone(&shared);
        let mainloop_param = mainloop.clone();
        let should_quit_param = std::rc::Rc::clone(&should_quit);
        let shared_proc = Arc::clone(&shared);

        let stream_listener = stream
            .add_local_listener_with_user_data(StreamFormatState::default())
            .state_changed(move |stream, _data, _old, new| {
                let (ev, err_detail) = match &new {
                    StreamState::Unconnected => (StreamStateEvent::Unconnected, None),
                    StreamState::Connecting => (StreamStateEvent::Connecting, None),
                    StreamState::Paused => (StreamStateEvent::Paused, None),
                    StreamState::Streaming => (StreamStateEvent::Streaming, None),
                    StreamState::Error(msg) => (StreamStateEvent::Error, Some(msg.as_str())),
                };
                let consumer_id = stream.node_id();
                let (lock, cvar) = &*shared_state;
                let quit = if let Ok(mut guard) = lock.lock() {
                    if consumer_id != pw::constants::ID_ANY {
                        guard.consumer_node_id = Some(consumer_id);
                    }
                    guard.on_stream_state(ev, err_detail)
                } else {
                    true
                };
                cvar.notify_all();
                if quit {
                    should_quit_state.set(true);
                    mainloop_state.quit();
                }
            })
            .param_changed(move |stream, data, id, param| {
                if id != ParamType::Format.as_raw() {
                    return;
                }
                if let Err(reason) = data.set_format(&shared_param, param) {
                    let (lock, cvar) = &*shared_param;
                    if let Ok(mut guard) = lock.lock() {
                        guard.on_fatal_error(reason);
                    }
                    cvar.notify_all();
                    should_quit_param.set(true);
                    mainloop_param.quit();
                    return;
                }
                if data.format.is_none() {
                    return;
                }

                if let (Ok(buf_bytes), Ok(crop_bytes)) = (build_buffers_param_pod(), build_meta_crop_param_pod())
                    && let (Some(buf_pod), Some(crop_pod)) =
                        (Pod::from_bytes(&buf_bytes), Pod::from_bytes(&crop_bytes))
                {
                    let mut params = [buf_pod, crop_pod];
                    if let Err(err) = stream.update_params(&mut params) {
                        tracing::debug!("PipeWire stream.update_params(Buffers, Meta) returned: {err}");
                    }
                }
            })
            .process(move |stream, data| {
                // Drain all queued PipeWire buffers and keep only the newest one so older buffers
                // return to PipeWire immediately and slow consumers never build up backlog.
                let mut latest = None;
                while let Some(buf) = stream.dequeue_buffer() {
                    latest = Some(buf);
                }
                let Some(mut buf) = latest else {
                    return;
                };
                let arrived = Instant::now();
                if let Ok(mut guard) = shared_proc.0.lock() {
                    guard.on_buffer(arrived);
                }
                let Some(pix_fmt) = data.format else {
                    return;
                };
                if let Some(header) = buf.find_meta::<MetaHeader>()
                    && header.flags().contains(MetaHeaderFlags::CORRUPTED)
                {
                    tracing::debug!("Dropping PipeWire frame flagged CORRUPTED in MetaHeader");
                    return;
                }

                let crop = buf.find_meta::<MetaVideoCrop>().and_then(|meta| {
                    let region = meta.meta_region();
                    if !region.is_valid() {
                        return None;
                    }
                    let pos = region.position();
                    let sz = region.size();
                    (sz.width > 0 && sz.height > 0).then_some(VideoCropRect {
                        x: pos.x,
                        y: pos.y,
                        width: sz.width,
                        height: sz.height,
                    })
                });

                let datas = buf.datas_mut();
                let Some(plane) = datas.first_mut() else {
                    return;
                };
                let chunk = plane.chunk();
                if chunk.flags().contains(ChunkFlags::CORRUPTED) || chunk.size() == 0 {
                    return;
                }
                let offset = chunk.offset();
                let size = chunk.size();
                let stride = chunk.stride();
                let data_type = plane.type_();
                let data_flags = plane.flags();

                let owned_mmap;
                let slice: &[u8] = match data_type {
                    DataType::MemPtr => match plane.data() {
                        Some(slice) => slice,
                        None => {
                            tracing::warn!(
                                "PipeWire MemPtr video buffer has null data pointer (size={size}); skipping frame"
                            );
                            return;
                        }
                    },
                    DataType::MemFd => {
                        if data_flags.contains(DataFlags::READABLE)
                            && let Some(slice) = plane.data()
                        {
                            slice
                        } else {
                            let raw = plane.as_raw();
                            match MappedMemFd::map_readonly(plane.fd(), raw.mapoffset, raw.maxsize) {
                                Ok(mapped) => {
                                    owned_mmap = mapped;
                                    owned_mmap.as_slice()
                                }
                                Err(err) => {
                                    tracing::warn!(
                                        "Failed to map PipeWire MemFd video buffer (flags={data_flags:?}): {err}; skipping frame"
                                    );
                                    return;
                                }
                            }
                        }
                    }
                    other => {
                        tracing::warn!(
                            "PipeWire video buffer uses non-CPU data type {other:?} (flags={data_flags:?}, size={size}); skipping frame"
                        );
                        return;
                    }
                };

                match decode_spa_video_frame_to_rgba(
                    slice,
                    offset,
                    size,
                    stride,
                    data.width,
                    data.height,
                    pix_fmt,
                    crop,
                ) {
                    Ok(decoded) => {
                        let (lock, cvar) = &*shared_proc;
                        if let Ok(mut guard) = lock.lock() {
                            guard.on_frame(decoded, arrived);
                        }
                        cvar.notify_all();
                    }
                    Err(err) => {
                        tracing::warn!("Skipping malformed PipeWire video buffer: {err}");
                    }
                }
            })
            .register()
            .map_err(|e| PlatformError::Capture(format!("failed to register PipeWire stream listener: {e}")))?;

        let format_bytes = build_enum_format_pod()?;
        let format_pod = Pod::from_bytes(&format_bytes)
            .ok_or_else(|| PlatformError::Capture("serialized PipeWire EnumFormat pod is invalid".into()))?;
        let mut params = [format_pod];
        stream
            .connect(
                Direction::Input,
                connect_target_id,
                StreamFlags::AUTOCONNECT | StreamFlags::MAP_BUFFERS | StreamFlags::DONT_RECONNECT,
                &mut params,
            )
            .map_err(|e| {
                PlatformError::Capture(format!(
                    "failed to connect PipeWire stream to node {} (serial={:?}): {e}",
                    stream_info.node_id, stream_info.pipewire_serial
                ))
            })?;

        let already_terminal = should_quit.get()
            || shared
                .0
                .lock()
                .is_ok_and(|g| matches!(g.phase, PipeWireStreamPhase::Stopped | PipeWireStreamPhase::Failed(_)));
        if !already_terminal {
            mainloop.run();
        }

        // Tear down PipeWire stream/core/loop deterministically before closing the D-Bus portal
        // session so no active PipeWire consumer outlives session close.
        let _ = stream.disconnect();
        drop(stream_listener);
        drop(stream);
        drop(dbus_timer);
        drop(registry_remove_listener);
        drop(registry);
        drop(_core_listener);
        drop(_cmd_attached);
        drop(core);
        drop(context);
        drop(mainloop);

        if let Some(mut s) = session_for_run.borrow_mut().take() {
            let verified = s.close();
            if let Ok(mut guard) = shared.0.lock() {
                guard.portal_close_verified = verified;
            }
        }
        Ok(())
    })();

    if let Err(err) = result {
        let (lock, cvar) = &*shared;
        if let Ok(mut guard) = lock.lock() {
            guard.on_fatal_error(err.to_string());
        }
        cvar.notify_all();
    }
    // Always close the portal session deterministically (including on early PipeWire init error).
    if let Some(mut s) = session.borrow_mut().take() {
        let verified = s.close();
        if let Ok(mut guard) = shared.0.lock() {
            guard.portal_close_verified = verified;
        }
    }
}

struct WaylandPipeWireBackend {
    warnings: RefCell<DisplayWarnings>,
    shared: Arc<(Mutex<SharedPipeWireState>, Condvar)>,
    cmd_tx: Option<pw::channel::Sender<PwCommand>>,
    worker: Option<JoinHandle<()>>,
    target: CaptureTarget,
    source: CaptureSource,
    stream_info: PortalStreamInfo,
    bound_display: DisplayInfo,
    received: Cell<Option<Instant>>,
    newest: Cell<bool>,
}

impl WaylandPipeWireBackend {
    fn check_shared_liveness(&self) -> Result<u64, PlatformError> {
        let guard =
            self.shared.0.lock().map_err(|_| PlatformError::Capture("PipeWire frame state lock poisoned".into()))?;
        match &guard.phase {
            PipeWireStreamPhase::Stopped => {
                Err(PlatformError::Capture("Wayland PipeWire capture backend has been stopped".into()))
            }
            PipeWireStreamPhase::Failed(msg) => Err(PlatformError::Capture(msg.clone())),
            PipeWireStreamPhase::Streaming | PipeWireStreamPhase::Connecting | PipeWireStreamPhase::Paused => {
                Ok(guard.generation)
            }
        }
    }

    fn check_not_terminated(&self) -> Result<u64, PlatformError> {
        self.check_shared_liveness()?;
        if let Some(tx) = self.cmd_tx.as_ref() {
            let (reply_tx, reply_rx) = mpsc::sync_channel(1);
            if tx.send(PwCommand::PollPortal(reply_tx)).is_err() {
                // Worker exited concurrently; return its exact terminal error if recorded.
                self.check_shared_liveness()?;
                return Err(PlatformError::Capture("Wayland PipeWire worker exited before frame delivery".into()));
            }
            match reply_rx.recv_timeout(PORTAL_SYNC_POLL_TIMEOUT) {
                Ok(Some(reason)) => return Err(PlatformError::Capture(reason)),
                Ok(None) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    self.check_shared_liveness()?;
                    return Err(PlatformError::Capture(
                        "Wayland PipeWire worker stopped while checking portal liveness".into(),
                    ));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    return Err(PlatformError::Capture(
                        "timed out polling Wayland portal session liveness before frame delivery".into(),
                    ));
                }
            }
        }
        self.check_shared_liveness()
    }

    fn verify_live_topology(&self) -> Result<(), PlatformError> {
        self.verify_topology_with(DisplayWarnings::discover)
    }

    fn verify_topology_with(
        &self,
        discover: impl FnOnce(&mut DisplayWarnings) -> Result<DisplayDiscovery, PlatformError>,
    ) -> Result<(), PlatformError> {
        let discovery = discover(&mut self.warnings.borrow_mut()).map_err(annotate_wayland_capture_error)?;
        let live_display = match self.source {
            CaptureSource::Monitor => reconcile_portal_stream_display(&discovery, &self.target, &self.stream_info)?.0,
            CaptureSource::PortalWindow => reconcile_portal_window_stream(&discovery, &self.target, &self.stream_info)?,
        };
        verify_wayland_display_unchanged(&self.bound_display, &live_display)
    }

    fn wait_for_frame(
        &self,
        timeout: Duration,
        cancel: Option<&AtomicBool>,
        mut verify_topology: impl FnMut() -> Result<(), PlatformError>,
    ) -> Result<(u64, Arc<DecodedRgbaFrame>), PlatformError> {
        let deadline = Instant::now() + timeout;
        loop {
            let (generation, frame) = self.wait_for_buffer(deadline, cancel)?;
            verify_topology()?;
            if self.check_not_terminated()? == generation {
                return Ok((generation, frame));
            }
            if Instant::now() >= deadline {
                return Err(PlatformError::Capture(
                    "timed out waiting for a stable Wayland PipeWire video frame".into(),
                ));
            }
        }
    }

    fn wait_for_buffer(
        &self,
        deadline: Instant,
        cancel: Option<&AtomicBool>,
    ) -> Result<(u64, Arc<DecodedRgbaFrame>), PlatformError> {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().map_err(|_| PlatformError::Capture("PipeWire frame state lock poisoned".into()))?;

        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
                return Err(PlatformError::Capture("cancelled while waiting for a PipeWire frame".into()));
            }
            match &guard.phase {
                PipeWireStreamPhase::Stopped => {
                    return Err(PlatformError::Capture("Wayland PipeWire capture backend has been stopped".into()));
                }
                PipeWireStreamPhase::Failed(msg) => {
                    return Err(PlatformError::Capture(msg.clone()));
                }
                PipeWireStreamPhase::Streaming => {
                    if let Some(frame) = guard.latest_frame.as_ref() {
                        self.received.set(guard.latest_at);
                        self.newest.set(guard.latest_is_newest());
                        return Ok((guard.generation, Arc::clone(frame)));
                    }
                }
                PipeWireStreamPhase::Connecting | PipeWireStreamPhase::Paused => {}
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                let state_desc = match &guard.phase {
                    PipeWireStreamPhase::Paused => "stream remained paused",
                    PipeWireStreamPhase::Connecting => "stream did not connect",
                    PipeWireStreamPhase::Streaming => "stream produced no video buffers",
                    PipeWireStreamPhase::Stopped => "stream stopped",
                    PipeWireStreamPhase::Failed(msg) => msg.as_str(),
                };
                return Err(PlatformError::Capture(format!(
                    "timed out waiting for Wayland PipeWire video frame ({state_desc})"
                )));
            }
            let (next_guard, _) = cvar
                .wait_timeout(guard, remaining.min(DBUS_WAIT_SLICE))
                .map_err(|_| PlatformError::Capture("PipeWire frame condvar lock poisoned".into()))?;
            guard = next_guard;
        }
    }
}

impl CaptureBackend for WaylandPipeWireBackend {
    fn backend_name(&self) -> &'static str {
        "wayland-pipewire"
    }

    fn source_frames_received(&self) -> Option<u64> {
        self.shared.0.lock().ok().map(|guard| guard.frame_seq)
    }

    fn frame_received_at(&self) -> Option<Instant> {
        self.received.get()
    }

    fn retained_frame_is_newest(&self) -> bool {
        self.newest.get()
    }

    fn teardown_verified(&self) -> Option<bool> {
        self.shared.0.lock().ok().map(|guard| guard.portal_close_verified)
    }

    fn pipewire_stream_identity(&self) -> Option<PipeWireStreamIdentity> {
        let guard = self.shared.0.lock().ok();
        let producer_node_id =
            guard.as_ref().map(|g| g.producer_node_id).filter(|&id| id != 0).unwrap_or(self.stream_info.node_id);
        let producer_serial =
            guard.as_ref().and_then(|g| g.producer_serial.clone()).or_else(|| self.stream_info.pipewire_serial.clone());
        let consumer_node_id = guard.as_ref().and_then(|g| g.consumer_node_id);
        Some(PipeWireStreamIdentity { producer_node_id, producer_serial, consumer_node_id })
    }

    fn capture_rgba(&mut self, cancel: Option<&AtomicBool>) -> Result<CapturedFrame, PlatformError> {
        let (generation, frame) =
            self.wait_for_frame(PIPEWIRE_FRAME_WAIT_TIMEOUT, cancel, || self.verify_live_topology())?;
        Ok(CapturedFrame {
            width: frame.width,
            height: frame.height,
            rgba: frame.rgba.clone(),
            updated_display: None,
            generation,
        })
    }

    fn stop(&mut self) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut guard) = lock.lock() {
            guard.on_stop();
        }
        cvar.notify_all();

        if let Some(tx) = self.cmd_tx.take() {
            let _ = tx.send(PwCommand::Quit);
        }
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WaylandPipeWireBackend {
    fn drop(&mut self) {
        self.stop();
    }
}

fn annotate_wayland_capture_error(err: PlatformError) -> PlatformError {
    if has_nonempty_env("DISPLAY") {
        PlatformError::Capture(format!(
            "Wayland Portal/PipeWire capture unavailable ({err}); refusing to fall back to XWayland via $DISPLAY"
        ))
    } else {
        err
    }
}

pub(super) fn open_wayland_backend(
    target: &CaptureTarget,
    source: CaptureSource,
    cancel: Option<&AtomicBool>,
) -> Result<OpenedBackend, PlatformError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(PlatformError::Capture("capture shutdown cancelled Wayland portal startup".into()));
    }
    let mut warnings = DisplayWarnings::default();
    let discovery_before = warnings.discover().map_err(annotate_wayland_capture_error)?;
    if discovery_before.coordinate_space != DisplayCoordinateSpace::Logical {
        return Err(annotate_wayland_capture_error(PlatformError::Capture(
            "native Wayland display discovery failed and fell back to X11/$DISPLAY; \
             cannot open Wayland Portal/PipeWire capture without Wayland outputs"
                .into(),
        )));
    }
    // Validate the requested target before prompting the user with a portal consent dialog.
    let requested_before = resolve_capture_target(&discovery_before, target)?;

    let opened_portal = open_portal_screencast(source, cancel).map_err(annotate_wayland_capture_error)?;

    // Re-query Wayland outputs AFTER `Start` returns so an output swap or layout change while the
    // portal dialog was open cannot match a stale snapshot to the wrong monitor.
    let discovery_after = warnings.discover().map_err(annotate_wayland_capture_error)?;
    let (matched_display, fallback_source_size) = match source {
        CaptureSource::Monitor => reconcile_portal_stream_display(&discovery_after, target, &opened_portal.stream)?,
        CaptureSource::PortalWindow => {
            let display = reconcile_portal_window_stream(&discovery_after, target, &opened_portal.stream)?;
            let size = opened_portal
                .stream
                .size
                .map_or_else(|| discovery_after.physical_size(&display), |(w, h)| (w as u32, h as u32));
            (display, size)
        }
    };
    verify_wayland_display_unchanged(&requested_before, &matched_display)?;

    let node_id = opened_portal.stream.node_id;
    let stream_info = opened_portal.stream.clone();
    let worker_stream_info = stream_info.clone();
    let shared = Arc::new((Mutex::new(SharedPipeWireState::new()), Condvar::new()));
    let shared_worker = Arc::clone(&shared);
    let (cmd_tx, cmd_rx) = pw::channel::channel::<PwCommand>();

    let worker = std::thread::Builder::new()
        .name("wayland-pipewire".into())
        .spawn(move || {
            run_pipewire_worker(
                worker_stream_info,
                opened_portal.pipewire_fd,
                opened_portal.session,
                shared_worker,
                cmd_rx,
            );
        })
        .map_err(|e| PlatformError::Capture(format!("failed to spawn PipeWire capture worker thread: {e}")))?;

    let mut backend = WaylandPipeWireBackend {
        warnings: RefCell::new(warnings),
        shared,
        cmd_tx: Some(cmd_tx),
        worker: Some(worker),
        target: target.clone(),
        source,
        stream_info,
        bound_display: matched_display.clone(),
        received: Cell::new(None),
        newest: Cell::new(false),
    };

    // Wait for the PipeWire stream to negotiate format and deliver its first frame so
    // `H264ScreenCapturer::dimensions()` matches the live stream immediately and startup failures
    // surface cleanly from `open_*()`.
    let (_, first_frame) =
        match backend.wait_for_frame(PIPEWIRE_READY_TIMEOUT, cancel, || backend.verify_live_topology()) {
            Ok(frame) => frame,
            Err(err) => {
                backend.stop();
                return Err(err);
            }
        };

    let initial_source_size = (
        u32::try_from(first_frame.width).unwrap_or(fallback_source_size.0),
        u32::try_from(first_frame.height).unwrap_or(fallback_source_size.1),
    );
    tracing::debug!(
        "Opened Wayland Portal/PipeWire {:?} capture for {} (node={}, stream={}x{}, logical={}x{} @ {},{}, scale={})",
        source,
        matched_display.name,
        node_id,
        initial_source_size.0,
        initial_source_size.1,
        matched_display.width,
        matched_display.height,
        matched_display.x,
        matched_display.y,
        matched_display.scale_factor,
    );

    Ok(OpenedBackend {
        backend: Box::new(backend),
        display: matched_display,
        coordinate_space: DisplayCoordinateSpace::Logical,
        initial_source_size,
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use dbus::Message;

    use super::*;

    fn multi_monitor_discovery() -> DisplayDiscovery {
        DisplayDiscovery {
            displays: vec![
                DisplayInfo {
                    id: 1,
                    name: "DP-1".into(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_factor: 1.0,
                    is_primary: true,
                },
                DisplayInfo {
                    id: 2,
                    name: "eDP-1".into(),
                    x: 1920,
                    y: 0,
                    width: 1280,
                    height: 720,
                    scale_factor: 2.0,
                    is_primary: false,
                },
            ],
            coordinate_space: DisplayCoordinateSpace::Logical,
            physical_sizes: BTreeMap::from([(1, (1920, 1080)), (2, (2560, 1440))]),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        }
    }

    #[test]
    fn spa_pixel_decoder_handles_all_formats_non_compact_strides_and_crops() {
        // 2x2 image with 12-byte stride (4 bytes trailing padding per row).
        // Row 0: (R=10, G=20, B=30, A=40), (R=50, G=60, B=70, A=80), pad=0xaa..
        // Row 1: (R=90, G=100, B=110, A=120), (R=130, G=140, B=150, A=160), pad=0xbb..
        let bgrx = [
            30, 20, 10, 0x00, 70, 60, 50, 0x11, 0xaa, 0xaa, 0xaa, 0xaa, // row 0
            110, 100, 90, 0x22, 150, 140, 130, 0x33, // row 1 (no trailing pad after last row)
        ];
        let decoded =
            decode_spa_video_frame_to_rgba(&bgrx, 0, bgrx.len() as u32, 12, 2, 2, SpaPixelFormat::Bgrx, None).unwrap();
        assert_eq!((decoded.width, decoded.height), (2, 2));
        assert_eq!(decoded.rgba, vec![10, 20, 30, 255, 50, 60, 70, 255, 90, 100, 110, 255, 130, 140, 150, 255]);

        // BGRA preserves alpha and honors chunk_offset.
        let mut with_offset = vec![0xee; 8];
        with_offset.extend_from_slice(&[
            30, 20, 10, 40, 70, 60, 50, 80, 0xff, 0xff, 0xff, 0xff, // row 0
            110, 100, 90, 120, 150, 140, 130, 160, 0xff, 0xff, 0xff, 0xff, // row 1
        ]);
        let decoded_bgra = decode_spa_video_frame_to_rgba(
            &with_offset,
            8,
            24,
            12,
            2,
            2,
            SpaPixelFormat::Bgra,
            Some(VideoCropRect { x: 1, y: 1, width: 1, height: 1 }),
        )
        .unwrap();
        assert_eq!((decoded_bgra.width, decoded_bgra.height), (1, 1));
        assert_eq!(decoded_bgra.rgba, vec![130, 140, 150, 160]);

        // RGBx sets alpha to 0xff; stride == 0 defaults to width * 4.
        let rgbx = [1, 2, 3, 0, 4, 5, 6, 7];
        let decoded_rgbx =
            decode_spa_video_frame_to_rgba(&rgbx, 0, rgbx.len() as u32, 0, 2, 1, SpaPixelFormat::Rgbx, None).unwrap();
        assert_eq!(decoded_rgbx.rgba, vec![1, 2, 3, 255, 4, 5, 6, 255]);

        // RGBA passes through unchanged.
        let rgba_in = [9, 8, 7, 6];
        let decoded_rgba = decode_spa_video_frame_to_rgba(&rgba_in, 0, 4, 4, 1, 1, SpaPixelFormat::Rgba, None).unwrap();
        assert_eq!(decoded_rgba.rgba, vec![9, 8, 7, 6]);
    }

    #[test]
    fn spa_pixel_decoder_rejects_invalid_and_oob_buffers_without_panicking() {
        let buf = vec![0u8; 64];
        assert!(decode_spa_video_frame_to_rgba(&buf, 0, 16, 8, 0, 2, SpaPixelFormat::Bgrx, None).is_err());
        assert!(decode_spa_video_frame_to_rgba(&buf, 0, 16, 8, 2, 0, SpaPixelFormat::Bgrx, None).is_err());
        assert!(decode_spa_video_frame_to_rgba(&buf, 0, 16, -8, 2, 2, SpaPixelFormat::Bgrx, None).is_err());
        // Stride smaller than width * 4.
        assert!(decode_spa_video_frame_to_rgba(&buf, 0, 16, 4, 2, 2, SpaPixelFormat::Bgrx, None).is_err());
        // Empty chunk or chunk exceeding buffer length.
        assert!(decode_spa_video_frame_to_rgba(&buf, 0, 0, 8, 2, 2, SpaPixelFormat::Bgrx, None).is_err());
        assert!(decode_spa_video_frame_to_rgba(&buf, 60, 16, 8, 2, 2, SpaPixelFormat::Bgrx, None).is_err());
        // Truncated chunk for given stride/height.
        assert!(decode_spa_video_frame_to_rgba(&buf, 0, 19, 12, 2, 2, SpaPixelFormat::Bgrx, None).is_err());
        // Out-of-bounds or negative crop rect.
        assert!(
            decode_spa_video_frame_to_rgba(
                &buf,
                0,
                16,
                8,
                2,
                2,
                SpaPixelFormat::Bgrx,
                Some(VideoCropRect { x: -1, y: 0, width: 1, height: 1 })
            )
            .is_err()
        );
        assert!(
            decode_spa_video_frame_to_rgba(
                &buf,
                0,
                16,
                8,
                2,
                2,
                SpaPixelFormat::Bgrx,
                Some(VideoCropRect { x: 1, y: 1, width: 2, height: 1 })
            )
            .is_err()
        );
        assert!(
            decode_spa_video_frame_to_rgba(
                &buf,
                0,
                16,
                8,
                2,
                2,
                SpaPixelFormat::Bgrx,
                Some(VideoCropRect { x: 0, y: 0, width: 0, height: 1 })
            )
            .is_err()
        );
    }

    #[test]
    fn fractional_stream_uses_complete_native_geometry_and_rejects_stale_targets() {
        let discovery = crate::display::gnome_fractional_discovery();
        let primary = discovery.primary_for_input_backend(crate::InputBackendKind::LinuxWaylandPortal).unwrap();
        let target = CaptureTarget::Display(primary.clone());
        let mut stream = PortalStreamInfo {
            node_id: 42,
            pipewire_serial: None,
            position: None,
            size: None,
            source_type: Some(SOURCE_TYPE_MONITOR),
            mapping_id: None,
        };
        for position in [None, Some((0, 0))] {
            stream.position = position;
            for size in [None, Some((3072, 1728)), Some((3840, 2160))] {
                stream.size = size;
                assert_eq!(
                    reconcile_portal_stream_display(&discovery, &target, &stream).unwrap(),
                    (primary.clone(), (3840, 2160))
                );
            }
            for size in [(6144, 3456), (800, 600)] {
                stream.size = Some(size);
                assert!(reconcile_portal_stream_display(&discovery, &target, &stream).is_err());
            }
        }
        stream.size = Some((3072, 1728));
        stream.position = Some((1, 0));
        assert!(reconcile_portal_stream_display(&discovery, &target, &stream).is_err());
        stream.position = Some((0, 0));
        let stale = CaptureTarget::Display(DisplayInfo { width: 3840, ..primary });
        assert!(reconcile_portal_stream_display(&discovery, &stale, &stream).is_err());
        let mut incomplete = discovery;
        incomplete.wayland_hidpi_geometry_authoritative = false;
        assert!(reconcile_portal_stream_display(&incomplete, &target, &stream).is_err());
    }

    #[test]
    fn portal_stream_reconciliation_handles_hidpi_multimonitor_and_explicit_targets() {
        let discovery = multi_monitor_discovery();

        // 1. Primary target accepts the primary display (DP-1) and rejects a different monitor
        //    (eDP-1) so live input bound to `primary_for_input()` can never target another output.
        let hidpi_stream = PortalStreamInfo {
            node_id: 42,
            pipewire_serial: None,
            position: Some((1920, 0)),
            size: Some((2560, 1440)),
            source_type: Some(SOURCE_TYPE_MONITOR),
            mapping_id: None,
        };
        let primary_mismatch =
            reconcile_portal_stream_display(&discovery, &CaptureTarget::Primary, &hidpi_stream).unwrap_err();
        assert!(primary_mismatch.to_string().contains("does not match requested target"));

        let primary_stream = PortalStreamInfo {
            node_id: 41,
            pipewire_serial: None,
            position: Some((0, 0)),
            size: Some((1920, 1080)),
            source_type: Some(SOURCE_TYPE_MONITOR),
            mapping_id: None,
        };
        let (matched_primary, init_primary) =
            reconcile_portal_stream_display(&discovery, &CaptureTarget::Primary, &primary_stream).unwrap();
        assert_eq!(matched_primary.name, "DP-1");
        assert_eq!(init_primary, (1920, 1080));

        // 2. Explicit target succeeds for HiDPI secondary output in both physical and logical size.
        let (matched_id, init_phys) =
            reconcile_portal_stream_display(&discovery, &CaptureTarget::Id(2), &hidpi_stream).unwrap();
        assert_eq!(matched_id.id, 2);
        assert_eq!(init_phys, (2560, 1440));

        let logical_stream = PortalStreamInfo { size: Some((1280, 720)), ..hidpi_stream.clone() };
        let (matched_log, init_log) =
            reconcile_portal_stream_display(&discovery, &CaptureTarget::Id(2), &logical_stream).unwrap();
        assert_eq!(matched_log.name, "eDP-1");
        assert_eq!(init_log, (2560, 1440));

        // 3. Explicit target fails when portal selects a different display.
        let err = reconcile_portal_stream_display(&discovery, &CaptureTarget::Id(1), &hidpi_stream).unwrap_err();
        assert!(err.to_string().contains("does not match requested target"));

        // 4. Mixed-DPI layout where scale-2 output at logical x=960 has physical size 1920x1080
        //    (scaled origin 1920,0) alongside a scale-1 1920x1080 output at logical x=1920:
        //    exact logical (1920,0 1920x1080) must match the scale-1 output unambiguously.
        let mixed_dpi = DisplayDiscovery {
            displays: vec![
                DisplayInfo {
                    id: 11,
                    name: "eDP-1".into(),
                    x: 960,
                    y: 0,
                    width: 960,
                    height: 540,
                    scale_factor: 2.0,
                    is_primary: false,
                },
                DisplayInfo {
                    id: 12,
                    name: "DP-2".into(),
                    x: 1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_factor: 1.0,
                    is_primary: true,
                },
            ],
            coordinate_space: DisplayCoordinateSpace::Logical,
            physical_sizes: BTreeMap::from([(11, (1920, 1080)), (12, (1920, 1080))]),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        };
        let mixed_stream = PortalStreamInfo {
            node_id: 55,
            pipewire_serial: None,
            position: Some((1920, 0)),
            size: Some((1920, 1080)),
            source_type: Some(SOURCE_TYPE_MONITOR),
            mapping_id: None,
        };
        let (matched_mixed, _) =
            reconcile_portal_stream_display(&mixed_dpi, &CaptureTarget::Primary, &mixed_stream).unwrap();
        assert_eq!(matched_mixed.name, "DP-2");

        // 5. Swapped equal-size displays between pre-Start and post-Start discovery are rejected.
        let before_a = DisplayInfo {
            id: 1,
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: true,
        };
        let swapped_after = DisplayDiscovery {
            displays: vec![
                DisplayInfo {
                    id: 2,
                    name: "HDMI-1".into(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_factor: 1.0,
                    is_primary: true,
                },
                DisplayInfo {
                    id: 1,
                    name: "DP-1".into(),
                    x: 1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_factor: 1.0,
                    is_primary: false,
                },
            ],
            coordinate_space: DisplayCoordinateSpace::Logical,
            physical_sizes: BTreeMap::from([(2, (1920, 1080)), (1, (1920, 1080))]),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        };
        // Portal returns stream at (0,0 1920x1080) -> matches HDMI-1 in fresh discovery -> rejected
        // against requested DP-1 AND verify_wayland_display_unchanged rejects moved DP-1.
        assert!(
            reconcile_portal_stream_display(&swapped_after, &CaptureTarget::Display(before_a.clone()), &primary_stream)
                .is_err()
        );
        assert!(verify_wayland_display_unchanged(&before_a, &swapped_after.displays[1]).is_err());

        // 6. Mapping ID match on connector name, and conflicting known mapping_id must fail
        //    instead of falling through to geometry matching for another monitor.
        let mapped = PortalStreamInfo {
            node_id: 99,
            pipewire_serial: None,
            position: None,
            size: None,
            source_type: Some(SOURCE_TYPE_MONITOR),
            mapping_id: Some("DP-1".into()),
        };
        let (matched_map, init_map) =
            reconcile_portal_stream_display(&discovery, &CaptureTarget::Index(0), &mapped).unwrap();
        assert_eq!(matched_map.name, "DP-1");
        assert_eq!(init_map, (1920, 1080));

        // KDE mapping_id identifies eDP-1 while stale rectangle matches DP-1: must reject rather
        // than falling back to DP-1 by geometry.
        let conflicting_mapped = PortalStreamInfo {
            node_id: 100,
            pipewire_serial: None,
            position: Some((0, 0)),
            size: Some((1920, 1080)),
            source_type: Some(SOURCE_TYPE_MONITOR),
            mapping_id: Some("eDP-1".into()),
        };
        let conflict_err =
            reconcile_portal_stream_display(&discovery, &CaptureTarget::Primary, &conflicting_mapped).unwrap_err();
        assert!(conflict_err.to_string().contains("conflicts with portal stream metadata"));

        // 7. Multi-monitor stream with no identifying metadata is rejected safely.
        let bare_stream = PortalStreamInfo {
            node_id: 7,
            pipewire_serial: None,
            position: None,
            size: None,
            source_type: None,
            mapping_id: None,
        };
        assert!(reconcile_portal_stream_display(&discovery, &CaptureTarget::Primary, &bare_stream).is_err());

        // 8. Single-monitor desktop accepts bare stream (common on headless xdg-desktop-portal-wlr).
        let single = DisplayDiscovery {
            displays: vec![discovery.displays[0].clone()],
            coordinate_space: DisplayCoordinateSpace::Logical,
            physical_sizes: BTreeMap::from([(1, (1920, 1080))]),
            geometry_authoritative: true,
            wayland_hidpi_geometry_authoritative: false,
        };
        let (matched_single, _) =
            reconcile_portal_stream_display(&single, &CaptureTarget::Primary, &bare_stream).unwrap();
        assert_eq!(matched_single.name, "DP-1");

        // 9. KDE Plasma 6.3 reports `source_type = MONITOR` and `size` without `position` or
        //    `mapping_id` for both physical monitor shares and region captures:
        //    - on multi-monitor setups, reject size-only metadata because a region on monitor B
        //      could match monitor A's size;
        //    - on a single-monitor setup, accept exact full-monitor size (cannot be a partial
        //      region or another monitor) and reject smaller partial regions.
        let kde_full_size_stream = PortalStreamInfo {
            node_id: 88,
            pipewire_serial: None,
            position: None,
            size: Some((1920, 1080)),
            source_type: Some(SOURCE_TYPE_MONITOR),
            mapping_id: None,
        };
        assert!(reconcile_portal_stream_display(&discovery, &CaptureTarget::Primary, &kde_full_size_stream).is_err());
        let (matched_kde_single, _) =
            reconcile_portal_stream_display(&single, &CaptureTarget::Primary, &kde_full_size_stream).unwrap();
        assert_eq!(matched_kde_single.name, "DP-1");

        let kde_partial_region = PortalStreamInfo { size: Some((800, 600)), ..kde_full_size_stream.clone() };
        assert!(reconcile_portal_stream_display(&single, &CaptureTarget::Primary, &kde_partial_region).is_err());

        // Incomplete hotplug snapshot (`geometry_authoritative: false`) with 1 output must NEVER
        // use the single-monitor fallback for either bare or size-only streams.
        let mut incomplete_single = single.clone();
        incomplete_single.geometry_authoritative = false;
        assert!(
            reconcile_portal_stream_display(&incomplete_single, &CaptureTarget::Primary, &kde_full_size_stream)
                .is_err()
        );
        assert!(reconcile_portal_stream_display(&incomplete_single, &CaptureTarget::Primary, &bare_stream).is_err());

        // 10. Non-monitor source_type (e.g. Window=2) is rejected.
        let window_stream = PortalStreamInfo { source_type: Some(2), ..hidpi_stream };
        assert!(reconcile_portal_stream_display(&discovery, &CaptureTarget::Primary, &window_stream).is_err());

        // 11. Physical (X11 fallback) discovery is rejected for Wayland PipeWire capture.
        let mut x11_fallback = single;
        x11_fallback.coordinate_space = DisplayCoordinateSpace::Physical;
        assert!(reconcile_portal_stream_display(&x11_fallback, &CaptureTarget::Primary, &bare_stream).is_err());
    }

    fn types_asked(options: &PropMap) -> Option<u32> {
        options.get("types").and_then(|types| extract_u32(types))
    }

    #[test]
    fn a_portal_window_lens_asks_for_window_capture_only_where_the_portal_advertises_it() {
        let both = SOURCE_TYPE_MONITOR | SOURCE_TYPE_WINDOW;
        let window = select_source_types(Some(both), CaptureSource::PortalWindow).unwrap();
        assert_eq!(window, SOURCE_TYPE_WINDOW);
        let options = select_sources_options("tok", window, Some(CURSOR_MODE_EMBEDDED), Some(5));
        assert_eq!(types_asked(&options), Some(SOURCE_TYPE_WINDOW), "SelectSources asks for windows alone");
        assert_eq!(options.get("multiple").and_then(|multiple| multiple.as_u64()), Some(0));
        assert_eq!(options.get("handle_token").and_then(|token| token.as_str()), Some("tok"));
        assert_eq!(options.get("cursor_mode").and_then(|mode| extract_u32(mode)), Some(CURSOR_MODE_EMBEDDED));

        for unadvertised in [Some(SOURCE_TYPE_MONITOR), Some(0), None] {
            let err = select_source_types(unadvertised, CaptureSource::PortalWindow).unwrap_err();
            assert!(err.to_string().contains("does not advertise window capture"), "{unadvertised:?}: {err}");
            assert!(err.to_string().contains("GNOME or KDE"), "{err}");
        }

        for (available, asked) in [(Some(both), SOURCE_TYPE_MONITOR), (None, SOURCE_TYPE_MONITOR)] {
            let monitor = select_source_types(available, CaptureSource::Monitor).unwrap();
            assert_eq!(monitor, asked, "monitor capture never asks for windows");
            assert_eq!(types_asked(&select_sources_options("tok", monitor, None, None)), Some(SOURCE_TYPE_MONITOR));
        }
        let err = select_source_types(Some(SOURCE_TYPE_WINDOW), CaptureSource::Monitor).unwrap_err();
        assert!(err.to_string().contains("does not advertise monitor capture"));
    }

    #[test]
    fn a_window_stream_is_accepted_only_by_a_portal_window_lens() {
        let discovery = multi_monitor_discovery();
        let primary = discovery.displays[0].clone();
        let window_stream = PortalStreamInfo {
            node_id: 51,
            pipewire_serial: Some("5151".into()),
            position: None,
            size: Some((900, 640)),
            source_type: Some(SOURCE_TYPE_WINDOW),
            mapping_id: None,
        };

        let bound = reconcile_portal_window_stream(&discovery, &CaptureTarget::Primary, &window_stream).unwrap();
        assert_eq!(bound, primary, "the lens binds the session's display, which input goes to");
        let edp = CaptureTarget::Display(discovery.displays[1].clone());
        assert_eq!(reconcile_portal_window_stream(&discovery, &edp, &window_stream).unwrap().name, "eDP-1");
        let placed = PortalStreamInfo { position: Some((40, 30)), ..window_stream.clone() };
        assert_eq!(
            reconcile_portal_window_stream(&discovery, &CaptureTarget::Primary, &placed).unwrap(),
            primary,
            "a reported window position binds nothing"
        );
        let sizeless = PortalStreamInfo { size: None, ..window_stream.clone() };
        reconcile_portal_window_stream(&discovery, &CaptureTarget::Primary, &sizeless).unwrap();

        let err = reconcile_portal_stream_display(&discovery, &CaptureTarget::Primary, &window_stream).unwrap_err();
        assert!(err.to_string().contains("source_type=2"), "monitor capture still refuses a window: {err}");

        for (source_type, says) in [
            (Some(SOURCE_TYPE_MONITOR), "source_type=1"),
            (Some(4), "source_type=4"),
            (None, "did not report its source_type"),
        ] {
            let stream = PortalStreamInfo { source_type, ..window_stream.clone() };
            let err = reconcile_portal_window_stream(&discovery, &CaptureTarget::Primary, &stream).unwrap_err();
            assert!(err.to_string().contains(says), "{source_type:?}: {err}");
        }
        let empty = PortalStreamInfo { size: Some((0, 640)), ..window_stream.clone() };
        assert!(reconcile_portal_window_stream(&discovery, &CaptureTarget::Primary, &empty).is_err());

        let moved = CaptureTarget::Display(DisplayInfo { x: 10, ..primary });
        assert!(reconcile_portal_window_stream(&discovery, &moved, &window_stream).is_err());
        let mut x11_fallback = discovery.clone();
        x11_fallback.coordinate_space = DisplayCoordinateSpace::Physical;
        assert!(reconcile_portal_window_stream(&x11_fallback, &CaptureTarget::Primary, &window_stream).is_err());
        let no_outputs = DisplayDiscovery { displays: Vec::new(), ..discovery };
        assert!(matches!(
            reconcile_portal_window_stream(&no_outputs, &CaptureTarget::Primary, &window_stream),
            Err(PlatformError::NoDisplay)
        ));
    }

    #[test]
    fn a_window_capture_keeps_checking_the_display_it_is_bound_to() {
        let discovery = multi_monitor_discovery();
        let mut backend = test_backend();
        backend.source = CaptureSource::PortalWindow;
        backend.stream_info = PortalStreamInfo {
            node_id: 51,
            pipewire_serial: Some("5151".into()),
            position: None,
            size: Some((900, 640)),
            source_type: Some(SOURCE_TYPE_WINDOW),
            mapping_id: None,
        };
        backend.verify_topology_with(|_| Ok(discovery.clone())).unwrap();
        let mut moved = discovery.clone();
        moved.displays[0].width = 2560;
        let err = backend.verify_topology_with(|_| Ok(moved)).unwrap_err();
        assert!(err.to_string().contains("layout changed while capturing"), "{err}");

        backend.source = CaptureSource::Monitor;
        assert!(backend.verify_topology_with(|_| Ok(discovery)).is_err(), "a monitor capture refuses the window");
    }

    #[test]
    fn dbus_window_stream_response_parses_its_source_type_without_a_position() {
        let mut msg =
            Message::new_signal("/org/freedesktop/portal/desktop/request/1_2/tok", PORTAL_REQUEST_IFACE, "Response")
                .unwrap();
        let mut stream_props: PropMap = HashMap::new();
        stream_props.insert("size".into(), Variant(Box::new((900i32, 640i32))));
        stream_props.insert("source_type".into(), Variant(Box::new(SOURCE_TYPE_WINDOW)));
        stream_props.insert("id".into(), Variant(Box::new("window-token".to_owned())));
        let streams: Vec<(u32, PropMap)> = vec![(51u32, stream_props)];
        let mut results: PropMap = HashMap::new();
        results.insert("streams".into(), Variant(Box::new(streams)));
        msg.append_all((0u32, results));

        let (code, decoded): (u32, PropMap) = msg.read2().unwrap();
        let parsed = parse_portal_response(code, &decoded);
        assert_eq!(
            parsed.streams,
            vec![PortalStreamInfo {
                node_id: 51,
                pipewire_serial: None,
                position: None,
                size: Some((900, 640)),
                source_type: Some(SOURCE_TYPE_WINDOW),
                mapping_id: Some("window-token".into()),
            }]
        );
        let discovery = multi_monitor_discovery();
        reconcile_portal_window_stream(&discovery, &CaptureTarget::Primary, &parsed.streams[0]).unwrap();
        assert!(reconcile_portal_stream_display(&discovery, &CaptureTarget::Primary, &parsed.streams[0]).is_err());
    }

    #[test]
    fn portal_owner_loss_and_dbus_object_absence_checks_are_strict() {
        assert!(is_portal_owner_lost(":1.42", PORTAL_BUS_NAME, ":1.42", ""));
        assert!(is_portal_owner_lost(":1.42", PORTAL_BUS_NAME, ":1.42", ":1.99"));
        assert!(is_portal_owner_lost(":1.42", ":1.42", ":1.42", ""));
        assert!(!is_portal_owner_lost(":1.42", PORTAL_BUS_NAME, ":1.42", ":1.42"));
        assert!(!is_portal_owner_lost(":1.42", "org.example.Other", ":1.42", ""));
        assert!(!is_portal_owner_lost(":1.42", PORTAL_BUS_NAME, ":1.10", ""));

        assert!(is_dbus_object_absent_error(Some("org.freedesktop.DBus.Error.UnknownObject")));
        assert!(is_dbus_object_absent_error(Some("org.freedesktop.DBus.Error.UnknownMethod")));
        assert!(!is_dbus_object_absent_error(Some("org.freedesktop.DBus.Error.NoReply")));
        assert!(!is_dbus_object_absent_error(Some("org.freedesktop.DBus.Error.Disconnected")));
        assert!(!is_dbus_object_absent_error(None));
    }

    #[test]
    fn dbus_portal_response_parser_roundtrips_real_dbus_message() {
        let mut msg =
            Message::new_signal("/org/freedesktop/portal/desktop/request/1_2/tok", PORTAL_REQUEST_IFACE, "Response")
                .unwrap();
        let mut stream_props: PropMap = HashMap::new();
        stream_props.insert("position".into(), Variant(Box::new((1920i32, 0i32))));
        stream_props.insert("size".into(), Variant(Box::new((1280i32, 720i32))));
        stream_props.insert("source_type".into(), Variant(Box::new(1u32)));
        stream_props.insert("mapping_id".into(), Variant(Box::new("eDP-1".to_owned())));
        stream_props.insert("pipewire-serial".into(), Variant(Box::new(4242u64)));

        let streams: Vec<(u32, PropMap)> = vec![(77u32, stream_props)];
        let mut results: PropMap = HashMap::new();
        results.insert("streams".into(), Variant(Box::new(streams)));
        results.insert(
            "session_handle".into(),
            Variant(Box::new("/org/freedesktop/portal/desktop/session/1_2/s1".to_owned())),
        );
        msg.append_all((0u32, results));

        let (code, decoded_results): (u32, PropMap) = msg.read2().unwrap();
        let parsed = parse_portal_response(code, &decoded_results);
        assert_eq!(parsed.code, 0);
        assert_eq!(parsed.session_handle.as_deref(), Some("/org/freedesktop/portal/desktop/session/1_2/s1"));
        assert_eq!(
            parsed.streams,
            vec![PortalStreamInfo {
                node_id: 77,
                pipewire_serial: Some("4242".into()),
                position: Some((1920, 0)),
                size: Some((1280, 720)),
                source_type: Some(1),
                mapping_id: Some("eDP-1".into()),
            }]
        );
        assert_eq!(select_pipewire_stream_target(&parsed.streams[0]), (None, Some("4242")));

        let no_serial = PortalStreamInfo { pipewire_serial: None, ..parsed.streams[0].clone() };
        assert_eq!(select_pipewire_stream_target(&no_serial), (Some(77), None));

        let zero_serial = PortalStreamInfo { pipewire_serial: Some("0".into()), ..parsed.streams[0].clone() };
        assert_eq!(select_pipewire_stream_target(&zero_serial), (Some(77), None));

        // ScreenCast v6+ requires a valid pipewire-serial; v5 allows numeric node_id fallback.
        validate_portal_stream_for_version(Some(6), &parsed.streams[0]).unwrap();
        assert!(validate_portal_stream_for_version(Some(6), &no_serial).is_err());
        assert!(validate_portal_stream_for_version(Some(6), &zero_serial).is_err());
        validate_portal_stream_for_version(Some(5), &no_serial).unwrap();
    }

    #[test]
    fn cursor_and_persist_mode_selection_respect_portal_capabilities() {
        assert_eq!(select_cursor_mode(Some(CURSOR_MODE_HIDDEN | CURSOR_MODE_EMBEDDED)), Some(CURSOR_MODE_EMBEDDED));
        assert_eq!(select_cursor_mode(Some(CURSOR_MODE_HIDDEN)), Some(CURSOR_MODE_HIDDEN));
        assert_eq!(select_cursor_mode(Some(4)), None);
        assert_eq!(select_cursor_mode(None), None);

        assert_eq!(select_persist_mode(Some(3)), None);
        assert_eq!(select_persist_mode(Some(4)), Some(0));
        assert_eq!(select_persist_mode(Some(5)), Some(0));
        assert_eq!(select_persist_mode(None), None);
    }

    #[test]
    fn stream_state_machine_handles_pause_resume_errors_portal_close_and_stop() {
        let mut state = SharedPipeWireState::new();
        assert_eq!(state.phase, PipeWireStreamPhase::Connecting);

        // Initial Unconnected before ever connecting is ignored.
        assert!(!state.on_stream_state(StreamStateEvent::Unconnected, None));
        assert!(!state.on_stream_state(StreamStateEvent::Connecting, None));
        assert!(!state.on_stream_state(StreamStateEvent::Paused, None));
        assert_eq!(state.phase, PipeWireStreamPhase::Paused);

        assert!(!state.on_stream_state(StreamStateEvent::Streaming, None));
        state.on_frame(DecodedRgbaFrame { width: 2, height: 1, rgba: vec![1; 8] }, Instant::now());
        assert_eq!(state.phase, PipeWireStreamPhase::Streaming);
        assert_eq!(state.frame_seq, 1);
        state.on_frame(DecodedRgbaFrame { width: 2, height: 1, rgba: vec![2; 8] }, Instant::now());
        assert_eq!(state.frame_seq, 2);
        assert_eq!(state.latest_frame.as_ref().unwrap().rgba, vec![2; 8]);

        // Transient pause during renegotiation does not quit; resume restores Streaming.
        assert!(!state.on_stream_state(StreamStateEvent::Paused, None));
        assert_eq!(state.phase, PipeWireStreamPhase::Paused);
        assert!(state.latest_frame.is_none());
        assert!(!state.on_stream_state(StreamStateEvent::Streaming, None));
        assert_eq!(state.phase, PipeWireStreamPhase::Streaming);
        assert!(state.latest_frame.is_none());

        // Unconnected after streaming is terminal and clears cached frame.
        assert!(state.on_stream_state(StreamStateEvent::Unconnected, None));
        assert!(matches!(state.phase, PipeWireStreamPhase::Failed(_)));
        assert!(state.latest_frame.is_none());

        // Portal closed / fatal error is terminal and clears cached frame.
        let mut state2 = SharedPipeWireState::new();
        state2.on_stream_state(StreamStateEvent::Streaming, None);
        state2.on_frame(DecodedRgbaFrame { width: 1, height: 1, rgba: vec![9; 4] }, Instant::now());
        assert!(state2.on_fatal_error("portal closed".into()));
        assert!(matches!(state2.phase, PipeWireStreamPhase::Failed(_)));
        assert!(state2.latest_frame.is_none());

        // Stop is terminal and rejects later frames.
        let mut state3 = SharedPipeWireState::new();
        state3.on_stream_state(StreamStateEvent::Streaming, None);
        state3.on_frame(DecodedRgbaFrame { width: 1, height: 1, rgba: vec![9; 4] }, Instant::now());
        state3.on_stop();
        assert_eq!(state3.phase, PipeWireStreamPhase::Stopped);
        assert!(state3.latest_frame.is_none());
        state3.on_frame(DecodedRgbaFrame { width: 1, height: 1, rgba: vec![8; 4] }, Instant::now());
        assert_eq!(state3.phase, PipeWireStreamPhase::Stopped);
        assert!(state3.latest_frame.is_none());
    }

    #[test]
    fn pipewire_producer_node_validation_filters_cameras_and_non_video_nodes() {
        let wlr = validate_pipewire_producer_node(37, Some("Video/Source"), None, None, Some("88"), None).unwrap();
        assert_eq!(wlr, VerifiedPipeWireProducer { node_id: 37, serial: Some("88".into()) });

        let mutter = validate_pipewire_producer_node(
            52,
            Some("Stream/Output/Video"),
            Some("Screen"),
            None,
            Some("401"),
            Some("401"),
        )
        .unwrap();
        assert_eq!(mutter, VerifiedPipeWireProducer { node_id: 52, serial: Some("401".into()) });

        // Reject audio, sinks, camera role, v4l2/libcamera devices, and serial mismatches.
        assert!(validate_pipewire_producer_node(10, Some("Audio/Source"), None, None, Some("11"), None).is_err());
        assert!(validate_pipewire_producer_node(10, Some("Video/Sink"), None, None, Some("11"), None).is_err());
        assert!(
            validate_pipewire_producer_node(10, Some("Video/Source"), Some("Camera"), None, Some("11"), None).is_err()
        );
        assert!(
            validate_pipewire_producer_node(10, Some("Video/Source"), None, Some("v4l2"), Some("11"), None).is_err()
        );
        assert!(
            validate_pipewire_producer_node(10, Some("Video/Source"), None, Some("libcamera"), Some("11"), None)
                .is_err()
        );
        assert!(validate_pipewire_producer_node(10, Some("Video/Source"), None, None, Some("99"), Some("88")).is_err());
    }

    fn test_backend() -> WaylandPipeWireBackend {
        WaylandPipeWireBackend {
            warnings: RefCell::default(),
            shared: Arc::new((Mutex::new(SharedPipeWireState::new()), Condvar::new())),
            cmd_tx: None,
            worker: None,
            target: CaptureTarget::Primary,
            source: CaptureSource::Monitor,
            stream_info: PortalStreamInfo {
                node_id: 10,
                pipewire_serial: Some("99".into()),
                position: Some((0, 0)),
                size: Some((1920, 1080)),
                source_type: Some(SOURCE_TYPE_MONITOR),
                mapping_id: Some("DP-1".into()),
            },
            bound_display: multi_monitor_discovery().displays[0].clone(),
            received: Cell::new(None),
            newest: Cell::new(false),
        }
    }

    #[test]
    fn topology_warnings_span_startup_and_frames_but_reset_on_reconnect() {
        use crate::display::{count_display_warnings, discover_gnome};

        count_display_warnings(|count| {
            for _ in 0..2 {
                let first = count() + 1;
                let mut backend = test_backend();
                let mut warnings = DisplayWarnings::default();
                let before = discover_gnome(&mut warnings, 7, true, 6144).unwrap();
                let after = discover_gnome(&mut warnings, 7, true, 6144).unwrap();
                assert_eq!(before, after);
                backend.bound_display = after.primary_display().unwrap();
                backend.stream_info.mapping_id = None;
                backend.stream_info.size = Some((3072, 1728));
                backend.warnings = RefCell::new(warnings);
                let verify = |id, complete, width| {
                    backend.verify_topology_with(|warnings| discover_gnome(warnings, id, complete, width))
                };
                assert_eq!(count(), first);
                for _ in 0..105 {
                    verify(7, true, 6144).unwrap();
                    assert_eq!(count(), first);
                }
                for _ in 0..2 {
                    assert!(verify(7, false, 6144).is_err());
                    assert_eq!(count(), first + 1);
                }
                assert!(verify(7, true, 6143).is_err());
                assert_eq!(count(), first + 2);
                let err = verify(8, true, 6144).unwrap_err();
                assert!(err.to_string().contains("layout changed while capturing"));
                assert_eq!(count(), first + 3);
                verify(7, true, 6144).unwrap();
                assert_eq!(count(), first + 4);
                verify(7, true, 3072).unwrap();
                assert_eq!(count(), first + 4);
                verify(7, true, 6144).unwrap();
                assert_eq!(count(), first + 5);
            }
        });
    }

    fn solid_frame(value: u8) -> DecodedRgbaFrame {
        DecodedRgbaFrame { width: 32, height: 32, rgba: vec![value; 32 * 32 * 4] }
    }

    #[test]
    fn resume_waits_for_a_new_buffer_but_static_streams_reuse_the_last_one() {
        let backend = test_backend();
        let read = || backend.wait_for_frame(Duration::from_millis(10), None, || Ok(()));
        let (lock, _) = &*backend.shared;
        let arrived = Instant::now() - Duration::from_millis(40);
        {
            let mut state = lock.lock().unwrap();
            state.on_stream_state(StreamStateEvent::Streaming, None);
            state.on_frame(solid_frame(1), arrived);
        }
        let (first, frame) = read().unwrap();
        assert_eq!(backend.frame_received_at(), Some(arrived), "the buffer's arrival, not its decode");
        let (same, cached) = read().unwrap();
        assert_eq!(first, same);
        assert!(Arc::ptr_eq(&frame, &cached));
        assert_eq!(backend.frame_received_at(), Some(arrived), "a reused buffer keeps its arrival");
        {
            let mut state = lock.lock().unwrap();
            state.on_stream_state(StreamStateEvent::Paused, None);
            state.on_frame(solid_frame(2), Instant::now());
            assert_eq!(state.phase, PipeWireStreamPhase::Paused);
            state.on_stream_state(StreamStateEvent::Streaming, None);
        }
        assert!(read().unwrap_err().to_string().contains("timed out"));
        assert_eq!(backend.source_frames_received(), Some(1));
        lock.lock().unwrap().on_frame(solid_frame(3), Instant::now());
        let (resumed, fresh) = read().unwrap();
        assert_ne!(first, resumed);
        assert_eq!(*fresh, solid_frame(3));
        assert_eq!(backend.source_frames_received(), Some(2));
    }

    #[test]
    fn a_retained_frame_is_the_newest_only_until_a_later_buffer_arrives() {
        let backend = test_backend();
        let read = || backend.wait_for_frame(Duration::from_millis(10), None, || Ok(()));
        let (lock, _) = &*backend.shared;
        let arrived = Instant::now() - Duration::from_millis(40);
        {
            let mut state = lock.lock().unwrap();
            state.on_stream_state(StreamStateEvent::Streaming, None);
            state.on_buffer(arrived);
            state.on_frame(solid_frame(1), arrived);
        }
        read().unwrap();
        assert!(backend.retained_frame_is_newest());

        let skipped = Instant::now();
        lock.lock().unwrap().on_buffer(skipped);
        let (_, kept) = read().unwrap();
        assert_eq!(*kept, solid_frame(1));
        assert_eq!(backend.frame_received_at(), Some(arrived));
        assert!(!backend.retained_frame_is_newest(), "a later buffer was dropped or is still decoding");

        lock.lock().unwrap().on_frame(solid_frame(2), skipped);
        read().unwrap();
        assert!(backend.retained_frame_is_newest());
    }

    #[test]
    fn pause_during_topology_check_retries_even_if_a_new_frame_is_already_cached() {
        let backend = test_backend();
        let (lock, _) = &*backend.shared;
        {
            let mut state = lock.lock().unwrap();
            state.on_stream_state(StreamStateEvent::Streaming, None);
            state.on_frame(solid_frame(1), Instant::now());
        }
        let mut checks = 0;
        let (_, frame) = backend
            .wait_for_frame(Duration::from_secs(1), None, || {
                checks += 1;
                if checks == 1 {
                    let mut state = lock.lock().unwrap();
                    state.on_stream_state(StreamStateEvent::Paused, None);
                    state.on_stream_state(StreamStateEvent::Streaming, None);
                    state.on_frame(solid_frame(2), Instant::now());
                }
                Ok(())
            })
            .unwrap();
        assert_eq!(checks, 2);
        assert_eq!(*frame, solid_frame(2));
    }

    #[test]
    fn same_size_format_change_and_format_loss_discard_cached_frames() {
        let backend = test_backend();
        let shared = &backend.shared;
        let mut data = StreamFormatState { format: Some(SpaPixelFormat::Bgrx), width: 32, height: 32 };
        let read = || backend.wait_for_frame(Duration::ZERO, None, || Ok(()));
        shared.0.lock().unwrap().on_stream_state(StreamStateEvent::Streaming, None);
        shared.0.lock().unwrap().on_frame(solid_frame(1), Instant::now());
        let (before, _) = read().unwrap();

        let bytes = serialize_pod_object(&Object {
            type_: SpaTypes::ObjectParamFormat.as_raw(),
            id: ParamType::Format.as_raw(),
            properties: vec![
                Property::new(FormatProperties::MediaType.as_raw(), Value::Id(Id(MediaType::Video.as_raw()))),
                Property::new(FormatProperties::MediaSubtype.as_raw(), Value::Id(Id(MediaSubtype::Raw.as_raw()))),
                Property::new(FormatProperties::VideoFormat.as_raw(), Value::Id(Id(VideoFormat::RGBA.as_raw()))),
                Property::new(
                    FormatProperties::VideoSize.as_raw(),
                    Value::Rectangle(Rectangle { width: 32, height: 32 }),
                ),
            ],
        })
        .unwrap();
        data.set_format(shared, Pod::from_bytes(&bytes)).unwrap();
        assert_eq!((data.format, data.width, data.height), (Some(SpaPixelFormat::Rgba), 32, 32));
        assert!(read().unwrap_err().to_string().contains("timed out"));
        shared.0.lock().unwrap().on_frame(solid_frame(2), Instant::now());
        let (after, frame) = read().unwrap();
        assert_ne!(before, after);
        assert_eq!(*frame, solid_frame(2));

        data.set_format(shared, None).unwrap();
        assert!(data.format.is_none());
        assert!(read().unwrap_err().to_string().contains("timed out"));
    }

    #[test]
    fn post_topology_liveness_check_drains_queued_revocation_synchronously() {
        PIPEWIRE_INIT.call_once(pw::init);
        let mut backend = test_backend();
        let shared = Arc::clone(&backend.shared);
        let queued_revocation = Arc::new(AtomicBool::new(false));
        let (cmd_tx, cmd_rx) = pw::channel::channel::<PwCommand>();

        let shared_worker = Arc::clone(&shared);
        let rev_worker = Arc::clone(&queued_revocation);
        let worker = std::thread::Builder::new()
            .name("test-pw-poll-drain".into())
            .spawn(move || {
                let mainloop = pw::main_loop::MainLoopRc::new(None).unwrap();
                let mainloop_cmd = mainloop.clone();
                let _attached = cmd_rx.attach(mainloop.loop_(), move |cmd| match cmd {
                    PwCommand::Quit => mainloop_cmd.quit(),
                    PwCommand::PollPortal(reply_tx) => {
                        if rev_worker.load(Ordering::Acquire) {
                            let reason = "Wayland portal ScreenCast session closed by compositor or user".to_owned();
                            if let Ok(mut guard) = shared_worker.0.lock() {
                                guard.on_fatal_error(reason.clone());
                            }
                            shared_worker.1.notify_all();
                            let _ = reply_tx.send(Some(reason));
                            mainloop_cmd.quit();
                        } else {
                            let _ = reply_tx.send(None);
                        }
                    }
                });
                mainloop.run();
            })
            .unwrap();

        backend.cmd_tx = Some(cmd_tx);
        backend.worker = Some(worker);

        let cancelled = AtomicBool::new(true);
        let err = backend.wait_for_frame(PIPEWIRE_READY_TIMEOUT, Some(&cancelled), || Ok(())).unwrap_err();
        assert!(err.to_string().contains("cancelled"));

        // Active stream with frame present passes synchronous portal poll.
        shared.0.lock().unwrap().on_stream_state(StreamStateEvent::Streaming, None);
        shared.0.lock().unwrap().on_frame(DecodedRgbaFrame { width: 2, height: 1, rgba: vec![7; 8] }, Instant::now());
        backend.check_not_terminated().unwrap();

        // Simulate `Session::Closed` sitting unread in the D-Bus socket while SharedPipeWireState
        // is still `Streaming` with a cached frame: `check_not_terminated()` must synchronously
        // drain it on the worker thread and reject frame delivery before the 100ms timer fires.
        queued_revocation.store(true, Ordering::Release);
        assert_eq!(shared.0.lock().unwrap().phase, PipeWireStreamPhase::Streaming);
        let err = backend.check_not_terminated().unwrap_err();
        assert!(err.to_string().contains("closed by compositor or user"));
        assert!(matches!(shared.0.lock().unwrap().phase, PipeWireStreamPhase::Failed(_)));

        backend.stop();
    }

    #[test]
    fn dbus_drain_handles_unrelated_signals_ahead_of_session_closed_and_fails_closed_on_flood() {
        // 1. Unit check: 10 unrelated messages queued ahead of revocation must all be drained.
        let mut remaining_noise = 10usize;
        let saw_closed = std::cell::Cell::new(false);
        let reason = drain_dbus_until_empty(
            MAX_DBUS_DRAIN_MESSAGES,
            || {
                if remaining_noise > 0 {
                    remaining_noise -= 1;
                    Ok(true)
                } else if !saw_closed.get() {
                    saw_closed.set(true);
                    Ok(true)
                } else {
                    Ok(false)
                }
            },
            || saw_closed.get().then(|| "Session::Closed".to_owned()),
        );
        assert_eq!(reason.as_deref(), Some("Session::Closed"));
        assert_eq!(remaining_noise, 0);

        // 2. Unit check: an unbounded flood beyond the drain limit must fail closed.
        let flood = drain_dbus_until_empty(4, || Ok(true), || None);
        assert!(flood.as_deref().is_some_and(|m| m.contains("exceeded pending message drain limit")));

        // 3. Real D-Bus session bus test (runs in CI and opendyv-lab container where dbus-daemon
        //    is installed): enqueue real NameOwnerChanged signals ahead of a real Session::Closed
        //    signal and verify a single `poll_terminal_reason()` call drains them all and detects
        //    the revocation.
        use dbus::channel::Sender as _;
        let Ok(daemon) = std::process::Command::new("dbus-daemon")
            .args(["--session", "--print-address=1", "--nofork"])
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
        else {
            return;
        };
        struct ChildGuard(std::process::Child);
        impl Drop for ChildGuard {
            fn drop(&mut self) {
                let _ = self.0.kill();
                let _ = self.0.wait();
            }
        }
        let mut guard = ChildGuard(daemon);
        let mut addr = String::new();
        if let Some(stdout) = guard.0.stdout.take() {
            let mut reader = std::io::BufReader::new(stdout);
            let _ = std::io::BufRead::read_line(&mut reader, &mut addr);
        }
        let addr = addr.trim();
        if addr.is_empty() {
            return;
        }

        let portal_conn = dbus::channel::Channel::open_private(addr)
            .and_then(|mut ch| {
                ch.register()?;
                Ok(DbusConnection::from(ch))
            })
            .expect("open simulated portal D-Bus connection");
        let client_conn = dbus::channel::Channel::open_private(addr)
            .and_then(|mut ch| {
                ch.register()?;
                Ok(DbusConnection::from(ch))
            })
            .expect("open client D-Bus connection");

        let portal_unique = portal_conn.unique_name().to_string();
        let owner_watch = PortalOwnerWatch::start(&client_conn, portal_unique).unwrap();
        let session_path_str = "/org/freedesktop/portal/desktop/session/test/s1";
        let session_path = dbus::Path::new(session_path_str).unwrap();
        let mut session = PortalSession::new(client_conn, owner_watch, session_path).unwrap();

        // Queue several unrelated NameOwnerChanged signals by requesting/releasing unrelated bus names.
        for i in 0..5 {
            let noise_name = format!("org.example.Noise{i}");
            let _ = portal_conn.request_name(&noise_name, false, false, false);
            let _ = portal_conn.release_name(&noise_name);
        }
        // Now emit Session::Closed from the simulated portal owner AFTER the noise signals.
        let closed_sig = Message::new_signal(session_path_str, PORTAL_SESSION_IFACE, "Closed").unwrap();
        portal_conn.send(closed_sig).unwrap();
        // Give dbus-daemon a brief moment to deliver all queued frames to client_conn's socket.
        std::thread::sleep(Duration::from_millis(50));

        let detected = session.poll_terminal_reason();
        assert!(
            detected.as_deref().is_some_and(|m| m.contains("closed by compositor or user")),
            "expected Session::Closed after draining queued NameOwnerChanged signals, got {detected:?}"
        );
        // Prevent PortalSession::Drop from trying to call Close on the mock peer.
        session.closed_by_us = true;
    }

    #[test]
    fn mapped_memfd_handles_unaligned_offset_and_rejects_truncated_backing_file() {
        use std::io::Write as _;
        use std::os::fd::AsRawFd as _;

        // SAFETY: `memfd_create` creates a private anonymous in-memory fd owned by `File`.
        let raw_fd = unsafe { libc::memfd_create(c"opendyv-pw-test".as_ptr(), libc::MFD_CLOEXEC) };
        assert!(raw_fd >= 0, "memfd_create failed");
        let mut file = unsafe { std::fs::File::from_raw_fd(raw_fd) };
        let mut payload = vec![0xAAu8; 4100];
        payload[4096..4100].copy_from_slice(&[10, 20, 30, 40]);
        file.write_all(&payload).unwrap();

        // Page-crossing unaligned offset (4093..4100) maps cleanly and returns exact slice.
        let mapped = MappedMemFd::map_readonly(file.as_raw_fd(), 4093, 7).unwrap();
        assert_eq!(mapped.as_slice(), &[0xAA, 0xAA, 0xAA, 10, 20, 30, 40]);
        drop(mapped);

        // Oversized range past backing file size is rejected before mmap (prevents SIGBUS).
        assert!(MappedMemFd::map_readonly(file.as_raw_fd(), 4096, 8).is_err());
        assert!(MappedMemFd::map_readonly(-1, 0, 4).is_err());
        assert!(MappedMemFd::map_readonly(file.as_raw_fd(), 0, 0).is_err());
    }
}
