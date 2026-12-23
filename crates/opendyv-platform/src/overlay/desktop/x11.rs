use std::time::{Duration, Instant};

use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::ReplyError;
use x11rb::protocol::Event;
use x11rb::protocol::randr::{self, ConnectionExt as _, NotifyMask};
use x11rb::protocol::shape::{self, ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _,
    CreateGCAux, CreateWindowAux, EventMask, GrabMode, GrabStatus, ImageFormat, ImageOrder, MapState, PropMode, Screen,
    Setup, StackMode, VisualClass, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::super::raster::{TILE_SIZE, coalesce_tile_mask, mark_rect_tiles};
use super::screen::Pointer;
use super::{AnnotationCapability, Rect, Sheet, Surface};
use crate::display::x11::{DeadlineStream, connect_x11_to};
use crate::display::{DisplayInfo, OutputRect};

pub(super) const BACKEND: &str = "x11";
const NAME: &[u8] = b"opendyv annotations";
const NO_INPUT_SHAPES: &str = "the X server has no SHAPE 1.1 extension to let clicks through a window";
const NO_COMPOSITOR: &str =
    "the X11 desktop runs no compositing manager, so no see-through window can be drawn above it";
const NO_ARGB: &str = "the X server offers no 32-bit ARGB visual for a see-through window";
pub(super) const NO_SERVER: &str = "cannot reach the X server";
const NO_ANSWER: &str = "the X server did not answer the overlay checks";
const NO_SCREEN: &str = "the X server has no such screen";
const TOO_LARGE: &str = "the display does not fit X11 window coordinates";
const REFUSED: &str = "the X server refused an overlay window request";
const LOST: &str = "lost the connection to the X server";
const STOPPED: &str = "the X11 compositing manager stopped";
const NO_GRAB: &str = "another program holds the pointer or keyboard, so the selection cannot take them";
const SELECTOR_NAME: &[u8] = b"opendyv mask selector";
/// How long the selection window keeps asking for the pointer and keyboard while another client
/// holds them.
const GRAB_TIMEOUT: Duration = Duration::from_secs(1);
const ESCAPE: u32 = 0xff1b;
const LEFT_BUTTON: u8 = 1;
const RIGHT_BUTTON: u8 = 3;
/// The crosshair in the X core cursor font.
const CROSSHAIR: u16 = 34;
/// How long one round of requests may wait on the X server before the window gives up on it.
const IO_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) type X11Connection = RustConnection<DeadlineStream>;

pub(super) fn capability(deadline: Instant) -> AnnotationCapability {
    match crate::display::x11::connect_x11_with_deadline(deadline) {
        Ok((conn, screen_num, _)) => capability_on(&conn, screen_num),
        Err(_) => super::unknown(NO_SERVER),
    }
}

/// Reads only what `X11Surface::create` checks, and interns no atom, so the server is left as found.
fn capability_on(conn: &impl Connection, screen_num: usize) -> AnnotationCapability {
    match missing(conn, screen_num) {
        Ok(None) => AnnotationCapability::Available { backend: BACKEND.into() },
        Ok(Some(reason)) => AnnotationCapability::Unavailable { reason: reason.into() },
        Err(_) => super::unknown(NO_ANSWER),
    }
}

/// What the server lacks for the window, read without interning an atom.
pub(super) fn missing(conn: &impl Connection, screen_num: usize) -> Result<Option<&'static str>, &'static str> {
    if !has_input_shapes(conn)? {
        return Ok(Some(NO_INPUT_SHAPES));
    }
    let setup = conn.setup();
    let screen = setup.roots.get(screen_num).ok_or(NO_SCREEN)?;
    if compositing_manager(conn, screen_num, false)?.1.is_none() {
        return Ok(Some(NO_COMPOSITOR));
    }
    Ok(argb_visual(setup, screen).is_none().then_some(NO_ARGB))
}

fn has_input_shapes(conn: &impl RequestConnection) -> Result<bool, &'static str> {
    if conn.extension_information(shape::X11_EXTENSION_NAME).map_err(|_| NO_ANSWER)?.is_none() {
        return Ok(false);
    }
    match conn.shape_query_version().map_err(|_| NO_ANSWER)?.reply() {
        Ok(version) => Ok((version.major_version, version.minor_version) >= (1, 1)),
        Err(ReplyError::X11Error(_)) => Ok(false),
        Err(_) => Err(NO_ANSWER),
    }
}

pub(super) struct X11Surface {
    conn: X11Connection,
    screen_num: usize,
    window: u32,
    gc: u32,
    colormap: u32,
    manager: u32,
    compositing: u32,
    root: u32,
    origin: (i16, i16),
    size: (u16, u16),
    msb_pixels: bool,
    mapped: bool,
    outputs_changed: bool,
    /// Which `TILE_SIZE` x `TILE_SIZE` tiles of the window can hold drawn pixels. The server keeps
    /// the rest transparent, since it paints the window's transparent background wherever it clears
    /// it.
    painted_tiles: Vec<bool>,
    painted_grid: (usize, usize),
    scratch: Vec<u8>,
    /// For a window that takes input: the Escape key's keycode, and the input not yet taken.
    escape: Option<u8>,
    input: Option<Vec<Pointer>>,
    cursor: u32,
}

/// An X11 window's origin and size.
type Placement = ((i16, i16), (u16, u16));

fn window_area(area: OutputRect) -> Result<Placement, &'static str> {
    match (i16::try_from(area.x), i16::try_from(area.y), u16::try_from(area.width), u16::try_from(area.height)) {
        (Ok(x), Ok(y), Ok(width @ 1..), Ok(height @ 1..)) => Ok(((x, y), (width, height))),
        _ => Err(TOO_LARGE),
    }
}

