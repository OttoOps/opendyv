use std::collections::BTreeSet;
use std::fs::File;
use std::io;
use std::os::fd::{AsFd, AsRawFd};
use std::time::{Duration, Instant};

use wayland_client::backend::ReadEventsGuard;
use wayland_client::backend::WaylandError;
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_callback::{self, WlCallback},
    wl_compositor::WlCompositor,
    wl_keyboard::{self, KeyState, WlKeyboard},
    wl_output::{self, WlOutput},
    wl_pointer::{self, ButtonState, WlPointer},
    wl_region::WlRegion,
    wl_registry::{self, WlRegistry},
    wl_seat::{self, Capability, WlSeat},
    wl_shm::{Format, WlShm},
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, delegate_noop};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

use super::super::raster::{TILE_SIZE, coalesce_tile_mask, mark_rect_tiles};
use super::screen::Pointer;
use super::{AnnotationCapability, Rect, Sheet, Surface};
use crate::PlatformError;
use crate::display::{DisplayInfo, poll_fd_io_cancellable};

pub(super) const BACKEND: &str = "wlr-layer-shell";

/// What a layer surface is opened for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Annotation,
    Selector,
    Border,
}
const SETUP_TIMEOUT: Duration = Duration::from_secs(2);
const NAMESPACE: &str = "opendyv-annotations";
const SELECTOR_NAMESPACE: &str = "opendyv-mask-selector";
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const KEY_ESC: u32 = 1;
const ON_GNOME: &str = "GNOME has no wlr-layer-shell, so opendyv cannot draw on screen above every window there";
const ON_KDE: &str = "KDE Plasma is not a wlroots compositor, so opendyv does not draw mask tools on its screen";
const NO_SHM: &str = "the compositor offers no wl_compositor or wl_shm";
pub(super) const NO_LAYER_SHELL: &str =
    "the compositor has no wlr-layer-shell (GNOME has none) to draw above other windows";
const NO_OUTPUT: &str = "the compositor offers no output to draw on";
const NO_ANSWER: &str = "cannot read what the Wayland compositor offers";
const NO_COMPOSITOR: &str = "cannot reach the Wayland compositor";
const LOST: &str = "lost the connection to the Wayland compositor";
const SLOW: &str = "the compositor did not answer in time";
const NO_MATCH: &str = "no Wayland output matches the shared display";
const CLOSED: &str = "the compositor closed the overlay surface";
const TOO_LARGE: &str = "the output is too large";
const NO_BUFFER: &str = "cannot allocate the overlay's drawing buffer";

/// Globals only KWin advertises. wlroots compositors such as Sway also offer some `org_kde_kwin_*`
/// globals, like the server decoration manager, so those do not mark KDE Plasma.
const PLASMA_ONLY: [&str; 4] =
    ["org_kde_plasma_", "kde_output_device", "kde_output_management", "org_kde_kwin_outputdevice"];

/// Whether the on-screen mask tools can run here, read from the globals the compositor advertises.
/// They need wlr-layer-shell from a wlroots compositor: KDE Plasma offers layer-shell too but is
/// left out, and GNOME has none.
pub(super) fn screen_capability(interfaces: Result<BTreeSet<String>, PlatformError>) -> AnnotationCapability {
    let plasma = |name: &String| PLASMA_ONLY.iter().any(|prefix| name.starts_with(prefix));
    let kde = interfaces.as_ref().is_ok_and(|names| names.iter().any(plasma));
    match capability(interfaces) {
        AnnotationCapability::Unavailable { reason } if reason == NO_LAYER_SHELL => {
            AnnotationCapability::Unavailable { reason: ON_GNOME.into() }
        }
        AnnotationCapability::Available { .. } if kde => AnnotationCapability::Unavailable { reason: ON_KDE.into() },
        capability => capability,
    }
}

