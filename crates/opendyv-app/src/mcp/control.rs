use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use base64::Engine as _;
use opendyv_auth::sanitize_diagnostic_text;
use opendyv_platform::{
    CaptureTarget, DesktopCommandExecutor, DisplayInfo, ExecutorConfig, GhostFrame, GhostPreview, H264ScreenCapturer,
    InputBackendKind, InputOutcome, LensSlot, LensSource, LensStep, OverlayState, PictureSize, PlatformError,
    PolicyEdit, PrivacyMaskProvider, WindowRect, same_session_display,
};
use opendyv_protocol::{CommandBody, CommandKind};
use serde::Serialize;
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};
use tokio::time::Instant;
use tracing::warn;

use crate::preferences::{LauncherSlot, resolve_lens_choice};
use crate::privacy_args::SessionLens;
use crate::runner::{
    ConfirmHandler, ConfirmRequest, ConfirmResponse, ConfirmSource, MAX_LOCAL_CONFIRMATIONS, PrivacyAction, RunOptions,
    SessionBindMeta, SessionGhost, SessionPrivacy, UNUSABLE_PREFERENCES, check_lens_session, command_kind_label,
    injects_nothing, launch_display, local_confirm_prompts, privacy_audit_line, privacy_block_code,
    sanitize_terminal_text,
};

use super::{Output, Stop, parse_mcp_privacy, stop};

pub(super) const MIN_STEPS: usize = 1;
pub(super) const MAX_STEPS: usize = 50;
pub(super) const MAX_KEY_BYTES: usize = 256;
pub(super) const MAX_TEXT_BYTES: usize = 4096;
pub(super) const MAX_WAIT_MS: u64 = 30_000;
pub(super) const DEFAULT_WAIT_STILL_QUIET_MS: u64 = 300;
pub(super) const MAX_WAIT_STILL_QUIET_MS: u64 = 10_000;
pub(super) const DEFAULT_WAIT_STILL_TIMEOUT_MS: u64 = 5_000;
pub(super) const MAX_WAIT_STILL_TIMEOUT_MS: u64 = 30_000;
const MAX_CLICK_COORD: f64 = 1_000_000.0;

#[cfg(test)]
pub(super) type TestDisplayFn =
    Arc<dyn Fn(bool, bool) -> Result<(Option<InputBackendKind>, DisplayInfo)> + Send + Sync>;

#[cfg(test)]
pub(super) type TestCaptureFn =
    Arc<dyn Fn(&DisplayInfo, u32, u32, &AtomicBool) -> Result<H264ScreenCapturer, PlatformError> + Send + Sync>;

#[cfg(test)]
pub(super) type TestValidateTextFn = Arc<dyn Fn(&str) -> Result<(), PlatformError> + Send + Sync>;

#[cfg(test)]
pub(super) type TestFailExecuteFn = Arc<dyn Fn(&CommandBody) -> Option<String> + Send + Sync>;

#[cfg(test)]
pub(super) type TestCaptureDelayFn = Arc<dyn Fn(usize, &AtomicBool) + Send + Sync>;

#[cfg(test)]
pub(super) type TestGhostStartFuture = std::pin::Pin<Box<dyn std::future::Future<Output = Result<()>> + Send>>;

#[cfg(test)]
pub(super) type TestGhostStopFuture =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), PlatformError>> + Send>>;

#[cfg(test)]
pub(super) struct TestGhostHook {
    pub display: DisplayInfo,
    pub start: Arc<dyn Fn() -> TestGhostStartFuture + Send + Sync>,
    pub stop: Arc<dyn Fn() -> TestGhostStopFuture + Send + Sync>,
    pub launched: Arc<std::sync::atomic::AtomicUsize>,
}

#[cfg(test)]
#[derive(Clone, Default)]
pub(super) struct TestControlBackend {
    pub display: Option<TestDisplayFn>,
    pub capture: Option<TestCaptureFn>,
    pub validate_text: Option<TestValidateTextFn>,
    pub fail_execute: Option<TestFailExecuteFn>,
    pub capture_delay: Option<TestCaptureDelayFn>,
    pub ghost_hook: Option<Arc<TestGhostHook>>,
    /// Keep the executor in dry-run even when `opts.dry_run` is false so offline tests can exercise
    /// live elicitation and display checks without injecting real input into any desktop.
    pub force_executor_dry_run: bool,
    pub zero_settle: bool,
    pub started: Option<Arc<std::sync::atomic::AtomicUsize>>,
    pub captured_count: Option<Arc<std::sync::atomic::AtomicUsize>>,
}

pub(super) fn tool_schema(privacy_schema: Value) -> Value {
    let key_step = json!({
        "type": "object",
        "properties": {
            "kind": {"const": "key"},
            "key": {"type": "string", "minLength": 1, "maxLength": MAX_KEY_BYTES}
        },
        "required": ["kind", "key"],
        "additionalProperties": false
    });
    let type_step = json!({
        "type": "object",
        "properties": {
            "kind": {"const": "type"},
            "text": {"type": "string", "minLength": 1, "maxLength": MAX_TEXT_BYTES}
        },
        "required": ["kind", "text"],
        "additionalProperties": false
    });
    let click_pixels_step = json!({
        "type": "object",
        "properties": {
            "kind": {"const": "click"},
            "coordinates": {"const": "pixels"},
            "x": {"type": "number", "minimum": 0, "maximum": MAX_CLICK_COORD},
            "y": {"type": "number", "minimum": 0, "maximum": MAX_CLICK_COORD},
            "button": {"type": "string", "enum": ["left", "right", "middle"]},
            "action": {"type": "string", "enum": ["single", "double", "triple"]}
        },
        "required": ["kind", "coordinates", "x", "y"],
        "additionalProperties": false
    });
    let click_normalized_step = json!({
        "type": "object",
        "properties": {
            "kind": {"const": "click"},
            "coordinates": {"const": "normalized"},
            "x": {"type": "number", "minimum": 0, "maximum": 1},
            "y": {"type": "number", "minimum": 0, "maximum": 1},
            "button": {"type": "string", "enum": ["left", "right", "middle"]},
            "action": {"type": "string", "enum": ["single", "double", "triple"]}
        },
        "required": ["kind", "coordinates", "x", "y"],
        "additionalProperties": false
    });
    let wait_step = json!({
        "type": "object",
        "properties": {
            "kind": {"const": "wait"},
            "ms": {"type": "integer", "minimum": 1, "maximum": MAX_WAIT_MS}
        },
        "required": ["kind", "ms"],
        "additionalProperties": false
    });
    let wait_still_step = json!({
        "type": "object",
        "properties": {
            "kind": {"const": "wait_still"},
            "quiet_ms": {"type": "integer", "minimum": 1, "maximum": MAX_WAIT_STILL_QUIET_MS},
            "timeout_ms": {"type": "integer", "minimum": 1, "maximum": MAX_WAIT_STILL_TIMEOUT_MS}
        },
        "required": ["kind"],
        "additionalProperties": false
    });
    json!({
        "name": "control",
        "description": "Run 1 to 50 local desktop steps (key, type, click, wait, wait_still) without a Skydive \
            session and return per-step results plus a privacy-filtered PNG (unless --no-video). Enabled only with \
            --allow-control; returned screenshots may be forwarded to the caller's model provider. Can control the \
            desktop unless started with --dry-run. Optional privacy restrictions can only tighten this call and \
            never weaken local rules or CLI locks.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "steps": {
                    "type": "array",
                    "minItems": MIN_STEPS,
                    "maxItems": MAX_STEPS,
                    "items": {
                        "oneOf": [
                            key_step,
                            type_step,
                            click_pixels_step,
                            click_normalized_step,
                            wait_step,
                            wait_still_step
                        ]
                    }
                },
                "timeout_secs": {"type": "number", "exclusiveMinimum": 0},
                "privacy": privacy_schema
            },
            "required": ["steps"],
            "additionalProperties": false
        },
        "annotations": {
            "readOnlyHint": false,
            "destructiveHint": true,
            "idempotentHint": false,
            "openWorldHint": false
        }
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClickButton {
    Left,
    Right,
    Middle,
}

