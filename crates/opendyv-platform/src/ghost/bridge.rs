use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{self, Write as _};
use std::os::fd::{AsFd, AsRawFd};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender, TryRecvError};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, bail};
use reis::PendingRequestResult;
use reis::eis;
use reis::enumflags2::BitFlags;
use reis::handshake::EisHandshaker;
use reis::request::{DeviceCapability, EisRequest, EisRequestConverter};
use wayland_client::globals::{GlobalListContents, registry_queue_init};
use wayland_client::protocol::wl_pointer::{Axis, AxisSource, ButtonState};
use wayland_client::protocol::{wl_registry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, EventQueue, QueueHandle, delegate_noop};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1;
use wayland_protocols_wlr::virtual_pointer::v1::client::zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1;
use xkbcommon::xkb;

const KEY_ESC: u32 = 1;
const KEY_A: u32 = 30;
const KEY_LEFTSHIFT: u32 = 42;
const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const XKB_V1: u32 = 1;
const WHEEL_STEP: f64 = 15.0;

pub trait BridgeWait {
    fn wait_for<T>(
        &mut self,
        timeout: Duration,
        what: &str,
        poll: impl FnMut(&mut Self, Instant) -> Result<Option<T>>,
    ) -> Result<T>;
}

struct Globals;

impl Dispatch<wl_registry::WlRegistry, GlobalListContents> for Globals {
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

delegate_noop!(Globals: ignore WlSeat);
delegate_noop!(Globals: ZwlrVirtualPointerManagerV1);
delegate_noop!(Globals: ZwlrVirtualPointerV1);
delegate_noop!(Globals: ZwpVirtualKeyboardManagerV1);
delegate_noop!(Globals: ZwpVirtualKeyboardV1);

#[derive(Clone, Copy, Eq, Hash, PartialEq)]
enum Hold {
    Key(u32),
    Button(u32),
}

struct EisKeyboard {
    connection: reis::request::Connection,
    keyboard: eis::Keyboard,
}

impl EisKeyboard {
    fn update(&self, (depressed, latched, locked, group): (u32, u32, u32, u32)) -> bool {
        self.connection.with_next_serial(|serial| {
            if self.keyboard.is_alive() {
                self.keyboard.modifiers(serial, depressed, locked, latched, group);
            }
        });
        if let Err(err) = self.connection.flush() {
            // A closing peer can still have StopEmulating and Disconnect queued for us.
            if !matches!(io::Error::from(err).kind(), io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset) {
                self.connection.disconnected(reis::ei::connection::DisconnectReason::Disconnected, None);
            }
            return false;
        }
        self.keyboard.is_alive()
    }
}

pub struct VirtualInput {
    holds: HashMap<Hold, HashSet<usize>>,
    keyboards: HashMap<usize, EisKeyboard>,
    size: (u32, u32),
    queue: EventQueue<Globals>,
    pointer: ZwlrVirtualPointerV1,
    keyboard: ZwpVirtualKeyboardV1,
    xkb_state: xkb::State,
    last_mods: (u32, u32, u32, u32),
    started: Instant,
}

impl VirtualInput {
    fn connect(stream: UnixStream, dir: &Path, size: (u32, u32)) -> Result<(Self, PathBuf, u32)> {
        let connection = Connection::from_socket(stream)?;
        let (globals, mut queue) = registry_queue_init::<Globals>(&connection)?;
        let handle = queue.handle();
        let seat: WlSeat = globals.bind(&handle, 1..=1, ()).context("the compositor has no seat")?;
        let pointers: ZwlrVirtualPointerManagerV1 = globals
            .bind(&handle, 1..=2, ())
            .context("the compositor does not offer zwlr_virtual_pointer_manager_v1")?;
        let keyboards: ZwpVirtualKeyboardManagerV1 = globals
            .bind(&handle, 1..=1, ())
            .context("the compositor does not offer zwp_virtual_keyboard_manager_v1")?;
        let pointer = pointers.create_virtual_pointer(Some(&seat), &handle, ());
        let keyboard = keyboards.create_virtual_keyboard(&seat, &handle, ());

        let xkb_ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let keymap = xkb::Keymap::new_from_names(&xkb_ctx, "", "", "us", "", None, xkb::KEYMAP_COMPILE_NO_FLAGS)
            .context("cannot compile standard US XKB keymap (is xkb-data installed?)")?;
        let keymap_text = keymap.get_as_string(xkb::KEYMAP_FORMAT_TEXT_V1);
        let keymap_len = u32::try_from(keymap_text.len() + 1).context("XKB keymap exceeds u32 length")?;
        let xkb_state = xkb::State::new(&keymap);

        let path = dir.join("keymap.xkb");
        let mut file = File::create(&path)?;
        file.write_all(keymap_text.as_bytes())?;
        file.write_all(&[0])?;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600))?;
        let keymap_file = File::open(&path)?;
        keyboard.keymap(XKB_V1, keymap_file.as_fd(), keymap_len);
        queue.roundtrip(&mut Globals).context("the compositor dropped the virtual input devices")?;
        Ok((
            Self {
                holds: HashMap::new(),
                keyboards: HashMap::new(),
                size,
                queue,
                pointer,
                keyboard,
                xkb_state,
                last_mods: (0, 0, 0, 0),
                started: Instant::now(),
            },
            path,
            keymap_len,
        ))
    }

    fn time(&self) -> u32 {
        self.started.elapsed().as_millis() as u32
    }

    pub fn sync(&mut self) -> Result<()> {
        self.queue.roundtrip(&mut Globals).context("lost the Wayland connection")?;
        Ok(())
    }

    fn set_hold(&mut self, session: usize, hold: Hold, pressed: bool) -> Result<()> {
        if let Hold::Key(code) = hold {
            anyhow::ensure!(code <= 0x2ff, "invalid evdev key");
        }
        if pressed {
            let owners = self.holds.entry(hold).or_default();
            if !owners.insert(session) || owners.len() > 1 {
                return Ok(());
            }
        } else {
            let Some(owners) = self.holds.get_mut(&hold) else {
                return Ok(());
            };
            if !owners.remove(&session) {
                return Ok(());
            }
            if !owners.is_empty() {
                // The sender may have cleared Shift locally while another client still holds it.
                if matches!(hold, Hold::Key(_))
                    && let Some(keyboard) = self.keyboards.get(&session)
                {
                    keyboard.update(self.last_mods);
                }
                return Ok(());
            }
            self.holds.remove(&hold);
        }
        match hold {
            Hold::Key(code) => self.key_evdev(code, pressed),
            Hold::Button(code) => self.button_evdev(code, pressed),
        }
    }

    fn release_holds(&mut self, session: usize, keyboard: Option<bool>) -> Result<()> {
        let held: Vec<_> = self
            .holds
            .iter()
            .filter_map(|(&hold, owners)| {
                (owners.contains(&session) && keyboard.is_none_or(|kbd| kbd == matches!(hold, Hold::Key(_))))
                    .then_some(hold)
            })
            .collect();
        for hold in held {
            self.set_hold(session, hold, false)?;
        }
        Ok(())
    }

    fn key_evdev(&mut self, code: u32, pressed: bool) -> Result<()> {
        let dir = if pressed { xkb::KeyDirection::Down } else { xkb::KeyDirection::Up };
        self.xkb_state.update_key(xkb::Keycode::new(code + 8), dir);
        self.keyboard.key(self.time(), code, u32::from(pressed));
        let mods = (
            self.xkb_state.serialize_mods(xkb::STATE_MODS_DEPRESSED),
            self.xkb_state.serialize_mods(xkb::STATE_MODS_LATCHED),
            self.xkb_state.serialize_mods(xkb::STATE_MODS_LOCKED),
            self.xkb_state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE),
        );
        if mods != self.last_mods {
            self.last_mods = mods;
            self.keyboard.modifiers(mods.0, mods.1, mods.2, mods.3);
            self.keyboards.retain(|_, keyboard| keyboard.update(mods));
        }
        self.sync()
    }

    pub fn pointer_to(&mut self, x: f64, y: f64) -> Result<()> {
        let ux = x.round().clamp(0.0, f64::from(self.size.0)) as u32;
        let uy = y.round().clamp(0.0, f64::from(self.size.1)) as u32;
        self.pointer.motion_absolute(self.time(), ux, uy, self.size.0, self.size.1);
        self.pointer.frame();
        self.sync()
    }

    fn pointer_relative(&mut self, dx: f64, dy: f64) -> Result<()> {
        self.pointer.motion(self.time(), dx, dy);
        self.pointer.frame();
        self.sync()
    }

    fn button_evdev(&mut self, code: u32, pressed: bool) -> Result<()> {
        let state = if pressed { ButtonState::Pressed } else { ButtonState::Released };
        self.pointer.button(self.time(), code, state);
        self.pointer.frame();
        self.sync()
    }

    pub fn click_left(&mut self) -> Result<()> {
        self.button_evdev(BTN_LEFT, true)?;
        self.button_evdev(BTN_LEFT, false)
    }

    pub fn click_right(&mut self) -> Result<()> {
        self.button_evdev(BTN_RIGHT, true)?;
        self.button_evdev(BTN_RIGHT, false)
    }

    pub fn left_button(&mut self, pressed: bool) -> Result<()> {
        self.button_evdev(BTN_LEFT, pressed)
    }

    fn scroll_discrete(&mut self, dx_120: i32, dy_120: i32) -> Result<()> {
        let emit_axis = |this: &mut Self, axis: Axis, ticks: i32| -> Result<()> {
            if ticks == 0 {
                return Ok(());
            }
            anyhow::ensure!(ticks.unsigned_abs() <= crate::input::MAX_SCROLL_TICKS as u32, "excessive scroll");
            let step = ticks.signum();
            for _ in 0..ticks.abs() {
                let time = this.time();
                this.pointer.axis_source(AxisSource::Wheel);
                this.pointer.axis_discrete(time, axis, f64::from(step) * WHEEL_STEP, step);
                this.pointer.frame();
                this.sync()?;
            }
            Ok(())
        };
        emit_axis(self, Axis::VerticalScroll, dy_120 / 120)?;
        emit_axis(self, Axis::HorizontalScroll, dx_120 / 120)?;
        Ok(())
    }

    pub fn wheel_up(&mut self) -> Result<()> {
        self.scroll_discrete(0, -120)
    }

    pub fn tap_a(&mut self) -> Result<()> {
        self.key_evdev(KEY_A, true)?;
        self.key_evdev(KEY_A, false)?;
        Ok(())
    }

    pub fn tap_escape(&mut self) -> Result<()> {
        self.key_evdev(KEY_ESC, true)?;
        self.key_evdev(KEY_ESC, false)?;
        Ok(())
    }

    pub fn shift_tap_a(&mut self) -> Result<()> {
        self.key_evdev(KEY_LEFTSHIFT, true)?;
        self.key_evdev(KEY_A, true)?;
        self.key_evdev(KEY_A, false)?;
        self.key_evdev(KEY_LEFTSHIFT, false)?;
        Ok(())
    }
}