/// Reads the verdict from the globals the compositor advertises, so no surface is ever created.
pub(super) fn capability(interfaces: Result<BTreeSet<String>, PlatformError>) -> AnnotationCapability {
    let Ok(interfaces) = interfaces else { return super::unknown(NO_ANSWER) };
    let offers = |name: &str| interfaces.contains(name);
    let reason = if !offers(WlCompositor::interface().name) || !offers(WlShm::interface().name) {
        NO_SHM
    } else if !offers(ZwlrLayerShellV1::interface().name) {
        NO_LAYER_SHELL
    } else if !offers(WlOutput::interface().name) {
        NO_OUTPUT
    } else {
        return AnnotationCapability::Available { backend: BACKEND.into() };
    };
    AnnotationCapability::Unavailable { reason: reason.into() }
}

struct Output {
    output: WlOutput,
    global: u32,
    name: Option<String>,
    scale: i32,
}

#[derive(Default)]
struct State {
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    shell: Option<ZwlrLayerShellV1>,
    outputs: Vec<Output>,
    configure: Option<(u32, u32, u32)>,
    synced: bool,
    closed: bool,
    busy: [bool; 2],
    /// For a surface that takes input: the seat's devices, the last pointer position, the window
    /// pixels per surface point, and the input not yet taken.
    seat: Option<WlSeat>,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    at: (f64, f64),
    scale: f64,
    input: Option<Vec<Pointer>>,
}

impl Dispatch<WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_registry::Event::Global { name, interface, version } = event else { return };
        match interface.as_str() {
            "wl_compositor" => state.compositor = Some(registry.bind(name, version.min(4), qh, ())),
            "wl_shm" => state.shm = Some(registry.bind(name, 1, qh, ())),
            "zwlr_layer_shell_v1" => state.shell = Some(registry.bind(name, version.min(4), qh, ())),
            "wl_seat" if state.input.is_some() && state.seat.is_none() => {
                state.seat = Some(registry.bind(name, version.min(5), qh, ()))
            }
            "wl_output" => {
                let output = registry.bind(name, version.min(4), qh, state.outputs.len());
                state.outputs.push(Output { output, global: name, name: None, scale: 1 });
            }
            _ => {}
        }
    }
}

impl Dispatch<WlOutput, usize> for State {
    fn event(
        state: &mut Self,
        _: &WlOutput,
        event: wl_output::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(*index) else { return };
        match event {
            wl_output::Event::Name { name } => output.name = Some(name),
            wl_output::Event::Scale { factor } => output.scale = factor.max(1),
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(state: &mut Self, seat: &WlSeat, event: wl_seat::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
        let wl_seat::Event::Capabilities { capabilities } = event else { return };
        let capabilities = Capability::from_bits_truncate(capabilities.into());
        if capabilities.contains(Capability::Pointer) && state.pointer.is_none() {
            state.pointer = Some(seat.get_pointer(qh, ()));
        }
        if capabilities.contains(Capability::Keyboard) && state.keyboard.is_none() {
            state.keyboard = Some(seat.get_keyboard(qh, ()));
        }
    }
}

impl Dispatch<WlPointer, ()> for State {
    fn event(state: &mut Self, _: &WlPointer, event: wl_pointer::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        if let Some(pointer) = pointer_input(&mut state.at, state.scale, event) {
            state.input.get_or_insert_default().push(pointer);
        }
    }
}

impl Dispatch<WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Key { key: KEY_ESC, state: key_state, .. } = event
            && key_state == wayland_client::WEnum::Value(KeyState::Pressed)
        {
            state.input.get_or_insert_default().push(Pointer::Cancel);
        }
    }
}

/// What a pointer event means to the selection window, in window pixels: `at` follows the pointer
/// in surface points, which `scale` turns into pixels.
fn pointer_input(at: &mut (f64, f64), scale: f64, event: wl_pointer::Event) -> Option<Pointer> {
    let pixels = |(x, y): (f64, f64)| (x * scale, y * scale);
    match event {
        wl_pointer::Event::Enter { surface_x, surface_y, .. } => {
            *at = (surface_x, surface_y);
            None
        }
        wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
            *at = (surface_x, surface_y);
            let (x, y) = pixels(*at);
            Some(Pointer::Motion(x, y))
        }
        wl_pointer::Event::Button { button, state, .. } => {
            let pressed = state == wayland_client::WEnum::Value(ButtonState::Pressed);
            let (x, y) = pixels(*at);
            match (button, pressed) {
                (BTN_LEFT, true) => Some(Pointer::Press(x, y)),
                (BTN_LEFT, false) => Some(Pointer::Release(x, y)),
                (BTN_RIGHT, true) => Some(Pointer::Cancel),
                _ => None,
            }
        }
        _ => None,
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, ()> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                state.configure = Some((serial, width, height))
            }
            zwlr_layer_surface_v1::Event::Closed => state.closed = true,
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, usize> for State {
    fn event(
        state: &mut Self,
        _: &WlBuffer,
        event: wl_buffer::Event,
        index: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event {
            state.busy[*index] = false;
        }
    }
}

