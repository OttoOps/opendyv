use std::collections::BTreeSet;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::FileExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use ab_glyph::{Font as _, FontRef, PxScale, ScaleFont as _, point};
use wayland_client::backend::{ObjectId, WaylandError};
use wayland_client::protocol::{
    wl_buffer::{self, WlBuffer},
    wl_callback::{self, WlCallback},
    wl_compositor::WlCompositor,
    wl_keyboard::{self, KeyState, KeymapFormat, WlKeyboard},
    wl_output::{self, WlOutput},
    wl_pointer::{self, ButtonState, WlPointer},
    wl_registry::{self, WlRegistry},
    wl_seat::{self, Capability, WlSeat},
    wl_shm::{Format, WlShm},
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle, WEnum, delegate_noop};
use wayland_protocols::xdg::xdg_output::zv1::client::{
    zxdg_output_manager_v1::ZxdgOutputManagerV1,
    zxdg_output_v1::{self, ZxdgOutputV1},
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, Anchor, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};
use xkbcommon::xkb;

use super::fallback::{collect_picker_fallback, is_disallowed_identity_char};
use super::{
    PickError, PickOptions, PickOutcome, PickerCancellation, UNSUPPORTED_WAYLAND_REASON, resolve_sway_overlay_click,
    resolve_top_level_target,
};
use crate::display::{DisplayInfo, has_nonempty_env, inherited_wayland_connection, poll_fd_io_cancellable};
use crate::window_tracking::{
    SwayWindowTracker, WindowId, WindowRect, WindowSnapshot, WindowSource, WindowTracker, WindowType,
};

const NAMESPACE: &str = "opendyv-window-picker";
const SETUP_TIMEOUT: Duration = Duration::from_secs(3);
const RELEASE_TIMEOUT: Duration = Duration::from_millis(500);
const POLL_SLICE: Duration = Duration::from_millis(50);
const MAX_KEYMAP_BYTES: u32 = 4 * 1024 * 1024;
const MAX_LABEL_CHARS: usize = 64;
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const KEY_ESC: u32 = 1;
const CURSOR_SIZE: usize = 24;
const CURSOR_HOTSPOT: i32 = 12;
const NO_LAYER_SHELL_REASON: &str =
    "this Wayland compositor does not advertise wlr-layer-shell, so global click-to-target selection is unavailable";

// Opaque XRGB8888 (BGRX little-endian) palette for the Sway tracked-window overlay.
// Every pixel is opaque so untracked xdg_popup and layer-shell surfaces cannot show through.
const BACKDROP_COLOR: [u8; 4] = [0x1e, 0x16, 0x12, 0xff];
const CARD_FILL: [u8; 4] = [0x36, 0x27, 0x20, 0xff];
const CARD_BORDER: [u8; 4] = [0x78, 0x60, 0x52, 0xff];
const HOVER_FILL: [u8; 4] = [0x1a, 0x28, 0x3b, 0xff];
const HOVER_BORDER: [u8; 4] = [0x00, 0x98, 0xff, 0xff];
const AMBIGUOUS_FILL: [u8; 4] = [0x2a, 0x24, 0x26, 0xff];
const AMBIGUOUS_BORDER: [u8; 4] = [0x70, 0x66, 0x66, 0xff];
const TEXT_PRIMARY_BGR: [u8; 3] = [0xf4, 0xf2, 0xf0];
const TEXT_SECONDARY_BGR: [u8; 3] = [0xc2, 0xb8, 0xb0];

#[derive(Debug)]
enum WaitError {
    Cancelled,
    Pick(PickError),
}

pub(super) fn pick_session(options: PickOptions) -> Result<PickOutcome, PickError> {
    if options.is_cancelled() {
        return Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted));
    }
    if !has_nonempty_env("SWAYSOCK") {
        return Ok(PickOutcome::Unsupported(collect_picker_fallback(UNSUPPORTED_WAYLAND_REASON)));
    }
    let Ok(tracker) = SwayWindowTracker::from_env() else {
        return Ok(PickOutcome::Unsupported(collect_picker_fallback(UNSUPPORTED_WAYLAND_REASON)));
    };
    let conn = match inherited_wayland_connection() {
        Some(conn) => conn,
        None => Connection::connect_to_env()
            .map_err(|err| PickError::Connection(format!("cannot reach the Wayland compositor: {err}")))?,
    };
    pick_on(conn, tracker, options, true)
}

pub(super) fn pick_target(
    sway_socket: &Path,
    wayland_socket: &Path,
    displays: Vec<DisplayInfo>,
    options: PickOptions,
) -> Result<PickOutcome, PickError> {
    if options.is_cancelled() {
        return Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted));
    }
    let stream = UnixStream::connect(wayland_socket)
        .map_err(|err| PickError::Connection(format!("cannot connect to the Wayland socket: {err}")))?;
    let conn = Connection::from_socket(stream)
        .map_err(|err| PickError::Connection(format!("cannot initialize the Wayland connection: {err}")))?;
    let tracker = SwayWindowTracker::new(sway_socket, wayland_socket, displays);
    pick_on(conn, tracker, options, false)
}

