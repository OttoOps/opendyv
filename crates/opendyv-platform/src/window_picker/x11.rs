use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::time::{Duration, Instant};

use x11rb::connection::Connection;
use x11rb::protocol::Event;
use x11rb::protocol::xproto::{self, ConnectionExt as _, EventMask, GrabMode, GrabStatus, Window};
use x11rb::rust_connection::RustConnection;
use x11rb::wrapper::ConnectionExt as _;

use super::{PickError, PickOptions, PickOutcome, PickerCancellation, resolve_top_level_target};
use crate::display::poll_fd_io_cancellable;
use crate::display::x11::{DeadlineStream, SharedDeadline, connect_x11_to, query_displays};
use crate::window_tracking::x11::X11WindowReader;
use crate::window_tracking::{WindowId, WindowSnapshot, WindowSource, WindowType};

const IO_TIMEOUT: Duration = Duration::from_secs(3);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(1);
const GRAB_RETRY_BUDGET: Duration = Duration::from_millis(400);
const GRAB_RETRY_SLICE: Duration = Duration::from_millis(25);
const POLL_SLICE: Duration = Duration::from_millis(50);
const XK_ESCAPE: u32 = 0xff1b;
const XC_CROSSHAIR: u16 = 34;

pub(super) fn pick(display_name: Option<&str>, mut options: PickOptions) -> Result<PickOutcome, PickError> {
    if options.is_cancelled() {
        return Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted));
    }

    let (conn, screen_num, deadline) = connect_x11_to(display_name, Instant::now() + IO_TIMEOUT)
        .map_err(|err| PickError::Connection(format!("cannot reach the X11 display: {err}")))?;
    let root = conn
        .setup()
        .roots
        .get(screen_num)
        .map(|screen| screen.root)
        .ok_or_else(|| PickError::Connection(format!("X11 screen {screen_num} does not exist")))?;

    deadline.set(Instant::now() + IO_TIMEOUT);
    let reader = X11WindowReader::new(&conn, screen_num).map_err(PickError::Tracker)?;
    let escape_keycodes = query_escape_keycodes(&conn).unwrap_or_else(|_| BTreeSet::from([9]));

    let mut guard = X11GrabGuard::new(&conn, &deadline);
    guard.try_create_crosshair_cursor();
    if !guard.acquire(root, &options)? {
        return Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted));
    }

    // Ensure the X server has processed both grabs before signaling readiness.
    deadline.set(Instant::now() + IO_TIMEOUT);
    conn.sync().map_err(|err| PickError::Protocol(format!("X11 sync after grab failed: {err}")))?;
    options.notify_ready();

    let pick_deadline = options.timeout.map(|timeout| Instant::now() + timeout);
    let mut held_buttons: u32 = 0;
    let mut held_escapes: BTreeSet<u8> = BTreeSet::new();
    let mut pending: Option<Result<PickOutcome, PickError>> = None;

    let result = loop {
        let any_held = held_buttons != 0 || !held_escapes.is_empty();
        if options.is_cancelled() {
            if !any_held {
                break Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted));
            }
            pending = Some(Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted)));
        }
        let now = Instant::now();
        if let Some(until) = pick_deadline
            && pending.is_none()
            && now >= until
        {
            break Err(PickError::TimedOut);
        }

        deadline.set(Instant::now() + IO_TIMEOUT);
        let mut events = Vec::new();
        while let Some(event) = conn
            .poll_for_event()
            .map_err(|err| PickError::Protocol(format!("lost the X11 connection while picking: {err}")))?
        {
            events.push(event);
        }
        let mut finished = false;
        let mut idx = 0;
        while idx < events.len() {
            if is_x11_key_autorepeat(&events[idx..]) {
                idx += 2;
                continue;
            }
            match &events[idx] {
                Event::ButtonPress(ev) => {
                    if !matches!(ev.detail, 4..=7) {
                        if let Some(bit) = button_bit(ev.detail) {
                            held_buttons |= bit;
                        }
                        if pending.is_none() {
                            match ev.detail {
                                1 => {
                                    // Record both success and tracker errors in `pending` so the
                                    // grab stays active until the matching ButtonRelease arrives.
                                    let resolved = resolve_live_click(
                                        &conn,
                                        &deadline,
                                        screen_num,
                                        &reader,
                                        ev.child,
                                        i32::from(ev.root_x),
                                        i32::from(ev.root_y),
                                    );
                                    pending = Some(resolved);
                                }
                                3 => {
                                    pending = Some(Ok(PickOutcome::Cancelled(PickerCancellation::RightClick)));
                                }
                                _ => {}
                            }
                        }
                    }
                }
                Event::ButtonRelease(ev) => {
                    if let Some(bit) = button_bit(ev.detail) {
                        held_buttons &= !bit;
                    }
                    if pending.is_some() && held_buttons == 0 && held_escapes.is_empty() {
                        finished = true;
                        break;
                    }
                }
                Event::KeyPress(ev) => {
                    if escape_keycodes.contains(&ev.detail) {
                        held_escapes.insert(ev.detail);
                        if pending.is_none() {
                            pending = Some(Ok(PickOutcome::Cancelled(PickerCancellation::Escape)));
                        }
                    }
                }
                Event::KeyRelease(ev) => {
                    let detail = ev.detail;
                    if held_escapes.contains(&detail) {
                        // Confirm against the X server's live keymap before dropping the grab so
                        // a synthetic auto-repeat KeyRelease split across socket reads never drops
                        // the grab while Escape is still physically held.
                        deadline.set(Instant::now() + IO_TIMEOUT);
                        let keymap = conn
                            .query_keymap()
                            .map_err(|err| PickError::Protocol(format!("X11 QueryKeymap failed: {err}")))?
                            .reply()
                            .map_err(|err| PickError::Protocol(format!("X11 QueryKeymap reply failed: {err}")))?;
                        while let Some(buffered) = conn.poll_for_event().map_err(|err| {
                            PickError::Protocol(format!("lost the X11 connection while picking: {err}"))
                        })? {
                            events.push(buffered);
                        }
                        if is_x11_key_autorepeat(&events[idx..]) {
                            idx += 2;
                            continue;
                        }
                        if !keymap_has_keycode(&keymap.keys, detail) {
                            held_escapes.remove(&detail);
                            if pending.is_some() && held_buttons == 0 && held_escapes.is_empty() {
                                finished = true;
                                break;
                            }
                        }
                    }
                }
                _ => {}
            }
            idx += 1;
        }
        if finished {
            break pending.take().unwrap_or(Ok(PickOutcome::Cancelled(PickerCancellation::Escape)));
        }

        let any_held = held_buttons != 0 || !held_escapes.is_empty();
        let mut wait_until = Instant::now() + POLL_SLICE;
        if let Some(until) = pick_deadline
            && pending.is_none()
        {
            wait_until = wait_until.min(until);
        }
        let poll_cancel = (!any_held).then(|| options.cancel_ref()).flatten();
        match poll_fd_io_cancellable(conn.stream().raw_fd(), libc::POLLIN, wait_until, poll_cancel) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::TimedOut => {}
            Err(err) if err.kind() == io::ErrorKind::ConnectionAborted => {
                if !any_held {
                    break Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted));
                }
                pending = Some(Ok(PickOutcome::Cancelled(PickerCancellation::Interrupted)));
            }
            Err(err) => break Err(PickError::Protocol(format!("X11 poll error while picking: {err}"))),
        }
    };

    guard.release();
    result
}