impl Dispatch<WlCallback, ()> for State {
    fn event(state: &mut Self, _: &WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
        state.synced = true;
    }
}

delegate_noop!(State: WlCompositor);
delegate_noop!(State: ignore WlShm);
delegate_noop!(State: WlShmPool);
delegate_noop!(State: ignore WlSurface);
delegate_noop!(State: WlRegion);
delegate_noop!(State: ZwlrLayerShellV1);

struct ShmMapping {
    ptr: *mut u8,
    len: usize,
}

// SAFETY: `ShmMapping` owns an exclusive writable mapping of a private unlinked tempfile
// owned by `LayerSurface` on the overlay thread.
unsafe impl Send for ShmMapping {}

impl ShmMapping {
    fn new(file: &File, len: usize) -> Option<Self> {
        if len == 0 {
            return None;
        }
        // SAFETY: `file` was sized to at least `len` bytes by `set_len` right before mapping.
        let ptr = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                len,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                file.as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            return None;
        }
        Some(Self { ptr: ptr.cast::<u8>(), len })
    }

    fn slice_mut(&mut self, offset: usize, len: usize) -> Option<&mut [u8]> {
        let end = offset.checked_add(len)?;
        if end > self.len {
            return None;
        }
        // SAFETY: `[offset, end)` is within the valid writable mapping owned by `&mut self`.
        Some(unsafe { std::slice::from_raw_parts_mut(self.ptr.add(offset), len) })
    }
}

impl Drop for ShmMapping {
    fn drop(&mut self) {
        // SAFETY: `self.ptr` and `self.len` come from a successful `libc::mmap`.
        unsafe {
            let _ = libc::munmap(self.ptr.cast(), self.len);
        }
    }
}

pub(super) struct LayerSurface {
    conn: Connection,
    queue: EventQueue<State>,
    state: State,
    surface: WlSurface,
    layer: ZwlrLayerSurfaceV1,
    fallback: (u32, u32),
    scale: u32,
    size: (usize, usize),
    grid: (usize, usize),
    mapping: Option<ShmMapping>,
    storage: Option<File>,
    buffers: Vec<WlBuffer>,
    buffer_dirty: [Vec<bool>; 2],
    unsent: bool,
}

