use std::collections::HashSet;
use std::time::Instant;

use super::{
    WindowId, WindowInfo, WindowQuery, WindowRect, WindowTrackingCapability, WindowType, is_auth_prompt_window,
    is_notification_window, is_own_process,
};
#[cfg(target_os = "macos")]
use super::{WindowSource, WindowTracker};
use crate::display::DisplayInfo;

#[cfg(any(target_os = "macos", test))]
pub(super) const SCREEN_RECORDING_REQUIRED: &str = "macOS Screen Recording permission is required to read window titles \
     and positions; grant access in System Settings > Privacy & Security > Screen & System Audio Recording";

#[cfg(any(target_os = "macos", test))]
pub(super) const MACOS_LIMITS: [&str; 2] = [
    "CGWindowListCopyWindowInfo does not report keyboard focus, so focus-dependent input gates and focus-following \
     reveals are unavailable",
    "only windows on the active Space are reported; minimized windows and other Spaces are omitted",
];

// Standard Quartz window level constants (from CoreGraphics CGWindowLevel.h).
const MODAL_PANEL_WINDOW_LEVEL: i32 = 8;
const DOCK_WINDOW_LEVEL: i32 = 20;
const MAIN_MENU_WINDOW_LEVEL: i32 = 24;
const STATUS_WINDOW_LEVEL: i32 = 25;
const POPUP_MENU_WINDOW_LEVEL: i32 = 101;

/// Quartz `CGRect` in global logical desktop points with origin `(0, 0)` at the primary display's
/// top-left corner, matching `CGDisplayBounds`, `DisplayCoordinateSpace::Logical`, `xcap` capture,
/// and `enigo` input.
#[derive(Debug, Clone, Copy, PartialEq)]
struct MacRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl MacRect {
    fn to_window_rect(self) -> Option<WindowRect> {
        if ![self.x, self.y, self.width, self.height].into_iter().all(f64::is_finite) {
            return None;
        }
        if self.width <= 0.0 || self.height <= 0.0 {
            return Some(WindowRect::default());
        }
        let left = clamp_edge(self.x.floor());
        let top = clamp_edge(self.y.floor());
        let right = clamp_edge((self.x + self.width).ceil());
        let bottom = clamp_edge((self.y + self.height).ceil());
        Some(WindowRect::from_edges(left, top, right, bottom))
    }
}

fn clamp_edge(value: f64) -> i64 {
    value.clamp(i32::MIN as f64, i32::MAX as f64) as i64
}

/// Raw snapshot of one Quartz window dictionary before conversion into `WindowInfo`.
#[derive(Debug, Clone, PartialEq)]
struct RawMacWindow {
    window_number: u64,
    owner_pid: Option<u32>,
    owner_name: Option<String>,
    title: Option<String>,
    bundle_id: Option<String>,
    executable_path: Option<String>,
    bounds: Option<MacRect>,
    layer: i32,
    alpha: f64,
    onscreen: bool,
}