fn pick_on(
    conn: Connection,
    tracker: SwayWindowTracker,
    mut options: PickOptions,
    fallback_on_initial_tracker_error: bool,
) -> Result<PickOutcome, PickError> {
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    let _registry = conn.display().get_registry(&qh, ());

    let mut state = State::new(None);
    let setup_deadline = Instant::now() + SETUP_TIMEOUT;
    match roundtrip(&conn, &mut queue, &mut state, setup_deadline, options.cancel_ref()) {
        Ok(()) => {}
        Err(WaitError::Cancelled) => return Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted)),
        Err(WaitError::Pick(err)) => return Err(err),
    }

    // Check compositor layer-shell support before touching $SWAYSOCK so a stale SWAYSOCK in
    // GNOME/KDE still degrades cleanly to the unsupported-compositor fallback.
    let Some(shell) = state.shell.clone() else {
        return Ok(PickOutcome::Unsupported(collect_picker_fallback(NO_LAYER_SHELL_REASON)));
    };
    let (Some(compositor), Some(shm)) = (state.compositor.clone(), state.shm.clone()) else {
        return Err(PickError::Protocol("the Wayland compositor offers no wl_compositor or wl_shm".into()));
    };
    if state.outputs.is_empty() {
        return Err(PickError::Connection("the Wayland compositor offers no output".into()));
    }

    // Validate Sway IPC before creating any overlay surfaces so a stray or stale $SWAYSOCK
    // degrades cleanly without taking input focus.
    let initial_query = match tracker.query() {
        Ok(query) => query,
        Err(err) if fallback_on_initial_tracker_error => {
            return Ok(PickOutcome::Unsupported(collect_picker_fallback(format!(
                "{UNSUPPORTED_WAYLAND_REASON} ({err})"
            ))));
        }
        Err(err) => return Err(PickError::Tracker(err)),
    };
    let initial_snapshot = WindowSnapshot::new(0, initial_query).map_err(|err| PickError::Tracker(err.to_string()))?;
    state.displayed_snapshot = Some(initial_snapshot);

    if let Some(manager) = state.xdg_output_manager.clone() {
        for (idx, output) in state.outputs.iter_mut().enumerate() {
            output.xdg_output = Some(manager.get_xdg_output(&output.output, &qh, idx));
        }
    }
    match roundtrip(&conn, &mut queue, &mut state, setup_deadline, options.cancel_ref()) {
        Ok(()) => {}
        Err(WaitError::Cancelled) => return Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted)),
        Err(WaitError::Pick(err)) => return Err(err),
    }

    state.cursor = create_crosshair_cursor(&compositor, &shm, &qh);

    for (idx, output) in state.outputs.iter_mut().enumerate() {
        let surface = compositor.create_surface(&qh, ());
        let layer = shell.get_layer_surface(&surface, Some(&output.output), Layer::Overlay, NAMESPACE.into(), &qh, idx);
        layer.set_anchor(Anchor::Top | Anchor::Bottom | Anchor::Left | Anchor::Right);
        layer.set_size(0, 0);
        layer.set_exclusive_zone(-1);
        layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
        surface.commit();
        output.surface_id = Some(surface.id());
        output.surface = Some(surface);
        output.layer = Some(layer);
    }

    let guard = WaylandPickerGuard { conn: &conn, queue: &mut queue, state: &mut state };

    // Wait for every output's layer surface to receive its initial configure event.
    while !guard.state.all_outputs_configured() && !guard.state.closed {
        if options.is_cancelled() {
            return Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted));
        }
        match dispatch_once(guard.conn, guard.queue, guard.state, setup_deadline, options.cancel_ref()) {
            Ok(()) => {}
            Err(WaitError::Cancelled) => return Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted)),
            Err(WaitError::Pick(err)) => return Err(err),
        }
    }
    if guard.state.closed {
        return Ok(PickOutcome::Cancelled(PickerCancellation::CompositorClosed));
    }

    let qh = guard.queue.handle();
    guard.state.present_configured_outputs(&shm, &qh)?;
    match roundtrip(guard.conn, guard.queue, guard.state, setup_deadline, options.cancel_ref()) {
        Ok(()) => {}
        Err(WaitError::Cancelled) => return Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted)),
        Err(WaitError::Pick(err)) => return Err(err),
    }

    options.notify_ready();

    let pick_deadline = options.timeout.map(|timeout| Instant::now() + timeout);
    let mut holds = InputHoldState::default();

    let result = loop {
        if options.is_cancelled() {
            if !holds.any_held() {
                break Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted));
            }
            holds.set_pending(Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted)));
        }
        let now = Instant::now();
        if let Some(until) = pick_deadline
            && !holds.has_pending()
            && now >= until
        {
            break Err(PickError::TimedOut);
        }

        // Drain any newly arrived actions from dispatched Wayland events.
        let mut finished = false;
        while let Some(action) = guard.state.actions.pop_front() {
            match action {
                Action::Closed => {
                    if !holds.has_pending() {
                        holds.set_pending(Ok(PickOutcome::Cancelled(PickerCancellation::CompositorClosed)));
                    }
                    finished = true;
                    break;
                }
                Action::PointerButton { seat_idx, button, pressed, global_pos } => {
                    if pressed {
                        holds.press_button(seat_idx, button);
                        if !holds.has_pending() {
                            match button {
                                BTN_LEFT => {
                                    // Record both outcomes and tracker errors in `holds` so the
                                    // overlay stays active until the matching ButtonRelease arrives.
                                    let resolved = match (global_pos, guard.state.displayed_snapshot.as_ref()) {
                                        (Some((gx, gy)), Some(displayed)) => tracker
                                            .query()
                                            .map_err(PickError::Tracker)
                                            .and_then(|query| {
                                                WindowSnapshot::new(0, query)
                                                    .map_err(|err| PickError::Tracker(err.to_string()))
                                            })
                                            .map(|live| resolve_sway_overlay_click(displayed, &live, gx, gy)),
                                        _ => Ok(PickOutcome::NoTarget {
                                            reason: "pointer position was unavailable when selecting a window".into(),
                                        }),
                                    };
                                    holds.set_pending(resolved);
                                }
                                BTN_RIGHT => {
                                    holds.set_pending(Ok(PickOutcome::Cancelled(PickerCancellation::RightClick)));
                                }
                                _ => {}
                            }
                        }
                    } else if holds.release_button(seat_idx, button) {
                        finished = true;
                        break;
                    }
                }
                Action::EscapeKey { seat_idx, key, pressed } => {
                    if pressed {
                        holds.press_escape(seat_idx, key);
                        if !holds.has_pending() {
                            holds.set_pending(Ok(PickOutcome::Cancelled(PickerCancellation::Escape)));
                        }
                    } else if holds.release_escape(seat_idx, key) {
                        finished = true;
                        break;
                    }
                }
                Action::SeatPointerLost { seat_idx } => {
                    if holds.clear_seat_pointer(seat_idx) {
                        finished = true;
                        break;
                    }
                }
                Action::SeatKeyboardLost { seat_idx } => {
                    if holds.clear_seat_keyboard(seat_idx) {
                        finished = true;
                        break;
                    }
                }
                Action::HoverMoved { seat_idx } => {
                    if !holds.has_pending() {
                        let _ = guard.state.update_hover_highlight(seat_idx, &shm, &qh);
                    }
                }
                Action::BufferReleased => {
                    if !holds.has_pending() {
                        let _ = guard.state.commit_repaint(&shm, &qh);
                    }
                }
                Action::OutputReconfigured => {
                    let _ = guard.state.present_configured_outputs(&shm, &qh);
                }
            }
        }
        if finished {
            break holds.take_pending().unwrap_or(Ok(PickOutcome::Cancelled(PickerCancellation::Escape)));
        }

        let mut wait_until = Instant::now() + POLL_SLICE;
        if let Some(until) = pick_deadline
            && !holds.has_pending()
        {
            wait_until = wait_until.min(until);
        }

        let poll_cancel = (!holds.any_held()).then(|| options.cancel_ref()).flatten();
        match dispatch_once(guard.conn, guard.queue, guard.state, wait_until, poll_cancel) {
            Ok(()) => {}
            Err(WaitError::Cancelled) => {
                if !holds.any_held() {
                    break Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted));
                }
                holds.set_pending(Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted)));
            }
            Err(WaitError::Pick(PickError::TimedOut)) => {}
            Err(WaitError::Pick(err)) => break Err(err),
        }
    };

    drop(guard);
    result
}

struct WaylandPickerGuard<'a> {
    conn: &'a Connection,
    queue: &'a mut EventQueue<State>,
    state: &'a mut State,
}