impl ClickButton {
    fn as_str(self) -> &'static str {
        match self {
            Self::Left => "left",
            Self::Right => "right",
            Self::Middle => "middle",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClickAction {
    Single,
    Double,
    Triple,
}

impl ClickAction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Double => "double",
            Self::Triple => "triple",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClickCoordinates {
    Pixels,
    Normalized,
}

#[derive(Debug, Clone, PartialEq)]
enum ControlStep {
    Key { key: String, is_chord: bool },
    Type { text: String },
    Click { x: f64, y: f64, coordinates: ClickCoordinates, button: ClickButton, action: ClickAction },
    Wait { ms: u64 },
    WaitStill { quiet_ms: u64, timeout_ms: u64 },
}

fn pixel_to_normalized(x: f64, y: f64, width: u32, height: u32) -> Result<(f64, f64), String> {
    if width == 0 || height == 0 {
        return Err("click pixel coordinates unavailable for zero-sized target".into());
    }
    let w = f64::from(width);
    let h = f64::from(height);
    if !x.is_finite() || !y.is_finite() || !(0.0..w).contains(&x) || !(0.0..h).contains(&y) {
        return Err(format!("click pixel coordinates out of bounds for {width}x{height}"));
    }
    Ok(((x / w).clamp(0.0, 1.0), (y / h).clamp(0.0, 1.0)))
}

impl ControlStep {
    fn kind_name(&self) -> &'static str {
        match self {
            Self::Key { .. } => "key",
            Self::Type { .. } => "type",
            Self::Click { .. } => "click",
            Self::Wait { .. } => "wait",
            Self::WaitStill { .. } => "wait_still",
        }
    }

    fn resolve_command(
        &self,
        executor: &DesktopCommandExecutor,
        latest_frame: Option<&CapturedFrame>,
        display: &DisplayInfo,
    ) -> Result<Option<CommandBody>, String> {
        match self {
            Self::Key { key, is_chord: false } => {
                let mut cmd = CommandBody::empty(CommandKind::Press);
                cmd.key = Some(key.clone());
                Ok(Some(cmd))
            }
            Self::Key { key, is_chord: true } => {
                let mut cmd = CommandBody::empty(CommandKind::Hotkey);
                cmd.name = Some(key.clone());
                Ok(Some(cmd))
            }
            Self::Type { text } => {
                let mut cmd = CommandBody::empty(CommandKind::Text);
                cmd.text = Some(text.clone());
                Ok(Some(cmd))
            }
            Self::Click { x, y, coordinates, button, action } => {
                let (rx, ry) = match coordinates {
                    ClickCoordinates::Normalized => (*x, *y),
                    ClickCoordinates::Pixels => {
                        if let Some(lens) = executor.lens().and_then(|slot| slot.load()) {
                            if let Some(transform) = lens.transform() {
                                let encoded = transform.encoded();
                                pixel_to_normalized(*x, *y, encoded.width, encoded.height)?
                            } else {
                                // Paused or unanchored lens: let PrivacyGate return lens_paused / lens_unanchored.
                                (0.0, 0.0)
                            }
                        } else {
                            let (width, height) = latest_frame
                                .map(|frame| (frame.width, frame.height))
                                .unwrap_or((display.width, display.height));
                            pixel_to_normalized(*x, *y, width, height)?
                        }
                    }
                };
                let mut cmd = CommandBody::empty(CommandKind::Click);
                cmd.x = Some(rx);
                cmd.y = Some(ry);
                cmd.absolute = Some(true);
                cmd.button = Some(button.as_str().into());
                cmd.action = Some(action.as_str().into());
                Ok(Some(cmd))
            }
            Self::Wait { .. } | Self::WaitStill { .. } => Ok(None),
        }
    }
}

pub(super) struct ControlArgs {
    steps: Vec<ControlStep>,
    pub(super) deadline: Option<Instant>,
    pub(super) mcp_edits: Vec<PolicyEdit>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModifierKind {
    Shift,
    Control,
    Alt,
    Meta,
    CapsLock,
}

fn validate_key_part(part: &str) -> Result<Option<ModifierKind>, &'static str> {
    if part == " " {
        return Ok(None);
    }
    let lower = part.trim().to_lowercase();
    if lower.is_empty() || lower.chars().any(char::is_control) {
        return Err("Invalid key name");
    }
    match lower.as_str() {
        "shift" => Ok(Some(ModifierKind::Shift)),
        "ctrl" | "control" => Ok(Some(ModifierKind::Control)),
        "alt" | "option" => Ok(Some(ModifierKind::Alt)),
        "cmd" | "command" => {
            if cfg!(target_os = "macos") {
                Ok(Some(ModifierKind::Meta))
            } else {
                Ok(Some(ModifierKind::Control))
            }
        }
        "super" | "meta" | "win" => Ok(Some(ModifierKind::Meta)),
        "caps_lock" | "capslock" => Ok(Some(ModifierKind::CapsLock)),
        "return" | "enter" | "tab" | "space" | "backspace" | "delete" | "del" | "escape" | "esc" | "up" | "arrowup"
        | "down" | "arrowdown" | "left" | "arrowleft" | "right" | "arrowright" | "home" | "end" | "pageup"
        | "page_up" | "pagedown" | "page_down" | "plus" | "f1" | "f2" | "f3" | "f4" | "f5" | "f6" | "f7" | "f8"
        | "f9" | "f10" | "f11" | "f12" => Ok(None),
        #[cfg(any(target_os = "windows", all(unix, not(target_os = "macos"))))]
        "insert" | "ins" | "print_screen" | "printscreen" | "prtsc" | "print" | "menu" | "context_menu"
        | "contextmenu" | "apps" => Ok(None),
        s if s.chars().count() == 1 => Ok(None),
        _ => Err("Unsupported key name"),
    }
}

fn parse_key_step(raw: &str) -> Result<ControlStep, &'static str> {
    if raw.is_empty() || raw.len() > MAX_KEY_BYTES || raw.chars().any(char::is_control) {
        return Err("Invalid key step: expected a valid key or '+'-separated key chord");
    }
    if raw == " " || raw == "+" {
        return Ok(ControlStep::Key { key: raw.to_owned(), is_chord: false });
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Invalid key step: key must not be blank");
    }
    if trimmed == "+" {
        return Ok(ControlStep::Key { key: "+".to_owned(), is_chord: false });
    }
    if trimmed.contains('+') {
        let mut seen_modifiers = Vec::new();
        for piece in trimmed.split('+') {
            let part = piece.trim();
            if part.is_empty() {
                return Err("Invalid key chord: empty key between '+' separators");
            }
            if let Some(modifier) = validate_key_part(part)? {
                if seen_modifiers.contains(&modifier) {
                    return Err("Invalid key chord: duplicate modifier");
                }
                seen_modifiers.push(modifier);
            }
        }
        Ok(ControlStep::Key { key: trimmed.to_owned(), is_chord: true })
    } else {
        validate_key_part(trimmed)?;
        Ok(ControlStep::Key { key: trimmed.to_owned(), is_chord: false })
    }
}