type WorkerJob = Box<dyn FnOnce(&mut VirtualInput) + Send>;

#[derive(Clone)]
struct InputHandle {
    size: (u32, u32),
    jobs: Sender<WorkerJob>,
    _worker: Arc<WorkerThread>,
}

struct WorkerThread {
    socket: UnixStream,
    thread: Option<JoinHandle<()>>,
}

impl Drop for WorkerThread {
    fn drop(&mut self) {
        let _ = self.socket.shutdown(std::net::Shutdown::Both);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl InputHandle {
    fn exec_interruptible<T: Send + 'static>(
        &self,
        timeout: Duration,
        stop: &AtomicBool,
        f: impl FnOnce(&mut VirtualInput) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        if stop.load(Ordering::Acquire) {
            bail!("Wayland EIS bridge stopping");
        }
        let (tx, rx) = mpsc::sync_channel(1);
        self.jobs
            .send(Box::new(move |input| {
                let _ = tx.send(f(input));
            }))
            .map_err(|_| anyhow::anyhow!("Wayland input worker stopped"))?;
        let until = Instant::now() + timeout;
        loop {
            if stop.load(Ordering::Acquire) {
                bail!("Wayland EIS bridge stopping");
            }
            let remaining = until.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!("Wayland input worker timed out");
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(25))) {
                Ok(res) => return res,
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => bail!("Wayland input worker stopped"),
            }
        }
    }
}