impl Drop for WaylandPickerGuard<'_> {
    fn drop(&mut self) {
        self.state.destroy_all();
        let _ = self.conn.flush();
        // Bounded sync so the compositor unmaps the exclusive overlay surfaces before we return.
        let _ = roundtrip(self.conn, self.queue, self.state, Instant::now() + RELEASE_TIMEOUT, None);
    }
}

#[derive(Default)]
struct InputHoldState {
    held_buttons: BTreeSet<(usize, u32)>,
    held_escapes: BTreeSet<(usize, u32)>,
    pending: Option<Result<PickOutcome, PickError>>,
}

impl InputHoldState {
    fn has_pending(&self) -> bool {
        self.pending.is_some()
    }

    fn any_held(&self) -> bool {
        !self.held_buttons.is_empty() || !self.held_escapes.is_empty()
    }

    fn set_pending(&mut self, outcome: Result<PickOutcome, PickError>) {
        self.pending = Some(outcome);
    }

    fn take_pending(&mut self) -> Option<Result<PickOutcome, PickError>> {
        self.pending.take()
    }

    fn is_ready_to_finish(&self) -> bool {
        self.pending.is_some() && !self.any_held()
    }

    fn press_button(&mut self, seat_idx: usize, button: u32) {
        self.held_buttons.insert((seat_idx, button));
    }

    /// Releases `(seat_idx, button)` and returns `true` only once a decision is pending and every
    /// held mouse button and Escape key across all seats has been released.
    fn release_button(&mut self, seat_idx: usize, button: u32) -> bool {
        self.held_buttons.remove(&(seat_idx, button));
        self.is_ready_to_finish()
    }

    fn press_escape(&mut self, seat_idx: usize, key: u32) {
        self.held_escapes.insert((seat_idx, key));
    }

    fn release_escape(&mut self, seat_idx: usize, key: u32) -> bool {
        self.held_escapes.remove(&(seat_idx, key));
        self.is_ready_to_finish()
    }

    fn clear_seat_pointer(&mut self, seat_idx: usize) -> bool {
        self.held_buttons.retain(|&(seat, _)| seat != seat_idx);
        self.is_ready_to_finish()
    }

    fn clear_seat_keyboard(&mut self, seat_idx: usize) -> bool {
        self.held_escapes.retain(|&(seat, _)| seat != seat_idx);
        self.is_ready_to_finish()
    }
}

enum Action {
    Closed,
    PointerButton { seat_idx: usize, button: u32, pressed: bool, global_pos: Option<(i32, i32)> },
    EscapeKey { seat_idx: usize, key: u32, pressed: bool },
    SeatPointerLost { seat_idx: usize },
    SeatKeyboardLost { seat_idx: usize },
    HoverMoved { seat_idx: usize },
    BufferReleased,
    OutputReconfigured,
}

struct OutputSlot {
    output: WlOutput,
    xdg_output: Option<ZxdgOutputV1>,
    logical_x: i32,
    logical_y: i32,
    logical_w: u32,
    logical_h: u32,
    geometry_x: i32,
    geometry_y: i32,
    has_xdg_pos: bool,
    surface: Option<WlSurface>,
    surface_id: Option<ObjectId>,
    layer: Option<ZwlrLayerSurfaceV1>,
    pending_configure: Option<(u32, u32, u32)>,
    configured: bool,
    width: u32,
    height: u32,
    storage: Option<File>,
    buffers: Vec<WlBuffer>,
    busy: [bool; 2],
    needs_repaint: bool,
}

impl OutputSlot {
    fn origin(&self) -> (i32, i32) {
        if self.has_xdg_pos { (self.logical_x, self.logical_y) } else { (self.geometry_x, self.geometry_y) }
    }

    fn bounds(&self) -> WindowRect {
        let (x, y) = self.origin();
        let w = if self.width > 0 { self.width } else { self.logical_w };
        let h = if self.height > 0 { self.height } else { self.logical_h };
        WindowRect::new(x, y, w, h)
    }

    fn destroy(&mut self) {
        for buffer in self.buffers.drain(..) {
            buffer.destroy();
        }
        self.storage = None;
        if let Some(layer) = self.layer.take() {
            layer.destroy();
        }
        if let Some(surface) = self.surface.take() {
            surface.destroy();
        }
        if let Some(xdg) = self.xdg_output.take() {
            xdg.destroy();
        }
        if self.output.version() >= 3 {
            self.output.release();
        }
    }
}

struct CursorAssets {
    surface: WlSurface,
    buffer: WlBuffer,
    _storage: File,
}

impl CursorAssets {
    fn destroy(self) {
        self.buffer.destroy();
        self.surface.destroy();
    }
}

#[derive(Default)]
struct SeatPointerState {
    active_output: Option<usize>,
    surface_pos: Option<(f64, f64)>,
}

impl SeatPointerState {
    fn global_pos(&self, output_origins: &[(i32, i32)]) -> Option<(i32, i32)> {
        let idx = self.active_output?;
        let (sx, sy) = self.surface_pos?;
        let &(ox, oy) = output_origins.get(idx)?;
        Some((ox.saturating_add(sx.floor() as i32), oy.saturating_add(sy.floor() as i32)))
    }
}

struct SeatSlot {
    seat: WlSeat,
    pointer: Option<WlPointer>,
    keyboard: Option<WlKeyboard>,
    pointer_state: SeatPointerState,
    xkb_state: Option<xkb::State>,
}

impl SeatSlot {
    fn is_escape(&self, evdev_key: u32) -> bool {
        if let Some(state) = &self.xkb_state {
            let keycode = xkb::Keycode::new(evdev_key.saturating_add(8));
            return state.key_get_one_sym(keycode) == xkb::Keysym::Escape;
        }
        evdev_key == KEY_ESC
    }

    fn destroy(&mut self) {
        if let Some(pointer) = self.pointer.take()
            && pointer.version() >= 3
        {
            pointer.release();
        }
        if let Some(keyboard) = self.keyboard.take()
            && keyboard.version() >= 3
        {
            keyboard.release();
        }
        if self.seat.version() >= 5 {
            self.seat.release();
        }
    }
}

struct State {
    compositor: Option<WlCompositor>,
    shm: Option<WlShm>,
    shell: Option<ZwlrLayerShellV1>,
    xdg_output_manager: Option<ZxdgOutputManagerV1>,
    outputs: Vec<OutputSlot>,
    seats: Vec<SeatSlot>,
    cursor: Option<CursorAssets>,
    /// Frozen snapshot painted on the opaque overlay before `on_ready`. Never silently replaced
    /// while picking, so clicks are always verified against what the user actually saw.
    displayed_snapshot: Option<WindowSnapshot>,
    hovered_window: Option<WindowId>,
    fonts: Option<OverlayFonts>,
    synced: bool,
    closed: bool,
    actions: std::collections::VecDeque<Action>,
}