fn parse_u64_in_range(value: &Value, min: u64, max: u64, err: &'static str) -> Result<u64, &'static str> {
    let n = value.as_u64().ok_or(err)?;
    if (min..=max).contains(&n) { Ok(n) } else { Err(err) }
}

fn parse_step(value: &Value) -> Result<ControlStep, &'static str> {
    const INVALID_STEP: &str = "Invalid control step; expected kind in key, type, click, wait, wait_still";
    let obj = value.as_object().ok_or(INVALID_STEP)?;
    let kind = obj.get("kind").and_then(Value::as_str).ok_or(INVALID_STEP)?;
    match kind {
        "key" => {
            if obj.keys().any(|k| !matches!(k.as_str(), "kind" | "key")) {
                return Err("Invalid key step: unexpected field");
            }
            let raw = obj.get("key").and_then(Value::as_str).ok_or("Invalid key step: expected string key")?;
            parse_key_step(raw)
        }
        "type" => {
            if obj.keys().any(|k| !matches!(k.as_str(), "kind" | "text")) {
                return Err("Invalid type step: unexpected field");
            }
            let text = obj.get("text").and_then(Value::as_str).ok_or("Invalid type step: expected string text")?;
            if text.is_empty() || text.len() > MAX_TEXT_BYTES || text.contains('\0') {
                return Err("Invalid type step: text must be 1 to 4096 bytes without NUL characters");
            }
            Ok(ControlStep::Type { text: text.to_owned() })
        }
        "click" => {
            if obj.keys().any(|k| !matches!(k.as_str(), "kind" | "coordinates" | "x" | "y" | "button" | "action")) {
                return Err("Invalid click step: unexpected field");
            }
            let coordinates = match obj.get("coordinates").and_then(Value::as_str) {
                Some("pixels") => ClickCoordinates::Pixels,
                Some("normalized") => ClickCoordinates::Normalized,
                _ => return Err("Invalid click step: coordinates must be \"pixels\" or \"normalized\""),
            };
            let (max_coord, coord_err) = match coordinates {
                ClickCoordinates::Pixels => {
                    (MAX_CLICK_COORD, "Invalid click step: expected finite non-negative pixel x and y coordinates")
                }
                ClickCoordinates::Normalized => (1.0, "Invalid click step: normalized x and y must be within 0..=1"),
            };
            let coord = |name: &str| -> Result<f64, &'static str> {
                let v = obj.get(name).and_then(Value::as_f64).ok_or(coord_err)?;
                if !v.is_finite() || !(0.0..=max_coord).contains(&v) {
                    return Err(coord_err);
                }
                Ok(v)
            };
            let x = coord("x")?;
            let y = coord("y")?;
            let button = match obj.get("button") {
                None => ClickButton::Left,
                Some(v) => match v.as_str() {
                    Some("left") => ClickButton::Left,
                    Some("right") => ClickButton::Right,
                    Some("middle") => ClickButton::Middle,
                    _ => return Err("Invalid click step: button must be left, right, or middle"),
                },
            };
            let action = match obj.get("action") {
                None => ClickAction::Single,
                Some(v) => match v.as_str() {
                    Some("single") => ClickAction::Single,
                    Some("double") => ClickAction::Double,
                    Some("triple") => ClickAction::Triple,
                    _ => return Err("Invalid click step: action must be single, double, or triple"),
                },
            };
            Ok(ControlStep::Click { x, y, coordinates, button, action })
        }
        "wait" => {
            if obj.keys().any(|k| !matches!(k.as_str(), "kind" | "ms")) {
                return Err("Invalid wait step: unexpected field");
            }
            let raw = obj.get("ms").ok_or("Invalid wait step: expected integer ms in 1..=30000")?;
            let ms = parse_u64_in_range(raw, 1, MAX_WAIT_MS, "Invalid wait step: expected integer ms in 1..=30000")?;
            Ok(ControlStep::Wait { ms })
        }
        "wait_still" => {
            if obj.keys().any(|k| !matches!(k.as_str(), "kind" | "quiet_ms" | "timeout_ms")) {
                return Err("Invalid wait_still step: unexpected field");
            }
            let quiet_ms = match obj.get("quiet_ms") {
                None => DEFAULT_WAIT_STILL_QUIET_MS,
                Some(v) => parse_u64_in_range(
                    v,
                    1,
                    MAX_WAIT_STILL_QUIET_MS,
                    "Invalid wait_still step: quiet_ms must be an integer in 1..=10000",
                )?,
            };
            let timeout_ms = match obj.get("timeout_ms") {
                None => DEFAULT_WAIT_STILL_TIMEOUT_MS,
                Some(v) => parse_u64_in_range(
                    v,
                    1,
                    MAX_WAIT_STILL_TIMEOUT_MS,
                    "Invalid wait_still step: timeout_ms must be an integer in 1..=30000",
                )?,
            };
            if timeout_ms < quiet_ms {
                return Err("Invalid wait_still step: timeout_ms must be at least quiet_ms");
            }
            Ok(ControlStep::WaitStill { quiet_ms, timeout_ms })
        }
        _ => Err(INVALID_STEP),
    }
}

impl ControlArgs {
    pub(super) fn parse(args: &Value) -> Result<Self, &'static str> {
        const EXPECTED: &str =
            "Expected steps (1 to 50 items), optional positive timeout_secs, and optional privacy restrictions";
        let obj = args.as_object().ok_or(EXPECTED)?;
        if obj.keys().any(|key| !matches!(key.as_str(), "steps" | "timeout_secs" | "privacy")) {
            return Err(EXPECTED);
        }
        let raw_steps = obj.get("steps").and_then(Value::as_array).ok_or(EXPECTED)?;
        if !(MIN_STEPS..=MAX_STEPS).contains(&raw_steps.len()) {
            return Err("Expected between 1 and 50 control steps");
        }
        let mut steps = Vec::with_capacity(raw_steps.len());
        for raw in raw_steps {
            steps.push(parse_step(raw)?);
        }
        let deadline = match obj.get("timeout_secs") {
            None => None,
            Some(value) => {
                let secs = value.as_f64().ok_or(EXPECTED)?;
                if !secs.is_finite() || secs <= 0.0 {
                    return Err(EXPECTED);
                }
                let duration = Duration::try_from_secs_f64(secs).map_err(|_| EXPECTED)?;
                Some(Instant::now().checked_add(duration).ok_or(EXPECTED)?)
            }
        };
        let mcp_edits = match obj.get("privacy") {
            None => Vec::new(),
            Some(privacy) => parse_mcp_privacy(privacy)?,
        };
        Ok(Self { steps, deadline, mcp_edits })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CapturedFrame {
    width: u32,
    height: u32,
    rgb: Vec<u8>,
}

fn rgba_to_rgb_resized(rgba: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Result<Vec<u8>, PlatformError> {
    let expected = usize::try_from(src_w)
        .ok()
        .and_then(|w| usize::try_from(src_h).ok().and_then(|h| w.checked_mul(h)?.checked_mul(4)));
    if expected != Some(rgba.len()) || dst_w == 0 || dst_h == 0 {
        return Err(PlatformError::Capture("invalid captured RGBA frame dimensions".into()));
    }
    let resized;
    let src_rgba = if (src_w, src_h) == (dst_w, dst_h) {
        rgba
    } else {
        use fast_image_resize::{
            FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer,
            images::{Image, ImageRef},
        };
        let src = ImageRef::new(src_w, src_h, rgba, PixelType::U8x4)
            .map_err(|err| PlatformError::Capture(err.to_string()))?;
        let mut dst = Image::new(dst_w, dst_h, PixelType::U8x4);
        let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear)).use_alpha(false);
        Resizer::new().resize(&src, &mut dst, &options).map_err(|err| PlatformError::Capture(err.to_string()))?;
        resized = dst.into_vec();
        resized.as_slice()
    };
    let pixels =
        (dst_w as usize).checked_mul(dst_h as usize).ok_or_else(|| PlatformError::Capture("overflow".into()))?;
    let mut rgb = Vec::with_capacity(pixels * 3);
    for px in src_rgba.as_chunks::<4>().0 {
        rgb.extend_from_slice(&px[..3]);
    }
    Ok(rgb)
}

fn encode_png(frame: &CapturedFrame) -> Result<Vec<u8>> {
    let expected = (frame.width as usize).checked_mul(frame.height as usize).and_then(|n| n.checked_mul(3));
    if frame.width == 0 || frame.height == 0 || expected != Some(frame.rgb.len()) {
        bail!("invalid frame dimensions for PNG encoding");
    }
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, frame.width, frame.height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Fast);
    let mut writer = encoder.write_header().context("failed to write PNG header")?;
    writer.write_image_data(&frame.rgb).context("failed to encode PNG image data")?;
    writer.finish().context("failed to finish PNG stream")?;
    Ok(bytes)
}

enum CaptureCmd {
    Capture(oneshot::Sender<Result<CapturedFrame, PlatformError>>),
    Stop,
}

type CaptureJoin = Arc<Mutex<Option<JoinHandle<()>>>>;

struct ControlCapture {
    cancel: Arc<AtomicBool>,
    cmd_tx: std::sync::mpsc::Sender<CaptureCmd>,
    join: CaptureJoin,
}

enum CaptureWait {
    Frame(CapturedFrame),
    Error(PlatformError),
    Cancelled,
    TimedOut,
}