pub struct InputWorker {
    handle: InputHandle,
    keymap_path: PathBuf,
    keymap_len: u32,
    timeout: Duration,
}

impl InputWorker {
    pub fn connect(
        supervisor: &mut impl BridgeWait,
        socket: PathBuf,
        dir: PathBuf,
        size: (u32, u32),
        timeout: Duration,
    ) -> Result<Self> {
        let (jobs, requests) = mpsc::channel::<WorkerJob>();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(PathBuf, u32)>>(1);
        let stream = crate::wayland_portal::connect_unix_stream_with_timeout(&socket, timeout)
            .with_context(|| format!("cannot connect to {}", socket.display()))?;
        let socket = stream.try_clone()?;
        let thread = std::thread::Builder::new().name("wayland-input".into()).spawn(move || {
            let (mut input, keymap_path, keymap_len) = match VirtualInput::connect(stream, &dir, size) {
                Ok(v) => v,
                Err(error) => {
                    let _ = init_tx.send(Err(error));
                    return;
                }
            };
            if init_tx.send(Ok((keymap_path, keymap_len))).is_err() {
                return;
            }
            for job in requests {
                job(&mut input);
            }
        })?;
        let handle = InputHandle { size, jobs, _worker: Arc::new(WorkerThread { socket, thread: Some(thread) }) };
        let (keymap_path, keymap_len) =
            supervisor.wait_for(timeout, "the Wayland input worker to connect", |_, _| match init_rx.try_recv() {
                Ok(result) => result.map(Some),
                Err(TryRecvError::Empty) => Ok(None),
                Err(TryRecvError::Disconnected) => anyhow::bail!("Wayland input worker stopped"),
            })?;
        Ok(Self { handle, keymap_path, keymap_len, timeout })
    }

