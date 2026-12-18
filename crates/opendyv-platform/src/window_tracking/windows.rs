use std::collections::HashSet;
use std::time::Instant;

use super::{
    WindowId, WindowInfo, WindowQuery, WindowRect, WindowTrackingCapability, WindowType, is_auth_prompt_window,
    is_notification_window, is_own_process,
};
#[cfg(target_os = "windows")]
use super::{WindowSource, WindowTracker};
use crate::display::DisplayInfo;

#[cfg(any(target_os = "windows", test))]
pub(super) const WIN32_LIMITS: [&str; 2] = [
    "elevated (administrator) processes may hide their executable name from unelevated callers under UIPI",
    "Windows does not report virtual desktop names or a standard type for every toast notification",
];

// Win32 window style bits used for cross-platform classification and tests.
const WS_POPUP: u32 = 0x8000_0000;
const WS_CAPTION: u32 = 0x00C0_0000;
const WS_THICKFRAME: u32 = 0x0004_0000;
const WS_EX_DLGMODALFRAME: u32 = 0x0000_0001;
const WS_EX_TOOLWINDOW: u32 = 0x0000_0080;
const WS_EX_NOACTIVATE: u32 = 0x0800_0000;

/// Win32 `RECT` with exclusive right and bottom edges in physical desktop coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Win32Rect {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
}

impl Win32Rect {
    fn to_window_rect(self) -> WindowRect {
        WindowRect::from_edges(i64::from(self.left), i64::from(self.top), i64::from(self.right), i64::from(self.bottom))
    }

    fn is_non_empty(self) -> bool {
        self.right > self.left && self.bottom > self.top
    }
}

/// Raw snapshot of one Win32 top-level window before conversion into `WindowInfo`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct RawWin32Window {
    hwnd: u64,
    owner_hwnd: Option<u64>,
    pid: Option<u32>,
    executable_path: Option<String>,
    class_name: Option<String>,
    title: Option<String>,
    window_rect: Option<Win32Rect>,
    extended_frame_bounds: Option<Win32Rect>,
    visible: bool,
    minimized: bool,
    cloaked: u32,
    style: u32,
    ex_style: u32,
}

const MAX_TITLE_UTF16: usize = 65_536;
const MAX_TITLE_READ_ATTEMPTS: usize = 4;
const SELF_TITLE_INITIAL_UTF16: usize = 256;
// 256 -> 512 -> ... -> 65_536 takes 9 doublings; 10 covers any title up to MAX_TITLE_UTF16.
const MAX_SELF_TITLE_READ_ATTEMPTS: usize = 10;

