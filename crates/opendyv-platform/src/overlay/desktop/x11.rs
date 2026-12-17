use std::time::Instant;

use x11rb::connection::{Connection, RequestConnection};
use x11rb::errors::ReplyError;
use x11rb::protocol::Event;
use x11rb::protocol::shape::{self, ConnectionExt as _, SK, SO};
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ClipOrdering, ColormapAlloc, ConfigureWindowAux, ConnectionExt as _,
    CreateGCAux, CreateWindowAux, EventMask, ImageFormat, ImageOrder, MapState, PropMode, Screen, Setup, StackMode,
    VisualClass, WindowClass,
};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::{AnnotationCapability, Rect, Sheet, Surface};
use crate::display::DisplayInfo;

pub(super) const BACKEND: &str = "x11";
const NAME: &[u8] = b"opendyv annotations";
const NO_INPUT_SHAPES: &str = "the X server has no SHAPE 1.1 extension to let clicks through a window";
const NO_COMPOSITOR: &str =
    "the X11 desktop runs no compositing manager, so no see-through window can be drawn above it";
const NO_ARGB: &str = "the X server offers no 32-bit ARGB visual for a see-through window";
const NO_SERVER: &str = "cannot reach the X server";
const NO_ANSWER: &str = "the X server did not answer the overlay checks";

fn failed(what: &str, err: impl std::fmt::Display) -> String {
    format!("X11 {what}: {err}")
}

pub(super) fn capability(deadline: Instant) -> AnnotationCapability {
    match crate::display::x11::connect_x11_with_deadline(deadline) {
        Ok((conn, screen_num, _)) => capability_on(&conn, screen_num),
        Err(_) => super::unknown(NO_SERVER),
    }
}

/// Reads only what `X11Surface::open_on` checks, and interns no atom, so the server is left as found.
fn capability_on(conn: &impl Connection, screen_num: usize) -> AnnotationCapability {
    match missing(conn, screen_num) {
        Ok(None) => AnnotationCapability::Available { backend: BACKEND.into() },
        Ok(Some(reason)) => AnnotationCapability::Unavailable { reason: reason.into() },
        Err(_) => super::unknown(NO_ANSWER),
    }
}

fn missing(conn: &impl Connection, screen_num: usize) -> Result<Option<&'static str>, String> {
    if !has_input_shapes(conn)? {
        return Ok(Some(NO_INPUT_SHAPES));
    }
    let setup = conn.setup();
    let screen = setup.roots.get(screen_num).ok_or("the X server has no such screen")?;
    if compositing_manager(conn, screen_num, false)?.1.is_none() {
        return Ok(Some(NO_COMPOSITOR));
    }
    Ok(argb_visual(setup, screen).is_none().then_some(NO_ARGB))
}

fn has_input_shapes(conn: &impl RequestConnection) -> Result<bool, String> {
    if conn.extension_information(shape::X11_EXTENSION_NAME).map_err(|e| failed("extension query", e))?.is_none() {
        return Ok(false);
    }
    match conn.shape_query_version().map_err(|e| failed("SHAPE query", e))?.reply() {
        Ok(version) => Ok((version.major_version, version.minor_version) >= (1, 1)),
        Err(ReplyError::X11Error(_)) => Ok(false),
        Err(err) => Err(failed("SHAPE query", err)),
    }
}

pub(super) struct X11Surface {
    conn: RustConnection,
    window: u32,
    gc: u32,
    colormap: u32,
    manager: u32,
    compositing: u32,
    root: u32,
    origin: (i16, i16),
    size: (u16, u16),
    msb_pixels: bool,
}

impl X11Surface {
    pub(super) fn open(display: &DisplayInfo) -> Result<Self, String> {
        Self::open_on(None, display)
    }