impl State {
    fn new(initial_snapshot: Option<WindowSnapshot>) -> Self {
        Self {
            compositor: None,
            shm: None,
            shell: None,
            xdg_output_manager: None,
            outputs: Vec::new(),
            seats: Vec::new(),
            cursor: None,
            displayed_snapshot: initial_snapshot,
            hovered_window: None,
            fonts: OverlayFonts::load(),
            synced: false,
            closed: false,
            actions: std::collections::VecDeque::new(),
        }
    }

    fn all_outputs_configured(&self) -> bool {
        !self.outputs.is_empty() && self.outputs.iter().all(|o| o.configured || o.pending_configure.is_some())
    }

    fn global_pointer(&self, seat_idx: usize) -> Option<(i32, i32)> {
        let seat = self.seats.get(seat_idx)?;
        let origins: Vec<(i32, i32)> = self.outputs.iter().map(OutputSlot::origin).collect();
        seat.pointer_state.global_pos(&origins)
    }

    fn present_configured_outputs(&mut self, shm: &WlShm, qh: &QueueHandle<Self>) -> Result<(), PickError> {
        let Some(displayed) = self.displayed_snapshot.as_ref() else { return Ok(()) };
        for idx in 0..self.outputs.len() {
            let Some((serial, w, h)) = self.outputs[idx].pending_configure.take() else { continue };
            let output = &mut self.outputs[idx];
            if let Some(layer) = &output.layer {
                layer.ack_configure(serial);
            }
            let width = if w > 0 { w } else { output.logical_w.max(1) };
            let height = if h > 0 { h } else { output.logical_h.max(1) };
            output.configured = true;
            if (width, height) != (output.width, output.height) || output.buffers.is_empty() {
                allocate_output_buffers(output, idx, width, height, shm, qh)?;
            }
            let painted = paint_output(output, displayed, self.hovered_window, self.fonts.as_ref())?;
            output.needs_repaint = !painted;
        }
        Ok(())
    }

    fn commit_repaint(&mut self, shm: &WlShm, qh: &QueueHandle<Self>) -> Result<(), PickError> {
        let Some(displayed) = self.displayed_snapshot.as_ref() else { return Ok(()) };
        for idx in 0..self.outputs.len() {
            if !self.outputs[idx].needs_repaint
                || !self.outputs[idx].configured
                || self.outputs[idx].width == 0
                || self.outputs[idx].height == 0
            {
                continue;
            }
            if self.outputs[idx].buffers.is_empty() {
                let (w, h) = (self.outputs[idx].width, self.outputs[idx].height);
                allocate_output_buffers(&mut self.outputs[idx], idx, w, h, shm, qh)?;
            }
            if paint_output(&mut self.outputs[idx], displayed, self.hovered_window, self.fonts.as_ref())? {
                self.outputs[idx].needs_repaint = false;
            }
        }
        Ok(())
    }

    fn update_hover_highlight(
        &mut self,
        seat_idx: usize,
        shm: &WlShm,
        qh: &QueueHandle<Self>,
    ) -> Result<(), PickError> {
        let next_window = self.global_pointer(seat_idx).and_then(|(gx, gy)| {
            self.displayed_snapshot.as_ref()?.windows().iter().find_map(|w| {
                (w.is_shown() && w.window_type != WindowType::Desktop && w.bounds.contains(gx, gy)).then_some(w.id)
            })
        });
        if next_window == self.hovered_window {
            return Ok(());
        }
        self.hovered_window = next_window;
        for output in &mut self.outputs {
            if output.configured {
                output.needs_repaint = true;
            }
        }
        self.commit_repaint(shm, qh)
    }

    fn destroy_all(&mut self) {
        if let Some(cursor) = self.cursor.take() {
            cursor.destroy();
        }
        for seat in &mut self.seats {
            seat.destroy();
        }
        self.seats.clear();
        for output in &mut self.outputs {
            output.destroy();
        }
        self.outputs.clear();
        if let Some(manager) = self.xdg_output_manager.take() {
            manager.destroy();
        }
        if let Some(shell) = self.shell.take() {
            shell.destroy();
        }
    }
}

fn allocate_output_buffers(
    output: &mut OutputSlot,
    output_idx: usize,
    width: u32,
    height: u32,
    shm: &WlShm,
    qh: &QueueHandle<State>,
) -> Result<(), PickError> {
    for buffer in output.buffers.drain(..) {
        buffer.destroy();
    }
    let frame = (width as usize)
        .checked_mul(height as usize)
        .and_then(|pixels| pixels.checked_mul(4))
        .ok_or_else(|| PickError::Protocol("Wayland output dimensions overflow buffer size".into()))?;
    let total = i32::try_from(frame.checked_mul(2).ok_or_else(|| PickError::Protocol("buffer too large".into()))?)
        .map_err(|_| PickError::Protocol("Wayland output buffer exceeds SHM pool size".into()))?;
    let storage =
        tempfile::tempfile().map_err(|err| PickError::Protocol(format!("cannot allocate SHM file: {err}")))?;
    storage.set_len(total as u64).map_err(|err| PickError::Protocol(format!("cannot size SHM file: {err}")))?;
    let pool = shm.create_pool(storage.as_fd(), total, qh, ());
    let (w, h, stride) = (width as i32, height as i32, (width * 4) as i32);
    output.buffers = (0..2)
        .map(|slot| {
            // Format::Xrgb8888 is protocol-guaranteed opaque so untracked popups and layer-shell
            // surfaces cannot bleed through the tracked-window overlay.
            pool.create_buffer(slot * frame as i32, w, h, stride, Format::Xrgb8888, qh, (output_idx, slot as usize))
        })
        .collect();
    pool.destroy();
    output.storage = Some(storage);
    output.width = width;
    output.height = height;
    output.busy = [false; 2];
    Ok(())
}

fn paint_output(
    output: &mut OutputSlot,
    snapshot: &WindowSnapshot,
    hovered_window: Option<WindowId>,
    fonts: Option<&OverlayFonts>,
) -> Result<bool, PickError> {
    let Some(slot) = (0..2).find(|&i| !output.busy[i]) else { return Ok(false) };
    let Some(storage) = &output.storage else { return Ok(false) };
    let Some(surface) = &output.surface else { return Ok(false) };
    let (w, h) = (output.width as usize, output.height as usize);
    if w == 0 || h == 0 {
        return Ok(true);
    }
    let frame_len = w * h * 4;
    let pixels = render_overlay_frame(output.bounds(), w, h, snapshot, hovered_window, fonts);
    storage
        .write_all_at(&pixels, (slot * frame_len) as u64)
        .map_err(|err| PickError::Protocol(format!("cannot write Wayland picker SHM buffer: {err}")))?;
    surface.attach(Some(&output.buffers[slot]), 0, 0);
    if surface.version() >= 4 {
        surface.damage_buffer(0, 0, i32::MAX, i32::MAX);
    } else {
        surface.damage(0, 0, i32::MAX, i32::MAX);
    }
    surface.commit();
    output.busy[slot] = true;
    Ok(true)
}