impl LayerSurface {
    /// Opens the surface over `display`, or `None` when the compositor has no wlr-layer-shell.
    pub(super) fn open(display: &DisplayInfo) -> Result<Option<Self>, &'static str> {
        Self::open_on(Self::connect()?, display, Instant::now() + SETUP_TIMEOUT, Mode::Annotation)
    }

    /// Opens the surface for the on-screen mask tools over the output of `display` itself, never a
    /// lone other output, since its screen guards name that display; one that is `interactive`
    /// takes the pointer and keyboard.
    pub(super) fn open_as(display: &DisplayInfo, interactive: bool) -> Result<Option<Self>, &'static str> {
        let mode = if interactive { Mode::Selector } else { Mode::Border };
        Self::open_on(Self::connect()?, display, Instant::now() + SETUP_TIMEOUT, mode)
    }

    fn connect() -> Result<Connection, &'static str> {
        match crate::display::inherited_wayland_connection() {
            Some(conn) => Ok(conn),
            None => Connection::connect_to_env().map_err(|_| NO_COMPOSITOR),
        }
    }

    fn open_on(
        conn: Connection,
        display: &DisplayInfo,
        deadline: Instant,
        mode: Mode,
    ) -> Result<Option<Self>, &'static str> {
        let interactive = mode == Mode::Selector;
        let mut queue = conn.new_event_queue();
        let qh = queue.handle();
        conn.display().get_registry(&qh, ());
        let mut state = State { scale: 1.0, input: interactive.then(Vec::new), ..State::default() };
        for _ in 0..2 {
            roundtrip(&conn, &mut queue, &mut state, deadline)?;
        }
        let (Some(compositor), Some(_)) = (state.compositor.clone(), &state.shm) else {
            return Err(NO_SHM);
        };
        let Some(shell) = state.shell.clone() else {
            return Ok(None);
        };
        let matching = state
            .outputs
            .iter()
            .position(|o| o.global == display.id)
            .or_else(|| state.outputs.iter().position(|o| o.name.as_deref() == Some(display.name.as_str())));
        let output = match matching {
            Some(index) => &state.outputs[index],
            None if state.outputs.len() == 1 && mode == Mode::Annotation => &state.outputs[0],
            None if state.outputs.is_empty() => return Err(NO_OUTPUT),
            None => return Err(NO_MATCH),
        };
        let surface = compositor.create_surface(&qh, ());
        if !interactive {
            let region = compositor.create_region(&qh, ());
            surface.set_input_region(Some(&region));
            region.destroy();
        }
        let scale = if surface.version() >= 3 { output.scale.max(1) as u32 } else { 1 };
        if scale > 1 {
            surface.set_buffer_scale(scale as i32);
        }
        state.scale = f64::from(scale);
        let namespace = if interactive { SELECTOR_NAMESPACE } else { NAMESPACE };
        let layer = shell.get_layer_surface(&surface, Some(&output.output), Layer::Overlay, namespace.into(), &qh, ());
        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer.set_size(0, 0);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(if interactive {
            KeyboardInteractivity::Exclusive
        } else {
            KeyboardInteractivity::None
        });
        surface.commit();
        let fallback = (display.width, display.height);
        let mut opened = Self {
            conn,
            queue,
            state,
            surface,
            layer,
            fallback,
            scale,
            size: (0, 0),
            grid: (0, 0),
            mapping: None,
            storage: None,
            buffers: Vec::new(),
            buffer_dirty: [Vec::new(), Vec::new()],
            unsent: false,
        };
        while opened.state.configure.is_none() && !opened.state.closed {
            dispatch(&opened.conn, &mut opened.queue, &mut opened.state, deadline)?;
        }
        if opened.state.closed {
            return Err(CLOSED);
        }
        opened.configure()?;
        Ok(Some(opened))
    }

    fn flush(&mut self) -> Result<bool, &'static str> {
        self.unsent = match self.conn.flush() {
            Ok(()) => false,
            Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => true,
            Err(_) => return Err(LOST),
        };
        Ok(!self.unsent)
    }

    fn configure(&mut self) -> Result<bool, &'static str> {
        let Some((serial, width, height)) = self.state.configure.take() else { return Ok(false) };
        self.layer.ack_configure(serial);
        let width = if width == 0 { self.fallback.0 } else { width };
        let height = if height == 0 { self.fallback.1 } else { height };
        let size = ((width * self.scale) as usize, (height * self.scale) as usize);
        if size == self.size {
            return Ok(true);
        }
        for buffer in self.buffers.drain(..) {
            buffer.destroy();
        }
        let frame = size.0.checked_mul(size.1).and_then(|n| n.checked_mul(4)).ok_or(TOO_LARGE)?;
        let total = i32::try_from(frame * 2).map_err(|_| TOO_LARGE)?;
        let storage = tempfile::tempfile().map_err(|_| NO_BUFFER)?;
        storage.set_len(total as u64).map_err(|_| NO_BUFFER)?;
        let mapping = ShmMapping::new(&storage, total as usize).ok_or(NO_BUFFER)?;
        let qh = self.queue.handle();
        let shm = self.state.shm.as_ref().ok_or(NO_SHM)?;
        let pool = shm.create_pool(storage.as_fd(), total, &qh, ());
        let (w, h, stride) = (size.0 as i32, size.1 as i32, size.0 as i32 * 4);
        self.buffers = (0..2)
            .map(|i| pool.create_buffer(i * frame as i32, w, h, stride, Format::Argb8888, &qh, i as usize))
            .collect();
        pool.destroy();
        let grid = (size.0.div_ceil(TILE_SIZE), size.1.div_ceil(TILE_SIZE));
        self.state.busy = [false; 2];
        self.mapping = Some(mapping);
        self.storage = Some(storage);
        self.size = size;
        self.grid = grid;
        self.buffer_dirty = [vec![false; grid.0 * grid.1], vec![false; grid.0 * grid.1]];
        Ok(true)
    }
}