    pub(super) fn open_on(name: Option<&str>, display: &DisplayInfo) -> Result<Self, String> {
        let (conn, screen_num) = RustConnection::connect(name).map_err(|e| failed("connection", e))?;
        if !has_input_shapes(&conn)? {
            return Err(NO_INPUT_SHAPES.into());
        }
        let setup = conn.setup();
        let screen = setup.roots.get(screen_num).ok_or("the X server has no such screen")?.clone();
        let (Ok(width), Ok(height), Ok(x), Ok(y)) = (
            u16::try_from(display.width),
            u16::try_from(display.height),
            i16::try_from(display.x),
            i16::try_from(display.y),
        ) else {
            return Err("the display does not fit X11 window coordinates".into());
        };
        let (compositing, manager) = compositing_manager(&conn, screen_num, true)?;
        let manager = manager.ok_or(NO_COMPOSITOR)?;
        let visual = argb_visual(setup, &screen).ok_or(NO_ARGB)?;
        let colormap = conn.generate_id().map_err(|e| failed("id", e))?;
        conn.create_colormap(ColormapAlloc::NONE, colormap, screen.root, visual).map_err(|e| failed("colormap", e))?;
        let aux = CreateWindowAux::new()
            .override_redirect(1)
            .background_pixel(0)
            .border_pixel(0)
            .event_mask(EventMask::EXPOSURE)
            .colormap(colormap);
        let window = conn.generate_id().map_err(|e| failed("id", e))?;
        conn.create_window(32, window, screen.root, x, y, width, height, 0, WindowClass::INPUT_OUTPUT, visual, &aux)
            .map_err(|e| failed("window", e))?;
        let surface = Self {
            gc: conn.generate_id().map_err(|e| failed("id", e))?,
            window,
            colormap,
            manager,
            compositing,
            root: screen.root,
            origin: (x, y),
            size: (width, height),
            msb_pixels: setup.image_byte_order == ImageOrder::MSB_FIRST,
            conn,
        };
        surface.prepare().map_err(|e| failed("setup", e))?;
        Ok(surface)
    }

    fn prepare(&self) -> Result<(), Box<dyn std::error::Error>> {
        let conn = &self.conn;
        let watch = ChangeWindowAttributesAux::new().event_mask(EventMask::STRUCTURE_NOTIFY);
        conn.change_window_attributes(self.manager, &watch)?.check()?;
        let stacking = ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY);
        conn.change_window_attributes(self.root, &stacking)?;
        for property in [AtomEnum::WM_NAME, AtomEnum::WM_CLASS] {
            conn.change_property8(PropMode::REPLACE, self.window, property, AtomEnum::STRING, NAME)?;
        }
        conn.shape_rectangles(SO::SET, SK::INPUT, ClipOrdering::UNSORTED, self.window, 0, 0, &[])?;
        conn.create_gc(self.gc, self.window, &CreateGCAux::new().graphics_exposures(0))?;
        let children = conn.query_tree(self.root)?.reply()?.children;
        let stacking = match self.locker(&children)? {
            Some(locker) => ConfigureWindowAux::new().sibling(locker).stack_mode(StackMode::BELOW),
            None => ConfigureWindowAux::new().stack_mode(StackMode::ABOVE),
        };
        conn.configure_window(self.window, &stacking)?;
        conn.map_window(self.window)?;
        conn.sync()?;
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
        if self.locker(above)?.is_some() {
            return Ok(());
        }
        let cookies = above.iter().map(|&w| self.conn.get_window_attributes(w)).collect::<Result<Vec<_>, _>>()?;
        let covered = cookies.into_iter().any(|c| c.reply().is_ok_and(|a| a.map_state == MapState::VIEWABLE));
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

    fn pixel(&self, [r, g, b, a]: [u8; 4]) -> [u8; 4] {
        let value = u32::from_be_bytes([a, r, g, b]);
        if self.msb_pixels { value.to_be_bytes() } else { value.to_le_bytes() }
    }