/// Uses kernel-direct `InternalGetWindowText` whenever an HWND belongs to this process (or its
/// owning PID is unavailable) so tracking never sends synchronous `WM_GETTEXTLENGTH` /
/// `WM_GETTEXT` messages to an unresponsive or refresh-awaiting in-process UI thread.
fn use_internal_title_query(hwnd_pid: Option<u32>) -> bool {
    hwnd_pid.is_none() || is_own_process(hwnd_pid)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TitleReadError {
    WindowGone,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum TitleOutcome {
    Title(Option<String>),
    WindowGone,
}

/// Reads a complete UTF-16 window title with bounded retries and explicit truncation detection.
///
/// Always reserves an extra code unit beyond the expected length plus the NUL terminator so a
/// title that grows during the read fills `cap - 1` and triggers a retry. Fails closed with a
/// sanitized error if the title exceeds `max_chars`, keeps changing across `max_attempts`, or
/// encounters an unexpected Win32 error - never returning a truncated prefix.
fn read_window_title_with<L, T>(
    max_chars: usize,
    max_attempts: usize,
    mut get_len: L,
    mut get_text: T,
) -> Result<TitleOutcome, String>
where
    L: FnMut() -> Result<usize, TitleReadError>,
    T: FnMut(&mut [u16]) -> Result<usize, TitleReadError>,
{
    let mut min_expected = 0usize;
    for _ in 0..max_attempts {
        let reported = match get_len() {
            Ok(len) => len,
            Err(TitleReadError::WindowGone) => return Ok(TitleOutcome::WindowGone),
            Err(TitleReadError::Failed) => return Err("Win32 window title query failed".into()),
        };
        let expected = reported.max(min_expected);
        if expected > max_chars {
            return Err("Win32 window title exceeded read limit".into());
        }
        let Some(cap) = expected.checked_add(2) else {
            return Err("Win32 window title exceeded read limit".into());
        };
        let mut buf = vec![0u16; cap];
        let copied = match get_text(&mut buf) {
            Ok(len) => len,
            Err(TitleReadError::WindowGone) => return Ok(TitleOutcome::WindowGone),
            Err(TitleReadError::Failed) => return Err("Win32 window title query failed".into()),
        };
        if copied == 0 {
            return Ok(TitleOutcome::Title(None));
        }
        if copied < cap - 1 {
            return Ok(TitleOutcome::Title(Some(String::from_utf16_lossy(&buf[..copied]))));
        }
        if expected >= max_chars {
            return Err("Win32 window title exceeded read limit".into());
        }
        min_expected = (expected + 1).max(expected.saturating_mul(2)).min(max_chars);
    }
    Err("Win32 window title did not stabilize during read".into())
}

fn executable_basename(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let name = trimmed.rsplit(['\\', '/']).find(|segment| !segment.is_empty())?.trim();
    (!name.is_empty()).then(|| name.to_owned())
}

fn select_bounds(raw: &RawWin32Window) -> Option<WindowRect> {
    if !raw.minimized
        && let Some(ext) = raw.extended_frame_bounds
        && ext.is_non_empty()
    {
        return Some(ext.to_window_rect());
    }
    raw.window_rect.map(Win32Rect::to_window_rect).or_else(|| raw.extended_frame_bounds.map(Win32Rect::to_window_rect))
}

fn classify_window(
    class_name: Option<&str>,
    executable: Option<&str>,
    title: Option<&str>,
    style: u32,
    ex_style: u32,
    has_owner: bool,
) -> WindowType {
    if let Some(class) = class_name {
        if class.eq_ignore_ascii_case("Progman")
            || (class.eq_ignore_ascii_case("WorkerW") && title.is_none_or(|t| t.trim().is_empty()))
        {
            return WindowType::Desktop;
        }
        if class.eq_ignore_ascii_case("Shell_TrayWnd")
            || class.eq_ignore_ascii_case("Shell_SecondaryTrayWnd")
            || class.eq_ignore_ascii_case("Shell_CharmWindow")
        {
            return WindowType::Dock;
        }
        if class == "#32768" {
            return WindowType::PopupMenu;
        }
        if class.eq_ignore_ascii_case("tooltips_class32")
            || class.eq_ignore_ascii_case("Tooltip")
            || class.eq_ignore_ascii_case("BaseBar")
        {
            return WindowType::Tooltip;
        }
        if class.eq_ignore_ascii_case("ComboLBox") {
            return WindowType::Combo;
        }
        if class.eq_ignore_ascii_case("ToastWindow") {
            return WindowType::Notification;
        }
        if class == "#32770" {
            return WindowType::Dialog;
        }
    }

    if executable.is_some_and(|exe| exe.eq_ignore_ascii_case("ShellExperienceHost.exe"))
        && title.is_some_and(|t| t.to_ascii_lowercase().contains("notification"))
    {
        return WindowType::Notification;
    }

    if (ex_style & WS_EX_DLGMODALFRAME) != 0 {
        return WindowType::Dialog;
    }

    let is_popup_style = (style & WS_POPUP) != 0;
    let has_caption = (style & WS_CAPTION) == WS_CAPTION;
    let has_thickframe = (style & WS_THICKFRAME) != 0;
    let is_tool = (ex_style & WS_EX_TOOLWINDOW) != 0;
    let is_noactivate = (ex_style & WS_EX_NOACTIVATE) != 0;

    if is_popup_style && !has_caption && !has_thickframe && (has_owner || is_tool || is_noactivate) {
        return WindowType::PopupMenu;
    }
    if is_tool && has_caption {
        return WindowType::Utility;
    }
    if has_owner {
        return WindowType::Dialog;
    }
    WindowType::Normal
}

fn resolve_point_hwnd(hit: Option<u64>, root: Option<u64>) -> Option<WindowId> {
    let resolved = root.filter(|&id| id != 0).or_else(|| hit.filter(|&id| id != 0))?;
    Some(WindowId(resolved))
}

fn assemble(
    raw_windows: &[RawWin32Window],
    foreground_hwnd: Option<u64>,
    displays: &[DisplayInfo],
    taken_at: Instant,
) -> WindowQuery {
    let foreground = foreground_hwnd.filter(|&hwnd| hwnd != 0);
    let mut seen = HashSet::with_capacity(raw_windows.len());
    let mut windows = Vec::with_capacity(raw_windows.len());

    for raw in raw_windows {
        if raw.hwnd == 0 || !seen.insert(raw.hwnd) {
            continue;
        }
        let is_foreground = foreground == Some(raw.hwnd);
        if !raw.visible && !raw.minimized {
            continue;
        }
        if raw.cloaked != 0 && !raw.minimized && !is_foreground {
            continue;
        }
        let Some(bounds) = select_bounds(raw) else {
            continue;
        };
        let is_minimized = raw.minimized;
        let is_visible = raw.visible && !raw.minimized && raw.cloaked == 0;
        if !is_minimized && bounds.is_empty() && !is_foreground {
            continue;
        }

        let executable = raw.executable_path.as_deref().and_then(executable_basename);
        let title = raw.title.as_deref().filter(|t| !t.is_empty()).map(str::to_owned);
        let owner = raw.owner_hwnd.filter(|&id| id != 0 && id != raw.hwnd).map(WindowId);
        let window_type = classify_window(
            raw.class_name.as_deref(),
            executable.as_deref(),
            title.as_deref(),
            raw.style,
            raw.ex_style,
            owner.is_some(),
        );
        let display = if is_minimized { None } else { bounds.best_display(displays) };

        let mut window = WindowInfo {
            id: WindowId(raw.hwnd),
            lifetime: None,
            app_id: None,
            wm_class: None,
            wm_instance: None,
            executable,
            bundle_id: None,
            title,
            pid: raw.pid.filter(|&pid| pid != 0),
            client_origin: None,
            bounds,
            display,
            z_index: u32::try_from(windows.len()).unwrap_or(u32::MAX),
            workspace: None,
            window_type,
            transient_for: owner,
            is_focused: false,
            is_visible,
            is_minimized,
            is_opaque: false,
            is_override_redirect: false,
            inherit_pid_protection: false,
            is_notification: false,
            is_auth_prompt: false,
            is_self: is_own_process(raw.pid.filter(|&pid| pid != 0)),
        };
        window.is_notification = is_notification_window(window.window_type, &window.identity());
        window.is_auth_prompt = is_auth_prompt_window(&window.identity());
        windows.push(window);
    }

    // Drop dangling `transient_for` links to hidden/cloaked/omitted owner HWNDs, and mark any
    // dialog or utility window without a resolved tracked owner as popup-linked
    // (`is_override_redirect`) so it inherits protection from same-PID title-denied windows.
    let kept_ids: HashSet<WindowId> = windows.iter().map(|w| w.id).collect();
    for window in &mut windows {
        if let Some(owner_id) = window.transient_for
            && !kept_ids.contains(&owner_id)
        {
            window.transient_for = None;
        }
        if window.transient_for.is_none() && matches!(window.window_type, WindowType::Dialog | WindowType::Utility) {
            window.is_override_redirect = true;
        }
    }

    let focus_index = foreground.and_then(|fg| windows.iter().position(|w| w.id == WindowId(fg)));
    let focus_known = focus_index.is_some();
    if let Some(index) = focus_index {
        windows[index].is_focused = true;
    }

    WindowQuery {
        taken_at,
        capability: WindowTrackingCapability::Full,
        windows,
        shown_workspaces: Vec::new(),
        focus_known,
        popups_known: true,
    }
}

/// Native Windows `WindowTracker` backed by Win32 window enumeration and DWM frame bounds.
///
/// Coordinates use the physical virtual desktop space matching `DisplayCoordinateSpace::Physical`,
/// `xcap` capture, and `enigo` input (with the PerMonitorV2 DPI manifest on `opendyv.exe`).
#[cfg(target_os = "windows")]
#[derive(Default)]
pub struct Win32WindowTracker;

#[cfg(target_os = "windows")]
impl Win32WindowTracker {
    pub fn new() -> Self {
        Self
    }

    /// Resolves the top-level window at physical desktop point `(x, y)` via Win32 `WindowFromPoint`
    /// and `GetAncestor(GA_ROOT)`.
    pub fn window_at_point(&self, x: i32, y: i32) -> Result<Option<WindowId>, String> {
        Ok(native::window_at_point(x, y))
    }
}

#[cfg(target_os = "windows")]
impl WindowTracker for Win32WindowTracker {
    fn source(&self) -> Option<WindowSource> {
        Some(WindowSource::Win32)
    }

    fn capability(&self) -> WindowTrackingCapability {
        WindowTrackingCapability::Full
    }

    fn query(&self) -> Result<WindowQuery, String> {
        let taken_at = Instant::now();
        let displays = crate::display::list_displays().map_err(|_| "Win32 display query failed".to_owned())?;
        let (raw_windows, foreground) = native::snapshot_windows()?;
        Ok(assemble(&raw_windows, foreground, &displays, taken_at))
    }
}

#[cfg(target_os = "windows")]
impl std::fmt::Debug for Win32WindowTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Win32WindowTracker").finish_non_exhaustive()
    }
}