    pub fn start_bridge(&self, path: PathBuf) -> Result<EisBridge> {
        EisBridge::start(path, self.handle.clone(), self.keymap_path.clone(), self.keymap_len)
    }

    pub fn sync(&self, supervisor: &mut impl BridgeWait) -> Result<()> {
        self.send(supervisor, VirtualInput::sync)
    }

    pub fn send(
        &self,
        supervisor: &mut impl BridgeWait,
        action: impl FnOnce(&mut VirtualInput) -> Result<()> + Send + 'static,
    ) -> Result<()> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.handle
            .jobs
            .send(Box::new(move |input| {
                let _ = tx.send(action(input));
            }))
            .map_err(|_| anyhow::anyhow!("Wayland input worker stopped"))?;
        supervisor.wait_for(self.timeout, "the Wayland input reply", |_, _| match rx.try_recv() {
            Ok(result) => result.map(Some),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => anyhow::bail!("Wayland input worker stopped"),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeviceLifecycleEvent {
    Created,
    Ready,
    StartEmulating,
    StopEmulating,
    Closed,
}

#[derive(Debug, Default, Clone)]
pub struct EisSessionTrace {
    pub devices: HashMap<String, Vec<DeviceLifecycleEvent>>,
    pub disconnects: usize,
    pub finished: bool,
    pub drain_requested: Arc<AtomicBool>,
}

impl EisSessionTrace {
    fn record_device(&mut self, name: &str, ev: DeviceLifecycleEvent) {
        self.devices.entry(name.to_owned()).or_default().push(ev);
    }
}

#[derive(Default)]
struct EisBridgeStats {
    connections: AtomicUsize,
    active_conns: AtomicUsize,
    sessions: Mutex<Vec<EisSessionTrace>>,
}

struct ActiveConnGuard(Arc<EisBridgeStats>);

impl Drop for ActiveConnGuard {
    fn drop(&mut self) {
        self.0.active_conns.fetch_sub(1, Ordering::SeqCst);
    }
}

pub struct EisBridge {
    socket_path: PathBuf,
    stop: Arc<AtomicBool>,
    stats: Arc<EisBridgeStats>,
    sync_tx: mpsc::Sender<mpsc::SyncSender<()>>,
    accept_thread: Option<JoinHandle<()>>,
}

impl EisBridge {
    fn start(socket_path: PathBuf, input: InputHandle, keymap_path: PathBuf, keymap_len: u32) -> Result<Self> {
        let listener = UnixListener::bind(&socket_path)
            .with_context(|| format!("cannot bind EIS bridge socket {}", socket_path.display()))?;
        fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600))?;
        listener.set_nonblocking(true)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stats = Arc::new(EisBridgeStats::default());
        let (sync_tx, sync_rx) = mpsc::channel::<mpsc::SyncSender<()>>();
        let stop_accept = Arc::clone(&stop);
        let stats_accept = Arc::clone(&stats);

        let accept_thread = std::thread::Builder::new()
            .name("ghost-eis-bridge".into())
            .spawn(move || {
                let mut children: Vec<JoinHandle<()>> = Vec::new();
                let mut drain_accepts = || -> bool {
                    loop {
                        if stop_accept.load(Ordering::Acquire) {
                            return false;
                        }
                        match listener.accept() {
                            Ok((stream, _)) => {
                                children.retain(|handle| !handle.is_finished());
                                stats_accept.connections.fetch_add(1, Ordering::SeqCst);
                                stats_accept.active_conns.fetch_add(1, Ordering::SeqCst);
                                let input_conn = input.clone();
                                let km_path = keymap_path.clone();
                                let stop_conn = Arc::clone(&stop_accept);
                                let stats_conn = Arc::clone(&stats_accept);
                                match std::thread::Builder::new().name("ghost-eis-conn".into()).spawn(move || {
                                    let _guard = ActiveConnGuard(Arc::clone(&stats_conn));
                                    serve_eis_client(stream, input_conn, &km_path, keymap_len, &stop_conn, &stats_conn);
                                }) {
                                    Ok(handle) => children.push(handle),
                                    Err(_) => {
                                        stats_accept.active_conns.fetch_sub(1, Ordering::SeqCst);
                                    }
                                }
                            }
                            Err(err) if err.kind() == io::ErrorKind::WouldBlock => return true,
                            Err(_) => return false,
                        }
                    }
                };
                while !stop_accept.load(Ordering::Acquire) {
                    let mut pfd = libc::pollfd { fd: listener.as_raw_fd(), events: libc::POLLIN, revents: 0 };
                    // SAFETY: `pfd` points to a single initialized `pollfd`.
                    let rc = unsafe { libc::poll(&mut pfd, 1, 25) };
                    if rc > 0 && !drain_accepts() {
                        break;
                    }
                    while let Ok(ack) = sync_rx.try_recv() {
                        let keep_going = drain_accepts();
                        let _ = ack.send(());
                        if !keep_going {
                            break;
                        }
                    }
                }
                for child in children {
                    let _ = child.join();
                }
            })
            .context("cannot spawn EIS bridge thread")?;

        Ok(Self { socket_path, stop, stats, sync_tx, accept_thread: Some(accept_thread) })
    }

    pub fn drain_input(&self, supervisor: &mut impl BridgeWait, timeout: Duration) -> Result<()> {
        let pending: Vec<_> = self
            .stats
            .sessions
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|trace| !trace.finished)
            .map(|trace| {
                trace.drain_requested.store(true, Ordering::Release);
                Arc::clone(&trace.drain_requested)
            })
            .collect();
        supervisor.wait_for(timeout, "pending EIS input to reach the compositor", |_, _| {
            Ok(pending.iter().all(|request| !request.load(Ordering::Acquire)).then_some(()))
        })
    }