/// Detects an X11 synthetic auto-repeat pair (`KeyRelease` immediately followed by `KeyPress`
/// with the same keycode and server timestamp) so holding Esc never releases the grab early.
fn is_x11_key_autorepeat(events: &[Event]) -> bool {
    matches!(
        events,
        [Event::KeyRelease(release), Event::KeyPress(press), ..]
            if release.detail == press.detail && release.time == press.time
    )
}

fn keymap_has_keycode(keys: &[u8; 32], keycode: u8) -> bool {
    (keys[usize::from(keycode / 8)] & (1u8 << (keycode % 8))) != 0
}

fn button_bit(detail: u8) -> Option<u32> {
    (1..=31).contains(&detail).then_some(1u32 << detail)
}

fn query_escape_keycodes(conn: &RustConnection<DeadlineStream>) -> Result<BTreeSet<u8>, String> {
    let setup = conn.setup();
    let min = setup.min_keycode;
    let max = setup.max_keycode;
    if max < min {
        return Ok(BTreeSet::new());
    }
    let count = max - min + 1;
    let reply =
        conn.get_keyboard_mapping(min, count).map_err(|err| err.to_string())?.reply().map_err(|err| err.to_string())?;
    let per_key = usize::from(reply.keysyms_per_keycode);
    let mut out = BTreeSet::new();
    if per_key == 0 {
        return Ok(out);
    }
    for (offset, chunk) in reply.keysyms.chunks(per_key).enumerate() {
        if chunk.contains(&XK_ESCAPE)
            && let Ok(keycode) = u8::try_from(usize::from(min) + offset)
        {
            out.insert(keycode);
        }
    }
    Ok(out)
}