/// Connects to the X server `name`, or `$DISPLAY`'s.
pub(super) fn connect(name: Option<&str>) -> Result<(X11Connection, usize), &'static str> {
    let (conn, screen_num, _) = connect_x11_to(name, Instant::now() + IO_TIMEOUT).map_err(|_| NO_SERVER)?;
    Ok((conn, screen_num))
}

/// Asks for RandR's screen, CRTC and output change events on `conn`'s root window, which
/// `X11Surface::take_outputs_changed` reports.
pub(super) fn watch_outputs(conn: &X11Connection, screen_num: usize) -> Result<(), &'static str> {
    conn.stream().set_deadline(Instant::now() + IO_TIMEOUT);
    let root = conn.setup().roots.get(screen_num).ok_or(NO_SCREEN)?.root;
    let watch = || -> Result<(), Box<dyn std::error::Error>> {
        conn.randr_query_version(1, 3)?.reply()?;
        let mask = NotifyMask::SCREEN_CHANGE | NotifyMask::CRTC_CHANGE | NotifyMask::OUTPUT_CHANGE;
        conn.randr_select_input(root, mask)?.check()?;
        Ok(())
    };
    watch().map_err(|_| REFUSED)
}

impl X11Surface {
    pub(super) fn open(display: &DisplayInfo) -> Result<Self, &'static str> {
        Self::open_as(display, false)
    }

    /// Opens the window over `display`; one that is `interactive` takes the pointer and keyboard.
    pub(super) fn open_as(display: &DisplayInfo, interactive: bool) -> Result<Self, &'static str> {
        let (conn, screen_num) = connect(None)?;
        Self::create_as(conn, screen_num, OutputRect::from(display), interactive)
    }

    /// Opens the window over `area` of the root window, mapped.
    pub(super) fn create(conn: X11Connection, screen_num: usize, area: OutputRect) -> Result<Self, &'static str> {
        Self::create_as(conn, screen_num, area, false)
    }

    fn create_as(
        conn: X11Connection,
        screen_num: usize,
        area: OutputRect,
        interactive: bool,
    ) -> Result<Self, &'static str> {
        conn.stream().set_deadline(Instant::now() + IO_TIMEOUT);
        if !has_input_shapes(&conn)? {
            return Err(NO_INPUT_SHAPES);
        }
        let setup = conn.setup();
        let screen = setup.roots.get(screen_num).ok_or(NO_SCREEN)?.clone();
        let ((x, y), (width, height)) = window_area(area)?;
        let (compositing, manager) = compositing_manager(&conn, screen_num, true)?;
        let manager = manager.ok_or(NO_COMPOSITOR)?;
        let visual = argb_visual(setup, &screen).ok_or(NO_ARGB)?;
        let colormap = conn.generate_id().map_err(|_| REFUSED)?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, screen.root, visual).map_err(|_| REFUSED)?;
        let events = if interactive {
            EventMask::EXPOSURE
                | EventMask::BUTTON_PRESS
                | EventMask::BUTTON_RELEASE
                | EventMask::POINTER_MOTION
                | EventMask::KEY_PRESS
        } else {
            EventMask::EXPOSURE
        };
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(0)
            .border_pixel(0)
            .event_mask(events)
            .colormap(colormap);
        let window = conn.generate_id().map_err(|_| REFUSED)?;
        conn.create_window(32, window, screen.root, x, y, width, height, 0, WindowClass::INPUT_OUTPUT, visual, &aux)
            .map_err(|_| REFUSED)?;
        let grid = (usize::from(width).div_ceil(TILE_SIZE), usize::from(height).div_ceil(TILE_SIZE));
        let mut surface = Self {
            gc: conn.generate_id().map_err(|_| REFUSED)?,
            screen_num,
            window,
            colormap,
            manager,
            compositing,
            root: screen.root,
            origin: (x, y),
            size: (width, height),
            msb_pixels: setup.image_byte_order == ImageOrder::MSB_FIRST,
            mapped: true,
            outputs_changed: false,
            painted_tiles: vec![false; grid.0 * grid.1],
            painted_grid: grid,
            scratch: Vec::new(),
            escape: interactive.then(|| escape_keycode(&conn)).flatten(),
            input: interactive.then(Vec::new),
            cursor: x11rb::NONE,
            conn,
        };
        surface.prepare().map_err(|_| REFUSED)?;
        if interactive {
            surface.grab()?;
        }
        Ok(surface)
    }

    /// Takes the pointer and keyboard for the window, so every click and key goes to it however
    /// the window manager stacks or focuses windows.
    fn grab(&mut self) -> Result<(), &'static str> {
        self.cursor = self.crosshair().unwrap_or(x11rb::NONE);
        let deadline = Instant::now() + GRAB_TIMEOUT;
        let pointer = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE | EventMask::POINTER_MOTION;
        loop {
            self.conn.stream().set_deadline(Instant::now() + IO_TIMEOUT);
            let grabbed = || -> Result<bool, Box<dyn std::error::Error>> {
                let conn = &self.conn;
                let (window, cursor, now) = (self.window, self.cursor, x11rb::CURRENT_TIME);
                let mode = GrabMode::ASYNC;
                let held = conn.grab_pointer(false, window, pointer, mode, mode, x11rb::NONE, cursor, now)?.reply()?;
                let typed = conn.grab_keyboard(false, window, now, mode, mode)?.reply()?;
                if held.status == GrabStatus::SUCCESS && typed.status == GrabStatus::SUCCESS {
                    return Ok(true);
                }
                conn.ungrab_pointer(now)?;
                conn.ungrab_keyboard(now)?;
                conn.flush()?;
                Ok(false)
            };
            if grabbed().map_err(|_| REFUSED)? {
                return Ok(());
            }
            if Instant::now() >= deadline {
                return Err(NO_GRAB);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn crosshair(&self) -> Result<u32, Box<dyn std::error::Error>> {
        let font = self.conn.generate_id()?;
        self.conn.open_font(font, b"cursor")?.check()?;
        let cursor = self.conn.generate_id()?;
        let made = self
            .conn
            .create_glyph_cursor(cursor, font, font, CROSSHAIR, CROSSHAIR + 1, 0, 0, 0, 0xffff, 0xffff, 0xffff)?
            .check();
        self.conn.close_font(font)?;
        made?;
        Ok(cursor)
    }

    fn prepare(&self) -> Result<(), Box<dyn std::error::Error>> {
        let conn = &self.conn;
        let watch = ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
        conn.change_window_attributes(self.manager, &watch)?.check()?;
        let stacking = ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY);
        conn.change_window_attributes(self.root, &stacking)?;
        let name = if self.input.is_some() { SELECTOR_NAME } else { NAME };
        for property in [AtomEnum::WM_NAME, AtomEnum::WM_CLASS] {
            conn.change_property8(PropMode::REPLACE, self.window, property, AtomEnum::STRING, name)?;
        }
        if self.input.is_none() {
            conn.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, self.window, 0, 0, &[])?;
        }
        conn.create_gc(self.gc, self.window, &CreateGCAux::new().graphics_exposures(0))?;
        self.map()?;
        conn.sync()?;
        Ok(())
    }

    /// Maps the window on top, or beneath an override-redirect window that covers the display.
    fn map(&self) -> Result<(), Box<dyn std::error::Error>> {
        let children = self.conn.query_tree(self.root)?.reply()?.children;
        let stacking = match self.locker(&children)? {
            Some(locker) => ConfigureWindowAux::new().sibling(locker).stack_mode(StackMode::BELOW),
            None => ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        };
        self.conn.configure_window(self.window, &stacking)?;
        self.conn.map_window(self.window)?;
        Ok(())
    }

    pub(super) fn conn(&self) -> &X11Connection {
        &self.conn
    }

    pub(super) fn screen_num(&self) -> usize {
        self.screen_num
    }

    pub(super) fn mapped(&self) -> bool {
        self.mapped
    }

    /// Whether RandR reported a change since the last call, once `watch_outputs` asked for it.
    pub(super) fn take_outputs_changed(&mut self) -> bool {
        std::mem::take(&mut self.outputs_changed)
    }

    /// Moves the window over `area` of the root window. The server clears it and asks for a
    /// repaint.
    pub(super) fn place(&mut self, area: OutputRect) -> Result<(), &'static str> {
        let ((x, y), (width, height)) = window_area(area)?;
        self.conn.stream().set_deadline(Instant::now() + IO_TIMEOUT);
        let placed =
            ConfigureWindowAux::new().x(i32::from(x)).y(i32::from(y)).width(u32::from(width)).height(u32::from(height));
        let place = || -> Result<(), Box<dyn std::error::Error>> {
            self.conn.configure_window(self.window, &placed)?;
            self.conn.flush()?;
            Ok(())
        };
        place().map_err(|_| REFUSED)?;
        if (width, height) != self.size {
            let grid = (usize::from(width).div_ceil(TILE_SIZE), usize::from(height).div_ceil(TILE_SIZE));
            self.painted_grid = grid;
            self.painted_tiles = vec![false; grid.0 * grid.1];
        }
        (self.origin, self.size) = ((x, y), (width, height));
        Ok(())
    }

    /// Maps or unmaps the window. A window mapped again stacks itself like a new one and asks for
    /// a repaint.
    pub(super) fn set_mapped(&mut self, mapped: bool) -> Result<(), &'static str> {
        if mapped == self.mapped {
            return Ok(());
        }
        self.conn.stream().set_deadline(Instant::now() + IO_TIMEOUT);
        let change = || -> Result<(), Box<dyn std::error::Error>> {
            if mapped {
                self.map()?;
            } else {
                self.conn.unmap_window(self.window)?;
            }
            self.conn.flush()?;
            Ok(())
        };
        change().map_err(|_| REFUSED)?;
        self.mapped = mapped;
        self.painted_tiles.fill(false);
        Ok(())
    }

    /// The topmost of `windows` that is a viewable override-redirect window covering the display,
    /// such as a screen locker.
    fn locker(&self, windows: &[u32]) -> Result<Option<u32>, Box<dyn std::error::Error>> {
        let cookies = windows.iter().map(|&w| self.conn.get_window_attributes(w)).collect::<Result<Vec<_>, _>>()?;
        let mut locker = None;
        for (&window, cookie) in windows.iter().zip(cookies) {
            let Ok(attributes) = cookie.reply() else { continue };
            if window != self.window
                && attributes.map_state == MapState::VIEWABLE
                && attributes.override_redirect
                && let Ok(geometry) = self.conn.get_geometry(window)?.reply()
                && self.covers((geometry.x, geometry.y, geometry.width, geometry.height))
            {
                locker = Some(window);
            }
        }
        Ok(locker)
    }

    /// Goes back on top of windows raised above it, but stays beneath an override-redirect window
    /// that covers the display, such as a screen locker.
    fn raise(&self) -> Result<(), Box<dyn std::error::Error>> {
        let children = self.conn.query_tree(self.root)?.reply()?.children;
        let Some(at) = children.iter().position(|&w| w == self.window) else { return Ok(()) };
        let above = &children[at + 1..];
        if above.is_empty() {
            return Ok(());
        }
        let cookies = above.iter().map(|&w| self.conn.get_window_attributes(w)).collect::<Result<Vec<_>, _>>()?;
        let mut covered = false;
        for (&window, cookie) in above.iter().zip(cookies) {
            let Ok(attributes) = cookie.reply() else { continue };
            if attributes.map_state != MapState::VIEWABLE {
                continue;
            }
            if attributes.override_redirect
                && let Ok(geometry) = self.conn.get_geometry(window)?.reply()
                && self.covers((geometry.x, geometry.y, geometry.width, geometry.height))
            {
                return Ok(());
            }
            covered = true;
        }
        if covered {
            self.conn.configure_window(self.window, &ConfigureWindowAux::new().stack_mode(StackMode::ABOVE))?;
        }
        Ok(())
    }

    fn covers(&self, (x, y, width, height): (i16, i16, u16, u16)) -> bool {
        let (left, top) = (i32::from(self.origin.0), i32::from(self.origin.1));
        i32::from(x) <= left
            && i32::from(y) <= top
            && i32::from(x) + i32::from(width) >= left + i32::from(self.size.0)
            && i32::from(y) + i32::from(height) >= top + i32::from(self.size.1)
    }

    fn put_pixels(&mut self, sheet: &Sheet, dirty: Rect) -> Result<(), Box<dyn std::error::Error>> {
        let width = sheet.width();
        let pixels = sheet.rgba().as_chunks::<4>().0;
        let room = self.conn.maximum_request_bytes().saturating_sub(64) / (dirty.width * 4).max(1);
        let msb = self.msb_pixels;
        let mut row = dirty.y;
        while row < dirty.y + dirty.height {
            let rows = room.clamp(1, dirty.y + dirty.height - row);
            self.scratch.clear();
            self.scratch.reserve(rows * dirty.width * 4);
            for y in row..row + rows {
                for &pixel in &pixels[y * width + dirty.x..y * width + dirty.x + dirty.width] {
                    let value = u32::from_be_bytes([pixel[3], pixel[0], pixel[1], pixel[2]]);
                    self.scratch.extend_from_slice(&if msb { value.to_be_bytes() } else { value.to_le_bytes() });
                }
            }
            self.conn.put_image(
                ImageFormat::Z_PIXMAP,
                self.window,
                self.gc,
                dirty.width as u16,
                rows as u16,
                dirty.x as i16,
                row as i16,
                0,
                32,
                &self.scratch,
            )?;
            row += rows;
        }
        Ok(())
    }
}