fn roundtrip(
    conn: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
) -> Result<(), &'static str> {
    state.synced = false;
    conn.display().sync(&queue.handle(), ());
    while !state.synced {
        dispatch(conn, queue, state, deadline)?;
    }
    Ok(())
}

/// Reads and handles the events that arrive by `deadline`, and fails once it passes with none.
pub(super) fn dispatch<S: 'static>(
    conn: &Connection,
    queue: &mut EventQueue<S>,
    state: &mut S,
    deadline: Instant,
) -> Result<(), &'static str> {
    queue.dispatch_pending(state).map_err(|_| LOST)?;
    match conn.flush() {
        Ok(()) => {}
        Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => {}
        Err(_) => return Err(LOST),
    }
    if let Some(guard) = queue.prepare_read() {
        poll_fd_io_cancellable(guard.connection_fd().as_raw_fd(), libc::POLLIN, deadline, None)
            .map_err(|e| if e.kind() == io::ErrorKind::TimedOut { SLOW } else { LOST })?;
        read(guard)?;
    }
    queue.dispatch_pending(state).map_err(|_| LOST)?;
    Ok(())
}

/// Handles the events already sent, without waiting for more.
pub(super) fn dispatch_ready<S: 'static>(queue: &mut EventQueue<S>, state: &mut S) -> Result<(), &'static str> {
    queue.dispatch_pending(state).map_err(|_| LOST)?;
    if let Some(guard) = queue.prepare_read() {
        let fd = guard.connection_fd().as_raw_fd();
        if poll_fd_io_cancellable(fd, libc::POLLIN, Instant::now() + Duration::from_millis(1), None).is_ok() {
            read(guard)?;
        }
    }
    queue.dispatch_pending(state).map_err(|_| LOST)?;
    Ok(())
}

fn read(guard: ReadEventsGuard) -> Result<(), &'static str> {
    match guard.read() {
        Ok(_) => Ok(()),
        Err(WaylandError::Io(e)) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
        Err(_) => Err(LOST),
    }
}

impl Surface for LayerSurface {
    fn size(&self) -> (usize, usize) {
        self.size
    }

    fn scale(&self) -> f64 {
        f64::from(self.scale)
    }

    fn take_input(&mut self) -> Vec<Pointer> {
        self.state.input.as_mut().map(std::mem::take).unwrap_or_default()
    }