fn executable_basename(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let name = trimmed.rsplit(['/', '\\']).find(|segment| !segment.is_empty())?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn clean_owner_fallback(owner_name: Option<&str>) -> Option<String> {
    let name = owner_name?.trim();
    if name.is_empty() || name.contains(['/', '\\']) {
        return None;
    }
    Some(name.to_owned())
}

fn is_macos_notification(bundle_id: Option<&str>, owner_name: Option<&str>, executable: Option<&str>) -> bool {
    bundle_id.is_some_and(|id| id.eq_ignore_ascii_case("com.apple.notificationcenterui"))
        || owner_name.is_some_and(|name| name.eq_ignore_ascii_case("Notification Center"))
        || executable.is_some_and(|exe| exe.eq_ignore_ascii_case("NotificationCenter"))
}

fn is_macos_auth_prompt(bundle_id: Option<&str>, owner_name: Option<&str>) -> bool {
    bundle_id.is_some_and(|id| {
        id.eq_ignore_ascii_case("com.apple.SecurityAgent")
            || id.eq_ignore_ascii_case("com.apple.LocalAuthentication.UIAgent")
            || id.eq_ignore_ascii_case("org.gpgtools.pinentry-mac")
    }) || owner_name.is_some_and(|name| name.eq_ignore_ascii_case("SecurityAgent"))
}

fn classify_window(
    layer: i32,
    bundle_id: Option<&str>,
    owner_name: Option<&str>,
    executable: Option<&str>,
    is_auth_prompt: bool,
) -> WindowType {
    if is_macos_notification(bundle_id, owner_name, executable) {
        return WindowType::Notification;
    }
    if is_auth_prompt {
        return WindowType::Dialog;
    }
    if layer < 0 {
        return WindowType::Desktop;
    }
    if layer == 0 {
        return WindowType::Normal;
    }
    if layer == MODAL_PANEL_WINDOW_LEVEL {
        return WindowType::Dialog;
    }
    if layer == DOCK_WINDOW_LEVEL || layer == MAIN_MENU_WINDOW_LEVEL {
        return WindowType::Dock;
    }
    if layer == STATUS_WINDOW_LEVEL
        && owner_name.is_some_and(|name| {
            name.eq_ignore_ascii_case("Window Server")
                || name.eq_ignore_ascii_case("Control Center")
                || name.eq_ignore_ascii_case("SystemUIServer")
        })
    {
        return WindowType::Dock;
    }
    if layer >= POPUP_MENU_WINDOW_LEVEL {
        return WindowType::PopupMenu;
    }
    WindowType::Utility
}

fn assemble(raw_windows: &[RawMacWindow], displays: &[DisplayInfo], taken_at: Instant) -> WindowQuery {
    let mut seen = HashSet::with_capacity(raw_windows.len());
    let mut windows = Vec::with_capacity(raw_windows.len());

    for raw in raw_windows {
        if raw.window_number == 0 || !seen.insert(raw.window_number) {
            continue;
        }
        if !raw.onscreen || !raw.alpha.is_finite() || raw.alpha <= 0.0 {
            continue;
        }
        let Some(bounds) = raw.bounds.and_then(MacRect::to_window_rect) else {
            continue;
        };
        if bounds.is_empty() {
            continue;
        }

        let pid = raw.owner_pid.filter(|&pid| pid != 0);
        let bundle_id = raw.bundle_id.as_deref().map(str::trim).filter(|id| !id.is_empty()).map(str::to_owned);
        let executable = raw
            .executable_path
            .as_deref()
            .and_then(executable_basename)
            .or_else(|| clean_owner_fallback(raw.owner_name.as_deref()));
        let title = raw.title.as_deref().filter(|t| !t.is_empty()).map(str::to_owned);
        let preliminary_identity = crate::privacy::WindowIdentity {
            app_id: None,
            wm_class: None,
            wm_instance: None,
            executable: executable.as_deref(),
            bundle_id: bundle_id.as_deref(),
            title: title.as_deref(),
        };
        let is_auth_prompt = is_auth_prompt_window(&preliminary_identity)
            || is_macos_auth_prompt(bundle_id.as_deref(), raw.owner_name.as_deref());
        let window_type = classify_window(
            raw.layer,
            bundle_id.as_deref(),
            raw.owner_name.as_deref(),
            executable.as_deref(),
            is_auth_prompt,
        );

        // CGWindowListCopyWindowInfo does not expose parent-window (`transient_for`) links:
        // - Auxiliary modal panels and floating utility surfaces set `is_override_redirect` so
        //   they participate in popup same-PID ownership (both deny inheritance and allowlist
        //   child usability).
        // - Normal (layer 0) windows - which on macOS also include attached sheets - set
        //   `inherit_pid_protection` so firm protections on a same-PID window (such as a
        //   title-denied Private Browsing window) propagate fail-closed to sheets and sibling
        //   windows without relaxing allowlist rules.
        let is_override_redirect = matches!(window_type, WindowType::Dialog | WindowType::Utility);
        let inherit_pid_protection = window_type == WindowType::Normal;

        let mut window = WindowInfo {
            id: WindowId(raw.window_number),
            lifetime: None,
            app_id: None,
            wm_class: None,
            wm_instance: None,
            executable,
            bundle_id,
            title,
            pid,
            client_origin: None,
            bounds,
            display: bounds.best_display(displays),
            z_index: u32::try_from(windows.len()).unwrap_or(u32::MAX),
            workspace: None,
            window_type,
            transient_for: None,
            is_focused: false,
            is_visible: true,
            is_minimized: false,
            is_opaque: false,
            is_override_redirect,
            inherit_pid_protection,
            is_notification: false,
            is_auth_prompt,
            is_self: is_own_process(pid),
        };
        window.is_notification = is_notification_window(window.window_type, &window.identity());
        windows.push(window);
    }

    WindowQuery {
        taken_at,
        capability: WindowTrackingCapability::Full,
        windows,
        shown_workspaces: Vec::new(),
        focus_known: false,
        popups_known: true,
    }
}

fn check_permission(granted: bool) -> Result<(), String> {
    if granted { Ok(()) } else { Err(SCREEN_RECORDING_REQUIRED.into()) }
}

fn capability_for_permission(granted: bool) -> WindowTrackingCapability {
    if granted {
        WindowTrackingCapability::Full
    } else {
        WindowTrackingCapability::Unavailable { reason: SCREEN_RECORDING_REQUIRED.into() }
    }
}

/// Native macOS `WindowTracker` backed by `CGWindowListCopyWindowInfo`.
///
/// Requires Screen Recording permission (checked non-interactively via
/// `CGPreflightScreenCaptureAccess`) so window titles cannot be silently stripped. Coordinates
/// match `DisplayCoordinateSpace::Logical` (`CGDisplayBounds`), `xcap` capture, and `enigo` input.
#[cfg(target_os = "macos")]
#[derive(Default)]
pub struct CoreGraphicsWindowTracker;

#[cfg(target_os = "macos")]
impl CoreGraphicsWindowTracker {
    pub fn new() -> Self {
        Self
    }

    /// Returns whether macOS Screen Recording permission is currently granted without prompting.
    pub fn has_screen_recording_permission() -> bool {
        native::has_screen_recording_permission()
    }
}

#[cfg(target_os = "macos")]
impl WindowTracker for CoreGraphicsWindowTracker {
    fn source(&self) -> Option<WindowSource> {
        Some(WindowSource::CoreGraphics)
    }

    fn capability(&self) -> WindowTrackingCapability {
        capability_for_permission(native::has_screen_recording_permission())
    }

    fn query(&self) -> Result<WindowQuery, String> {
        let taken_at = Instant::now();
        check_permission(native::has_screen_recording_permission())?;
        let displays = crate::display::list_displays().map_err(|_| "macOS display query failed".to_owned())?;
        let raw_windows = native::snapshot_windows()?;
        Ok(assemble(&raw_windows, &displays, taken_at))
    }
}

#[cfg(target_os = "macos")]
impl std::fmt::Debug for CoreGraphicsWindowTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CoreGraphicsWindowTracker").finish_non_exhaustive()
    }
}

