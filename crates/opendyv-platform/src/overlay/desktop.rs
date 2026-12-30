use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[cfg(any(target_os = "linux", target_os = "windows"))]
use super::raster::{Rect, Sheet, coalesce_tile_mask, mark_rect_tiles};
use super::{OverlayArea, OverlayState};
use crate::display::{DisplayInfo, PictureSize};
use crate::window_tracking::WindowId;

pub use screen::{
    MIN_SCREEN_DRAG, SELECT_TIMEOUT, SELECTING_LABEL, ScreenSelector, Selection, ZoneBorder, probe_screen_mask_tools,
    screen_selection,
};

#[cfg_attr(
    not(target_os = "linux"),
    allow(dead_code, unused_imports, reason = "the tools are only drawn on Linux so far")
)]
mod screen;
#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "windows")]
mod windows;
#[cfg(target_os = "linux")]
mod x11;
#[cfg(target_os = "linux")]
mod xwayland;

#[cfg(any(target_os = "linux", target_os = "windows"))]
const TICK: Duration = Duration::from_millis(33);
#[cfg(any(target_os = "linux", target_os = "windows"))]
const RETRY_TICK: Duration = Duration::from_millis(4);
/// Captures can lag the compositor, so the capturer paints again only once no frame can still show
/// the closed window.
const HIDE_GRACE: Duration = Duration::from_millis(250);
const START_TIMEOUT: Duration = Duration::from_secs(3);
const STOP_TIMEOUT: Duration = Duration::from_secs(1);
const PROBE_TIMEOUT: Duration = Duration::from_millis(750);
#[cfg(not(any(target_os = "linux", target_os = "windows")))]
const NOT_HERE: &str = "desktop annotations are only drawn on Linux and Windows so far";
#[cfg(target_os = "linux")]
const NO_DESKTOP: &str = "no X11 or Wayland desktop to draw on";
const NO_THREAD: &str = "cannot start the overlay thread";
const NO_ANSWER: &str = "the display server did not answer in time";

/// Whether `DesktopOverlay::start` can show annotations on this desktop, or `Unknown` when the
/// display server did not answer well enough to tell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum AnnotationCapability {
    Available { backend: String },
    Unavailable { reason: String },
    Unknown { reason: String },
}

/// Asks the display server what `DesktopOverlay::start` needs to draw over `display`, without
/// opening, mapping or drawing a window.
pub fn probe_desktop_annotations(display: Option<&DisplayInfo>) -> AnnotationCapability {
    probe(display, Instant::now() + PROBE_TIMEOUT)
}

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn probe(_: Option<&DisplayInfo>, _: Instant) -> AnnotationCapability {
    AnnotationCapability::Unavailable { reason: NOT_HERE.into() }
}

#[cfg(target_os = "windows")]
fn probe(_: Option<&DisplayInfo>, _: Instant) -> AnnotationCapability {
    windows::capability()
}

#[cfg(target_os = "linux")]
fn probe(display: Option<&DisplayInfo>, deadline: Instant) -> AnnotationCapability {
    match crate::detect_display_server() {
        crate::DisplayServer::X11 => x11::capability(deadline),
        crate::DisplayServer::Wayland => {
            match wayland::capability(crate::display::advertised_wayland_interfaces(deadline)) {
                AnnotationCapability::Unavailable { reason } if reason == wayland::NO_LAYER_SHELL => {
                    xwayland::capability(&reason, display, deadline)
                }
                capability => capability,
            }
        }
        _ => AnnotationCapability::Unavailable { reason: NO_DESKTOP.into() },
    }
}

#[cfg(not(target_os = "linux"))]
fn probe_screen(_: Option<&DisplayInfo>, _: Instant) -> AnnotationCapability {
    AnnotationCapability::Unavailable { reason: screen::NOT_LINUX.into() }
}

#[cfg(target_os = "linux")]
fn probe_screen(display: Option<&DisplayInfo>, deadline: Instant) -> AnnotationCapability {
    match crate::detect_display_server() {
        crate::DisplayServer::X11 => x11::capability(deadline),
        crate::DisplayServer::Wayland => {
            wayland::screen_capability(crate::display::advertised_wayland_interfaces(deadline))
        }
        _ => probe(display, deadline),
    }
}

/// Failures keep only a fixed reason: connection errors can quote `$DISPLAY` or other environment text.
#[cfg(target_os = "linux")]
fn unknown(reason: &str) -> AnnotationCapability {
    AnnotationCapability::Unknown { reason: reason.into() }
}

/// What a capturer needs to know about the desktop overlay window.
#[derive(Clone)]
pub struct OverlayLink(Arc<Link>);

struct Link {
    showing: AtomicBool,
    hidden: Mutex<Option<Instant>>,
    picture: AtomicU64,
    area: Mutex<Option<OverlayArea>>,
    shown_until: Mutex<Option<Instant>>,
    window: AtomicU64,
    overlay: Option<Arc<OverlayState>>,
}

impl OverlayLink {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn new(picture: PictureSize) -> Self {
        Self::new_with_overlay(picture, None)
    }