#[derive(Clone, Copy)]
struct PxRect {
    x0: usize,
    y0: usize,
    x1: usize,
    y1: usize,
}

struct PixelCanvas<'a> {
    pixels: &'a mut [u8],
    w: usize,
    h: usize,
}

impl PixelCanvas<'_> {
    fn fill_rect(&mut self, rect: PxRect, color: [u8; 4]) {
        let x1 = rect.x1.min(self.w);
        let y1 = rect.y1.min(self.h);
        if x1 <= rect.x0 || y1 <= rect.y0 {
            return;
        }
        let span_px = x1 - rect.x0;
        let mut row_buf = vec![0u8; span_px * 4];
        for px in row_buf.as_chunks_mut::<4>().0 {
            *px = color;
        }
        for y in rect.y0..y1 {
            let start = (y * self.w + rect.x0) * 4;
            self.pixels[start..start + row_buf.len()].copy_from_slice(&row_buf);
        }
    }

    fn draw_border(&mut self, rect: PxRect, thickness: usize, color: [u8; 4]) {
        let x1 = rect.x1.min(self.w);
        let y1 = rect.y1.min(self.h);
        if x1 <= rect.x0 || y1 <= rect.y0 || thickness == 0 {
            return;
        }
        let top_end = (rect.y0 + thickness).min(y1);
        let bot_start = y1.saturating_sub(thickness).max(rect.y0);
        let left_end = (rect.x0 + thickness).min(x1);
        let right_start = x1.saturating_sub(thickness).max(rect.x0);
        self.fill_rect(PxRect { x0: rect.x0, y0: rect.y0, x1, y1: top_end }, color);
        self.fill_rect(PxRect { x0: rect.x0, y0: bot_start, x1, y1 }, color);
        self.fill_rect(PxRect { x0: rect.x0, y0: top_end, x1: left_end, y1: bot_start }, color);
        self.fill_rect(PxRect { x0: right_start, y0: top_end, x1, y1: bot_start }, color);
    }
}

fn render_overlay_frame(
    output_bounds: WindowRect,
    w: usize,
    h: usize,
    snapshot: &WindowSnapshot,
    hovered_window: Option<WindowId>,
    fonts: Option<&OverlayFonts>,
) -> Vec<u8> {
    let mut pixels = vec![0u8; w * h * 4];
    let mut canvas = PixelCanvas { pixels: &mut pixels, w, h };
    canvas.fill_rect(PxRect { x0: 0, y0: 0, x1: w, y1: h }, BACKDROP_COLOR);

    // Draw tracked non-desktop windows back-to-front so topmost windows paint over lower ones.
    for window in snapshot.windows().iter().rev() {
        if !window.is_shown() || window.window_type == WindowType::Desktop {
            continue;
        }
        let Some(inter) = window.bounds.intersection(&output_bounds) else { continue };
        let rect = PxRect {
            x0: (inter.x - output_bounds.x).clamp(0, w as i32) as usize,
            y0: (inter.y - output_bounds.y).clamp(0, h as i32) as usize,
            x1: (inter.x + inter.width as i32 - output_bounds.x).clamp(0, w as i32) as usize,
            y1: (inter.y + inter.height as i32 - output_bounds.y).clamp(0, h as i32) as usize,
        };
        if rect.x1 <= rect.x0 || rect.y1 <= rect.y0 {
            continue;
        }

        let hovered = hovered_window == Some(window.id);
        let (fill, border, border_px, primary, secondary) =
            match resolve_top_level_target(WindowSource::Sway, snapshot, window) {
                PickOutcome::Picked(picked) => {
                    let primary = picked
                        .display_name()
                        .map(sanitize_overlay_text)
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| "(unidentified window)".into());
                    let secondary = picked.title.as_deref().map(sanitize_overlay_text).filter(|s| !s.is_empty());
                    if hovered {
                        (HOVER_FILL, HOVER_BORDER, 3, primary, secondary)
                    } else {
                        (CARD_FILL, CARD_BORDER, 1, primary, secondary)
                    }
                }
                PickOutcome::Ambiguous { .. } => {
                    let border_px = if hovered { 3 } else { 2 };
                    let border = if hovered { HOVER_BORDER } else { AMBIGUOUS_BORDER };
                    (AMBIGUOUS_FILL, border, border_px, "(ambiguous popup)".into(), None)
                }
                _ => continue,
            };

        canvas.fill_rect(rect, fill);
        canvas.draw_border(rect, border_px, border);

        if let Some(fonts) = fonts {
            let pad_x = border_px + 10;
            let pad_y = border_px + 8;
            let clip = PxRect {
                x0: rect.x0.saturating_add(pad_x),
                y0: rect.y0.saturating_add(pad_y),
                x1: rect.x1.saturating_sub(pad_x),
                y1: rect.y1.saturating_sub(pad_y),
            };
            if clip.x1 > clip.x0 + 20 && clip.y1 > clip.y0 + 16 {
                let next_y = fonts.draw_line(&mut canvas, &primary, 16.0, TEXT_PRIMARY_BGR, clip);
                if let Some(title) = secondary
                    && clip.y1 > next_y + 16
                {
                    let sub_clip = PxRect { y0: next_y + 4, ..clip };
                    fonts.draw_line(&mut canvas, &title, 13.0, TEXT_SECONDARY_BGR, sub_clip);
                }
            }
        }
    }

    pixels
}

fn sanitize_overlay_text(raw: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    let mut last_space = true;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            if !last_space && count < MAX_LABEL_CHARS {
                out.push(' ');
                count += 1;
                last_space = true;
            }
            continue;
        }
        if is_disallowed_identity_char(ch) {
            continue;
        }
        if count >= MAX_LABEL_CHARS {
            out.push_str("...");
            break;
        }
        out.push(ch);
        count += 1;
        last_space = false;
    }
    out.trim_end().to_owned()
}

struct OverlayFonts {
    primary: FontRef<'static>,
    fallback: FontRef<'static>,
}

impl OverlayFonts {
    fn load() -> Option<Self> {
        Some(Self {
            primary: FontRef::try_from_slice(epaint_default_fonts::UBUNTU_LIGHT).ok()?,
            fallback: FontRef::try_from_slice(epaint_default_fonts::HACK_REGULAR).ok()?,
        })
    }