    fn put_pixels(&self, sheet: &Sheet, dirty: Rect) -> Result<(), Box<dyn std::error::Error>> {
        let width = sheet.width();
        let pixels = sheet.rgba().as_chunks::<4>().0;
        let room = self.conn.maximum_request_bytes().saturating_sub(64) / (dirty.width * 4).max(1);
        let mut row = dirty.y;
        while row < dirty.y + dirty.height {
            let rows = room.clamp(1, dirty.y + dirty.height - row);
            let mut data = Vec::with_capacity(rows * dirty.width * 4);
            for y in row..row + rows {
                for &pixel in &pixels[y * width + dirty.x..y * width + dirty.x + dirty.width] {
                    data.extend_from_slice(&self.pixel(pixel));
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
                &data,
            )?;
            row += rows;
        }
        Ok(())
    }
}

/// Without a compositing manager a 32-bit window is shown opaque, and its transparent pixels
/// would black out the screen, so the window exists only while one window owns `_NET_WM_CM_S<n>`.
/// Unless `create`, a selection whose atom was never interned has no owner.
fn compositing_manager(conn: &impl Connection, screen_num: usize, create: bool) -> Result<(u32, Option<u32>), String> {
    let atom = conn
        .intern_atom(!create, format!("_NET_WM_CM_S{screen_num}").as_bytes())
        .map_err(|e| failed("atom", e))?
        .reply()
        .map_err(|e| failed("atom", e))?
        .atom;
    if atom == x11rb::NONE {
        return Ok((atom, None));
    }
    let owner = conn
        .get_selection_owner(atom)
        .map_err(|e| failed("selection", e))?
        .reply()
        .map_err(|e| failed("selection", e))?
        .owner;
    Ok((atom, (owner != x11rb::NONE).then_some(owner)))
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

    fn pump(&mut self) -> Result<bool, String> {
        let (mut repaint, mut restacked) = (false, false);
        while let Some(event) = self.conn.poll_for_event().map_err(|e| failed("connection", e))? {
            match event {
                Event::Expose(_) => repaint = true,
                Event::DestroyNotify(gone) if gone.window == self.manager => {
                    return Err("the X11 compositing manager stopped".into());
                }
                Event::MapNotify(mapped) => restacked |= mapped.window != self.window && !mapped.override_redirect,
                Event::ConfigureNotify(moved) => restacked |= moved.window != self.window && !moved.override_redirect,
                Event::CirculateNotify(_) | Event::UnmapNotify(_) => restacked = true,
                Event::Error(error) => return Err(format!("X11 request failed: {error:?}")),
                _ => {}
            }
        }
        let owner = self.conn.get_selection_owner(self.compositing).map_err(|e| failed("selection", e))?;
        if owner.reply().map_err(|e| failed("selection", e))?.owner != self.manager {
            return Err("the X11 compositing manager stopped compositing".into());
        }
        if restacked {
            self.raise().and_then(|()| Ok(self.conn.flush()?)).map_err(|e| failed("stacking", e))?;
        }
        Ok(repaint)
    }

    fn present(&mut self, sheet: &Sheet, dirty: Rect) -> Result<bool, String> {
        let shown = || -> Result<(), Box<dyn std::error::Error>> {
            self.put_pixels(sheet, dirty)?;
            self.raise()?;
            self.conn.flush()?;
            Ok(())
        };
        shown().map_err(|e| failed("drawing", e))?;
        Ok(true)
    }
}

impl Drop for X11Surface {
    fn drop(&mut self) {
        let _ = self.conn.destroy_window(self.window);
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
        let mut surface = X11Surface::open_on(Some(&name), &display).unwrap();
        let mut sheet = Sheet::new(Arc::clone(&overlay));
        let dirty = sheet.update(usize::from(width), usize::from(height), (1280, 720)).unwrap();
        assert!(surface.present(&sheet, dirty).unwrap());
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
        let locker = window(1, width, height);
        window(0, 300, 200);
        let children = stacking(&mut surface);
        assert!(position(&children, surface.window) < position(&children, locker), "the drawings rose above a locker");

        drop(surface);
        let mut surface = X11Surface::open_on(Some(&name), &display).unwrap();
        assert!(surface.present(&sheet, dirty).unwrap());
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
}