/// Plans minimal X11 `clear_area` and `put_image` rectangles from tile-level occupancy.
/// Tiles transparent on both sides produce neither request.
fn plan_tile_updates(
    painted: &mut [bool],
    occupied: &[bool],
    (tiles_x, tiles_y): (usize, usize),
    (width, height): (usize, usize),
    dirty: &[Rect],
) -> (Vec<Rect>, Vec<Rect>) {
    let total = tiles_x * tiles_y;
    if total == 0 || painted.len() != total || occupied.len() != total {
        return (Vec::new(), Vec::new());
    }
    let mut dirty_mask = vec![false; total];
    for &rect in dirty {
        mark_rect_tiles(&mut dirty_mask, tiles_x, tiles_y, rect);
    }
    let mut clear_mask = vec![false; total];
    let mut put_mask = vec![false; total];
    for idx in 0..total {
        if !dirty_mask[idx] {
            continue;
        }
        if occupied[idx] {
            put_mask[idx] = true;
            painted[idx] = true;
        } else if painted[idx] {
            clear_mask[idx] = true;
            painted[idx] = false;
        }
    }
    (
        coalesce_tile_mask(&clear_mask, tiles_x, tiles_y, width, height),
        coalesce_tile_mask(&put_mask, tiles_x, tiles_y, width, height),
    )
}

