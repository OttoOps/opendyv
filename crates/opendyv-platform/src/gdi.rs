use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;

use windows::Win32::Foundation::SIZE;
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS,
    DeleteDC, DeleteObject, GdiFlush, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY, SelectObject,
};

use crate::PlatformError;
use crate::display::DisplayInfo;

/// A top-down 32-bit BGRA bitmap in memory, selected into a device context of its own.
pub(crate) struct Canvas {
    dc: HDC,
    bitmap: HBITMAP,
    replaced: HGDIOBJ,
    pixels: *mut u8,
    bytes: usize,
}

impl Canvas {
    /// Makes a zeroed canvas, or returns `None` when Windows cannot hold one of that size.
    pub(crate) fn new(size: SIZE) -> Option<Self> {
        let (width, height) = (usize::try_from(size.cx).ok()?, usize::try_from(size.cy).ok()?);
        let bytes = width.checked_mul(height)?.checked_mul(4)?;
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
                return None;
            }
            let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut pixels, None, 0) {
                Ok(bitmap) if !pixels.is_null() => bitmap,
                _ => {
                    let _ = DeleteDC(dc);
                    return None;
                }
            };
            let replaced = SelectObject(dc, bitmap.into());
            Some(Self { dc, bitmap, replaced, pixels: pixels.cast(), bytes })
        }
    }

    pub(crate) fn dc(&self) -> HDC {
        self.dc
    }

    pub(crate) fn pixels(&mut self) -> &mut [u8] {
        // SAFETY: `pixels` points at `bytes` initialized bytes that live as long as the selected
        // bitmap, the borrow of `self` keeps them unshared, and the flush ends any GDI call still
        // using them.
        unsafe {
            let _ = GdiFlush();
            std::slice::from_raw_parts_mut(self.pixels, self.bytes)
        }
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

/// Copies `display` as opaque RGBA with its layered windows, which a `BitBlt` is only documented to
/// include with `CAPTUREBLT`.
pub(crate) fn capture_layered(display: &DisplayInfo) -> Result<Vec<u8>, PlatformError> {
    let failed = |what: &str| PlatformError::Capture(format!("{what} while capturing layered windows"));
    let size = i32::try_from(display.width).ok().zip(i32::try_from(display.height).ok());
    let (cx, cy) = size.ok_or_else(|| failed("the display is too large"))?;
    let mut canvas = Canvas::new(SIZE { cx, cy }).ok_or_else(|| failed("Windows refused a bitmap"))?;
    // SAFETY: the screen's device context is released on this thread after the one copy from it.
    unsafe {
        let screen = GetDC(None);
        if screen.is_invalid() {
            return Err(failed("Windows refused the screen"));
        }
        let copied = BitBlt(canvas.dc(), 0, 0, cx, cy, Some(screen), display.x, display.y, SRCCOPY | CAPTUREBLT);
        ReleaseDC(None, screen);
        copied.map_err(|_| failed("Windows refused a copy"))?;
    }
    let mut rgba = canvas.pixels().to_vec();
    for pixel in rgba.as_chunks_mut::<4>().0 {
        let [b, g, r, _] = *pixel;
        *pixel = [r, g, b, 255];
    }
    Ok(rgba)
}