    fn draw_line(&self, canvas: &mut PixelCanvas<'_>, text: &str, size: f32, bgr: [u8; 3], clip: PxRect) -> usize {
        let scale = PxScale::from(size);
        let fonts = [self.primary.as_scaled(scale), self.fallback.as_scaled(scale)];
        let baseline = clip.y0 as f32 + fonts[0].ascent();
        let line_bottom = clip.y0.saturating_add((fonts[0].height().ceil().max(size)) as usize);
        let mut caret = clip.x0 as f32;
        let mut previous: Option<(usize, ab_glyph::GlyphId)> = None;

        for ch in text.chars() {
            if ch.is_control() {
                continue;
            }
            let font_idx = usize::from(fonts[0].glyph_id(ch).0 == 0 && fonts[1].glyph_id(ch).0 != 0);
            let gid = fonts[font_idx].glyph_id(ch);
            if let Some((last_font, last_gid)) = previous
                && last_font == font_idx
            {
                caret += fonts[font_idx].kern(last_gid, gid);
            }
            let advance = fonts[font_idx].h_advance(gid);
            if caret + advance > clip.x1 as f32 {
                break;
            }
            if let Some(outlined) =
                fonts[font_idx].outline_glyph(gid.with_scale_and_position(scale, point(caret, baseline)))
            {
                let bounds = outlined.px_bounds();
                let gx0 = bounds.min.x.floor() as i32;
                let gy0 = bounds.min.y.floor() as i32;
                outlined.draw(|dx, dy, cov| {
                    let alpha = (cov.clamp(0.0, 1.0) * 255.0).round() as u16;
                    if alpha == 0 {
                        return;
                    }
                    let px = gx0 + dx as i32;
                    let py = gy0 + dy as i32;
                    if px < clip.x0 as i32 || px >= clip.x1 as i32 || py < clip.y0 as i32 || py >= clip.y1 as i32 {
                        return;
                    }
                    let (ux, uy) = (px as usize, py as usize);
                    if ux < canvas.w && uy < canvas.h {
                        let off = (uy * canvas.w + ux) * 4;
                        let inv = 255 - alpha;
                        for c in 0..3 {
                            let blended =
                                (u16::from(bgr[c]) * alpha + u16::from(canvas.pixels[off + c]) * inv + 127) / 255;
                            canvas.pixels[off + c] = blended as u8;
                        }
                        canvas.pixels[off + 3] = 0xff;
                    }
                });
            }
            caret += advance;
            previous = Some((font_idx, gid));
        }

        line_bottom
    }
}

fn create_crosshair_cursor(compositor: &WlCompositor, shm: &WlShm, qh: &QueueHandle<State>) -> Option<CursorAssets> {
    let size = CURSOR_SIZE;
    let byte_len = size * size * 4;
    let storage = tempfile::tempfile().ok()?;
    storage.set_len(byte_len as u64).ok()?;
    let mut pixels = vec![0u8; byte_len];
    let center = CURSOR_HOTSPOT as usize;
    let put = |buf: &mut [u8], x: usize, y: usize, bgra: [u8; 4]| {
        if x < size && y < size {
            let off = (y * size + x) * 4;
            buf[off..off + 4].copy_from_slice(&bgra);
        }
    };
    const WHITE: [u8; 4] = [0xff, 0xff, 0xff, 0xff];
    const BLACK: [u8; 4] = [0x00, 0x00, 0x00, 0xff];
    // Draw white 3px outline first, then crisp 1px black crosshair with a small center gap.
    for d in 2..size - 2 {
        if d.abs_diff(center) <= 1 {
            continue;
        }
        for o in [-1isize, 0, 1] {
            put(&mut pixels, d, (center as isize + o) as usize, WHITE);
            put(&mut pixels, (center as isize + o) as usize, d, WHITE);
        }
    }
    for d in 3..size - 3 {
        if d.abs_diff(center) <= 1 {
            continue;
        }
        put(&mut pixels, d, center, BLACK);
        put(&mut pixels, center, d, BLACK);
    }
    put(&mut pixels, center, center, BLACK);

    storage.write_all_at(&pixels, 0).ok()?;
    let pool = shm.create_pool(storage.as_fd(), byte_len as i32, qh, ());
    let buffer =
        pool.create_buffer(0, size as i32, size as i32, (size * 4) as i32, Format::Argb8888, qh, (usize::MAX, 0));
    pool.destroy();
    let surface = compositor.create_surface(qh, ());
    surface.attach(Some(&buffer), 0, 0);
    surface.damage(0, 0, size as i32, size as i32);
    surface.commit();
    Some(CursorAssets { surface, buffer, _storage: storage })
}

fn roundtrip(
    conn: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<(), WaitError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(WaitError::Cancelled);
    }
    state.synced = false;
    conn.display().sync(&queue.handle(), ());
    while !state.synced {
        dispatch_once(conn, queue, state, deadline, cancel)?;
    }
    Ok(())
}

fn dispatch_once(
    conn: &Connection,
    queue: &mut EventQueue<State>,
    state: &mut State,
    deadline: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<(), WaitError> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
        return Err(WaitError::Cancelled);
    }
    queue
        .dispatch_pending(state)
        .map_err(|err| WaitError::Pick(PickError::Protocol(format!("Wayland dispatch failed: {err}"))))?;
    match conn.flush() {
        Ok(()) => {}
        Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {}
        Err(err) => return Err(WaitError::Pick(PickError::Protocol(format!("lost the Wayland connection: {err}")))),
    }
    if let Some(guard) = queue.prepare_read() {
        match poll_fd_io_cancellable(guard.connection_fd().as_raw_fd(), libc::POLLIN, deadline, cancel) {
            Ok(()) => match guard.read() {
                Ok(_) => {}
                Err(WaylandError::Io(err)) if err.kind() == io::ErrorKind::WouldBlock => {}
                Err(err) => {
                    return Err(WaitError::Pick(PickError::Protocol(format!("lost the Wayland connection: {err}"))));
                }
            },
            Err(err) if err.kind() == io::ErrorKind::TimedOut => return Err(WaitError::Pick(PickError::TimedOut)),
            Err(err) if err.kind() == io::ErrorKind::ConnectionAborted => return Err(WaitError::Cancelled),
            Err(err) => return Err(WaitError::Pick(PickError::Protocol(format!("Wayland poll failed: {err}")))),
        }
    }
    queue
        .dispatch_pending(state)
        .map_err(|err| WaitError::Pick(PickError::Protocol(format!("Wayland dispatch failed: {err}"))))?;
    Ok(())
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
            "zxdg_output_manager_v1" => state.xdg_output_manager = Some(registry.bind(name, version.min(3), qh, ())),
            "wl_output" => {
                let idx = state.outputs.len();
                let output = registry.bind(name, version.min(4), qh, idx);
                state.outputs.push(OutputSlot {
                    output,
                    xdg_output: None,
                    logical_x: 0,
                    logical_y: 0,
                    logical_w: 0,
                    logical_h: 0,
                    geometry_x: 0,
                    geometry_y: 0,
                    has_xdg_pos: false,
                    surface: None,
                    surface_id: None,
                    layer: None,
                    pending_configure: None,
                    configured: false,
                    width: 0,
                    height: 0,
                    storage: None,
                    buffers: Vec::new(),
                    busy: [false; 2],
                    needs_repaint: false,
                });
            }
            "wl_seat" => {
                let idx = state.seats.len();
                let seat = registry.bind(name, version.min(7), qh, idx);
                state.seats.push(SeatSlot {
                    seat,
                    pointer: None,
                    keyboard: None,
                    pointer_state: SeatPointerState::default(),
                    xkb_state: None,
                });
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
        idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(*idx) else { return };
        match event {
            wl_output::Event::Geometry { x, y, .. } => {
                output.geometry_x = x;
                output.geometry_y = y;
            }
            wl_output::Event::Mode { flags, width, height, .. } => {
                if let WEnum::Value(mode) = flags
                    && mode.contains(wl_output::Mode::Current)
                    && output.logical_w == 0
                {
                    output.logical_w = width.max(0) as u32;
                    output.logical_h = height.max(0) as u32;
                }
            }
            _ => {}
        }
    }
}

