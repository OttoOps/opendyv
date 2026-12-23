use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::OnceLock;

use windows::Win32::Foundation::{COLORREF, HANDLE, HWND, LPARAM, LRESULT, POINT, RECT, SIZE, WPARAM};
use windows::Win32::Graphics::Dwm::{DWMWA_CLOAKED, DwmGetWindowAttribute};
use windows::Win32::Graphics::Gdi::{
    AC_SRC_ALPHA, AC_SRC_OVER, BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BLENDFUNCTION, CreateCompatibleDC,
    CreateDIBSection, DIB_RGB_COLORS, DeleteDC, DeleteObject, GdiFlush, GetMonitorInfoW, HBITMAP, HDC, HGDIOBJ,
    HMONITOR, MONITOR_DEFAULTTONULL, MONITORINFO, MONITORINFOEXW, MonitorFromPoint, SelectObject,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::StationsAndDesktops::{
    GetProcessWindowStation, GetUserObjectInformationW, UOI_FLAGS, USEROBJECTFLAGS,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetForegroundWindow, HWND_TOPMOST, IsWindow,
    IsWindowVisible, MSG, PM_REMOVE, PeekMessageW, RegisterClassW, RemovePropW, SW_SHOWNOACTIVATE, SWP_NOACTIVATE,
    SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSENDCHANGING, SWP_NOSIZE, SetPropW, SetWindowPos, ShowWindow, ULW_ALPHA,
    UPDATELAYEREDWINDOWINFO, UpdateLayeredWindowIndirect, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::super::raster::{Rect, Sheet};
use super::{AnnotationCapability, DISPLAY_MOVED, Surface};
use crate::display::DisplayInfo;

pub(super) const BACKEND: &str = "win32";
const CLASS: PCWSTR = w!("opendyv.annotations");
const TITLE: PCWSTR = w!("opendyv annotations");
/// Tells the shell that a window the size of the display is not a full-screen app, which would
/// otherwise drop the taskbar behind it and hold back notifications.
const NOT_FULL_SCREEN: PCWSTR = w!("NonRudeHWND");
const WSF_VISIBLE: u32 = 1;
const NO_DESKTOP: &str = "this process runs on no visible Windows desktop to draw on";
const TOO_LARGE: &str = "the display does not fit Win32 window coordinates";
const REFUSED: &str = "Windows refused an overlay window request";
const CLOSED: &str = "the overlay window was closed";

pub(super) fn capability() -> AnnotationCapability {
    if on_visible_desktop() {
        AnnotationCapability::Available { backend: BACKEND.into() }
    } else {
        AnnotationCapability::Unavailable { reason: NO_DESKTOP.into() }
    }
}

/// Whether this process can show windows. A service or an SSH session runs on a window station of
/// its own that nobody sees.
fn on_visible_desktop() -> bool {
    let mut flags = USEROBJECTFLAGS::default();
    // SAFETY: the station handle belongs to the process and is never closed, and `flags` is
    // writable for the size passed with it.
    let known = unsafe {
        GetProcessWindowStation().is_ok_and(|station| {
            GetUserObjectInformationW(
                HANDLE(station.0),
                UOI_FLAGS,
                Some((&raw mut flags).cast::<c_void>()),
                size_of::<USEROBJECTFLAGS>() as u32,
                None,
            )
            .is_ok()
        })
    };
    known && flags.dwFlags & WSF_VISIBLE != 0
}

/// The monitor the window covers. A handle can outlive a layout change or name another monitor
/// after it, so the device name and the rectangle have to stay the same too.
struct Place {
    monitor: HMONITOR,
    device: [u16; 32],
    rect: RECT,
}

impl Place {
    fn find(display: &DisplayInfo) -> Result<Self, &'static str> {
        let (Ok(width), Ok(height)) = (i32::try_from(display.width), i32::try_from(display.height)) else {
            return Err(TOO_LARGE);
        };
        let (Some(right), Some(bottom)) = (display.x.checked_add(width), display.y.checked_add(height)) else {
            return Err(TOO_LARGE);
        };
        let rect = RECT { left: display.x, top: display.y, right, bottom };
        // SAFETY: `MonitorFromPoint` takes its point by value and returns null off every monitor.
        let monitor = unsafe {
            MonitorFromPoint(POINT { x: display.x + width / 2, y: display.y + height / 2 }, MONITOR_DEFAULTTONULL)
        };
        match monitor_now(monitor) {
            Some((device, now)) if now == rect && width > 0 && height > 0 => Ok(Self { monitor, device, rect }),
            _ => Err(DISPLAY_MOVED),
        }
    }

    fn unchanged(&self) -> bool {
        monitor_now(self.monitor) == Some((self.device, self.rect))
    }

    fn size(&self) -> SIZE {
        SIZE { cx: self.rect.right - self.rect.left, cy: self.rect.bottom - self.rect.top }
    }
}

fn monitor_now(monitor: HMONITOR) -> Option<([u16; 32], RECT)> {
    let mut info = MONITORINFOEXW::default();
    info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
    // SAFETY: `info` is writable for the `cbSize` it declares, and a stale or null handle fails.
    let known = unsafe { GetMonitorInfoW(monitor, (&raw mut info).cast::<MONITORINFO>()) }.as_bool();
    known.then_some((info.szDevice, info.monitorInfo.rcMonitor))
}

/// The premultiplied BGRA picture that Windows composes the window from.
struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    replaced: HGDIOBJ,
    pixels: *mut u8,
    bytes: usize,
}