    fn pump(&mut self) -> Result<bool, &'static str> {
        dispatch_ready(&mut self.queue, &mut self.state)?;
        if self.state.closed {
            return Err(CLOSED);
        }
        if self.unsent {
            self.flush()?;
        }
        self.configure()
    }

    fn present(&mut self, sheet: &Sheet, dirty: &[Rect]) -> Result<bool, &'static str> {
        if self.unsent && !self.flush()? {
            return Ok(false);
        }
        let Some(index) = (0..2).find(|&i| !self.state.busy[i]) else { return Ok(false) };
        if sheet.width() != self.size.0 || sheet.height() != self.size.1 {
            return Ok(false);
        }
        let Some(mapping) = self.mapping.as_mut() else { return Ok(false) };
        let (width, height) = self.size;
        let (tiles_x, tiles_y) = self.grid;
        for buf_dirty in &mut self.buffer_dirty {
            for &rect in dirty {
                mark_rect_tiles(buf_dirty, tiles_x, tiles_y, rect);
            }
        }
        let damage = coalesce_tile_mask(&self.buffer_dirty[index], tiles_x, tiles_y, width, height);
        self.buffer_dirty[index].fill(false);
        if damage.is_empty() {
            return Ok(true);
        }
        let frame_bytes = width * height * 4;
        let Some(dst_bytes) = mapping.slice_mut(index * frame_bytes, frame_bytes) else {
            return Err(NO_BUFFER);
        };
        let src_pixels = sheet.rgba().as_chunks::<4>().0;
        let dst_pixels = dst_bytes.as_chunks_mut::<4>().0;
        for &rect in &damage {
            for y in rect.y..rect.y + rect.height {
                let start = y * width + rect.x;
                let end = start + rect.width;
                for (dst, &[r, g, b, a]) in dst_pixels[start..end].iter_mut().zip(&src_pixels[start..end]) {
                    *dst = [b, g, r, a];
                }
            }
        }
        self.surface.attach(Some(&self.buffers[index]), 0, 0);
        if self.surface.version() >= 4 {
            for &rect in &damage {
                self.surface.damage_buffer(rect.x as i32, rect.y as i32, rect.width as i32, rect.height as i32);
            }
        } else {
            let scale = self.scale.max(1) as usize;
            for &rect in &damage {
                let lx0 = rect.x / scale;
                let ly0 = rect.y / scale;
                let lx1 = (rect.x + rect.width).div_ceil(scale);
                let ly1 = (rect.y + rect.height).div_ceil(scale);
                self.surface.damage(lx0 as i32, ly0 as i32, (lx1 - lx0) as i32, (ly1 - ly0) as i32);
            }
        }
        self.surface.commit();
        self.state.busy[index] = true;
        let _ = self.flush()?;
        Ok(true)
    }
}

impl Drop for LayerSurface {
    fn drop(&mut self) {
        for buffer in self.buffers.drain(..) {
            buffer.destroy();
        }
        if let Some(pointer) = self.state.pointer.take().filter(|pointer| pointer.version() >= 3) {
            pointer.release();
        }
        if let Some(keyboard) = self.state.keyboard.take().filter(|keyboard| keyboard.version() >= 3) {
            keyboard.release();
        }
        if let Some(seat) = self.state.seat.take().filter(|seat| seat.version() >= 5) {
            seat.release();
        }
        self.layer.destroy();
        self.surface.destroy();
        let _ = self.conn.flush();
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};
    use std::os::unix::net::UnixStream;

    use super::*;

    fn message(object: u32, opcode: u32, args: &[u8]) -> Vec<u8> {
        let mut bytes = object.to_ne_bytes().to_vec();
        bytes.extend_from_slice(&(((8 + args.len()) as u32) << 16 | opcode).to_ne_bytes());
        bytes.extend_from_slice(args);
        bytes
    }

    fn global(name: u32, interface: &str, version: u32) -> Vec<u8> {
        let mut args = name.to_ne_bytes().to_vec();
        args.extend_from_slice(&(interface.len() as u32 + 1).to_ne_bytes());
        args.extend_from_slice(interface.as_bytes());
        args.resize(args.len() + (interface.len() + 1).div_ceil(4) * 4 - interface.len(), 0);
        args.extend_from_slice(&version.to_ne_bytes());
        args
    }

    /// Answers registry and sync requests, and returns every request as its object and opcode.
    fn serve(mut stream: UnixStream, globals: &[(&str, u32)]) -> Vec<(u32, u32)> {
        let mut requests = Vec::new();
        let mut header = [0; 8];
        while stream.read_exact(&mut header).is_ok() {
            let object = u32::from_ne_bytes(header[..4].try_into().unwrap());
            let word = u32::from_ne_bytes(header[4..].try_into().unwrap());
            let mut body = vec![0; (word >> 16) as usize - 8];
            if stream.read_exact(&mut body).is_err() {
                break;
            }
            requests.push((object, word & 0xffff));
            let id = || u32::from_ne_bytes(body[..4].try_into().unwrap());
            let replies = match (object, word & 0xffff) {
                (1, 1) => globals
                    .iter()
                    .zip(1..)
                    .flat_map(|(&(interface, version), name)| message(id(), 0, &global(name, interface, version)))
                    .collect(),
                (1, 0) => [message(id(), 0, &0u32.to_ne_bytes()), message(1, 1, &id().to_ne_bytes())].concat(),
                _ => Vec::new(),
            };
            if stream.write_all(&replies).is_err() {
                break;
            }
        }
        requests
    }