    fn new_with_overlay(picture: PictureSize, overlay: Option<Arc<OverlayState>>) -> Self {
        let link = Self(Arc::new(Link {
            showing: AtomicBool::new(false),
            hidden: Mutex::new(None),
            picture: AtomicU64::new(0),
            area: Mutex::new(None),
            shown_until: Mutex::new(None),
            window: AtomicU64::new(0),
            overlay,
        }));
        link.set_picture(picture);
        link
    }

    /// `true` while the window is on screen and draws the annotations itself, so a capture of
    /// its display already holds them. A hidden window stops counting `HIDE_GRACE` after it hid,
    /// however long the overlay thread then waits on its server.
    pub fn shows_annotations(&self) -> bool {
        let hidden = *self.0.hidden.lock().unwrap_or_else(|e| e.into_inner());
        self.0.showing.load(Ordering::Acquire) && hidden.is_none_or(|since| since.elapsed() < HIDE_GRACE)
    }

    /// Whether a capture has to hold the window for the drawings or the notice to reach the video.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    pub(crate) fn needs_capture(&self) -> bool {
        self.shows_annotations()
            && self.0.overlay.as_ref().is_some_and(|overlay| {
                overlay.notice().is_some() || overlay.has_drawings() && self.area() != Some(OverlayArea::NOWHERE)
            })
    }

    /// Sets the picture whose pixels drawing coordinates address.
    pub fn set_picture(&self, picture: PictureSize) {
        let packed = u64::from(picture.width) << 32 | u64::from(picture.height);
        if self.0.picture.swap(packed, Ordering::AcqRel) != packed
            && let Some(overlay) = &self.0.overlay
        {
            overlay.notify();
        }
    }

    /// Sets where on the display the picture lies, such as the rectangle an App Lens streams, or
    /// `None` for the whole display.
    pub(crate) fn set_area(&self, area: Option<OverlayArea>) {
        let changed = {
            let mut slot = self.0.area.lock().unwrap_or_else(|e| e.into_inner());
            if *slot != area {
                *slot = area;
                true
            } else {
                false
            }
        };
        if changed && let Some(overlay) = &self.0.overlay {
            overlay.notify();
        }
    }

    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    pub(crate) fn area(&self) -> Option<OverlayArea> {
        *self.0.area.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    pub(crate) fn picture(&self) -> (usize, usize) {
        let packed = self.0.picture.load(Ordering::Acquire);
        ((packed >> 32) as usize, (packed & u64::from(u32::MAX)) as usize)
    }

    /// The X11 or Win32 window the overlay draws in while it is open, which window trackers list
    /// like any other window. An App Lens leaves it out of what it masks: its pixels are the annotations.
    pub(crate) fn window(&self) -> Option<WindowId> {
        Some(self.0.window.load(Ordering::Acquire)).filter(|&id| id != 0).map(WindowId)
    }

    #[cfg_attr(not(any(target_os = "linux", target_os = "windows", test)), allow(dead_code))]
    pub(crate) fn set_window(&self, window: Option<u64>) {
        self.0.window.store(window.unwrap_or(0), Ordering::Release);
    }

    pub(crate) fn show(&self, showing: bool) {
        *self.0.hidden.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.0.showing.store(showing, Ordering::Release);
    }

    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    fn hide(&self, since: Instant) {
        *self.0.hidden.lock().unwrap_or_else(|e| e.into_inner()) = Some(since);
    }

    /// Set once the window has closed: the last moment it was known to be up with drawings on
    /// the screen. A frame the source delivered by then can still show them.
    pub(crate) fn shown_until(&self) -> Option<Instant> {
        *self.0.shown_until.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg_attr(not(any(target_os = "linux", target_os = "windows")), allow(dead_code))]
    pub(crate) fn closed(&self, shown_until: Instant) {
        *self.0.shown_until.lock().unwrap_or_else(|e| e.into_inner()) = Some(shown_until);
    }
}

/// A transparent, click-through window over one display that draws the annotations in
/// `OverlayState`. It never takes focus or input.
pub struct DesktopOverlay {
    link: OverlayLink,
    backend: &'static str,
    overlay: Arc<OverlayState>,
    stop: Arc<AtomicBool>,
    finished: mpsc::Receiver<()>,
}