#[cfg(target_os = "windows")]
mod native {
    use std::collections::BTreeMap;
    use std::ffi::c_void;
    use std::mem::size_of;

    use windows::Win32::Foundation::{
        CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_INVALID_WINDOW_HANDLE, GetLastError, HANDLE, HWND, LPARAM,
        NO_ERROR, POINT, RECT, SetLastError,
    };
    use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS, DwmGetWindowAttribute};
    use windows::Win32::System::Threading::{
        OpenProcess, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        EnumChildWindows, EnumWindows, GA_ROOT, GW_OWNER, GWL_EXSTYLE, GWL_STYLE, GetAncestor, GetClassNameW,
        GetForegroundWindow, GetWindow, GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
        GetWindowThreadProcessId, InternalGetWindowText, IsIconic, IsWindowVisible, WindowFromPoint,
    };
    use windows::core::{BOOL, PWSTR};

    use super::{
        MAX_SELF_TITLE_READ_ATTEMPTS, MAX_TITLE_READ_ATTEMPTS, MAX_TITLE_UTF16, RawWin32Window,
        SELF_TITLE_INITIAL_UTF16, TitleOutcome, TitleReadError, Win32Rect, executable_basename, read_window_title_with,
        resolve_point_hwnd, use_internal_title_query,
    };
    use crate::window_tracking::WindowId;

    const MAX_ENUM_WINDOWS: usize = 16_384;
    const MAX_PATH_UTF16: usize = 32_768;

    struct OwnedHandle(HANDLE);

    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: `self.0` is an owned Win32 handle opened by `OpenProcess`.
                let _ = unsafe { CloseHandle(self.0) };
            }
        }
    }

    struct EnumState {
        hwnds: Vec<HWND>,
        overflow: bool,
    }

    unsafe extern "system" fn enum_windows_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to `EnumState` alive for the synchronous `EnumWindows` call.
        let state = unsafe { &mut *(lparam.0 as *mut EnumState) };
        if state.hwnds.len() >= MAX_ENUM_WINDOWS {
            state.overflow = true;
            return BOOL(0);
        }
        state.hwnds.push(hwnd);
        BOOL(1)
    }

    struct UwpChildSearch<'a> {
        host_pid: u32,
        pid_cache: &'a mut BTreeMap<u32, Option<String>>,
        found: Option<(u32, String)>,
    }

    unsafe extern "system" fn enum_uwp_child_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        // SAFETY: `lparam` points to `UwpChildSearch` alive for the synchronous `EnumChildWindows` call.
        let search = unsafe { &mut *(lparam.0 as *mut UwpChildSearch<'_>) };
        let mut child_pid = 0u32;
        // SAFETY: `hwnd` is a valid child window handle provided by `EnumChildWindows`.
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut child_pid));
        }
        if child_pid != 0 && child_pid != search.host_pid {
            let path = search.pid_cache.entry(child_pid).or_insert_with(|| query_process_image_path(child_pid)).clone();
            if let Some(path) = path {
                search.found = Some((child_pid, path));
                return BOOL(0);
            }
        }
        BOOL(1)
    }

    fn hwnd_to_u64(hwnd: HWND) -> u64 {
        hwnd.0 as usize as u64
    }

    fn to_win32_rect(rect: RECT) -> Win32Rect {
        Win32Rect { left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom }
    }

    fn query_process_image_path(pid: u32) -> Option<String> {
        if pid == 0 {
            return None;
        }
        // SAFETY: Win32 `OpenProcess` with read-only limited query access.
        let handle = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }.ok()?;
        let guard = OwnedHandle(handle);
        let mut capacity = 512usize;
        loop {
            let mut buf = vec![0u16; capacity];
            let mut len = u32::try_from(buf.len()).ok()?;
            // SAFETY: `buf` is valid for `len` UTF-16 code units and `guard.0` is an open handle.
            let res =
                unsafe { QueryFullProcessImageNameW(guard.0, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len) };
            match res {
                Ok(()) => {
                    let actual = (len as usize).min(buf.len());
                    if actual == 0 {
                        return None;
                    }
                    return Some(String::from_utf16_lossy(&buf[..actual]));
                }
                Err(err) if err.code() == ERROR_INSUFFICIENT_BUFFER.to_hresult() && capacity < MAX_PATH_UTF16 => {
                    capacity = (capacity * 2).min(MAX_PATH_UTF16);
                }
                Err(_) => return None,
            }
        }
    }

    fn query_class_name(hwnd: HWND) -> Option<String> {
        let mut buf = [0u16; 257];
        // SAFETY: `buf` is a writable UTF-16 slice passed to `GetClassNameW`.
        let len = unsafe { GetClassNameW(hwnd, &mut buf) };
        (len > 0).then(|| String::from_utf16_lossy(&buf[..(len as usize).min(buf.len())]))
    }

    fn classify_last_error() -> Result<(), TitleReadError> {
        // SAFETY: `GetLastError` reads thread-local Win32 error state.
        let err = unsafe { GetLastError() };
        if err == NO_ERROR {
            Ok(())
        } else if err == ERROR_INVALID_WINDOW_HANDLE {
            Err(TitleReadError::WindowGone)
        } else {
            Err(TitleReadError::Failed)
        }
    }

    pub(super) fn query_window_title(hwnd: HWND, hwnd_pid: Option<u32>) -> Result<TitleOutcome, String> {
        if use_internal_title_query(hwnd_pid) {
            return read_window_title_with(
                MAX_TITLE_UTF16,
                MAX_SELF_TITLE_READ_ATTEMPTS,
                || Ok(SELF_TITLE_INITIAL_UTF16),
                |buf| {
                    // SAFETY: `buf` is a writable UTF-16 slice of length >= 2;
                    // `InternalGetWindowText` reads the kernel window caption directly without
                    // sending `WM_GETTEXT` to an in-process UI thread.
                    let copied = unsafe {
                        SetLastError(NO_ERROR);
                        InternalGetWindowText(hwnd, buf)
                    };
                    if copied < 0 {
                        return Err(TitleReadError::Failed);
                    }
                    if copied == 0 {
                        classify_last_error()?;
                    }
                    Ok(copied as usize)
                },
            );
        }

        read_window_title_with(
            MAX_TITLE_UTF16,
            MAX_TITLE_READ_ATTEMPTS,
            || {
                // SAFETY: `hwnd_pid` belongs to another process, so `GetWindowTextLengthW` reads
                // the window caption directly without sending `WM_GETTEXTLENGTH`.
                let len = unsafe {
                    SetLastError(NO_ERROR);
                    GetWindowTextLengthW(hwnd)
                };
                if len < 0 {
                    return Err(TitleReadError::Failed);
                }
                if len == 0 {
                    classify_last_error()?;
                }
                Ok(len as usize)
            },
            |buf| {
                // SAFETY: `buf` is a writable UTF-16 slice of length >= 2; for another process's
                // window `GetWindowTextW` copies at most `buf.len() - 1` code units plus NUL
                // directly without sending `WM_GETTEXT`.
                let copied = unsafe {
                    SetLastError(NO_ERROR);
                    GetWindowTextW(hwnd, buf)
                };
                if copied < 0 {
                    return Err(TitleReadError::Failed);
                }
                if copied == 0 {
                    classify_last_error()?;
                }
                Ok(copied as usize)
            },
        )
    }

    fn query_extended_frame_bounds(hwnd: HWND) -> Option<Win32Rect> {
        let mut rect = RECT::default();
        // SAFETY: `rect` is a valid `RECT` pointer sized to `size_of::<RECT>()`.
        unsafe {
            DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                (&raw mut rect).cast::<c_void>(),
                size_of::<RECT>() as u32,
            )
        }
        .ok()
        .map(|()| to_win32_rect(rect))
    }

    fn query_cloaked(hwnd: HWND) -> u32 {
        let mut cloaked = 0u32;
        // SAFETY: `cloaked` is a valid `u32` pointer sized to `size_of::<u32>()`.
        let res = unsafe {
            DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, (&raw mut cloaked).cast::<c_void>(), size_of::<u32>() as u32)
        };
        if res.is_ok() { cloaked } else { 0 }
    }

    fn root_hwnd(hwnd: HWND) -> Option<u64> {
        if hwnd.0.is_null() {
            return None;
        }
        // SAFETY: `GetAncestor` handles any valid or stale HWND safely.
        let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
        let resolved = if root.0.is_null() { hwnd } else { root };
        let id = hwnd_to_u64(resolved);
        (id != 0).then_some(id)
    }

    pub(super) fn window_at_point(x: i32, y: i32) -> Option<WindowId> {
        // SAFETY: `WindowFromPoint` takes a value `POINT` and returns an HWND or null.
        let hit = unsafe { WindowFromPoint(POINT { x, y }) };
        let hit_id = (!hit.0.is_null()).then(|| hwnd_to_u64(hit));
        let root_id = root_hwnd(hit);
        resolve_point_hwnd(hit_id, root_id)
    }

    pub(super) fn snapshot_windows() -> Result<(Vec<RawWin32Window>, Option<u64>), String> {
        let mut state = EnumState { hwnds: Vec::with_capacity(256), overflow: false };
        // SAFETY: `state` lives across the synchronous `EnumWindows` invocation.
        let enum_result = unsafe { EnumWindows(Some(enum_windows_proc), LPARAM((&raw mut state) as isize)) };
        if state.overflow {
            return Err(format!("Win32 EnumWindows exceeded {MAX_ENUM_WINDOWS} top-level windows"));
        }
        enum_result.map_err(|_| "Win32 EnumWindows failed".to_owned())?;

        // SAFETY: `GetForegroundWindow` takes no pointers and returns null when no window is foreground.
        let fg_hwnd = unsafe { GetForegroundWindow() };
        let foreground = root_hwnd(fg_hwnd);

        let mut pid_cache: BTreeMap<u32, Option<String>> = BTreeMap::new();
        let mut windows = Vec::with_capacity(state.hwnds.len());

        for hwnd in state.hwnds {
            // SAFETY: Win32 window queries handle closed HWNDs safely by returning false/0/Err.
            let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
            let minimized = unsafe { IsIconic(hwnd) }.as_bool();
            if !visible && !minimized {
                continue;
            }
            let cloaked = query_cloaked(hwnd);
            let id = hwnd_to_u64(hwnd);
            if cloaked != 0 && !minimized && foreground != Some(id) {
                continue;
            }

            let mut rect = RECT::default();
            // SAFETY: `rect` is a valid writable `RECT`.
            let window_rect = unsafe { GetWindowRect(hwnd, &mut rect) }.ok().map(|()| to_win32_rect(rect));
            let extended_frame_bounds = query_extended_frame_bounds(hwnd);

            let mut raw_pid = 0u32;
            // SAFETY: `raw_pid` is a valid writable `u32`.
            unsafe {
                let _ = GetWindowThreadProcessId(hwnd, Some(&mut raw_pid));
            }
            let hwnd_pid = (raw_pid != 0).then_some(raw_pid);
            let mut pid = hwnd_pid;
            let mut executable_path =
                pid.and_then(|p| pid_cache.entry(p).or_insert_with(|| query_process_image_path(p)).clone());

            if let Some(host_pid) = pid
                && executable_path
                    .as_deref()
                    .and_then(executable_basename)
                    .is_some_and(|name| name.eq_ignore_ascii_case("ApplicationFrameHost.exe"))
            {
                let mut search = UwpChildSearch { host_pid, pid_cache: &mut pid_cache, found: None };
                // SAFETY: `search` lives across the synchronous `EnumChildWindows` invocation.
                let _ = unsafe {
                    EnumChildWindows(Some(hwnd), Some(enum_uwp_child_proc), LPARAM((&raw mut search) as isize))
                };
                if let Some((child_pid, child_path)) = search.found {
                    pid = Some(child_pid);
                    executable_path = Some(child_path);
                }
            }

            // SAFETY: Win32 style/owner queries on `hwnd`.
            let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
            let ex_style = unsafe { GetWindowLongW(hwnd, GWL_EXSTYLE) } as u32;
            let owner_hwnd =
                unsafe { GetWindow(hwnd, GW_OWNER) }.ok().filter(|owner| !owner.0.is_null()).map(hwnd_to_u64);

            let class_name = query_class_name(hwnd);
            let title = match query_window_title(hwnd, hwnd_pid)? {
                TitleOutcome::Title(title) => title,
                TitleOutcome::WindowGone => continue,
            };

            windows.push(RawWin32Window {
                hwnd: id,
                owner_hwnd,
                pid,
                executable_path,
                class_name,
                title,
                window_rect,
                extended_frame_bounds,
                visible,
                minimized,
                cloaked,
                style,
                ex_style,
            });
        }

        Ok((windows, foreground))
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
        DisplayInfo { id, name: format!("DISPLAY{id}"), x, y, width, height, scale_factor: 1.5, is_primary: id == 1 }
    }

    fn raw(hwnd: u64, exe: &str, title: &str, rect: Win32Rect) -> RawWin32Window {
        RawWin32Window {
            hwnd,
            owner_hwnd: None,
            pid: Some(1000 + hwnd as u32),
            executable_path: Some(exe.into()),
            class_name: Some("Chrome_WidgetWin_1".into()),
            title: Some(title.into()),
            window_rect: Some(rect),
            extended_frame_bounds: None,
            visible: true,
            minimized: false,
            cloaked: 0,
            style: WS_CAPTION | WS_THICKFRAME,
            ex_style: 0,
        }
    }

    #[test]
    fn extended_frame_bounds_preferred_over_window_rect_with_fallback_and_negative_monitor_origin() {
        let displays = vec![display(1, 0, 0, 2560, 1440), display(2, -1920, 0, 1920, 1080)];
        let mut with_dwm = raw(
            0x100,
            r"C:\Program Files\KeePassXC\KeePassXC.exe",
            "Vault - KeePassXC",
            Win32Rect { left: 93, top: 100, right: 907, bottom: 707 },
        );
        with_dwm.extended_frame_bounds = Some(Win32Rect { left: 100, top: 100, right: 900, bottom: 700 });

        let mut fallback = raw(
            0x200,
            r"\\?\C:\Windows\System32\notepad.exe",
            "Notes",
            Win32Rect { left: -1800, top: 50, right: -1000, bottom: 650 },
        );
        // Empty extended frame bounds must fall back to GetWindowRect.
        fallback.extended_frame_bounds = Some(Win32Rect { left: 0, top: 0, right: 0, bottom: 0 });

        let now = Instant::now();
        let query = assemble(&[with_dwm, fallback], Some(0x100), &displays, now);
        assert_eq!(query.taken_at, now);
        assert_eq!(query.capability, WindowTrackingCapability::Full);
        assert!(query.focus_known);
        assert!(query.popups_known);
        assert_eq!(query.windows.len(), 2);

        let first = &query.windows[0];
        assert_eq!(first.id, WindowId(0x100));
        assert_eq!(first.bounds, WindowRect::new(100, 100, 800, 600));
        assert_eq!(first.display, Some(1));
        assert_eq!(first.executable.as_deref(), Some("KeePassXC.exe"));
        assert_eq!(first.wm_class, None);
        assert_eq!(first.app_id, None);
        assert_eq!(first.bundle_id, None);
        assert!(first.is_focused);
        assert!(first.is_shown());
        assert!(!first.is_opaque);
        assert_eq!(first.z_index, 0);

        let second = &query.windows[1];
        assert_eq!(second.id, WindowId(0x200));
        assert_eq!(second.bounds, WindowRect::new(-1800, 50, 800, 600));
        assert_eq!(second.display, Some(2));
        assert_eq!(second.executable.as_deref(), Some("notepad.exe"));
        assert!(!second.is_focused);
        assert_eq!(second.z_index, 1);

        // Debug output must redact window title and keep full filesystem paths out of WindowInfo.
        let dbg = format!("{first:?}");
        assert!(!dbg.contains("Vault - KeePassXC"), "{dbg}");
        assert!(!dbg.contains("Program Files"), "{dbg}");
        assert!(dbg.contains("<redacted>"), "{dbg}");
    }

    #[test]
    fn hidden_cloaked_minimized_and_duplicate_windows_are_handled_consistently() {
        let displays = vec![display(1, 0, 0, 1920, 1080)];
        let rect = Win32Rect { left: 10, top: 20, right: 410, bottom: 320 };
        let visible = raw(1, r"C:\Apps\editor.exe", "Editor", rect);
        let duplicate = raw(1, r"C:\Apps\editor.exe", "Editor Dup", rect);
        let mut hidden = raw(2, r"C:\Apps\hidden.exe", "Hidden", rect);
        hidden.visible = false;
        let mut cloaked = raw(3, r"C:\Windows\SystemApps\TextInputHost.exe", "TextInput", rect);
        cloaked.cloaked = 2;
        let mut minimized = raw(
            4,
            r"C:\Apps\Bitwarden.exe",
            "Bitwarden",
            Win32Rect { left: -32000, top: -32000, right: -31840, bottom: -31972 },
        );
        minimized.minimized = true;
        let zero_size = raw(5, r"C:\Apps\ime.exe", "", Win32Rect { left: 0, top: 0, right: 0, bottom: 0 });

        let query =
            assemble(&[visible, duplicate, hidden, cloaked, minimized, zero_size], Some(1), &displays, Instant::now());
        let snapshot = WindowSnapshot::new(1, query).expect("valid snapshot");
        assert_eq!(snapshot.windows().len(), 2);
        assert_eq!(snapshot.windows()[0].id, WindowId(1));
        assert!(snapshot.windows()[0].is_shown());
        assert_eq!(snapshot.windows()[1].id, WindowId(4));
        assert!(snapshot.windows()[1].is_minimized);
        assert!(!snapshot.windows()[1].is_shown());
        assert_eq!(snapshot.windows()[1].display, None);
    }

    #[test]
    fn missing_or_unlisted_foreground_reports_focus_unknown() {
        let displays = vec![display(1, 0, 0, 1920, 1080)];
        let w = raw(0x10, r"C:\Apps\editor.exe", "Editor", Win32Rect { left: 0, top: 0, right: 500, bottom: 500 });

        let no_fg = assemble(std::slice::from_ref(&w), None, &displays, Instant::now());
        assert!(!no_fg.focus_known);
        assert!(no_fg.windows.iter().all(|w| !w.is_focused));
        let snap_none = WindowSnapshot::new(1, no_fg).unwrap();
        assert_eq!(snap_none.focused(), Err(WindowSourceUnavailable::FocusUnknown));

        let zero_fg = assemble(std::slice::from_ref(&w), Some(0), &displays, Instant::now());
        assert!(!zero_fg.focus_known);
        assert_eq!(WindowSnapshot::new(2, zero_fg).unwrap().focused(), Err(WindowSourceUnavailable::FocusUnknown));

        let unlisted_fg = assemble(&[w], Some(0x999), &displays, Instant::now());
        assert!(!unlisted_fg.focus_known);
        assert!(unlisted_fg.windows.iter().all(|w| !w.is_focused));
        assert_eq!(WindowSnapshot::new(3, unlisted_fg).unwrap().focused(), Err(WindowSourceUnavailable::FocusUnknown));
    }

    #[test]
    fn classifies_popups_auth_prompts_notifications_desktop_and_resolves_protection() {
        let displays = vec![display(1, 0, 0, 1920, 1080)];
        let mut popup_menu = raw(
            1,
            r"C:\Program Files\1Password\1Password.exe",
            "",
            Win32Rect { left: 120, top: 120, right: 320, bottom: 260 },
        );
        popup_menu.class_name = Some("#32768".into());
        popup_menu.pid = Some(777);
        popup_menu.owner_hwnd = Some(2);
        popup_menu.style = WS_POPUP;

        let mut vault = raw(
            2,
            r"C:\Program Files\1Password\1Password.exe",
            "1Password",
            Win32Rect { left: 100, top: 100, right: 700, bottom: 500 },
        );
        vault.pid = Some(777);

        let mut uac = raw(
            3,
            r"C:\Windows\System32\CredentialUIBroker.exe",
            "Windows Security",
            Win32Rect { left: 500, top: 300, right: 900, bottom: 600 },
        );
        uac.class_name = Some("#32770".into());

        let mut toast = raw(
            4,
            r"C:\Windows\SystemApps\Microsoft.Windows.ShellExperienceHost\ShellExperienceHost.exe",
            "New notification",
            Win32Rect { left: 1500, top: 900, right: 1900, bottom: 1040 },
        );
        toast.class_name = Some("Windows.UI.Core.CoreWindow".into());
        toast.style = WS_POPUP;
        toast.ex_style = WS_EX_NOACTIVATE;

        let mut desktop = raw(
            5,
            r"C:\Windows\explorer.exe",
            "Program Manager",
            Win32Rect { left: 0, top: 0, right: 1920, bottom: 1080 },
        );
        desktop.class_name = Some("Progman".into());

        let now = Instant::now();
        let query = assemble(&[popup_menu, vault, uac, toast, desktop], Some(2), &displays, now);
        let snapshot = WindowSnapshot::new(1, query).unwrap();

        assert_eq!(snapshot.window(WindowId(1)).unwrap().window_type, WindowType::PopupMenu);
        assert!(snapshot.window(WindowId(1)).unwrap().is_popup());
        assert_eq!(snapshot.window(WindowId(1)).unwrap().transient_for, Some(WindowId(2)));
        assert!(snapshot.window(WindowId(3)).unwrap().is_auth_prompt);
        assert_eq!(snapshot.window(WindowId(3)).unwrap().window_type, WindowType::Dialog);
        assert!(snapshot.window(WindowId(4)).unwrap().is_notification);
        assert_eq!(snapshot.window(WindowId(5)).unwrap().window_type, WindowType::Desktop);

        let mut policy = PrivacyPolicy::default();
        policy.presets.insert(SensitiveAppPreset::PasswordManagers);
        policy.presets.insert(SensitiveAppPreset::AuthPrompts);
        policy.shields.set(Shield::MaskNotifications, true);
        policy.app_rules.push(AppRule {
            enabled: true,
            id: "deny-exe".into(),
            label: "Secrets".into(),
            mode: RuleMode::Deny,
            matcher: AppMatch { executable: Some("1Password.exe".into()), ..Default::default() },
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
        assert_eq!(protected.window(WindowId(2)).unwrap().reason, ProtectionReason::DeniedApp);
        assert_eq!(protected.window(WindowId(1)).unwrap().reason, ProtectionReason::DeniedApp);
        assert_eq!(protected.window(WindowId(3)).unwrap().reason, ProtectionReason::DeniedApp);
        assert_eq!(protected.window(WindowId(4)).unwrap().reason, ProtectionReason::Notification);
        assert!(protected.window(WindowId(5)).is_none());
    }

    #[test]
    fn unowned_dialog_inherits_protection_from_same_pid_title_denied_window() {
        let displays = vec![display(1, 0, 0, 1920, 1080)];
        let mut unowned_dialog = raw(
            30,
            r"C:\Program Files\Browser\msedge.exe",
            "Save As",
            Win32Rect { left: 900, top: 200, right: 1400, bottom: 500 },
        );
        unowned_dialog.pid = Some(808);
        unowned_dialog.class_name = Some("#32770".into());

        let mut inprivate = raw(
            31,
            r"C:\Program Files\Browser\msedge.exe",
            "InPrivate - Bank",
            Win32Rect { left: 100, top: 100, right: 800, bottom: 600 },
        );
        inprivate.pid = Some(808);

        let mut normal = raw(
            32,
            r"C:\Program Files\Browser\msedge.exe",
            "Public Docs - Edge",
            Win32Rect { left: 100, top: 650, right: 800, bottom: 1000 },
        );
        normal.pid = Some(808);

        let now = Instant::now();
        let query = assemble(&[unowned_dialog, inprivate, normal], Some(30), &displays, now);
        let snapshot = WindowSnapshot::new(1, query).unwrap();
        assert_eq!(snapshot.window(WindowId(30)).unwrap().window_type, WindowType::Dialog);
        assert!(snapshot.window(WindowId(30)).unwrap().is_popup());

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
        assert_eq!(protected.window(WindowId(31)).unwrap().reason, ProtectionReason::DeniedApp);
        assert_eq!(protected.window(WindowId(30)).unwrap().reason, ProtectionReason::ProtectedOwner);
        assert!(protected.window(WindowId(32)).is_none());
        assert!(protected.protects(1100, 300));
        assert!(!protected.protects(200, 750));
    }

    #[test]
    fn dialog_owned_by_hidden_helper_inherits_protection_from_same_pid_title_denied_window() {
        let displays = vec![display(1, 0, 0, 1920, 1080)];
        let mut hidden_helper = raw(
            40,
            r"C:\Program Files\Browser\msedge.exe",
            "Helper",
            Win32Rect { left: 0, top: 0, right: 10, bottom: 10 },
        );
        hidden_helper.pid = Some(809);
        hidden_helper.visible = false;

        let mut save_dialog = raw(
            41,
            r"C:\Program Files\Browser\msedge.exe",
            "Save As",
            Win32Rect { left: 950, top: 200, right: 1450, bottom: 520 },
        );
        save_dialog.pid = Some(809);
        save_dialog.class_name = Some("#32770".into());
        save_dialog.owner_hwnd = Some(40);

        let mut inprivate = raw(
            42,
            r"C:\Program Files\Browser\msedge.exe",
            "InPrivate - Bank",
            Win32Rect { left: 100, top: 100, right: 800, bottom: 600 },
        );
        inprivate.pid = Some(809);

        let now = Instant::now();
        let query = assemble(&[hidden_helper, save_dialog, inprivate], Some(41), &displays, now);
        let snapshot = WindowSnapshot::new(1, query).unwrap();
        let dialog = snapshot.window(WindowId(41)).unwrap();
        assert_eq!(dialog.window_type, WindowType::Dialog);
        assert_eq!(dialog.transient_for, None, "dangling hidden owner must be cleared");
        assert!(dialog.is_popup(), "dialog with hidden owner must fall back to same-PID protection");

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
        assert_eq!(protected.window(WindowId(42)).unwrap().reason, ProtectionReason::DeniedApp);
        assert_eq!(protected.window(WindowId(41)).unwrap().reason, ProtectionReason::ProtectedOwner);
        assert!(protected.protects(1200, 350), "Save As dialog outside parent bounds must be masked");
    }

    #[test]
    fn window_from_point_resolution_prefers_root_and_rejects_null() {
        assert_eq!(resolve_point_hwnd(None, None), None);
        assert_eq!(resolve_point_hwnd(Some(0), Some(0)), None);
        assert_eq!(resolve_point_hwnd(Some(0x20), Some(0x10)), Some(WindowId(0x10)));
        assert_eq!(resolve_point_hwnd(Some(0x20), Some(0)), Some(WindowId(0x20)));
        assert_eq!(resolve_point_hwnd(Some(0x20), None), Some(WindowId(0x20)));
    }

    #[test]
    fn uipi_unavailable_executable_keeps_window_trackable_by_title() {
        let displays = vec![display(1, 0, 0, 1920, 1080)];
        let mut elevated =
            raw(0x42, "", "Private Browsing - Browser", Win32Rect { left: 50, top: 50, right: 850, bottom: 650 });
        elevated.executable_path = None;
        let now = Instant::now();
        let query = assemble(&[elevated], Some(0x42), &displays, now);
        let snapshot = WindowSnapshot::new(1, query).unwrap();
        let win = snapshot.window(WindowId(0x42)).unwrap();
        assert_eq!(win.executable, None);
        assert!(SensitiveAppPreset::PrivateBrowsing.matches(&win.identity()));
    }

    fn copy_utf16_into(title: &str, buf: &mut [u16]) -> usize {
        let units: Vec<u16> = title.encode_utf16().collect();
        let max_copy = buf.len().saturating_sub(1);
        let n = units.len().min(max_copy);
        buf[..n].copy_from_slice(&units[..n]);
        if n < buf.len() {
            buf[n] = 0;
        }
        n
    }

    #[test]
    fn long_title_with_protected_suffix_reads_completely_and_matches() {
        let long_title = format!("{} - Private Browsing", "a".repeat(5_000));
        let expected_len = long_title.encode_utf16().count();
        assert!(expected_len > 4_096);

        let outcome = read_window_title_with(
            MAX_TITLE_UTF16,
            MAX_TITLE_READ_ATTEMPTS,
            || Ok(expected_len),
            |buf| Ok(copy_utf16_into(&long_title, buf)),
        )
        .expect("long title within limit must succeed");
        let TitleOutcome::Title(Some(read)) = outcome else {
            panic!("expected complete long title, got {outcome:?}");
        };
        assert_eq!(read, long_title);

        let displays = vec![display(1, 0, 0, 1920, 1080)];
        let win = raw(
            0x50,
            r"C:\Program Files\Browser\firefox.exe",
            &read,
            Win32Rect { left: 10, top: 10, right: 810, bottom: 610 },
        );
        let now = Instant::now();
        let snapshot = WindowSnapshot::new(1, assemble(&[win], Some(0x50), &displays, now)).unwrap();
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
        assert_eq!(protected.window(WindowId(0x50)).unwrap().reason, ProtectionReason::DeniedApp);
    }

    #[test]
    fn title_read_handles_exact_boundaries_and_fails_closed_above_limit() {
        let limit = 64;
        let exact = format!("{}Incognito", "x".repeat(limit - "Incognito".len()));
        assert_eq!(exact.encode_utf16().count(), limit);
        assert_eq!(
            read_window_title_with(
                limit,
                4,
                || Ok(exact.encode_utf16().count()),
                |buf| Ok(copy_utf16_into(&exact, buf))
            ),
            Ok(TitleOutcome::Title(Some(exact.clone())))
        );

        let over = format!("{exact}!");
        assert_eq!(over.encode_utf16().count(), limit + 1);
        let err_reported = read_window_title_with(limit, 4, || Ok(over.encode_utf16().count()), |_| Ok(0)).unwrap_err();
        assert_eq!(err_reported, "Win32 window title exceeded read limit");
        assert!(!err_reported.contains("Incognito"), "{err_reported}");

        // Even if GetWindowTextLengthW under-reports `limit`, GetWindowTextW fills `cap - 1`
        // (limit + 1 code units) and must fail closed instead of returning a prefix.
        let err_grew_past_limit =
            read_window_title_with(limit, 4, || Ok(limit), |buf| Ok(copy_utf16_into(&over, buf))).unwrap_err();
        assert_eq!(err_grew_past_limit, "Win32 window title exceeded read limit");
        assert!(!err_grew_past_limit.contains("Incognito"), "{err_grew_past_limit}");

        // Genuinely untitled windows (and titles that clear between length and text reads) work.
        assert_eq!(read_window_title_with(limit, 4, || Ok(0), |_| Ok(0)), Ok(TitleOutcome::Title(None)));
        assert_eq!(read_window_title_with(limit, 4, || Ok(12), |_| Ok(0)), Ok(TitleOutcome::Title(None)));
        // Vanished windows report WindowGone; unexpected OS failures fail closed on either call.
        assert_eq!(
            read_window_title_with(limit, 4, || Err(TitleReadError::WindowGone), |_| Ok(0)),
            Ok(TitleOutcome::WindowGone)
        );
        assert_eq!(
            read_window_title_with(limit, 4, || Ok(8), |_| Err(TitleReadError::WindowGone)),
            Ok(TitleOutcome::WindowGone)
        );
        assert_eq!(
            read_window_title_with(limit, 4, || Err(TitleReadError::Failed), |_| Ok(0)).unwrap_err(),
            "Win32 window title query failed"
        );
        assert_eq!(
            read_window_title_with(limit, 4, || Ok(8), |_| Err(TitleReadError::Failed)).unwrap_err(),
            "Win32 window title query failed"
        );
    }

    #[test]
    fn title_read_retries_growing_titles_and_fails_closed_when_unstable() {
        let grown = format!("{} - Private Browsing", "b".repeat(120));
        let mut step = 0usize;
        let outcome = read_window_title_with(
            512,
            4,
            || {
                step += 1;
                Ok(match step {
                    1 => 0,
                    2 => 10,
                    _ => grown.encode_utf16().count(),
                })
            },
            |buf| Ok(copy_utf16_into(&grown, buf)),
        )
        .expect("title growth within retry limit must resolve completely");
        assert_eq!(outcome, TitleOutcome::Title(Some(grown)));
        assert_eq!(step, 3);

        // Stale length reporting smaller than the real title resolves by growing capacity.
        let fixed = "Prefix - InPrivate";
        let outcome = read_window_title_with(512, 4, || Ok(4), |buf| Ok(copy_utf16_into(fixed, buf)))
            .expect("stale length must resolve once capacity covers the full title");
        assert_eq!(outcome, TitleOutcome::Title(Some(fixed.into())));

        // A title that keeps growing past every attempt must fail closed without leaking text.
        let growing_len = std::cell::Cell::new(8usize);
        let err = read_window_title_with(
            512,
            3,
            || Ok(growing_len.get()),
            |buf| {
                let next = buf.len() + 10;
                growing_len.set(next);
                let text = format!("{}SecretSuffix", "z".repeat(next));
                Ok(copy_utf16_into(&text, buf))
            },
        )
        .unwrap_err();
        assert_eq!(err, "Win32 window title did not stabilize during read");
        assert!(!err.contains("SecretSuffix"), "{err}");
    }

    #[test]
    fn self_and_unknown_pid_windows_use_non_blocking_internal_title_query_with_doubling() {
        let own_pid = std::process::id();
        let other_pid = own_pid.wrapping_add(1).max(1);
        assert!(use_internal_title_query(Some(own_pid)));
        assert!(use_internal_title_query(None));
        assert!(!use_internal_title_query(Some(other_pid)));

        let long_self = format!("{} - Private Browsing", "s".repeat(5_000));
        let mut calls = 0usize;
        let outcome = read_window_title_with(
            MAX_TITLE_UTF16,
            MAX_SELF_TITLE_READ_ATTEMPTS,
            || Ok(SELF_TITLE_INITIAL_UTF16),
            |buf| {
                calls += 1;
                Ok(copy_utf16_into(&long_self, buf))
            },
        )
        .expect("doubling internal query must read long in-process titles completely");
        assert_eq!(outcome, TitleOutcome::Title(Some(long_self)));
        assert!((2..=MAX_SELF_TITLE_READ_ATTEMPTS).contains(&calls), "calls={calls}");

        let over_limit = "x".repeat(MAX_TITLE_UTF16 + 1);
        let err = read_window_title_with(
            MAX_TITLE_UTF16,
            MAX_SELF_TITLE_READ_ATTEMPTS,
            || Ok(SELF_TITLE_INITIAL_UTF16),
            |buf| Ok(copy_utf16_into(&over_limit, buf)),
        )
        .unwrap_err();
        assert_eq!(err, "Win32 window title exceeded read limit");
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn live_win32_tracker_queries_windows_cleanly() {
        let tracker = Win32WindowTracker::new();
        assert_eq!(tracker.source(), Some(WindowSource::Win32));
        assert_eq!(tracker.capability(), WindowTrackingCapability::Full);
        let query = tracker.query().expect("Win32 window tracker query succeeds on Windows");
        assert_eq!(query.capability, WindowTrackingCapability::Full);
        assert!(query.popups_known);
        let snapshot = WindowSnapshot::new(1, query).expect("Win32 query produces valid snapshot");
        let _ = tracker.window_at_point(0, 0).expect("WindowFromPoint succeeds");
        assert_eq!(
            native::query_window_title(
                windows::Win32::Foundation::HWND(std::ptr::null_mut()),
                Some(std::process::id()),
            ),
            Ok(TitleOutcome::WindowGone)
        );
        let (probe, probed_snap) = crate::window_tracking::snapshot_window_tracking();
        assert_eq!(probe.source, Some(WindowSource::Win32));
        assert_eq!(probe.capability, WindowTrackingCapability::Full);
        assert!(probed_snap.is_some());
        let _ = snapshot;
    }
}