    /// Forces the listener thread to drain all queued `accept()` calls, waits until every accepted
    /// connection handler has finished forwarding and exited, and returns `(connections, traces)`.
    pub fn sync_snapshot(
        &self,
        supervisor: &mut impl BridgeWait,
        timeout: Duration,
    ) -> Result<(usize, Vec<EisSessionTrace>)> {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        self.sync_tx.send(ack_tx).map_err(|_| anyhow::anyhow!("EIS bridge listener stopped"))?;
        supervisor.wait_for(timeout, "EIS bridge to drain pending accepts", |_, _| match ack_rx.try_recv() {
            Ok(()) => Ok(Some(())),
            Err(TryRecvError::Empty) => Ok(None),
            Err(TryRecvError::Disconnected) => bail!("EIS bridge listener stopped"),
        })?;
        supervisor.wait_for(timeout, "EIS bridge connections to settle", |_, _| {
            if self.stats.active_conns.load(Ordering::SeqCst) > 0 {
                return Ok(None);
            }
            let traces = self.stats.sessions.lock().unwrap_or_else(|e| e.into_inner()).clone();
            if traces.iter().all(|trace| trace.finished) {
                Ok(Some((self.stats.connections.load(Ordering::SeqCst), traces)))
            } else {
                Ok(None)
            }
        })
    }
}