impl ControlCapture {
    #[allow(clippy::too_many_arguments)]
    fn spawn(
        cancel: Arc<AtomicBool>,
        display: DisplayInfo,
        privacy: Arc<PrivacyMaskProvider>,
        lens: Option<(SessionLens, Option<LensSource>, Arc<LensSlot>)>,
        open_backend: impl FnOnce(&AtomicBool, GhostPreview) -> Result<H264ScreenCapturer, PlatformError> + Send + 'static,
        #[cfg(test)] captured_count: Option<Arc<std::sync::atomic::AtomicUsize>>,
        #[cfg(test)] capture_delay: Option<TestCaptureDelayFn>,
    ) -> Result<(Self, oneshot::Receiver<Result<CapturedFrame, PlatformError>>)> {
        let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<CaptureCmd>();
        let (ready_tx, ready_rx) = oneshot::channel();
        let flag = Arc::clone(&cancel);
        let handle = thread::Builder::new()
            .name("opendyv-mcp-capture".into())
            .spawn(move || {
                if flag.load(Ordering::Acquire) {
                    let _ = ready_tx.send(Err(PlatformError::Capture("capture cancelled".into())));
                    return;
                }
                let preview = GhostPreview::default();
                let mut capturer = match open_backend(&flag, preview.clone()) {
                    Ok(capturer) => capturer,
                    Err(err) => {
                        let _ = ready_tx.send(Err(err));
                        return;
                    }
                };
                capturer.set_privacy(Arc::clone(&privacy));
                capturer.set_preview(preview.clone());
                if let Some((lens, source, slot)) = lens {
                    match lens {
                        SessionLens::Desktop(scope) => {
                            let rect = WindowRect::from(&display);
                            let encoded = match capturer.lens_frame_size(rect) {
                                Ok(size) => size,
                                Err(err) => {
                                    capturer.stop();
                                    let _ = ready_tx.send(Err(err));
                                    return;
                                }
                            };
                            if let Err(err) = slot.show_with_source(scope, rect, encoded, source) {
                                capturer.stop();
                                let _ = ready_tx
                                    .send(Err(PlatformError::Capture(format!("cannot start the App Lens: {err}"))));
                                return;
                            }
                        }
                        SessionLens::Portal => {
                            slot.set_portal_source(source);
                        }
                    }
                    capturer.set_lens(slot);
                } else {
                    capturer.set_lens(Arc::clone(privacy.lens()));
                }

                let mut last_preview: Option<Arc<GhostFrame>> = None;
                #[cfg(test)]
                let mut capture_index: usize = 0;
                let mut capture_one = |capturer: &mut H264ScreenCapturer| -> Result<CapturedFrame, PlatformError> {
                    #[cfg(test)]
                    {
                        let idx = capture_index;
                        capture_index += 1;
                        if let Some(delay) = &capture_delay {
                            delay(idx, &flag);
                        }
                    }
                    if flag.load(Ordering::Acquire) {
                        return Err(PlatformError::Capture("capture cancelled".into()));
                    }
                    let encoded = capturer.capture_and_encode_cancellable(Some(&flag))?;
                    if !same_session_display(&display, capturer.display()) {
                        return Err(PlatformError::Capture("display layout changed, restart the session".into()));
                    }
                    #[cfg(test)]
                    if let Some(counter) = &captured_count {
                        counter.fetch_add(1, Ordering::SeqCst);
                    }
                    let fresh = preview
                        .latest()
                        .filter(|frame| last_preview.as_ref().is_none_or(|prev| !Arc::ptr_eq(prev, frame)))
                        .ok_or_else(|| {
                            PlatformError::Capture("privacy-filtered frame was not published by capture".into())
                        })?;
                    let rgb =
                        rgba_to_rgb_resized(&fresh.rgba, fresh.width, fresh.height, encoded.width, encoded.height)?;
                    last_preview = Some(fresh);
                    Ok(CapturedFrame { width: encoded.width, height: encoded.height, rgb })
                };

                let initial = capture_one(&mut capturer);
                let opened = initial.is_ok();
                if ready_tx.send(initial).is_err() || !opened {
                    capturer.stop();
                    return;
                }
                while let Ok(cmd) = cmd_rx.recv() {
                    match cmd {
                        CaptureCmd::Capture(reply) => {
                            let res = capture_one(&mut capturer);
                            let _ = reply.send(res);
                        }
                        CaptureCmd::Stop => break,
                    }
                }
                capturer.stop();
            })
            .context("failed to spawn local control capture worker")?;
        Ok((Self { cancel, cmd_tx, join: Arc::new(Mutex::new(Some(handle))) }, ready_rx))
    }

    async fn capture_until(&self, cancel_rx: &mut watch::Receiver<bool>, deadline: Option<Instant>) -> CaptureWait {
        if *cancel_rx.borrow() {
            return CaptureWait::Cancelled;
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            self.signal_stop();
            return CaptureWait::TimedOut;
        }
        let (tx, rx) = oneshot::channel();
        if self.cmd_tx.send(CaptureCmd::Capture(tx)).is_err() {
            return CaptureWait::Error(PlatformError::Capture("capture worker stopped".into()));
        }
        let limit = async {
            match deadline {
                Some(d) => tokio::time::sleep_until(d).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx) => CaptureWait::Cancelled,
            _ = limit => {
                self.signal_stop();
                CaptureWait::TimedOut
            }
            res = rx => match res {
                Ok(Ok(frame)) => {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        self.signal_stop();
                        CaptureWait::TimedOut
                    } else {
                        CaptureWait::Frame(frame)
                    }
                }
                Ok(Err(err)) => CaptureWait::Error(err),
                Err(_) => CaptureWait::Error(PlatformError::Capture("capture worker stopped".into())),
            },
        }
    }

    fn signal_stop(&self) {
        self.cancel.store(true, Ordering::Release);
        let _ = self.cmd_tx.send(CaptureCmd::Stop);
    }

    fn join(thread: &CaptureJoin) {
        let mut slot = thread.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(handle) = slot.take() {
            let _ = handle.join();
        }
    }

    async fn stop_and_join(self) {
        self.signal_stop();
        let thread = Arc::clone(&self.join);
        let _ = tokio::task::spawn_blocking(move || Self::join(&thread)).await;
    }
}

impl Drop for ControlCapture {
    fn drop(&mut self) {
        self.signal_stop();
        let join = || Self::join(&self.join);
        if tokio::runtime::Handle::try_current()
            .is_ok_and(|rt| rt.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread)
        {
            tokio::task::block_in_place(join);
        } else {
            join();
        }
    }
}

struct AbortOnDrop(tokio::task::AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn wait_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    let _ = cancel_rx.wait_for(|cancelled| *cancelled).await;
}

/// Runs ghost desktop startup while keeping ownership across cancellation so any in-progress
/// startup finishes and tears down before the active MCP session slot is released.
async fn start_ghost_cancellable<T, F, S, SFut>(
    cancel_rx: &mut watch::Receiver<bool>,
    start: F,
    stop: S,
) -> Result<Option<T>>
where
    F: std::future::Future<Output = Result<T>>,
    S: FnOnce(T) -> SFut,
    SFut: std::future::Future<Output = Result<(), PlatformError>>,
{
    if *cancel_rx.borrow() {
        return Ok(None);
    }
    tokio::pin!(start);
    tokio::select! {
        biased;
        _ = wait_cancelled(cancel_rx) => {
            if let Ok(desktop) = start.await
                && let Err(err) = stop(desktop).await
            {
                warn!("Failed to stop ghost desktop after cancelled startup: {err}");
            }
            Ok(None)
        }
        desktop = &mut start => desktop.map(Some),
    }
}

#[derive(Serialize)]
struct StepResult {
    index: usize,
    kind: &'static str,
    ok: bool,
    line: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

#[derive(Serialize)]
struct ImageMeta {
    mime_type: &'static str,
    width: u32,
    height: u32,
    bytes: usize,
}

#[derive(Serialize)]
struct ControlSummary {
    outcome: &'static str,
    dry_run: bool,
    executed_steps: usize,
    failed_steps: usize,
    steps: Vec<StepResult>,
    #[serde(skip_serializing_if = "Option::is_none")]
    image: Option<ImageMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
}

struct ProgressEmitter {
    output: Output,
    token: Option<Value>,
    count: u64,
}

impl ProgressEmitter {
    fn emit(&mut self, message: impl Into<String>) {
        if let Some(token) = &self.token {
            self.count += 1;
            self.output.send(json!({
                "jsonrpc": "2.0",
                "method": "notifications/progress",
                "params": {
                    "progressToken": token,
                    "progress": self.count,
                    "message": message.into(),
                }
            }));
        }
    }
}

enum WaitStillError {
    Cancelled,
    TimedOut { last_frame: Option<CapturedFrame> },
    Capture(PlatformError),
}

async fn run_wait_still(
    capture: &ControlCapture,
    quiet_ms: u64,
    timeout_ms: u64,
    cancel_rx: &mut watch::Receiver<bool>,
    executor: &DesktopCommandExecutor,
) -> Result<CapturedFrame, WaitStillError> {
    let quiet = Duration::from_millis(quiet_ms);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms);
    let poll = Duration::from_millis((quiet_ms / 2).clamp(10, 100));