/// Without a compositing manager a 32-bit window is shown opaque, and its transparent pixels
/// would black out the screen, so the window exists only while one window owns `_NET_WM_CM_S<n>`.
/// Unless `create`, a selection whose atom was never interned has no owner.
fn compositing_manager(
    conn: &impl Connection,
    screen_num: usize,
    create: bool,
) -> Result<(u32, Option<u32>), &'static str> {
    let atom = conn
        .intern_atom(!create, format!("_NET_WM_CM_S{screen_num}").as_bytes())
        .map_err(|_| NO_ANSWER)?
        .reply()
        .map_err(|_| NO_ANSWER)?
        .atom;
    if atom == x11rb::NONE {
        return Ok((atom, None));
    }
    let owner = conn.get_selection_owner(atom).map_err(|_| NO_ANSWER)?.reply().map_err(|_| NO_ANSWER)?.owner;
    Ok((atom, (owner != x11rb::NONE).then_some(owner)))
}

/// The keycode that types Escape, if any.
fn escape_keycode(conn: &impl Connection) -> Option<u8> {
    let setup = conn.setup();
    let (first, last) = (setup.min_keycode, setup.max_keycode);
    let map = conn.get_keyboard_mapping(first, last.checked_sub(first)?.checked_add(1)?).ok()?.reply().ok()?;
    let per = usize::from(map.keysyms_per_keycode).max(1);
    let index = map.keysyms.chunks(per).position(|keysyms| keysyms.contains(&ESCAPE))?;
    first.checked_add(u8::try_from(index).ok()?)
}