impl DesktopOverlay {
    /// Opens the window over `display`, or says why this desktop cannot show one. Once open, the
    /// window calls `lost` if it closes before the overlay is dropped, by when the capturer draws
    /// the annotations into the video again. Every reason is a fixed string, because display server
    /// errors can quote `$DISPLAY` or other environment text.
    pub fn start(
        display: &DisplayInfo,
        overlay: Arc<OverlayState>,
        lost: impl FnOnce(&'static str) + Send + 'static,
    ) -> Result<Self, &'static str> {
        let link = OverlayLink::new_with_overlay(
            PictureSize { width: display.width, height: display.height },
            Some(Arc::clone(&overlay)),
        );
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = Arc::clone(&stop);
        let (ready_tx, ready) = mpsc::sync_channel(1);
        let (done, finished) = mpsc::sync_channel(1);
        let shared = link.clone();
        let thread_overlay = Arc::clone(&overlay);
        let display = display.clone();
        thread::Builder::new()
            .name("opendyv-overlay".into())
            .spawn(move || {
                let closed = run(&display, thread_overlay, &shared, &stopped, &ready_tx);
                shared.show(false);
                if let Some(reason) = closed {
                    lost(reason);
                }
                let _ = done.send(());
            })
            .map_err(|_| NO_THREAD)?;
        let started = ready.recv_timeout(START_TIMEOUT);
        let backend = match started {
            Ok(Ok(backend)) => backend,
            Ok(Err(reason)) => return Err(reason),
            Err(_) => {
                stop.store(true, Ordering::Release);
                overlay.notify();
                return Err(NO_ANSWER);
            }
        };
        Ok(Self { link, backend, overlay, stop, finished })
    }

    pub fn backend(&self) -> &'static str {
        self.backend
    }

    pub fn link(&self) -> OverlayLink {
        self.link.clone()
    }
}

impl Drop for DesktopOverlay {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.overlay.notify();
        if self.finished.recv_timeout(STOP_TIMEOUT).is_err() {
            tracing::warn!("Desktop overlay window did not close in time");
        }
    }
}

type Ready = mpsc::SyncSender<Result<&'static str, &'static str>>;

#[cfg(not(any(target_os = "linux", target_os = "windows")))]
fn run(_: &DisplayInfo, _: Arc<OverlayState>, _: &OverlayLink, _: &AtomicBool, ready: &Ready) -> Option<&'static str> {
    let _ = ready.send(Err(NOT_HERE));
    None
}

#[cfg(any(target_os = "linux", target_os = "windows"))]
trait Surface {
    fn size(&self) -> (usize, usize);
    /// Whether the window is on screen; drawings it holds while hidden are not shown.
    fn visible(&self) -> bool {
        true
    }
    /// The id window trackers list the surface under, for an X11 or Win32 window.
    fn window_id(&self) -> Option<u64> {
        None
    }
    /// Handles pending events; returns `true` when the window must be drawn again in full.
    fn pump(&mut self) -> Result<bool, &'static str>;
    /// Shows `sheet`, whose `dirty` areas changed; returns `false` to be asked again later.
    fn present(&mut self, sheet: &Sheet, dirty: &[Rect]) -> Result<bool, &'static str>;
    /// Window pixels per display point.
    #[cfg(target_os = "linux")]
    fn scale(&self) -> f64 {
        1.0
    }
    /// The pointer and keyboard input received since the last call, for a window that takes it.
    #[cfg(target_os = "linux")]
    fn take_input(&mut self) -> Vec<screen::Pointer> {
        Vec::new()
    }
}

#[cfg(target_os = "linux")]
const NO_DISPLAYS: &str = "cannot read the displays to draw on";
#[cfg(any(target_os = "linux", target_os = "windows"))]
const DISPLAY_MOVED: &str = "the display to draw on is gone or has moved";

/// Whether `now` is `display` where it was: the tools' screen guards name the display, so they
/// must not open over another one or at an old position.
#[cfg(target_os = "linux")]
fn same_place(now: &DisplayInfo, display: &DisplayInfo) -> bool {
    (&now.name, now.x, now.y, now.width, now.height)
        == (&display.name, display.x, display.y, display.width, display.height)
}

/// Opens a window for the on-screen mask tools over `display`, taking the pointer and keyboard
/// when `interactive`. Only an X11 window or a wlr-layer-shell surface will do: XWayland on GNOME
/// cannot take input above every window, so there is no fallback.
#[cfg(target_os = "linux")]
fn open_screen(display: &DisplayInfo, interactive: bool) -> Result<Box<dyn Surface>, &'static str> {
    let displays = crate::display::list_displays().map_err(|_| NO_DISPLAYS)?;
    if !displays.iter().any(|now| same_place(now, display)) {
        return Err(DISPLAY_MOVED);
    }
    match crate::detect_display_server() {
        crate::DisplayServer::X11 => Ok(Box::new(x11::X11Surface::open_as(display, interactive)?)),
        crate::DisplayServer::Wayland => match wayland::LayerSurface::open_as(display, interactive)? {
            Some(surface) => Ok(Box::new(surface)),
            None => Err(wayland::NO_LAYER_SHELL),
        },
        _ => Err(NO_DESKTOP),
    }
}