impl Dispatch<ZxdgOutputV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(output) = state.outputs.get_mut(*idx) else { return };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                output.logical_x = x;
                output.logical_y = y;
                output.has_xdg_pos = true;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                output.logical_w = width.max(0) as u32;
                output.logical_h = height.max(0) as u32;
            }
            _ => {}
        }
    }
}

impl Dispatch<WlSeat, usize> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: wl_seat::Event,
        idx: &usize,
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        let wl_seat::Event::Capabilities { capabilities: WEnum::Value(caps) } = event else { return };
        let Some(slot) = state.seats.get_mut(*idx) else { return };
        let mut pointer_lost = false;
        let mut keyboard_lost = false;
        if caps.contains(Capability::Pointer) && slot.pointer.is_none() {
            slot.pointer = Some(seat.get_pointer(qh, *idx));
        } else if !caps.contains(Capability::Pointer)
            && let Some(pointer) = slot.pointer.take()
        {
            slot.pointer_state = SeatPointerState::default();
            pointer_lost = true;
            if pointer.version() >= 3 {
                pointer.release();
            }
        }
        if caps.contains(Capability::Keyboard) && slot.keyboard.is_none() {
            slot.keyboard = Some(seat.get_keyboard(qh, *idx));
        } else if !caps.contains(Capability::Keyboard)
            && let Some(keyboard) = slot.keyboard.take()
        {
            slot.xkb_state = None;
            keyboard_lost = true;
            if keyboard.version() >= 3 {
                keyboard.release();
            }
        }
        if pointer_lost {
            state.actions.push_back(Action::SeatPointerLost { seat_idx: *idx });
        }
        if keyboard_lost {
            state.actions.push_back(Action::SeatKeyboardLost { seat_idx: *idx });
        }
    }
}

impl Dispatch<WlPointer, usize> for State {
    fn event(
        state: &mut Self,
        pointer: &WlPointer,
        event: wl_pointer::Event,
        seat_idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let seat_idx = *seat_idx;
        match event {
            wl_pointer::Event::Enter { serial, surface, surface_x, surface_y } => {
                let id = surface.id();
                let output_idx = state.outputs.iter().position(|o| o.surface_id.as_ref() == Some(&id));
                if let Some(slot) = state.seats.get_mut(seat_idx) {
                    slot.pointer_state.active_output = output_idx;
                    slot.pointer_state.surface_pos = Some((surface_x, surface_y));
                }
                if let Some(cursor) = &state.cursor {
                    pointer.set_cursor(serial, Some(&cursor.surface), CURSOR_HOTSPOT, CURSOR_HOTSPOT);
                }
                state.actions.push_back(Action::HoverMoved { seat_idx });
            }
            wl_pointer::Event::Leave { surface, .. } => {
                let id = surface.id();
                let matches_active = state
                    .seats
                    .get(seat_idx)
                    .and_then(|slot| slot.pointer_state.active_output)
                    .is_some_and(|idx| state.outputs.get(idx).and_then(|o| o.surface_id.as_ref()) == Some(&id));
                if matches_active && let Some(slot) = state.seats.get_mut(seat_idx) {
                    slot.pointer_state.active_output = None;
                }
            }
            wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                if let Some(slot) = state.seats.get_mut(seat_idx) {
                    slot.pointer_state.surface_pos = Some((surface_x, surface_y));
                }
                state.actions.push_back(Action::HoverMoved { seat_idx });
            }
            wl_pointer::Event::Button { button, state: WEnum::Value(btn_state), .. } => {
                let pressed = match btn_state {
                    ButtonState::Pressed => true,
                    ButtonState::Released => false,
                    _ => return,
                };
                let global_pos = state.global_pointer(seat_idx);
                state.actions.push_back(Action::PointerButton { seat_idx, button, pressed, global_pos });
            }
            _ => {}
        }
    }
}

impl Dispatch<WlKeyboard, usize> for State {
    fn event(
        state: &mut Self,
        _: &WlKeyboard,
        event: wl_keyboard::Event,
        seat_idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let seat_idx = *seat_idx;
        match event {
            wl_keyboard::Event::Keymap { format: WEnum::Value(KeymapFormat::XkbV1), fd, size } => {
                if size == 0 || size > MAX_KEYMAP_BYTES {
                    return;
                }
                let mut buf = Vec::with_capacity(size as usize);
                if File::from(fd).take(u64::from(size)).read_to_end(&mut buf).is_ok() {
                    if let Some(nul) = buf.iter().position(|&b| b == 0) {
                        buf.truncate(nul);
                    }
                    if let Ok(text) = String::from_utf8(buf) {
                        let ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
                        if let Some(keymap) = xkb::Keymap::new_from_string(
                            &ctx,
                            text,
                            xkb::KEYMAP_FORMAT_TEXT_V1,
                            xkb::KEYMAP_COMPILE_NO_FLAGS,
                        ) && let Some(slot) = state.seats.get_mut(seat_idx)
                        {
                            slot.xkb_state = Some(xkb::State::new(&keymap));
                        }
                    }
                }
            }
            wl_keyboard::Event::Key { key, state: WEnum::Value(key_state), .. } => {
                if !state.seats.get(seat_idx).is_some_and(|slot| slot.is_escape(key)) {
                    return;
                }
                let pressed = match key_state {
                    KeyState::Pressed => true,
                    KeyState::Released => false,
                    _ => return,
                };
                state.actions.push_back(Action::EscapeKey { seat_idx, key, pressed });
            }
            wl_keyboard::Event::Leave { .. } => {
                state.actions.push_back(Action::SeatKeyboardLost { seat_idx });
            }
            _ => {}
        }
    }
}

impl Dispatch<ZwlrLayerSurfaceV1, usize> for State {
    fn event(
        state: &mut Self,
        _: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_layer_surface_v1::Event::Configure { serial, width, height } => {
                if let Some(output) = state.outputs.get_mut(*idx) {
                    let already = output.configured;
                    output.pending_configure = Some((serial, width, height));
                    if already {
                        state.actions.push_back(Action::OutputReconfigured);
                    }
                }
            }
            zwlr_layer_surface_v1::Event::Closed => {
                state.closed = true;
                state.actions.push_back(Action::Closed);
            }
            _ => {}
        }
    }
}