impl Drop for EisBridge {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.accept_thread.take() {
            let _ = handle.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

fn poll_eis_input(pfd: &mut libc::pollfd, drain_requested: &AtomicBool) -> io::Result<bool> {
    // Only an empty poll started after the request can acknowledge a drain.
    let draining = drain_requested.load(Ordering::Acquire);
    // SAFETY: pfd points to one initialized pollfd.
    let rc = unsafe { libc::poll(pfd, 1, if draining { 0 } else { 25 }) };
    if rc < 0 {
        let error = io::Error::last_os_error();
        return if error.kind() == io::ErrorKind::Interrupted { Ok(false) } else { Err(error) };
    }
    if draining && rc == 0 {
        drain_requested.store(false, Ordering::Release);
    }
    Ok(rc > 0)
}

fn serve_eis_client(
    stream: UnixStream,
    input: InputHandle,
    keymap_path: &Path,
    keymap_len: u32,
    stop: &AtomicBool,
    stats: &EisBridgeStats,
) {
    if stream.set_nonblocking(true).is_err() {
        return;
    }
    let Ok(context) = eis::Context::new(stream) else {
        return;
    };
    let mut handshaker = EisHandshaker::new(&context, 1);
    let handshake_deadline = Instant::now() + Duration::from_secs(5);
    let resp = loop {
        if stop.load(Ordering::Acquire) || Instant::now() >= handshake_deadline {
            return;
        }
        let mut pfd = libc::pollfd { fd: context.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        // SAFETY: `pfd` points to one initialized `pollfd`.
        let rc = unsafe { libc::poll(&mut pfd, 1, 25) };
        if rc <= 0 {
            continue;
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLNVAL)) != 0 {
            return;
        }
        match context.read() {
            Ok(0) if (pfd.revents & libc::POLLHUP) != 0 => return,
            Ok(0) => continue,
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(_) => return,
        }
        let mut done = None;
        while let Some(res) = context.pending_request() {
            if stop.load(Ordering::Acquire) {
                return;
            }
            match res {
                PendingRequestResult::Request(req) => match handshaker.handle_request(req) {
                    Ok(Some(r)) => {
                        done = Some(r);
                        break;
                    }
                    Ok(None) => {}
                    Err(_) => return,
                },
                PendingRequestResult::ParseError(_) | PendingRequestResult::InvalidObject(_) => return,
            }
        }
        if let Some(r) = done {
            break r;
        }
    };

    let mut converter = EisRequestConverter::new(&context, resp, 1);
    let seat_caps = DeviceCapability::Pointer
        | DeviceCapability::PointerAbsolute
        | DeviceCapability::Button
        | DeviceCapability::Scroll
        | DeviceCapability::Keyboard;
    let _seat = converter.handle().add_seat(Some("lab-seat"), seat_caps);
    let _ = context.flush();

    let mut active_devices: Vec<reis::request::Device> = Vec::new();
    let mut session_idx: Option<usize> = None;
    let drain_requested = Arc::new(AtomicBool::new(false));

    let record_device = |idx: Option<usize>, dev: &reis::request::Device, ev: DeviceLifecycleEvent| {
        if let Some(i) = idx {
            let name = dev.name().unwrap_or("<unnamed>");
            if let Some(trace) = stats.sessions.lock().unwrap_or_else(|e| e.into_inner()).get_mut(i) {
                trace.record_device(name, ev);
            }
        }
    };

    let resume_device = |session, device: &reis::request::Device, connection: &reis::request::Connection| {
        device.resumed();
        if let Some(keyboard) = device.interface::<eis::Keyboard>() {
            let client = EisKeyboard { connection: connection.clone(), keyboard };
            input.exec_interruptible(Duration::from_secs(2), stop, move |v| {
                anyhow::ensure!(client.update(v.last_mods), "EIS keyboard disconnected");
                v.keyboards.insert(session, client);
                Ok(())
            })?;
        }
        Ok::<_, anyhow::Error>(())
    };

    let release_device = |idx: Option<usize>, device: &reis::request::Device, closed: bool| -> Result<()> {
        if let Some(session) = idx {
            let keyboard = device.interface::<eis::Keyboard>().is_some();
            input.exec_interruptible(Duration::from_secs(2), stop, move |v| {
                if keyboard && closed {
                    v.keyboards.remove(&session);
                }
                v.release_holds(session, Some(keyboard))
            })?;
        }
        Ok(())
    };

    'outer: while !stop.load(Ordering::Acquire) {
        let mut pfd = libc::pollfd { fd: context.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        match poll_eis_input(&mut pfd, &drain_requested) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(_) => break,
        }
        if (pfd.revents & libc::POLLNVAL) != 0 {
            break;
        }
        // Closing with unread modifier events can report POLLERR alongside the final requests.
        let reset = match context.read() {
            Ok(0) if (pfd.revents & libc::POLLHUP) != 0 => break,
            Ok(0) => continue,
            Ok(_) => false,
            Err(err) if err.kind() == io::ErrorKind::WouldBlock => continue,
            Err(err) if err.kind() == io::ErrorKind::ConnectionReset => true,
            Err(_) => break,
        };

        while let Some(res) = context.pending_request() {
            if stop.load(Ordering::Acquire) {
                break 'outer;
            }
            if let PendingRequestResult::Request(req) = res {
                let _ = converter.handle_request(req);
            }
            while let Some(req) = converter.next_request() {
                if stop.load(Ordering::Acquire) {
                    break 'outer;
                }
                match req {
                    EisRequest::Bind(bind) => {
                        let caps: BitFlags<DeviceCapability> = bind.capabilities;
                        if session_idx.is_none() {
                            let idx = {
                                let mut sessions = stats.sessions.lock().unwrap_or_else(|e| e.into_inner());
                                sessions.push(EisSessionTrace {
                                    drain_requested: Arc::clone(&drain_requested),
                                    ..Default::default()
                                });
                                sessions.len() - 1
                            };
                            session_idx = Some(idx);

                            let ptr_caps = caps
                                & (DeviceCapability::Pointer
                                    | DeviceCapability::PointerAbsolute
                                    | DeviceCapability::Button
                                    | DeviceCapability::Scroll);
                            if !ptr_caps.is_empty() {
                                let dev = bind.seat.add_device(
                                    Some("lab-virtual-pointer"),
                                    eis::device::DeviceType::Virtual,
                                    ptr_caps,
                                    |d| {
                                        d.device().region(0, 0, input.size.0, input.size.1, 1.0);
                                    },
                                );
                                record_device(session_idx, &dev, DeviceLifecycleEvent::Created);
                                if dev.device().version() < 3 {
                                    dev.resumed();
                                }
                                active_devices.push(dev);
                            }
                            let kbd_caps = caps & DeviceCapability::Keyboard;
                            if !kbd_caps.is_empty() {
                                let Ok(km_file) = File::open(keymap_path) else { break 'outer };
                                let dev = bind.seat.add_device(
                                    Some("lab-virtual-keyboard"),
                                    eis::device::DeviceType::Virtual,
                                    kbd_caps,
                                    |d| {
                                        if let Some(kbd) = d.interface::<eis::Keyboard>() {
                                            kbd.keymap(eis::keyboard::KeymapType::Xkb, keymap_len, km_file.as_fd());
                                        }
                                    },
                                );
                                record_device(session_idx, &dev, DeviceLifecycleEvent::Created);
                                if dev.device().version() < 3 && resume_device(idx, &dev, converter.handle()).is_err() {
                                    break 'outer;
                                }
                                active_devices.push(dev);
                            }
                            let _ = context.flush();
                        }
                    }
                    EisRequest::Ready(ready) => {
                        record_device(session_idx, &ready.device, DeviceLifecycleEvent::Ready);
                        let Some(session) = session_idx else { break 'outer };
                        if resume_device(session, &ready.device, converter.handle()).is_err() {
                            break 'outer;
                        }
                        let _ = context.flush();
                    }
                    EisRequest::DeviceStartEmulating(ev) => {
                        record_device(session_idx, &ev.device, DeviceLifecycleEvent::StartEmulating);
                    }
                    EisRequest::DeviceStopEmulating(ev) => {
                        record_device(session_idx, &ev.device, DeviceLifecycleEvent::StopEmulating);
                        if release_device(session_idx, &ev.device, false).is_err() {
                            break 'outer;
                        }
                    }
                    EisRequest::DeviceClosed(ev) => {
                        record_device(session_idx, &ev.device, DeviceLifecycleEvent::Closed);
                        if release_device(session_idx, &ev.device, true).is_err() {
                            break 'outer;
                        }
                    }
                    EisRequest::PointerMotionAbsolute(m) => {
                        let (x, y) = (f64::from(m.dx_absolute), f64::from(m.dy_absolute));
                        if input.exec_interruptible(Duration::from_secs(2), stop, move |v| v.pointer_to(x, y)).is_err()
                        {
                            break 'outer;
                        }
                    }
                    EisRequest::PointerMotion(m) => {
                        let (dx, dy) = (f64::from(m.dx), f64::from(m.dy));
                        if input
                            .exec_interruptible(Duration::from_secs(2), stop, move |v| v.pointer_relative(dx, dy))
                            .is_err()
                        {
                            break 'outer;
                        }
                    }
                    EisRequest::Button(b) => {
                        let Some(session) = session_idx else { break 'outer };
                        let code = b.button;
                        let pressed = b.state == eis::button::ButtonState::Press;
                        if input
                            .exec_interruptible(Duration::from_secs(2), stop, move |v| {
                                v.set_hold(session, Hold::Button(code), pressed)
                            })
                            .is_err()
                        {
                            break 'outer;
                        }
                    }
                    EisRequest::ScrollDiscrete(s) => {
                        let (dx, dy) = (s.discrete_dx, s.discrete_dy);
                        if input
                            .exec_interruptible(Duration::from_secs(2), stop, move |v| v.scroll_discrete(dx, dy))
                            .is_err()
                        {
                            break 'outer;
                        }
                    }
                    EisRequest::KeyboardKey(k) => {
                        let Some(session) = session_idx else { break 'outer };
                        let code = k.key;
                        let pressed = k.state == eis::keyboard::KeyState::Press;
                        if input
                            .exec_interruptible(Duration::from_secs(2), stop, move |v| {
                                v.set_hold(session, Hold::Key(code), pressed)
                            })
                            .is_err()
                        {
                            break 'outer;
                        }
                    }
                    EisRequest::Disconnect => {
                        if let Some(i) = session_idx
                            && let Some(trace) = stats.sessions.lock().unwrap_or_else(|e| e.into_inner()).get_mut(i)
                        {
                            trace.disconnects += 1;
                        }
                        break 'outer;
                    }
                    _ => {}
                }
            }
        }
        if reset {
            break;
        }
        let _ = context.flush();
    }
    if let Some(session) = session_idx {
        let _ = input.exec_interruptible(Duration::from_secs(2), &AtomicBool::new(false), move |v| {
            v.keyboards.remove(&session);
            v.release_holds(session, None)
        });
        let mut sessions = stats.sessions.lock().unwrap_or_else(|e| e.into_inner());
        sessions[session].finished = true;
        drain_requested.store(false, Ordering::Release);
    }
}

pub(crate) struct Timeout;
impl BridgeWait for Timeout {
    fn wait_for<T>(
        &mut self,
        timeout: Duration,
        what: &str,
        mut poll: impl FnMut(&mut Self, Instant) -> Result<Option<T>>,
    ) -> Result<T> {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(value) = poll(self, deadline)? {
                return Ok(value);
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        bail!("timed out waiting for {what}")
    }
}

#[cfg(any(test, feature = "test-support"))]
pub mod user_input_tests;

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reconnect_after_held_input() {
        use crate::{GhostDesktop, ReadinessStatus, input::InputDriver, wayland_portal::EisClient};
        use enigo::{Button, Direction, Key};

        if crate::probe_ghost_readiness().check.status != ReadinessStatus::Ready {
            return;
        }
        let ghost = GhostDesktop::start(480, 320, true).unwrap();
        let target = ghost.target();
        let timeout = Duration::from_secs(5);
        let worker = InputWorker::connect(
            &mut Timeout,
            target.wayland.clone(),
            ghost.runtime_dir().to_owned(),
            (480, 320),
            timeout,
        )
        .unwrap();
        let bridge = worker.start_bridge(target.eis.clone()).unwrap();
        let state = || {
            worker
                .handle
                .exec_interruptible(timeout, &AtomicBool::new(false), |v| {
                    Ok((v.last_mods.0 != 0, v.holds.contains_key(&Hold::Button(BTN_LEFT))))
                })
                .unwrap()
        };
        for abrupt in [true, false] {
            let stream = UnixStream::connect(target.eis_socket()).unwrap();
            stream.set_nonblocking(true).unwrap();
            let cut = stream.try_clone().unwrap();
            let mut client = EisClient::from_stream(stream, target.display().clone(), timeout).unwrap();
            assert_eq!(state(), (false, false));
            client.key(Key::Shift, Direction::Press).unwrap();
            client.button(Button::Left, Direction::Press).unwrap();
            bridge.drain_input(&mut Timeout, timeout).unwrap();
            assert_eq!(state(), (true, true));
            if abrupt {
                cut.shutdown(std::net::Shutdown::Both).unwrap();
            }
            drop(cut);
            drop(client);
            let (_, traces) = bridge.sync_snapshot(&mut Timeout, timeout).unwrap();
            assert_eq!(traces.last().unwrap().disconnects, usize::from(!abrupt), "{traces:?}");
            if !abrupt {
                for events in traces.last().unwrap().devices.values() {
                    assert_eq!(events.last(), Some(&DeviceLifecycleEvent::Closed), "{traces:?}");
                }
            }
            assert_eq!(state(), (false, false));
        }
    }

    #[test]
    fn eis_drain_waits_for_input_queued_before_the_marker() {
        use std::io::Read as _;
        let (mut client, mut server) = UnixStream::pair().unwrap();
        let mut pfd = libc::pollfd { fd: server.as_raw_fd(), events: libc::POLLIN, revents: 0 };
        client.write_all(b"release").unwrap();
        let drain = AtomicBool::new(true);
        assert!(poll_eis_input(&mut pfd, &drain).unwrap());
        assert!(drain.load(Ordering::Acquire));
        server.read_exact(&mut [0; 7]).unwrap();
        assert!(!poll_eis_input(&mut pfd, &drain).unwrap());
        assert!(!drain.load(Ordering::Acquire));
    }

    #[test]
    fn eis_bridge_sync_snapshot_drains_queued_connection_before_reporting_count() {
        let dir = tempfile::tempdir().unwrap();
        let dir = dir.path();
        let mut supervisor = Timeout;
        let sock = dir.join("test-eis.sock");
        let (jobs_tx, _jobs_rx) = mpsc::channel();
        let bridge = EisBridge::start(
            sock.clone(),
            InputHandle {
                size: (1280, 720),
                jobs: jobs_tx,
                _worker: Arc::new(WorkerThread { socket: UnixStream::pair().unwrap().0, thread: None }),
            },
            dir.join("km"),
            0,
        )
        .unwrap();

        // Connect and immediately drop before the accept thread may have woken from poll(25ms).
        let client = UnixStream::connect(&sock).unwrap();
        drop(client);

        let (conns, traces) = bridge.sync_snapshot(&mut supervisor, Duration::from_secs(2)).unwrap();
        assert_eq!(conns, 1, "sync_snapshot must drain queued accept() before returning connection count");
        assert!(traces.is_empty());
    }
}