impl Canvas {
    fn new(size: SIZE) -> Result<Self, &'static str> {
        let bytes = usize::try_from(size.cx)
            .ok()
            .zip(usize::try_from(size.cy).ok())
            .and_then(|(width, height)| width.checked_mul(height)?.checked_mul(4))
            .ok_or(TOO_LARGE)?;
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: size.cx,
                biHeight: -size.cy,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut pixels = ptr::null_mut::<c_void>();
        // SAFETY: `info` describes a top-down 32-bit bitmap of `bytes` bytes, whose zeroed memory
        // GDI hands back in `pixels` and frees with the bitmap. Each failure frees what was made.
        unsafe {
            let dc = CreateCompatibleDC(None);
            if dc.is_invalid() {
                return Err(REFUSED);
            }
            let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut pixels, None, 0) {
                Ok(bitmap) if !pixels.is_null() => bitmap,
                _ => {
                    let _ = DeleteDC(dc);
                    return Err(REFUSED);
                }
            };
            let replaced = SelectObject(dc, bitmap.into());
            Ok(Self { dc, bitmap, replaced, pixels: pixels.cast(), bytes })
        }
    }

    fn draw(&mut self, sheet: &Sheet, dirty: &[Rect]) {
        // SAFETY: `pixels` points at `bytes` bytes that live as long as the selected bitmap, only
        // this thread touches them, and the flush ends any GDI call still reading them.
        let pixels = unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.pixels, self.bytes)
        };
        copy_bgra(sheet.rgba(), pixels, sheet.width(), dirty);
    }
}

impl Drop for Canvas {
    fn drop(&mut self) {
        // SAFETY: both objects were made by `new` and are released once, the bitmap after it is
        // deselected.
        unsafe {
            SelectObject(self.dc, self.replaced);
            let _ = DeleteObject(self.bitmap.into());
            let _ = DeleteDC(self.dc);
        }
    }
}

fn copy_bgra(rgba: &[u8], bgra: &mut [u8], stride: usize, areas: &[Rect]) {
    for area in areas {
        for y in area.y..area.y + area.height {
            let row = (y * stride + area.x) * 4..(y * stride + area.x + area.width) * 4;
            let from = rgba[row.clone()].as_chunks::<4>().0;
            for (to, &[r, g, b, a]) in bgra[row].as_chunks_mut::<4>().0.iter_mut().zip(from) {
                *to = [b, g, r, a];
            }
        }
    }
}

