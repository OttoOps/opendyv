use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

#[cfg(target_os = "linux")]
use super::raster::{Rect, Sheet};
use super::{OverlayArea, OverlayState};
use crate::display::{DisplayInfo, PictureSize};
use crate::window_tracking::WindowId;

#[cfg(target_os = "linux")]
mod wayland;
#[cfg(target_os = "linux")]
mod x11;
#[cfg(target_os = "linux")]
mod xwayland;

#[cfg(target_os = "linux")]
const TICK: Duration = Duration::from_millis(33);
/// Captures can lag the compositor, so the capturer paints again only once no frame can still show
/// the closed window.
const HIDE_GRACE: Duration = Duration::from_millis(250);
const START_TIMEOUT: Duration = Duration::from_secs(3);
const STOP_TIMEOUT: Duration = Duration::from_secs(1);
const PROBE_TIMEOUT: Duration = Duration::from_millis(750);
#[cfg(not(target_os = "linux"))]
const NOT_LINUX: &str = "desktop annotations are only drawn on Linux so far";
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

#[cfg(not(target_os = "linux"))]
fn probe(_: Option<&DisplayInfo>, _: Instant) -> AnnotationCapability {
    AnnotationCapability::Unavailable { reason: NOT_LINUX.into() }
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
}

impl OverlayLink {
    pub(crate) fn new(picture: PictureSize) -> Self {
        let link = Self(Arc::new(Link {
            showing: AtomicBool::new(false),
            hidden: Mutex::new(None),
            picture: AtomicU64::new(0),
            area: Mutex::new(None),
            shown_until: Mutex::new(None),
            window: AtomicU64::new(0),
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

    /// Sets the picture whose pixels drawing coordinates address.
    pub fn set_picture(&self, picture: PictureSize) {
        self.0.picture.store(u64::from(picture.width) << 32 | u64::from(picture.height), Ordering::Release);
    }

    /// Sets where on the display the picture lies, such as the rectangle an App Lens streams, or
    /// `None` for the whole display.
    pub(crate) fn set_area(&self, area: Option<OverlayArea>) {
        *self.0.area.lock().unwrap_or_else(|e| e.into_inner()) = area;
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn area(&self) -> Option<OverlayArea> {
        *self.0.area.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn picture(&self) -> (usize, usize) {
        let packed = self.0.picture.load(Ordering::Acquire);
        ((packed >> 32) as usize, (packed & u64::from(u32::MAX)) as usize)
    }

    /// The X11 window the overlay draws in while it is open, which window trackers list like any
    /// other window. An App Lens leaves it out of what it masks: its pixels are the annotations.
    pub(crate) fn window(&self) -> Option<WindowId> {
        Some(self.0.window.load(Ordering::Acquire)).filter(|&id| id != 0).map(WindowId)
    }

    #[cfg_attr(not(any(target_os = "linux", test)), allow(dead_code))]
    pub(crate) fn set_window(&self, window: Option<u32>) {
        self.0.window.store(window.map_or(0, u64::from), Ordering::Release);
    }

    pub(crate) fn show(&self, showing: bool) {
        *self.0.hidden.lock().unwrap_or_else(|e| e.into_inner()) = None;
        self.0.showing.store(showing, Ordering::Release);
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fn hide(&self, since: Instant) {
        *self.0.hidden.lock().unwrap_or_else(|e| e.into_inner()) = Some(since);
    }

    /// Set once the window has closed: the last moment it was known to be up with drawings on
    /// the screen. A frame the source delivered by then can still show them.
    pub(crate) fn shown_until(&self) -> Option<Instant> {
        *self.0.shown_until.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    pub(crate) fn closed(&self, shown_until: Instant) {
        *self.0.shown_until.lock().unwrap_or_else(|e| e.into_inner()) = Some(shown_until);
    }
}

/// A transparent, click-through window over one display that draws the annotations in
/// `OverlayState`. It never takes focus or input.
pub struct DesktopOverlay {
    link: OverlayLink,
    backend: &'static str,
    stop: mpsc::Sender<()>,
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
        let link = OverlayLink::new(PictureSize { width: display.width, height: display.height });
        let (stop, stopped) = mpsc::channel();
        let (ready_tx, ready) = mpsc::sync_channel(1);
        let (done, finished) = mpsc::sync_channel(1);
        let shared = link.clone();
        let display = display.clone();
        thread::Builder::new()
            .name("opendyv-overlay".into())
            .spawn(move || {
                let closed = run(&display, overlay, &shared, &stopped, &ready_tx);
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
                let _ = stop.send(());
                return Err(NO_ANSWER);
            }
        };
        Ok(Self { link, backend, stop, finished })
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
        let _ = self.stop.send(());
        if self.finished.recv_timeout(STOP_TIMEOUT).is_err() {
            tracing::warn!("Desktop overlay window did not close in time");
        }
    }
}

type Ready = mpsc::SyncSender<Result<&'static str, &'static str>>;

#[cfg(not(target_os = "linux"))]
fn run(
    _: &DisplayInfo,
    _: Arc<OverlayState>,
    _: &OverlayLink,
    _: &mpsc::Receiver<()>,
    ready: &Ready,
) -> Option<&'static str> {
    let _ = ready.send(Err(NOT_LINUX));
    None
}

#[cfg(target_os = "linux")]
trait Surface {
    fn size(&self) -> (usize, usize);
    /// Whether the window is on screen; drawings it holds while hidden are not shown.
    fn visible(&self) -> bool {
        true
    }
    /// The X11 window id, for a surface that is an X11 window.
    fn x11_window(&self) -> Option<u32> {
        None
    }
    /// Handles pending events; returns `true` when the window must be drawn again in full.
    fn pump(&mut self) -> Result<bool, &'static str>;
    /// Shows `sheet`, whose `dirty` area changed; returns `false` to be asked again later.
    fn present(&mut self, sheet: &Sheet, dirty: Rect) -> Result<bool, &'static str>;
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

/// Shows the window until `stop`, and returns why it closed when that came first.
#[cfg(target_os = "linux")]
fn run(
    display: &DisplayInfo,
    overlay: Arc<OverlayState>,
    link: &OverlayLink,
    stop: &mpsc::Receiver<()>,
    ready: &Ready,
) -> Option<&'static str> {
    let (mut surface, backend) = match open(display) {
        Ok(opened) => opened,
        Err(reason) => {
            let _ = ready.send(Err(reason));
            return None;
        }
    };
    if ready.send(Ok(backend)).is_err() {
        return None;
    }
    link.set_window(surface.x11_window());
    let mut sheet = Sheet::new(overlay);
    let mut shown = None;
    let outcome = show(surface.as_mut(), &mut sheet, link, stop, &mut shown);
    drop(surface);
    link.set_window(None);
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
#[cfg(target_os = "linux")]
fn show(
    surface: &mut dyn Surface,
    sheet: &mut Sheet,
    link: &OverlayLink,
    stop: &mpsc::Receiver<()>,
    shown: &mut Option<Instant>,
) -> Result<(), &'static str> {
    let mut pending: Option<Rect> = None;
    let mut held = false;
    let mut hidden = false;
    loop {
        let checked = Instant::now();
        let repaint = surface.pump()?;
        let (width, height) = surface.size();
        let changed = sheet.update_within(width, height, link.picture(), link.area());
        let whole = Rect { x: 0, y: 0, width, height };
        for area in [changed, repaint.then_some(whole)].into_iter().flatten() {
            pending = Some(pending.map_or(area, |old| union(old, area)));
        }
        if let Some(dirty) = pending
            && surface.present(sheet, dirty)?
        {
            pending = None;
            held = sheet.has_drawings();
            if !held {
                *shown = None;
            }
            link.show(true);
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
        match stop.recv_timeout(TICK) {
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            _ => return Ok(()),
        }
    }
}

#[cfg(target_os = "linux")]
fn union(a: Rect, b: Rect) -> Rect {
    let (x, y) = (a.x.min(b.x), a.y.min(b.y));
    Rect { x, y, width: (a.x + a.width).max(b.x + b.width) - x, height: (a.y + a.height).max(b.y + b.height) - y }
}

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
    fn links_report_the_picture_and_window_state() {
        let link = OverlayLink::new(PictureSize { width: 1920, height: 1080 });
        assert_eq!(link.picture(), (1920, 1080));
        assert!(!link.shows_annotations());
        link.set_picture(PictureSize { width: 1280, height: 720 });
        link.show(true);
        assert_eq!(link.picture(), (1280, 720));
        assert!(link.clone().shows_annotations());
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

        fn present(&mut self, _: &Sheet, _: Rect) -> Result<bool, &'static str> {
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
        let (_running, stop) = mpsc::channel();
        let mut shown = None;
        let started = Instant::now();
        let mut surface = Flaky { pumps: 0, presents, clears: cleared.then(|| Arc::clone(&overlay)), hides };
        assert!(show(&mut surface, &mut Sheet::new(overlay), &link, &stop, &mut shown).is_err());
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

        fn present(&mut self, _: &Sheet, _: Rect) -> Result<bool, &'static str> {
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
        let (_running, stop) = mpsc::channel();
        let mut surface = Hiding { link: link.clone(), pumps: 0, hid: None, back: false, while_hidden: None };
        let mut shown = None;
        assert!(show(&mut surface, &mut Sheet::new(overlay), &link, &stop, &mut shown).is_err());
        let hid = surface.hid.expect("the window hid");
        let (showing, until) = surface.while_hidden.expect("the window came back");
        assert!(!showing, "the capturer left the drawings out while the window was hidden");
        assert!(until.is_some_and(|until| until < hid), "frames from before the window hid can hold the drawings");
        assert!(link.shows_annotations(), "the window shows the drawings again once it is back");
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
}