    let mut prev = match capture.capture_until(cancel_rx, Some(deadline)).await {
        CaptureWait::Cancelled => return Err(WaitStillError::Cancelled),
        CaptureWait::TimedOut => return Err(WaitStillError::TimedOut { last_frame: None }),
        CaptureWait::Error(err) => return Err(WaitStillError::Capture(err)),
        CaptureWait::Frame(frame) => frame,
    };
    executor.set_picture_size(PictureSize { width: prev.width, height: prev.height });
    let mut still_since = Instant::now();
    if still_since >= deadline {
        return Err(WaitStillError::TimedOut { last_frame: Some(prev) });
    }

    loop {
        let now = Instant::now();
        if now >= deadline {
            return Err(WaitStillError::TimedOut { last_frame: Some(prev) });
        }
        let target = (still_since + quiet).min(deadline);
        let next_poll = (now + poll).min(target);
        tokio::select! {
            biased;
            _ = wait_cancelled(cancel_rx) => return Err(WaitStillError::Cancelled),
            _ = tokio::time::sleep_until(next_poll) => {}
        }
        if Instant::now() >= deadline {
            return Err(WaitStillError::TimedOut { last_frame: Some(prev) });
        }
        let curr = match capture.capture_until(cancel_rx, Some(deadline)).await {
            CaptureWait::Cancelled => return Err(WaitStillError::Cancelled),
            CaptureWait::TimedOut => return Err(WaitStillError::TimedOut { last_frame: None }),
            CaptureWait::Error(err) => return Err(WaitStillError::Capture(err)),
            CaptureWait::Frame(frame) => frame,
        };
        let captured_at = Instant::now();
        executor.set_picture_size(PictureSize { width: curr.width, height: curr.height });
        if captured_at >= deadline {
            return Err(WaitStillError::TimedOut { last_frame: Some(curr) });
        }
        if curr == prev {
            if captured_at.saturating_duration_since(still_since) >= quiet {
                return Ok(curr);
            }
        } else {
            prev = curr;
            still_since = captured_at;
        }
    }
}

fn emit_mcp_privacy_audit(kind: &CommandKind, action: PrivacyAction) {
    let line = privacy_audit_line(kind, &action, None, None);
    eprintln!("[privacy] {}", sanitize_terminal_text(&line));
}

enum StepExecOutcome {
    Ok,
    Denied(String),
    Failed(String),
    Cancelled,
}

fn current_lens_geometry(executor: &DesktopCommandExecutor) -> Option<(WindowRect, PictureSize)> {
    let lens = executor.lens()?.load()?;
    let transform = lens.transform()?;
    Some((transform.rect(), transform.encoded()))
}

fn lens_matches_latest_snapshot(
    executor: &DesktopCommandExecutor,
    privacy: &SessionPrivacy,
    display: &DisplayInfo,
    max_age: Duration,
) -> bool {
    let Some(lens) = executor.lens().and_then(|slot| slot.load()) else {
        return true;
    };
    let Some(snapshot) = privacy.latest_windows() else {
        return true;
    };
    match lens.follow(&snapshot, WindowRect::from(display), std::time::Instant::now(), max_age) {
        LensStep::Keep => true,
        LensStep::Show(live_rect) => lens.transform().is_some_and(|t| t.rect() == live_rect),
        LensStep::Pause(reason) => lens.pause_reason() == Some(reason),
    }
}

enum LensRefreshError {
    Cancelled,
    Failed(String),
}

struct LensRefreshCtx<'a> {
    privacy: &'a SessionPrivacy,
    capture: Option<&'a ControlCapture>,
    latest_frame: &'a mut Option<CapturedFrame>,
    capture_broken: &'a mut bool,
    display: &'a DisplayInfo,
    settle: Duration,
    max_snapshot_age: Duration,
}

impl LensRefreshCtx<'_> {
    /// Waits for `settled_since + settle` (matching `PrivacyGate`'s window-settle window),
    /// refreshes window tracking synchronously, and captures a fresh privacy-filtered frame so
    /// `LensSlot` matches the settled `WindowSnapshot` at dispatch time.
    async fn refresh_settled(
        &mut self,
        executor: &DesktopCommandExecutor,
        settled_since: Option<std::time::Instant>,
        cancel_rx: &mut watch::Receiver<bool>,
    ) -> Result<(), LensRefreshError> {
        let due = settled_since.map(|since| since + self.settle);
        if let Some(due) = due {
            while let Some(remaining) = due.checked_duration_since(std::time::Instant::now()) {
                tokio::select! {
                    biased;
                    _ = wait_cancelled(cancel_rx) => return Err(LensRefreshError::Cancelled),
                    _ = tokio::time::sleep(remaining) => {}
                }
            }
        }
        let Some(worker) = self.capture else {
            return Err(LensRefreshError::Failed("App Lens requires active screen capture".into()));
        };
        const MAX_SETTLE_ATTEMPTS: usize = 3;
        for _ in 0..MAX_SETTLE_ATTEMPTS {
            tokio::select! {
                biased;
                _ = wait_cancelled(cancel_rx) => return Err(LensRefreshError::Cancelled),
                _ = self.privacy.refresh_windows() => {}
            }
            let taken_before = self.privacy.provider().windows_taken_at();
            if let Some(d) = due
                && let Some(t) = taken_before
                && t < d
            {
                return Err(LensRefreshError::Failed("window tracking did not settle before App Lens click".into()));
            }
            match worker.capture_until(cancel_rx, None).await {
                CaptureWait::Frame(frame) => {
                    executor.set_picture_size(PictureSize { width: frame.width, height: frame.height });
                    *self.latest_frame = Some(frame);
                }
                CaptureWait::Cancelled | CaptureWait::TimedOut => return Err(LensRefreshError::Cancelled),
                CaptureWait::Error(err) => {
                    *self.capture_broken = true;
                    *self.latest_frame = None;
                    return Err(LensRefreshError::Failed(sanitize_diagnostic_text(&err.to_string())));
                }
            }
            if lens_matches_latest_snapshot(executor, self.privacy, self.display, self.max_snapshot_age) {
                return Ok(());
            }
        }
        Err(LensRefreshError::Failed("App Lens geometry did not settle before click".into()))
    }
}

