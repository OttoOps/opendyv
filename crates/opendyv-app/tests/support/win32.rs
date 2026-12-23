use std::cell::RefCell;
use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;
use std::sync::{Arc, Mutex, Once, mpsc};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use opendyv_lab::fiducial::{Frame, Rgb};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, BitBlt, CAPTUREBLT, CreateCompatibleDC, CreateDIBSection,
    CreateSolidBrush, DIB_RGB_COLORS, DeleteDC, DeleteObject, EndPaint, FillRect, GdiFlush, GetDC, PAINTSTRUCT,
    ROP_CODE, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::UI::HiDpi::{DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, INPUT_MOUSE, KEYBD_EVENT_FLAGS, KEYBDINPUT, KEYEVENTF_KEYUP, MOUSE_EVENT_FLAGS,
    MOUSEEVENTF_LEFTDOWN, MOUSEEVENTF_LEFTUP, MOUSEINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, FindWindowW, GetForegroundWindow, GetMessageW,
    GetSystemMetrics, GetWindowRect, GetWindowThreadProcessId, MSG, PostMessageW, PostQuitMessage, RegisterClassW,
    SM_CXSCREEN, SM_CYSCREEN, SW_MINIMIZE, SW_RESTORE, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetCursorPos,
    SetForegroundWindow, SetWindowPos, ShowWindow, WINDOW_EX_STYLE, WM_ACTIVATE, WM_CLOSE, WM_DESTROY, WM_KEYDOWN,
    WM_KILLFOCUS, WM_LBUTTONDOWN, WM_PAINT, WNDCLASSW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE, WindowFromPoint,
};
use windows::core::w;

pub type Area = (i32, i32, i32, i32);

/// What an [`App`] window was sent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Received {
    /// Left clicks, in screen pixels.
    pub clicks: Vec<(i32, i32)>,
    pub keys: Vec<u16>,
    /// How often the window lost the keyboard focus or was deactivated.
    pub focus_lost: usize,
}

struct Painted {
    color: Rgb,
    received: Arc<Mutex<Received>>,
}

thread_local! {
    static PAINTED: RefCell<Option<Painted>> = const { RefCell::new(None) };
}

/// A plain single-color window of the test process, which `opendyv` knows nothing about.
pub struct App {
    window: usize,
    received: Arc<Mutex<Received>>,
    thread: Option<JoinHandle<()>>,
}

impl App {
    pub fn open(area: Area, color: Rgb, topmost: bool) -> Self {
        let received = Arc::new(Mutex::new(Received::default()));
        let painted = Painted { color, received: Arc::clone(&received) };
        let (opened, window) = mpsc::channel();
        let thread = thread::spawn(move || {
            PAINTED.set(Some(painted));
            opened.send(create(area, topmost).0 as usize).unwrap();
            let mut message = MSG::default();
            // SAFETY: `message` is writable and the queue is this thread's own.
            unsafe {
                while GetMessageW(&mut message, None, 0, 0).0 > 0 {
                    DispatchMessageW(&message);
                }
            }
        });
        let window = window.recv_timeout(Duration::from_secs(10)).expect("the app window did not open");
        Self { window, received, thread: Some(thread) }
    }

    pub fn id(&self) -> usize {
        self.window
    }

    fn hwnd(&self) -> HWND {
        HWND(ptr::with_exposed_provenance_mut(self.window))
    }

    pub fn received(&self) -> Received {
        self.received.lock().unwrap().clone()
    }

    pub fn is_foreground(&self) -> bool {
        // SAFETY: takes no arguments.
        unsafe { GetForegroundWindow() == self.hwnd() }
    }

    pub fn is_hit_at(&self, (x, y): (i32, i32)) -> bool {
        // SAFETY: takes its point by value.
        unsafe { WindowFromPoint(POINT { x, y }) == self.hwnd() }
    }