/// What `event` means to the selection window, which takes clicks and drags with the left button
/// and cancels on Escape or the right button.
fn pointer_input(event: &Event, window: u32, escape: Option<u8>) -> Option<Pointer> {
    let at = |x: i16, y: i16| (f64::from(x), f64::from(y));
    match event {
        Event::ButtonPress(press) if press.event == window && press.detail == LEFT_BUTTON => {
            let (x, y) = at(press.event_x, press.event_y);
            Some(Pointer::Press(x, y))
        }
        Event::ButtonPress(press) if press.event == window && press.detail == RIGHT_BUTTON => Some(Pointer::Cancel),
        Event::MotionNotify(motion) if motion.event == window => {
            let (x, y) = at(motion.event_x, motion.event_y);
            Some(Pointer::Motion(x, y))
        }
        Event::ButtonRelease(release) if release.event == window && release.detail == LEFT_BUTTON => {
            let (x, y) = at(release.event_x, release.event_y);
            Some(Pointer::Release(x, y))
        }
        Event::KeyPress(key) if Some(key.detail) == escape => Some(Pointer::Cancel),
        _ => None,
    }
}

fn argb_visual(setup: &Setup, screen: &Screen) -> Option<u32> {
    let visual = screen.allowed_depths.iter().filter(|d| d.depth == 32).flat_map(|d| &d.visuals).find(|v| {
        v.class == VisualClass::TRUE_COLOR && (v.red_mask, v.green_mask, v.blue_mask) == (0xff0000, 0xff00, 0xff)
    })?;
    setup.pixmap_formats.iter().any(|f| f.depth == 32 && f.bits_per_pixel == 32).then_some(visual.visual_id)
}

impl Surface for X11Surface {
    fn size(&self) -> (usize, usize) {
        (usize::from(self.size.0), usize::from(self.size.1))
    }

    fn window_id(&self) -> Option<u64> {
        Some(self.window.into())
    }

    fn take_input(&mut self) -> Vec<Pointer> {
        self.input.as_mut().map(std::mem::take).unwrap_or_default()
    }

    fn pump(&mut self) -> Result<bool, &'static str> {
        self.conn.stream().set_deadline(Instant::now() + IO_TIMEOUT);
        let (mut repaint, mut restacked) = (false, false);
        while let Some(event) = self.conn.poll_for_event().map_err(|_| LOST)? {
            if let Some(input) = &mut self.input
                && let Some(pointer) = pointer_input(&event, self.window, self.escape)
            {
                input.push(pointer);
            }
            match event {
                Event::Expose(_) => repaint = true,
                Event::RandrScreenChangeNotify(_) => self.outputs_changed = true,
                Event::RandrNotify(notify) => {
                    self.outputs_changed |=
                        matches!(notify.sub_code, randr::Notify::CRTC_CHANGE | randr::Notify::OUTPUT_CHANGE)
                }
                Event::DestroyNotify(gone) if gone.window == self.manager => return Err(STOPPED),
                Event::MapNotify(mapped) => restacked |= mapped.window != self.window && !mapped.override_redirect,
                Event::ConfigureNotify(moved) => restacked |= moved.window != self.window && !moved.override_redirect,
                Event::CirculateNotify(_) | Event::UnmapNotify(_) => restacked = true,
                Event::Error(_) => return Err(REFUSED),
                _ => {}
            }
        }
        let owner = self.conn.get_selection_owner(self.compositing).map_err(|_| LOST)?;
        if owner.reply().map_err(|_| LOST)?.owner != self.manager {
            return Err(STOPPED);
        }
        if restacked {
            self.raise().and_then(|()| Ok(self.conn.flush()?)).map_err(|_| REFUSED)?;
        }
        Ok(repaint)
    }

    fn present(&mut self, sheet: &Sheet, dirty: &[Rect]) -> Result<bool, &'static str> {
        let (width, height) = self.size();
        if sheet.width() != width || sheet.height() != height {
            return Ok(false);
        }
        let grid = sheet.tile_grid();
        if self.painted_grid != grid {
            self.painted_grid = grid;
            self.painted_tiles = vec![false; grid.0 * grid.1];
        }
        self.conn.stream().set_deadline(Instant::now() + IO_TIMEOUT);
        let mut next_painted = self.painted_tiles.clone();
        let (clears, puts) = plan_tile_updates(&mut next_painted, sheet.occupied_tiles(), grid, (width, height), dirty);
        let mut send = || -> Result<(), Box<dyn std::error::Error>> {
            for area in &clears {
                self.conn.clear_area(
                    false,
                    self.window,
                    area.x as i16,
                    area.y as i16,
                    area.width as u16,
                    area.height as u16,
                )?;
            }
            for &area in &puts {
                self.put_pixels(sheet, area)?;
            }
            if !clears.is_empty() || !puts.is_empty() {
                self.raise()?;
                self.conn.flush()?;
            }
            Ok(())
        };
        send().map_err(|_| REFUSED)?;
        self.painted_tiles = next_painted;
        Ok(true)
    }
}