impl Dispatch<WlBuffer, (usize, usize)> for State {
    fn event(
        state: &mut Self,
        _: &WlBuffer,
        event: wl_buffer::Event,
        &(output_idx, slot): &(usize, usize),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_buffer::Event::Release = event
            && let Some(output) = state.outputs.get_mut(output_idx)
            && let Some(busy) = output.busy.get_mut(slot)
        {
            *busy = false;
            if output.needs_repaint {
                state.actions.push_back(Action::BufferReleased);
            }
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
delegate_noop!(State: ZwlrLayerShellV1);
delegate_noop!(State: ZxdgOutputManagerV1);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_hold_state_waits_for_all_held_buttons_and_escapes_to_release() {
        let mut state = InputHoldState::default();
        // Press left on seat 0, record pending pick outcome.
        state.press_button(0, BTN_LEFT);
        state.set_pending(Ok(PickOutcome::NoTarget { reason: "target".into() }));
        // Press right while left is still held, then release right: must NOT finish yet.
        state.press_button(0, BTN_RIGHT);
        assert!(!state.release_button(0, BTN_RIGHT), "must stay active while left button is still held");
        // Press Escape while left is still held: releasing left must still wait for Escape release.
        state.press_escape(0, KEY_ESC);
        assert!(!state.release_button(0, BTN_LEFT), "must stay active while Escape is still held");
        // Releasing a button on another seat that was pressed must also be waited for.
        state.press_button(1, BTN_LEFT);
        assert!(!state.release_escape(0, KEY_ESC), "must stay active while seat 1 button is still held");
        assert!(state.release_button(1, BTN_LEFT), "finishes once every held button and Escape is released");
        assert!(matches!(state.take_pending(), Some(Ok(PickOutcome::NoTarget { .. }))));

        // Tracker errors recorded while a button is held also wait for release before returning.
        let mut errored = InputHoldState::default();
        errored.press_button(0, BTN_LEFT);
        errored.set_pending(Err(PickError::Tracker("sway disconnected".into())));
        assert!(errored.any_held());
        assert!(errored.release_button(0, BTN_LEFT));
        assert!(matches!(errored.take_pending(), Some(Err(PickError::Tracker(_)))));

        // Seat capability loss clears holds for that seat so unplugging a device never wedges.
        let mut unplugged = InputHoldState::default();
        unplugged.press_escape(0, KEY_ESC);
        unplugged.set_pending(Ok(PickOutcome::Cancelled(PickerCancellation::Escape)));
        assert!(unplugged.clear_seat_keyboard(0));
    }

    #[test]
    fn seat_pointer_state_isolates_coordinates_across_seats_and_outputs() {
        let origins = [(0, 0), (1280, 0)];
        let seat_a = SeatPointerState { active_output: Some(0), surface_pos: Some((120.4, 240.9)) };
        let seat_b = SeatPointerState { active_output: Some(1), surface_pos: Some((50.2, 75.8)) };
        assert_eq!(seat_a.global_pos(&origins), Some((120, 240)));
        assert_eq!(seat_b.global_pos(&origins), Some((1330, 75)));
    }

    #[test]
    fn roundtrip_returns_cancelled_immediately_instead_of_timing_out() {
        use crate::window_tracking::{WindowQuery, WindowTrackingCapability};

        let (client, _server) = UnixStream::pair().expect("unix socket pair");
        let conn = Connection::from_socket(client).expect("wayland connection");
        let mut queue = conn.new_event_queue::<State>();
        let snapshot = WindowSnapshot::new(
            0,
            WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: Vec::new(),
                shown_workspaces: Vec::new(),
                focus_known: true,
                popups_known: false,
            },
        )
        .unwrap();
        let mut state = State::new(Some(snapshot));
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        let cancel_bg = std::sync::Arc::clone(&cancel);
        let trigger = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            cancel_bg.store(true, Ordering::Release);
        });
        let started = Instant::now();
        let result = roundtrip(&conn, &mut queue, &mut state, Instant::now() + SETUP_TIMEOUT, Some(&cancel));
        trigger.join().unwrap();
        assert!(matches!(result, Err(WaitError::Cancelled)), "expected Cancelled, got {result:?}");
        assert!(started.elapsed() < Duration::from_secs(1), "cancellation must not wait for the 3s setup deadline");
    }

    #[test]
    fn overlay_frame_is_fully_opaque_and_paints_only_tracked_non_desktop_windows() {
        use crate::window_tracking::{WindowInfo, WindowQuery, WindowTrackingCapability};

        let mut desktop = WindowInfo {
            id: WindowId(1),
            window_type: WindowType::Desktop,
            bounds: WindowRect::new(0, 0, 200, 120),
            z_index: 2,
            is_visible: true,
            ..WindowInfo::default()
        };
        desktop.app_id = Some("org.example.Desktop".into());

        let mut app = WindowInfo {
            id: WindowId(2),
            app_id: Some("org.example.Vault".into()),
            title: Some("Vault \x1b[31mSecret".into()),
            bounds: WindowRect::new(40, 20, 120, 80),
            z_index: 1,
            is_visible: true,
            ..WindowInfo::default()
        };
        app.is_visible = true;

        let snapshot = WindowSnapshot::new(
            0,
            WindowQuery {
                taken_at: Instant::now(),
                capability: WindowTrackingCapability::Full,
                windows: vec![app, desktop],
                shown_workspaces: Vec::new(),
                focus_known: true,
                popups_known: false,
            },
        )
        .unwrap();

        let pixels = render_overlay_frame(
            WindowRect::new(0, 0, 200, 120),
            200,
            120,
            &snapshot,
            Some(WindowId(2)),
            OverlayFonts::load().as_ref(),
        );
        // Every pixel must have full alpha so untracked popups/layer surfaces cannot show through.
        assert!(pixels.as_chunks::<4>().0.iter().all(|px| px[3] == 0xff));
        // Outside tracked window (desktop area) uses backdrop color.
        assert_eq!(&pixels[0..4], &BACKDROP_COLOR);
        // Hovered window border pixel uses HOVER_BORDER.
        let border_off = (20 * 200 + 40) * 4;
        assert_eq!(&pixels[border_off..border_off + 4], &HOVER_BORDER);
        // Interior pixel below the label text uses HOVER_FILL.
        let interior_off = (90 * 200 + 100) * 4;
        assert_eq!(&pixels[interior_off..interior_off + 4], &HOVER_FILL);
    }

    #[test]
    fn sanitize_overlay_text_strips_controls_and_truncates() {
        assert_eq!(sanitize_overlay_text("  Hello\x1b\u{202e}\nWorld  "), "Hello World");
        let long = "a".repeat(100);
        let sanitized = sanitize_overlay_text(&long);
        assert!(sanitized.ends_with("..."));
        assert_eq!(sanitized.len(), MAX_LABEL_CHARS + 3);
    }
}