    pub fn bring_forward(&self) {
        // SAFETY: a window handle of this process.
        let _ = unsafe { SetForegroundWindow(self.hwnd()) };
    }

    pub fn move_to(&self, (x, y): (i32, i32)) {
        // SAFETY: a window handle of this process.
        unsafe { SetWindowPos(self.hwnd(), None, x, y, 0, 0, SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE) }.unwrap();
    }

    pub fn minimize(&self, minimized: bool) {
        // SAFETY: a window handle of this process.
        let _ = unsafe { ShowWindow(self.hwnd(), if minimized { SW_MINIMIZE } else { SW_RESTORE }) };
    }
}

impl Drop for App {
    fn drop(&mut self) {
        close(self.window);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn create((x, y, width, height): Area, topmost: bool) -> HWND {
    static CLASS: Once = Once::new();
    // SAFETY: the class names static strings and a procedure that lives as long as the process.
    CLASS.call_once(|| unsafe {
        let class =
            WNDCLASSW { lpfnWndProc: Some(procedure), lpszClassName: w!("opendyv.test.app"), ..Default::default() };
        assert_ne!(RegisterClassW(&class), 0);
    });
    let style = if topmost { WS_EX_TOPMOST } else { WINDOW_EX_STYLE::default() };
    // SAFETY: the class is registered, and the calling thread pumps the window's messages.
    unsafe {
        let (class, title, popup) = (w!("opendyv.test.app"), w!("synthetic app"), WS_POPUP | WS_VISIBLE);
        CreateWindowExW(style, class, title, popup, x, y, width, height, None, None, None, None)
    }
    .unwrap()
}

unsafe extern "system" fn procedure(window: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let note = |change: &dyn Fn(&mut Received)| {
        PAINTED.with_borrow(|app| {
            if let Some(app) = app {
                change(&mut app.received.lock().unwrap());
            }
        });
    };
    match message {
        WM_LBUTTONDOWN => {
            let (x, y) = (i32::from(lparam.0 as i16), i32::from((lparam.0 >> 16) as i16));
            let (left, top, ..) = window_area(window);
            note(&|received| received.clicks.push((left + x, top + y)));
        }
        WM_KEYDOWN => note(&|received| received.keys.push(wparam.0 as u16)),
        WM_KILLFOCUS => note(&|received| received.focus_lost += 1),
        WM_ACTIVATE if wparam.0 & 0xffff == 0 => note(&|received| received.focus_lost += 1),
        WM_PAINT => {
            let color = PAINTED.with_borrow(|app| app.as_ref().map_or(Rgb::BLACK, |app| app.color));
            let bgr = u32::from(color.b) << 16 | u32::from(color.g) << 8 | u32::from(color.r);
            let mut paint = PAINTSTRUCT::default();
            // SAFETY: Windows asked this window to paint, and the brush is freed after its use.
            unsafe {
                let dc = BeginPaint(window, &mut paint);
                let brush = CreateSolidBrush(COLORREF(bgr));
                FillRect(dc, &paint.rcPaint, brush);
                let _ = DeleteObject(brush.into());
                let _ = EndPaint(window, &paint);
            }
            return LRESULT(0);
        }
        // SAFETY: closes the window on the thread that made it, then ends that thread's loop.
        WM_CLOSE => unsafe {
            let _ = DestroyWindow(window);
            return LRESULT(0);
        },
        // SAFETY: as above.
        WM_DESTROY => unsafe { PostQuitMessage(0) },
        _ => {}
    }
    // SAFETY: Windows calls this with the arguments of the message it delivers.
    unsafe { DefWindowProcW(window, message, wparam, lparam) }
}

fn window_area(window: HWND) -> Area {
    let mut rect = RECT::default();
    // SAFETY: `rect` is writable.
    unsafe { GetWindowRect(window, &mut rect) }.unwrap();
    (rect.left, rect.top, rect.right - rect.left, rect.bottom - rect.top)
}

fn close(window: usize) {
    let window = HWND(ptr::with_exposed_provenance_mut(window));
    // SAFETY: posting to a window that is gone fails.
    let _ = unsafe { PostMessageW(Some(window), WM_CLOSE, WPARAM(0), LPARAM(0)) };
}

/// The window `opendyv` draws annotations in, wherever it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Overlay {
    window: usize,
    pub process: u32,
    pub area: Area,
}

impl Overlay {
    pub fn find() -> Option<Self> {
        let mut process = 0;
        // SAFETY: both strings are static and `process` is writable.
        unsafe {
            let window = FindWindowW(w!("opendyv.annotations"), None).ok()?;
            GetWindowThreadProcessId(window, Some(&mut process));
            Some(Self { window: window.0 as usize, process, area: window_area(window) })
        }
    }