impl Drop for X11Surface {
    fn drop(&mut self) {
        self.conn.stream().set_deadline(Instant::now() + IO_TIMEOUT);
        let _ = self.conn.destroy_window(self.window);
        if self.cursor != x11rb::NONE {
            let _ = self.conn.free_cursor(self.cursor);
        }
        let _ = self.conn.free_gc(self.gc);
        let _ = self.conn.free_colormap(self.colormap);
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;
    use std::sync::Arc;
    use std::time::Duration;

    use opendyv_protocol::{CommandBody, CommandKind, CommandPoint, InkCommand, InkGesture, InkTool};
    use x11rb::protocol::xproto::{self, ButtonPressEvent, Depth, Format, Visualtype};
    use x11rb::protocol::xtest::ConnectionExt as _;
    use x11rb::x11_utils::Serialize;

    use super::*;
    use crate::display::x11::connect_x11_unix_stream;
    use crate::overlay::OverlayState;

    #[derive(Clone, Copy)]
    struct Desktop {
        shape: Option<(u16, u16)>,
        manager: bool,
        argb: bool,
        answers_selection: bool,
    }

    const COMPOSITED: Desktop = Desktop { shape: Some((1, 1)), manager: true, argb: true, answers_selection: true };
    const SHAPE_OPCODE: u8 = 129;
    const READS: [u8; 4] = [
        xproto::QUERY_EXTENSION_REQUEST,
        SHAPE_OPCODE,
        xproto::INTERN_ATOM_REQUEST,
        xproto::GET_SELECTION_OWNER_REQUEST,
    ];

    fn setup(argb: bool) -> Vec<u8> {
        let depth = |depth, visual_id| Depth {
            depth,
            visuals: vec![Visualtype {
                visual_id,
                class: VisualClass::TRUE_COLOR,
                bits_per_rgb_value: 8,
                colormap_entries: 256,
                red_mask: 0xff0000,
                green_mask: 0xff00,
                blue_mask: 0xff,
            }],
        };
        let mut allowed_depths = vec![depth(24, 0x20)];
        let mut pixmap_formats = vec![Format { depth: 24, bits_per_pixel: 32, scanline_pad: 32 }];
        if argb {
            allowed_depths.push(depth(32, 0x21));
            pixmap_formats.push(Format { depth: 32, bits_per_pixel: 32, scanline_pad: 32 });
        }
        let setup = Setup {
            status: 1,
            protocol_major_version: 11,
            resource_id_base: 0x0040_0000,
            resource_id_mask: 0x001f_ffff,
            maximum_request_length: u16::MAX,
            vendor: b"fake".to_vec(),
            pixmap_formats,
            roots: vec![Screen {
                root: 0x100,
                width_in_pixels: 1280,
                height_in_pixels: 720,
                root_depth: 24,
                allowed_depths,
                ..Screen::default()
            }],
            ..Setup::default()
        };
        let mut bytes = setup.serialize();
        let words = ((bytes.len() - 8) / 4) as u16;
        bytes[6..8].copy_from_slice(&words.to_ne_bytes());
        bytes
    }

    /// Answers the probe's reads as `desktop` would, and returns each request's opcode and data byte.
    fn serve(mut server: UnixStream, desktop: Desktop) -> Vec<(u8, u8)> {
        let mut requests = Vec::new();
        let mut handshake = [0; 12];
        if server.read_exact(&mut handshake).is_err() || server.write_all(&setup(desktop.argb)).is_err() {
            return requests;
        }
        let mut sequence = 0u16;
        let mut header = [0; 4];
        while server.read_exact(&mut header).is_ok() {
            let mut body = vec![0; usize::from(u16::from_ne_bytes([header[2], header[3]])).saturating_sub(1) * 4];
            if server.read_exact(&mut body).is_err() {
                break;
            }
            requests.push((header[0], header[1]));
            sequence = sequence.wrapping_add(1);
            let name = || &body[4..4 + usize::from(u16::from_ne_bytes([body[0], body[1]]))];
            let mut reply = [0u8; 32];
            reply[0] = 1;
            reply[2..4].copy_from_slice(&sequence.to_ne_bytes());
            match header[0] {
                xproto::QUERY_EXTENSION_REQUEST if name() == b"SHAPE" && desktop.shape.is_some() => {
                    reply[8] = 1;
                    reply[9] = SHAPE_OPCODE;
                }
                xproto::QUERY_EXTENSION_REQUEST => {}
                SHAPE_OPCODE => {
                    let (major, minor) = desktop.shape.unwrap();
                    reply[8..10].copy_from_slice(&major.to_ne_bytes());
                    reply[10..12].copy_from_slice(&minor.to_ne_bytes());
                }
                xproto::INTERN_ATOM_REQUEST if desktop.manager || header[1] == 0 => {
                    reply[8..12].copy_from_slice(&0x1ffu32.to_ne_bytes());
                }
                xproto::INTERN_ATOM_REQUEST => {}
                xproto::GET_SELECTION_OWNER_REQUEST if !desktop.answers_selection => break,
                xproto::GET_SELECTION_OWNER_REQUEST if desktop.manager => {
                    reply[8..12].copy_from_slice(&0x0060_0001u32.to_ne_bytes());
                }
                xproto::GET_SELECTION_OWNER_REQUEST => {}
                opcode => {
                    reply[0] = 0;
                    reply[1] = 1;
                    reply[10] = opcode;
                }
            }
            if server.write_all(&reply).is_err() {
                break;
            }
        }
        requests
    }

    fn probe(desktop: Desktop) -> AnnotationCapability {
        let (client, server) = UnixStream::pair().unwrap();
        let server = std::thread::spawn(move || serve(server, desktop));
        let (conn, _deadline) = connect_x11_unix_stream(client, 0, Instant::now() + Duration::from_secs(2)).unwrap();
        let capability = capability_on(&conn, 0);
        drop(conn);
        let requests = server.join().unwrap();
        assert!(
            requests.iter().all(|(opcode, _)| READS.contains(opcode)),
            "the probe changed the server: {requests:?}"
        );
        assert!(
            requests
                .iter()
                .all(|&(opcode, only_if_exists)| opcode != xproto::INTERN_ATOM_REQUEST || only_if_exists == 1),
            "the probe interned an atom: {requests:?}"
        );
        capability
    }

    #[test]
    fn composited_desktops_report_the_x11_backend() {
        assert_eq!(probe(COMPOSITED), AnnotationCapability::Available { backend: BACKEND.into() });
    }

    #[test]
    fn desktops_missing_a_requirement_report_it() {
        let unavailable = |reason: &str| AnnotationCapability::Unavailable { reason: reason.into() };
        assert_eq!(probe(Desktop { manager: false, ..COMPOSITED }), unavailable(NO_COMPOSITOR));
        assert_eq!(probe(Desktop { shape: None, ..COMPOSITED }), unavailable(NO_INPUT_SHAPES));
        assert_eq!(probe(Desktop { shape: Some((1, 0)), ..COMPOSITED }), unavailable(NO_INPUT_SHAPES));
        assert_eq!(probe(Desktop { argb: false, ..COMPOSITED }), unavailable(NO_ARGB));
    }

    #[test]
    fn pushes_skip_pixels_transparent_on_both_sides_and_clear_erased_tiles() {
        let (width, height): (usize, usize) = (6144, 3456);
        let grid = (width.div_ceil(TILE_SIZE), height.div_ceil(TILE_SIZE));
        let total = grid.0 * grid.1;
        let whole = [Rect { x: 0, y: 0, width, height }];
        let mut painted = vec![false; total];
        let mut occupied = vec![false; total];
        assert_eq!(
            plan_tile_updates(&mut painted, &occupied, grid, (width, height), &whole),
            (vec![], vec![]),
            "an empty window gets nothing to draw"
        );

        let top_left = Rect { x: 64, y: 64, width: 128, height: 64 };
        let bottom_right = Rect { x: 5888, y: 3200, width: 128, height: 64 };
        mark_rect_tiles(&mut occupied, grid.0, grid.1, top_left);
        mark_rect_tiles(&mut occupied, grid.0, grid.1, bottom_right);
        let (clears, puts) = plan_tile_updates(&mut painted, &occupied, grid, (width, height), &whole);
        assert!(clears.is_empty());
        assert_eq!(puts, vec![top_left, bottom_right], "opposite corners stay two tight puts, not one full-screen put");

        occupied.fill(false);
        let (clears, puts) =
            plan_tile_updates(&mut painted, &occupied, grid, (width, height), &[top_left, bottom_right]);
        assert_eq!(clears, vec![top_left, bottom_right], "clearing emits clear_area only on previously painted tiles");
        assert!(puts.is_empty());
        assert!(painted.iter().all(|&p| !p));
    }

    #[test]
    fn unanswered_reads_leave_the_capability_unknown() {
        let capability = probe(Desktop { answers_selection: false, ..COMPOSITED });
        assert_eq!(capability, AnnotationCapability::Unknown { reason: NO_ANSWER.into() });
    }

    fn ink(tool: InkTool, points: &[(f64, f64)], text: Option<&str>, color: Option<&str>) -> CommandBody {
        let mut cmd = CommandBody::empty(CommandKind::Ink);
        cmd.ink = Some(InkCommand {
            tool,
            gesture: InkGesture::Stroke,
            color: color.map(Into::into),
            size: None,
            speed: None,
            points: points.iter().map(|&(x, y)| CommandPoint { x, y }).collect(),
            text: text.map(Into::into),
        });
        cmd
    }

    #[test]
    #[ignore = "requires an isolated Xvfb display with a compositing manager"]
    fn xvfb_overlay_shows_the_callout_and_lets_clicks_through() {
        let name =
            std::env::var("OPENDYV_TEST_DISPLAY").expect("set OPENDYV_TEST_DISPLAY to an isolated, composited Xvfb");
        let (conn, screen_num) = RustConnection::connect(Some(&name)).unwrap();
        let screen = conn.setup().roots[screen_num].clone();
        let below = conn.generate_id().unwrap();
        let aux = CreateWindowAux::new().background_pixel(0).event_mask(EventMask::BUTTON_PRESS);
        let (width, height) = (screen.width_in_pixels, screen.height_in_pixels);
        conn.create_window(0, below, screen.root, 0, 0, width, height, 0, WindowClass::INPUT_OUTPUT, 0, &aux).unwrap();
        conn.map_window(below).unwrap();
        conn.sync().unwrap();

        let display = DisplayInfo {
            id: 0,
            name: "screen".into(),
            x: 0,
            y: 0,
            width: u32::from(width),
            height: u32::from(height),
            scale_factor: 1.0,
            is_primary: true,
        };
        let overlay = Arc::new(OverlayState::new());
        overlay.apply_command(&ink(InkTool::Text1, &[(850.0, 660.0)], Some("Click here"), None));
        overlay.apply_command(&ink(InkTool::Pen, &[(850.0, 700.0), (920.0, 700.0)], None, Some("#0000ff")));
        let open = |display: &DisplayInfo| {
            let (conn, screen_num) = connect(Some(&name)).unwrap();
            X11Surface::create(conn, screen_num, OutputRect::from(display)).unwrap()
        };
        let mut surface = open(&display);
        let mut sheet = Sheet::new(Arc::clone(&overlay));
        let dirty = sheet.update(usize::from(width), usize::from(height), (1280, 720));
        assert!(!dirty.is_empty());
        assert!(surface.present(&sheet, &dirty).unwrap());
        surface.conn.sync().unwrap();

        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let image = loop {
            let image =
                conn.get_image(ImageFormat::Z_PIXMAP, screen.root, 840, 650, 100, 60, !0).unwrap().reply().unwrap();
            if image.data[(50 * 100 + 45) * 4..][..3] == [0xff, 0, 0] || std::time::Instant::now() > deadline {
                break image;
            }
            std::thread::sleep(Duration::from_millis(20));
        };
        let at = |x: usize, y: usize| {
            let i = ((y - 650) * 100 + x - 840) * 4;
            u32::from_le_bytes(image.data[i..i + 4].try_into().unwrap()) & 0xffffff
        };
        assert_eq!(at(885, 700), 0x0000ff, "the compositor never showed the pen stroke");
        assert_eq!(at(885, 705), 0);
        assert!((850..940).flat_map(|x| (660..684).map(move |y| (x, y))).filter(|&(x, y)| at(x, y) != 0).count() > 40);

        let input = surface.conn.shape_get_rectangles(surface.window, SK::INPUT).unwrap().reply().unwrap();
        assert!(input.rectangles.is_empty());
        conn.xtest_fake_input(6, 0, 0, screen.root, 885, 700, 0).unwrap();
        conn.xtest_fake_input(4, 1, 0, screen.root, 0, 0, 0).unwrap();
        conn.xtest_fake_input(5, 1, 0, screen.root, 0, 0, 0).unwrap();
        conn.sync().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        let press = loop {
            if let Some(Event::ButtonPress(press)) = conn.poll_for_event().unwrap() {
                break press;
            }
            assert!(std::time::Instant::now() < deadline, "the click never reached the window beneath");
            std::thread::sleep(Duration::from_millis(10));
        };
        let ButtonPressEvent { event, event_x, event_y, .. } = press;
        assert_eq!((event, event_x, event_y), (below, 885, 700));

        let window = |override_redirect: u32, width: u16, height: u16| {
            let id = conn.generate_id().unwrap();
            let aux = CreateWindowAux::new().override_redirect(override_redirect).background_pixel(0);
            conn.create_window(0, id, screen.root, 0, 0, width, height, 0, WindowClass::INPUT_OUTPUT, 0, &aux).unwrap();
            conn.map_window(id).unwrap();
            conn.sync().unwrap();
            id
        };
        let stacking = |surface: &mut X11Surface| {
            std::thread::sleep(Duration::from_millis(50));
            surface.pump().unwrap();
            surface.conn.sync().unwrap();
            conn.query_tree(screen.root).unwrap().reply().unwrap().children
        };
        let position = |children: &[u32], window: u32| children.iter().position(|&w| w == window).unwrap();
        window(0, 300, 200);
        let children = stacking(&mut surface);
        assert_eq!(children.last(), Some(&surface.window), "a newly mapped window stayed above the drawings");
        // An override-redirect popup (smaller than the display) must not keep subsequent
        // annotations behind it when present() draws.
        let popup = window(1, 200, 120);
        assert!(surface.present(&sheet, &dirty).unwrap());
        let children = stacking(&mut surface);
        assert!(position(&children, surface.window) > position(&children, popup), "annotations stayed behind a popup");
        conn.unmap_window(popup).unwrap();
        conn.sync().unwrap();
        let locker = window(1, width, height);
        window(0, 300, 200);
        let children = stacking(&mut surface);
        assert!(position(&children, surface.window) < position(&children, locker), "the drawings rose above a locker");

        drop(surface);
        let mut surface = open(&display);
        assert!(surface.present(&sheet, &dirty).unwrap());
        let children = stacking(&mut surface);
        assert!(position(&children, surface.window) < position(&children, locker), "opened above a locker");
        conn.unmap_window(locker).unwrap();
        conn.sync().unwrap();
        let children = stacking(&mut surface);
        assert_eq!(children.last(), Some(&surface.window), "stayed beneath windows raised while the screen was locked");

        let compositing = conn.intern_atom(false, format!("_NET_WM_CM_S{screen_num}").as_bytes()).unwrap();
        conn.set_selection_owner(x11rb::NONE, compositing.reply().unwrap().atom, x11rb::CURRENT_TIME).unwrap();
        conn.sync().unwrap();
        assert!(surface.pump().is_err(), "kept a see-through window after compositing stopped");
    }

    #[test]
    fn the_selector_reads_left_drags_and_cancels_on_escape_or_right_click() {
        use x11rb::protocol::xproto::{ButtonReleaseEvent, KeyPressEvent, MotionNotifyEvent};

        const WINDOW: u32 = 0x40_0001;
        const ESC: u8 = 9;
        let press = |detail, event| {
            Event::ButtonPress(ButtonPressEvent { detail, event, event_x: 120, event_y: -4, ..Default::default() })
        };
        assert_eq!(pointer_input(&press(LEFT_BUTTON, WINDOW), WINDOW, Some(ESC)), Some(Pointer::Press(120.0, -4.0)));
        assert_eq!(pointer_input(&press(RIGHT_BUTTON, WINDOW), WINDOW, Some(ESC)), Some(Pointer::Cancel));
        assert_eq!(pointer_input(&press(2, WINDOW), WINDOW, Some(ESC)), None, "the middle button does nothing");
        assert_eq!(pointer_input(&press(LEFT_BUTTON, 0x100), WINDOW, Some(ESC)), None, "another window's click");
        let motion =
            Event::MotionNotify(MotionNotifyEvent { event: WINDOW, event_x: 800, event_y: 600, ..Default::default() });
        assert_eq!(pointer_input(&motion, WINDOW, Some(ESC)), Some(Pointer::Motion(800.0, 600.0)));
        let release = Event::ButtonRelease(ButtonReleaseEvent {
            detail: LEFT_BUTTON,
            event: WINDOW,
            event_x: 900,
            event_y: 700,
            ..Default::default()
        });
        assert_eq!(pointer_input(&release, WINDOW, Some(ESC)), Some(Pointer::Release(900.0, 700.0)));
        let key = |detail| Event::KeyPress(KeyPressEvent { detail, event: WINDOW, ..Default::default() });
        assert_eq!(pointer_input(&key(ESC), WINDOW, Some(ESC)), Some(Pointer::Cancel));
        assert_eq!(pointer_input(&key(38), WINDOW, Some(ESC)), None, "other keys do nothing");
        assert_eq!(pointer_input(&key(ESC), WINDOW, None), None, "without an Escape key no key cancels");
    }
}