fn bounding(areas: &[Rect]) -> Option<RECT> {
    Some(RECT {
        left: i32::try_from(areas.iter().map(|area| area.x).min()?).ok()?,
        top: i32::try_from(areas.iter().map(|area| area.y).min()?).ok()?,
        right: i32::try_from(areas.iter().map(|area| area.x + area.width).max()?).ok()?,
        bottom: i32::try_from(areas.iter().map(|area| area.y + area.height).max()?).ok()?,
    })
}

/// A topmost layered window over one monitor. `WS_EX_TRANSPARENT` sends every click to the window
/// beneath, and `WS_EX_NOACTIVATE` keeps the focus where it is.
pub(super) struct LayeredWindow {
    window: HWND,
    canvas: Canvas,
    place: Place,
    shown: bool,
    foreground: HWND,
}

impl LayeredWindow {
    pub(super) fn open(display: &DisplayInfo) -> Result<Self, &'static str> {
        if !on_visible_desktop() {
            return Err(NO_DESKTOP);
        }
        let place = Place::find(display)?;
        let size = place.size();
        let canvas = Canvas::new(size)?;
        let class = window_class().ok_or(REFUSED)?;
        // SAFETY: the class atom stays registered for the life of the process, and the window
        // belongs to this thread, which also pumps and destroys it.
        let window = unsafe {
            CreateWindowExW(
                WS_EX_LAYERED | WS_EX_TRANSPARENT | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                PCWSTR(ptr::without_provenance(usize::from(class))),
                TITLE,
                WS_POPUP,
                place.rect.left,
                place.rect.top,
                size.cx,
                size.cy,
                None,
                None,
                None,
                None,
            )
        }
        .map_err(|_| REFUSED)?;
        let surface = Self { window, canvas, place, shown: true, foreground: HWND::default() };
        // SAFETY: `window` is alive and owned by this thread.
        unsafe {
            let _ = SetPropW(window, NOT_FULL_SCREEN, Some(HANDLE(ptr::without_provenance_mut(1))));
        }
        surface.compose(None)?;
        // SAFETY: as above. The return value only says whether the window was visible before.
        unsafe {
            let _ = ShowWindow(window, SW_SHOWNOACTIVATE);
        }
        Ok(surface)
    }

    /// Hands the canvas to the compositor, all of it or only what changed within `dirty`.
    fn compose(&self, dirty: Option<&RECT>) -> Result<(), &'static str> {
        let (size, origin) = (self.place.size(), POINT::default());
        let blend = BLENDFUNCTION {
            BlendOp: AC_SRC_OVER as u8,
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: AC_SRC_ALPHA as u8,
        };
        let update = UPDATELAYEREDWINDOWINFO {
            cbSize: size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            hdcDst: HDC::default(),
            pptDst: ptr::null(),
            psize: &size,
            hdcSrc: self.canvas.dc,
            pptSrc: &origin,
            crKey: COLORREF(0),
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: dirty.map_or(ptr::null(), ptr::from_ref),
        };
        // SAFETY: every pointer in `update` outlives this synchronous call.
        unsafe { UpdateLayeredWindowIndirect(self.window, &update) }.ok().map_err(|_| REFUSED)
    }

    /// Goes back above other topmost windows, such as an always-on-top app the user switched to.
    fn raise(&self) -> Result<(), &'static str> {
        let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOOWNERZORDER | SWP_NOSENDCHANGING;
        // SAFETY: `window` is a window handle of this thread; a destroyed one fails.
        unsafe { SetWindowPos(self.window, Some(HWND_TOPMOST), 0, 0, 0, 0, flags) }.map_err(|_| REFUSED)
    }

    fn on_screen(&self) -> bool {
        let mut cloaked = 0u32;
        // SAFETY: `cloaked` is writable for the size passed with it, and both queries take any
        // handle.
        unsafe {
            let known = DwmGetWindowAttribute(
                self.window,
                DWMWA_CLOAKED,
                (&raw mut cloaked).cast::<c_void>(),
                size_of::<u32>() as u32,
            );
            IsWindowVisible(self.window).as_bool() && (known.is_err() || cloaked == 0)
        }
    }
}