#[cfg(target_os = "linux")]
fn open(display: &DisplayInfo) -> Result<(Box<dyn Surface>, &'static str), &'static str> {
    match crate::detect_display_server() {
        crate::DisplayServer::X11 => Ok((Box::new(x11::X11Surface::open(display)?), x11::BACKEND)),
        crate::DisplayServer::Wayland => match wayland::LayerSurface::open(display)? {
            Some(surface) => Ok((Box::new(surface), wayland::BACKEND)),
            None => {
                Ok((Box::new(xwayland::XwaylandSurface::open(display, wayland::NO_LAYER_SHELL)?), xwayland::BACKEND))
            }
        },
        _ => Err(NO_DESKTOP),
    }
}

#[cfg(target_os = "windows")]
fn open(display: &DisplayInfo) -> Result<(Box<dyn Surface>, &'static str), &'static str> {
    Ok((Box::new(windows::LayeredWindow::open(display)?), windows::BACKEND))
}

/// Shows the window until `stop`, and returns why it closed when that came first.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn run(
    display: &DisplayInfo,
    overlay: Arc<OverlayState>,
    link: &OverlayLink,
    stop: &AtomicBool,
    ready: &Ready,
) -> Option<&'static str> {
    let (mut surface, backend) = match open(display) {
        Ok(opened) => opened,
        Err(reason) => {
            let _ = ready.send(Err(reason));
            return None;
        }
    };
    link.set_window(surface.window_id());
    if ready.send(Ok(backend)).is_err() {
        link.set_window(None);
        return None;
    }
    let mut sheet = Sheet::new(Arc::clone(&overlay));
    let mut shown = None;
    let outcome = show(backend, surface.as_mut(), &mut sheet, &overlay, link, stop, &mut shown);
    link.set_window(None);
    drop(surface);
    let reason = outcome.err()?;
    if let Some(until) = shown {
        link.closed(until);
    }
    thread::sleep(HIDE_GRACE);
    Some(reason)
}

/// Keeps the window in step with the annotations until `stop`. `shown` follows the last moment
/// the window was known to be up while it showed drawings; the window may have gone at any time
/// after that. Showing an empty sheet clears it, since a frame from before then holds no drawing
/// the capturer would paint again. While the window is hidden, the capturer paints the drawings
/// as it does after a close.
#[cfg(any(target_os = "linux", target_os = "windows"))]
fn show(
    backend: &'static str,
    surface: &mut dyn Surface,
    sheet: &mut Sheet,
    overlay: &OverlayState,
    link: &OverlayLink,
    stop: &AtomicBool,
    shown: &mut Option<Instant>,
) -> Result<(), &'static str> {
    let mut pending: Vec<Rect> = Vec::new();
    let mut pending_full = false;
    let mut held = false;
    let mut hidden = false;
    let mut presented_revision = 0u64;
    loop {
        let checked = Instant::now();
        let repaint = surface.pump()?;
        let seen = overlay.wake_seq();
        let (width, height) = surface.size();
        let raster_start = Instant::now();
        let changed = sheet.update_within(width, height, link.picture(), link.area());
        let raster_ms = raster_start.elapsed().as_millis() as u64;
        if repaint && width > 0 && height > 0 {
            pending.clear();
            pending.push(Rect { x: 0, y: 0, width, height });
            pending_full = true;
        } else if !changed.is_empty() && !pending_full {
            if pending.is_empty() {
                pending = changed;
            } else {
                pending.extend(changed);
                let (tiles_x, tiles_y) = sheet.tile_grid();
                if tiles_x > 0 && tiles_y > 0 {
                    let mut mask = vec![false; tiles_x * tiles_y];
                    for &rect in &pending {
                        mark_rect_tiles(&mut mask, tiles_x, tiles_y, rect);
                    }
                    pending = coalesce_tile_mask(&mask, tiles_x, tiles_y, width, height);
                }
            }
        }
        if !pending.is_empty() {
            let present_start = Instant::now();
            if surface.present(sheet, &pending)? {
                let present_ms = present_start.elapsed().as_millis() as u64;
                let revision = sheet.revision();
                if revision > presented_revision {
                    presented_revision = revision;
                    let revision_to_present_ms = sheet.updated_at().map(|at| at.elapsed().as_millis() as u64);
                    let dirty_pixels: usize = pending.iter().map(|r| r.width * r.height).sum();
                    tracing::debug!(
                        target: "opendyv_platform::overlay",
                        event = "overlay_presented",
                        backend,
                        revision,
                        revision_to_present_ms,
                        raster_ms,
                        present_ms,
                        dirty_rects = pending.len(),
                        dirty_pixels,
                        "Presented desktop overlay revision (local surface submission; compositor scanout follows)"
                    );
                }
                pending.clear();
                pending_full = false;
                held = sheet.has_drawings();
                if !held {
                    *shown = None;
                }
                link.show(true);
            }
        }
        if surface.visible() {
            hidden = false;
            if held {
                *shown = Some(checked);
            }
        } else if !hidden {
            hidden = true;
            if let Some(until) = *shown {
                link.closed(until);
            }
            link.hide(Instant::now());
        }
        let wait = if pending.is_empty() { TICK } else { RETRY_TICK };
        if overlay.wait_for_change(seen, wait, stop) {
            return Ok(());
        }
    }
}

#[cfg(test)]
#[cfg(target_os = "linux")]
fn union(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect { x, y, width: (a.x + a.width).max(b.x + b.width) - x, height: (a.y + a.height).max(b.y + b.height) - y }
}