    pub fn close(self) {
        close(self.window);
    }
}

/// Measures the screen in physical pixels, as `opendyv` does, and returns its size.
pub fn screen_size() -> (i32, i32) {
    static AWARE: Once = Once::new();
    // SAFETY: neither call takes a pointer. The context can only be set once per process.
    unsafe {
        AWARE.call_once(|| {
            let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        });
        (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
    }
}

/// Reads the primary display as the compositor shows it, layered windows included.
pub fn screenshot() -> Frame {
    copy_screen(SRCCOPY | CAPTUREBLT)
}

/// Reads the primary display with a plain `SRCCOPY`, which is not documented to include layered
/// windows.
pub fn plain_screenshot() -> Frame {
    copy_screen(SRCCOPY)
}

fn copy_screen(operation: ROP_CODE) -> Frame {
    let (width, height) = screen_size();
    let info = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: -height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut bits = ptr::null_mut::<c_void>();
    // SAFETY: the bitmap holds `width * height` 32-bit pixels at `bits` until it is deleted, after
    // they are copied out.
    let pixels = unsafe {
        let screen = GetDC(None);
        let memory = CreateCompatibleDC(Some(screen));
        let bitmap = CreateDIBSection(Some(memory), &info, DIB_RGB_COLORS, &mut bits, None, 0).unwrap();
        let replaced = SelectObject(memory, bitmap.into());
        let copied = BitBlt(memory, 0, 0, width, height, Some(screen), 0, 0, operation);
        let _ = GdiFlush();
        let pixels = std::slice::from_raw_parts(bits.cast::<u32>(), (width * height) as usize).to_vec();
        SelectObject(memory, replaced);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(memory);
        ReleaseDC(None, screen);
        copied.unwrap();
        pixels
    };
    Frame::new(width as u32, height as u32, pixels.into_iter().map(Rgb::from_xrgb).collect()).unwrap()
}

/// Clicks the left button at a screen pixel, as a mouse would.
pub fn click((x, y): (i32, i32)) {
    // SAFETY: takes its point by value.
    unsafe { SetCursorPos(x, y) }.unwrap();
    let button = |flags: MOUSE_EVENT_FLAGS| INPUT {
        r#type: INPUT_MOUSE,
        Anonymous: INPUT_0 { mi: MOUSEINPUT { dwFlags: flags, ..Default::default() } },
    };
    send(&[button(MOUSEEVENTF_LEFTDOWN), button(MOUSEEVENTF_LEFTUP)]);
}

/// Types a key, as a keyboard would, to whatever window has the focus.
pub fn press(key: u16) {
    let key = |flags: KEYBD_EVENT_FLAGS| INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 { ki: KEYBDINPUT { wVk: VIRTUAL_KEY(key), dwFlags: flags, ..Default::default() } },
    };
    send(&[key(KEYBD_EVENT_FLAGS(0)), key(KEYEVENTF_KEYUP)]);
}

fn send(inputs: &[INPUT]) {
    // SAFETY: every element is a complete `INPUT` of the size passed.
    let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
    assert_eq!(sent as usize, inputs.len(), "Windows refused synthetic input");
}