fn resolve_live_click(
    conn: &RustConnection<DeadlineStream>,
    deadline: &SharedDeadline,
    screen_num: usize,
    reader: &X11WindowReader,
    child: Window,
    root_x: i32,
    root_y: i32,
) -> Result<PickOutcome, PickError> {
    if child == x11rb::NONE {
        return Ok(PickOutcome::NoTarget {
            reason: "clicked the desktop background rather than an application window".into(),
        });
    }
    deadline.set(Instant::now() + IO_TIMEOUT);
    let mut fallback = None;
    let displays = query_displays(conn, screen_num, &mut fallback)
        .map_err(|err| PickError::Tracker(format!("X11 display query failed: {err}")))?;
    let (query, frame_by_client) = reader.read_with_frames(conn, &displays.displays).map_err(PickError::Tracker)?;
    let snapshot = WindowSnapshot::new(0, query).map_err(|err| PickError::Tracker(err.to_string()))?;
    Ok(resolve_x11_click(child, root_x, root_y, &snapshot, &frame_by_client))
}

pub(super) fn resolve_x11_click(
    child: Window,
    root_x: i32,
    root_y: i32,
    snapshot: &WindowSnapshot,
    frame_by_client: &BTreeMap<WindowId, Window>,
) -> PickOutcome {
    if child == x11rb::NONE {
        return PickOutcome::NoTarget {
            reason: "clicked the desktop background rather than an application window".into(),
        };
    }

    let matches: Vec<_> = snapshot
        .windows()
        .iter()
        .filter(|window| {
            window.is_shown()
                && (frame_by_client.get(&window.id) == Some(&child) || window.id == WindowId(u64::from(child)))
        })
        .collect();

    if matches.is_empty() {
        return PickOutcome::NoTarget { reason: "the clicked X11 surface is not a tracked application window".into() };
    }

    let non_desktop: Vec<_> = matches.iter().copied().filter(|w| w.window_type != WindowType::Desktop).collect();
    if non_desktop.is_empty() {
        return PickOutcome::NoTarget {
            reason: "clicked the desktop surface rather than an application window".into(),
        };
    }

    if non_desktop.len() == 1 {
        return resolve_top_level_target(WindowSource::X11, snapshot, non_desktop[0]);
    }

    // Multiple client windows share this WM frame: pick the topmost shown client under the pointer.
    let at_point: Vec<_> = non_desktop.iter().copied().filter(|w| w.bounds.contains(root_x, root_y)).collect();
    if let Some(top) = at_point.first() {
        return resolve_top_level_target(WindowSource::X11, snapshot, top);
    }

    PickOutcome::Ambiguous { reason: "clicked a shared window frame containing multiple application windows".into() }
}

struct X11GrabGuard<'a> {
    conn: &'a RustConnection<DeadlineStream>,
    deadline: &'a SharedDeadline,
    font: Option<u32>,
    cursor: Option<u32>,
    pointer_grabbed: bool,
    keyboard_grabbed: bool,
}

impl<'a> X11GrabGuard<'a> {
    fn new(conn: &'a RustConnection<DeadlineStream>, deadline: &'a SharedDeadline) -> Self {
        Self { conn, deadline, font: None, cursor: None, pointer_grabbed: false, keyboard_grabbed: false }
    }

    fn try_create_crosshair_cursor(&mut self) {
        self.deadline.set(Instant::now() + IO_TIMEOUT);
        let Ok(font) = self.conn.generate_id() else { return };
        if self.conn.open_font(font, b"cursor").ok().and_then(|cookie| cookie.check().ok()).is_none() {
            return;
        }
        self.font = Some(font);
        let Ok(cursor) = self.conn.generate_id() else { return };
        let created = self
            .conn
            .create_glyph_cursor(cursor, font, font, XC_CROSSHAIR, XC_CROSSHAIR + 1, 0, 0, 0, 0xffff, 0xffff, 0xffff)
            .ok()
            .and_then(|cookie| cookie.check().ok());
        if created.is_some() {
            self.cursor = Some(cursor);
        }
    }