#[allow(clippy::too_many_arguments)]
async fn execute_confirmable_step(
    executor: &DesktopCommandExecutor,
    cmd_id: &str,
    step: &ControlStep,
    initial_cmd: CommandBody,
    initial_lens: Option<Option<(WindowRect, PictureSize)>>,
    mut lens_refresh: Option<LensRefreshCtx<'_>>,
    cancel_rx: &mut watch::Receiver<bool>,
    confirm: Option<&ConfirmHandler>,
    simulate_confirmations: bool,
) -> StepExecOutcome {
    let mut cmd = initial_cmd;
    let mut approvals = Vec::new();
    let result = loop {
        if *cancel_rx.borrow() {
            return StepExecOutcome::Cancelled;
        }
        match executor.execute_confirmable(cmd_id, &cmd, Some(cancel_rx), &approvals).await {
            InputOutcome::Done(result) => break result,
            InputOutcome::Confirm(request) => {
                if approvals.len() >= MAX_LOCAL_CONFIRMATIONS {
                    let code = opendyv_platform::BlockReason::ConfirmationUnavailable.code();
                    emit_mcp_privacy_audit(&cmd.kind, PrivacyAction::Refused(code.to_owned()));
                    return StepExecOutcome::Denied(code.to_owned());
                }
                if !simulate_confirmations {
                    emit_mcp_privacy_audit(&cmd.kind, PrivacyAction::Asked(request.gate()));
                    let Some(handler) = confirm else {
                        let code = opendyv_platform::BlockReason::ConfirmationUnavailable.code();
                        emit_mcp_privacy_audit(&cmd.kind, PrivacyAction::Refused(code.to_owned()));
                        return StepExecOutcome::Denied(code.to_owned());
                    };
                    let (prompt, _) = local_confirm_prompts(&request);
                    let ask = handler(ConfirmRequest {
                        source: ConfirmSource::Privacy,
                        command_id: cmd_id.to_owned(),
                        prompt,
                    });
                    let response = tokio::select! {
                        biased;
                        _ = wait_cancelled(cancel_rx) => return StepExecOutcome::Cancelled,
                        response = ask => response,
                    };
                    if !matches!(response, ConfirmResponse::Approved) {
                        let code = opendyv_platform::BlockReason::ConfirmationDenied.code();
                        emit_mcp_privacy_audit(&cmd.kind, PrivacyAction::Refused(code.to_owned()));
                        return StepExecOutcome::Denied(code.to_owned());
                    }
                }
                approvals.push(request.approve());
                let approved_at = std::time::Instant::now();
                if matches!(step, ControlStep::Click { .. })
                    && let Some(refresh) = lens_refresh.as_mut()
                {
                    match refresh.refresh_settled(executor, Some(approved_at), cancel_rx).await {
                        Ok(()) => {}
                        Err(LensRefreshError::Cancelled) => return StepExecOutcome::Cancelled,
                        Err(LensRefreshError::Failed(err)) => return StepExecOutcome::Failed(err),
                    }
                    let refreshed_lens = current_lens_geometry(executor);
                    if refreshed_lens.is_none() {
                        match step.resolve_command(executor, refresh.latest_frame.as_ref(), refresh.display) {
                            Ok(Some(resolved)) => cmd = resolved,
                            Ok(None) => unreachable!("click step converts to command"),
                            Err(err) => return StepExecOutcome::Failed(err),
                        }
                    } else if initial_lens != Some(refreshed_lens) {
                        return StepExecOutcome::Failed("App Lens geometry changed during confirmation".into());
                    }
                }
            }
        }
    };
    if *cancel_rx.borrow() {
        return StepExecOutcome::Cancelled;
    }
    if result.ok {
        return StepExecOutcome::Ok;
    }
    if let Some(code) = result.error.as_deref().and_then(privacy_block_code) {
        let _ = executor.block_detail();
        emit_mcp_privacy_audit(&cmd.kind, PrivacyAction::Refused(code.to_owned()));
        return StepExecOutcome::Denied(code.to_owned());
    }
    StepExecOutcome::Failed(result.error.unwrap_or_else(|| format!("{} failed", command_kind_label(&cmd.kind))))
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn run_control(
    id: Value,
    mut opts: RunOptions,
    args: ControlArgs,
    progress_token: Option<Value>,
    confirm: Option<ConfirmHandler>,
    policy_slot: LauncherSlot,
    stop_tx: Stop,
    output: Output,
    #[cfg(test)] test_backend: Option<Arc<TestControlBackend>>,
) {
    let mut progress = ProgressEmitter { output: output.clone(), token: progress_token, count: 0 };
    let (cancel_tx, mut cancel_rx) = watch::channel(false);
    let capture_cancel = Arc::new(AtomicBool::new(false));
    let _watcher = AbortOnDrop(
        tokio::spawn({
            let stop_tx = stop_tx.clone();
            let mut stop_rx = stop_tx.subscribe();
            let cancel_tx = cancel_tx.clone();
            let capture_cancel = Arc::clone(&capture_cancel);
            let deadline = args.deadline;
            async move {
                let limit = async {
                    match deadline {
                        Some(deadline) => tokio::time::sleep_until(deadline).await,
                        None => std::future::pending().await,
                    }
                };
                tokio::select! {
                    biased;
                    _ = stop_rx.wait_for(|v| v.is_some()) => {}
                    _ = limit => stop(&stop_tx, "timeout"),
                }
                capture_cancel.store(true, Ordering::Release);
                cancel_tx.send_replace(true);
            }
        })
        .abort_handle(),
    );

    let mut summary = ControlSummary {
        outcome: "error",
        dry_run: opts.dry_run,
        executed_steps: 0,
        failed_steps: 0,
        steps: Vec::new(),
        image: None,
        error: None,
    };

    #[cfg(test)]
    if let Some(started) = test_backend.as_ref().and_then(|b| b.started.as_ref()) {
        started.fetch_add(1, Ordering::SeqCst);
    }

    let mut png_b64: Option<String> = None;

    let run_result: Result<()> = async {
        // 1. Refuse wait_still when --no-video is set, before touching display, input, or capture.
        if opts.no_video && args.steps.iter().any(|step| matches!(step, ControlStep::WaitStill { .. })) {
            bail!("wait_still requires screen capture and cannot run with --no-video");
        }

        // 2. Validate saved preferences, CLI privacy locks, and lens compatibility before any input.
        opts.privacy.mcp_edits.extend(args.mcp_edits);
        opts.privacy.omit_stderr_labels = true;
        opts.privacy.launcher_policy = Some(Arc::clone(&policy_slot));
        let mut bind_privacy = opts.privacy.clone();
        if bind_privacy.preferences.is_none() {
            let prefs = bind_privacy.load_preferences().map_err(|_| anyhow!(UNUSABLE_PREFERENCES))?;
            bind_privacy.preferences = Some(prefs);
        }
        let startup_policy = SessionPrivacy::policy_handle(&bind_privacy)?;
        let effective_lens = resolve_lens_choice(
            bind_privacy.lens.as_ref(),
            bind_privacy.session_lens.as_ref(),
            startup_policy.load().policy(),
        );
        drop(startup_policy);

        let on_desktop = opts.ghost.is_none();
        if let Some(resolved) = &effective_lens {
            check_lens_session(&resolved.choice, opts.no_video, on_desktop)?;
        }

        if *cancel_rx.borrow() {
            return Ok(());
        }

        // 3. Start optional ghost desktop or resolve the authoritative host display.
        let mut ghost_desktop: Option<SessionGhost> = None;
        #[cfg(test)]
        let mut active_test_ghost: Option<Arc<TestGhostHook>> = None;
        let ghost_launch: Vec<Box<[String]>>;
        let mut config: ExecutorConfig;
        if let Some(ghost) = opts.ghost.take() {
            ghost_launch = ghost.launch;
            #[cfg(test)]
            if let Some(hook) = test_backend.as_ref().and_then(|b| b.ghost_hook.clone()) {
                let stop_hook = Arc::clone(&hook);
                let Some(()) =
                    start_ghost_cancellable(&mut cancel_rx, (hook.start)(), move |()| (stop_hook.stop)()).await?
                else {
                    return Ok(());
                };
                config = ExecutorConfig {
                    dry_run: true,
                    display: hook.display.clone(),
                    ghost: None,
                    force_backend: None,
                    privacy: None,
                };
                active_test_ghost = Some(hook);
            } else {
                let Some(desktop) = start_ghost_cancellable(
                    &mut cancel_rx,
                    SessionGhost::start(ghost.size, opts.dry_run, false),
                    SessionGhost::stop,
                )
                .await?
                else {
                    return Ok(());
                };
                config = desktop.target().executor_config(opts.dry_run);
                ghost_desktop = Some(desktop);
            }
            #[cfg(not(test))]
            {
                let Some(desktop) = start_ghost_cancellable(
                    &mut cancel_rx,
                    SessionGhost::start(ghost.size, opts.dry_run, false),
                    SessionGhost::stop,
                )
                .await?
                else {
                    return Ok(());
                };
                config = desktop.target().executor_config(opts.dry_run);
                ghost_desktop = Some(desktop);
            }
        } else {
            ghost_launch = Vec::new();
            let effective_dry_run = injects_nothing(opts.dry_run, effective_lens.as_ref().map(|r| &r.choice));
            let (force_backend, display) = {
                #[cfg(test)]
                if let Some(display_fn) = test_backend.as_ref().and_then(|b| b.display.as_ref()) {
                    display_fn(effective_dry_run, opts.no_video)?
                } else {
                    launch_display(effective_dry_run, opts.no_video)?
                }
                #[cfg(not(test))]
                {
                    launch_display(effective_dry_run, opts.no_video)?
                }
            };
            #[cfg(test)]
            let executor_dry_run = effective_dry_run || test_backend.as_ref().is_some_and(|b| b.force_executor_dry_run);
            #[cfg(not(test))]
            let executor_dry_run = effective_dry_run;
            config = ExecutorConfig {
                dry_run: executor_dry_run,
                display,
                ghost: None,
                force_backend: (!executor_dry_run).then_some(force_backend).flatten(),
                privacy: None,
            };
        }

        let session_result: Result<()> = async {
            let fps = opts.fps.max(1);
            let tracker = if on_desktop || config.ghost.is_none() {
                opts.privacy.tracker()
            } else {
                #[cfg(target_os = "linux")]
                {
                    config.ghost.as_ref().ok_or_else(|| crate::runner::GHOST_WINDOWS.to_owned()).and_then(|target| {
                        target.window_tracker().map(|t| Box::new(t) as Box<dyn opendyv_platform::WindowTracker>)
                    })
                }
                #[cfg(not(target_os = "linux"))]
                {
                    Err(crate::runner::GHOST_WINDOWS.into())
                }
            };
            #[cfg(target_os = "linux")]
            let ghost_dbus = config.ghost.as_ref().and_then(opendyv_platform::GhostTarget::dbus_address);
            #[cfg(not(target_os = "linux"))]
            let ghost_dbus = None;
            let deferred_lens = if !on_desktop && !ghost_launch.is_empty() { effective_lens.clone() } else { None };
            let meta = SessionBindMeta {
                max_width: opts.max_width,
                video_enabled: !opts.no_video,
                is_ghost: !on_desktop,
                ghost_dbus,
                cli_lens_locked: opts.privacy.lens.is_some(),
                resolve_lens: deferred_lens.is_none(),
                defer_lens: deferred_lens.is_some(),
                defer_launcher_policy: true,
                refuse_saved_lens: None,
            };
            let mut privacy = tokio::select! {
                biased;
                _ = wait_cancelled(&mut cancel_rx) => return Ok(()),
                bound = SessionPrivacy::bind_with_meta(&bind_privacy, tracker, &config.display, fps, meta) => bound?,
            };
            #[cfg_attr(not(test), allow(unused_mut))]
            let mut input_privacy = privacy.input(fps);
            #[cfg(test)]
            if test_backend.as_ref().is_some_and(|b| b.zero_settle) {
                input_privacy.settle = Duration::ZERO;
            }
            let settle = input_privacy.settle;
            let max_snapshot_age = input_privacy.max_snapshot_age;
            config.privacy = Some(input_privacy);

            #[cfg(test)]
            if let Some(hook) = active_test_ghost.as_ref() {
                for _ in &ghost_launch {
                    if *cancel_rx.borrow() {
                        return Ok(());
                    }
                    hook.launched.fetch_add(1, Ordering::SeqCst);
                }
            }
            if let Some(desktop) = ghost_desktop.as_mut() {
                for (i, argv) in ghost_launch.into_iter().enumerate() {
                    if *cancel_rx.borrow() {
                        return Ok(());
                    }
                    desktop.launch(argv).await.map_err(|err| anyhow!("--launch #{} failed: {err}", i + 1))?;
                }
            }
            if let Some(resolved) = &deferred_lens {
                let mut wait = std::pin::pin!(wait_cancelled(&mut cancel_rx));
                if !privacy.resolve_launched_lens(&resolved.choice, resolved.source, &mut wait).await? {
                    return Ok(());
                }
            }

            let executor = DesktopCommandExecutor::new(config.clone(), Arc::new(OverlayState::new()))?;
            let has_input_step = args
                .steps
                .iter()
                .any(|s| matches!(s, ControlStep::Key { .. } | ControlStep::Type { .. } | ControlStep::Click { .. }));
            if !config.dry_run && has_input_step && executor.backend() == InputBackendKind::Unavailable {
                let _ = executor.shutdown().await;
                bail!(
                    "no Wayland input backend available: enable XDG Desktop Portal RemoteDesktop (EIS), start \
                     ydotoold, or set OPENDYV_INPUT_BACKEND=perfuncted on wlroots"
                );
            }

            // 4. Open screen capture BEFORE running any step (unless --no-video).
            let mut capture: Option<ControlCapture> = None;
            let mut latest_frame: Option<CapturedFrame> = None;
            let mut capture_broken = false;
            if !opts.no_video {
                let lens_arg = match privacy.lens() {
                    Some(lens) => Some((
                        lens.clone(),
                        privacy.lens_source(),
                        executor.lens().context("an App Lens needs the session's privacy gate")?,
                    )),
                    None => None,
                };
                let open_display = config.display.clone();
                let open_ghost = config.ghost.clone();
                let is_portal = matches!(privacy.lens(), Some(SessionLens::Portal));
                let max_width = opts.max_width;
                #[cfg(test)]
                let test_capture = test_backend.as_ref().and_then(|b| b.capture.clone());
                #[cfg(test)]
                let captured_count = test_backend.as_ref().and_then(|b| b.captured_count.clone());
                #[cfg(test)]
                let capture_delay = test_backend.as_ref().and_then(|b| b.capture_delay.clone());
                let (worker, ready) = ControlCapture::spawn(
                    Arc::clone(&capture_cancel),
                    config.display.clone(),
                    Arc::clone(privacy.provider()),
                    lens_arg,
                    move |cancel, preview| {
                        #[cfg(test)]
                        if let Some(open) = test_capture {
                            return open(&open_display, max_width, fps, cancel);
                        }
                        match (&open_ghost, is_portal) {
                            (Some(ghost), _) => ghost.open_capture(max_width, fps, preview),
                            (None, true) => H264ScreenCapturer::open_portal_window_cancellable(
                                CaptureTarget::Display(open_display),
                                max_width,
                                fps,
                                Some(cancel),
                            ),
                            (None, false) => H264ScreenCapturer::open_display_cancellable(
                                &open_display,
                                max_width,
                                fps,
                                Some(cancel),
                            ),
                        }
                    },
                    #[cfg(test)]
                    captured_count,
                    #[cfg(test)]
                    capture_delay,
                )?;
                let opening = tokio::select! {
                    biased;
                    _ = wait_cancelled(&mut cancel_rx) => {
                        worker.stop_and_join().await;
                        let _ = executor.shutdown().await;
                        return Ok(());
                    }
                    res = ready => res,
                };
                match opening {
                    Ok(Ok(initial)) => {
                        executor.set_picture_size(PictureSize { width: initial.width, height: initial.height });
                        latest_frame = Some(initial);
                        capture = Some(worker);
                    }
                    Ok(Err(err)) => {
                        worker.stop_and_join().await;
                        let _ = executor.shutdown().await;
                        return Err(anyhow!("cannot start screen capture, check permissions or use --no-video: {err}"));
                    }
                    Err(_) => {
                        worker.stop_and_join().await;
                        let _ = executor.shutdown().await;
                        bail!("screen capture worker exited before startup");
                    }
                }
            }

            privacy.publish_launcher_policy();

            // 5. Preflight `type` steps and fixed-target pixel clicks before sending any input.
            if privacy.lens().is_none() {
                let (target_w, target_h) = latest_frame
                    .as_ref()
                    .map(|frame| (frame.width, frame.height))
                    .unwrap_or((config.display.width, config.display.height));
                for step in &args.steps {
                    if let ControlStep::Click { x, y, coordinates: ClickCoordinates::Pixels, .. } = step
                        && let Err(err) = pixel_to_normalized(*x, *y, target_w, target_h)
                    {
                        if let Some(worker) = capture.take() {
                            worker.stop_and_join().await;
                        }
                        let _ = executor.shutdown().await;
                        return Err(anyhow!(err));
                    }
                }
            }
            for step in &args.steps {
                if let ControlStep::Type { text } = step {
                    let validation = {
                        #[cfg(test)]
                        if let Some(check) = test_backend.as_ref().and_then(|b| b.validate_text.as_ref()) {
                            check(text)
                        } else {
                            executor.validate_text_cancellable(text, Some(&cancel_rx)).await
                        }
                        #[cfg(not(test))]
                        {
                            executor.validate_text_cancellable(text, Some(&cancel_rx)).await
                        }
                    };
                    if validation.is_err() {
                        if let Some(worker) = capture.take() {
                            worker.stop_and_join().await;
                        }
                        let _ = executor.shutdown().await;
                        if *cancel_rx.borrow() {
                            return Ok(());
                        }
                        return Err(anyhow!("cannot type requested text on this input backend"));
                    }
                }
            }

            // 6. Execute steps in order, stopping on first error or cancellation.
            let total = args.steps.len();
            let mut last_step_captured = false;
            let mut last_input_at: Option<std::time::Instant> = None;
            let mut step_outcome: &'static str = "finished";
            let lens_follower = async {
                executor.follow_lens().await;
                std::future::pending::<()>().await
            };
            tokio::pin!(lens_follower);

            for (index, step) in args.steps.iter().enumerate() {
                if *cancel_rx.borrow() {
                    break;
                }
                let step_num = index + 1;
                let kind = step.kind_name();
                progress.emit(format!("starting step {step_num}/{total}: {kind}"));

                let exec_step = async {
                    match step {
                        ControlStep::Key { .. } | ControlStep::Type { .. } | ControlStep::Click { .. } => {
                            last_step_captured = false;
                            let is_lensed_click = matches!(step, ControlStep::Click { .. }) && privacy.lens().is_some();
                            if is_lensed_click
                                && (index > 0
                                    || last_input_at.is_some()
                                    || !lens_matches_latest_snapshot(
                                        &executor,
                                        &privacy,
                                        &config.display,
                                        max_snapshot_age,
                                    ))
                            {
                                let mut refresh = LensRefreshCtx {
                                    privacy: &privacy,
                                    capture: capture.as_ref(),
                                    latest_frame: &mut latest_frame,
                                    capture_broken: &mut capture_broken,
                                    display: &config.display,
                                    settle,
                                    max_snapshot_age,
                                };
                                match refresh.refresh_settled(&executor, last_input_at, &mut cancel_rx).await {
                                    Ok(()) => {}
                                    Err(LensRefreshError::Cancelled) => return Err(("cancelled", String::new())),
                                    Err(LensRefreshError::Failed(err)) => return Err(("error", err)),
                                }
                            }
                            let initial_lens = is_lensed_click.then(|| current_lens_geometry(&executor));
                            let cmd = match step.resolve_command(&executor, latest_frame.as_ref(), &config.display) {
                                Ok(Some(cmd)) => cmd,
                                Ok(None) => unreachable!("input step converts to command"),
                                Err(err) => return Err(("error", err)),
                            };
                            let cmd_id = format!("control-{step_num}");
                            let outcome = {
                                #[cfg(test)]
                                let forced =
                                    test_backend.as_ref().and_then(|b| b.fail_execute.as_ref()).and_then(|f| f(&cmd));
                                #[cfg(not(test))]
                                let forced: Option<String> = None;
                                if let Some(err) = forced {
                                    StepExecOutcome::Failed(err)
                                } else {
                                    let refresh_ctx = is_lensed_click.then_some(LensRefreshCtx {
                                        privacy: &privacy,
                                        capture: capture.as_ref(),
                                        latest_frame: &mut latest_frame,
                                        capture_broken: &mut capture_broken,
                                        display: &config.display,
                                        settle,
                                        max_snapshot_age,
                                    });
                                    execute_confirmable_step(
                                        &executor,
                                        &cmd_id,
                                        step,
                                        cmd,
                                        initial_lens,
                                        refresh_ctx,
                                        &mut cancel_rx,
                                        confirm.as_ref(),
                                        opts.dry_run,
                                    )
                                    .await
                                }
                            };
                            last_input_at = Some(std::time::Instant::now());
                            match outcome {
                                StepExecOutcome::Ok => Ok(()),
                                StepExecOutcome::Denied(code) => Err(("denied", code)),
                                StepExecOutcome::Failed(_) if matches!(step, ControlStep::Type { .. }) => {
                                    Err(("error", "text input failed".into()))
                                }
                                StepExecOutcome::Failed(err) => Err(("error", sanitize_diagnostic_text(&err))),
                                StepExecOutcome::Cancelled => Err(("cancelled", String::new())),
                            }
                        }
                        ControlStep::Wait { ms } => {
                            last_step_captured = false;
                            tokio::select! {
                                biased;
                                _ = wait_cancelled(&mut cancel_rx) => Err(("cancelled", String::new())),
                                _ = tokio::time::sleep(Duration::from_millis(*ms)) => Ok(()),
                            }
                        }
                        ControlStep::WaitStill { quiet_ms, timeout_ms } => {
                            let worker = capture.as_ref().expect("wait_still already rejected when --no-video is set");
                            match run_wait_still(worker, *quiet_ms, *timeout_ms, &mut cancel_rx, &executor).await {
                                Ok(frame) => {
                                    latest_frame = Some(frame);
                                    last_step_captured = true;
                                    Ok(())
                                }
                                Err(WaitStillError::Cancelled) => Err(("cancelled", String::new())),
                                Err(WaitStillError::TimedOut { last_frame }) => {
                                    if let Some(frame) = last_frame {
                                        latest_frame = Some(frame);
                                        last_step_captured = true;
                                    } else {
                                        capture_broken = true;
                                        latest_frame = None;
                                    }
                                    Err(("error", format!("screen did not become still within {timeout_ms} ms")))
                                }
                                Err(WaitStillError::Capture(err)) => {
                                    capture_broken = true;
                                    latest_frame = None;
                                    Err(("error", sanitize_diagnostic_text(&err.to_string())))
                                }
                            }
                        }
                    }
                };

                let step_res = tokio::select! {
                    biased;
                    res = exec_step => res,
                    _ = &mut lens_follower => unreachable!("pending future never completes"),
                };

                match step_res {
                    Ok(()) => {
                        summary.executed_steps += 1;
                        summary.steps.push(StepResult {
                            index,
                            kind,
                            ok: true,
                            line: format!("{step_num}. {kind}: ok"),
                            error: None,
                        });
                        progress.emit(format!("step {step_num}/{total}: {kind} succeeded"));
                    }
                    Err(("cancelled", _)) => {
                        break;
                    }
                    Err((outcome_kind, reason)) => {
                        summary.executed_steps += 1;
                        summary.failed_steps += 1;
                        let line = format!("{step_num}. {kind}: failed ({reason})");
                        summary.steps.push(StepResult { index, kind, ok: false, line, error: Some(reason) });
                        step_outcome = outcome_kind;
                        progress.emit(format!("step {step_num}/{total}: {kind} failed"));
                        break;
                    }
                }
            }

            // 7. Capture final privacy-filtered PNG (when video is enabled, capture healthy, and not cancelled).
            if !*cancel_rx.borrow() && !opts.no_video && !capture_broken {
                if !last_step_captured && let Some(worker) = capture.as_ref() {
                    progress.emit("capturing screenshot");
                    match worker.capture_until(&mut cancel_rx, None).await {
                        CaptureWait::Cancelled | CaptureWait::TimedOut => {
                            latest_frame = None;
                        }
                        CaptureWait::Frame(frame) => {
                            latest_frame = Some(frame);
                        }
                        CaptureWait::Error(err) => {
                            latest_frame = None;
                            if step_outcome == "finished" {
                                step_outcome = "error";
                            }
                            summary.error.get_or_insert_with(|| format!("screen capture failed: {err}"));
                        }
                    }
                }
                if !*cancel_rx.borrow()
                    && let Some(frame) = latest_frame
                {
                    match encode_png(&frame) {
                        Ok(bytes) => {
                            summary.image = Some(ImageMeta {
                                mime_type: "image/png",
                                width: frame.width,
                                height: frame.height,
                                bytes: bytes.len(),
                            });
                            png_b64 = Some(base64::engine::general_purpose::STANDARD.encode(&bytes));
                        }
                        Err(err) => {
                            if step_outcome == "finished" {
                                step_outcome = "error";
                            }
                            summary.error.get_or_insert_with(|| format!("PNG encoding failed: {err}"));
                        }
                    }
                }
            }

            // 8. Deterministically tear down capture, input holds, and window tracker.
            progress.emit("stopping");
            if let Some(worker) = capture.take() {
                worker.stop_and_join().await;
            }
            let shutdown_err = executor.shutdown().await.err();
            drop(privacy);
            if let Some(err) = shutdown_err {
                warn!("Failed to shut down input executor after local control: {err}");
                if step_outcome == "finished" {
                    step_outcome = "error";
                }
                summary.error.get_or_insert_with(|| format!("Could not release all held inputs: {err}"));
            }
            summary.outcome = step_outcome;
            Ok(())
        }
        .await;

        #[cfg(test)]
        if let Some(hook) = active_test_ghost {
            let stop_res = (hook.stop)().await;
            if let Err(err) = stop_res {
                if session_result.is_ok() {
                    return Err(anyhow!("Failed to stop ghost desktop: {err}"));
                }
                warn!("Failed to stop ghost desktop after control error: {err}");
            }
        }
        if let Some(desktop) = ghost_desktop {
            let stop_res = desktop.stop().await;
            if let Err(err) = stop_res {
                if session_result.is_ok() {
                    return Err(anyhow!("Failed to stop ghost desktop: {err}"));
                }
                warn!("Failed to stop ghost desktop after control error: {err}");
            }
        }
        session_result
    }
    .await;

    if let Err(err) = run_result {
        summary.error = Some(sanitize_diagnostic_text(&err.to_string()));
    }
    summary.outcome = match *stop_tx.borrow() {
        Some(outcome @ ("timeout" | "cancelled")) => {
            png_b64 = None;
            summary.image = None;
            outcome
        }
        _ if summary.error.is_some() && summary.outcome != "denied" => "error",
        _ => summary.outcome,
    };
    output.tool_with_image(&id, json!(summary), png_b64, summary.outcome != "finished");
}

#[cfg(test)]
mod tests;