impl Surface for LayeredWindow {
    fn size(&self) -> (usize, usize) {
        let SIZE { cx, cy } = self.place.size();
        (cx as usize, cy as usize)
    }

    fn visible(&self) -> bool {
        self.shown
    }

    fn window_id(&self) -> Option<u64> {
        Some(self.window.0 as usize as u64)
    }

    fn pump(&mut self) -> Result<bool, &'static str> {
        let mut message = MSG::default();
        // SAFETY: `message` is writable, and the messages are this thread's own.
        unsafe {
            while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&message);
            }
            if !IsWindow(Some(self.window)).as_bool() {
                return Err(CLOSED);
            }
        }
        if !self.place.unchanged() {
            return Err(DISPLAY_MOVED);
        }
        let shown = self.on_screen();
        let appeared = shown && !self.shown;
        self.shown = shown;
        // SAFETY: takes no arguments.
        let foreground = unsafe { GetForegroundWindow() };
        if foreground != self.foreground {
            self.foreground = foreground;
            self.raise()?;
        }
        Ok(appeared)
    }

    fn present(&mut self, sheet: &Sheet, dirty: &[Rect]) -> Result<bool, &'static str> {
        if !self.shown || (sheet.width(), sheet.height()) != self.size() {
            return Ok(false);
        }
        let Some(changed) = bounding(dirty) else { return Ok(true) };
        self.canvas.draw(sheet, dirty);
        self.compose(Some(&changed))?;
        self.raise()?;
        Ok(true)
    }
}

impl Drop for LayeredWindow {
    fn drop(&mut self) {
        // SAFETY: this thread made the window; both calls fail harmlessly once it is gone.
        unsafe {
            let _ = RemovePropW(self.window, NOT_FULL_SCREEN);
            let _ = DestroyWindow(self.window);
        }
    }
}

fn window_class() -> Option<u16> {
    static ATOM: OnceLock<u16> = OnceLock::new();
    let atom = *ATOM.get_or_init(|| {
        // SAFETY: a null name asks for this executable's own module, `class` names static strings
        // and the procedure lives as long as the process.
        unsafe {
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_procedure),
                hInstance: GetModuleHandleW(None).map(Into::into).unwrap_or_default(),
                lpszClassName: CLASS,
                ..Default::default()
            };
            RegisterClassW(&class)
        }
    });
    (atom != 0).then_some(atom)
}

unsafe extern "system" fn window_procedure(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // SAFETY: Windows calls this with the arguments of the message it delivers.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_dirty_areas_reach_the_canvas_with_red_and_blue_swapped() {
        let rgba: Vec<u8> = (0..4 * 3 * 4).collect();
        let mut bgra = vec![0xee; rgba.len()];
        let areas = [Rect { x: 1, y: 0, width: 2, height: 1 }, Rect { x: 3, y: 2, width: 1, height: 1 }];
        copy_bgra(&rgba, &mut bgra, 4, &areas);
        for (at, (to, from)) in bgra.as_chunks::<4>().0.iter().zip(rgba.as_chunks::<4>().0).enumerate() {
            let &[r, g, b, a] = from;
            let expected = if [1, 2, 11].contains(&at) { [b, g, r, a] } else { [0xee; 4] };
            assert_eq!(*to, expected, "pixel {at}");
        }
        assert_eq!(bounding(&areas), Some(RECT { left: 1, top: 0, right: 4, bottom: 3 }));
        assert_eq!(bounding(&[]), None);
    }

    #[test]
    fn a_display_no_monitor_matches_gets_no_window() {
        let gone = DisplayInfo {
            id: 1,
            name: "gone".into(),
            x: 1_000_000,
            y: 1_000_000,
            width: 640,
            height: 480,
            scale_factor: 1.0,
            is_primary: false,
        };
        assert_eq!(Place::find(&gone).err(), Some(DISPLAY_MOVED));
        assert_eq!(Place::find(&DisplayInfo { width: u32::MAX, ..gone.clone() }).err(), Some(TOO_LARGE));
        assert_eq!(Place::find(&DisplayInfo { x: i32::MAX, ..gone }).err(), Some(TOO_LARGE));
    }
}