    fn acquire(&mut self, root: Window, options: &PickOptions) -> Result<bool, PickError> {
        let retry_until = Instant::now() + GRAB_RETRY_BUDGET;
        let cursor = self.cursor.unwrap_or(x11rb::NONE);
        let mask = EventMask::BUTTON_PRESS | EventMask::BUTTON_RELEASE;

        loop {
            if options.is_cancelled() {
                return Ok(false);
            }
            self.deadline.set(Instant::now() + IO_TIMEOUT);
            let reply = self
                .conn
                .grab_pointer(
                    false,
                    root,
                    mask,
                    GrabMode::ASYNC,
                    GrabMode::ASYNC,
                    x11rb::NONE,
                    cursor,
                    x11rb::CURRENT_TIME,
                )
                .map_err(|err| PickError::GrabFailed(format!("X11 GrabPointer failed: {err}")))?
                .reply()
                .map_err(|err| PickError::GrabFailed(format!("X11 GrabPointer reply failed: {err}")))?;
            match reply.status {
                GrabStatus::SUCCESS => {
                    self.pointer_grabbed = true;
                    break;
                }
                GrabStatus::ALREADY_GRABBED if options.is_cancelled() => return Ok(false),
                GrabStatus::ALREADY_GRABBED if Instant::now() < retry_until => {
                    std::thread::sleep(GRAB_RETRY_SLICE);
                }
                status => {
                    return Err(PickError::GrabFailed(format!(
                        "cannot grab the X11 pointer ({status:?}); close any open menu and try again"
                    )));
                }
            }
        }

        let kb_retry_until = Instant::now() + GRAB_RETRY_BUDGET;
        loop {
            if options.is_cancelled() {
                return Ok(false);
            }
            self.deadline.set(Instant::now() + IO_TIMEOUT);
            let reply =
                xproto::grab_keyboard(self.conn, false, root, x11rb::CURRENT_TIME, GrabMode::ASYNC, GrabMode::ASYNC)
                    .map_err(|err| PickError::GrabFailed(format!("X11 GrabKeyboard failed: {err}")))?
                    .reply()
                    .map_err(|err| PickError::GrabFailed(format!("X11 GrabKeyboard reply failed: {err}")))?;
            match reply.status {
                GrabStatus::SUCCESS => {
                    self.keyboard_grabbed = true;
                    break;
                }
                GrabStatus::ALREADY_GRABBED if options.is_cancelled() => return Ok(false),
                GrabStatus::ALREADY_GRABBED if Instant::now() < kb_retry_until => {
                    std::thread::sleep(GRAB_RETRY_SLICE);
                }
                status => {
                    return Err(PickError::GrabFailed(format!(
                        "cannot grab the X11 keyboard ({status:?}); close any open menu and try again"
                    )));
                }
            }
        }

        Ok(true)
    }

    fn release(&mut self) {
        self.deadline.set(Instant::now() + RELEASE_TIMEOUT);
        let mut changed = false;
        if self.keyboard_grabbed {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
            self.keyboard_grabbed = false;
            changed = true;
        }
        if self.pointer_grabbed {
            let _ = self.conn.ungrab_pointer(x11rb::CURRENT_TIME);
            self.pointer_grabbed = false;
            changed = true;
        }
        if let Some(cursor) = self.cursor.take() {
            let _ = self.conn.free_cursor(cursor);
            changed = true;
        }
        if let Some(font) = self.font.take() {
            let _ = self.conn.close_font(font);
            changed = true;
        }
        if changed {
            let _ = self.conn.sync();
        }
    }
}

impl Drop for X11GrabGuard<'_> {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use x11rb::protocol::xproto::KeyPressEvent;

    use super::*;

    fn key_event(response_type: u8, detail: u8, time: u32) -> KeyPressEvent {
        KeyPressEvent {
            response_type,
            detail,
            sequence: 0,
            time,
            root: 0,
            event: 0,
            child: 0,
            root_x: 0,
            root_y: 0,
            event_x: 0,
            event_y: 0,
            state: xproto::KeyButMask::default(),
            same_screen: true,
        }
    }

    #[test]
    fn x11_autorepeat_pair_is_detected_by_matching_detail_and_time() {
        let release = Event::KeyRelease(key_event(xproto::KEY_RELEASE_EVENT, 9, 4242));
        let press_same = Event::KeyPress(key_event(xproto::KEY_PRESS_EVENT, 9, 4242));
        let press_later = Event::KeyPress(key_event(xproto::KEY_PRESS_EVENT, 9, 4300));
        let press_other = Event::KeyPress(key_event(xproto::KEY_PRESS_EVENT, 10, 4242));

        assert!(is_x11_key_autorepeat(&[release.clone(), press_same]));
        assert!(!is_x11_key_autorepeat(&[release.clone(), press_later]));
        assert!(!is_x11_key_autorepeat(&[release, press_other]));
    }

    #[test]
    fn keymap_has_keycode_checks_x11_bit_position() {
        let mut keys = [0u8; 32];
        assert!(!keymap_has_keycode(&keys, 9));
        // Keycode 9 is byte 1, bit 1 (0x02).
        keys[1] = 1 << 1;
        assert!(keymap_has_keycode(&keys, 9));
        assert!(!keymap_has_keycode(&keys, 8));
        assert!(!keymap_has_keycode(&keys, 10));
        // Keycode 255 is byte 31, bit 7 (0x80).
        keys[31] = 1 << 7;
        assert!(keymap_has_keycode(&keys, 255));
    }
}