#[cfg(target_os = "macos")]
mod native {
    use std::collections::BTreeMap;
    use std::ffi::{CStr, c_void};

    use objc2_app_kit::NSRunningApplication;
    use objc2_core_foundation::{
        CFBoolean, CFDictionary, CFNumber, CFNumberType, CFString, CFType, CGRect, ConcreteType,
    };
    use objc2_core_graphics::{
        CGPreflightScreenCaptureAccess, CGRectMakeWithDictionaryRepresentation, CGWindowListCopyWindowInfo,
        CGWindowListOption, kCGNullWindowID, kCGWindowAlpha, kCGWindowBounds, kCGWindowIsOnscreen, kCGWindowLayer,
        kCGWindowName, kCGWindowNumber, kCGWindowOwnerName, kCGWindowOwnerPID,
    };

    use super::{MacRect, RawMacWindow};

    const PROC_PIDPATHINFO_MAXSIZE: usize = 4096;

    unsafe extern "C" {
        fn proc_pidpath(pid: libc::c_int, buffer: *mut c_void, buffersize: u32) -> libc::c_int;
    }

    #[derive(Clone, Default)]
    struct ProcessInfo {
        bundle_id: Option<String>,
        executable_path: Option<String>,
    }

    pub(super) fn has_screen_recording_permission() -> bool {
        CGPreflightScreenCaptureAccess()
    }

    fn process_path_from_libproc(pid: u32) -> Option<String> {
        let raw_pid = libc::c_int::try_from(pid).ok()?;
        let mut buf = vec![0u8; PROC_PIDPATHINFO_MAXSIZE];
        // SAFETY: `buf` is a writable buffer of `PROC_PIDPATHINFO_MAXSIZE` bytes.
        let len = unsafe { proc_pidpath(raw_pid, buf.as_mut_ptr().cast::<c_void>(), buf.len() as u32) };
        if len <= 0 {
            return None;
        }
        let actual = (len as usize).min(buf.len());
        let bytes = &buf[..actual];
        let trimmed = match bytes.iter().position(|&b| b == 0) {
            Some(nul) => &bytes[..nul],
            None => bytes,
        };
        if trimmed.is_empty() {
            return None;
        }
        CStr::from_bytes_until_nul(bytes)
            .ok()
            .and_then(|c| c.to_str().ok().map(str::to_owned))
            .or_else(|| Some(String::from_utf8_lossy(trimmed).into_owned()))
    }