    const GET_REGISTRY: (u32, u32) = (1, 1);
    const SYNC: (u32, u32) = (1, 0);
    const GNOME: [(&str, u32); 4] = [("wl_compositor", 4), ("wl_shm", 1), ("wl_output", 4), ("xdg_wm_base", 2)];
    const SWAY: [(&str, u32); 5] =
        [("wl_compositor", 4), ("wl_shm", 1), ("wl_output", 4), ("xdg_wm_base", 2), ("zwlr_layer_shell_v1", 4)];

    fn probe(globals: &'static [(&'static str, u32)]) -> (AnnotationCapability, Vec<(u32, u32)>) {
        let (client, server) = UnixStream::pair().unwrap();
        let compositor = std::thread::spawn(move || serve(server, globals));
        let conn = Connection::from_socket(client).unwrap();
        let interfaces = crate::display::advertised_wayland_interfaces_on(conn, Instant::now() + SETUP_TIMEOUT);
        (capability(interfaces), compositor.join().unwrap())
    }

    #[test]
    fn gnome_reports_no_layer_shell_without_creating_a_surface() {
        let (capability, requests) = probe(&GNOME);
        assert_eq!(capability, AnnotationCapability::Unavailable { reason: NO_LAYER_SHELL.into() });
        assert_eq!(requests, [GET_REGISTRY, SYNC], "the probe must bind nothing, so it cannot open a window");
    }

    #[test]
    fn layer_shell_compositors_report_the_overlay_backend_without_creating_a_surface() {
        let (capability, requests) = probe(&SWAY);
        assert_eq!(capability, AnnotationCapability::Available { backend: BACKEND.into() });
        assert_eq!(requests, [GET_REGISTRY, SYNC]);
    }

    #[test]
    fn compositors_missing_buffers_or_outputs_are_unavailable() {
        let offered = |names: &[&str]| Ok(names.iter().map(|name| name.to_string()).collect());
        let unavailable = |reason: &str| AnnotationCapability::Unavailable { reason: reason.into() };
        assert_eq!(capability(offered(&["wl_compositor", "zwlr_layer_shell_v1", "wl_output"])), unavailable(NO_SHM));
        assert_eq!(capability(offered(&["wl_compositor", "wl_shm", "zwlr_layer_shell_v1"])), unavailable(NO_OUTPUT));
    }

    #[test]
    fn silent_compositors_leave_the_capability_unknown() {
        let (client, _server) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let started = Instant::now();
        let interfaces = crate::display::advertised_wayland_interfaces_on(conn, started + Duration::from_millis(100));
        assert_eq!(capability(interfaces), AnnotationCapability::Unknown { reason: NO_ANSWER.into() });
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn compositors_without_layer_shell_get_no_window() {
        let (client, server) = UnixStream::pair().unwrap();
        let globals = [("wl_compositor", 4), ("wl_shm", 1), ("wl_output", 4), ("xdg_wm_base", 2)];
        let compositor = std::thread::spawn(move || serve(server, &globals));
        let display = DisplayInfo {
            id: 1,
            name: "Meta-0".into(),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            scale_factor: 1.0,
            is_primary: true,
        };
        let conn = Connection::from_socket(client).unwrap();
        let opened = LayerSurface::open_on(conn, &display, Instant::now() + SETUP_TIMEOUT, Mode::Annotation).unwrap();
        assert!(opened.is_none(), "opened a layer surface without wlr-layer-shell");
        compositor.join().unwrap();
    }

    #[test]
    fn mask_tools_never_fall_back_to_another_lone_output() {
        let gone = DisplayInfo {
            id: 99,
            name: "DP-2".into(),
            x: 0,
            y: 0,
            width: 1280,
            height: 720,
            scale_factor: 1.0,
            is_primary: true,
        };
        for mode in [Mode::Selector, Mode::Border] {
            let (client, server) = UnixStream::pair().unwrap();
            let compositor = std::thread::spawn(move || serve(server, &SWAY));
            let conn = Connection::from_socket(client).unwrap();
            let opened = LayerSurface::open_on(conn, &gone, Instant::now() + SETUP_TIMEOUT, mode);
            assert_eq!(opened.err(), Some(NO_MATCH), "{mode:?} opened on an output its guards do not name");
            compositor.join().unwrap();
        }
    }

    #[test]
    fn silent_compositors_time_out() {
        let (client, _server) = UnixStream::pair().unwrap();
        let display = DisplayInfo {
            id: 1,
            name: "HEADLESS-1".into(),
            x: 0,
            y: 0,
            width: 64,
            height: 64,
            scale_factor: 1.0,
            is_primary: true,
        };
        let conn = Connection::from_socket(client).unwrap();
        let started = Instant::now();
        let error = LayerSurface::open_on(conn, &display, started + Duration::from_millis(100), Mode::Annotation)
            .err()
            .unwrap();
        assert_eq!(error, SLOW);
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn mask_tools_run_only_on_wlroots_compositors() {
        let offered = |names: &[&str]| Ok(names.iter().map(|name| name.to_string()).collect());
        let base = ["wl_compositor", "wl_shm", "wl_output", "xdg_wm_base"];
        let sway = [
            &base[..],
            &["zwlr_layer_shell_v1", "zwlr_screencopy_manager_v1", "org_kde_kwin_server_decoration_manager"],
        ]
        .concat();
        let kde = [&sway[..], &["org_kde_plasma_shell"]].concat();
        let kwin = [&sway[..], &["kde_output_device_v2"]].concat();
        assert_eq!(screen_capability(offered(&sway)), AnnotationCapability::Available { backend: BACKEND.into() });
        assert_eq!(screen_capability(offered(&kde)), AnnotationCapability::Unavailable { reason: ON_KDE.into() });
        assert_eq!(screen_capability(offered(&kwin)), AnnotationCapability::Unavailable { reason: ON_KDE.into() });
        assert_eq!(screen_capability(offered(&base)), AnnotationCapability::Unavailable { reason: ON_GNOME.into() });
        assert!(matches!(
            screen_capability(Err(PlatformError::Capture("gone".into()))),
            AnnotationCapability::Unknown { .. }
        ));
    }

    #[test]
    fn the_selector_reads_pointer_points_as_window_pixels() {
        use wayland_client::WEnum;

        let mut at = (0.0, 0.0);
        let button =
            |button, state| wl_pointer::Event::Button { serial: 1, time: 0, button, state: WEnum::Value(state) };
        assert_eq!(
            pointer_input(&mut at, 2.0, wl_pointer::Event::Motion { time: 0, surface_x: 10.5, surface_y: 20.0 }),
            Some(Pointer::Motion(21.0, 40.0))
        );
        assert_eq!(
            pointer_input(&mut at, 2.0, button(BTN_LEFT, ButtonState::Pressed)),
            Some(Pointer::Press(21.0, 40.0))
        );
        assert_eq!(
            pointer_input(&mut at, 2.0, wl_pointer::Event::Motion { time: 0, surface_x: 100.0, surface_y: 50.0 }),
            Some(Pointer::Motion(200.0, 100.0))
        );
        assert_eq!(
            pointer_input(&mut at, 2.0, button(BTN_LEFT, ButtonState::Released)),
            Some(Pointer::Release(200.0, 100.0))
        );
        assert_eq!(pointer_input(&mut at, 1.0, button(BTN_RIGHT, ButtonState::Pressed)), Some(Pointer::Cancel));
        assert_eq!(pointer_input(&mut at, 1.0, button(BTN_RIGHT, ButtonState::Released)), None);
        assert_eq!(
            pointer_input(&mut at, 1.0, button(0x112, ButtonState::Pressed)),
            None,
            "the middle button does nothing"
        );
    }
}
