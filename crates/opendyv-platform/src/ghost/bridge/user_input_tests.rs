use super::*;
use crate::GhostTarget;
#[cfg(test)]
use crate::{GhostDesktop, ReadinessStatus, input::InputDriver, wayland_portal::EisClient};
use wayland_client::WEnum;
use wayland_client::protocol::{
    wl_buffer::WlBuffer,
    wl_compositor::WlCompositor,
    wl_keyboard, wl_pointer,
    wl_shm::{Format, WlShm},
    wl_shm_pool::WlShmPool,
    wl_surface::WlSurface,
};
use wayland_protocols_wlr::layer_shell::v1::client::{
    zwlr_layer_shell_v1::{Layer, ZwlrLayerShellV1},
    zwlr_layer_surface_v1::{self, KeyboardInteractivity, ZwlrLayerSurfaceV1},
};

#[derive(Default)]
pub struct Receiver {
    configured: bool,
    pub position: Option<(f64, f64)>,
    pub scroll: Vec<(Axis, i32)>,
    pub buttons: Vec<(u32, bool)>,
    pub keys: Vec<(u32, bool)>,
}

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Receiver {
    fn event(
        _: &mut Self,
        _: &wl_registry::WlRegistry,
        _: wl_registry::Event,
        _: &GlobalListContents,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

delegate_noop!(Receiver: ignore WlSeat);
delegate_noop!(Receiver: WlCompositor);
delegate_noop!(Receiver: ignore WlShm);
delegate_noop!(Receiver: WlShmPool);
delegate_noop!(Receiver: ignore WlBuffer);
delegate_noop!(Receiver: ignore WlSurface);
delegate_noop!(Receiver: ZwlrLayerShellV1);

impl Dispatch<ZwlrLayerSurfaceV1, ()> for Receiver {
    fn event(
        state: &mut Self,
        layer: &ZwlrLayerSurfaceV1,
        event: zwlr_layer_surface_v1::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let zwlr_layer_surface_v1::Event::Configure { serial, .. } = event {
            layer.ack_configure(serial);
            state.configured = true;
        }
    }
}

impl Dispatch<wl_pointer::WlPointer, ()> for Receiver {
    fn event(
        receiver: &mut Self,
        _: &wl_pointer::WlPointer,
        event: wl_pointer::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        match event {
            wl_pointer::Event::Enter { surface_x, surface_y, .. }
            | wl_pointer::Event::Motion { surface_x, surface_y, .. } => {
                receiver.position = Some((surface_x, surface_y))
            }
            wl_pointer::Event::Button { button, state: WEnum::Value(state), .. } => {
                receiver.buttons.push((button, state == ButtonState::Pressed))
            }
            wl_pointer::Event::AxisDiscrete { axis: WEnum::Value(axis), discrete } => {
                receiver.scroll.push((axis, discrete))
            }
            _ => {}
        }
    }
}

impl Dispatch<wl_keyboard::WlKeyboard, ()> for Receiver {
    fn event(
        receiver: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Key { key, state: WEnum::Value(state), .. } = event {
            receiver.keys.push((key, state == wl_keyboard::KeyState::Pressed));
        }
    }
}

pub fn receive_on(target: &GhostTarget) -> (EventQueue<Receiver>, Receiver) {
    let connection = Connection::from_socket(UnixStream::connect(target.wayland_socket()).unwrap()).unwrap();
    let (globals, mut queue) = registry_queue_init::<Receiver>(&connection).unwrap();
    let qh = queue.handle();
    let compositor: WlCompositor = globals.bind(&qh, 1..=1, ()).unwrap();
    let shm: WlShm = globals.bind(&qh, 1..=1, ()).unwrap();
    let shell: ZwlrLayerShellV1 = globals.bind(&qh, 1..=1, ()).unwrap();
    let seat: WlSeat = globals.bind(&qh, 5..=5, ()).unwrap();
    seat.get_pointer(&qh, ());
    seat.get_keyboard(&qh, ());
    let surface = compositor.create_surface(&qh, ());
    let layer = shell.get_layer_surface(&surface, None, Layer::Overlay, "ghost-test".into(), &qh, ());
    let (w, h) = (target.display().width, target.display().height);
    layer.set_size(w, h);
    layer.set_keyboard_interactivity(KeyboardInteractivity::Exclusive);
    surface.commit();
    let mut receiver = Receiver::default();
    queue.roundtrip(&mut receiver).unwrap();
    assert!(receiver.configured);
    let file = tempfile::tempfile().unwrap();
    let size = w * h * 4;
    file.set_len(size.into()).unwrap();
    let pool = shm.create_pool(file.as_fd(), size as i32, &qh, ());
    let buffer = pool.create_buffer(0, w as i32, h as i32, w as i32 * 4, Format::Xrgb8888, &qh, ());
    surface.attach(Some(&buffer), 0, 0);
    surface.commit();
    queue.roundtrip(&mut receiver).unwrap();
    (queue, receiver)
}

#[test]
fn ghost_surface_receives_user_input_and_releases_on_hand_back() {
    if crate::probe_ghost_readiness().check.status != ReadinessStatus::Ready {
        return;
    }
    let ghost = GhostDesktop::start(480, 320, false).unwrap();
    let target = ghost.target();
    let (mut queue, mut receiver) = receive_on(target);
    let mut user = target.open_user_input(false).unwrap();
    user.pointer_to(120, 80).unwrap();
    user.scroll_discrete(1, -2).unwrap();
    user.button("right", true).unwrap();
    user.button("right", false).unwrap();
    user.key("a", true).unwrap();
    user.key("a", false).unwrap();
    user.key("shift", true).unwrap();
    user.button("left", true).unwrap();
    user.release_all().unwrap();
    queue.roundtrip(&mut receiver).unwrap();
    assert_eq!(receiver.position, Some((120., 80.)));
    assert_eq!(receiver.scroll, [(Axis::VerticalScroll, -1), (Axis::VerticalScroll, -1), (Axis::HorizontalScroll, 1)]);
    assert_eq!(receiver.buttons, [(BTN_RIGHT, true), (BTN_RIGHT, false), (BTN_LEFT, true), (BTN_LEFT, false)]);
    assert_eq!(receiver.keys, [(KEY_A, true), (KEY_A, false), (KEY_LEFTSHIFT, true), (KEY_LEFTSHIFT, false)]);
    drop(user);
    let (connections, _) = ghost.bridge.as_ref().unwrap().sync_snapshot(&mut Timeout, Duration::from_secs(3)).unwrap();
    assert_eq!(connections, 1);
}

#[test]
fn hand_back_and_drop_release_only_this_clients_holds() {
    if crate::probe_ghost_readiness().check.status != ReadinessStatus::Ready {
        return;
    }
    let ghost = GhostDesktop::start(480, 320, false).unwrap();
    let target = ghost.target();
    let bridge = ghost.bridge.as_ref().unwrap();
    let (mut queue, mut receiver) = receive_on(target);
    let mut other = target.open_user_input(false).unwrap();
    let mut user = target.open_user_input(false).unwrap();
    let drain = || bridge.drain_input(&mut Timeout, Duration::from_secs(3)).unwrap();
    user.key("shift", true).unwrap();
    user.button("left", true).unwrap();
    drain();
    other.key("shift", true).unwrap();
    other.button("left", true).unwrap();
    drain();
    user.key("a", true).unwrap();
    user.button("right", true).unwrap();
    user.release_all().unwrap();
    queue.roundtrip(&mut receiver).unwrap();
    assert_eq!(receiver.keys, [(KEY_LEFTSHIFT, true), (KEY_A, true), (KEY_A, false)]);
    assert_eq!(receiver.buttons, [(BTN_LEFT, true), (BTN_RIGHT, true), (BTN_RIGHT, false)]);

    receiver.keys.clear();
    receiver.buttons.clear();
    user.key("shift", true).unwrap();
    user.button("left", true).unwrap();
    user.key("a", true).unwrap();
    user.button("right", true).unwrap();
    drain();
    drop(user);
    drain();
    queue.roundtrip(&mut receiver).unwrap();
    assert_eq!(receiver.keys, [(KEY_A, true), (KEY_A, false)]);
    assert_eq!(receiver.buttons, [(BTN_RIGHT, true), (BTN_RIGHT, false)]);

    other.release_all().unwrap();
    queue.roundtrip(&mut receiver).unwrap();
    assert_eq!(receiver.keys, [(KEY_A, true), (KEY_A, false), (KEY_LEFTSHIFT, false)]);
    assert_eq!(receiver.buttons, [(BTN_RIGHT, true), (BTN_RIGHT, false), (BTN_LEFT, false)]);
}

#[test]
fn agent_text_respects_caps_lock_after_hand_back_and_reconnect() {
    if crate::probe_ghost_readiness().check.status != ReadinessStatus::Ready {
        return;
    }
    let ghost = GhostDesktop::start(480, 320, false).unwrap();
    let target = ghost.target();
    let (mut queue, mut receiver) = receive_on(target);
    let connect = || EisClient::connect_ghost(target.eis_socket(), target.display().clone()).unwrap();
    let mut agent = connect();
    let mut user = target.open_user_input(false).unwrap();
    user.key("capslock", true).unwrap();
    user.key("capslock", false).unwrap();
    user.release_all().unwrap();
    queue.roundtrip(&mut receiver).unwrap();
    for client in [&mut agent, &mut connect()] {
        receiver.keys.clear();
        client.text("a").unwrap();
        client.release_ghost_input().unwrap();
        queue.roundtrip(&mut receiver).unwrap();
        assert_eq!(receiver.keys, [(KEY_LEFTSHIFT, true), (KEY_A, true), (KEY_A, false), (KEY_LEFTSHIFT, false)]);
    }
    receiver.keys.clear();
    user.key("a", true).unwrap();
    user.key("a", false).unwrap();
    user.release_all().unwrap();
    queue.roundtrip(&mut receiver).unwrap();
    assert_eq!(receiver.keys, [(KEY_A, true), (KEY_A, false)]);
}

#[test]
fn agent_sees_shift_until_the_last_owner_releases_or_disconnects() {
    if crate::probe_ghost_readiness().check.status != ReadinessStatus::Ready {
        return;
    }
    let ghost = GhostDesktop::start(480, 320, false).unwrap();
    let target = ghost.target();
    let drain = || ghost.bridge.as_ref().unwrap().drain_input(&mut Timeout, Duration::from_secs(3)).unwrap();
    let mut agent = EisClient::connect_ghost(target.eis_socket(), target.display().clone()).unwrap();
    let mut user = target.open_user_input(false).unwrap();
    user.key("shift", true).unwrap();
    drain();
    assert!(agent.text("a").is_err());
    drop(user);
    drain();
    agent.text("a").unwrap();

    let mut user = target.open_user_input(false).unwrap();
    agent.key(enigo::Key::Shift, enigo::Direction::Press).unwrap();
    drain();
    user.key("shift", true).unwrap();
    drain();
    agent.release_ghost_input().unwrap();
    assert!(agent.text("a").is_err());
    user.release_all().unwrap();
    agent.text("a").unwrap();
}

#[test]
fn bridge_shutdown_releases_user_holds_and_the_handle_stays_disconnected() {
    if crate::probe_ghost_readiness().check.status != ReadinessStatus::Ready {
        return;
    }
    let mut ghost = GhostDesktop::start(480, 320, false).unwrap();
    let (mut queue, mut receiver) = receive_on(ghost.target());
    let mut user = ghost.target().open_user_input(false).unwrap();
    user.key("shift", true).unwrap();
    user.button("left", true).unwrap();
    ghost.bridge.as_ref().unwrap().drain_input(&mut Timeout, Duration::from_secs(3)).unwrap();
    drop(ghost.bridge.take());
    queue.roundtrip(&mut receiver).unwrap();
    assert_eq!(receiver.keys, [(KEY_LEFTSHIFT, true), (KEY_LEFTSHIFT, false)]);
    assert_eq!(receiver.buttons, [(BTN_LEFT, true), (BTN_LEFT, false)]);

    let replacement = UnixListener::bind(ghost.target().eis_socket()).unwrap();
    replacement.set_nonblocking(true).unwrap();
    assert!(user.release_all().is_err());
    assert!(user.pointer_to(120, 80).is_err());
    assert_eq!(replacement.accept().unwrap_err().kind(), io::ErrorKind::WouldBlock);
}