    fn lookup_process_info(pid: u32) -> ProcessInfo {
        let mut info = ProcessInfo { bundle_id: None, executable_path: process_path_from_libproc(pid) };
        if let Ok(raw_pid) = i32::try_from(pid) {
            // Drain ObjC autoreleased temporaries on non-AppKit background polling threads.
            objc2::rc::autoreleasepool(|_| {
                if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(raw_pid) {
                    info.bundle_id = app.bundleIdentifier().map(|s| s.to_string());
                    if info.executable_path.is_none() {
                        info.executable_path = app.executableURL().and_then(|url| url.path()).map(|p| p.to_string());
                    }
                }
            });
        }
        info
    }

    fn dict_get<'a, T: ConcreteType>(dict: &'a CFDictionary, key: &CFString) -> Option<&'a T> {
        let key_ptr: *const c_void = (key as *const CFString).cast();
        // SAFETY: `dict` is a valid `CFDictionary` and `key_ptr` is a valid `CFString` pointer.
        let val_ptr = unsafe { dict.value(key_ptr) };
        if val_ptr.is_null() {
            return None;
        }
        // SAFETY: `val_ptr` is a non-null CoreFoundation object borrowed from `dict` for `'a`.
        let val = unsafe { &*(val_ptr.cast::<CFType>()) };
        val.downcast_ref::<T>()
    }

    fn dict_i64(dict: &CFDictionary, key: &CFString) -> Option<i64> {
        let number = dict_get::<CFNumber>(dict, key)?;
        let mut value = 0i64;
        // SAFETY: `value` is a valid `i64` matching `CFNumberType::SInt64Type`.
        let ok = unsafe { number.value(CFNumberType::SInt64Type, (&raw mut value).cast::<c_void>()) };
        ok.then_some(value)
    }

    fn dict_f64(dict: &CFDictionary, key: &CFString) -> Option<f64> {
        let number = dict_get::<CFNumber>(dict, key)?;
        let mut value = 0f64;
        // SAFETY: `value` is a valid `f64` matching `CFNumberType::Float64Type`.
        let ok = unsafe { number.value(CFNumberType::Float64Type, (&raw mut value).cast::<c_void>()) };
        ok.then_some(value)
    }

    fn dict_bool(dict: &CFDictionary, key: &CFString) -> Option<bool> {
        if let Some(flag) = dict_get::<CFBoolean>(dict, key) {
            return Some(flag.value());
        }
        dict_i64(dict, key).map(|n| n != 0)
    }

    fn dict_string(dict: &CFDictionary, key: &CFString) -> Option<String> {
        dict_get::<CFString>(dict, key).map(|s| s.to_string())
    }

    fn dict_rect(dict: &CFDictionary, key: &CFString) -> Option<MacRect> {
        let bounds_dict = dict_get::<CFDictionary>(dict, key)?;
        let mut rect = CGRect::default();
        // SAFETY: `rect` is a valid writable `CGRect` pointer.
        let ok = unsafe { CGRectMakeWithDictionaryRepresentation(Some(bounds_dict), &raw mut rect) };
        ok.then_some(MacRect { x: rect.origin.x, y: rect.origin.y, width: rect.size.width, height: rect.size.height })
    }

    pub(super) fn snapshot_windows() -> Result<Vec<RawMacWindow>, String> {
        let options = CGWindowListOption::OptionOnScreenOnly | CGWindowListOption::ExcludeDesktopElements;
        let Some(array) = CGWindowListCopyWindowInfo(options, kCGNullWindowID) else {
            return Err("CGWindowListCopyWindowInfo returned no window list".into());
        };

        // SAFETY: CoreGraphics window dictionary key statics are immutable global `CFString` references.
        let (key_number, key_pid, key_owner, key_name, key_bounds, key_layer, key_alpha, key_onscreen) = unsafe {
            (
                kCGWindowNumber,
                kCGWindowOwnerPID,
                kCGWindowOwnerName,
                kCGWindowName,
                kCGWindowBounds,
                kCGWindowLayer,
                kCGWindowAlpha,
                kCGWindowIsOnscreen,
            )
        };

        let count = array.count();
        let mut proc_cache: BTreeMap<u32, ProcessInfo> = BTreeMap::new();
        let mut windows = Vec::with_capacity(usize::try_from(count).unwrap_or(0));

        for index in 0..count {
            // SAFETY: `index` is within `0..array.count()`.
            let item_ptr = unsafe { array.value_at_index(index) };
            if item_ptr.is_null() {
                continue;
            }
            // SAFETY: elements of `CGWindowListCopyWindowInfo` are CoreFoundation dictionaries.
            let Some(dict) = unsafe { &*(item_ptr.cast::<CFType>()) }.downcast_ref::<CFDictionary>() else {
                continue;
            };
            let Some(window_number) = dict_i64(dict, key_number).and_then(|n| u64::try_from(n).ok()) else {
                continue;
            };
            let owner_pid = dict_i64(dict, key_pid).and_then(|p| u32::try_from(p).ok()).filter(|&p| p != 0);
            let owner_name = dict_string(dict, key_owner);
            let title = dict_string(dict, key_name);
            let bounds = dict_rect(dict, key_bounds);
            let layer = dict_i64(dict, key_layer).and_then(|l| i32::try_from(l).ok()).unwrap_or(0);
            let alpha = dict_f64(dict, key_alpha).unwrap_or(1.0);
            let onscreen = dict_bool(dict, key_onscreen).unwrap_or(true);

            let proc_info = owner_pid
                .map(|pid| proc_cache.entry(pid).or_insert_with(|| lookup_process_info(pid)).clone())
                .unwrap_or_default();

            windows.push(RawMacWindow {
                window_number,
                owner_pid,
                owner_name,
                title,
                bundle_id: proc_info.bundle_id,
                executable_path: proc_info.executable_path,
                bounds,
                layer,
                alpha,
                onscreen,
            });
        }

        Ok(windows)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::privacy::{AppMatch, AppRule, PrivacyPolicy, RuleMode, RuleScope, SensitiveAppPreset, Shield};
    use crate::window_tracking::{
        KnownWindows, ProtectedSet, ProtectionReason, ResolveContext, WindowSnapshot, WindowSourceUnavailable,
    };
    use std::collections::BTreeSet;
    use std::time::Duration;

    fn display(id: u32, x: i32, y: i32, width: u32, height: u32) -> DisplayInfo {
        DisplayInfo { id, name: format!("Display {id}"), x, y, width, height, scale_factor: 2.0, is_primary: id == 1 }
    }

    fn raw(number: u64, bundle: Option<&str>, owner: &str, title: Option<&str>, rect: MacRect) -> RawMacWindow {
        RawMacWindow {
            window_number: number,
            owner_pid: Some(2000 + number as u32),
            owner_name: Some(owner.into()),
            title: title.map(str::to_owned),
            bundle_id: bundle.map(str::to_owned),
            executable_path: Some(format!("/Applications/{owner}.app/Contents/MacOS/{owner}")),
            bounds: Some(rect),
            layer: 0,
            alpha: 1.0,
            onscreen: true,
        }
    }

    #[test]
    fn logical_bounds_fractional_edges_multi_display_and_unknown_focus() {
        let displays = vec![display(1, 0, 0, 1728, 1117), display(2, 1728, 0, 2560, 1440)];
        let safari = raw(
            101,
            Some("com.apple.Safari"),
            "Safari",
            Some("Private Browsing - Bank"),
            MacRect { x: 100.4, y: 50.6, width: 800.3, height: 600.2 },
        );
        let vault = raw(
            102,
            Some("com.1password.1password"),
            "1Password",
            Some("All Items"),
            MacRect { x: 1800.0, y: 100.0, width: 900.0, height: 700.0 },
        );

        let now = Instant::now();
        let query = assemble(&[safari, vault], &displays, now);
        assert_eq!(query.taken_at, now);
        assert_eq!(query.capability, WindowTrackingCapability::Full);
        assert!(!query.focus_known, "CGWindowListCopyWindowInfo does not report keyboard focus");
        assert!(query.popups_known);
        assert_eq!(query.windows.len(), 2);

        let snapshot = WindowSnapshot::new(1, query).expect("valid macOS snapshot");
        assert_eq!(snapshot.focused(), Err(WindowSourceUnavailable::FocusUnknown));

        let first = snapshot.window(WindowId(101)).unwrap();
        // Outward rounding: x=100.4..900.7 -> 100..901 (w=801), y=50.6..650.8 -> 50..651 (h=601).
        assert_eq!(first.bounds, WindowRect::new(100, 50, 801, 601));
        assert_eq!(first.display, Some(1));
        assert_eq!(first.bundle_id.as_deref(), Some("com.apple.Safari"));
        assert_eq!(first.executable.as_deref(), Some("Safari"));
        assert_eq!(first.app_id, None);
        assert_eq!(first.wm_class, None);
        assert!(!first.is_opaque);
        assert!(!first.is_focused);

        let second = snapshot.window(WindowId(102)).unwrap();
        assert_eq!(second.display, Some(2));
        assert_eq!(second.bundle_id.as_deref(), Some("com.1password.1password"));

        let dbg = format!("{first:?}");
        assert!(!dbg.contains("Private Browsing"), "{dbg}");
        assert!(!dbg.contains("/Applications/"), "{dbg}");
        assert!(dbg.contains("<redacted>"), "{dbg}");
    }

    #[test]
    fn filters_offscreen_transparent_empty_nonfinite_and_duplicate_entries() {
        let displays = vec![display(1, 0, 0, 1440, 900)];
        let good = raw(
            1,
            Some("com.apple.TextEdit"),
            "TextEdit",
            Some("Doc"),
            MacRect { x: 10.0, y: 20.0, width: 300.0, height: 200.0 },
        );
        let dup = raw(
            1,
            Some("com.apple.TextEdit"),
            "TextEdit",
            Some("Dup"),
            MacRect { x: 10.0, y: 20.0, width: 300.0, height: 200.0 },
        );
        let mut offscreen = raw(
            2,
            Some("com.apple.Notes"),
            "Notes",
            Some("N"),
            MacRect { x: 0.0, y: 0.0, width: 200.0, height: 200.0 },
        );
        offscreen.onscreen = false;
        let mut invisible =
            raw(3, Some("com.apple.Finder"), "Finder", None, MacRect { x: 0.0, y: 0.0, width: 200.0, height: 200.0 });
        invisible.alpha = 0.0;
        let empty =
            raw(4, Some("com.apple.Finder"), "Finder", None, MacRect { x: 0.0, y: 0.0, width: 0.0, height: 100.0 });
        let nan = raw(
            5,
            Some("com.apple.Finder"),
            "Finder",
            None,
            MacRect { x: f64::NAN, y: 0.0, width: 100.0, height: 100.0 },
        );

        let query = assemble(&[good, dup, offscreen, invisible, empty, nan], &displays, Instant::now());
        let snapshot = WindowSnapshot::new(1, query).unwrap();
        assert_eq!(snapshot.windows().len(), 1);
        assert_eq!(snapshot.windows()[0].id, WindowId(1));
    }

    #[test]
    fn classifies_layers_notifications_auth_prompts_and_resolves_bundle_rules() {
        let displays = vec![display(1, 0, 0, 1440, 900)];
        let mut popup = raw(
            10,
            Some("com.bitwarden.desktop"),
            "Bitwarden",
            None,
            MacRect { x: 150.0, y: 150.0, width: 200.0, height: 120.0 },
        );
        popup.layer = POPUP_MENU_WINDOW_LEVEL;
        popup.owner_pid = Some(555);

        let mut bitwarden = raw(
            11,
            Some("com.bitwarden.desktop"),
            "Bitwarden",
            Some("Vault"),
            MacRect { x: 100.0, y: 100.0, width: 600.0, height: 500.0 },
        );
        bitwarden.owner_pid = Some(555);

        let mut notif = raw(
            12,
            Some("com.apple.notificationcenterui"),
            "Notification Center",
            Some("Banner"),
            MacRect { x: 1080.0, y: 40.0, width: 340.0, height: 90.0 },
        );
        notif.layer = STATUS_WINDOW_LEVEL;

        let mut sec_agent = raw(
            13,
            None,
            "SecurityAgent",
            Some("Authentication"),
            MacRect { x: 500.0, y: 300.0, width: 420.0, height: 240.0 },
        );
        sec_agent.executable_path = None;
        sec_agent.layer = 1000;

        let mut dock =
            raw(14, Some("com.apple.dock"), "Dock", None, MacRect { x: 0.0, y: 830.0, width: 1440.0, height: 70.0 });
        dock.layer = DOCK_WINDOW_LEVEL;

        let now = Instant::now();
        let query = assemble(&[popup, bitwarden, notif, sec_agent, dock], &displays, now);
        let snapshot = WindowSnapshot::new(1, query).unwrap();

        assert_eq!(snapshot.window(WindowId(10)).unwrap().window_type, WindowType::PopupMenu);
        assert!(snapshot.window(WindowId(10)).unwrap().is_popup());
        assert_eq!(snapshot.window(WindowId(12)).unwrap().window_type, WindowType::Notification);
        assert!(snapshot.window(WindowId(12)).unwrap().is_notification);
        assert!(snapshot.window(WindowId(13)).unwrap().is_auth_prompt);
        assert_eq!(snapshot.window(WindowId(13)).unwrap().executable.as_deref(), Some("SecurityAgent"));
        assert_eq!(snapshot.window(WindowId(14)).unwrap().window_type, WindowType::Dock);

        let mut policy = PrivacyPolicy::default();
        policy.presets.insert(SensitiveAppPreset::PasswordManagers);
        policy.presets.insert(SensitiveAppPreset::AuthPrompts);
        policy.shields.set(Shield::MaskNotifications, true);
        policy.app_rules.push(AppRule {
            enabled: true,
            id: "deny-bundle".into(),
            label: "Bitwarden".into(),
            mode: RuleMode::Deny,
            matcher: AppMatch { bundle_id: Some("com.bitwarden.desktop".into()), ..Default::default() },
            scope: RuleScope::Persistent,
        });

        let known = KnownWindows::seeded_from(&snapshot);
        let excluded_ws = BTreeSet::new();
        let ctx = ResolveContext {
            now,
            pixels_at: now,
            display: &displays[0],
            max_snapshot_age: Duration::from_secs(1),
            known_windows: &known,
            excluded_workspaces: &excluded_ws,
            excluded_displays: &[],
            overlay_window: None,
        };
        let protected = ProtectedSet::resolve(&policy, Some(&snapshot), &ctx).unwrap();
        assert_eq!(protected.window(WindowId(10)).unwrap().reason, ProtectionReason::DeniedApp);
        assert_eq!(protected.window(WindowId(11)).unwrap().reason, ProtectionReason::DeniedApp);
        assert_eq!(protected.window(WindowId(12)).unwrap().reason, ProtectionReason::Notification);
        assert_eq!(protected.window(WindowId(13)).unwrap().reason, ProtectionReason::DeniedApp);
        assert!(protected.window(WindowId(14)).is_none());
    }

    #[test]
    fn title_denied_window_protects_same_pid_sheets_and_panels_without_relaxing_allowlist() {
        let displays = vec![display(1, 0, 0, 1440, 900)];
        // Layer-0 sheet attached to a private browser window extending outside its bounds.
        let mut layer0_sheet = raw(
            19,
            Some("com.apple.Safari"),
            "Safari",
            None,
            MacRect { x: 650.0, y: 120.0, width: 320.0, height: 220.0 },
        );
        layer0_sheet.owner_pid = Some(900);
        layer0_sheet.layer = 0;

        let mut modal_panel = raw(
            20,
            Some("com.apple.Safari"),
            "Safari",
            None,
            MacRect { x: 750.0, y: 200.0, width: 400.0, height: 260.0 },
        );
        modal_panel.owner_pid = Some(900);
        modal_panel.layer = MODAL_PANEL_WINDOW_LEVEL;

        let mut floating_panel = raw(
            21,
            Some("com.apple.Safari"),
            "Safari",
            Some("Web Inspector"),
            MacRect { x: 800.0, y: 500.0, width: 420.0, height: 240.0 },
        );
        floating_panel.owner_pid = Some(900);
        floating_panel.layer = 3;

        let mut private_win = raw(
            22,
            Some("com.apple.Safari"),
            "Safari",
            Some("Private Browsing - Bank"),
            MacRect { x: 100.0, y: 100.0, width: 600.0, height: 500.0 },
        );
        private_win.owner_pid = Some(900);

        let mut other_app = raw(
            23,
            Some("com.apple.TextEdit"),
            "TextEdit",
            Some("Public Docs"),
            MacRect { x: 10.0, y: 650.0, width: 500.0, height: 200.0 },
        );
        other_app.owner_pid = Some(901);

        let now = Instant::now();
        let query = assemble(&[layer0_sheet, modal_panel, floating_panel, private_win, other_app], &displays, now);
        let snapshot = WindowSnapshot::new(1, query).unwrap();

        assert_eq!(snapshot.window(WindowId(19)).unwrap().window_type, WindowType::Normal);
        assert!(snapshot.window(WindowId(19)).unwrap().inherit_pid_protection);
        assert_eq!(snapshot.window(WindowId(20)).unwrap().window_type, WindowType::Dialog);
        assert!(snapshot.window(WindowId(20)).unwrap().is_popup());
        assert_eq!(snapshot.window(WindowId(21)).unwrap().window_type, WindowType::Utility);
        assert!(snapshot.window(WindowId(21)).unwrap().is_popup());

        let mut policy = PrivacyPolicy::default();
        policy.presets.insert(SensitiveAppPreset::PrivateBrowsing);
        let known = KnownWindows::seeded_from(&snapshot);
        let excluded_ws = BTreeSet::new();
        let ctx = ResolveContext {
            now,
            pixels_at: now,
            display: &displays[0],
            max_snapshot_age: Duration::from_secs(1),
            known_windows: &known,
            excluded_workspaces: &excluded_ws,
            excluded_displays: &[],
            overlay_window: None,
        };
        let protected = ProtectedSet::resolve(&policy, Some(&snapshot), &ctx).unwrap();
        assert_eq!(protected.window(WindowId(22)).unwrap().reason, ProtectionReason::DeniedApp);
        assert_eq!(protected.window(WindowId(19)).unwrap().reason, ProtectionReason::ProtectedOwner);
        assert_eq!(protected.window(WindowId(20)).unwrap().reason, ProtectionReason::ProtectedOwner);
        assert_eq!(protected.window(WindowId(21)).unwrap().reason, ProtectionReason::ProtectedOwner);
        assert!(protected.window(WindowId(23)).is_none(), "unrelated app stays visible");
        assert!(protected.protects(800, 150), "layer-0 sheet beyond parent bounds must be masked");
        assert!(protected.protects(900, 300), "modal panel beyond parent bounds must be masked");
        assert!(protected.protects(950, 600), "floating panel beyond parent bounds must be masked");
        assert!(!protected.protects(100, 750), "unrelated app stays unmasked");

        // Verify allowlist mode is NOT relaxed across layer-0 windows of the same PID.
        let mut docs_win = raw(
            30,
            Some("com.apple.Safari"),
            "Safari",
            Some("Docs - Safari"),
            MacRect { x: 10.0, y: 10.0, width: 500.0, height: 400.0 },
        );
        docs_win.owner_pid = Some(950);
        let mut other_tab = raw(
            31,
            Some("com.apple.Safari"),
            "Safari",
            Some("Secret Account - Safari"),
            MacRect { x: 600.0, y: 10.0, width: 500.0, height: 400.0 },
        );
        other_tab.owner_pid = Some(950);
        let allow_snap = WindowSnapshot::new(2, assemble(&[docs_win, other_tab], &displays, now)).unwrap();
        let allow_policy = PrivacyPolicy {
            app_policy_mode: crate::privacy::AppPolicyMode::Allowlist,
            app_rules: vec![AppRule {
                enabled: true,
                id: "allow-docs".into(),
                label: "Docs".into(),
                mode: RuleMode::Allow,
                matcher: AppMatch { title_glob: Some("Docs*".into()), ..Default::default() },
                scope: RuleScope::Persistent,
            }],
            ..PrivacyPolicy::default()
        };
        let allow_known = KnownWindows::seeded_from(&allow_snap);
        let allow_ctx = ResolveContext { known_windows: &allow_known, ..ctx };
        let allow_protected = ProtectedSet::resolve(&allow_policy, Some(&allow_snap), &allow_ctx).unwrap();
        assert!(allow_protected.window(WindowId(30)).is_none(), "allowlisted window stays visible");
        assert_eq!(
            allow_protected.window(WindowId(31)).unwrap().reason,
            ProtectionReason::NotAllowlisted,
            "same-PID non-allowlisted layer-0 window must stay masked"
        );
    }

    #[test]
    fn screen_recording_permission_gates_capability_and_fails_closed() {
        assert_eq!(capability_for_permission(true), WindowTrackingCapability::Full);
        assert!(check_permission(true).is_ok());

        let denied_cap = capability_for_permission(false);
        assert!(matches!(
            denied_cap,
            WindowTrackingCapability::Unavailable { ref reason } if reason.contains("Screen Recording")
        ));
        let denied_err = check_permission(false).unwrap_err();
        assert!(denied_err.contains("Screen Recording"), "{denied_err}");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn live_macos_tracker_respects_screen_recording_permission_without_prompting() {
        let tracker = CoreGraphicsWindowTracker::new();
        assert_eq!(tracker.source(), Some(WindowSource::CoreGraphics));
        let permitted = CoreGraphicsWindowTracker::has_screen_recording_permission();
        let (probe, snap) = crate::window_tracking::snapshot_window_tracking();
        assert_eq!(probe.source, Some(WindowSource::CoreGraphics));
        if permitted {
            assert_eq!(tracker.capability(), WindowTrackingCapability::Full);
            let query = tracker.query().expect("CoreGraphics query succeeds when permitted");
            assert!(!query.focus_known);
            assert!(query.popups_known);
            assert!(WindowSnapshot::new(1, query).is_ok());
            assert_eq!(probe.capability, WindowTrackingCapability::Full);
            assert!(snap.is_some());
        } else {
            assert!(matches!(
                tracker.capability(),
                WindowTrackingCapability::Unavailable { ref reason } if reason.contains("Screen Recording")
            ));
            let err = tracker.query().unwrap_err();
            assert!(err.contains("Screen Recording"), "{err}");
            assert!(matches!(probe.capability, WindowTrackingCapability::Unavailable { .. }));
            assert!(snap.is_none());
        }
    }
}