#[cfg(test)]
#[cfg(target_os = "linux")]
fn intersection(a: Rect, b: Rect) -> Option<Rect> {
    let (x, y) = (a.x.max(b.x), a.y.max(b.y));
    let (right, bottom) = ((a.x + a.width).min(b.x + b.width), (a.y + a.height).min(b.y + b.height));
    (x < right && y < bottom).then(|| Rect { x, y, width: right - x, height: bottom - y })
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use super::*;

    #[test]
    fn mask_tools_open_only_over_the_display_where_it_was() {
        let display = DisplayInfo {
            id: 1,
            name: "DP-1".into(),
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
            scale_factor: 1.0,
            is_primary: true,
        };
        assert!(same_place(&DisplayInfo { id: 7, is_primary: false, ..display.clone() }, &display));
        assert!(!same_place(&DisplayInfo { name: "eDP-1".into(), ..display.clone() }, &display));
        assert!(!same_place(&DisplayInfo { x: 1920, ..display.clone() }, &display));
        assert!(!same_place(&DisplayInfo { width: 1280, ..display.clone() }, &display));
    }

    #[test]
    fn links_report_the_picture_and_window_state() {
        let link = OverlayLink::new(PictureSize { width: 1920, height: 1080 });
        assert_eq!(link.picture(), (1920, 1080));
        assert!(!link.shows_annotations());
        link.set_picture(PictureSize { width: 1280, height: 720 });
        link.show(true);
        assert_eq!(link.picture(), (1280, 720));
        assert!(link.clone().shows_annotations());
    }

    #[test]
    fn a_capture_has_to_hold_the_window_only_while_it_shows_something() {
        use opendyv_protocol::{CommandBody, CommandKind, CommandPoint};

        let overlay = Arc::new(OverlayState::new());
        let picture = PictureSize { width: 64, height: 36 };
        let link = OverlayLink::new_with_overlay(picture, Some(Arc::clone(&overlay)));
        link.show(true);
        assert!(!link.needs_capture(), "an empty window");

        let mut fill = CommandBody::empty(CommandKind::Fill);
        fill.from = Some(CommandPoint { x: 0.25, y: 0.25 });
        fill.to = Some(CommandPoint { x: 0.75, y: 0.75 });
        overlay.apply_command(&fill);
        assert!(link.needs_capture(), "a drawing");
        link.set_area(Some(OverlayArea::NOWHERE));
        assert!(!link.needs_capture(), "a drawing a paused lens hides");
        overlay.set_notice(Some(crate::overlay::OverlayNotice { title: "new".into(), detail: "version".into() }));
        assert!(link.needs_capture(), "the notice, which a paused lens leaves up");
        link.show(false);
        assert!(!link.needs_capture(), "no window");
    }

    struct Flaky {
        pumps: usize,
        presents: Result<bool, &'static str>,
        clears: Option<Arc<OverlayState>>,
        hides: bool,
    }

    impl Surface for Flaky {
        fn size(&self) -> (usize, usize) {
            (64, 36)
        }

        fn visible(&self) -> bool {
            !self.hides || self.pumps < 2
        }

        fn pump(&mut self) -> Result<bool, &'static str> {
            self.pumps += 1;
            if self.pumps == 2
                && let Some(overlay) = &self.clears
            {
                overlay.apply_command(&opendyv_protocol::CommandBody::empty(
                    opendyv_protocol::CommandKind::ClearAnnotations,
                ));
            }
            if self.pumps == 3 { Err("gone") } else { Ok(false) }
        }

        fn present(&mut self, _: &Sheet, _: &[Rect]) -> Result<bool, &'static str> {
            self.presents
        }
    }

    fn shown_until(drawings: bool, presents: Result<bool, &'static str>, cleared: bool) -> (Instant, Option<Instant>) {
        shown_until_hiding(drawings, presents, cleared, false)
    }

    fn shown_until_hiding(
        drawings: bool,
        presents: Result<bool, &'static str>,
        cleared: bool,
        hides: bool,
    ) -> (Instant, Option<Instant>) {
        shown_until_with(Arc::new(OverlayState::new()), drawings, presents, cleared, hides)
    }

    fn shown_until_with(
        overlay: Arc<OverlayState>,
        drawings: bool,
        presents: Result<bool, &'static str>,
        cleared: bool,
        hides: bool,
    ) -> (Instant, Option<Instant>) {
        use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, CommandStyle};

        if drawings {
            let mut fill = CommandBody::empty(CommandKind::Fill);
            fill.from = Some(CommandPoint { x: 0.25, y: 0.25 });
            fill.to = Some(CommandPoint { x: 0.75, y: 0.75 });
            fill.style = Some(CommandStyle { color: Some("#0000ff".into()), ..Default::default() });
            overlay.apply_command(&fill);
        }
        let link = OverlayLink::new(PictureSize { width: 64, height: 36 });
        let stop = AtomicBool::new(false);
        let mut shown = None;
        let started = Instant::now();
        let mut surface = Flaky { pumps: 0, presents, clears: cleared.then(|| Arc::clone(&overlay)), hides };
        assert!(
            show("test", &mut surface, &mut Sheet::new(Arc::clone(&overlay)), &overlay, &link, &stop, &mut shown)
                .is_err()
        );
        (started, shown)
    }

    #[test]
    fn closed_windows_report_when_they_were_last_seen_with_drawings() {
        let (started, shown) = shown_until(true, Ok(true), false);
        let until = shown.expect("the window showed drawings");
        assert!(until - started >= TICK, "not the last time the window was seen: {:?}", until - started);
        assert_eq!(shown_until(false, Ok(true), false).1, None, "an empty window covered nothing");
        assert_eq!(shown_until(true, Ok(false), false).1, None, "the drawings never reached the screen");
        assert_eq!(shown_until(true, Err("lost"), false).1, None, "the drawings never reached the screen");
        assert_eq!(shown_until(true, Ok(true), true).1, None, "the window showed the drawings cleared");
        let (started, hidden) = shown_until_hiding(true, Ok(true), false, true);
        let until = hidden.expect("the window showed drawings before it hid");
        assert!(until - started < TICK, "a hidden window counted as showing drawings: {:?}", until - started);
    }

    #[test]
    fn a_notice_alone_is_never_handed_back_to_the_capturer() {
        let noticed = || {
            let overlay = Arc::new(OverlayState::new());
            overlay.set_notice(Some(crate::overlay::OverlayNotice { title: "title".into(), detail: "detail".into() }));
            overlay
        };
        assert_eq!(shown_until_with(noticed(), false, Ok(true), false, false).1, None);
        assert_eq!(shown_until_with(noticed(), true, Ok(true), true, false).1, None);
        assert!(shown_until_with(noticed(), true, Ok(true), false, false).1.is_some());
    }

    struct Hiding {
        link: OverlayLink,
        pumps: usize,
        hid: Option<Instant>,
        back: bool,
        while_hidden: Option<(bool, Option<Instant>)>,
    }

    impl Surface for Hiding {
        fn size(&self) -> (usize, usize) {
            (64, 36)
        }

        fn visible(&self) -> bool {
            self.hid.is_none() || self.back
        }

        fn pump(&mut self) -> Result<bool, &'static str> {
            self.pumps += 1;
            if self.back {
                return Err("gone");
            }
            match self.hid {
                None if self.pumps == 2 => self.hid = Some(Instant::now()),
                Some(_) => {
                    thread::sleep(HIDE_GRACE + TICK);
                    self.while_hidden = Some((self.link.shows_annotations(), self.link.shown_until()));
                    self.back = true;
                    return Ok(true);
                }
                _ => {}
            }
            Ok(false)
        }

        fn present(&mut self, _: &Sheet, _: &[Rect]) -> Result<bool, &'static str> {
            Ok(self.visible())
        }
    }

    #[test]
    fn hidden_windows_hand_the_drawings_back_to_the_capturer_while_the_thread_stalls() {
        use opendyv_protocol::{CommandBody, CommandKind, CommandPoint};

        let overlay = Arc::new(OverlayState::new());
        let mut fill = CommandBody::empty(CommandKind::Fill);
        fill.from = Some(CommandPoint { x: 0.25, y: 0.25 });
        fill.to = Some(CommandPoint { x: 0.75, y: 0.75 });
        overlay.apply_command(&fill);
        let link = OverlayLink::new(PictureSize { width: 64, height: 36 });
        let stop = AtomicBool::new(false);
        let mut surface = Hiding { link: link.clone(), pumps: 0, hid: None, back: false, while_hidden: None };
        let mut shown = None;
        assert!(
            show("test", &mut surface, &mut Sheet::new(Arc::clone(&overlay)), &overlay, &link, &stop, &mut shown)
                .is_err()
        );
        let hid = surface.hid.expect("the window hid");
        let (showing, until) = surface.while_hidden.expect("the window came back");
        assert!(!showing, "the capturer left the drawings out while the window was hidden");
        assert!(until.is_some_and(|until| until < hid), "frames from before the window hid can hold the drawings");
        assert!(link.shows_annotations(), "the window shows the drawings again once it is back");
    }

    #[test]
    fn desktop_switch_pause_keeps_overlay_alive_and_repaints_on_return() {
        use opendyv_protocol::{CommandBody, CommandKind, CommandPoint};

        struct PausingSurface {
            desktop: crate::desktop::SessionDesktop,
            switched: Arc<AtomicBool>,
            shown: bool,
            desktop_paused: bool,
            pumps: usize,
            presents: usize,
            stop: Arc<AtomicBool>,
        }

        impl Surface for PausingSurface {
            fn size(&self) -> (usize, usize) {
                (64, 36)
            }

            fn visible(&self) -> bool {
                self.shown
            }

            fn pump(&mut self) -> Result<bool, &'static str> {
                self.pumps += 1;
                if self.pumps == 2 {
                    self.switched.store(true, Ordering::Release);
                } else if self.pumps == 4 {
                    self.switched.store(false, Ordering::Release);
                } else if self.pumps >= 6 {
                    self.stop.store(true, Ordering::Release);
                }
                if self.desktop.is_paused() {
                    self.shown = false;
                    self.desktop_paused = true;
                    return Ok(false);
                }
                let resumed = std::mem::take(&mut self.desktop_paused);
                let appeared = !self.shown || resumed;
                self.shown = true;
                Ok(appeared)
            }

            fn present(&mut self, _: &Sheet, _: &[Rect]) -> Result<bool, &'static str> {
                if self.desktop.is_paused() || !self.shown {
                    return Ok(false);
                }
                self.presents += 1;
                Ok(true)
            }
        }

        let switched = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&switched);
        let desktop = crate::desktop::SessionDesktop::with_probe(move || {
            if flag.load(Ordering::Acquire) {
                crate::desktop::DesktopAccess::SwitchedAway
            } else {
                crate::desktop::DesktopAccess::Active
            }
        });
        let overlay = Arc::new(OverlayState::new());
        let mut fill = CommandBody::empty(CommandKind::Fill);
        fill.from = Some(CommandPoint { x: 0.25, y: 0.25 });
        fill.to = Some(CommandPoint { x: 0.75, y: 0.75 });
        overlay.apply_command(&fill);
        let link = OverlayLink::new(PictureSize { width: 64, height: 36 });
        let stop = Arc::new(AtomicBool::new(false));
        let mut surface = PausingSurface {
            desktop,
            switched,
            shown: true,
            desktop_paused: false,
            pumps: 0,
            presents: 0,
            stop: Arc::clone(&stop),
        };
        let mut shown = None;
        let outcome =
            show("test", &mut surface, &mut Sheet::new(Arc::clone(&overlay)), &overlay, &link, &stop, &mut shown);
        assert_eq!(outcome, Ok(()), "desktop switch pause must not close or lose the overlay surface");
        assert!(surface.presents >= 2, "overlay must present initially and repaint in full after desktop return");
        assert!(link.shows_annotations(), "overlay link must report active again after desktop return");
    }

    #[test]
    fn dirty_areas_merge() {
        let a = Rect { x: 10, y: 20, width: 5, height: 5 };
        let b = Rect { x: 0, y: 22, width: 4, height: 10 };
        assert_eq!(union(a, b), Rect { x: 0, y: 20, width: 15, height: 12 });
        assert_eq!(intersection(a, b), None);
        assert_eq!(
            intersection(a, Rect { x: 12, y: 0, width: 100, height: 22 }),
            Some(Rect { x: 12, y: 20, width: 3, height: 2 })
        );
    }

    #[derive(Clone, Default)]
    struct LogSink(Arc<Mutex<Vec<u8>>>);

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

    type RecordedPresents = Arc<Mutex<Vec<(Instant, Vec<Rect>)>>>;

    struct RecordingSurface {
        size: (usize, usize),
        defer_first: bool,
        presents: RecordedPresents,
    }

    impl Surface for RecordingSurface {
        fn size(&self) -> (usize, usize) {
            self.size
        }

        fn pump(&mut self) -> Result<bool, &'static str> {
            Ok(false)
        }

        fn present(&mut self, _: &Sheet, dirty: &[Rect]) -> Result<bool, &'static str> {
            if self.defer_first {
                self.defer_first = false;
                return Ok(false);
            }
            self.presents.lock().unwrap().push((Instant::now(), dirty.to_vec()));
            Ok(true)
        }
    }

    #[test]
    fn show_wakes_promptly_on_overlay_change_and_logs_privacy_safe_metrics() {
        use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, InkCommand, InkGesture, InkTool};

        let overlay = Arc::new(OverlayState::new());
        let link = OverlayLink::new_with_overlay(PictureSize { width: 1280, height: 720 }, Some(Arc::clone(&overlay)));
        let stop = Arc::new(AtomicBool::new(false));
        let presents = Arc::new(Mutex::new(Vec::new()));
        let logs = LogSink::default();

        let overlay_bg = Arc::clone(&overlay);
        let link_bg = link.clone();
        let stop_bg = Arc::clone(&stop);
        let presents_bg = Arc::clone(&presents);
        let logs_bg = logs.clone();
        let handle = thread::spawn(move || {
            let subscriber = tracing_subscriber::fmt()
                .with_max_level(tracing::Level::DEBUG)
                .with_ansi(false)
                .without_time()
                .with_writer(logs_bg)
                .finish();
            tracing::subscriber::with_default(subscriber, || {
                let mut surface = RecordingSurface { size: (1280, 720), defer_first: false, presents: presents_bg };
                let mut sheet = Sheet::new(Arc::clone(&overlay_bg));
                let mut shown = None;
                let _ = show("test-backend", &mut surface, &mut sheet, &overlay_bg, &link_bg, &stop_bg, &mut shown);
            });
        });

        // Wait until the loop is parked in wait_for_change.
        thread::sleep(Duration::from_millis(20));
        presents.lock().unwrap().clear();

        let secret = "SECRET_ANNOTATION_TEXT_99123";
        let mut latencies = Vec::new();
        for i in 0..6 {
            thread::sleep(Duration::from_millis(11));
            let before = presents.lock().unwrap().len();
            let applied = Instant::now();
            let mut cmd = CommandBody::empty(CommandKind::Ink);
            cmd.ink = Some(InkCommand {
                tool: if i == 0 { InkTool::Text1 } else { InkTool::Pen },
                gesture: InkGesture::Stroke,
                color: Some("#0000ff".into()),
                size: Some(3.0),
                speed: None,
                points: if i == 0 {
                    vec![CommandPoint { x: 321.0, y: 456.0 }]
                } else {
                    vec![
                        CommandPoint { x: 100.0 + i as f64 * 25.0, y: 200.0 },
                        CommandPoint { x: 140.0 + i as f64 * 25.0, y: 200.0 },
                    ]
                },
                text: (i == 0).then(|| secret.into()),
            });
            overlay.apply_command(&cmd);

            let deadline = Instant::now() + Duration::from_secs(1);
            let presented_at = loop {
                let guard = presents.lock().unwrap();
                if guard.len() > before {
                    break guard[before].0;
                }
                drop(guard);
                assert!(Instant::now() < deadline, "timed out waiting for overlay present #{i}");
                thread::sleep(Duration::from_micros(200));
            };
            latencies.push(presented_at.saturating_duration_since(applied));
        }

        // Link picture change should also wake the thread immediately.
        let before = presents.lock().unwrap().len();
        let changed_at = Instant::now();
        link.set_picture(PictureSize { width: 640, height: 360 });
        let deadline = Instant::now() + Duration::from_secs(1);
        let picture_presented = loop {
            let guard = presents.lock().unwrap();
            if guard.len() > before {
                break guard[before].0;
            }
            drop(guard);
            assert!(Instant::now() < deadline, "timed out waiting for picture-change present");
            thread::sleep(Duration::from_micros(200));
        };
        latencies.push(picture_presented.saturating_duration_since(changed_at));

        stop.store(true, Ordering::Release);
        overlay.notify();
        handle.join().unwrap();

        latencies.sort();
        let median = latencies[latencies.len() / 2];
        assert!(
            median < TICK / 2,
            "overlay loop did not wake promptly on change: median={median:?}, all={latencies:?}"
        );

        let output = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(output.contains("overlay_presented"), "expected overlay_presented debug event, got: {output}");
        assert!(output.contains("local surface submission"), "log must distinguish local submission from scanout");
        assert!(!output.contains(secret), "overlay log must never leak annotation text");
        let sanitized: Vec<&str> = output
            .split_whitespace()
            .filter(|token| {
                !["revision_to_present_ms=", "raster_ms=", "present_ms=", "dirty_pixels="].iter().any(|prefix| {
                    token.strip_prefix(prefix).is_some_and(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
                })
            })
            .collect();
        let sanitized = sanitized.join(" ");
        assert!(
            !sanitized.contains("321") && !sanitized.contains("456"),
            "overlay log must never leak coordinates: {sanitized}"
        );
    }

    #[test]
    fn show_retries_deferred_present_within_retry_tick() {
        use opendyv_protocol::{CommandBody, CommandKind, CommandPoint};

        let overlay = Arc::new(OverlayState::new());
        let link = OverlayLink::new_with_overlay(PictureSize { width: 128, height: 72 }, Some(Arc::clone(&overlay)));
        let stop = Arc::new(AtomicBool::new(false));
        let presents = Arc::new(Mutex::new(Vec::new()));

        let mut fill = CommandBody::empty(CommandKind::Fill);
        fill.from = Some(CommandPoint { x: 0.25, y: 0.25 });
        fill.to = Some(CommandPoint { x: 0.75, y: 0.75 });
        overlay.apply_command(&fill);

        let overlay_bg = Arc::clone(&overlay);
        let link_bg = link.clone();
        let stop_bg = Arc::clone(&stop);
        let presents_bg = Arc::clone(&presents);
        let started = Instant::now();
        let handle = thread::spawn(move || {
            let mut surface = RecordingSurface { size: (128, 72), defer_first: true, presents: presents_bg };
            let mut sheet = Sheet::new(Arc::clone(&overlay_bg));
            let mut shown = None;
            let _ = show("test-retry", &mut surface, &mut sheet, &overlay_bg, &link_bg, &stop_bg, &mut shown);
        });

        let deadline = Instant::now() + Duration::from_secs(1);
        let presented_at = loop {
            let guard = presents.lock().unwrap();
            if !guard.is_empty() {
                break guard[0].0;
            }
            drop(guard);
            assert!(Instant::now() < deadline, "timed out waiting for deferred retry present");
            thread::sleep(Duration::from_micros(200));
        };
        stop.store(true, Ordering::Release);
        overlay.notify();
        handle.join().unwrap();

        let retry_elapsed = presented_at.saturating_duration_since(started);
        assert!(retry_elapsed < TICK, "deferred present waited for full TICK instead of RETRY_TICK: {retry_elapsed:?}");
    }
}
